// Pure context-window / compaction decision math + the byte-exact summary
// prompt, ported from `src/services/compact/`.
//
// Scope: everything in that directory that is PURE (arithmetic, threshold
// curves, and the summary-request PROMPT TEXT + its message/error shapes).
// The IMPURE orchestration is NOT here and needs the API client + the message
// store: `compactConversation` / `partialCompactConversation`
// (compact.ts:387/772, the streaming + attachment-reinjection flow),
// `microcompactMessages`' cached-MC path (microCompact.ts:253, gated by the
// build-time `CACHED_MICROCOMPACT` flag — see the note by that fn below),
// and `sessionMemoryCompact.ts` (the GrowthBook-driven keep-index experiment,
// whose callers are both behind `tengu_session_memory` + `tengu_sm_compact`
// and are inert in this restore). Those live behind their own seams elsewhere
// (auto-compact is wired in `main.rs`, the session shapes in `session.rs`).
//
// PARITY METHOD. Every constant, threshold and rounding curve in this file is
// pinned to a measured oracle produced by running the real legacy TypeScript
// under bun, not to my reading of it. The probes and their output files live in
// `.tmp-vim-probe/compact/` (moved from the lane's `.tmp-c-compact-probe/` scratch
// on landing; re-run from repo root with the pinned bun, NODE_ENV=test):
//
//   p2-math.ts            -> oracle-math.json         constants, per-model math,
//                                                       warning grid, env-override
//                                                       semantics, grouping
//   p3-micro.ts           -> oracle-micro.json        estimateMessageTokens sweep
//                                                       and combos, grouping ids
//   p4-discriminators.ts  -> oracle-discriminators.json UTF-16 vs code points,
//                                                       4/3 padding table, negative
//                                                       threshold curve
//   p5-worker.ts +        -> oracle-timebased.json    COMPACTABLE_TOOLS membership,
//   p5-drive.ps1                                      keep/clear split, source gates
//   p6-gap-worker.ts +    -> oracle-gap.json          gap-threshold edges
//   p6-drive.ps1
//   p7-zero.ts            -> oracle-zero.json         threshold == 0 (NaN), negative
//                                                       defaults
//   p22-prompt.ts         -> oracle-prompt.json       sha256 + UTF-16 length of
//                                                       every getCompactPrompt /
//                                                       getPartialCompactPrompt
//                                                       input (pinned below); its
//                                                       formatCompactSummary +
//                                                       summary-message rows are
//                                                       cross-checks for the
//                                                       session.rs ports (see
//                                                       REPORT note, not re-asserted
//                                                       here to stay module-local)
//   p23-shapes.ts         -> oracle-shapes.json       truncateHeadForPTLRetry drop
//                                                       selection, mergeHookInstructions
//                                                       arms, getAPIContextManagement
//                                                       env grid (radix-less parseInt,
//                                                       NaN -> JSON null on the wire)
//
// TWO DELIBERATE DIFFERENCES FROM `rust/session.rs`, both forced by the oracle:
//
// 1. SIGNED arithmetic. `session.rs` models these quantities as `u64` with
//    `saturating_sub`. The legacy values are JS numbers and DO go negative:
//    with `CLAUDE_CODE_AUTO_COMPACT_WINDOW=20000` the real threshold is
//    -13000 (oracle-math.json `degenerateSmallWindow.threshold`), and with
//    `=1e4` the real effective window is -19999 (oracle-math.json
//    `parseIntSemantics.window`). Saturating to 0 changes `percentLeft`
//    (legacy reports 138 at usage 5000 where the saturating form cannot) and
//    changes every `>=` comparison below zero. The pure compatibility helpers
//    keep the sign. Live deployments scale reserves to the working window.
//
// 2. `percent_left` is `f64`, not `i64`, because legacy can produce NaN. With
//    `CLAUDE_CODE_AUTO_COMPACT_WINDOW=33000` the threshold is exactly 0 and
//    `(0 - 0) / 0 * 100` is NaN, which `JSON.stringify` renders as `null` —
//    measured at oracle-zero.json rows[0].state.percentLeft. An `i64` field
//    cannot represent that, so it silently invents a number.
//
// The compaction arithmetic takes model-derived inputs (context window, max
// output tokens, env overrides, whether auto-compact is on) as parameters, so
// the caller resolves them wherever it likes. The three `model_*` accessors
// below are the exception: they resolve the model table through
// `model_catalog` (Phase 2), which is the single source for those values.

use serde_json::Value;

// ===========================================================================
// autoCompact.ts constants
// ===========================================================================

/// `MAX_OUTPUT_TOKENS_FOR_SUMMARY` (autoCompact.ts:30).
pub const MAX_OUTPUT_TOKENS_FOR_SUMMARY: i64 = 20_000;
/// `AUTOCOMPACT_BUFFER_TOKENS` (autoCompact.ts:62).
pub const AUTOCOMPACT_BUFFER_TOKENS: i64 = 13_000;
/// `WARNING_THRESHOLD_BUFFER_TOKENS` (autoCompact.ts:63).
pub const WARNING_THRESHOLD_BUFFER_TOKENS: i64 = 20_000;
/// `ERROR_THRESHOLD_BUFFER_TOKENS` (autoCompact.ts:64).
pub const ERROR_THRESHOLD_BUFFER_TOKENS: i64 = 20_000;
/// `MANUAL_COMPACT_BUFFER_TOKENS` (autoCompact.ts:65).
pub const MANUAL_COMPACT_BUFFER_TOKENS: i64 = 3_000;
/// `MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES` (autoCompact.ts:70).
pub const MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES: u32 = 3;

// ===========================================================================
// JS numeric parsing (the env-override paths)
// ===========================================================================

/// The ECMAScript `WhiteSpace` and `LineTerminator` code points, i.e. exactly
/// what `String.prototype.trim()` removes. Only leading whitespace matters for
/// `parseInt`/`parseFloat`; the set is pinned by exhaustive BMP enumeration in
/// `rust/session_memory.rs:1409` and reused here as a literal so this module
/// does not import it.
const JS_TRIM_CHARS: &[char] = &[
    '\u{0009}', '\u{000B}', '\u{000C}', '\u{0020}', '\u{00A0}', '\u{1680}', '\u{2000}', '\u{2001}',
    '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}',
    '\u{200A}', '\u{2028}', '\u{2029}', '\u{202F}', '\u{205F}', '\u{3000}', '\u{FEFF}', '\u{000A}',
    '\u{000D}',
];

fn js_trim_start(text: &str) -> &str {
    let mut rest = text;
    while let Some(head) = rest.chars().next() {
        if JS_TRIM_CHARS.contains(&head) {
            rest = &rest[head.len_utf8()..];
        } else {
            break;
        }
    }
    rest
}

/// `parseInt(raw, 10)`, returning `None` where JS returns `NaN`.
///
/// JS stops at the first character that is not a decimal digit and never
/// rejects trailing garbage, so `"20000abc"` is 20000 while `"0x10"` is 0 (the
/// `x` is not a radix-10 digit, so only the leading `0` is consumed) and
/// `"1e4"` is 1. Measured in oracle-math.json `parseIntSemantics`.
///
/// Values outside `i64` are saturated; legacy can only reach that with a
/// >19-digit override, which no caller constructs.
pub fn js_parse_int_radix10(raw: &str) -> Option<i64> {
    let text = js_trim_start(raw);
    let bytes = text.as_bytes();
    let mut index = 0usize;
    let mut negative = false;
    match bytes.first() {
        Some(b'+') => index = 1,
        Some(b'-') => {
            negative = true;
            index = 1;
        }
        _ => {}
    }
    let mut digits = 0usize;
    let mut value: i64 = 0;
    let mut overflowed = false;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        if !overflowed {
            match value
                .checked_mul(10)
                .and_then(|v| v.checked_add(i64::from(bytes[index] - b'0')))
            {
                Some(next) => value = next,
                None => overflowed = true,
            }
        }
        digits += 1;
        index += 1;
    }
    if digits == 0 {
        return None;
    }
    if overflowed {
        return Some(if negative { i64::MIN } else { i64::MAX });
    }
    Some(if negative { -value } else { value })
}

/// `parseFloat(raw)`, returning `None` where JS returns `NaN`.
///
/// Same prefix rule as [`js_parse_int_radix10`] but with fractions and
/// exponents. `"Infinity"` parses (to infinity, which the callers then reject
/// on the `<= 100` gate), `"0x10"` yields 0, `".5"` yields 0.5, `"50abc"`
/// yields 50. Measured in oracle-math.json `parseFloatSemantics` and
/// oracle-zero.json `parseFloatAccepted`.
pub fn js_parse_float(raw: &str) -> Option<f64> {
    let text = js_trim_start(raw);
    let bytes = text.as_bytes();
    let mut index = 0usize;
    let mut negative = false;
    match bytes.first() {
        Some(b'+') => index = 1,
        Some(b'-') => {
            negative = true;
            index = 1;
        }
        _ => {}
    }
    // `Infinity` is a legal literal here (and the only alphabetic one —
    // bare `NaN` is not matched by parseFloat).
    if text[index..].starts_with("Infinity") {
        return Some(if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let mut saw_digit = false;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        saw_digit = true;
        index += 1;
    }
    if index < bytes.len() && bytes[index] == b'.' {
        let fraction_start = index + 1;
        let mut end = fraction_start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end > fraction_start {
            saw_digit = true;
        }
        index = if saw_digit { end } else { index };
    }
    if !saw_digit {
        return None;
    }
    // Optional exponent; only consumed when it is well-formed.
    let mut exponent_end = index;
    if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
        let mut probe = index + 1;
        if probe < bytes.len() && (bytes[probe] == b'+' || bytes[probe] == b'-') {
            probe += 1;
        }
        let exponent_digits_start = probe;
        while probe < bytes.len() && bytes[probe].is_ascii_digit() {
            probe += 1;
        }
        if probe > exponent_digits_start {
            exponent_end = probe;
        }
    }
    text[..exponent_end].parse::<f64>().ok()
}

/// ECMAScript `Math.round`: floor(x + 0.5), i.e. halves round toward +Inf.
/// Rust's `f64::round` sends halves away from zero, so `-100.5` would become
/// -101 here and -100 in JS. Only this form matches.
fn js_round(value: f64) -> f64 {
    if value.is_nan() || value.is_infinite() {
        return value;
    }
    (value + 0.5).floor()
}

/// ECMAScript `Math.ceil`.
fn js_ceil(value: f64) -> f64 {
    value.ceil()
}

/// ECMAScript `Math.max(0, value)` — NaN propagates, unlike Rust's `f64::max`
/// which returns the non-NaN operand.
fn js_max_zero(value: f64) -> f64 {
    if value.is_nan() {
        f64::NAN
    } else if value < 0.0 {
        0.0
    } else {
        value
    }
}

// ===========================================================================
// autoCompact.ts threshold math
// ===========================================================================

/// `getEffectiveContextWindowSize` (autoCompact.ts:33).
///
/// `context_window` is what `getContextWindowForModel(model, betas)` resolves
/// to and `max_output_tokens` what `getMaxOutputTokensForModel(model)` does;
/// `window_override` is `CLAUDE_CODE_AUTO_COMPACT_WINDOW` already run through
/// [`js_parse_int_radix10`] with the `parsed > 0` gate applied. Measured pairs
/// live in oracle-math.json `perModel`.
pub fn effective_context_window_size(
    context_window: i64,
    max_output_tokens: i64,
    window_override: Option<i64>,
) -> i64 {
    let reserved = max_output_tokens.min(MAX_OUTPUT_TOKENS_FOR_SUMMARY);
    let window = match window_override {
        Some(parsed) if parsed > 0 => context_window.min(parsed),
        _ => context_window,
    };
    window.saturating_sub(reserved)
}

/// `getAutoCompactThreshold` (autoCompact.ts:72), including the
/// `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` branch. `percent_override` is the raw env
/// string; the legacy gate is `!isNaN(parsed) && parsed > 0 && parsed <= 100`.
/// Live callers use [`auto_compact_threshold_for_deployment`] for bounded buffers.
#[cfg_attr(not(test), allow(dead_code))]
pub fn auto_compact_threshold(
    context_window: i64,
    max_output_tokens: i64,
    window_override: Option<i64>,
    percent_override: Option<&str>,
) -> i64 {
    let effective =
        effective_context_window_size(context_window, max_output_tokens, window_override);
    let autocompact_threshold = effective.saturating_sub(AUTOCOMPACT_BUFFER_TOKENS);
    apply_percent_override(effective, autocompact_threshold, percent_override)
}

fn apply_percent_override(
    effective: i64,
    autocompact_threshold: i64,
    percent_override: Option<&str>,
) -> i64 {
    let Some(raw) = percent_override else {
        return autocompact_threshold;
    };
    let Some(parsed) = js_parse_float(raw) else {
        return autocompact_threshold;
    };
    if !(parsed > 0.0 && parsed <= 100.0) {
        return autocompact_threshold;
    }
    let percentage = js_floor(effective as f64 * (parsed / 100.0));
    // `js_floor` is load-bearing for the reason measured in p20-reason.ts, and
    // worth stating because a `trunc`-style mutation here survives the suite:
    //   * effective >= 0 -> the product is >= 0 -> floor == trunc anyway;
    //   * effective  < 0 -> for every in-range pct (0 < pct <= 100) the product
    //     is >= effective > effective - 13000, so `min` always picks
    //     `autocompact_threshold` and the percentage is DISCARDED. Measured 0
    //     counterexamples across effective -5,000,000..0 x pct 0.0001..100.
    // So floor and trunc cannot be told apart through this function alone. They
    // WOULD differ if the `<= 100` gate were also dropped (measured 107750 cases
    // where pct > 100 reaches the branch), which is a compound mutation. The
    // floor form is kept because it is what legacy computes.
    if percentage.is_nan() {
        return autocompact_threshold;
    }
    (percentage as i64).min(autocompact_threshold)
}

/// ECMAScript `Math.floor`.
fn js_floor(value: f64) -> f64 {
    if value.is_nan() || value.is_infinite() {
        return value;
    }
    value.floor()
}

/// `calculateTokenWarningState` (autoCompact.ts:93).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TokenWarningState {
    /// `percentLeft`. `NaN` exactly where legacy produces `NaN` (threshold 0
    /// with usage 0).
    pub percent_left: f64,
    pub is_above_warning_threshold: bool,
    pub is_above_error_threshold: bool,
    pub is_above_auto_compact_threshold: bool,
    pub is_at_blocking_limit: bool,
}

/// `calculateTokenWarningState` (autoCompact.ts:93).
///
/// `blocking_limit_override` is `CLAUDE_CODE_BLOCKING_LIMIT_OVERRIDE` parsed
/// with [`js_parse_int_radix10`].
#[cfg_attr(not(test), allow(dead_code))]
pub fn calculate_token_warning_state(
    token_usage: i64,
    context_window: i64,
    max_output_tokens: i64,
    window_override: Option<i64>,
    auto_compact_enabled: bool,
    percent_override: Option<&str>,
    blocking_limit_override: Option<i64>,
) -> TokenWarningState {
    let effective =
        effective_context_window_size(context_window, max_output_tokens, window_override);
    let auto_compact_threshold = auto_compact_threshold(
        context_window,
        max_output_tokens,
        window_override,
        percent_override,
    );
    warning_state_from_thresholds(
        token_usage,
        effective,
        auto_compact_enabled.then_some(auto_compact_threshold),
        blocking_limit_override,
        i64::saturating_sub,
    )
}

fn warning_state_from_thresholds(
    token_usage: i64,
    effective: i64,
    auto_compact_threshold: Option<i64>,
    blocking_limit_override: Option<i64>,
    subtract_buffer: fn(i64, i64) -> i64,
) -> TokenWarningState {
    let threshold = auto_compact_threshold.unwrap_or(effective);
    let percent_left = js_max_zero(js_round(
        (threshold.saturating_sub(token_usage) as f64 / threshold as f64) * 100.0,
    ));

    let warning_threshold = subtract_buffer(threshold, WARNING_THRESHOLD_BUFFER_TOKENS);
    let error_threshold = subtract_buffer(threshold, ERROR_THRESHOLD_BUFFER_TOKENS);

    let default_blocking_limit = subtract_buffer(effective, MANUAL_COMPACT_BUFFER_TOKENS);
    let blocking_limit = match blocking_limit_override {
        Some(parsed) if parsed > 0 => parsed,
        _ => default_blocking_limit,
    };

    TokenWarningState {
        percent_left,
        is_above_warning_threshold: token_usage >= warning_threshold,
        is_above_error_threshold: token_usage >= error_threshold,
        is_above_auto_compact_threshold: auto_compact_threshold
            .is_some_and(|limit| token_usage >= limit),
        is_at_blocking_limit: token_usage >= blocking_limit,
    }
}

// ===========================================================================
// grouping.ts
// ===========================================================================

/// One message reduced to the two fields `groupMessagesByApiRound` reads.
///
/// Rich histories contain one assembled assistant message per provider turn,
/// without response ids. Keep the newest entire round, including its results.
pub fn rich_compact_prefix_end(messages: &[crate::api::RichMessage]) -> Option<usize> {
    messages
        .iter()
        .rposition(|message| message.role == "assistant")
        .filter(|index| *index > 0)
}

// R15_PROJECTION_BEGIN
/// Limits apply to the final JSONL, including escaping, metadata and newlines.
pub(crate) const COMPACT_RECORD_UTF16: usize = 4_000;
/// Total transcript budget handed to the summarizer, in UTF-16 units.
/// Raised from 240k (~60k English tokens): with a ≥167k-token context the
/// summarizer previously saw at most a third of the conversation, and the
/// oldest two-thirds — where the original task, constraints and early
/// decisions live — never reached the summary. 800k units ≈ 200k English
/// tokens; overshoot on smaller-window or CJK-dense models is handled by
/// the transcript-aware prompt-too-long retry in `request_summary_text`
/// (main.rs), which drops the oldest records by the provider-reported
/// token gap instead of sending a flattened request that cannot shrink.
pub(crate) const COMPACT_TRANSCRIPT_UTF16: usize = 800_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompactProjectionStats {
    pub retained_groups: usize,
    pub omitted_groups: usize,
    pub omitted_messages: usize,
    pub omitted_blocks: usize,
    pub omitted_tool_results: usize,
    pub omitted_instructions: usize,
    pub invalid_link_groups: usize,
    pub record_budget_groups: usize,
    pub total_budget_groups: usize,
    pub rendered_utf16: usize,
}

#[derive(Debug)]
pub(crate) struct CompactProjection {
    pub text: String,
}

#[derive(Debug)]
pub(crate) struct CompactProjectionError {
    pub reason: CompactProjectionErrorReason,
    pub stats: CompactProjectionStats,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CompactProjectionErrorReason {
    NoRetainedContent,
    BudgetTooSmall,
}

impl std::fmt::Display for CompactProjectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.reason {
            CompactProjectionErrorReason::NoRetainedContent => write!(
                f,
                "cannot compact: no history group fits the safe transcript budget ({} groups omitted)",
                self.stats.omitted_groups
            ),
            CompactProjectionErrorReason::BudgetTooSmall => {
                f.write_str("cannot compact: transcript budget cannot contain its omission record")
            }
        }
    }
}

impl std::error::Error for CompactProjectionError {}

fn projection_quote(text: &str) -> String {
    let mut out = String::new();
    crate::chrome::js_escape_str(text, &mut out);
    out
}

fn projection_omission(stats: &CompactProjectionStats) -> String {
    format!(
        "{{\"kind\":\"omitted_history\",\"groups\":{},\"messages\":{},\"blocks\":{},\"tool_results\":{},\"instructions\":{},\"invalid_link_groups\":{},\"record_budget_groups\":{},\"total_budget_groups\":{}}}\n",
        stats.omitted_groups,
        stats.omitted_messages,
        stats.omitted_blocks,
        stats.omitted_tool_results,
        stats.omitted_instructions,
        stats.invalid_link_groups,
        stats.record_budget_groups,
        stats.total_budget_groups,
    )
}

#[derive(Clone, Copy, Debug)]
enum ProjectionBudget {
    Record,
    Total,
}

/// Keep every scalar when the complete block fits. Long bodies use ordered
/// JSONL fragments; the containing tool-link group is still selected atomically.
fn projection_record(
    prefix: &str,
    field: &str,
    body: &str,
    limit: usize,
    total_limit: usize,
) -> Result<String, ProjectionBudget> {
    let original = utf16_length(body);
    if original > total_limit {
        return Err(ProjectionBudget::Total);
    }
    if original <= limit {
        let full = format!(
            "{prefix},\"{field}\":{{\"text\":{}}}}}\n",
            projection_quote(body)
        );
        let units = utf16_length(&full);
        if units <= limit {
            return if units <= total_limit {
                Ok(full)
            } else {
                Err(ProjectionBudget::Total)
            };
        }
    }
    let mut rendered = String::new();
    let mut rendered_units = 0usize;
    let mut offset = 0usize;
    let mut remaining = body;
    while !remaining.is_empty() {
        let chunk_prefix = format!(
            "{prefix},\"offset_utf16\":{offset},\"original_utf16\":{original},\"{field}\":{{\"text\":"
        );
        // Reserve both quotes, the closing braces and the newline. Count the
        // escaped width used by js_escape_str, but advance the source offset
        // by the original UTF-16 width of each complete scalar.
        let mut units = utf16_length(&chunk_prefix) + "\"\"}}\n".len();
        let mut end = 0;
        for ch in remaining.chars() {
            let escaped = match ch {
                '"' | '\\' | '\u{08}' | '\t' | '\n' | '\u{0c}' | '\r' => 2,
                '\0'..='\u{1f}' => 6,
                _ => ch.len_utf16(),
            };
            if units + escaped > limit {
                break;
            }
            units += escaped;
            offset += ch.len_utf16();
            end += ch.len_utf8();
        }
        if end == 0 {
            return Err(ProjectionBudget::Record);
        }
        rendered_units = rendered_units.saturating_add(units);
        if rendered_units > total_limit {
            return Err(ProjectionBudget::Total);
        }
        rendered.push_str(&chunk_prefix);
        crate::chrome::js_escape_str(&remaining[..end], &mut rendered);
        rendered.push_str("}}\n");
        remaining = &remaining[end..];
    }
    if rendered.is_empty() {
        return Err(ProjectionBudget::Record);
    }
    Ok(rendered)
}

