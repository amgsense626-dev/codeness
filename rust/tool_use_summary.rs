//! Optional tool-use batch labels on the active provider's endpoint.
//!
//! Spec: `src/services/toolUseSummary/toolUseSummaryGenerator.ts` (112 physical
//! lines), called from `src/query.ts:1469`.
//!
//! # Do not confuse this with `crate::tty::tool_use_summary`
//!
//! [`crate::tty::tool_use_summary`] is legacy's **`Tool.getToolUseSummary`** —
//! a purely local, per-tool call that reads one field out of one tool's input
//! (`description`, `file_path`, `pattern`, …) and caps it at 50 columns for the
//! transcript row. It never calls a model.
//!
//! This module is legacy's **`generateToolUseSummary`** — a *batch* summarizer
//! that takes every tool call of a completed round, renders them into a prompt,
//! and asks a model for a one-line label for the mobile UI.
//!
//! # What is and is not ported here
//!
//! Ported (pure, byte-exact against the legacy service via a bun probe — see the
//! tests): the system prompt, the user-prompt template, the 300-unit JSON
//! preview truncation, the 200-unit assistant-context prefix, the caller's
//! four-part skip predicate, the tool_use→tool_result pairing that builds the
//! batch, the last-text-block extraction, and the reply-text shaping.
//!
//! Not ported: the mobile-only cache marker
//! (`toolUseIDsToKeep`), and threading the turn's abort signal into the in-flight
//! request (the worker holds a fresh, never-cancelled token; a cancelled run
//! simply never drains the pending summary).
//!
//! # WIRED (this round) — the production caller
//!
//! The seam above is now driven from the main turn loop:
//! `ask_rich` (crate root, `rust/main.rs`) fires [`spawn_generation`] after a
//! dispatched tool
//! batch (gated by `crate::config::env_truthy` on
//! [`EMIT_TOOL_USE_SUMMARIES_ENV`], mirroring `src/query/config.ts:36-38`), and
//! drains the pending result at the top of the next provider round through
//! [`PendingGeneration::resolve`], exactly where legacy awaits the previous
//! round's summary before issuing the next request
//! (`src/query.ts:1054-1060`). On the stream-json wire the resolved summary
//! is emitted as a legacy-shaped `tool_use_summary` envelope
//! (`src/QueryEngine.ts:959-965`); with the plain-text output format the
//! generation still runs (the gate is the env var, not the format) but no
//! envelope surfaces, because the message is SDK-only
//! (`src/utils/messages.ts:2963-2966` ignores it outside the SDK stream) and it
//! is never a transcript message. [`SummaryTarget::resolve`] captures the
//! parent's provider, credential and selected deployment before spawning.
//!
//! **A cut inside a surrogate pair.** Legacy slices UTF-16 code units, so it
//!    can leave a lone half of a surrogate pair at the cut. Rust `String` cannot
//!    hold one; this port emits U+FFFD, which is what the lone surrogate becomes
//!    once encoded as UTF-8 (the probe's own on-disk bytes). `Serialized::Value`
//!    also cannot round-trip it, because `serde_json` refuses to parse an
//!    unpaired surrogate in the first place. Pinned by
//!    [`tests::astral_cut_becomes_replacement_text`].
//!
//! Two further legacy behaviors are **unreachable** from a provider-JSON value
//! and so are documented rather than emulated: `undefined`/circular/`BigInt`
//! inputs yielding `'[unable to serialize]'` (modeled by `Serialized::Undefined`,
//! which no JSON parse can produce), and `Date`/`Map`/`Set` custom
//! `toJSON` shapes (the provider has already sent strings/objects).

use crate::{
    api::{
        ApiClient, AuthScheme, CancellationToken, ContentBlock, ProviderKind, RequestSigner,
        RichMessage, RichOptions, adapter_for,
    },
    config::Settings,
    model_tiers::{AgentModelRoutes, ModelTier},
};
use serde_json::{Value, json};
use std::{
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread::JoinHandle,
    time::Duration,
};

