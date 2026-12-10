//! Token accounting over the internal message stream — port of
//! `src/utils/tokens.ts` (261 physical lines, 9 exports).
//!
//! Legacy's functions take the runtime `Message` union. Here both the input and
//! the usage payloads are `serde_json::Value`, matching the SDK-mapper idiom in
//! [`crate::messages`]: the transcript and bridge already carry JSON messages,
//! and a fixture can pin every field. Clock and RNG are never read.
//!
//! # Export → legacy consumer
//!
//! | Export | Legacy consumer(s) |
//! |---|---|
//! | [`get_token_usage`] | `compact.ts:645`, `SessionMemory.ts:330` |
//! | [`get_token_count_from_usage`] | `attachments.ts:3814`, `StatusLine.tsx` (via the walkers) |
//! | [`token_count_from_last_api_response`] | `attachments.ts:3814`, `claude.ts:2862`, `sessionMemoryCompact.ts:445` |
//! | [`final_context_tokens_from_last_response`] | `query.ts:510`, `:1140` |
//! | [`message_token_count_from_last_api_response`] | (no remaining live legacy caller; kept for API parity) |
//! | [`get_current_usage`] | `StatusLine.tsx:45`, `analyzeContext.ts:1163` |
//! | [`does_most_recent_assistant_message_exceed_200k`] | `StatusLine.tsx:205`, `query.ts:577` |
//! | [`get_assistant_message_content_length`] | `AgentTool.tsx:1098`, `processSlashCommand.tsx:248` |
//! | [`token_count_with_estimation`] | `autoCompact.ts:225`, `compact.ts:401`, `SessionMemory.ts:137`, `query.ts:638` |
//!
//! # Live Rust consumer
//!
//! The turn loop keeps the newest usage in `ToolRegistry::last_usage` and
//! computes `used_tokens` inline (`main.rs:13069`). That inline expression is
//! exactly [`token_count_from_last_api_response`] over a one-message history;
//! [`crate::messages`]'s `synthetic` assertions and the
//! [`crate::attachments::token_count_from_usage`] duplicate are the reasons the
//! arithmetic is exposed here rather than duplicated a third time. The live
//! wiring point is recorded in the lane report.
//!
//! # Attachment residuals
//!
//! `roughTokenCountEstimationForMessage` counts `attachment` messages by first
//! calling `normalizeAttachmentForAPI`. That normalizer is not ported (it is a
//! large, tool-owned mapping), so [`rough_token_count_estimation_for_message`]
//! delegates attachments to a caller-provided estimator. The plain
//! [`token_count_with_estimation`] passes `0` for attachments — an explicit
//! undercount, not an invented serialization estimate. A caller that needs the
//! legacy number must supply the normalizer via
//! [`token_count_with_estimation_with`].

use serde_json::Value;

use crate::bridge_init::{
    CANCEL_MESSAGE, INTERRUPT_MESSAGE, INTERRUPT_MESSAGE_FOR_TOOL_USE, NO_RESPONSE_REQUESTED,
    REJECT_MESSAGE,
};

/// Counts reported for one model response. A missing field differs from zero.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReportedOutputUsage {
    pub(crate) reasoning: Option<u64>,
    output: Option<u64>,
}

impl ReportedOutputUsage {
    pub(crate) fn from_usage(usage: Option<&Value>) -> Self {
        let Some(usage) = usage else {
            return Self::default();
        };
        let reasoning = [
            "/completion_tokens_details/reasoning_tokens",
            "/output_tokens_details/reasoning_tokens",
        ]
        .iter()
        .filter_map(|path| usage.pointer(path).and_then(Value::as_u64))
        .max();
        let output = ["output_tokens", "completion_tokens"]
            .iter()
            .find_map(|key| usage.get(*key).and_then(Value::as_u64));
        Self { reasoning, output }
    }
}

impl std::fmt::Display for ReportedOutputUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.reasoning, self.output) {
            (Some(reasoning), Some(output)) => write!(
                f,
                "Last reported response used {reasoning} reasoning tokens out of {output} output tokens."
            ),
            (None, Some(output)) => write!(
                f,
                "Last reported response used {output} output tokens. Reasoning usage was not reported."
            ),
            (Some(reasoning), None) => write!(
                f,
                "Last reported response used {reasoning} reasoning tokens. Total output usage was not reported."
            ),
            (None, None) => {
                f.write_str("No provider-reported output or reasoning usage is available.")
            }
        }
    }
}

/// Usage of completed main-model responses to one user prompt, including
/// tool rounds. Transport attempts that never return usage are not estimated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PromptOutputUsage {
    responses: u32,
    reasoning_tokens: u64,
    reasoning_reports: u32,
    output_tokens: u64,
    output_reports: u32,
}