fn projection_block(
    message: &crate::api::RichMessage,
    m: usize,
    b: usize,
    group: usize,
    limit: usize,
    total_limit: usize,
) -> Result<Option<String>, ProjectionBudget> {
    use crate::api::ContentBlock;
    use std::borrow::Cow;

    let block = &message.content[b];
    let (kind, metadata, body) = match block {
        ContentBlock::ResponsesReasoning(item) => (
            "reasoning_summary",
            String::new(),
            Some(("content", Cow::Owned(item.summary_text()))),
        ),
        ContentBlock::Text(text) => (
            "text",
            String::new(),
            Some(("content", Cow::Borrowed(text.as_str()))),
        ),
        ContentBlock::ToolUse(call) => (
            "tool_use",
            format!(
                ",\"id\":{},\"name\":{}",
                projection_quote(&call.id),
                projection_quote(&call.name)
            ),
            Some((
                "input_json",
                Cow::Owned(compact_json_stringify(&call.input)),
            )),
        ),
        ContentBlock::ToolResult(result) => (
            "tool_result",
            format!(
                ",\"id\":{},\"is_error\":{}",
                projection_quote(&result.id),
                result.is_error
            ),
            Some(("content", Cow::Borrowed(result.content.as_str()))),
        ),
        ContentBlock::InstructionAttachment { path, content } => (
            "instruction_attachment",
            format!(",\"path\":{}", projection_quote(path)),
            Some(("content", Cow::Borrowed(content.as_str()))),
        ),
        ContentBlock::Thinking { thinking, .. } | ContentBlock::Reasoning(thinking) => (
            "reasoning",
            String::new(),
            Some(("content", Cow::Borrowed(thinking.as_str()))),
        ),
        ContentBlock::Image(_) => ("image", String::new(), None),
        ContentBlock::Document { media_type, .. } => (
            "document",
            format!(",\"media_type\":{}", projection_quote(media_type)),
            None,
        ),
        ContentBlock::ToolReferences { id, names } => (
            "tool_references",
            format!(",\"id\":{},\"is_error\":false", projection_quote(id)),
            Some((
                "names_json",
                Cow::Owned(format!(
                    "[{}]",
                    names
                        .iter()
                        .map(|name| projection_quote(name))
                        .collect::<Vec<_>>()
                        .join(",")
                )),
            )),
        ),
        // Signatures and opaque redacted thinking are replay credentials, not
        // summary text. They must never enter this projection.
        _ => return Ok(None),
    };
    if kind == "text" && body.as_ref().is_some_and(|(_, s)| s.is_empty()) {
        return Ok(None);
    }
    let prefix = format!(
        "{{\"kind\":\"{kind}\",\"source\":[{m},{b}],\"group\":{group},\"role\":{}{metadata}",
        projection_quote(&message.role)
    );
    let rendered = match body {
        Some((field, text)) => projection_record(&prefix, field, &text, limit, total_limit)?,
        None => {
            let record = format!("{prefix}}}\n");
            let units = utf16_length(&record);
            if units > limit {
                return Err(ProjectionBudget::Record);
            }
            if units > total_limit {
                return Err(ProjectionBudget::Total);
            }
            record
        }
    };
    Ok(Some(rendered))
}

#[derive(Default)]
struct ProjectionGroup {
    start: usize,
    end: usize,
    text: String,
    units: usize,
    invalid_link: bool,
    record_budget: bool,
    total_budget: bool,
    meaningful: bool,
}

/// Keep structured tool identities in one contiguous selection group. An
/// already malformed link invalidates its entire associated range; no ID is
/// inferred from text, shortened, or repaired.
fn projection_groups(
    messages: &[crate::api::RichMessage],
    record_limit: usize,
    total_limit: usize,
) -> Vec<ProjectionGroup> {
    use crate::api::ContentBlock;
    let mut cuts = vec![false; messages.len() + 1];
    cuts[0] = true;
    cuts[messages.len()] = true;
    for (i, message) in messages.iter().enumerate() {
        if message.role == "assistant" {
            cuts[i] = true;
        }
    }
    let mut links: std::collections::BTreeMap<&str, (Vec<(usize, usize)>, Vec<(usize, usize)>)> =
        std::collections::BTreeMap::new();
    for (m, message) in messages.iter().enumerate() {
        for (b, block) in message.content.iter().enumerate() {
            match block {
                ContentBlock::ToolUse(call) => links.entry(&call.id).or_default().0.push((m, b)),
                ContentBlock::ToolResult(result) => {
                    links.entry(&result.id).or_default().1.push((m, b))
                }
                ContentBlock::ToolReferences { id, .. } => {
                    links.entry(id).or_default().1.push((m, b))
                }
                _ => {}
            }
        }
    }
    let mut invalid = vec![false; messages.len()];
    for (id, (calls, results)) in links {
        let first = calls.iter().chain(&results).map(|(m, _)| *m).min().unwrap();
        let last = calls.iter().chain(&results).map(|(m, _)| *m).max().unwrap();
        cuts[first + 1..=last].fill(false);
        let valid = !id.is_empty()
            && calls.len() == 1
            && results.len() == 1
            && calls[0] < results[0]
            && messages[calls[0].0].role == "assistant"
            && messages[results[0].0].role == "user";
        if !valid {
            invalid[first..=last].fill(true);
        }
    }
    let mut groups = Vec::new();
    let mut start = 0;
    for end in 1..=messages.len() {
        if !cuts[end] {
            continue;
        }
        let mut group = ProjectionGroup {
            start,
            end,
            invalid_link: invalid[start..end].iter().any(|v| *v),
            ..Default::default()
        };
        'blocks: for (m, message) in messages.iter().enumerate().take(end).skip(start) {
            for b in 0..message.content.len() {
                match projection_block(message, m, b, start, record_limit, total_limit) {
                    Ok(Some(record)) => {
                        group.meaningful = true;
                        group.units = group.units.saturating_add(utf16_length(&record));
                        if group.units > total_limit {
                            group.total_budget = true;
                            break 'blocks;
                        }
                        group.text.push_str(&record);
                    }
                    Err(ProjectionBudget::Record) => {
                        group.meaningful = true;
                        group.record_budget = true;
                    }
                    Err(ProjectionBudget::Total) => {
                        group.meaningful = true;
                        group.total_budget = true;
                        break 'blocks;
                    }
                    Ok(None) => {}
                }
            }
        }
        if group.total_budget {
            group.text.clear();
        }
        groups.push(group);
        start = end;
    }
    groups
}

fn projection_stats(
    messages: &[crate::api::RichMessage],
    groups: &[ProjectionGroup],
    selected: &[bool],
) -> CompactProjectionStats {
    use crate::api::ContentBlock;
    let mut stats = CompactProjectionStats::default();
    for (group, keep) in groups.iter().zip(selected) {
        if *keep {
            stats.retained_groups += usize::from(group.meaningful);
            continue;
        }
        if !group.meaningful {
            continue;
        }
        stats.omitted_groups += 1;
        stats.omitted_messages += group.end - group.start;
        stats.invalid_link_groups += usize::from(group.invalid_link);
        stats.record_budget_groups += usize::from(!group.invalid_link && group.record_budget);
        stats.total_budget_groups += usize::from(!group.invalid_link && !group.record_budget);
        for message in &messages[group.start..group.end] {
            stats.omitted_blocks += message.content.len();
            for block in &message.content {
                stats.omitted_tool_results += usize::from(matches!(
                    block,
                    ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. }
                ));
                stats.omitted_instructions +=
                    usize::from(matches!(block, ContentBlock::InstructionAttachment { .. }));
            }
        }
    }
    stats
}

fn project_rich_compact_with_limits(
    messages: &[crate::api::RichMessage],
    record_limit: usize,
    total_limit: usize,
) -> Result<CompactProjection, CompactProjectionError> {
    let groups = projection_groups(messages, record_limit, total_limit);
    let eligible: Vec<bool> = groups
        .iter()
        .map(|g| !g.invalid_link && !g.record_budget && !g.total_budget)
        .collect();
    let all_units = groups
        .iter()
        .zip(&eligible)
        .filter(|(_, keep)| **keep)
        .fold(0usize, |total, (group, _)| {
            total.saturating_add(group.units)
        });
    let all_fit = all_units <= total_limit
        && groups
            .iter()
            .zip(&eligible)
            .all(|(group, keep)| !group.meaningful || *keep);
    let mut selected = if all_fit {
        eligible.clone()
    } else {
        vec![false; groups.len()]
    };
    if !all_fit {
        let mut maximum = projection_stats(messages, &groups, &selected);
        // Each reason counter can reach at most the omitted-group count. Its
        // maximum-width representation reserves room before selecting groups.
        maximum.invalid_link_groups = maximum.omitted_groups;
        maximum.record_budget_groups = maximum.omitted_groups;
        maximum.total_budget_groups = maximum.omitted_groups;
        let reserve = utf16_length(&projection_omission(&maximum));
        if reserve > record_limit || reserve > total_limit {
            return Err(CompactProjectionError {
                reason: CompactProjectionErrorReason::BudgetTooSmall,
                stats: projection_stats(messages, &groups, &selected),
            });
        }
        let available = total_limit.saturating_sub(reserve);
        let mut remaining = available;
        let mut head_remaining = available / 4;
        for (i, group) in groups.iter().enumerate() {
            if eligible[i] && group.units <= head_remaining {
                selected[i] = true;
                remaining -= group.units;
                head_remaining -= group.units;
            } else if group.meaningful {
                break;
            }
        }
        for (i, group) in groups.iter().enumerate().rev() {
            if !selected[i] && eligible[i] && group.units <= remaining {
                selected[i] = true;
                remaining -= group.units;
            }
        }
    }
    let mut stats = projection_stats(messages, &groups, &selected);
    if stats.retained_groups == 0 && groups.iter().any(|g| g.meaningful) {
        return Err(CompactProjectionError {
            reason: CompactProjectionErrorReason::NoRetainedContent,
            stats,
        });
    }
    let mut text = String::new();
    let mut omission_written = false;
    for (group, keep) in groups.iter().zip(&selected) {
        if *keep {
            text.push_str(&group.text);
        } else if group.meaningful && !omission_written {
            text.push_str(&projection_omission(&stats));
            omission_written = true;
        }
    }
    stats.rendered_utf16 = utf16_length(&text);
    if stats.rendered_utf16 > total_limit {
        return Err(CompactProjectionError {
            reason: CompactProjectionErrorReason::BudgetTooSmall,
            stats,
        });
    }
    Ok(CompactProjection { text })
}

/// The caller owns prefix/range selection; this helper never mutates history.
pub(crate) fn project_rich_compact_transcript(
    messages: &[crate::api::RichMessage],
) -> Result<CompactProjection, CompactProjectionError> {
    project_rich_compact_with_limits(messages, COMPACT_RECORD_UTF16, COMPACT_TRANSCRIPT_UTF16)
}

/// Plain legacy-history fallback has no structured records or recoverable tool
/// identities. Its marker still counts against the final UTF-16 budget.
pub(crate) fn cap_plain_compact_transcript(transcript: String) -> String {
    if utf16_length(&transcript) <= COMPACT_TRANSCRIPT_UTF16 {
        return transcript;
    }
    const MARKER: &str =
        "\n\n[middle of the conversation truncated to fit the summarizer's input budget]\n\n";
    let available = COMPACT_TRANSCRIPT_UTF16 - utf16_length(MARKER);
    let take = |text: &str, budget: usize, reverse: bool| {
        let mut units = 0;
        let mut bytes = if reverse { text.len() } else { 0 };
        if reverse {
            for (i, ch) in text.char_indices().rev() {
                if units + ch.len_utf16() > budget {
                    break;
                }
                units += ch.len_utf16();
                bytes = i;
            }
        } else {
            for (i, ch) in text.char_indices() {
                if units + ch.len_utf16() > budget {
                    break;
                }
                units += ch.len_utf16();
                bytes = i + ch.len_utf8();
            }
        }
        bytes
    };
    let head = take(&transcript, available / 4, false);
    let tail = take(&transcript, available - available / 4, true);
    format!("{}{MARKER}{}", &transcript[..head], &transcript[tail..])
}
/// Shrink a summarizer request without retaining half a structured link group.
/// `None` means that no smaller nonempty transcript can safely be retried.
pub(crate) fn shrink_compact_transcript(transcript: &str, token_gap: u64) -> Option<String> {
    let total = utf16_length(transcript);
    if total == 0 {
        return None;
    }
    let gap = usize::try_from(token_gap).unwrap_or(usize::MAX);
    let target = gap
        .saturating_mul(4)
        .saturating_add(total / 10)
        .max(total.div_ceil(4))
        .min(total);
    let lines: Vec<&str> = transcript.split_inclusive('\n').collect();
    let groups: Option<Vec<Option<u64>>> = lines
        .iter()
        .map(|line| {
            let record: serde_json::Value = serde_json::from_str(line).ok()?;
            match record.get("group").and_then(serde_json::Value::as_u64) {
                Some(group) => Some(Some(group)),
                None if record
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|kind| {
                        kind == "omitted_history" || kind == "omitted_history_retry"
                    }) =>
                {
                    Some(None)
                }
                _ => None,
            }
        })
        .collect();
    // JSON records without known group metadata are not safe to split. Plain
    // legacy transcripts retain the line-boundary fallback.
    if groups.is_none() && transcript.trim_start().starts_with('{') {
        return None;
    }
    let mut units = 0usize;
    let mut cut_line = 0usize;
    let mut cut = 0usize;
    while cut_line < lines.len() && units < target {
        units += utf16_length(lines[cut_line]);
        cut += lines[cut_line].len();
        cut_line += 1;
    }
    if let Some(groups) = groups {
        while cut_line < lines.len()
            && cut_line > 0
            && groups[cut_line - 1].is_some()
            && groups[cut_line] == groups[cut_line - 1]
        {
            cut += lines[cut_line].len();
            cut_line += 1;
        }
        if !groups[cut_line..].iter().any(Option::is_some) {
            return None;
        }
    }
    if cut >= transcript.len() {
        return None;
    }
    let marker = if transcript.trim_start().starts_with('{') {
        "{\"kind\":\"omitted_history_retry\"}\n"
    } else {
        "[...earlier conversation omitted (prompt-too-long retry)...]\n"
    };
    let out = format!("{marker}{}", &transcript[cut..]);
    (utf16_length(&out) < total).then_some(out)
}
// R15_PROJECTION_END

// R15_PROJECTION_TESTS_BEGIN

#[cfg(test)]
mod projection_budget_tests {
    use super::*;

    #[test]
    fn fragments_are_maximal_and_preserve_unescaped_utf16_offsets() {
        let controls: String = ('\0'..='\u{1f}').collect();
        let body = format!("{controls}\"\\汉🦀\u{2028}").repeat(200);
        let history = [crate::api::RichMessage::user(&body)];
        let projected = project_rich_compact_transcript(&history).unwrap();
        let original = body.encode_utf16().count();
        let mut remaining = body.as_str();
        let mut offset = 0;
        for line in projected.text.split_inclusive('\n') {
            let units = line.encode_utf16().count();
            assert!(line.ends_with('\n') && units <= COMPACT_RECORD_UTF16);
            let record: Value = serde_json::from_str(line).unwrap();
            assert_eq!(record["offset_utf16"], offset);
            assert_eq!(record["original_utf16"], original);
            let chunk = record["content"]["text"].as_str().unwrap();
            assert!(!chunk.is_empty());
            remaining = remaining.strip_prefix(chunk).unwrap();
            offset += chunk.encode_utf16().count();
            if let Some(next) = remaining.chars().next() {
                let width = projection_quote(&next.to_string()).encode_utf16().count() - 2;
                assert!(units + width > COMPACT_RECORD_UTF16);
            }
        }
        assert_eq!(offset, original);
        assert!(remaining.is_empty());
    }

    #[test]
    fn fragment_limits_include_quoted_metadata_and_newlines() {
        let body = "\0🦀\n".repeat(50);
        let render =
            |limit, total| projection_record(r#"{"id":"工具🦀""#, "content", &body, limit, total);
        let text = render(100, 10_000).unwrap();
        let exact = text.encode_utf16().count();
        assert_eq!(render(100, exact).unwrap(), text);
        assert!(matches!(
            render(100, exact - 1),
            Err(ProjectionBudget::Total)
        ));
        assert!(matches!(render(32, exact), Err(ProjectionBudget::Record)));
    }
}

// R15_PROJECTION_TESTS_END

// ===========================================================================
// microCompact.ts token estimation
// ===========================================================================

/// `IMAGE_MAX_TOKEN_SIZE` (microCompact.ts:38).
pub const IMAGE_MAX_TOKEN_SIZE: i64 = 2000;

/// UTF-16 code units, which is what `String.prototype.length` counts and what
/// legacy divides by `bytesPerToken`. Not code points: 7 emoji are 14 units and
/// estimate to 6 tokens, whereas 7 code points would give 3. Measured at
/// oracle-discriminators.json `utf16VsCodepoints`.
fn utf16_length(text: &str) -> usize {
    // `String.prototype.length` is the UTF-16 code-unit count. For ASCII that
    // is exactly the byte length, and `is_ascii` is vectorized by the standard
    // library; the mixed-script fallback stays on `encode_utf16` to count UTF-16
    // code units directly.
    if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    }
}

/// `roughTokenCountEstimation` (tokenEstimation.ts:203):
/// `Math.round(content.length / bytesPerToken)`.
///
/// For a non-negative integer `v` and positive `b`, `floor(v/b + 0.5)` equals
/// `(2v + b) / (2b)` in integer division — exact, no floating point.
pub fn rough_token_count_estimation(content: &str, bytes_per_token: i64) -> i64 {
    rough_token_count_utf16_units(utf16_length(content), bytes_per_token)
}

/// The shared integer form for callers that already know the UTF-16 length.
/// `units` must not exceed `i64::MAX`; larger values wrap the final cast. Every
/// valid Rust `str` satisfies the bound: UTF-16 units <= UTF-8 bytes <= `isize::MAX`.
pub(crate) fn rough_token_count_utf16_units(units: usize, bytes_per_token: i64) -> i64 {
    let v = units as i128;
    let b = bytes_per_token.max(1) as i128;
    ((2 * v + b) / (2 * b)) as i64
}

/// The `bytesPerToken = 4` default form of [`rough_token_count_estimation`].
pub fn rough_token_count(content: &str) -> i64 {
    rough_token_count_estimation(content, 4)
}

/// `estimateMessageTokens`' accumulator: raw block tokens before the 4/3 pad.
///
/// One arm per block kind in microCompact.ts:164-205. The final `ceil(total *
/// 4/3)` is applied by [`estimate_message_tokens`].
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum EstimatorBlock {
    /// `text` block.
    Text(String),
    /// `thinking` block — counts `block.thinking` only, not the signature.
    Thinking(String),
    /// `redacted_thinking` block — counts `block.data`.
    RedactedThinking(String),
    /// `tool_use` block — counts `name + jsonStringify(input ?? {})`.
    ToolUse { name: String, input: Value },
    /// `image` or `document` block — flat [`IMAGE_MAX_TOKEN_SIZE`].
    Media,
    /// `tool_result` block; `content` is `None` for the absent/empty cases that
    /// `calculateToolResultTokens` short-circuits on.
    ToolResult(Option<ToolResultContent>),
    /// server_tool_use, web_search_tool_result, …: `roughTokenCountEstimation(
    /// jsonStringify(block))`. The caller hands over the serialized block.
    OtherSerialized(String),
}

/// The two shapes a `tool_result.content` can have. `None` is the
/// absent-or-falsy case that `calculateToolResultTokens` short-circuits on
/// (measured: `content: ''` and `content: 0` both estimate to 0, oracle-misc.json
/// `tool_result_edge_shapes`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ToolResultContent {
    Text(String),
    Blocks(Vec<ToolResultInner>),
}

/// One item of an ARRAY-shaped `tool_result.content`.
///
/// This is deliberately a narrower type than [`EstimatorBlock`]: the reduce in
/// `calculateToolResultTokens` (microCompact.ts:148-156) has only three arms —
/// `text`, `image`/`document`, and an implicit `return sum` that DISCARDS
/// anything else. A `thinking` or nested `tool_result` item inside a
/// `tool_result` contributes nothing, which is measured, not inferred:
/// oracle-misc.json `tool_result_edge_shapes.nested_thinking_item` = 0 for 400
/// characters, and `nested_text_plus_unknown` = 14 (the 40-character text only,
/// the 400-character `redacted_thinking` dropped).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ToolResultInner {
    Text(String),
    /// `image` or `document`: flat [`IMAGE_MAX_TOKEN_SIZE`] regardless of
    /// format or size.
    Media,
    /// Any other block type: the reduce's fall-through, worth zero.
    Ignored,
}

/// `calculateToolResultTokens` (microCompact.ts:138).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn calculate_tool_result_tokens(content: &Option<ToolResultContent>) -> i64 {
    match content {
        None => 0,
        Some(ToolResultContent::Text(text)) => rough_token_count(text),
        Some(ToolResultContent::Blocks(blocks)) => blocks.iter().fold(0i64, |total, block| {
            let tokens = match block {
                ToolResultInner::Text(text) => rough_token_count(text),
                ToolResultInner::Media => IMAGE_MAX_TOKEN_SIZE,
                ToolResultInner::Ignored => 0,
            };
            total.saturating_add(tokens)
        }),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn estimator_block_tokens(block: &EstimatorBlock) -> i64 {
    match block {
        EstimatorBlock::Text(text) => rough_token_count(text),
        EstimatorBlock::Thinking(thinking) => rough_token_count(thinking),
        EstimatorBlock::RedactedThinking(data) => rough_token_count(data),
        EstimatorBlock::ToolUse { name, input } => {
            // `block.name + jsonStringify(block.input ?? {})`. serde_json has no
            // `preserve_order`, so object keys come out sorted where legacy
            // keeps insertion order. That reorders characters without adding or
            // removing any, and this path only ever measures LENGTH, so the
            // estimate is unaffected. Pinned by oracle-micro.json `combos`
            // ["tool_use with nested object input"] = 24.
            let serialized = compact_json_stringify(input);
            rough_token_count_utf16_units(
                utf16_length(name).saturating_add(utf16_length(&serialized)),
                4,
            )
        }
        EstimatorBlock::Media => IMAGE_MAX_TOKEN_SIZE,
        EstimatorBlock::ToolResult(content) => calculate_tool_result_tokens(content),
        EstimatorBlock::OtherSerialized(serialized) => rough_token_count(serialized),
    }
}

/// `estimateMessageTokens` (microCompact.ts:164) for one message's content
/// blocks, before the 4/3 pad. The caller drops system/progress/attachment
/// messages and non-array content first — legacy `continue`s past both
/// (measured: oracle-micro.json `combos["progress/attachment message types
/// ignored"] = 0` and `["string-content-ignored"] = 0`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn raw_message_tokens(blocks: &[EstimatorBlock]) -> i64 {
    blocks.iter().fold(0i64, |total, block| {
        total.saturating_add(estimator_block_tokens(block))
    })
}