/// The exact text of legacy `TOOL_USE_SUMMARY_SYSTEM_PROMPT`,
/// `src/services/toolUseSummary/toolUseSummaryGenerator.ts:15-24`.
///
/// Byte-exact: no trailing newline (the template literal ends after
/// `- Ran failing tests`), LF-only line endings, and the example lines are
/// markdown-ish `- ` bullets with no code fencing.
pub const TOOL_USE_SUMMARY_SYSTEM_PROMPT: &str = "Write a short summary label describing what these tool calls accomplished. It appears as a single-line row in a mobile app and truncates around 30 characters, so think git-commit-subject, not sentence.\n\nKeep the verb in past tense and the most distinctive noun. Drop articles, connectors, and long location context first.\n\nExamples:\n- Searched in auth/\n- Fixed NPE in UserService\n- Created signup endpoint\n- Read config.json\n- Ran failing tests";

/// Legacy `truncateJson(value, 300)` — the per-tool input/output preview cap,
/// `src/services/toolUseSummary/toolUseSummaryGenerator.ts:59-60`.
pub const JSON_PREVIEW_MAX_UNITS: usize = 300;

/// Legacy `lastAssistantText.slice(0, 200)`,
/// `src/services/toolUseSummary/toolUseSummaryGenerator.ts:66`.
pub const ASSISTANT_CONTEXT_MAX_UNITS: usize = 200;

/// Legacy's advisory error ID, `src/constants/errorIds.ts:15`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const E_TOOL_USE_SUMMARY_GENERATION_FAILED: u32 = 344;

/// The `querySource` tag legacy passes to `queryHaiku`,
/// `src/services/toolUseSummary/toolUseSummaryGenerator.ts:74`.
pub const QUERY_SOURCE: &str = "tool_use_summary_generation";

/// The three ways a tool's `input`/`output` can arrive for the prompt.
///
/// Legacy types both as `unknown` and runs `JSON.stringify` (`:104`); the
/// variants distinguish parsed values from verbatim provider JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum Serialized<'a> {
    /// Re-serialize a parsed value using JS property ordering.
    Value(&'a Value),
    /// Use these bytes verbatim, truncated as usual. Preserves legacy's
    /// insertion order; use it when the raw provider substring is at hand.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Preformatted(&'a str),
    /// Legacy `undefined`, whose `JSON.stringify` returns `undefined` and so
    /// makes the `str.length` read throw into `'[unable to serialize]'`
    /// (`:109-110`). Reachable in Rust only when the caller says so.
    Undefined,
}

impl Serialized<'_> {
    /// Legacy `jsonStringify(value)` followed by its `catch` arm: the literal
    /// `'[unable to serialize]'` (`:104`, `:110`).
    fn stringify(&self) -> String {
        match self {
            Serialized::Value(value) => crate::json::stringify_js(value),
            Serialized::Preformatted(raw) => (*raw).to_owned(),
            Serialized::Undefined => "[unable to serialize]".to_owned(),
        }
    }
}

/// One entry of legacy's `tools: ToolInfo[]` (`:26-30`, `:33`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolInfo<'a> {
    pub name: &'a str,
    pub input: Serialized<'a>,
    pub output: Serialized<'a>,
}

/// Legacy `truncateJson` (`:102-112`): keep the whole string when it is at or
/// under `max_length` UTF-16 code units, else `slice(0, max_length - 3)` plus
/// the three literal dots.
///
/// The comparison is `<=` (`:105`), so a 300-unit value is NOT truncated, and
/// the returned truncated string is always exactly `max_length` units long.
pub fn truncate_json_text(raw: &str, max_length: usize) -> String {
    if utf16_len(raw) <= max_length {
        return raw.to_owned();
    }
    // `max_length >= 3` is a caller invariant (the two constants above); a
    // saturating subtraction keeps a nonsensical cap from underflowing rather
    // than panicking inside a non-critical UI decoration.
    let keep = max_length.saturating_sub(3);
    let mut out = utf16_prefix(raw, keep);
    out.push_str("...");
    out
}