impl PromptOutputUsage {
    pub(crate) fn record(&mut self, usage: Option<&Value>) {
        let latest = ReportedOutputUsage::from_usage(usage);
        self.responses = self.responses.saturating_add(1);
        if let Some(count) = latest.reasoning {
            self.reasoning_tokens = self.reasoning_tokens.saturating_add(count);
            self.reasoning_reports = self.reasoning_reports.saturating_add(1);
        }
        if let Some(count) = latest.output {
            self.output_tokens = self.output_tokens.saturating_add(count);
            self.output_reports = self.output_reports.saturating_add(1);
        }
    }

    pub(crate) fn multiple(self) -> Option<Self> {
        (self.responses > 1).then_some(self)
    }

    pub(crate) fn status(self, latest: ReportedOutputUsage) -> String {
        let mut line = latest.to_string();
        if self.responses > 1 {
            let metric = |name: &str, total, reported| {
                if reported == 0 {
                    format!("no {name} count")
                } else if reported == self.responses {
                    format!("{total} {name} tokens")
                } else {
                    format!(
                        "{total} {name} tokens ({reported}/{} reported)",
                        self.responses
                    )
                }
            };
            line.push_str(&format!(
                "\nAcross {} main-model responses, the provider reported {} and {}.",
                self.responses,
                metric("reasoning", self.reasoning_tokens, self.reasoning_reports),
                metric("output", self.output_tokens, self.output_reports),
            ));
        }
        line
    }
}

/// `SYNTHETIC_MODEL` (`src/utils/messages.ts:300`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SYNTHETIC_MODEL: &str = "<synthetic>";

/// `SYNTHETIC_MESSAGES` (`src/utils/messages.ts:302-308`), reusing the
/// constants `bridge_init.rs` already pins.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SYNTHETIC_MESSAGES: [&str; 5] = [
    INTERRUPT_MESSAGE,
    INTERRUPT_MESSAGE_FOR_TOOL_USE,
    CANCEL_MESSAGE,
    REJECT_MESSAGE,
    NO_RESPONSE_REQUESTED,
];

/// `THRESHOLD` inside `doesMostRecentAssistantMessageExceed200k`
/// (`tokens.ts:160`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MOST_RECENT_ASSISTANT_THRESHOLD: i64 = 200_000;

/// `IMAGE_MAX_TOKEN_SIZE` (`microCompact.ts:38`), used by
/// `roughTokenCountEstimationForBlock` for image/document blocks.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const IMAGE_MAX_TOKEN_SIZE: i64 = 2_000;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn json_i64(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_u64().map(|value| value as i64))
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn rough_tokens(content: &str) -> i64 {
    crate::compact::rough_token_count(content)
}

/// JS truthiness for the content values these counters branch on.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `getTokenUsage` (`tokens.ts:7-20`): the newest response's usage, excluding
/// the synthetic records that carry a zeroed usage object.
///
/// The order of legacy's guards is preserved: `type === 'assistant'`, the
/// `usage` key exists, the first block is not one of the synthetic text
/// messages, and the model is not `SYNTHETIC_MODEL`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_token_usage(message: &Value) -> Option<&Value> {
    if message.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let inner = message.get("message")?;
    let usage = inner.get("usage")?;
    if !usage.is_object() {
        return None;
    }
    let first_block = inner
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first());
    if let Some(block) = first_block
        && block.get("type").and_then(Value::as_str) == Some("text")
        && block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| SYNTHETIC_MESSAGES.contains(&text))
    {
        return None;
    }
    if inner.get("model").and_then(Value::as_str) == Some(SYNTHETIC_MODEL) {
        return None;
    }
    Some(usage)
}

/// `getAssistantMessageId` (`tokens.ts:28-36`): the API response id shared by
/// the split assistant records of one streamed response.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn get_assistant_message_id(message: &Value) -> Option<&str> {
    if message.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let inner = message.get("message")?;
    if inner.get("model").and_then(Value::as_str) == Some(SYNTHETIC_MODEL) {
        return None;
    }
    inner.get("id").and_then(Value::as_str)
}

/// `getTokenCountFromUsage` (`tokens.ts:46-52`):
/// `input + cache_creation + cache_read + output`, with the two cache buckets
/// defaulting to 0.
///
/// [`crate::attachments::token_count_from_usage`] is the same arithmetic over
/// the provider spellings; this entry point is the named `tokens.ts` export and
/// accepts the Anthropic spelling only, like legacy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_token_count_from_usage(usage: &Value) -> i64 {
    json_i64(usage, "input_tokens").unwrap_or(0)
        + json_i64(usage, "cache_creation_input_tokens").unwrap_or(0)
        + json_i64(usage, "cache_read_input_tokens").unwrap_or(0)
        + json_i64(usage, "output_tokens").unwrap_or(0)
}