/// The `Math.ceil(totalTokens * (4 / 3))` pad of `estimateMessageTokens`.
///
/// The multiply is IEEE-754 with `4/3` as a double, and the values are pinned
/// to the measured table at oracle-discriminators.json `jsFloatProbe.table`
/// (k = 0..=24) plus the full sweep at oracle-micro.json `textLengthSweep`
/// (n = 0..=48).
///
/// The double curve happens to agree with exact rational `ceil(4k/3)` for every
/// k in 0..=50,000,000 — measured, oracle-floatcurve.json and p16-equivalence.ts
/// (`divergences: 0`; the first divergence is at 2^52, four orders of magnitude
/// beyond any token count legacy can accumulate). So the two formulations are
/// equivalent over the whole reachable domain and no test can tell them apart.
/// The double is kept because it is what legacy evaluates.
pub fn pad_token_estimate(raw: i64) -> i64 {
    js_ceil(raw as f64 * (4.0 / 3.0)) as i64
}

/// `estimateMessageTokens` (microCompact.ts:164).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn estimate_message_tokens(messages: &[Vec<EstimatorBlock>]) -> i64 {
    let total = messages.iter().fold(0i64, |total, blocks| {
        total.saturating_add(raw_message_tokens(blocks))
    });
    pad_token_estimate(total)
}

/// `JSON.stringify` for the `tool_use.input ?? {}` path: the exact bytes the
/// API layer would see, so a change in how this crate serializes is visible.
pub fn compact_json_stringify(value: &Value) -> String {
    crate::json::stringify_js(value)
}

// ===========================================================================
// microCompact.ts COMPACTABLE_TOOLS + time-based selection
// ===========================================================================

/// `COMPACTABLE_TOOLS` (microCompact.ts:41). Membership is case-sensitive:
/// `read` and `REaD` are NOT compactable, measured by driving the real
/// `microcompactMessages` over 14 tool names and diffing which tool_results it
/// rewrote (oracle-timebased.json `membership_keep0`: with 14 names in
/// encounter order, exactly `t0..t7` cleared — the first nine listed here,
/// minus none, plus `t8` kept).
pub const COMPACTABLE_TOOLS: [&str; 9] = [
    "Read",
    "Bash",
    "PowerShell",
    "Grep",
    "Glob",
    "WebSearch",
    "WebFetch",
    "Edit",
    "Write",
];

pub fn is_compactable_tool(name: &str) -> bool {
    COMPACTABLE_TOOLS.contains(&name)
}

/// `isMainThreadSource` (microCompact.ts:249). `undefined` counts as main
/// thread; anything else must prefix-match `repl_main_thread` so the
/// `repl_main_thread:outputStyle:<style>` variants are included.
pub fn is_main_thread_source(query_source: Option<&str>) -> bool {
    match query_source {
        None => true,
        Some(source) => source.starts_with("repl_main_thread"),
    }
}

/// `TIME_BASED_MC_CONFIG_DEFAULTS` (timeBasedMCConfig.ts:30) — the live
/// resolved default, measured with no GrowthBook override at
/// oracle-timebased.json `no_config_default`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimeBasedMcConfig {
    pub enabled: bool,
    pub gap_threshold_minutes: f64,
    pub keep_recent: i64,
}

pub const TIME_BASED_MC_CONFIG_DEFAULTS: TimeBasedMcConfig = TimeBasedMcConfig {
    enabled: false,
    gap_threshold_minutes: 60.0,
    keep_recent: 5,
};

/// `evaluateTimeBasedTrigger` (microCompact.ts:422), reduced to its predicate.
///
/// `gap_minutes` is `Option` because legacy yields `NaN` when there is no
/// previous assistant message or its timestamp will not parse; `NaN` fails the
/// `Number.isFinite` gate. `requires_explicit_source` is true for the
/// microcompact call site (which passes the caller's `querySource` and must not
/// fire when it is absent — oracle-timebased.json `noSource`).
pub fn time_based_trigger_fires(
    gap_minutes: Option<f64>,
    query_source: Option<&str>,
    requires_explicit_source: bool,
    config: &TimeBasedMcConfig,
) -> bool {
    if !config.enabled {
        return false;
    }
    if requires_explicit_source && query_source.is_none() {
        return false;
    }
    if !is_main_thread_source(query_source) {
        return false;
    }
    let Some(gap) = gap_minutes else {
        return false;
    };
    if !gap.is_finite() {
        return false;
    }
    // Legacy reads `if (gapMinutes < config.gapThresholdMinutes) return null`,
    // so equality fires. `gap` is finite by the check above, so `>=` is exactly
    // the negation of `<` here (no NaN ordering subtlety to preserve).
    gap >= config.gap_threshold_minutes
}

/// The keep/clear split of `maybeTimeBasedMicrocompact` (microCompact.ts:461).
///
/// `compactable_ids` is `collectCompactableToolIds` in encounter order. The
/// most recent `keep_recent` are kept, the rest cleared. `keep_recent` is
/// floored at 1 — legacy notes `slice(-0)` would keep everything — so 0 and
/// negative values both keep exactly one (measured: oracle-timebased.json
/// `membership_keep0`, `membership_keep1` and `membership_keepNeg` are
/// identical, and `single_tool_keep0` clears nothing at all).
///
/// Returns `(keep, clear)` as index ranges into `compactable_ids`, each
/// half-open. `clear` is empty when there is nothing to clear, in which case
/// legacy returns null and leaves the messages untouched.
pub fn split_compactable_by_keep(
    compactable_count: usize,
    keep_recent: i64,
) -> (Vec<usize>, Vec<usize>) {
    let keep = keep_recent.max(1) as usize;
    let keep_from = compactable_count.saturating_sub(keep);
    let clear: Vec<usize> = (0..keep_from).collect();
    let keep_ids: Vec<usize> = (keep_from..compactable_count).collect();
    (keep_ids, clear)
}

/// `TIME_BASED_MC_CLEARED_MESSAGE` (microCompact.ts:36, inlined from
/// `utils/toolResultStorage.ts`). The literal bytes matter: legacy skips a
/// block whose content already equals this string, which is how the
/// `tokensSaved === 0` no-op is reached.
pub const TIME_BASED_MC_CLEARED_MESSAGE: &str = "[Old tool result content cleared]";

/// Whether the already-cleared guard applies: a `tool_result` whose content is
/// exactly `TIME_BASED_MC_CLEARED_MESSAGE` is not cleared again and contributes
/// no saved tokens (microCompact.ts:479).
pub fn is_already_cleared(content: Option<&str>) -> bool {
    content == Some(TIME_BASED_MC_CLEARED_MESSAGE)
}

/// The `tokensSaved === 0` bail of microCompact.ts:494 — the trigger fired but
/// nothing was actually rewritten, so the messages are returned unchanged.
pub fn time_based_compaction_is_noop(tokens_saved: i64, cleared_count: usize) -> bool {
    tokens_saved == 0 || cleared_count == 0
}

// ===========================================================================
// microCompact.ts cached-MC path — the WIRE half that survives this tree
// ===========================================================================
//
// WHAT LEGACY SPECIFIES FOR THIS FEATURE, AND WHAT IS ACTUALLY RECOVERABLE.
//
// Legacy splits "cached microcompact" across four files. Only two of them
// exist in this restored tree, and the one holding the state machine never
// did:
//
//   `src/services/compact/microCompact.ts`        EXISTS. Its cached-MC half
//                                                 (`cachedMicrocompactPath`,
//                                                 `:305-399`, and the
//                                                 `microcompactMessages` entry
//                                                 at `:253`) calls into a module
//                                                 that is not here.
//   `src/services/compact/cachedMCConfig.ts`      EXISTS but is a 3-line stub
//                                                 returning `null`.
//   `src/services/compact/cachedMicrocompact.ts`  ABSENT. Not in the working
//                                                 tree, not in any branch, not
//                                                 in any commit, not in
//                                                 `node_modules`, not in any
//                                                 salvage tarball. Verified with
//                                                 `git log --all -- '*cachedMicrocompact*'`
//                                                 (no output), `git cat-file -e`
//                                                 against every branch, and a
//                                                 repo-wide `find`.
//   `src/constants/betas.ts`                      `CACHE_EDITING_BETA_HEADER`
//                                                 is ABSENT: the only
//                                                 references in the tree are
//                                                 the two that READ it
//                                                 (`claude.ts:1193,1203`), so
//                                                 `cacheEditingBetaHeader` is
//                                                 the literal string
//                                                 `'undefined'` at the one
//                                                 place that pushes it.
//
// So `createCachedMCState`, `getCachedMCConfig`, `registerToolResult`,
// `registerToolMessage`, `getToolResultsToDelete`, `createCacheEditsBlock`,
// `markToolsSentToAPI`, `resetCachedMCState`, `isCachedMicrocompactEnabled` and
// `isModelSupportedForCacheEditing` have NO definition anywhere in this tree.
// Their behaviour is not "unported" — it is UNSPECIFIED here. Re-deriving their
// thresholds (the GrowthBook keys are unknown: only the FIELD NAMES
// `triggerThreshold` / `keepRecent` / `supportedModels` /
// `systemPromptSuggestSummaries` appear, read off a `null`) or their deletion
// ordering would be invention, so none of it is implemented below.
//
// The gate measurement is the load-bearing fact for that decision:
// `feature('CACHED_MICROCOMPACT')` is FALSE in this restore. The maintained
// oracle `.tmp-vim-probe/feature-all-gates.json` records all 87 `feature()`
// literals and this one is falsy, re-measured for this lane (see REPORT.md).
// A false `feature()` means the bundler deletes the guarded block in a BUILT
// artifact, so the state machine is unreachable from a shipped CLI built from
// this tree. The restore retains the source but never retained the module.
//
// WHAT IS REAL, AND HOW FAR PARITY CAN BE CARRIED.
//
// The WIRE-SIDE transforms in `src/services/api/claude.ts` are not behind
// `feature()` at the statement level — they are ordinary functions whose
// arguments come from the gate. `addCacheBreakpoints` (`:3201`) is exported,
// importable under bun in THIS tree, and byte-observable, so it is the only
// part of cached microcompact that has a recoverable specification. It decides
// where a `cache_edits` block lands, how previously-pinned blocks are re-sent,
// how duplicate deletions are collapsed, and which `tool_result` blocks carry a
// `cache_reference`. The functions below are a faithful port of it, pinned to
// `.tmp-r84-probe/oracle-cachebreakpoints{,_2}.json` — real output captured by
// calling the tree's own `addCacheBreakpoints`, not my reading of it.
//
// THAT SAID, NOTHING HERE IS WIRED INTO THE REQUEST PATH, AND DELIBERATELY SO.
// The gate above is FALSE, so `useCachedMC` is false on every legacy call in
// this restore's baseline and `addCacheBreakpoints` returns before either edit
// pass. Enabling the ported transform in `providers.rs` would therefore make
// the Rust CLI send `cache_edits` and `cache_reference` on requests where the
// legacy baseline sends neither — a NEW divergence dressed up as parity. The
// ported code is a pinned specification waiting for a real state machine and a
// real beta header, not a live feature; see the REPORT for what a future round
// needs before it can be wired.
//
// The `cache_reference` marker itself is what the API's cache-editing beta
// resolves a `delete` edit against, so getting its PLACEMENT rule right is the
// whole observable contract on the request side. The header that tells the API
// to honour those blocks is missing (above), which is the explicit boundary:
// [`CacheEditState`] is intentionally absent rather than stubbed, and
// [`apply_cache_edits_to_blocks`] is a pure transform with no caller.

/// One deletion in a `cache_edits` block (`CachedMCEditsBlock.edits`,
/// claude.ts:3191-3192).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CacheEdit {
    /// Always the literal `"delete"` in legacy; kept as a field so an unknown
    /// future edit type round-trips instead of being silently rewritten.
    pub kind: String,
    /// The `tool_use` id whose cached KV entry is being deleted. Legacy writes
    /// `cache_reference: block.tool_use_id`, so this is the same id.
    pub cache_reference: String,
}

impl CacheEdit {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn delete(cache_reference: impl Into<String>) -> Self {
        Self {
            kind: "delete".to_owned(),
            cache_reference: cache_reference.into(),
        }
    }

    /// The wire object, in legacy's key order (`type`, then `cache_reference`).
    pub fn to_json(&self) -> Value {
        serde_json::json!({ "type": self.kind, "cache_reference": self.cache_reference })
    }
}

/// `CachedMCEditsBlock` (claude.ts:3190-3193): the block spliced into a user
/// message's content array.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CacheEditsBlock {
    pub edits: Vec<CacheEdit>,
}

impl CacheEditsBlock {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(edits: Vec<CacheEdit>) -> Self {
        Self { edits }
    }

    /// The wire object. `edits` is serialized in the caller's order — legacy
    /// never sorts, and order is part of the bytes the API hashes.
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "type": "cache_edits",
            "edits": self.edits.iter().map(CacheEdit::to_json).collect::<Vec<_>>(),
        })
    }
}

/// `CachedMCPinnedEdits` (claude.ts:3195-3198): a block bound to the index of
/// the user message it was first spliced into.
///
/// Re-sending a block at its ORIGINAL position is what keeps the cached prefix
/// stable: the edit is a no-op the second time (the entry is already deleted
/// server-side) but moving it would change the prefix and invalidate the cache
/// the edit exists to preserve.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PinnedCacheEdits {
    pub user_message_index: usize,
    pub block: CacheEditsBlock,
}

/// One content block of a wire message, as [`apply_cache_edits_to_blocks`] sees
/// it. Legacy operates on `MessageParam` objects; this is the minimal shape the
/// transform reads — the block's `type` and, for `tool_result`, its
/// `tool_use_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum WireBlock {
    /// Any block the transform does not inspect (text, image, thinking,
    /// tool_use, …), carried through untouched.
    Passthrough(Value),
    /// A `{type:'tool_result', tool_use_id: …}` block. Only these ever receive a
    /// `cache_reference`.
    ToolResult { tool_use_id: String, block: Value },
    /// A `cache_edits` block already present (pinned, or just inserted).
    CacheEdits(CacheEditsBlock),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl WireBlock {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Value {
        match self {
            WireBlock::Passthrough(value) => value.clone(),
            WireBlock::ToolResult { block, .. } => block.clone(),
            WireBlock::CacheEdits(edits) => edits.to_json(),
        }
    }

    /// Classify one already-serialized block. Anything without
    /// `type:"tool_result"` plus a `tool_use_id` is a passthrough, matching
    /// legacy's `isToolResultBlock` (claude.ts:3177-3186), which requires
    /// BOTH keys.
    pub fn from_json(value: Value) -> Self {
        let is_tool_result = value.get("type").and_then(Value::as_str) == Some("tool_result");
        let tool_use_id = value.get("tool_use_id").and_then(Value::as_str);
        match (is_tool_result, tool_use_id) {
            (true, Some(id)) => WireBlock::ToolResult {
                tool_use_id: id.to_owned(),
                block: value,
            },
            _ => WireBlock::Passthrough(value),
        }
    }
}

/// `insertBlockAfterToolResults` (`src/utils/contentArray.ts:21-50`).
///
/// Placement rules, all three measured (oracle cases `on_new`, `d`, `e`):
///  * after the LAST `tool_result`, if any;
///  * otherwise immediately before the last block;
///  * and, when the inserted block would become the final element, a
///    `{type:'text', text:'.'}` continuation is appended — some APIs refuse a
///    prompt ending on non-text content. Legacy pushes the sentinel on the
///    same array, so it appears AFTER the edit.
///
/// Note the asymmetry in the second rule: it is `content.length - 1`, not
/// `content.length`, so the edit is inserted BEFORE the last block rather than
/// appended. Case `e` (a single-element array) therefore puts the edit at index
/// 0 and the continuation after it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn insert_block_after_tool_results(blocks: &mut Vec<WireBlock>, block: WireBlock) {
    let mut last_tool_result: Option<usize> = None;
    for (index, candidate) in blocks.iter().enumerate() {
        if matches!(candidate, WireBlock::ToolResult { .. }) {
            last_tool_result = Some(index);
        }
    }
    match last_tool_result {
        Some(index) => {
            let insert_at = index + 1;
            blocks.insert(insert_at, block);
            if insert_at == blocks.len() - 1 {
                blocks.push(WireBlock::Passthrough(
                    serde_json::json!({ "type": "text", "text": "." }),
                ));
            }
        }
        None => {
            let insert_at = blocks.len().saturating_sub(1);
            blocks.insert(insert_at, block);
        }
    }
}

/// `addCacheBreakpoints`' cached-MC half (claude.ts:3246-3338), factored out of
/// marker placement so it can be driven without a provider.
///
/// Order is load-bearing and is the same order legacy uses:
///  1. Re-insert every pinned edit at `user_message_index`, in the order given,
///     collapsing deletions already claimed by an earlier block (case `b`: a
///     pinned block whose every reference was already claimed is dropped
///     ENTIRELY — not emitted with zero edits).
///  2. Insert new edits into the LAST user message and report the index it
///     landed on, so the caller can pin it there. The block that is pinned is
///     the ORIGINAL (undeduped) block, not the trimmed copy — so a later call
///     re-sends the full set and dedups afresh.
///  3. Only if `enable_prompt_caching`: add `cache_reference` to every
///     `tool_result` in a message STRICTLY BEFORE the last message carrying a
///     `cache_control` marker.
///
/// Returns the index the new edits were pinned to, if any. Legacy performs the
/// `pinCacheEdits` call internally; returning the index keeps this function
/// pure and lets the caller decide whether the global state exists.
///
/// A message whose content is not an array is treated as one text block — the
/// `typeof content === 'string'` arm (claude.ts:3268-3270, 3284-3286), measured
/// as case `e`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn apply_cache_edits_to_blocks(
    messages: &mut [Vec<WireBlock>],
    roles: &[&str],
    enable_prompt_caching: bool,
    use_cached_mc: bool,
    new_edits: Option<&CacheEditsBlock>,
    pinned_edits: &[PinnedCacheEdits],
) -> Option<usize> {
    if !use_cached_mc || roles.len() != messages.len() {
        return None;
    }

    // Claimed references, across BOTH the pinned pass and the new pass. Legacy
    // builds this set before the pinned loop and never clears it, so a deletion
    // already pinned is not repeated by the new block either.
    let mut seen_delete_refs: std::collections::HashSet<String> = std::collections::HashSet::new();

    let dedupe = |block: &CacheEditsBlock,
                  seen: &mut std::collections::HashSet<String>|
     -> CacheEditsBlock {
        // `block.edits.filter(...)`: order within a block is preserved.
        let mut kept = Vec::with_capacity(block.edits.len());
        for edit in &block.edits {
            if seen.contains(&edit.cache_reference) {
                continue;
            }
            seen.insert(edit.cache_reference.clone());
            kept.push(edit.clone());
        }
        CacheEditsBlock::new(kept)
    };

    // 1. Pinned re-insertion.
    for pinned in pinned_edits {
        let Some(content) = messages.get_mut(pinned.user_message_index) else {
            continue;
        };
        // `if (msg && msg.role === 'user')` — a pinned block aimed at an
        // assistant index is skipped, and its references are NOT claimed,
        // because the dedupe happens only once the role check has passed.
        if roles.get(pinned.user_message_index) != Some(&"user") {
            continue;
        }
        let deduped = dedupe(&pinned.block, &mut seen_delete_refs);
        if !deduped.edits.is_empty() {
            insert_block_after_tool_results(content, WireBlock::CacheEdits(deduped));
        }
    }

    // 2. New edits, into the LAST user message.
    let mut pinned_at = None;
    if let Some(new_edits) = new_edits {
        if !messages.is_empty() {
            // The dedupe runs BEFORE the search for the last user message, and
            // its side effect on `seen` happens even when the trimmed block is
            // empty and therefore never inserted (legacy's
            // `if (dedupedNewEdits.edits.length > 0)` guard is INSIDE the
            // length check but the dedupe call itself is above it).
            let deduped = dedupe(new_edits, &mut seen_delete_refs);
            if !deduped.edits.is_empty() {
                for index in (0..messages.len()).rev() {
                    if roles.get(index) != Some(&"user") {
                        continue;
                    }
                    insert_block_after_tool_results(
                        &mut messages[index],
                        WireBlock::CacheEdits(deduped),
                    );
                    // Legacy pins the ORIGINAL block, not `deduped`.
                    pinned_at = Some(index);
                    break;
                }
            }
        }
    }

    // 3. `cache_reference` on tool_results strictly before the last marker.
    if enable_prompt_caching {
        let mut last_cc_message: Option<usize> = None;
        for (index, content) in messages.iter().enumerate() {
            for block in content {
                // `'cache_control' in block` (claude.ts:3313) is a key
                // presence test on the BLOCK, whatever its type. Checking it on
                // the underlying JSON for every variant matters: the marker
                // pass in `addCacheBreakpoints` puts `cache_control` on the
                // last block of the last message, and that block can itself be
                // a `tool_result`. Reading it only off `Passthrough` would miss
                // exactly that case and move the cutoff one message earlier.
                let has_marker = match block {
                    WireBlock::Passthrough(value) => value.get("cache_control").is_some(),
                    WireBlock::ToolResult { block, .. } => block.get("cache_control").is_some(),
                    // A `cache_edits` block is spliced in afterwards and never
                    // carries a marker, so it cannot be the cutoff.
                    WireBlock::CacheEdits(_) => false,
                };
                if has_marker {
                    last_cc_message = Some(index);
                }
            }
        }
        if let Some(last_cc_message) = last_cc_message {
            for index in 0..last_cc_message {
                if roles.get(index) != Some(&"user") {
                    continue;
                }
                for block in messages[index].iter_mut() {
                    if let WireBlock::ToolResult { tool_use_id, block } = block {
                        // `Object.assign({}, block, {cache_reference: id})` —
                        // legacy allocates a new object because blocks may be
                        // shared references there. A `WireBlock` owns its
                        // `Value`, so mutating it in place has the same
                        // observable result and avoids cloning the whole block
                        // (its content can be large) for every tool result.
                        if let Some(object) = block.as_object_mut() {
                            object.insert(
                                "cache_reference".to_owned(),
                                Value::String(tool_use_id.clone()),
                            );
                        }
                    }
                }
            }
        }
    }

    pinned_at
}

