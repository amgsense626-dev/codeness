//! Port of `src/utils/contextAnalysis.ts` — the compaction token breakdown.
//!
//! `analyzeContext(messages)` (`:27`) walks the normalized conversation and
//! buckets its estimated tokens into human/assistant text, per-tool request and
//! result totals, local-command output, "other" blocks, attachments and
//! duplicate `Read`s; `tokenStatsToStatsigMetrics` (`:195`) flattens that into
//! the fields legacy spreads into its `tengu_compact` event
//! (`src/services/compact/compact.ts:686-700`). The inventory row for this file
//! recorded zero Rust hits; this module is the owner.
//!
//! Rust has no `tengu_compact` emitter — `telemetry::install()` is deliberately
//! not called (`main.rs:210`) — so the module is a pure, unit-tested surface
//! with no production caller. That matches what the analysis does in an
//! external legacy build: it only feeds an event that is debug-only there.
//!
//! # What is an input
//!
//! Legacy first counts `msg.type === 'attachment'` rows by
//! `attachment.type || 'unknown'` (`:47-52`), then calls
//! `normalizeMessagesForAPI` (`:54`) and walks the result. Normalization
//! (attachment reordering, virtual-message stripping, oversized-media error
//! block stripping) belongs to the message layer, not to this analysis, so
//! [`analyze_context`] takes the attachment type names and the already
//! normalized messages as plain data. Content blocks are
//! [`serde_json::Value`]s because the only thing legacy measures is
//! `JSON.stringify(block).length / 4`.
//!
//! # JS semantics that are load-bearing
//!
//! * `roughTokenCountEstimation` measures UTF-16 code units and rounds with
//!   `Math.round`; [`crate::compact::rough_token_count`] already implements
//!   that (see its tests).
//! * `JSON.stringify` escapes `"`, `\` and control characters and leaves
//!   non-ASCII alone — the same characters `serde_json::to_string` emits. Key
//!   ORDER can differ (serde_json's map is sorted without `preserve_order`),
//!   which permutes characters without changing their count; every value here
//!   is a length, so the estimate is unaffected. Pinned by
//!   `block_estimates_measure_json_bytes_and_utf16_units`.
//! * `Math.round(x * 100)` is `floor(x * 100 + 0.5)` for the non-negative
//!   ratios possible here; [`js_round`] spells that out.
//! * Tool and attachment tallies are listed in first-encounter order, which is
//!   JS `Map` iteration order.

use std::collections::HashMap;

use serde_json::Value;

use crate::compact::{compact_json_stringify, rough_token_count};

/// One normalized message's content: legacy's `typeof content === 'string'`
/// branch (`:59`) or its block array (`:69`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum AnalysisContent {
    Text(String),
    Blocks(Vec<Value>),
}

/// The message roles the analysis distinguishes. Attachments are counted before
/// normalization and therefore have no role of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum AnalysisRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AnalysisMessage {
    pub role: AnalysisRole,
    pub content: AnalysisContent,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AnalysisMessage {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: AnalysisRole::User,
            content: AnalysisContent::Text(text.into()),
        }
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self {
            role: AnalysisRole::Assistant,
            content: AnalysisContent::Text(text.into()),
        }
    }

    pub fn user_blocks(blocks: Vec<Value>) -> Self {
        Self {
            role: AnalysisRole::User,
            content: AnalysisContent::Blocks(blocks),
        }
    }

    pub fn assistant_blocks(blocks: Vec<Value>) -> Self {
        Self {
            role: AnalysisRole::Assistant,
            content: AnalysisContent::Blocks(blocks),
        }
    }
}

/// One duplicate-file-read row (`:84-94`): how many times the file was read and
/// the tokens attributable to the repeats.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct DuplicateRead {
    pub count: i64,
    pub tokens: i64,
}

/// `TokenStats` (`:15-25`). Maps are ordered vectors so first encounter order
/// is preserved, exactly like the JS `Map`s.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TokenStats {
    pub tool_requests: Vec<(String, i64)>,
    pub tool_results: Vec<(String, i64)>,
    pub human_messages: i64,
    pub assistant_messages: i64,
    pub local_command_outputs: i64,
    pub other: i64,
    pub attachments: Vec<(String, i64)>,
    pub duplicate_file_reads: Vec<(String, DuplicateRead)>,
    pub total: i64,
}

/// `increment` (`:191-193`): `map.set(key, (map.get(key) || 0) + value)`.
///
/// `index` maps a key to its slot in the ordered vector, so a repeated key is
/// an O(1) hash lookup instead of a linear scan. The vector is still appended
/// in first-encounter order, which is the JS `Map` order the output preserves.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn increment(
    map: &mut Vec<(String, i64)>,
    index: &mut HashMap<String, usize>,
    key: &str,
    value: i64,
) {
    if let Some(&position) = index.get(key) {
        map[position].1 = map[position].1.saturating_add(value);
    } else {
        index.insert(key.to_owned(), map.len());
        map.push((key.to_owned(), value));
    }
}