/// Legacy `String.prototype.length` — UTF-16 code units, not bytes and not
/// code points. `字` counts 1 and `😀` counts 2, which is what makes the
/// probe's `cjk-50` case pass untruncated and its `astral-*` cases cut in half.
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Legacy `String.prototype.slice(0, end)` over UTF-16 units.
///
/// When `end` lands between the two units of a surrogate pair, legacy keeps a
/// lone surrogate; a Rust `String` cannot, so U+FFFD is pushed in its place —
/// exactly one unit, so the length contract still holds. See the header for
/// where those bytes are (and are not) identical to legacy.
fn utf16_prefix(text: &str, end: usize) -> String {
    let mut out = String::with_capacity(text.len().min(end * 3));
    let mut units = 0usize;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if units + width > end {
            if units < end {
                out.push('\u{FFFD}');
            }
            break;
        }
        out.push(ch);
        units += width;
    }
    out
}

/// Legacy's per-tool line, `:61`: `` `Tool: ${name}\nInput: ${in}\nOutput: ${out}` ``.
///
/// The three lines are literal; the labels are not localized and the value
/// lines carry the truncated JSON with no indentation and no code fence.
pub fn render_tool_line(tool: &ToolInfo<'_>) -> String {
    format!(
        "Tool: {}\nInput: {}\nOutput: {}",
        tool.name,
        truncate_json_text(&tool.input.stringify(), JSON_PREVIEW_MAX_UNITS,),
        truncate_json_text(&tool.output.stringify(), JSON_PREVIEW_MAX_UNITS,),
    )
}

/// Legacy's `contextPrefix`, `:65-67`.
///
/// The guard is JS truthiness on `lastAssistantText`, so the empty string gets
/// NO prefix line at all (probe case `assistant-empty`) — an empty string is
/// falsy. A non-empty value is cut at [`ASSISTANT_CONTEXT_MAX_UNITS`] units and
/// the prefix ends with a blank line.
pub fn render_context_prefix(last_assistant_text: Option<&str>) -> String {
    match last_assistant_text {
        Some(text) if !text.is_empty() => format!(
            "User's intent (from assistant's last message): {}\n\n",
            utf16_prefix(text, ASSISTANT_CONTEXT_MAX_UNITS)
        ),
        _ => String::new(),
    }
}