/// The two cached-MC gates legacy applies, kept as pure predicates because the
/// config module that supplies their model/enabled inputs is absent (see the
/// section comment).
///
/// They are NOT the same predicate, and the difference is load-bearing:
///
///  * The COMPACTION gate (`microCompact.ts:276-286`) asks
///    `mod.isCachedMicrocompactEnabled() && mod.isModelSupportedForCacheEditing(model)
///    && isMainThreadSource(querySource)` — a PREFIX match, so the
///    `repl_main_thread:outputStyle:<style>` variants qualify.
///  * The WIRE gate (`claude.ts:1681-1684`) is `cachedMCEnabled &&
///    getAPIProvider() === 'firstParty' && options.querySource ===
///    'repl_main_thread'` — STRICT equality against the bare source, so a
///    non-default output style runs compaction (which registers tool results
///    and queues edits) but does NOT send the edits or the beta header. That
///    asymmetry is in legacy; it is reproduced here rather than harmonised,
///    and it is pinned by `cached_mc_wire_gate_is_stricter_than_the_compaction_gate`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn cached_mc_wire_enabled(
    enabled: bool,
    model_supported: bool,
    first_party_provider: bool,
    query_source: Option<&str>,
) -> bool {
    enabled && model_supported && first_party_provider && query_source == Some("repl_main_thread")
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn cached_mc_compaction_enabled(
    enabled: bool,
    model_supported: bool,
    query_source: Option<&str>,
) -> bool {
    enabled && model_supported && is_main_thread_source(query_source)
}

// ===========================================================================
// prompt.ts — the summary prompt (byte-exact, oracle-pinned)
// ===========================================================================
//
// PORTED 2026-10-15. This is the single most user-visible compaction surface:
// every manual `/compact`, every auto-compact, and every partial compact sends
// one of these strings to the model as the final user message. Until this
// section existed, `main.rs::request_compact_summary` sent a short invented
// prompt instead — so the summary quality, the `<analysis>`/`<summary>`
// contract that `session::format_compact_summary` parses, and the transcript
// cache prefix of the forked summarizer call ALL diverged from legacy.
//
// PARITY METHOD: `.tmp-c-compact-probe/p22-prompt.ts` imports the real
// `src/services/compact/prompt.ts` under the pinned bun and captures
// sha256 + UTF-16 length of every public entry point under a grid of
// instruction inputs -> `oracle-prompt.json`. The tests below re-derive those
// hashes; any one-character drift in the embedded text fails the suite.
// The `feature('PROACTIVE')`/`feature('KAIROS')` proactive clause inside
// `getCompactUserSummaryMessage` is a build-time DCE flag (same class as
// `CACHED_MICROCOMPACT`) — permanently absent in this restore, and that
// function already lives in `session.rs` with its measured behavior.

/// `NO_TOOLS_PREAMBLE` (prompt.ts:19). The two em-dashes are U+2014, measured
/// (p22 `utf16len=5581 emdash=2`), NOT the `U+9225` mojibake a PowerShell
/// text pipeline would have produced.
pub const NO_TOOLS_PREAMBLE: &str = r#"CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.

- Do NOT use Read, Bash, Grep, Glob, Edit, Write, or ANY other tool.
- You already have all the context you need in the conversation above.
- Tool calls will be REJECTED and will waste your only turn — you will fail the task.
- Your entire response must be plain text: an <analysis> block followed by a <summary> block.

"#;

/// `BASE_COMPACT_PROMPT` (prompt.ts:61) — template only; the callers prepend
/// [`NO_TOOLS_PREAMBLE`] and append [`NO_TOOLS_TRAILER`].
///
/// The `concat!` shape exists solely to carry two lines that end with a
/// SINGLE TRAILING SPACE in the legacy template (prompt.ts:113
/// `"6. All user messages: "` and prompt.ts:131 `"...in your response. "` —
/// both measured in `.tmp-c-compact-probe/p22-trail.cjs`). Editors and diff
/// tooling trim trailing whitespace, so those spaces live in dedicated `" "`
/// segments instead of the raw strings. The inline tests pin the whole
/// template's sha256 to the oracle, so any drift (including a lost space)
/// fails the suite.
const BASE_COMPACT_PROMPT: &str = concat!(
    r#"Your task is to create a detailed summary of the conversation so far, paying close attention to the user's explicit requests and your previous actions.
This summary should be thorough in capturing technical details, code patterns, and architectural decisions that would be essential for continuing development work without losing context.

Before providing your final summary, wrap your analysis in <analysis> tags to organize your thoughts and ensure you've covered all necessary points. In your analysis process:

1. Chronologically analyze each message and section of the conversation. For each section thoroughly identify:
   - The user's explicit requests and intents
   - Your approach to addressing the user's requests
   - Key decisions, technical concepts and code patterns
   - Specific details like:
     - file names
     - full code snippets
     - function signatures
     - file edits
   - Errors that you ran into and how you fixed them
   - Pay special attention to specific user feedback that you received, especially if the user told you to do something differently.
2. Double-check for technical accuracy and completeness, addressing each required element thoroughly.

Your summary should include the following sections:

1. Primary Request and Intent: Capture all of the user's explicit requests and intents in detail
2. Key Technical Concepts: List all important technical concepts, technologies, and frameworks discussed.
3. Files and Code Sections: Enumerate specific files and code sections examined, modified, or created. Pay special attention to the most recent messages and include full code snippets where applicable and include a summary of why this file read or edit is important.
4. Errors and fixes: List all errors that you ran into, and how you fixed them. Pay special attention to specific user feedback that you received, especially if the user told you to do something differently.
5. Problem Solving: Document problems solved and any ongoing troubleshooting efforts.
6. All user messages: List ALL user messages that are not tool results. These are critical for understanding the users' feedback and changing intent.
7. Pending Tasks: Outline any pending tasks that you have explicitly been asked to work on.
8. Current Work: Describe in detail precisely what was being worked on immediately before this summary request, paying special attention to the most recent messages from both user and assistant. Include file names and code snippets where applicable.
9. Optional Next Step: List the next step that you will take that is related to the most recent work you were doing. IMPORTANT: ensure that this step is DIRECTLY in line with the user's most recent explicit requests, and the task you were working on immediately before this summary request. If your last task was concluded, then only list next steps if they are explicitly in line with the users request. Do not start on tangential requests or really old requests that were already completed without confirming with the user first.
                       If there is a next step, include direct quotes from the most recent conversation showing exactly what task you were working on and where you left off. This should be verbatim to ensure there's no drift in task interpretation.

Here's an example of how your output should be structured:

<example>
<analysis>
[Your thought process, ensuring all points are covered thoroughly and accurately]
</analysis>

<summary>
1. Primary Request and Intent:
   [Detailed description]

2. Key Technical Concepts:
   - [Concept 1]
   - [Concept 2]
   - [...]

3. Files and Code Sections:
   - [File Name 1]
      - [Summary of why this file is important]
      - [Summary of the changes made to this file, if any]
      - [Important Code Snippet]
   - [File Name 2]
      - [Important Code Snippet]
   - [...]

4. Errors and fixes:
    - [Detailed description of error 1]:
      - [How you fixed the error]
      - [User feedback on the error if any]
    - [...]

5. Problem Solving:
   [Description of solved problems and ongoing troubleshooting]

"#,
    // prompt.ts:113 — the legacy line ends with a single space. Carried in a
    // normal literal (the space sits before `\n`, inside the quotes, so
    // trailing-whitespace trimmers cannot reach it).
    "6. All user messages: \n",
    r#"    - [Detailed non tool use user message]
    - [...]

7. Pending Tasks:
   - [Task 1]
   - [Task 2]
   - [...]

8. Current Work:
   [Precise description of current work]

9. Optional Next Step:
   [Optional Next step to take]

</summary>
</example>

Please provide your summary based on the conversation so far, following this structure and ensuring precision and thoroughness in your response."#,
    // prompt.ts:131 — single trailing space, same trimmer hazard as above.
    " ",
    r#"

There may be additional summarization instructions provided in the included context. If so, remember to follow these instructions when creating the above summary. Examples of instructions include:
<example>
## Compact Instructions
When summarizing the conversation focus on typescript code changes and also remember the mistakes you made and how you fixed them.
</example>

<example>
# Summary instructions
When you are using compact - please focus on test output and code changes. Include file reads verbatim.
</example>
"#
);

/// `PARTIAL_COMPACT_PROMPT` (prompt.ts:145) — direction `'from'`: summarize
/// the RECENT tail, earlier context stays verbatim. Note the em-dash after
/// "conversation" (measured at UTF-16 offset 84 of this template).
const PARTIAL_COMPACT_PROMPT: &str = r#"Your task is to create a detailed summary of the RECENT portion of the conversation — the messages that follow earlier retained context. The earlier messages are being kept intact and do NOT need to be summarized. Focus your summary on what was discussed, learned, and accomplished in the recent messages only.

Before providing your final summary, wrap your analysis in <analysis> tags to organize your thoughts and ensure you've covered all necessary points. In your analysis process:

1. Analyze the recent messages chronologically. For each section thoroughly identify:
   - The user's explicit requests and intents
   - Your approach to addressing the user's requests
   - Key decisions, technical concepts and code patterns
   - Specific details like:
     - file names
     - full code snippets
     - function signatures
     - file edits
   - Errors that you ran into and how you fixed them
   - Pay special attention to specific user feedback that you received, especially if the user told you to do something differently.
2. Double-check for technical accuracy and completeness, addressing each required element thoroughly.

Your summary should include the following sections:

1. Primary Request and Intent: Capture the user's explicit requests and intents from the recent messages
2. Key Technical Concepts: List important technical concepts, technologies, and frameworks discussed recently.
3. Files and Code Sections: Enumerate specific files and code sections examined, modified, or created. Include full code snippets where applicable and include a summary of why this file read or edit is important.
4. Errors and fixes: List errors encountered and how they were fixed.
5. Problem Solving: Document problems solved and any ongoing troubleshooting efforts.
6. All user messages: List ALL user messages from the recent portion that are not tool results.
7. Pending Tasks: Outline any pending tasks from the recent messages.
8. Current Work: Describe precisely what was being worked on immediately before this summary request.
9. Optional Next Step: List the next step related to the most recent work. Include direct quotes from the most recent conversation.

Here's an example of how your output should be structured:

<example>
<analysis>
[Your thought process, ensuring all points are covered thoroughly and accurately]
</analysis>

<summary>
1. Primary Request and Intent:
   [Detailed description]

2. Key Technical Concepts:
   - [Concept 1]
   - [Concept 2]

3. Files and Code Sections:
   - [File Name 1]
      - [Summary of why this file is important]
      - [Important Code Snippet]

4. Errors and fixes:
    - [Error description]:
      - [How you fixed it]

5. Problem Solving:
   [Description]

6. All user messages:
    - [Detailed non tool use user message]

7. Pending Tasks:
   - [Task 1]

8. Current Work:
   [Precise description of current work]

9. Optional Next Step:
   [Optional Next step to take]

</summary>
</example>

Please provide your summary based on the RECENT messages only (after the retained earlier context), following this structure and ensuring precision and thoroughness in your response.
"#;

/// `PARTIAL_COMPACT_UP_TO_PROMPT` (prompt.ts:208) — direction `'up_to'`:
/// summary will PRECEDE kept newer messages, so it re-words sections 8/9.
const PARTIAL_COMPACT_UP_TO_PROMPT: &str = r#"Your task is to create a detailed summary of this conversation. This summary will be placed at the start of a continuing session; newer messages that build on this context will follow after your summary (you do not see them here). Summarize thoroughly so that someone reading only your summary and then the newer messages can fully understand what happened and continue the work.

Before providing your final summary, wrap your analysis in <analysis> tags to organize your thoughts and ensure you've covered all necessary points. In your analysis process:

1. Chronologically analyze each message and section of the conversation. For each section thoroughly identify:
   - The user's explicit requests and intents
   - Your approach to addressing the user's requests
   - Key decisions, technical concepts and code patterns
   - Specific details like:
     - file names
     - full code snippets
     - function signatures
     - file edits
   - Errors that you ran into and how you fixed them
   - Pay special attention to specific user feedback that you received, especially if the user told you to do something differently.
2. Double-check for technical accuracy and completeness, addressing each required element thoroughly.

Your summary should include the following sections:

1. Primary Request and Intent: Capture the user's explicit requests and intents in detail
2. Key Technical Concepts: List important technical concepts, technologies, and frameworks discussed.
3. Files and Code Sections: Enumerate specific files and code sections examined, modified, or created. Include full code snippets where applicable and include a summary of why this file read or edit is important.
4. Errors and fixes: List errors encountered and how they were fixed.
5. Problem Solving: Document problems solved and any ongoing troubleshooting efforts.
6. All user messages: List ALL user messages that are not tool results.
7. Pending Tasks: Outline any pending tasks.
8. Work Completed: Describe what was accomplished by the end of this portion.
9. Context for Continuing Work: Summarize any context, decisions, or state that would be needed to understand and continue the work in subsequent messages.

Here's an example of how your output should be structured:

<example>
<analysis>
[Your thought process, ensuring all points are covered thoroughly and accurately]
</analysis>

<summary>
1. Primary Request and Intent:
   [Detailed description]

2. Key Technical Concepts:
   - [Concept 1]
   - [Concept 2]

3. Files and Code Sections:
   - [File Name 1]
      - [Summary of why this file is important]
      - [Important Code Snippet]

4. Errors and fixes:
    - [Error description]:
      - [How you fixed it]

5. Problem Solving:
   [Description]

6. All user messages:
    - [Detailed non tool use user message]

7. Pending Tasks:
   - [Task 1]

8. Work Completed:
   [Description of what was accomplished]

9. Context for Continuing Work:
   [Key context, decisions, or state needed to continue the work]

</summary>
</example>

Please provide your summary following this structure, ensuring precision and thoroughness in your response.
"#;

/// `NO_TOOLS_TRAILER` (prompt.ts:269).
pub const NO_TOOLS_TRAILER: &str = r#"

REMINDER: Do NOT call any tools. Respond with plain text only — an <analysis> block followed by a <summary> block. Tool calls will be rejected and you will fail the task."#;

/// Which partial-compact template to use (`PartialCompactDirection`,
/// types/message.ts; prompt.ts:274-291).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartialCompactDirection {
    /// Summarize the recent tail, keep the earlier prefix verbatim (default).
    From,
    /// Summarize the prefix, keep the newer tail after the summary.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    UpTo,
}

/// JS `String.prototype.trim() === ''` test for the instructions gate.
fn instructions_present(instructions: Option<&str>) -> bool {
    matches!(instructions, Some(text) if !text.trim().is_empty())
}

/// `getCompactPrompt` (prompt.ts:293). Empty or whitespace-only custom
/// instructions are dropped entirely — measured: `undefined`, `""`, `"   "`
/// and `"\n"` all hash to `9d7862be…` in oracle-prompt.json, i.e. the
/// "Additional Instructions" block never appears for them.
pub fn get_compact_prompt(custom_instructions: Option<&str>) -> String {
    let mut prompt =
        String::with_capacity(NO_TOOLS_PREAMBLE.len() + BASE_COMPACT_PROMPT.len() + 64);
    prompt.push_str(NO_TOOLS_PREAMBLE);
    prompt.push_str(BASE_COMPACT_PROMPT);
    if instructions_present(custom_instructions) {
        prompt.push_str("\n\nAdditional Instructions:\n");
        prompt.push_str(custom_instructions.unwrap_or_default());
    }
    prompt.push_str(NO_TOOLS_TRAILER);
    prompt
}

/// `getPartialCompactPrompt` (prompt.ts:274). The `direction` parameter
/// defaults to `'from'` in legacy; `UpTo` selects the different template that
/// ends in the "Context for Continuing Work" sections.
pub fn get_partial_compact_prompt(
    custom_instructions: Option<&str>,
    direction: PartialCompactDirection,
) -> String {
    let template = match direction {
        PartialCompactDirection::From => PARTIAL_COMPACT_PROMPT,
        PartialCompactDirection::UpTo => PARTIAL_COMPACT_UP_TO_PROMPT,
    };
    let mut prompt = String::with_capacity(NO_TOOLS_PREAMBLE.len() + template.len() + 64);
    prompt.push_str(NO_TOOLS_PREAMBLE);
    prompt.push_str(template);
    if instructions_present(custom_instructions) {
        prompt.push_str("\n\nAdditional Instructions:\n");
        prompt.push_str(custom_instructions.unwrap_or_default());
    }
    prompt.push_str(NO_TOOLS_TRAILER);
    prompt
}

// ===========================================================================
// compact.ts — pure shapes: error texts, post-compact assembly, PTL retry
// ===========================================================================

/// `ERROR_MESSAGE_PROMPT_TOO_LONG` (compact.ts:293).
pub const ERROR_MESSAGE_PROMPT_TOO_LONG: &str =
    "Conversation too long. Press esc twice to go up a few messages and try again.";
/// `ERROR_MESSAGE_INCOMPLETE_RESPONSE` (compact.ts:296).
pub const ERROR_MESSAGE_INCOMPLETE_RESPONSE: &str =
    "Compaction interrupted · This may be due to network issues — please try again.";
/// The no-text throw of `compactConversation` (compact.ts:504-506) and
/// `partialCompactConversation` (:906-908): the summary response carried no
/// valid text content. Verbatim legacy copy, for the empty-summary guard.
pub const ERROR_MESSAGE_NO_SUMMARY: &str =
    "Failed to generate conversation summary - response did not contain valid text content";

/// The display text legacy's compaction callers throw when the summary
/// request fails, for the two failure classes this transport surfaces as
/// `Err` rather than as synthetic assistant text:
///
/// * prompt-too-long after the head-drop retry is exhausted
///   (`compactConversation` compact.ts:477, `partialCompactConversation`
///   :886) -> [`ERROR_MESSAGE_PROMPT_TOO_LONG`].
/// * a stream/transport failure that ended the summary request before any
///   text (`streamCompactSummary` compact.ts:1388-1392) ->
///   [`ERROR_MESSAGE_INCOMPLETE_RESPONSE`].
///
/// `None` means the error is neither class; legacy rethrows the raw error
/// (compact.ts:756) and the caller keeps its own rendering.
pub fn compact_summary_failure_text(error: &anyhow::Error) -> Option<&'static str> {
    if error
        .downcast_ref::<crate::api::ProviderError>()
        .is_some_and(|provider| provider.prompt_too_long().is_some())
    {
        return Some(ERROR_MESSAGE_PROMPT_TOO_LONG);
    }
    if crate::api::legacy_api_error_text_from_error(error).is_some() {
        return Some(ERROR_MESSAGE_INCOMPLETE_RESPONSE);
    }
    None
}

/// `MAX_PTL_RETRIES` (compact.ts:227).
pub const MAX_PTL_RETRIES: i64 = 3;

/// `POST_COMPACT_MAX_FILES_TO_RESTORE` (compact.ts:122).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POST_COMPACT_MAX_FILES_TO_RESTORE: i64 = 5;
/// `POST_COMPACT_TOKEN_BUDGET` (compact.ts:123).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POST_COMPACT_TOKEN_BUDGET: i64 = 50_000;
/// `POST_COMPACT_MAX_TOKENS_PER_FILE` (compact.ts:124).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POST_COMPACT_MAX_TOKENS_PER_FILE: i64 = 5_000;
/// `POST_COMPACT_MAX_TOKENS_PER_SKILL` (compact.ts:129).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POST_COMPACT_MAX_TOKENS_PER_SKILL: i64 = 5_000;
/// `POST_COMPACT_SKILLS_TOKEN_BUDGET` (compact.ts:130).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POST_COMPACT_SKILLS_TOKEN_BUDGET: i64 = 25_000;

/// `mergeHookInstructions` (compact.ts:374). User instructions come first;
/// empty strings normalize away.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn merge_hook_instructions(
    user_instructions: Option<&str>,
    hook_instructions: Option<&str>,
) -> Option<String> {
    let hook = hook_instructions.filter(|text| !text.is_empty());
    match (user_instructions.filter(|text| !text.is_empty()), hook) {
        (Some(user), None) => Some(user.to_owned()),
        (None, Some(hook)) => Some(hook.to_owned()),
        (Some(user), Some(hook)) => Some(format!("{user}\n\n{hook}")),
        (None, None) => None,
    }
}

/// `buildPostCompactMessages` order (compact.ts:330): boundary marker, summary
/// messages, kept messages, attachments, hook results. Expresses the index
/// layout (which section each message index belongs to) rather than the
/// messages themselves, so callers with any message type can use it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PostCompactSectionSizes {
    pub boundary: usize,
    pub summary: usize,
    pub keep: usize,
    pub attachments: usize,
    pub hook_results: usize,
}

impl PostCompactSectionSizes {
    /// `buildPostCompactMessages(result).length` — the fixed order of the
    /// five sections compact.ts:330-338 concatenates.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn total(&self) -> usize {
        self.boundary
            .saturating_add(self.summary)
            .saturating_add(self.keep)
            .saturating_add(self.attachments)
            .saturating_add(self.hook_results)
    }
}