/// Everything the walk needs beyond [`TokenStats`]. The `HashMap`s replace the
/// linear `Map.get`/`Map.set` scans the ordered-vector form used to need; for a
/// long session that turned each `tool_result` into an O(tool_uses) lookup. The
/// `*_index` maps keep the output vectors in first-encounter order.
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct WalkState {
    tool_ids: HashMap<String, String>,
    read_tool_paths: HashMap<String, String>,
    file_reads: Vec<(String, (i64, i64))>,
    file_reads_index: HashMap<String, usize>,
    tool_requests_index: HashMap<String, usize>,
    tool_results_index: HashMap<String, usize>,
    attachments_index: HashMap<String, usize>,
}

/// `String(value)` for the one place legacy calls it (`:140-142`, the `Read`
/// tool's `file_path`). The Read tool always sends a string, so the other arms
/// only have to avoid panicking; the object form is JS's `[object Object]`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(boolean) => boolean.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Array(_) | Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// The block types `processBlock` (`:169-187`) puts in the `other` bucket.
/// Everything NOT in this list and not handled above reaches no bucket in
/// legacy either — only `stats.total` sees it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const OTHER_BLOCK_TYPES: [&str; 16] = [
    "image",
    "server_tool_use",
    "web_search_tool_result",
    "search_result",
    "document",
    "thinking",
    "redacted_thinking",
    "code_execution_tool_result",
    "mcp_tool_use",
    "mcp_tool_result",
    "container_upload",
    "web_fetch_tool_result",
    "bash_code_execution_tool_result",
    "text_editor_code_execution_tool_result",
    "tool_search_tool_result",
    "compaction",
];

/// `processBlock` (`:99-189`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn process_block(block: &Value, role: AnalysisRole, stats: &mut TokenStats, state: &mut WalkState) {
    let tokens = rough_token_count(&compact_json_stringify(block));
    stats.total = stats.total.saturating_add(tokens);

    let block_type = block.get("type").and_then(Value::as_str);
    match block_type {
        Some("text") => {
            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
            if role == AnalysisRole::User && text.contains("local-command-stdout") {
                stats.local_command_outputs = stats.local_command_outputs.saturating_add(tokens);
            } else if role == AnalysisRole::User {
                stats.human_messages = stats.human_messages.saturating_add(tokens);
            } else {
                stats.assistant_messages = stats.assistant_messages.saturating_add(tokens);
            }
        }
        Some("tool_use") => {
            // `'name' in block && 'id' in block` (`:127`), then
            // `block.name || 'unknown'` (`:128`).
            let (Some(name), Some(id)) = (
                block.get("name").and_then(Value::as_str),
                block.get("id").and_then(Value::as_str),
            ) else {
                return;
            };
            let tool_name = if name.is_empty() { "unknown" } else { name };
            increment(
                &mut stats.tool_requests,
                &mut state.tool_requests_index,
                tool_name,
                tokens,
            );
            // `Map.set` semantics: a repeated id keeps its first slot and takes
            // the latest value. Order is not observable for this map.
            state.tool_ids.insert(id.to_owned(), tool_name.to_owned());

            // `:133-144` — remember the Read tool's file path so its result
            // tokens can be attributed to the file.
            if tool_name == "Read" {
                if let Some(path) = block
                    .get("input")
                    .filter(|input| input.is_object())
                    .and_then(|input| input.get("file_path"))
                {
                    state.read_tool_paths.insert(id.to_owned(), js_string(path));
                }
            }
        }
        Some("tool_result") => {
            let Some(tool_use_id) = block.get("tool_use_id").and_then(Value::as_str) else {
                return;
            };
            // `toolIds.get(tool_use_id) || 'unknown'` (`:151`).
            let tool_name = state
                .tool_ids
                .get(tool_use_id)
                .map(String::as_str)
                .unwrap_or("unknown");
            increment(
                &mut stats.tool_results,
                &mut state.tool_results_index,
                tool_name,
                tokens,
            );

            if tool_name == "Read" {
                if let Some(path) = state.read_tool_paths.get(tool_use_id) {
                    if let Some(&position) = state.file_reads_index.get(path) {
                        let summary = &mut state.file_reads[position].1;
                        summary.0 = summary.0.saturating_add(1);
                        summary.1 = summary.1.saturating_add(tokens);
                    } else {
                        state
                            .file_reads_index
                            .insert(path.clone(), state.file_reads.len());
                        state.file_reads.push((path.clone(), (1, tokens)));
                    }
                }
            }
        }
        Some(other) if OTHER_BLOCK_TYPES.contains(&other) => {
            stats.other = stats.other.saturating_add(tokens);
        }
        _ => {}
    }
}