/// Legacy's `userPrompt`, `:71`:
/// `` `${contextPrefix}Tools completed:\n\n${toolSummaries}\n\nLabel:` ``
///
/// Tools are joined with exactly one blank line (`:63`) in the order the
/// provider sent them; there is no reordering, dedup, cap on batch size, or
/// chunking into multiple requests anywhere in this module or at
/// `src/query.ts:1469` — the whole completed batch goes into one prompt. The
/// prompt ends with `Label:` and no trailing newline, which is the nudge that
/// makes the model complete the line rather than explain itself.
pub fn build_user_prompt(tools: &[ToolInfo<'_>], last_assistant_text: Option<&str>) -> String {
    let tool_summaries = tools
        .iter()
        .map(render_tool_line)
        .collect::<Vec<_>>()
        .join("\n\n");
    format!(
        "{}Tools completed:\n\n{}\n\nLabel:",
        render_context_prefix(last_assistant_text),
        tool_summaries
    )
}

/// Model-independent inputs to the summary call.
///
/// This is the seam, not a request: building it touches no network, no config,
/// no clock. Legacy's call is `queryHaiku({systemPrompt, userPrompt, signal,
/// options})` (`:69-81`) with `options = {querySource:
/// 'tool_use_summary_generation', enablePromptCaching: true, agents: [],
/// isNonInteractiveSession, hasAppendSystemPrompt: false, mcpTools: []}`.
///
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolUseSummaryRequest {
    /// Legacy wraps one string with `asSystemPrompt([…])`, so exactly one entry.
    pub system_prompt: Vec<String>,
    pub user_prompt: String,
    pub is_non_interactive_session: bool,
    /// Legacy hardcodes `true` at `:75`.
    pub enable_prompt_caching: bool,
}

/// Legacy's whole argument object except `signal` (`:69-81`).
///
/// `is_non_interactive_session` is a parameter because legacy reads it from the
/// tool-use context at `src/query.ts:1472`; it is not a constant.
pub fn build_request(
    tools: &[ToolInfo<'_>],
    last_assistant_text: Option<&str>,
    is_non_interactive_session: bool,
) -> ToolUseSummaryRequest {
    ToolUseSummaryRequest {
        system_prompt: vec![TOOL_USE_SUMMARY_SYSTEM_PROMPT.to_owned()],
        user_prompt: build_user_prompt(tools, last_assistant_text),
        is_non_interactive_session,
        enable_prompt_caching: true,
    }
}

/// The four-part predicate at `src/query.ts:1415-1420`, in that order.
///
/// All four must hold. Note what is *not* here: no `feature()` gate (those are
/// tree-shaking boundaries and this one has none), no `USER_TYPE === 'ant'`
/// check, and no batch-size check. The gate is
/// `isEnvTruthy(process.env.CLAUDE_CODE_EMIT_TOOL_USE_SUMMARIES)`
/// (`src/query/config.ts:36-38`) — a plain env var, so this path is reachable
/// in an external build. Subagents (`agent_id` set) are skipped because they
/// never surface in the mobile UI (`:1419`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallerGate<'a> {
    pub emit_tool_use_summaries: bool,
    pub tool_use_block_count: usize,
    pub aborted: bool,
    pub agent_id: Option<&'a str>,
}

impl CallerGate<'_> {
    /// `true` when legacy would call `generateToolUseSummary` at all.
    pub fn should_generate(&self) -> bool {
        self.emit_tool_use_summaries
            && self.tool_use_block_count > 0
            && !self.aborted
            && self.agent_id.is_none()
    }
}