// ===========================================================================
// apiMicrocompact.ts — the context_management request body shape
// ===========================================================================

/// `DEFAULT_MAX_INPUT_TOKENS` (apiMicrocompact.ts:16).
pub const API_MC_DEFAULT_MAX_INPUT_TOKENS: i64 = 180_000;
/// `DEFAULT_TARGET_INPUT_TOKENS` (apiMicrocompact.ts:17).
pub const API_MC_DEFAULT_TARGET_INPUT_TOKENS: i64 = 40_000;

/// `TOOLS_CLEARABLE_RESULTS` (apiMicrocompact.ts:19-26) and
/// `TOOLS_CLEARABLE_USES` (apiMicrocompact.ts:28-32), resolved from the tool
/// name constants: SHELL_TOOL_NAMES = ["Bash","PowerShell"]
/// (shellToolUtils.ts:6), Glob, Grep, Read, WebFetch, WebSearch;
/// Edit, Write, NotebookEdit. Encounter order is load-bearing: the array is
/// serialized into the API request body.
pub fn api_mc_tools_clearable_results() -> &'static [&'static str] {
    &[
        "Bash",
        "PowerShell",
        "Glob",
        "Grep",
        "Read",
        "WebFetch",
        "WebSearch",
    ]
}

pub fn api_mc_tools_clearable_uses() -> &'static [&'static str] {
    &["Edit", "Write", "NotebookEdit"]
}

/// Legacy env pattern `process.env.X ? parseInt(X) : DEFAULT` for the
/// apiMicrocompact thresholds. JS truthiness: only `None` (undefined) and the
/// empty string are falsy — `"0"` is truthy and yields 0. Radix-less
/// `parseInt` accepts the `0x`/`0X` hex prefix (unlike the radix-10 variant
/// used by the autoCompact overrides), and a non-numeric string yields `NaN`
/// which legacy then serializes as JSON `null` — kept as `f64::NAN` here so
/// `json!` reproduces the same `null`.
fn api_mc_parse_int_env(raw: Option<&str>, default: i64) -> f64 {
    let Some(text) = raw else {
        return default as f64;
    };
    if text.is_empty() {
        return default as f64;
    }
    let trimmed = js_trim_start(text);
    let bytes = trimmed.as_bytes();
    let mut index = 0usize;
    let mut negative = false;
    match bytes.first() {
        Some(b'+') => index = 1,
        Some(b'-') => {
            negative = true;
            index = 1;
        }
        _ => {}
    }
    let (digits_start, radix) =
        if trimmed[index..].starts_with("0x") || trimmed[index..].starts_with("0X") {
            (index + 2, 16usize)
        } else {
            (index, 10usize)
        };
    let mut value: f64 = 0.0;
    let mut digits = 0usize;
    for byte in &bytes[digits_start.min(bytes.len())..] {
        let digit = match (radix, byte) {
            (10, b'0'..=b'9') => Some((byte - b'0') as f64),
            (16, b'0'..=b'9') => Some((byte - b'0') as f64),
            (16, b'a'..=b'f') => Some((byte - b'a' + 10) as f64),
            (16, b'A'..=b'F') => Some((byte - b'A' + 10) as f64),
            _ => None,
        };
        let Some(d) = digit else {
            break;
        };
        value = value * radix as f64 + d;
        digits += 1;
    }
    if digits == 0 {
        return f64::NAN;
    }
    if negative { -value } else { value }
}

/// JS `JSON.stringify` number emission: integral doubles serialize WITHOUT a
/// decimal point (`180000`, not `180000.0`), and `NaN` serializes as the
/// literal `null`. serde_json would emit `180000.0` for an f64, so the wire
/// bytes must be normalized through this before embedding in the request.
fn js_number_to_json(value: f64) -> Value {
    if value.is_nan() || value.is_infinite() {
        // JSON.stringify(NaN) and JSON.stringify(Infinity) are both "null".
        return Value::Null;
    }
    if value.fract() == 0.0 && value.abs() < (i64::MAX as f64) {
        return Value::from(value as i64);
    }
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// `getAPIContextManagement` (apiMicrocompact.ts:64): builds the
/// `context_management` request body legacy sends on the messages API, or
/// `None` when it would be empty (legacy returns `undefined`, which the API
/// layer omits). Pure — env and user-type inputs are parameters.
///
/// * `has_thinking && !is_redact_thinking_active` pushes the
///   `clear_thinking_20251015` strategy FIRST, with `keep: "all"` normally or
///   `{"type":"thinking_turns","value":1}` when `clear_all_thinking`
///   (the >1h-idle cache-miss latch).
/// * Tool-clearing strategies are `USER_TYPE=ant` only and need
///   `USE_API_CLEAR_TOOL_RESULTS` / `USE_API_CLEAR_TOOL_USES` truthy.
/// * Both clearing branches read `API_MAX_INPUT_TOKENS` /
///   `API_TARGET_INPUT_TOKENS` with `parseInt` semantics and compute
///   `clear_at_least = trigger - keep`.
pub fn api_context_management(
    has_thinking: bool,
    is_redact_thinking_active: bool,
    clear_all_thinking: bool,
    user_type_ant: bool,
    use_clear_tool_results: bool,
    use_clear_tool_uses: bool,
    max_input_override: Option<&str>,
    target_input_override: Option<&str>,
) -> Option<Value> {
    let mut strategies: Vec<Value> = Vec::new();

    if has_thinking && !is_redact_thinking_active {
        strategies.push(if clear_all_thinking {
            serde_json::json!({
                "type": "clear_thinking_20251015",
                "keep": { "type": "thinking_turns", "value": 1 }
            })
        } else {
            serde_json::json!({
                "type": "clear_thinking_20251015",
                "keep": "all"
            })
        });
    }

    if !user_type_ant {
        return if strategies.is_empty() {
            None
        } else {
            Some(serde_json::json!({ "edits": strategies }))
        };
    }

    if !use_clear_tool_results && !use_clear_tool_uses {
        return if strategies.is_empty() {
            None
        } else {
            Some(serde_json::json!({ "edits": strategies }))
        };
    }

    if use_clear_tool_results {
        let trigger = api_mc_parse_int_env(max_input_override, API_MC_DEFAULT_MAX_INPUT_TOKENS);
        let keep = api_mc_parse_int_env(target_input_override, API_MC_DEFAULT_TARGET_INPUT_TOKENS);
        strategies.push(serde_json::json!({
            "type": "clear_tool_uses_20250919",
            "trigger": { "type": "input_tokens", "value": js_number_to_json(trigger) },
            "clear_at_least": {
                "type": "input_tokens",
                "value": js_number_to_json(trigger - keep)
            },
            "clear_tool_inputs": api_mc_tools_clearable_results(),
        }));
    }

    if use_clear_tool_uses {
        let trigger = api_mc_parse_int_env(max_input_override, API_MC_DEFAULT_MAX_INPUT_TOKENS);
        let keep = api_mc_parse_int_env(target_input_override, API_MC_DEFAULT_TARGET_INPUT_TOKENS);
        strategies.push(serde_json::json!({
            "type": "clear_tool_uses_20250919",
            "trigger": { "type": "input_tokens", "value": js_number_to_json(trigger) },
            "clear_at_least": {
                "type": "input_tokens",
                "value": js_number_to_json(trigger - keep)
            },
            "exclude_tools": api_mc_tools_clearable_uses(),
        }));
    }

    if strategies.is_empty() {
        None
    } else {
        Some(serde_json::json!({ "edits": strategies }))
    }
}

// ===========================================================================
// Runtime integration helpers for `ask_rich` / session compaction
// ===========================================================================

fn is_env_truthy(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// `isAutoCompactEnabled` (`src/services/compact/autoCompact.ts:144-155`).
pub fn is_auto_compact_enabled(
    disable_compact_env: Option<&str>,
    disable_auto_compact_env: Option<&str>,
    config_auto_compact_enabled: Option<bool>,
) -> bool {
    if is_env_truthy(disable_compact_env) || is_env_truthy(disable_auto_compact_env) {
        return false;
    }
    config_auto_compact_enabled.unwrap_or(true)
}

/// Process-level `isAutoCompactEnabled` consulting `DISABLE_COMPACT`,
/// `DISABLE_AUTO_COMPACT`, and global config `autoCompactEnabled`.
pub fn is_auto_compact_enabled_for_process() -> bool {
    let disable_compact = std::env::var("DISABLE_COMPACT").ok();
    let disable_auto = std::env::var("DISABLE_AUTO_COMPACT").ok();
    let config_enabled = crate::config::SettingsPaths::resolve()
        .ok()
        .map(|paths| {
            let defaults = crate::config::default_global_config();
            let file = paths.codeness_home.join("config.json");
            let backup = paths.codeness_home.join("backups");
            crate::config::load_global_config(&file, &defaults, &backup, 0).config
        })
        .and_then(|val| val.get("autoCompactEnabled").and_then(Value::as_bool));
    is_auto_compact_enabled(
        disable_compact.as_deref(),
        disable_auto.as_deref(),
        config_enabled,
    )
}

/// `getContextWindowForModel` (`src/utils/context.ts:104-140`).
///
/// `CLAUDE_CODE_MAX_CONTEXT_TOKENS` is an explicit user declaration of the
/// deployment's real window, so it is honoured for every user — legacy gated
/// it behind `USER_TYPE=ant`, which made a 1M-window gateway/custom model
/// (unknown to the catalog, so the 200k conservative default applied) read
/// as 200k no matter what the user configured. The `[<n>]`/`[<n>k]`/`[<n>m]`
/// suffix remains the per-model spelling of the same declaration.
pub fn model_context_window(model: &str) -> Option<i64> {
    model_context_window_for_deployment(model, None)
}

/// Resolve a context window in the context of the selected provider deployment.
///
/// Live sessions must pass their origin here: two gateways can expose the same
/// model id with different limits, so a process-wide model-only lookup is only
/// a compatibility fallback for callers without a resolved deployment.
pub(crate) fn model_context_window_for_deployment(
    model: &str,
    origin: Option<&str>,
) -> Option<i64> {
    // (`CLAUDE_CODE_AUTO_COMPACT_WINDOW` is read in the unknown-id fallback
    // below; it is a clamp for known models and a declaration for unknown
    // ones.)
    // The declaration raises the window; it cannot hide a model's published
    // one. Hosts and stale global profiles commonly export the conservative
    // `200000` default, and treating that as authoritative is exactly the
    // "the model is 1M but the app reads 200k" defect: every catalog and
    // deployment fact was discarded before it was even consulted. A user who
    // really wants to cap the working window has
    // `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, which clamps the compaction budget
    // without rewriting the model's capacity.
    let declared = std::env::var("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
        .ok()
        .and_then(|raw| js_parse_int_radix10(&raw))
        .filter(|value| *value > 0);
    let disable_1m = std::env::var("CLAUDE_CODE_DISABLE_1M_CONTEXT").ok();
    // A deployment that published its own window outranks the catalogue: the
    // catalogue describes a FAMILY (`gpt-4.1`, `claude-opus-4-6`), while a
    // gateway id like `scnet/SCNet-Max` is an opaque deployment whose real
    // window only its `/models` row knows. The suffix is the user's own
    // per-model spelling and comes first.
    let known_published = if is_env_truthy(disable_1m.as_deref()) {
        None
    } else {
        crate::model_tiers::context_suffix_tokens(model)
            .and_then(|tokens| i64::try_from(tokens).ok())
    }
    .or_else(|| {
        crate::deployment_limits::context_window_for(origin, model)
            .and_then(|tokens| i64::try_from(tokens).ok())
    })
    // Provider-agnostic: the caller only has a model id, and the table knows
    // which scope owns it. Querying the Anthropic scope alone made every
    // OpenAI model read the 200k default instead of its window.
    //
    // `lookup_any_known` (not `lookup_any`) is deliberate: the latter also
    // matches ids the table does not ship and returns the conservative default
    // descriptor, which would hide the "the deployment is unknown, so trust the
    // user's declaration" branch below.
    .or_else(|| {
        crate::model_catalog::catalog()
            .lookup_any_known(model)
            .map(|descriptor| descriptor.context_window as i64)
    });
    let published = known_published.or_else(auto_compact_declared_window);
    match (declared, published) {
        (Some(declared), None) => Some(declared),
        (None, None) => None,
        // `200000` is the conservative default that hosts and stale global
        // profiles export. When the model publishes any other window, the
        // published fact wins: a 1M model must not read 200k, and a 128k
        // model (gpt-4o) must not be inflated to 200k either.
        (Some(200_000), Some(published)) if published != 200_000 => Some(published),
        // Any other explicit declaration is the user's real-window override,
        // including raising an unknown gateway model to 1M.
        (Some(declared), Some(_)) => Some(declared),
        (None, Some(published)) => Some(published),
    }
}

/// The user's declared working window, used only when nothing else knows the
/// model.
///
/// `CLAUDE_CODE_AUTO_COMPACT_WINDOW` is documented as a clamp on the compaction
/// budget, and that is how known models use it. For an id neither the
/// catalogue nor a deployment `/models` row describes, the same variable is the
/// only number the user can give the CLI at all, so it doubles as the
/// declaration of the deployment's real capacity. It never raises a model the
/// catalogue or a deployment already described — those paths win first.
fn auto_compact_declared_window() -> Option<i64> {
    std::env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .ok()
        .and_then(|raw| js_parse_int_radix10(&raw))
        .filter(|value| *value > 0)
}

/// `getModelMaxOutputTokens` (`src/utils/context.ts:197-258`): the model's
/// `(default, upperLimit)` for `max_tokens`.
///
/// Phase 2: the descriptor table is authoritative. An id it does not know gets
/// the custom-deployment default (`128_000`, `128_000`). The old canonical-name table is
/// retained under `cfg(test)` as the differential oracle; production no longer
/// re-derives a family from the id's spelling.
pub fn model_output_token_limits(model: &str) -> (i64, i64) {
    model_output_token_limits_for_deployment(model, None)
}

/// Resolve output limits for one selected deployment, avoiding model-id-only
/// global state when multiple gateways serve the same id concurrently.
pub(crate) fn model_output_token_limits_for_deployment(
    model: &str,
    origin: Option<&str>,
) -> (i64, i64) {
    // Provider-agnostic for the same reason as [`model_context_window`]: the
    // caller only has an id, and an id is unambiguous within the table. This
    // also lets a router-qualified (`anthropic/claude-opus-4-6`) spelling reach
    // the bare id's real defaults instead of the conservative fall-through.
    let descriptor = crate::model_catalog::catalog().lookup_any(model);
    // A deployment's published ceiling bounds the family default: requesting
    // more than the gateway accepts is a hard 400 on every turn, so the smaller
    // of the two wins. The default stays the family value unless the
    // deployment publishes an even smaller one.
    let published = crate::deployment_limits::max_output_for(origin, model)
        .and_then(|tokens| i64::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0);
    let default = descriptor.max_output_default as i64;
    let upper = descriptor.max_output_upper as i64;
    match published {
        Some(cap) => (default.min(cap), upper.min(cap)),
        None => (default, upper),
    }
}

/// The thinking-budget ceiling (`thinking_parameters`' `upper_limit`,
/// `src/utils/thinking.ts`).
///
/// The catalog descriptor is authoritative; an unknown id gets the provider's
/// custom-deployment ceiling (`128_000`). `providers.rs` reads the same descriptor field
/// directly on the request path; this helper is the compact-side seam for
/// callers that need the ceiling without a request body.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn model_thinking_budget_upper(model: &str) -> u64 {
    crate::model_catalog::catalog()
        .lookup(model, crate::api::ProviderKind::Anthropic)
        .thinking_budget_upper
}

/// `getMaxOutputTokensForModel` (`src/services/api/claude.ts:3538-3558`).
///
/// The 8k slot-reservation cap is gated on `isMaxTokensCapEnabled()` —
/// GrowthBook `tengu_otk_slot_v1`, default `false` (`claude.ts:3494-3497`) — so
/// it does not apply and the default is the model's own.
pub fn model_max_output_tokens(model: &str) -> i64 {
    model_max_output_tokens_for_deployment(model, None)
}

pub(crate) fn model_max_output_tokens_for_deployment(model: &str, origin: Option<&str>) -> i64 {
    max_output_tokens_with_env_for_deployment(
        model,
        std::env::var("CLAUDE_CODE_MAX_OUTPUT_TOKENS")
            .ok()
            .as_deref(),
        origin,
    )
}

/// [`model_max_output_tokens`] with the `CLAUDE_CODE_MAX_OUTPUT_TOKENS` value
/// passed in. `validateBoundedIntEnvVar` (`src/utils/envValidation.ts:9-38`): an
/// absent or empty value is the default (`!value`), one that does not parse or
/// is `<= 0` is the default, and one above the model's upper limit is capped to
/// it.
pub fn max_output_tokens_with_env(model: &str, env: Option<&str>) -> i64 {
    max_output_tokens_with_env_for_deployment(model, env, None)
}

pub(crate) fn max_output_tokens_with_env_for_deployment(
    model: &str,
    env: Option<&str>,
    origin: Option<&str>,
) -> i64 {
    let (default, upper_limit) = model_output_token_limits_for_deployment(model, origin);
    match env {
        None | Some("") => default,
        Some(raw) => match js_parse_int_radix10(raw) {
            Some(parsed) if parsed > 0 => parsed.min(upper_limit),
            _ => default,
        },
    }
}

/// The shared live input budget for token attachments, warnings and compaction.
/// Clamp the working window first. A gateway may publish a window alone and
/// inherit a much larger family output allowance. Reserve at most a quarter
/// for the summary, following the gateway's window-derived output allowance.
pub(crate) fn effective_context_window_for_deployment(
    model: &str,
    origin: Option<&str>,
) -> Option<i64> {
    let capacity = model_context_window_for_deployment(model, origin).filter(|n| *n > 0)?;
    let window = auto_compact_declared_window().map_or(capacity, |cap| capacity.min(cap));
    let output = model_max_output_tokens_for_deployment(model, origin);
    Some(effective_context_window_size(
        window,
        output.min(window / 4),
        None,
    ))
}

/// Leave at least half the remaining budget usable at each buffer boundary.
/// Even a one-token window has a positive trigger and starts at 100% free.
fn subtract_live_buffer(available: i64, buffer: i64) -> i64 {
    available - buffer.min(available / 2)
}

fn live_auto_compact_threshold(effective: i64) -> i64 {
    let threshold = subtract_live_buffer(effective, AUTOCOMPACT_BUFFER_TOKENS);
    let percent_override = std::env::var("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE").ok();
    // A valid fractional percentage can round down to zero on a small window.
    apply_percent_override(effective, threshold, percent_override.as_deref()).max(1)
}

/// Process-level warning state using the same working window as the live loop.
#[allow(dead_code)]
pub fn warning_state_for_process(
    token_usage: i64,
    model: &str,
    auto_compact_enabled: bool,
) -> TokenWarningState {
    let Some(effective) = effective_context_window_for_deployment(model, None) else {
        return TokenWarningState {
            percent_left: f64::NAN,
            is_above_warning_threshold: false,
            is_above_error_threshold: false,
            is_above_auto_compact_threshold: false,
            is_at_blocking_limit: false,
        };
    };
    let blocking_override = std::env::var("CLAUDE_CODE_BLOCKING_LIMIT_OVERRIDE")
        .ok()
        .and_then(|raw| js_parse_int_radix10(&raw));
    warning_state_from_thresholds(
        token_usage,
        effective,
        auto_compact_enabled.then(|| live_auto_compact_threshold(effective)),
        blocking_override,
        subtract_live_buffer,
    )
}

/// Count tokens in a `ToolResult`, handling both `content` string and `content_blocks` array.
/// Mirrors the token counting logic from `calculate_tool_result_tokens` and
/// `tool_result_budget.rs:233-258`.
fn count_tool_result_tokens(result: &crate::tools::ToolResult) -> i64 {
    match &result.content_blocks {
        Some(blocks) => blocks.iter().fold(0i64, |total, block| {
            let tokens = match block.get("type").and_then(Value::as_str) {
                Some("text") => block
                    .get("text")
                    .and_then(Value::as_str)
                    .map_or(0, rough_token_count),
                Some("image" | "document") => IMAGE_MAX_TOKEN_SIZE,
                _ => 0,
            };
            total.saturating_add(tokens)
        }),
        None => rough_token_count(&result.content),
    }
}

/// Return the padded token estimate (`estimateMessageTokens`) of a live
/// `RichMessage` slice.
///
/// This walks the blocks directly instead of first converting them into owned
/// [`EstimatorBlock`] clones: the estimator only ever reads `&str`/`&Value`, and
/// for a long conversation the conversion copied every text body, thinking
/// body and tool input on every estimate. The per-block arithmetic is the same
/// [`estimator_block_tokens`] applies, including the zero contribution of
/// `ToolReferences` and `InstructionAttachment` blocks.
pub fn estimate_rich_messages_tokens(messages: &[crate::api::RichMessage]) -> i64 {
    estimate_rich_message_iter_tokens(
        messages
            .iter()
            .filter(|msg| matches!(msg.role.as_str(), "user" | "assistant")),
    )
}

/// Estimate a complete request, including system messages, without copying its
/// history. Unknown roles remain excluded, as in the transcript estimator.
pub fn estimate_request_messages_tokens(messages: &[crate::api::RichMessage]) -> i64 {
    estimate_rich_message_iter_tokens(
        messages
            .iter()
            .filter(|msg| matches!(msg.role.as_str(), "user" | "assistant" | "system")),
    )
}

fn estimate_rich_message_iter_tokens<'a>(
    messages: impl Iterator<Item = &'a crate::api::RichMessage>,
) -> i64 {
    use crate::api::ContentBlock;

    let total = messages.fold(0i64, |total, msg| {
        let message_tokens = msg.content.iter().fold(0i64, |total, block| {
            let tokens = match block {
                ContentBlock::ResponsesReasoning(item) => item.estimated_serialized_tokens(),
                ContentBlock::Text(text) => rough_token_count(text),
                ContentBlock::Reasoning(thinking) | ContentBlock::Thinking { thinking, .. } => {
                    rough_token_count(thinking)
                }
                ContentBlock::RedactedThinking { data } => rough_token_count(data),
                ContentBlock::Image(_) | ContentBlock::Document { .. } => IMAGE_MAX_TOKEN_SIZE,
                ContentBlock::ToolUse(call) => {
                    let serialized = compact_json_stringify(&call.input);
                    rough_token_count_utf16_units(
                        utf16_length(&call.name).saturating_add(utf16_length(&serialized)),
                        4,
                    )
                }
                // `Some(Text)` and the empty-content `None` arm both round
                // the string length; the empty string is 0 either way.
                ContentBlock::ToolResult(result) => count_tool_result_tokens(result),
                ContentBlock::ToolReferences { .. }
                | ContentBlock::InstructionAttachment { .. } => 0,
            };
            total.saturating_add(tokens)
        });
        total.saturating_add(message_tokens)
    });
    pad_token_estimate(total)
}

#[cfg(test)]
mod token_estimation_invariant_tests {
    use super::*;
    use crate::api::{ContentBlock, RichMessage};
    use crate::tools::{ToolCall, ToolResult};

    fn independent_round(units: usize, bytes_per_token: i64) -> i128 {
        let units = units as i128;
        let b = bytes_per_token.max(1) as i128;
        units / b + if 2 * (units % b) >= b { 1 } else { 0 }
    }

    fn assert_rough_matches_independent(text: &str, bytes_per_token: i64) -> i64 {
        let units = text.encode_utf16().count();
        let estimate = rough_token_count_estimation(text, bytes_per_token);
        assert_eq!(
            i128::from(estimate),
            independent_round(units, bytes_per_token),
            "text={text:?} bytes_per_token={bytes_per_token}"
        );
        assert!(estimate >= 0);
        assert!(i128::from(estimate) <= units as i128);
        estimate
    }

    #[test]
    fn rough_estimate_empty_utf8_prefixes_are_monotonic_and_bounded() {
        let text = concat!(
            "\0",
            "\u{7f}",
            "\u{80}",
            "\u{7ff}",
            "\u{800}",
            "\u{d7ff}",
            "\u{e000}",
            "\u{ffff}",
            "\u{10000}",
            "\u{10ffff}",
            "e\u{301}"
        );
        for bytes_per_token in [i64::MIN, -1, 0, 1, 2, 3, 4, 5, 8, i64::MAX] {
            assert_eq!(rough_token_count_estimation("", bytes_per_token), 0);
            let mut previous = 0;
            let mut end = 0;
            for (index, ch) in text.char_indices() {
                end = index + ch.len_utf8();
                let estimate = assert_rough_matches_independent(&text[..end], bytes_per_token);
                assert!(estimate >= previous);
                previous = estimate;
            }
            assert_eq!(end, text.len());
        }
    }

    #[test]
    fn rough_estimate_long_inputs_and_large_feasible_unit_counts() {
        let ascii = "x".repeat(16 * 1024 * 1024 + 3);
        assert_rough_matches_independent(&ascii, 4);
        let non_bmp = "🙂".repeat(1_000_000);
        assert_eq!(non_bmp.len(), 4_000_000);
        assert_eq!(non_bmp.encode_utf16().count(), 2_000_000);
        assert_eq!(rough_token_count(&non_bmp), 500_000);

        let max_units = usize::try_from(i64::MAX).unwrap_or(usize::MAX);
        for bytes_per_token in [0, 1, 4, i64::MAX] {
            assert_eq!(
                i128::from(rough_token_count_utf16_units(max_units, bytes_per_token)),
                independent_round(max_units, bytes_per_token)
            );
        }
    }

    #[test]
    fn rough_estimate_dense_and_pseudorandom_unit_properties() {
        for bytes_per_token in [1, 2, 3, 4, 5, 8, 64, i64::MAX] {
            let mut previous = 0;
            for units in 0..=4096usize {
                let estimate = rough_token_count_utf16_units(units, bytes_per_token);
                assert_eq!(
                    i128::from(estimate),
                    independent_round(units, bytes_per_token)
                );
                assert!(estimate >= previous);
                assert!(i128::from(estimate) <= units as i128);
                previous = estimate;
            }
        }

        let max_units = usize::try_from(i64::MAX).unwrap_or(usize::MAX);
        let mut rng = 0x9e3779b97f4a7c15u64;
        for _ in 0..4096 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let units = (rng as usize) & max_units;
            let bytes_per_token = ((rng >> 32) % 4097) as i64 + 1;
            let estimate = rough_token_count_utf16_units(units, bytes_per_token);
            assert_eq!(
                i128::from(estimate),
                independent_round(units, bytes_per_token)
            );
            assert!(i128::from(estimate) <= units as i128);
            assert!(
                estimate >= rough_token_count_utf16_units(units.saturating_sub(1), bytes_per_token)
            );
        }
    }

    #[test]
    fn chunk_equivalence_holds_before_rounding_only() {
        let text = "aé汉🙂e\u{301}𝄞";
        for (index, _) in text.char_indices().skip(1) {
            let (head, tail) = text.split_at(index);
            let units = utf16_length(head) + utf16_length(tail);
            assert_eq!(units, utf16_length(text));
            assert_eq!(
                rough_token_count(text),
                rough_token_count_utf16_units(units, 4)
            );
        }

        assert_eq!(rough_token_count("aa"), 1);
        assert_eq!(rough_token_count("a") + rough_token_count("a"), 0);
        assert_eq!(rough_token_count("abab"), 1);
        assert_eq!(rough_token_count("ab") + rough_token_count("ab"), 2);

        let merged = [RichMessage {
            role: "user".into(),
            content: vec![ContentBlock::Text("abab".into())],
            is_meta: None,
        }];
        let split = [RichMessage {
            role: "user".into(),
            content: vec![
                ContentBlock::Text("ab".into()),
                ContentBlock::Text("ab".into()),
            ],
            is_meta: None,
        }];
        assert_eq!(estimate_rich_messages_tokens(&merged), 2);
        assert_eq!(estimate_rich_messages_tokens(&split), 3);
    }

    #[test]
    fn request_estimate_is_monotonic_under_append_and_bounds_transcript_estimate() {
        assert_eq!(estimate_rich_messages_tokens(&[]), 0);
        assert_eq!(estimate_request_messages_tokens(&[]), 0);

        let mut structured = ToolResult::success("structured", "ignored fallback");
        structured.content_blocks = Some(vec![
            serde_json::json!({"type":"text", "text":"ab"}),
            serde_json::json!({"type":"image", "source":{"data":"AA=="}}),
            serde_json::json!({"type":"unknown", "text":"ignored"}),
        ]);
        let blocks = vec![
            ContentBlock::Text(String::new()),
            ContentBlock::Text("ab".into()),
            ContentBlock::Image("data:image/png;base64,AA==".into()),
            ContentBlock::Document {
                media_type: "application/pdf".into(),
                data: "AA==".into(),
            },
            ContentBlock::ToolUse(ToolCall {
                id: "use".into(),
                name: "Read🙂".into(),
                input: serde_json::json!({"path":"汉🙂"}),
            }),
            ContentBlock::ToolResult(ToolResult::success("result", "ab")),
            ContentBlock::ToolResult(structured),
            ContentBlock::ToolReferences {
                id: "refs".into(),
                names: vec!["Read".into()],
            },
            ContentBlock::InstructionAttachment {
                path: "E:\\fixture\\MEMORY.md".into(),
                content: "ignored".into(),
            },
            ContentBlock::Reasoning("ab".into()),
            ContentBlock::ResponsesReasoning(
                crate::api::ResponsesReasoningItem::received(&serde_json::json!({
                    "type":"reasoning",
                    "id":"rs-fixture",
                    "encrypted_content":"fixture",
                    "summary":[{"type":"summary_text", "text":"ab"}]
                }))
                .unwrap(),
            ),
            ContentBlock::Thinking {
                thinking: "ab".into(),
                signature: "ignored".into(),
            },
            ContentBlock::RedactedThinking { data: "ab".into() },
        ];

        for role in ["user", "assistant", "system", "unknown", "developer", ""] {
            let mut history = Vec::new();
            let mut previous_transcript = 0;
            let mut previous_request = 0;
            for (index, block) in blocks.iter().cloned().enumerate() {
                history.push(RichMessage {
                    role: role.into(),
                    content: vec![block],
                    is_meta: [None, Some(false), Some(true)][index % 3],
                });
                let transcript = estimate_rich_messages_tokens(&history);
                let request = estimate_request_messages_tokens(&history);
                assert!(
                    transcript >= previous_transcript,
                    "role={role:?} index={index}"
                );
                assert!(request >= previous_request, "role={role:?} index={index}");
                assert!(request >= transcript, "role={role:?} index={index}");
                previous_transcript = transcript;
                previous_request = request;
            }
        }
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn arbitrary_unit_count_is_a_non_negativity_counterexample() {
        // A valid str has at most isize::MAX bytes, and its UTF-16 length cannot
        // exceed its UTF-8 byte length. The unit-only helper admits values above
        // that single-string domain, so non-negativity does not extend to it.
        assert_eq!(independent_round(usize::MAX, 1), usize::MAX as i128);
        assert_eq!(rough_token_count_utf16_units(usize::MAX, 1), -1);
    }
}

/// Apply time-based microcompaction in-place to a `RichMessage` conversation
/// (`maybeTimeBasedMicrocompact`, `microCompact.ts:452-502`).
/// Returns `Some(tokens_saved)` when tool results were cleared, or `None` when
/// the trigger did not fire or was a no-op.
pub fn maybe_time_based_microcompact(
    messages: &mut [crate::api::RichMessage],
    gap_minutes: Option<f64>,
    query_source: Option<&str>,
    config: &TimeBasedMcConfig,
) -> Option<i64> {
    if !time_based_trigger_fires(gap_minutes, query_source, true, config) {
        return None;
    }
    let mut compactable_ids: Vec<String> = Vec::new();
    for msg in messages.iter() {
        if msg.role == "assistant" {
            for block in &msg.content {
                if let crate::api::ContentBlock::ToolUse(call) = block {
                    if is_compactable_tool(&call.name) {
                        compactable_ids.push(call.id.clone());
                    }
                }
            }
        }
    }
    let (_keep_indices, clear_indices) =
        split_compactable_by_keep(compactable_ids.len(), config.keep_recent);
    if clear_indices.is_empty() {
        return None;
    }
    let clear_set: std::collections::HashSet<&str> = clear_indices
        .into_iter()
        .filter_map(|idx| compactable_ids.get(idx).map(String::as_str))
        .collect();
    let mut tokens_saved: i64 = 0;
    let mut cleared_count: usize = 0;
    for msg in messages.iter_mut() {
        if msg.role != "user" {
            continue;
        }
        for block in msg.content.iter_mut() {
            if let crate::api::ContentBlock::ToolResult(result) = block {
                if clear_set.contains(result.id.as_str())
                    && !is_already_cleared(Some(result.content.as_str()))
                {
                    // The old estimate cloned the whole result body into an
                    // `EstimatorBlock` just to measure it before overwriting it.
                    // Count both `content` and `content_blocks` before clearing.
                    tokens_saved = tokens_saved.saturating_add(count_tool_result_tokens(result));
                    result.content = TIME_BASED_MC_CLEARED_MESSAGE.to_owned();
                    result.content_blocks = None;
                    cleared_count += 1;
                }
            }
        }
    }
    if time_based_compaction_is_noop(tokens_saved, cleared_count) {
        return None;
    }
    Some(tokens_saved)
}

// ===========================================================================
// sessionMemoryCompact.ts — the keep-index selection (pure slice of the
// session-memory compaction experiment)
// ===========================================================================
//
// PORTED 2026-10-19. The experiment's I/O orchestration (`trySessionMemoryCompaction`,
// sessionMemoryCompact.ts:514 — reads the memory file off disk, waits for the
// extraction fork, calls the API) stays unported. What IS portable and was absent
// from the whole crate is the three-function index math that decides WHICH
// messages survive: `hasTextBlocks` (:135), `adjustIndexToPreserveAPIInvariants`
// (:232) and `calculateMessagesToKeepIndex` (:324), plus the config merge
// (`initSessionMemoryCompactConfig`, :102-130). `session.rs` keeps one API round
// (`compact_prefix_for_api_rounds`, session.rs:893); nothing in the crate
// implements the token/text-count/floor/merge rules below.
//
// PARITY METHOD: `.tmp-laneC-probe/p30-sm-index.ts` imports the three real
// exports plus `DEFAULT_SM_COMPACT_CONFIG` from `src/services/compact/`
// under bun (NODE_ENV=test) and drives them over the message grids below ->
// `.tmp-laneC-probe/oracle-sm-index.json`. Every expectation in the tests is a
// number quoted from that file.
//
// The legacy functions take `Message[]`; the port takes a projection
// ([`SmMessage`]) carrying exactly the fields those three functions read, and
// per-message token weights, because the legacy estimator reads block text this
// projection deliberately does not carry. The caller already has both — see
// [`estimate_rich_messages_tokens`] for the same conversion.

/// One content block, reduced to what the keep-index math inspects: type only,
/// plus the two ids the tool-pair walk matches.
///
/// Legacy never looks at block text here (`getToolResultIds`, :155;
/// `hasToolUseWithIds`, :175; the `type === 'text'` tests in `hasTextBlocks`, :135).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SmBlock {
    Text,
    ToolUse {
        id: String,
    },
    ToolResult {
        tool_use_id: String,
    },
    /// `thinking` / `redacted_thinking` — only ever counted as "not text".
    Thinking,
    /// Any other block kind.
    Other,
}