/// `analyzeContext` (`:27-97`).
///
/// `attachment_types` is the pre-normalization list of
/// `attachment.type || 'unknown'` values; `messages` is the normalized view
/// legacy builds with `normalizeMessagesForAPI`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn analyze_context(attachment_types: &[&str], messages: &[AnalysisMessage]) -> TokenStats {
    let mut stats = TokenStats::default();
    let mut state = WalkState::default();
    for attachment_type in attachment_types {
        increment(
            &mut stats.attachments,
            &mut state.attachments_index,
            attachment_type,
            1,
        );
    }

    for message in messages {
        match &message.content {
            AnalysisContent::Text(content) => {
                let tokens = rough_token_count(content);
                stats.total = stats.total.saturating_add(tokens);
                // `:63-68` — a plain string only mentions the marker; there
                // are no block-level type checks here.
                if message.role == AnalysisRole::User && content.contains("local-command-stdout") {
                    stats.local_command_outputs =
                        stats.local_command_outputs.saturating_add(tokens);
                } else if message.role == AnalysisRole::User {
                    stats.human_messages = stats.human_messages.saturating_add(tokens);
                } else {
                    stats.assistant_messages = stats.assistant_messages.saturating_add(tokens);
                }
            }
            AnalysisContent::Blocks(blocks) => {
                for block in blocks {
                    process_block(block, message.role, &mut stats, &mut state);
                }
            }
        }
    }

    // `:83-94` — only files read more than once are reported, and the repeat
    // cost is the floored per-read average times the extra reads.
    for (path, (count, total_tokens)) in state.file_reads {
        if count > 1 {
            let average_tokens_per_read = total_tokens / count;
            stats.duplicate_file_reads.push((
                path,
                DuplicateRead {
                    count,
                    tokens: average_tokens_per_read.saturating_mul(count - 1),
                },
            ));
        }
    }

    stats
}

/// ECMAScript `Math.round`, which is `floor(x + 0.5)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_round(value: f64) -> i64 {
    if value.is_nan() || value.is_infinite() {
        return 0;
    }
    (value + 0.5).floor() as i64
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn percent(part: i64, total: i64) -> i64 {
    if total <= 0 {
        return 0;
    }
    js_round((part as f64 / total as f64) * 100.0)
}

/// `tokenStatsToStatsigMetrics` (`:195-272`).
///
/// The returned pairs are the event fields in legacy's insertion order; the
/// names (including the raw tool names inside the key) are exactly the ones
/// the Statsig event carries.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn token_stats_to_statsig_metrics(stats: &TokenStats) -> Vec<(String, i64)> {
    let mut metrics: Vec<(String, i64)> = vec![
        ("total_tokens".into(), stats.total),
        ("human_message_tokens".into(), stats.human_messages),
        ("assistant_message_tokens".into(), stats.assistant_messages),
        (
            "local_command_output_tokens".into(),
            stats.local_command_outputs,
        ),
        ("other_tokens".into(), stats.other),
    ];

    for (attachment_type, count) in &stats.attachments {
        metrics.push((format!("attachment_{attachment_type}_count"), *count));
    }
    for (tool, tokens) in &stats.tool_requests {
        metrics.push((format!("tool_request_{tool}_tokens"), *tokens));
    }
    for (tool, tokens) in &stats.tool_results {
        metrics.push((format!("tool_result_{tool}_tokens"), *tokens));
    }

    let duplicate_total = stats
        .duplicate_file_reads
        .iter()
        .fold(0i64, |total, (_, duplicate)| {
            total.saturating_add(duplicate.tokens)
        });
    metrics.push(("duplicate_read_tokens".into(), duplicate_total));
    metrics.push((
        "duplicate_read_file_count".into(),
        i64::try_from(stats.duplicate_file_reads.len()).unwrap_or(i64::MAX),
    ));

    if stats.total > 0 {
        metrics.push((
            "human_message_percent".into(),
            percent(stats.human_messages, stats.total),
        ));
        metrics.push((
            "assistant_message_percent".into(),
            percent(stats.assistant_messages, stats.total),
        ));
        metrics.push((
            "local_command_output_percent".into(),
            percent(stats.local_command_outputs, stats.total),
        ));
        metrics.push((
            "duplicate_read_percent".into(),
            percent(duplicate_total, stats.total),
        ));

        let tool_request_total = stats
            .tool_requests
            .iter()
            .fold(0i64, |total, (_, tokens)| total.saturating_add(*tokens));
        let tool_result_total = stats
            .tool_results
            .iter()
            .fold(0i64, |total, (_, tokens)| total.saturating_add(*tokens));
        metrics.push((
            "tool_request_percent".into(),
            percent(tool_request_total, stats.total),
        ));
        metrics.push((
            "tool_result_percent".into(),
            percent(tool_result_total, stats.total),
        ));

        for (tool, tokens) in &stats.tool_requests {
            metrics.push((
                format!("tool_request_{tool}_percent"),
                percent(*tokens, stats.total),
            ));
        }
        for (tool, tokens) in &stats.tool_results {
            metrics.push((
                format!("tool_result_{tool}_percent"),
                percent(*tokens, stats.total),
            ));
        }
    }

    metrics
}






































































































































































































































































































































































































 