/// `tokenCountFromLastAPIResponse` (`tokens.ts:54-66`): walk backwards to the
/// newest assistant record with real usage, else `0`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn token_count_from_last_api_response(messages: &[Value]) -> i64 {
    messages
        .iter()
        .rev()
        .find_map(get_token_usage)
        .map(get_token_count_from_usage)
        .unwrap_or(0)
}

/// `finalContextTokensFromLastResponse` (`tokens.ts:78-124`).
///
/// Uses `usage.iterations[-1]` when the array is non-empty, else the top-level
/// `input_tokens + output_tokens`. Both paths exclude cache tokens.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn final_context_tokens_from_last_response(messages: &[Value]) -> i64 {
    for message in messages.iter().rev() {
        let Some(usage) = get_token_usage(message) else {
            continue;
        };
        if let Some(iterations) = usage.get("iterations").and_then(Value::as_array)
            && let Some(last) = iterations.last()
        {
            return json_i64(last, "input_tokens").unwrap_or(0)
                + json_i64(last, "output_tokens").unwrap_or(0);
        }
        return json_i64(usage, "input_tokens").unwrap_or(0)
            + json_i64(usage, "output_tokens").unwrap_or(0);
    }
    0
}

/// `messageTokenCountFromLastAPIResponse` (`tokens.ts:134-149`): only
/// `output_tokens` from the newest usage-bearing record.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn message_token_count_from_last_api_response(messages: &[Value]) -> i64 {
    messages
        .iter()
        .rev()
        .find_map(get_token_usage)
        .and_then(|usage| json_i64(usage, "output_tokens"))
        .unwrap_or(0)
}

/// The four buckets `getCurrentUsage` returns (`tokens.ts:138-157`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CurrentUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_input_tokens: i64,
    pub cache_read_input_tokens: i64,
}

/// `getCurrentUsage` (`tokens.ts:138-157`): the newest real usage, or `None`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_current_usage(messages: &[Value]) -> Option<CurrentUsage> {
    let usage = messages.iter().rev().find_map(get_token_usage)?;
    Some(CurrentUsage {
        input_tokens: json_i64(usage, "input_tokens").unwrap_or(0),
        output_tokens: json_i64(usage, "output_tokens").unwrap_or(0),
        cache_creation_input_tokens: json_i64(usage, "cache_creation_input_tokens").unwrap_or(0),
        cache_read_input_tokens: json_i64(usage, "cache_read_input_tokens").unwrap_or(0),
    })
}

/// `doesMostRecentAssistantMessageExceed200k` (`tokens.ts:159-167`).
///
/// `findLast` selects the newest record by `type` alone; a synthetic newest
/// record then yields `false` even when an earlier real response exceeded the
/// threshold.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn does_most_recent_assistant_message_exceed_200k(messages: &[Value]) -> bool {
    let Some(last_assistant) = messages
        .iter()
        .rev()
        .find(|message| message.get("type").and_then(Value::as_str) == Some("assistant"))
    else {
        return false;
    };
    get_token_usage(last_assistant)
        .map(get_token_count_from_usage)
        .is_some_and(|tokens| tokens > MOST_RECENT_ASSISTANT_THRESHOLD)
}

/// `getAssistantMessageContentLength` (`tokens.ts:177-196`): the character
/// length of everything the model generated, in UTF-16 code units.
///
/// Text, thinking and redacted-thinking data count verbatim; a `tool_use`
/// block counts `jsonStringify(input)`. Signature deltas, images and every
/// other block contribute nothing, matching legacy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_assistant_message_content_length(message: &Value) -> usize {
    let Some(content) = message
        .get("message")
        .and_then(|inner| inner.get("content"))
        .and_then(Value::as_array)
    else {
        return 0;
    };
    let mut length = 0usize;
    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                length += js_len(block.get("text").and_then(Value::as_str).unwrap_or(""))
            }
            Some("thinking") => {
                length += js_len(block.get("thinking").and_then(Value::as_str).unwrap_or(""))
            }
            Some("redacted_thinking") => {
                length += js_len(block.get("data").and_then(Value::as_str).unwrap_or(""))
            }
            Some("tool_use") => {
                length += js_len(&crate::remote_session::json_stringify(
                    block.get("input").unwrap_or(&Value::Null),
                ));
            }
            _ => {}
        }
    }
    length
}