/// A message reduced to the fields `hasTextBlocks` and
/// `adjustIndexToPreserveAPIInvariants` read.
///
/// Deliberately NOT a general-purpose message type. The one legacy shape that
/// CANNOT be represented here is an `assistant` message whose `content` is a
/// plain string: `hasTextBlocks` calls `content.some(...)` with no array guard
/// (:137-139) and throws — measured at oracle-sm-index.json
/// `assistant_string_content` = `"THREW: message.message.content.some is not a
/// function"`. A caller holding such a message must normalize it to blocks first
/// (legacy never reaches these functions that way: `normalizeMessagesForAPI`
/// upstream always produces arrays for assistant turns). Encoding it as an arm
/// would port a state the legacy pipeline cannot produce, and Rust would then
/// have to invent the throw.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SmUserContent {
    /// `content` is an array of blocks.
    Blocks(Vec<SmBlock>),
    /// `content` is a plain string. Legacy treats this form ASYMMETRICALLY and
    /// both halves matter: `hasTextBlocks` counts it when non-empty
    /// (sessionMemoryCompact.ts:142-144) while `estimateMessageTokens` skips it
    /// entirely (`if (!Array.isArray(...)) continue`, microCompact.ts:172), so it
    /// contributes to `minTextBlockMessages` and ZERO to `minTokens`. A
    /// `Vec<SmBlock>` cannot say both, which is why this is its own arm.
    String(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SmMessage {
    User {
        content: SmUserContent,
    },
    Assistant {
        /// `message.message.id` — the API message id, NOT the transcript uuid.
        /// Streaming emits several messages with one api id (thinking, then each
        /// tool_use), which is the whole reason Step 2 of the adjust walk exists.
        api_message_id: Option<String>,
        content: Vec<SmBlock>,
    },
    /// `system` / `progress` / `attachment`: anything that is neither user nor
    /// assistant. Legacy's `hasTextBlocks` falls through to `false` (:149) and
    /// both walks skip it (`getToolResultIds` requires `type === 'user'`,
    /// `hasToolUseWithIds` requires `'assistant'`).
    Other,
}

/// `SessionMemoryCompactConfig` (sessionMemoryCompact.ts:47-54).
///
/// `f64` because legacy declares all three as `number` and a remote config may
/// carry a fraction; `i64` would have to invent a rounding rule that the merge
/// (:115-128) does not have.
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionMemoryCompactConfig {
    pub min_tokens: f64,
    pub min_text_block_messages: f64,
    pub max_tokens: f64,
}

/// `DEFAULT_SM_COMPACT_CONFIG` (sessionMemoryCompact.ts:57-61), measured at
/// oracle-sm-index.json `defaults` and `after_reset`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_SM_COMPACT_CONFIG: SessionMemoryCompactConfig = SessionMemoryCompactConfig {
    min_tokens: 10_000.0,
    min_text_block_messages: 5.0,
    max_tokens: 40_000.0,
};

/// The GrowthBook key read by `initSessionMemoryCompactConfig` (:111), named so
/// the caller's gate lookup matches legacy. A partial object: legacy spreads
/// `{}` over the defaults, so an absent key is never a value.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SM_COMPACT_CONFIG_KEY: &str = "tengu_sm_compact_config";

/// One field of the remote patch. `None` covers both "key absent" and
/// "explicit null", which legacy cannot distinguish either: `remoteConfig.x && x > 0`
/// is falsy for both and keeps the default (:115-128).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SmCompactRemoteConfig {
    pub min_tokens: Option<f64>,
    pub min_text_block_messages: Option<f64>,
    pub max_tokens: Option<f64>,
}

/// `initSessionMemoryCompactConfig`'s merge (sessionMemoryCompact.ts:109-128):
/// a remote value is used only when it is truthy AND `> 0`, so a `0`, negative
/// or `NaN` remote field cannot replace the default with a crippled one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sm_compact_config_from_remote(
    defaults: SessionMemoryCompactConfig,
    remote: SmCompactRemoteConfig,
) -> SessionMemoryCompactConfig {
    let pick = |value: Option<f64>, fallback: f64| match value {
        // `NaN > 0.0` is false, matching JS `NaN > 0`.
        Some(v) if v > 0.0 => v,
        _ => fallback,
    };
    SessionMemoryCompactConfig {
        min_tokens: pick(remote.min_tokens, defaults.min_tokens),
        min_text_block_messages: pick(
            remote.min_text_block_messages,
            defaults.min_text_block_messages,
        ),
        max_tokens: pick(remote.max_tokens, defaults.max_tokens),
    }
}

/// `hasTextBlocks` (sessionMemoryCompact.ts:135-150).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_text_blocks(message: &SmMessage) -> bool {
    match message {
        SmMessage::Assistant { content, .. } => {
            content.iter().any(|block| matches!(block, SmBlock::Text))
        }
        SmMessage::User {
            content: SmUserContent::Blocks(content),
        } => content.iter().any(|block| matches!(block, SmBlock::Text)),
        // :142-144 — `content.length > 0`, so `''` is NOT a text message.
        SmMessage::User {
            content: SmUserContent::String(text),
        } => !text.is_empty(),
        SmMessage::Other => false,
    }
}

/// `getToolResultIds` + `hasToolUseWithIds` + both backward walks
/// (`adjustIndexToPreserveAPIInvariants`, sessionMemoryCompact.ts:232-314).
///
/// Two independent expansions of the cut point, applied in order:
///
/// 1. tool_use/tool_result pairs must not be split. Every `tool_result` id in the
///    kept range whose `tool_use` is NOT also in the kept range pulls the cut
///    back to the assistant carrying it, walking backward until all are found.
/// 2. assistant messages sharing an API message id with the kept range must not
///    be split, or `normalizeMessagesForAPI` loses the `thinking` block
///    (:195-199). This walk has NO early exit, so it can reach below where
///    step 1 stopped — measured at oracle-sm-index.json
///    `adjust.thinking_before_pair` = 0, below the pair answer of 1.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn adjust_index_to_preserve_api_invariants(
    messages: &[SmMessage],
    start_index: usize,
) -> usize {
    // `startIndex <= 0 || startIndex >= messages.length` (:236). Both go to the
    // same place for `usize`: 0, and anything at or past the end.
    if start_index == 0 || start_index >= messages.len() {
        return start_index;
    }

    let mut adjusted_index = start_index;

    // Step 1: collect tool_result ids from ALL kept messages (:243-247), not
    // just the first — streaming splits a turn across array elements. A
    // string-content user message has no blocks, matching legacy's
    // `if (!Array.isArray(content)) return []` in `getToolResultIds` (:160-162).
    let mut all_tool_result_ids: Vec<&str> = Vec::new();
    for message in &messages[start_index..] {
        if let SmMessage::User {
            content: SmUserContent::Blocks(content),
        } = message
        {
            for block in content {
                if let SmBlock::ToolResult { tool_use_id } = block {
                    all_tool_result_ids.push(tool_use_id.as_str());
                }
            }
        }
    }

    if !all_tool_result_ids.is_empty() {
        let mut tool_use_ids_in_kept_range: std::collections::HashSet<&str> =
            std::collections::HashSet::new();
        for message in &messages[adjusted_index..] {
            if let SmMessage::Assistant { content, .. } = message {
                for block in content {
                    if let SmBlock::ToolUse { id } = block {
                        tool_use_ids_in_kept_range.insert(id.as_str());
                    }
                }
            }
        }
        let mut needed: std::collections::HashSet<&str> = all_tool_result_ids
            .into_iter()
            .filter(|id| !tool_use_ids_in_kept_range.contains(id))
            .collect();

        let mut i = adjusted_index - 1;
        loop {
            if needed.is_empty() {
                break;
            }
            if let SmMessage::Assistant { content, .. } = &messages[i] {
                let matches = content.iter().any(|block| match block {
                    SmBlock::ToolUse { id } => needed.contains(id.as_str()),
                    _ => false,
                });
                if matches {
                    adjusted_index = i;
                    // :278-282 — the deletion loop runs whenever the message
                    // matched, so one assistant can satisfy several ids.
                    for block in content {
                        if let SmBlock::ToolUse { id } = block {
                            needed.remove(id.as_str());
                        }
                    }
                }
            }
            if i == 0 {
                break;
            }
            i -= 1;
        }
    }

    // Step 2 (:288-311).
    let mut message_ids_in_kept_range: std::collections::HashSet<&str> =
        std::collections::HashSet::new();
    for message in &messages[adjusted_index..] {
        if let SmMessage::Assistant {
            api_message_id: Some(id),
            ..
        } = message
        {
            message_ids_in_kept_range.insert(id.as_str());
        }
    }
    let mut i = adjusted_index;
    while i > 0 {
        i -= 1;
        if let SmMessage::Assistant {
            api_message_id: Some(id),
            ..
        } = &messages[i]
        {
            if message_ids_in_kept_range.contains(id.as_str()) {
                adjusted_index = i;
            }
        }
    }

    adjusted_index
}