/// The first skip inside the service: `tools.length === 0 → null` (`:51-53`).
///
/// This one is *not* redundant with [`CallerGate::should_generate`] — legacy
/// checks both, and the service returns before building any prompt.
pub fn service_skips_empty_batch(tools: &[ToolInfo<'_>]) -> bool {
    tools.is_empty()
}

/// `src/query.ts:1437-1466`: pair each `tool_use` block with the
/// `tool_result` that answers its id, keeping provider order.
///
/// The pairing is a linear `find` per block, so the FIRST result carrying that
/// `tool_use_id` wins and later duplicates are ignored. A block with no
/// matching result — or a result without a `content` field — gets legacy's
/// `null` (`:1461-1464`), which serializes to the four characters `null`, not
/// to `[unable to serialize]`.
pub fn collect_tool_infos<'a>(
    blocks: &[(&'a str, &'a str, &'a Value)], // (id, name, input)
    results: &[(&'a str, &'a Value)],         // (tool_use_id, result block)
) -> Vec<ToolInfo<'a>> {
    blocks
        .iter()
        .map(|&(id, name, input)| {
            static NO_OUTPUT: Value = Value::Null;
            let output = results
                .iter()
                .find(|&&(result_id, _)| result_id == id)
                .and_then(|(_, block)| block.get("content"))
                .unwrap_or(&NO_OUTPUT);
            ToolInfo {
                name,
                input: Serialized::Value(input),
                output: Serialized::Value(output),
            }
        })
        .collect()
}

/// `src/query.ts:1421-1434`: the last assistant message's LAST text block.
///
/// Empty content, content with no text block, and a text block whose `text`
/// field is absent all yield `None`, which means no prefix line (`:65`).
pub fn extract_last_assistant_text(blocks: Option<&[Value]>) -> Option<&str> {
    let text_blocks: Vec<&Value> = blocks?
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .collect();
    text_blocks
        .last()
        .and_then(|block| block.get("text"))
        .and_then(Value::as_str)
}

/// `src/services/toolUseSummary/toolUseSummaryGenerator.ts:83-89`: keep the
/// `text` blocks, join with no separator, trim, and turn an empty result into
/// `None` (`summary || null`).
///
/// The `filter` runs on `response.message.content`, so a missing content array
/// is legacy's `TypeError` into the outer `catch` — which also yields `None`.
/// Modeled here by returning `None` from the caller's `Option`, not by
/// inventing an error.
///
/// Trim caveat, recorded rather than emulated: JS `String.trim()` strips
/// U+FEFF, Rust's does not. Not pinned because the probe could not reach it
/// through `queryHaiku`'s typed content.
pub fn shape_summary_text(blocks: &[Value]) -> Option<String> {
    let joined = blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .map(|block| {
            block
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
        })
        .collect::<String>();
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Effecting layer — the wired production seam
// ---------------------------------------------------------------------------

/// Legacy `process.env.CLAUDE_CODE_EMIT_TOOL_USE_SUMMARIES`, tested with
/// `isEnvTruthy` at `src/query/config.ts:36-38`. Exported so the turn loop
/// gates on the same name the service documents.
pub const EMIT_TOOL_USE_SUMMARIES_ENV: &str = "CLAUDE_CODE_EMIT_TOOL_USE_SUMMARIES";

/// The worker's own provider-request ceiling. Legacy inherits `queryHaiku`'s
/// request timeout; Rust caps the advisory call explicitly so a wedged
/// provider cannot hold the pending slot past the next round.
pub const GENERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the next round waits on the worker. Legacy does `await
/// pendingToolUseSummary` with no extra cap (`query.ts:1055-1059`) — the
/// promise's own request timeout bounds it — so the Rust drain waits past
/// the worker's request ceiling rather than inventing a shorter budget:
/// dropping a summary that legacy would deliver (a slow-but-successful
/// summary call) would be a silent divergence.
pub const DEFAULT_DRAIN_WAIT: Duration = Duration::from_secs(31);

/// The SDK wire shape — legacy yields exactly this from
/// `src/QueryEngine.ts:959-965` (`type`, `summary`, `preceding_tool_use_ids`,
/// `session_id`), plus the `uuid` the message itself carries
/// (`src/utils/messages.ts:5108-5119`), which
/// `SDKToolUseSummaryMessageSchema` requires. The main loop writes it to the
/// stream-json stdout directly (best-effort like legacy's SDK enqueue); the
/// `output` module has no `StructuredMessage` arm for it on purpose — the
/// message is SDK-only, never a transcript entry, and `output.rs` is another
/// lane's file.
pub fn summary_envelope(
    summary: &str,
    preceding_tool_use_ids: &[String],
    uuid: &str,
    session_id: &str,
) -> Value {
    json!({
        "type": "tool_use_summary",
        "summary": summary,
        "preceding_tool_use_ids": preceding_tool_use_ids,
        "uuid": uuid,
        "session_id": session_id,
    })
}

/// One spawned, not-yet-drained summary generation — legacy's
/// `nextPendingToolUseSummary` promise (`src/query.ts:1469-1481`).
pub struct PendingGeneration {
    join: JoinHandle<()>,
    rx: Receiver<Option<String>>,
}

pub(crate) struct SummaryTarget {
    settings: Settings,
    kind: ProviderKind,
    signer: Option<std::sync::Arc<dyn RequestSigner>>,
}

impl SummaryTarget {
    /// A summary-specific deployment wins over the old small/fast override. The
    /// legacy default-fast environment setting only applies without a tier mapping.
    pub(crate) fn resolve(config: &Value, parent: &ApiClient) -> Option<Self> {
        Self::resolve_with(config, parent, |key| std::env::var(key).ok())
    }

    fn resolve_with(
        config: &Value,
        parent: &ApiClient,
        env: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let mut settings = parent.settings_snapshot();
        let kind = parent.provider();
        settings.provider = Some(kind);
        let read = |key| env(key).filter(|id| !id.trim().is_empty());
        let explicit = read("CODENESS_TOOL_USE_SUMMARY_MODEL")
            .or_else(|| read("ANTHROPIC_SMALL_FAST_MODEL"))
            .or_else(|| {
                if config["modelSelection"]["fast"].is_null() {
                    read("ANTHROPIC_DEFAULT_HAIKU_MODEL")
                } else {
                    None
                }
            });
        let model = match explicit {
            Some(id) => id,
            None => AgentModelRoutes::from_settings(config, &settings)
                .resolve_tier(ModelTier::Fast, &settings.model)
                .ok()?,
        };
        if model.is_empty() || model.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        let native_model_policy = matches!(kind, ProviderKind::Bedrock | ProviderKind::Vertex)
            || (kind == ProviderKind::Anthropic && parent.is_first_party_endpoint());
        let allowed = if native_model_policy {
            crate::model_runtime::user_model_allowed(&model, config, kind, &settings.config_dir)
        } else {
            crate::model_runtime::compat_deployment_allowed(&model, config)
        };
        if !allowed {
            return None;
        }
        settings.model = model;
        let signer = parent.request_signer();
        if adapter_for(kind).auth_scheme() == AuthScheme::Signed && signer.is_none() {
            return None;
        }
        Some(Self {
            settings,
            kind,
            signer,
        })
    }
}

/// Spawn the model call behind [`generate_with`], mirroring the legacy
/// fire-and-forget: `query.ts:1468` assigns the promise and the loop keeps
/// going without awaiting it. The worker owns its own
/// [`crate::api::CancellationToken`], rebuilt client, and model override —
/// `send_rich` is blocking, so a synchronous "don't block the next API call"
/// needs a thread. A panic or send failure inside the worker surfaces through
/// the dropped channel and resolves to `None`, which is legacy's
/// `catch { logError; return null }` (`:90-96`) under
/// [`E_TOOL_USE_SUMMARY_GENERATION_FAILED`]: the summary is advisory, and no
/// generation failure may ever fail the turn that awaits it.
pub fn spawn_generation(
    target: SummaryTarget,
    request: ToolUseSummaryRequest,
    timeout: Duration,
) -> PendingGeneration {
    let (tx, rx) = mpsc::channel();
    let join = std::thread::spawn(move || {
        let summary = generate_with(target, &request, timeout).ok().flatten();
        // A dropped receiver means the run ended before the next drain — the
        // summary was advisory, so nothing here escalates.
        let _ = tx.send(summary);
    });
    PendingGeneration { join, rx }
}

/// The turn loop's one-slot summary register: the pending worker plus the
/// tool ids its label describes (what legacy's `createToolUseSummaryMessage`
/// stamps into `precedingToolUseIds`, `src/utils/messages.ts:5108-5119`). The
/// slot is single because legacy keeps exactly one `nextPendingToolUseSummary`
/// per query-loop state, and a round that spawns overwrites nothing — the
/// previous round's slot was already drained at its top.
#[derive(Default)]
pub struct SummaryTurnState {
    pub(crate) model_settings: Value,
    pending: Option<PendingGeneration>,
    tool_use_ids: Vec<String>,
}

impl SummaryTurnState {
    pub fn set(&mut self, pending: PendingGeneration, tool_use_ids: Vec<String>) {
        self.pending = Some(pending);
        self.tool_use_ids = tool_use_ids;
    }

    /// Take the slot for draining (legacy reads `pendingToolUseSummary` and
    /// clears it in the same state transition, `src/query.ts:318,1096`).
    pub fn take(&mut self) -> Option<(PendingGeneration, Vec<String>)> {
        self.pending
            .take()
            .map(|worker| (worker, std::mem::take(&mut self.tool_use_ids)))
    }
}

impl PendingGeneration {
    /// Resolve the pending summary, waiting at most `wait` for the worker
    /// (legacy awaits the promise at the top of the next round, `:1055-1059`;
    /// the worker's own request is capped by the `timeout` handed to
    /// [`spawn_generation`], so this cannot hang past it). A timed-out or
    /// panicked worker yields `None` and the turn proceeds without a label.
    pub fn resolve(self, wait: Duration) -> Option<String> {
        match self.rx.recv_timeout(wait) {
            Ok(summary) => summary,
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                // Dropping the handle detaches the worker (standard
                // `JoinHandle` semantics): the thread holds only an owned
                // client + request, its send is already ignored, and its
                // HTTP call is bounded by the `GENERATION_TIMEOUT` the
                // client was built with — so it terminates on its own.
                // This toolchain exposes neither `abort` nor `detach`.
                drop(self.join);
                None
            }
        }
    }
}

/// The wired equivalent of legacy's `generateToolUseSummary`
/// (`src/services/toolUseSummary/toolUseSummaryGenerator.ts:45-97`): build the
/// request, collect one tool-less, thinking-disabled turn, and shape the reply
/// text. The blocking client accepts SSE or JSON on the wire. `Ok(None)` is legacy's
/// `null` — the service's own "failed but harmless" answer, which every caller
/// swallows.
pub fn generate_with(
    target: SummaryTarget,
    request: &ToolUseSummaryRequest,
    timeout: Duration,
) -> anyhow::Result<Option<String>> {
    let mut client = ApiClient::new_for_provider(target.settings, target.kind)?;
    if let Some(signer) = target.signer {
        client.set_request_signer(signer);
    }
    // Legacy caps this call by its own budget, not the main request's; the
    // per-client timeout is the closest Rust knob and keeps a wedged provider
    // from stalling the next drain.
    let client = client.with_timeout(timeout)?;
    // Legacy tags this call `querySource: 'tool_use_summary_generation'`
    // (`src/services/toolUseSummary/toolUseSummaryGenerator.ts:74`), which is
    // NOT on `FOREGROUND_529_RETRY_SOURCES` — during a capacity cascade the
    // summary is dropped on the first 529 rather than retried
    // (`src/services/api/withRetry.ts:317-325`). The tag is what makes the
    // transport apply that rule; an untagged client would retry.
    let client = client.with_query_source(QUERY_SOURCE);
    // Legacy wraps one string with `asSystemPrompt([…])`; the provider adapters
    // lift a single-text system RichMessage into the wire's system field
    // (`providers.rs:789-794`), which is how the `system` array in the test's
    // captured body arrives.
    let history = vec![
        RichMessage {
            role: "system".into(),
            content: request
                .system_prompt
                .iter()
                .map(|part| ContentBlock::Text(part.clone()))
                .collect(),
            is_meta: None,
        },
        RichMessage::user(request.user_prompt.clone()),
    ];
    let options = RichOptions {
        tools: Vec::new(),
        tool_choice: None,
        reasoning_effort: None,
        // The summary request disables thinking and never advertises tools.
        thinking_mode: Some("disabled".into()),
        thinking_budget_tokens: None,
        task_budget: None,
    };
    let cancel = CancellationToken::new();
    let turn = client.send_rich(&history, &options, &cancel)?;
    // Legacy reads `response.message.content` and catches everything else
    // (`:83-96`); a failed/cancelled provider turn has no blocks to shape, so
    // both fall into the same `Ok(None)` the caller swallows.
    if !matches!(turn.status, crate::api::TurnStatus::Completed) {
        return Ok(None);
    }
    let blocks: Vec<Value> = turn
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(json!({"type": "text", "text": text})),
            _ => None,
        })
        .collect();
    Ok(shape_summary_text(&blocks))
}


















































































































































































































































 































































































































































































































































































































































































































































































































 