/// `roughTokenCountEstimationForMessages` (`src/services/tokenEstimation.ts:327-338`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn rough_token_count_estimation_for_messages(messages: &[Value]) -> i64 {
    rough_token_count_estimation_for_messages_with(messages, &|_| 0)
}

/// [`rough_token_count_estimation_for_messages`] with the attachment
/// normalizer supplied by the caller.
///
/// `attachment_tokens` replaces legacy's
/// `normalizeAttachmentForAPI(message.attachment)` walk. It receives the whole
/// `attachment` object. The plain entry point passes `0`, the documented
/// residual described in the module docs.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn rough_token_count_estimation_for_messages_with(
    messages: &[Value],
    attachment_tokens: &dyn Fn(&Value) -> i64,
) -> i64 {
    messages
        .iter()
        .map(|message| rough_token_count_estimation_for_message(message, attachment_tokens))
        .sum()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn rough_token_count_estimation_for_message(
    message: &Value,
    attachment_tokens: &dyn Fn(&Value) -> i64,
) -> i64 {
    let message_type = message.get("type").and_then(Value::as_str);
    if matches!(message_type, Some("assistant" | "user"))
        && let Some(content) = message
            .get("message")
            .and_then(|inner| inner.get("content"))
        && js_truthy(content)
    {
        return rough_token_count_estimation_for_content(content);
    }
    if message_type == Some("attachment")
        && let Some(attachment) = message.get("attachment")
        && js_truthy(attachment)
    {
        return attachment_tokens(attachment);
    }
    0
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn rough_token_count_estimation_for_content(content: &Value) -> i64 {
    if !js_truthy(content) {
        return 0;
    }
    if let Some(text) = content.as_str() {
        return rough_tokens(text);
    }
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .map(rough_token_count_estimation_for_block)
                .sum()
        })
        .unwrap_or(0)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn rough_token_count_estimation_for_block(block: &Value) -> i64 {
    if let Some(text) = block.as_str() {
        return rough_tokens(text);
    }
    match block.get("type").and_then(Value::as_str) {
        Some("text") => rough_tokens(block.get("text").and_then(Value::as_str).unwrap_or("")),
        Some("image" | "document") => IMAGE_MAX_TOKEN_SIZE,
        Some("tool_result") => {
            rough_token_count_estimation_for_content(block.get("content").unwrap_or(&Value::Null))
        }
        Some("tool_use") => {
            // `block.name + jsonStringify(block.input ?? {})`.
            let empty = Value::Object(serde_json::Map::new());
            let input = match block.get("input") {
                Some(input) if !input.is_null() => input,
                _ => &empty,
            };
            rough_tokens(&format!(
                "{}{}",
                block.get("name").and_then(Value::as_str).unwrap_or(""),
                crate::remote_session::json_stringify(input)
            ))
        }
        Some("thinking") => {
            rough_tokens(block.get("thinking").and_then(Value::as_str).unwrap_or(""))
        }
        Some("redacted_thinking") => {
            rough_tokens(block.get("data").and_then(Value::as_str).unwrap_or(""))
        }
        _ => rough_tokens(&crate::remote_session::json_stringify(block)),
    }
}

/// `tokenCountWithEstimation` (`tokens.ts:214-261`): the newest response's
/// full context plus a rough estimate of everything added after it.
///
/// `i` is walked back to the FIRST split sibling carrying the same response id,
/// so tool results interleaved between the split records are all estimated.
/// A different response id is a boundary; a non-assistant record (user,
/// attachment, …) does not stop the walk.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn token_count_with_estimation(messages: &[Value]) -> i64 {
    token_count_with_estimation_with(messages, &|_| 0)
}

/// [`token_count_with_estimation`] with the attachment estimator forwarded to
/// [`rough_token_count_estimation_for_messages_with`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn token_count_with_estimation_with(
    messages: &[Value],
    attachment_tokens: &dyn Fn(&Value) -> i64,
) -> i64 {
    let mut index = messages.len();
    while index > 0 {
        index -= 1;
        let message = &messages[index];
        let Some(usage) = get_token_usage(message) else {
            continue;
        };
        if let Some(response_id) = get_assistant_message_id(message) {
            let mut cursor = index;
            while cursor > 0 {
                cursor -= 1;
                match get_assistant_message_id(&messages[cursor]) {
                    Some(prior_id) if prior_id == response_id => index = cursor,
                    Some(_) => break,
                    None => {}
                }
            }
        }
        return get_token_count_from_usage(usage)
            + rough_token_count_estimation_for_messages_with(
                &messages[index + 1..],
                attachment_tokens,
            );
    }
    rough_token_count_estimation_for_messages_with(messages, attachment_tokens)
}

































































































































































































































































































































































 