/// `calculateMessagesToKeepIndex` (sessionMemoryCompact.ts:324-397).
///
/// `weights[i]` MUST be legacy's per-message
/// `estimateMessageTokens([messages[i]])`, i.e. ALREADY padded 4/3 per message
/// (`estimate_message_tokens(&[blocks_of_i])`), because the legacy loop accumulates
/// the padded per-message values (:345, :374) — the sum of per-message pads is not
/// the pad of the sum, and the two differ at almost every input. See
/// `keep_index_weights_are_padded_per_message`.
///
/// `last_summarized_index` is `messages.indexOf(findMessageByLastSummarizedId(...))`
/// (:334-338's caller): `-1` when there is no summarized message (start empty and
/// expand backward), and `messages.len()` when the summarized id was not found in
/// this list. Indices at or past `len` are rejected: legacy reads `messages[i]!`
/// with no bounds check and throws a `TypeError` (measured,
/// oracle-sm-index.json `keep_defaults.idx_past_end`), and a Rust panic is the
/// honest equivalent of a bug that is loud on both sides.
///
/// `last_boundary_index` is `messages.findLastIndex(isCompactBoundaryMessage)`
/// (:370): the expansion floor is `index + 1`, or 0 when there is none (:371).
/// `floor` is the ONLY reason a boundary is consulted here — the comment at :364-369
/// explains that the preserved-segment chain has a disk discontinuity at the
/// boundary, so expanding past it would let the loader's tail→head walk bypass
/// inner preserved messages.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn calculate_messages_to_keep_index(
    messages: &[SmMessage],
    weights: &[i64],
    last_summarized_index: i64,
    config: &SessionMemoryCompactConfig,
    last_boundary_index: Option<usize>,
) -> usize {
    debug_assert_eq!(
        weights.len(),
        messages.len(),
        "weights must be one per message"
    );
    if messages.is_empty() {
        return 0;
    }
    let len = messages.len() as i64;
    assert!(
        last_summarized_index < len,
        "last_summarized_index {last_summarized_index} is past the end; legacy throws a TypeError here"
    );

    // :337-338 — `lastSummarizedIndex >= 0 ? +1 : messages.length`.
    let mut start_index = if last_summarized_index >= 0 {
        last_summarized_index as usize + 1
    } else {
        messages.len()
    };

    let mut total_tokens: i64 = 0;
    let mut text_block_message_count: i64 = 0;
    for i in start_index..messages.len() {
        total_tokens = total_tokens.saturating_add(weights[i]);
        if has_text_blocks(&messages[i]) {
            text_block_message_count = text_block_message_count.saturating_add(1);
        }
    }

    // :352-362 — the max cap is checked BEFORE the minimums, so a tail already
    // over the cap keeps exactly that tail even if it is short of text messages.
    if total_tokens as f64 >= config.max_tokens {
        return adjust_index_to_preserve_api_invariants(messages, start_index);
    }
    if total_tokens as f64 >= config.min_tokens
        && text_block_message_count as f64 >= config.min_text_block_messages
    {
        return adjust_index_to_preserve_api_invariants(messages, start_index);
    }

    let floor = last_boundary_index.map_or(0, |index| index.saturating_add(1));
    let mut i = start_index;
    while i > floor {
        i -= 1;
        total_tokens = total_tokens.saturating_add(weights[i]);
        if has_text_blocks(&messages[i]) {
            text_block_message_count = text_block_message_count.saturating_add(1);
        }
        start_index = i;
        if total_tokens as f64 >= config.max_tokens {
            break;
        }
        if total_tokens as f64 >= config.min_tokens
            && text_block_message_count as f64 >= config.min_text_block_messages
        {
            break;
        }
    }

    adjust_index_to_preserve_api_invariants(messages, start_index)
}

// ===========================================================================
// microCompact.ts — the pre-request entry point
// ===========================================================================
//
// `microcompactMessages` (:253) is the single entry the turn loop calls before
// assembling a request. Its two paths are MUTUALLY EXCLUSIVE by construction:
// the time-based trigger runs first and short-circuits, because it only fires
// when the server-side prompt cache has already expired — cache-editing
// microcompact assumes a warm cache, and the trigger just established it is
// cold. The second path (cached MC, :276-286) is gated by the build-time
// `CACHED_MICROCOMPACT` flag AND by `getCachedMCConfig()`, which returns
// `null` in this restore (`src/services/compact/cachedMCConfig.ts`), so no
// legacy call in this build can enter it. The wire-side transforms that path
// would feed are ported above (`apply_cache_edits_to_blocks`); the state
// machine that would drive them is a named remainder, not a callable port.

/// `pendingCacheEdits` (`microCompact.ts:207-213`): the edits the cached path
/// queues for the API layer. `baselineCacheDeletedTokens` is the cumulative
/// `cache_deleted_input_tokens` from the last assistant response, subtracted
/// later to get a per-operation delta.
#[allow(dead_code)] // the cached path is unreachable in this build; the type pins the API-layer contract
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingCacheEdits {
    pub trigger: String,
    pub deleted_tool_ids: Vec<String>,
    pub baseline_cache_deleted_tokens: i64,
}

/// `MicrocompactResult` (microCompact.ts:215-220).
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct MicrocompactResult {
    pub messages: Vec<crate::api::RichMessage>,
    pub pending_cache_edits: Option<PendingCacheEdits>,
}

/// `microcompactMessages` (microCompact.ts:253-293).
///
/// Time-based first, and a firing trigger short-circuits the cached path
/// (:267-270) — the two cannot both act on one request. When neither path
/// fires the messages are returned byte-identical, because the legacy
/// "microcompact" path that used to clear results was removed upstream
/// (`tengu_cache_plum_violet` is always true, :288-292).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn microcompact_messages(
    messages: &[crate::api::RichMessage],
    query_source: Option<&str>,
    gap_minutes: Option<f64>,
    config: &TimeBasedMcConfig,
) -> MicrocompactResult {
    let mut compacted = messages.to_vec();
    // A firing trigger short-circuits the cached path (:267-270); that path is
    // unreachable in this build, so no pending edits can be queued either way.
    let _ = maybe_time_based_microcompact(&mut compacted, gap_minutes, query_source, config);
    MicrocompactResult {
        messages: compacted,
        pending_cache_edits: None,
    }
}

// ===========================================================================
// sessionMemoryCompact.ts — the compaction DECISION
// ===========================================================================
//
// `trySessionMemoryCompaction` (:514) is the experiment that replaces the API
// summary with the session memory file. Everything it decides — the two env
// overrides and GrowthBook gates, the summarized-id lookup, the keep-index
// expansion, the old-boundary filter, the truncation notice and the
// post-compact threshold — is pure; the I/O it performs (wait for the
// extraction fork, read the memory file, run SessionStart hooks, build the
// boundary entry) stays with the caller, which owns the session. Returning a
// decision instead of `null` keeps every fall-back reason observable, so the
// auto-compact path can fall through to the API-summary compaction exactly
// where legacy returns null.

/// The two overrides `shouldUseSessionMemoryCompaction` reads before the
/// GrowthBook flags (sessionMemoryCompact.ts:405-410).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SM_COMPACT_ENABLE_ENV: &str = "ENABLE_CLAUDE_CODE_SM_COMPACT";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SM_COMPACT_DISABLE_ENV: &str = "DISABLE_CLAUDE_CODE_SM_COMPACT";

/// `shouldUseSessionMemoryCompaction` (sessionMemoryCompact.ts:403-432).
///
/// `session_memory_flag` is `tengu_session_memory` and `sm_compact_flag` is
/// `tengu_sm_compact`; both are cached GrowthBook reads in legacy and default
/// false in this restore. The enable override wins over the disable override
/// because legacy checks it first (:405-410).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_use_session_memory_compaction(
    enable_env: Option<&str>,
    disable_env: Option<&str>,
    session_memory_flag: bool,
    sm_compact_flag: bool,
) -> bool {
    if is_env_truthy(enable_env) {
        return true;
    }
    if is_env_truthy(disable_env) {
        return false;
    }
    session_memory_flag && sm_compact_flag
}

/// Why session-memory compaction declined. Every arm is a legacy `return null`
/// (or, for [`Self::Disabled`], the early gate), and each one falls back to
/// the traditional API-summary compaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SessionMemoryCompactSkip {
    /// `shouldUseSessionMemoryCompaction()` false.
    Disabled,
    /// No memory file, or its content is an empty string.
    NoSessionMemory,
    /// The file still matches the template — no extraction happened.
    EmptyTemplate,
    /// `lastSummarizedMessageId` is not in the current message list.
    SummarizedIdNotFound,
    /// The post-compact token count is at or above the auto-compact threshold.
    ThresholdExceeded,
}

/// `CompactionResult` minus the boundary entry and hook results, which the
/// caller owns: the summary message text (already formatted by
/// `getCompactUserSummaryMessage`), the surviving message indices, and the
/// token count that decides the threshold.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionMemoryCompaction {
    pub start_index: usize,
    pub messages_to_keep: Vec<usize>,
    pub summary_message: String,
    pub post_compact_token_count: i64,
    pub was_truncated: bool,
}

/// `trySessionMemoryCompaction`'s answer (sessionMemoryCompact.ts:514-630).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SessionMemoryCompactDecision {
    Compact(SessionMemoryCompaction),
    Skip(SessionMemoryCompactSkip),
}

impl SessionMemoryCompactDecision {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_compact(&self) -> bool {
        matches!(self, Self::Compact(_))
    }
}

/// Everything the decision reads. `messages`, `uuids`, `weights` and
/// `compact_boundaries` are parallel slices; `weights[i]` must be legacy's
/// per-message `estimateMessageTokens([messages[i]])` (see
/// [`calculate_messages_to_keep_index`]). `session_memory_is_empty` is
/// `isSessionMemoryEmpty(content)` — async in legacy only because it may load
/// the template, so the caller resolves it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionMemoryCompactionInput<'a> {
    pub enabled: bool,
    pub messages: &'a [SmMessage],
    pub uuids: &'a [String],
    pub weights: &'a [i64],
    /// `raw_message_tokens` per message. The keep-index walk accumulates the
    /// PADDED weights above, but the post-compact threshold pads the summed raw
    /// tokens once (`estimateMessageTokens(postCompactMessages)`), and the two
    /// differ at almost every input.
    pub raw_weights: &'a [i64],
    pub compact_boundaries: &'a [bool],
    /// Raw tokens of `attachments` + `hookResults` (the executor's plan
    /// attachment and SessionStart hook messages), counted with the same
    /// skip rules `estimateMessageTokens` applies.
    pub extra_raw_tokens: i64,
    pub session_memory: Option<&'a str>,
    pub session_memory_is_empty: bool,
    pub last_summarized_message_id: Option<&'a str>,
    pub config: &'a SessionMemoryCompactConfig,
    pub last_boundary_index: Option<usize>,
    pub transcript_path: Option<&'a str>,
    pub session_memory_path: Option<&'a str>,
    pub auto_compact_threshold: Option<i64>,
}

/// `trySessionMemoryCompaction` (sessionMemoryCompact.ts:514-630).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn session_memory_compaction_decision(
    input: &SessionMemoryCompactionInput<'_>,
) -> SessionMemoryCompactDecision {
    use SessionMemoryCompactDecision::{Compact, Skip};
    use SessionMemoryCompactSkip as Reason;

    if !input.enabled {
        return Skip(Reason::Disabled);
    }
    // :533-543 — a missing or empty memory file, and a template with nothing
    // extracted, both decline.
    let Some(session_memory) = input.session_memory else {
        return Skip(Reason::NoSessionMemory);
    };
    if session_memory.is_empty() {
        return Skip(Reason::NoSessionMemory);
    }
    if input.session_memory_is_empty {
        return Skip(Reason::EmptyTemplate);
    }

    // :548-566 — the normal case looks the UUID up; a resumed session (no id)
    // keeps nothing initially and expands backward from the end.
    let last_summarized_index = match input.last_summarized_message_id {
        Some(id) => match input.uuids.iter().position(|uuid| uuid == id) {
            Some(index) => index as i64,
            None => return Skip(Reason::SummarizedIdNotFound),
        },
        None => input.messages.len() as i64 - 1,
    };

    let start_index = if input.messages.is_empty() {
        0
    } else {
        calculate_messages_to_keep_index(
            input.messages,
            input.weights,
            last_summarized_index,
            input.config,
            input.last_boundary_index,
        )
    };

    // :575-581 — old boundaries re-yielded from messagesToKeep would trigger an
    // unwanted second prune, discarding the new boundary and summary.
    let messages_to_keep: Vec<usize> = (start_index..input.messages.len())
        .filter(|index| {
            !input
                .compact_boundaries
                .get(*index)
                .copied()
                .unwrap_or(false)
        })
        .collect();

    // :459-474 — truncate oversized sections, then append the path notice.
    let (truncated_content, was_truncated) =
        crate::session_memory::truncate_session_memory_for_compact(session_memory);
    let mut summary_message = crate::session::compact_user_summary_message(
        &truncated_content,
        true,
        input.transcript_path,
        true,
    );
    if was_truncated {
        if let Some(path) = input.session_memory_path {
            summary_message.push_str(&format!(
                "\n\nSome session memory sections were truncated for length. The full session memory can be viewed at: {path}"
            ));
        }
    }

    // :600-614 — `estimateMessageTokens(buildPostCompactMessages(...))`. The
    // boundary entry is a `system` message, which the estimator skips; the
    // summary, kept messages, attachments and hook results are summed RAW and
    // padded once, not per message.
    let kept_tokens = messages_to_keep.iter().fold(0i64, |total, index| {
        total.saturating_add(input.raw_weights[*index])
    });
    let raw_tokens = raw_message_tokens(&[EstimatorBlock::Text(summary_message.clone())])
        .saturating_add(kept_tokens)
        .saturating_add(input.extra_raw_tokens);
    let post_compact_token_count = pad_token_estimate(raw_tokens);
    if input
        .auto_compact_threshold
        .is_some_and(|threshold| post_compact_token_count >= threshold)
    {
        return Skip(Reason::ThresholdExceeded);
    }

    Compact(SessionMemoryCompaction {
        start_index,
        messages_to_keep,
        summary_message,
        post_compact_token_count,
        was_truncated,
    })
}

// ===========================================================================
// autoCompact.ts — orchestration: shouldAutoCompact / autoCompactIfNeeded
// ===========================================================================
//
// The threshold math above was already ported and wired; this section is the
// DECISION layer legacy wraps around it (`autoCompact.ts:160-351`). Until now
// `main.rs` carried a bare `consecutive_autocompact_failures` counter and a
// `warning_state.is_above_auto_compact_threshold` test, so the recursion
// guards, the reactive-only / context-collapse suppressions, the recompaction
// metadata and the circuit breaker's arm order had no owner. The values that
// only legacy's build-time feature flags supply (`REACTIVE_COMPACT`,
// `CONTEXT_COLLAPSE`) are plain data here: an external build — the one this
// port targets — leaves them all off, which is `Default`.

/// `AutoCompactTrackingState` (autoCompact.ts:51-60).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoCompactTracking {
    /// Whether a compaction has happened in this chain.
    pub compacted: bool,
    /// Turns since the most recent compaction (`query.ts:1524-1528`).
    pub turn_counter: i64,
    /// Id of the most recent compaction turn.
    pub turn_id: String,
    /// `None` until the first result; `Some(0)` after a success, which is
    /// legacy's explicit `consecutiveFailures: 0` reset (`query.ts:522`).
    pub consecutive_failures: Option<u32>,
}

impl AutoCompactTracking {
    /// `query.ts:517-525` — the tracking state a successful compact installs.
    pub fn after_compaction(turn_id: impl Into<String>) -> Self {
        Self {
            compacted: true,
            turn_counter: 0,
            turn_id: turn_id.into(),
            consecutive_failures: Some(0),
        }
    }

    /// Replace the state after a compaction success (`query.ts:517`).
    pub fn record_auto_compact_success(&mut self, turn_id: impl Into<String>) {
        *self = Self::after_compaction(turn_id);
    }

    /// `tracking?.consecutiveFailures ?? 0` + 1 (autoCompact.ts:341-342).
    pub fn next_failure_count(&self) -> u32 {
        self.consecutive_failures.unwrap_or(0).saturating_add(1)
    }

    /// Store the next consecutive-failure count (autoCompact.ts:338-349).
    /// Returns it so a caller can log the trip.
    pub fn record_auto_compact_failure(&mut self) -> u32 {
        let next = self.next_failure_count();
        self.consecutive_failures = Some(next);
        next
    }

    /// `if (tracking?.compacted) tracking.turnCounter++` (`query.ts:1524`).
    pub fn record_compacted_turn(&mut self) {
        if self.compacted {
            self.turn_counter = self.turn_counter.saturating_add(1);
        }
    }

    /// The `autoCompactIfNeeded` circuit breaker (`autoCompact.ts:260-265`).
    pub fn circuit_breaker_open(&self) -> bool {
        self.consecutive_failures
            .is_some_and(|failures| failures >= MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES)
    }
}

/// `RecompactionInfo` (`compact.ts:317-325`), the auto-compact metadata
/// carried into the compaction call. `turns_since_previous_compact` is `-1`
/// when there is no tracking state (`tracking?.turnCounter ?? -1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecompactionInfo {
    pub is_recompaction_in_chain: bool,
    pub turns_since_previous_compact: i64,
    pub previous_compact_turn_id: Option<String>,
    pub auto_compact_threshold: i64,
    pub query_source: Option<String>,
}

impl Default for RecompactionInfo {
    fn default() -> Self {
        Self {
            is_recompaction_in_chain: false,
            turns_since_previous_compact: -1,
            previous_compact_turn_id: None,
            auto_compact_threshold: 0,
            query_source: None,
        }
    }
}

/// Legacy's build-time feature gates, as data.
///
/// `Default` is the external build: `feature('REACTIVE_COMPACT')` and
/// `feature('CONTEXT_COLLAPSE')` are ant-only and compiled out, and the
/// GrowthBook fallbacks (`tengu_cobalt_raccoon`, context-collapse's enabled
/// check) are false.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactFeatureGates {
    /// `feature('REACTIVE_COMPACT')`.
    pub reactive_compact_compiled: bool,
    /// `getFeatureValue_CACHED_MAY_BE_STALE('tengu_cobalt_raccoon')`.
    pub reactive_only_mode: bool,
    /// `feature('CONTEXT_COLLAPSE')`.
    pub context_collapse_compiled: bool,
    /// `isContextCollapseEnabled()`.
    pub context_collapse_enabled: bool,
}

impl CompactFeatureGates {
    /// autoCompact.ts:195-199 — proactive autocompact is suppressed in
    /// reactive-only mode.
    pub fn reactive_only(&self) -> bool {
        self.reactive_compact_compiled && self.reactive_only_mode
    }

    /// autoCompact.ts:215-223 — context collapse owns the context ladder.
    pub fn context_collapse_owns_context(&self) -> bool {
        self.context_collapse_compiled && self.context_collapse_enabled
    }
}

/// The inputs `shouldAutoCompact` reads (autoCompact.ts:160-239).
///
/// `token_count` is `tokenCountWithEstimation(messages)`; `snip_tokens_freed`
/// is the delta snip already removed from the surviving assistant's usage.
/// `auto_compact_threshold` comes from [`auto_compact_threshold_for_deployment`].
#[derive(Clone, Copy, Debug)]
pub struct AutoCompactInputs<'a> {
    pub token_count: i64,
    pub snip_tokens_freed: i64,
    pub auto_compact_threshold: Option<i64>,
    pub auto_compact_enabled: bool,
    pub query_source: Option<&'a str>,
    pub gates: CompactFeatureGates,
}

/// Why auto-compaction declined. The reasons are disjoint and the order is
/// legacy's arm order, so a caller can log the first gate that matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoCompactSkip {
    /// `querySource` is `compact`/`session_memory` (or `marble_origami` with
    /// context collapse compiled): a fork of the compactor cannot compact.
    RecursionGuard,
    /// `DISABLE_COMPACT` / `DISABLE_AUTO_COMPACT` / config `autoCompactEnabled`.
    Disabled,
    /// Reactive-only mode (`tengu_cobalt_raccoon`).
    ReactiveOnly,
    /// Context collapse is the context-management system.
    ContextCollapse,
    /// [`MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES`] reached.
    CircuitBreaker,
    /// Below `autoCompactThreshold` (or not above the blocking limit, which
    /// `calculateTokenWarningState` folds into the same comparison).
    BelowThreshold,
}

/// `autoCompactIfNeeded`'s answer (autoCompact.ts:241-351) minus the actual
/// compaction call, which owns an API client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoCompactDecision {
    Compact(RecompactionInfo),
    Skip(AutoCompactSkip),
}

impl AutoCompactDecision {
    pub fn should_compact(&self) -> bool {
        matches!(self, Self::Compact(_))
    }
}

/// The `shouldAutoCompact` guards, in legacy's order, without the threshold
/// check. `None` means every non-numeric gate passed.
fn auto_compact_skip_reason(inputs: &AutoCompactInputs<'_>) -> Option<AutoCompactSkip> {
    // autoCompact.ts:171 — `session_memory` and `compact` forks would deadlock.
    if is_compaction_query_source(inputs.query_source) {
        return Some(AutoCompactSkip::RecursionGuard);
    }
    // autoCompact.ts:174-183 — the ctx-agent must not reset the main thread's
    // collapse log. The branch only exists when the feature is compiled in.
    if inputs.gates.context_collapse_compiled && inputs.query_source == Some("marble_origami") {
        return Some(AutoCompactSkip::RecursionGuard);
    }
    if !inputs.auto_compact_enabled {
        return Some(AutoCompactSkip::Disabled);
    }
    if inputs.gates.reactive_only() {
        return Some(AutoCompactSkip::ReactiveOnly);
    }
    if inputs.gates.context_collapse_owns_context() {
        return Some(AutoCompactSkip::ContextCollapse);
    }
    None
}

/// `shouldAutoCompact` (autoCompact.ts:160-239).
///
/// The threshold verdict is `calculateTokenWarningState(...).
/// isAboveAutoCompactThreshold`, which is exactly
/// `auto_compact_enabled && token_count >= auto_compact_threshold`; the
/// disabled arm above already returned, so the remaining compare is
/// `token_count - snip_tokens_freed >= threshold`. JS subtraction is exact for
/// these magnitudes; `saturating_sub` only changes an overflow that legacy
/// would have rendered as a large negative number.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_auto_compact(inputs: &AutoCompactInputs<'_>) -> bool {
    auto_compact_skip_reason(inputs).is_none()
        && inputs.auto_compact_threshold.is_some_and(|threshold| {
            inputs.token_count.saturating_sub(inputs.snip_tokens_freed) >= threshold
        })
}

/// `autoCompactIfNeeded`'s decision, without performing the compaction.
///
/// `disable_compact` is the separate `DISABLE_COMPACT` early return at
/// autoCompact.ts:253. It is redundant with
/// [`is_auto_compact_enabled`]'s own check but kept because it also gates
/// `autoCompactIfNeeded` before `shouldAutoCompact` runs.
pub fn auto_compact_decision(
    inputs: &AutoCompactInputs<'_>,
    tracking: Option<&AutoCompactTracking>,
    disable_compact: bool,
) -> AutoCompactDecision {
    if disable_compact {
        return AutoCompactDecision::Skip(AutoCompactSkip::Disabled);
    }
    if tracking.is_some_and(AutoCompactTracking::circuit_breaker_open) {
        return AutoCompactDecision::Skip(AutoCompactSkip::CircuitBreaker);
    }
    if let Some(reason) = auto_compact_skip_reason(inputs) {
        return AutoCompactDecision::Skip(reason);
    }
    let Some(auto_compact_threshold) = inputs.auto_compact_threshold else {
        return AutoCompactDecision::Skip(AutoCompactSkip::BelowThreshold);
    };
    if inputs.token_count.saturating_sub(inputs.snip_tokens_freed) < auto_compact_threshold {
        return AutoCompactDecision::Skip(AutoCompactSkip::BelowThreshold);
    }
    AutoCompactDecision::Compact(RecompactionInfo {
        is_recompaction_in_chain: tracking.is_some_and(|state| state.compacted),
        turns_since_previous_compact: tracking.map_or(-1, |state| state.turn_counter),
        previous_compact_turn_id: tracking
            .filter(|state| !state.turn_id.is_empty())
            .map(|state| state.turn_id.clone()),
        auto_compact_threshold,
        query_source: inputs.query_source.map(str::to_owned),
    })
}

/// Live threshold for callers without a selected deployment origin.
pub fn auto_compact_threshold_for_process(model: &str) -> Option<i64> {
    auto_compact_threshold_for_deployment(model, None)
}

pub(crate) fn auto_compact_threshold_for_deployment(
    model: &str,
    origin: Option<&str>,
) -> Option<i64> {
    effective_context_window_for_deployment(model, origin).map(live_auto_compact_threshold)
}

// ===========================================================================
// Reactive compaction — the single-shot prompt-too-long recovery
// ===========================================================================
//
// Legacy restores a request rejected with prompt-too-long by compacting ONCE
// and re-sending (`query.ts:1074-1160`). The withholding is ungated, the
// recovery is keyed on `hasAttemptedReactiveCompact`, and a second rejection
// surfaces the withheld error instead of compacting again — the death spiral
// the comment at `query.ts:1165-1171` names. That state machine had no Rust
// owner: `main.rs` carried a local `has_attempted_reactive_compact` boolean,
// and the provider classification it depends on lives in
// [`crate::api::classify_prompt_too_long`], which is deliberately
// status-independent (a 400 first-party rejection, a 413 Vertex rejection and
// even an auth status carrying the text all classify the same way).

/// Query sources forked for compaction. Auto-compaction must never fire inside
/// one (autoCompact.ts:171), and a prompt-too-long inside one has nowhere to
/// recurse to, so the reactive path surfaces it.
pub fn is_compaction_query_source(query_source: Option<&str>) -> bool {
    matches!(query_source, Some("compact" | "session_memory"))
}

/// What the loop should do with a failed request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptTooLongAction {
    /// Compact once, then re-send the request.
    CompactAndRetry,
    /// Surface the provider failure.
    Surface,
    /// The failure is not a prompt-too-long rejection; the loop's other
    /// recovery arms (model fallback) get their turn.
    NotPromptTooLong,
}

/// A successful summary must shrink the rebuilt request before another is
/// bought. Only a settled, executed tool round reopens a stalled request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CompactionProgress {
    #[default]
    Ready,
    Pending {
        before: i64,
    },
    Reduced {
        before: i64,
        after: i64,
    },
    Stalled {
        before: i64,
        after: i64,
    },
}

impl CompactionProgress {
    pub(crate) fn can_compact(self) -> bool {
        matches!(self, Self::Ready | Self::Reduced { .. })
    }

    pub(crate) fn record_success(&mut self, before: i64) {
        *self = Self::Pending { before };
    }

    /// Compare the same raw estimate before/after rebuilding all request-only
    /// context, schemas, budgets and continuations; neither is exact capacity.
    pub(crate) fn observe_rebuilt(&mut self, after: i64) {
        if let Self::Pending { before } = *self {
            *self = if after < before {
                Self::Reduced { before, after }
            } else {
                Self::Stalled { before, after }
            };
        }
    }

    pub(crate) fn tool_round_committed(&mut self) {
        *self = Self::Ready;
    }
}

/// The `hasAttemptedReactiveCompact` mutable cell (`query.ts:209`).
///
/// `try_begin` is a compare-and-set so a second rejection cannot start a
/// second compaction even if a caller forgets to re-check `is_attempted`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReactiveCompactState {
    attempted: bool,
}

impl ReactiveCompactState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_attempted(&self) -> bool {
        self.attempted
    }

    /// Mark the attempt and return `true`, or return `false` if one already
    /// happened. The flag is set BEFORE the compaction is attempted: a failed
    /// compaction must not allow a second try on the next round.
    pub fn try_begin(&mut self) -> bool {
        if self.attempted {
            false
        } else {
            self.attempted = true;
            true
        }
    }
}

/// The loop's prompt-too-long decision (`query.ts:1119-1160`).
///
/// `verdict` is [`crate::api::ProviderError::prompt_too_long`]. `aborted` is
/// the run's cancellation state; `auto_compact_enabled` is legacy's
/// `isAutoCompactEnabled()` consult that reactive compaction performs
/// directly. The recovery attempt itself is not behind the ant-only
/// `REACTIVE_COMPACT` feature here: every Rust build owns the baseline path,
/// which is why this lane could wire it without a build-time flag.
pub fn prompt_too_long_action(
    verdict: Option<&crate::api::PromptTooLong>,
    attempted: bool,
    aborted: bool,
    auto_compact_enabled: bool,
    query_source: Option<&str>,
) -> PromptTooLongAction {
    if verdict.is_none() {
        return PromptTooLongAction::NotPromptTooLong;
    }
    if is_compaction_query_source(query_source) {
        return PromptTooLongAction::Surface;
    }
    if attempted || aborted || !auto_compact_enabled {
        return PromptTooLongAction::Surface;
    }
    PromptTooLongAction::CompactAndRetry
}

// ===========================================================================
// compact.ts — media stripping for the reactive media-size retry
// ===========================================================================
//
// `stripImagesFromMessages` (`compact.ts:145-209`) is what the reactive
// compaction's media-size path uses before its second attempt: image and
// document blocks become short text placeholders, including ones nested in a
// `tool_result` content array, because the oversized media is exactly what the
// provider rejected. Rust keeps a tool_result's structured array in
// `ToolResult::content_blocks`, so both levels are expressible here.

/// Whether a `tool_result` content-array item is one of the media blocks
/// `stripImagesFromMessages` rewrites.
fn is_media_block(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("image" | "document")
    )
}

/// Replace one nested media block with the placeholder legacy inserts.
/// Returns whether anything changed.
fn strip_media_from_tool_blocks(blocks: &mut [Value]) -> bool {
    let mut changed = false;
    for block in blocks.iter_mut() {
        let placeholder = match block.get("type").and_then(Value::as_str) {
            Some("image") => "[image]",
            Some("document") => "[document]",
            _ => continue,
        };
        *block = serde_json::json!({"type": "text", "text": placeholder});
        changed = true;
    }
    changed
}

/// `stripImagesFromMessages` (`compact.ts:145`).
///
/// Only user messages are walked, matching legacy's `message.type !== 'user'`
/// early return (assistant turns cannot carry images). A message with no media
/// is returned byte-identical rather than rebuilt.
#[allow(dead_code)] // the media-size reactive retry is unwired; reactiveCompact.ts is a stub
pub fn strip_images_from_messages(
    messages: &[crate::api::RichMessage],
) -> Vec<crate::api::RichMessage> {
    use crate::api::ContentBlock;

    messages
        .iter()
        .map(|message| {
            if message.role != "user" {
                return message.clone();
            }
            // Scan first: the old code cloned every block into a fresh content
            // vector and then threw that vector away when nothing needed
            // stripping, cloning the message a second time. A media-free user
            // turn can return its clone directly.
            let has_any_media = message.content.iter().any(|block| match block {
                ContentBlock::Image(_) | ContentBlock::Document { .. } => true,
                ContentBlock::ToolResult(result) => result
                    .content_blocks
                    .as_ref()
                    .is_some_and(|blocks| blocks.iter().any(is_media_block)),
                _ => false,
            });
            if !has_any_media {
                return message.clone();
            }
            let mut has_media = false;
            let mut content = Vec::with_capacity(message.content.len());
            for block in &message.content {
                match block {
                    ContentBlock::Image(_) => {
                        has_media = true;
                        content.push(ContentBlock::Text("[image]".into()));
                    }
                    ContentBlock::Document { .. } => {
                        has_media = true;
                        content.push(ContentBlock::Text("[document]".into()));
                    }
                    ContentBlock::ToolResult(result) => {
                        let Some(blocks) = result.content_blocks.as_ref() else {
                            content.push(block.clone());
                            continue;
                        };
                        let mut stripped = blocks.clone();
                        if strip_media_from_tool_blocks(&mut stripped) {
                            has_media = true;
                            let mut result = result.clone();
                            result.content_blocks = Some(stripped);
                            content.push(ContentBlock::ToolResult(result));
                        } else {
                            content.push(block.clone());
                        }
                    }
                    other => content.push(other.clone()),
                }
            }
            if has_media {
                crate::api::RichMessage {
                    role: message.role.clone(),
                    content,
                    is_meta: message.is_meta,
                }
            } else {
                message.clone()
            }
        })
        .collect()
}

// ===========================================================================
// Tests — every expectation is a number quoted from an oracle file
// ===========================================================================

#[cfg(test)]
mod model_context_window_option_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_MODEL_ID: AtomicUsize = AtomicUsize::new(0);

    fn opaque_model(label: &str) -> String {
        let sequence = NEXT_MODEL_ID.fetch_add(1, Ordering::Relaxed);
        format!("codeness-test/{label}-{}-{sequence}", std::process::id())
    }

    #[test]
    fn context_window_sources_follow_the_declared_precedence() {
        struct Case {
            name: &'static str,
            model: String,
            max_context: Option<&'static str>,
            auto_compact_window: Option<&'static str>,
            disable_1m: Option<&'static str>,
            deployment_window: Option<i64>,
            expected: Option<i64>,
        }

        let deployment_model = opaque_model("deployment");
        let cases = [
            Case {
                name: "unknown without a declaration has no capacity",
                model: opaque_model("unknown"),
                max_context: None,
                auto_compact_window: None,
                disable_1m: None,
                deployment_window: None,
                expected: None,
            },
            Case {
                name: "explicit max context declares an unknown model window",
                model: opaque_model("max-context"),
                max_context: Some("64000"),
                auto_compact_window: None,
                disable_1m: None,
                deployment_window: None,
                expected: Some(64_000),
            },
            Case {
                name: "auto compact window declares only an unknown model window",
                model: opaque_model("auto-window"),
                max_context: None,
                auto_compact_window: Some("90000"),
                disable_1m: None,
                deployment_window: None,
                expected: Some(90_000),
            },
            Case {
                name: "known catalog capacity beats a stale conservative default",
                model: "gpt-4o".to_owned(),
                max_context: Some("200000"),
                auto_compact_window: None,
                disable_1m: None,
                deployment_window: None,
                expected: Some(128_000),
            },
            Case {
                name: "non-default explicit declaration overrides catalog capacity",
                model: "gpt-4o".to_owned(),
                max_context: Some("96000"),
                auto_compact_window: None,
                disable_1m: None,
                deployment_window: None,
                expected: Some(96_000),
            },
            Case {
                name: "published deployment capacity beats a stale conservative default",
                model: deployment_model.clone(),
                max_context: Some("200000"),
                auto_compact_window: None,
                disable_1m: None,
                deployment_window: Some(1_000_000),
                expected: Some(1_000_000),
            },
            Case {
                name: "numeric context suffix declares the unknown model capacity",
                model: format!("{}[2m]", opaque_model("suffix")),
                max_context: None,
                auto_compact_window: None,
                disable_1m: None,
                deployment_window: None,
                expected: Some(2_000_000),
            },
            Case {
                name: "disabling one-million context suppresses an opaque suffix",
                model: format!("{}[1m]", opaque_model("disabled-suffix")),
                max_context: None,
                auto_compact_window: None,
                disable_1m: Some("1"),
                deployment_window: None,
                expected: None,
            },
        ];

        for case in cases {
            let _env = crate::env_guard::EnvGuard::set_multiple(&[
                (
                    "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
                    case.max_context.unwrap_or_default(),
                ),
                (
                    "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
                    case.auto_compact_window.unwrap_or_default(),
                ),
                (
                    "CLAUDE_CODE_DISABLE_1M_CONTEXT",
                    case.disable_1m.unwrap_or_default(),
                ),
            ]);
            if let Some(context_window) = case.deployment_window {
                let origin = format!("https://{}.gateway.invalid", case.model.replace('/', "-"));
                crate::deployment_limits::register(
                    &origin,
                    &case.model,
                    crate::deployment_limits::DeploymentLimits {
                        context_window: Some(context_window as u64),
                        max_output: None,
                    },
                );
            }
            assert_eq!(
                model_context_window(&case.model),
                case.expected,
                "case: {}",
                case.name
            );
        }
    }

    #[test]
    fn unknown_capacity_disables_warning_percentages_and_auto_compaction() {
        let model = opaque_model("uncalibrated");
        let _env = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", ""),
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", ""),
            ("CLAUDE_CODE_DISABLE_1M_CONTEXT", ""),
        ]);

        let warning = warning_state_for_process(500_000, &model, true);
        assert!(warning.percent_left.is_nan());
        assert!(!warning.is_above_warning_threshold);
        assert!(!warning.is_above_error_threshold);
        assert!(!warning.is_above_auto_compact_threshold);
        assert!(!warning.is_at_blocking_limit);
        assert_eq!(auto_compact_threshold_for_process(&model), None);

        let decision = auto_compact_decision(
            &AutoCompactInputs {
                token_count: 500_000,
                snip_tokens_freed: 0,
                auto_compact_threshold: None,
                auto_compact_enabled: true,
                query_source: None,
                gates: CompactFeatureGates::default(),
            },
            None,
            false,
        );
        assert!(matches!(
            decision,
            AutoCompactDecision::Skip(AutoCompactSkip::BelowThreshold)
        ));
    }

    #[test]
    fn small_deployment_without_an_output_cap_keeps_short_turns_below_threshold() {
        let _env = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", ""),
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", ""),
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", ""),
            ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", ""),
            ("CLAUDE_CODE_BLOCKING_LIMIT_OVERRIDE", ""),
        ]);
        let model = opaque_model("small-window");
        let origin = "https://small-window.gateway.invalid";
        crate::deployment_limits::register(
            origin,
            &model,
            crate::deployment_limits::DeploymentLimits {
                context_window: Some(32_768),
                max_output: None,
            },
        );
        assert_eq!(
            effective_context_window_for_deployment(&model, Some(origin)),
            Some(24_576)
        );
        let threshold = auto_compact_threshold_for_deployment(&model, Some(origin)).unwrap();
        assert_eq!(auto_compact_threshold_for_process(&model), Some(threshold));
        assert_eq!(threshold, 12_288);
        for token_count in [
            0,
            512,
            1_024,
            1_536,
            2_048,
            6_143,
            6_144,
            threshold - 1,
            threshold,
        ] {
            let inputs = AutoCompactInputs {
                token_count,
                snip_tokens_freed: 0,
                auto_compact_threshold: Some(threshold),
                auto_compact_enabled: true,
                query_source: Some("repl_main_thread"),
                gates: CompactFeatureGates::default(),
            };
            let state = warning_state_for_process(token_count, &model, true);
            assert!((0.0..=100.0).contains(&state.percent_left));
            assert_eq!(
                state.is_above_auto_compact_threshold,
                token_count >= threshold
            );
            assert_eq!(
                auto_compact_decision(&inputs, None, false).should_compact(),
                state.is_above_auto_compact_threshold
            );
            assert_eq!(state.is_above_warning_threshold, token_count >= 6_144);
            assert_eq!(state.is_above_error_threshold, token_count >= 6_144);
            assert!(!state.is_at_blocking_limit);
        }
        let manual = warning_state_for_process(threshold, &model, false);
        assert_eq!(manual.percent_left, 50.0);
        assert!(!manual.is_above_auto_compact_threshold);
        assert!(!warning_state_for_process(21_575, &model, true).is_at_blocking_limit);
        assert!(warning_state_for_process(21_576, &model, true).is_at_blocking_limit);
    }

    #[test]
    fn compact_budget_honors_window_output_percentage_and_blocking_overrides() {
        for (pct, expected) in [("", 16_904), ("100", 16_904), ("25", 7_476)] {
            let _env = crate::env_guard::EnvGuard::set_multiple(&[
                ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "128000"),
                ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "34000"),
                ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "4096"),
                ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", pct),
                ("CLAUDE_CODE_BLOCKING_LIMIT_OVERRIDE", "18000"),
            ]);
            let model = opaque_model("overrides");
            assert_eq!(
                effective_context_window_for_deployment(&model, None),
                Some(29_904)
            );
            assert_eq!(auto_compact_threshold_for_process(&model), Some(expected));
            assert!(
                warning_state_for_process(expected, &model, true).is_above_auto_compact_threshold
            );
            assert!(!warning_state_for_process(17_999, &model, false).is_at_blocking_limit);
            assert!(warning_state_for_process(18_000, &model, false).is_at_blocking_limit);
        }
    }

    #[test]
    fn live_window_clamps_before_reserving_and_never_starts_above_a_limit() {
        let model = format!("{}[200000]", opaque_model("working-window"));
        for (cap, pct, effective, threshold) in [
            ("", "", 180_000, 167_000),
            ("500000", "50", 180_000, 90_000),
            ("32768", "25", 24_576, 6_144),
            ("32768", "101", 24_576, 12_288),
            ("4096", "", 3_072, 1_536),
            ("1", "0.01", 1, 1),
        ] {
            let _env = crate::env_guard::EnvGuard::set_multiple(&[
                ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", ""),
                ("CLAUDE_CODE_DISABLE_1M_CONTEXT", ""),
                ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", cap),
                ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", ""),
                ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", pct),
                ("CLAUDE_CODE_BLOCKING_LIMIT_OVERRIDE", ""),
            ]);
            assert_eq!(
                effective_context_window_for_deployment(&model, None),
                Some(effective)
            );
            assert_eq!(auto_compact_threshold_for_process(&model), Some(threshold));
            let empty = warning_state_for_process(0, &model, true);
            assert_eq!(empty.percent_left, 100.0);
            assert!(!empty.is_above_warning_threshold);
            assert!(!empty.is_above_error_threshold);
            assert!(!empty.is_above_auto_compact_threshold);
            assert!(!empty.is_at_blocking_limit);
        }
    }

    #[test]
    fn legacy_threshold_math_retains_signed_and_zero_window_results() {
        assert_eq!(auto_compact_threshold(32_768, 128_000, None, None), -232);
        assert_eq!(
            auto_compact_threshold(200_000, 32_000, Some(20_000), None),
            -13_000
        );
        let zero =
            calculate_token_warning_state(0, 200_000, 32_000, Some(33_000), true, None, None);
        assert!(zero.percent_left.is_nan());
        assert!(zero.is_above_auto_compact_threshold);
    }

    #[test]
    fn deployment_scoped_limits_do_not_cross_between_gateways_with_same_model_id() {
        let _env = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", ""),
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", ""),
            ("CLAUDE_CODE_DISABLE_1M_CONTEXT", ""),
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", ""),
            ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", ""),
        ]);
        let model = format!("provider/shared-session-model-{}", std::process::id());
        let gateway_a = format!("https://a-{}.gateway.invalid", std::process::id());
        let gateway_b = format!("https://b-{}.gateway.invalid", std::process::id());
        crate::deployment_limits::register(
            &gateway_a,
            &model,
            crate::deployment_limits::DeploymentLimits {
                context_window: Some(1_000_000),
                max_output: Some(100_000),
            },
        );
        crate::deployment_limits::register(
            &gateway_b,
            &model,
            crate::deployment_limits::DeploymentLimits {
                context_window: Some(64_000),
                max_output: Some(8_192),
            },
        );

        assert_eq!(
            model_context_window_for_deployment(&model, Some(&gateway_a)),
            Some(1_000_000)
        );
        assert_eq!(
            model_context_window_for_deployment(&model, Some(&gateway_b)),
            Some(64_000)
        );
        assert_eq!(
            model_output_token_limits_for_deployment(&model, Some(&gateway_a)).1,
            100_000
        );
        assert_eq!(
            model_output_token_limits_for_deployment(&model, Some(&gateway_b)).1,
            8_192
        );
        assert_eq!(
            auto_compact_threshold_for_deployment(&model, Some(&gateway_a)),
            Some(967_000)
        );
        assert_eq!(
            auto_compact_threshold_for_deployment(&model, Some(&gateway_b)),
            Some(42_808)
        );
    }
}
