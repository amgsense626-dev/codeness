//! Rejection-message builders and request-turn normalization — port of the
//! pure helpers in `src/utils/messages.ts`.
//!
//! Legacy source windows:
//! - `src/utils/messages.ts:234-240` — `AUTO_REJECT_MESSAGE`,
//!   `DONT_ASK_REJECT_MESSAGE`. Both are already ported in `permissions.rs`
//!   (`auto_reject_message`, `dont_ask_reject_message`) together with the
//!   `DENIAL_WORKAROUND_GUIDANCE` they embed; this module re-uses them instead
//!   of defining a second copy, and the tests below pin their bytes.
//! - `src/utils/messages.ts:257-310` — `AUTO_MODE_REJECTION_PREFIX`,
//!   `isClassifierDenial`, `buildYoloRejectionMessage`,
//!   `buildClassifierUnavailableMessage`.
//! - `src/utils/messages.ts:2187-2195`, `:2411-2515` — `mergeUserMessages`,
//!   `mergeAdjacentUserMessages`, `hoistToolResults`, `joinTextAtSeam`: the
//!   adjacent-user fold `normalizeMessagesForAPI` applies to every request.
//! - `src/utils/messages.ts:1989-2370`, `:4786-4989` — `normalizeMessagesForAPI`
//!   and its filter helpers; the content-based tail is ported as
//!   [`normalize_history_for_api`], with the unportable parts named there.
//!
//! The `feature('BASH_CLASSIFIER')` branch inside `buildYoloRejectionMessage`
//! is a bundle-time flag that no Rust call site can resolve, so it is a
//! caller-owned argument (the same idiom as `tools/bash_semantics.rs`'s
//! `BASH_CLASSIFIER_FEATURE`, `analytics.rs::route_event`, and
//! `native_installer::is_pid_based_locking_enabled`). Passing `false` yields
//! byte-identical output to the legacy offline/dead-code-eliminated build.

pub use crate::permissions::DENIAL_WORKAROUND_GUIDANCE;

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::api::{ContentBlock, RichMessage};
use crate::bridge_init::INTERRUPT_MESSAGE_FOR_TOOL_USE;
use crate::bridge_ui::strip_ansi;
use crate::tool_pairing::NO_CONTENT_MESSAGE;

/// `AUTO_MODE_REJECTION_PREFIX` (`src/utils/messages.ts:250-251`).
pub const AUTO_MODE_REJECTION_PREFIX: &str = "Permission for this action has been denied. Reason: ";

/// `isClassifierDenial` (`src/utils/messages.ts:257-259`).
///
/// A `startsWith` test only — the prefix carries the trailing space.
pub fn is_classifier_denial(content: &str) -> bool {
    content.starts_with(AUTO_MODE_REJECTION_PREFIX)
}

/// `buildYoloRejectionMessage` (`src/utils/messages.ts:267-282`).
///
/// `bash_classifier` is legacy's `feature('BASH_CLASSIFIER')`.
pub fn build_yolo_rejection_message(reason: &str, bash_classifier: bool) -> String {
    let rule_hint = if bash_classifier {
        "To allow this type of action in the future, the user can add a permission rule like \
         Bash(prompt: <description of allowed action>) to their settings. \
         At the end of your session, recommend what permission rules to add so you don't get blocked again."
    } else {
        "To allow this type of action in the future, the user can add a Bash permission rule to their settings."
    };

    format!(
        "{AUTO_MODE_REJECTION_PREFIX}{reason}. \
         If you have other tasks that don't depend on this action, continue working on those. \
         {DENIAL_WORKAROUND_GUIDANCE} \
         {rule_hint}"
    )
}

/// `buildClassifierUnavailableMessage` (`src/utils/messages.ts:288-298`).
pub fn build_classifier_unavailable_message(tool_name: &str, classifier_model: &str) -> String {
    format!(
        "{classifier_model} is temporarily unavailable, so auto mode cannot determine the safety of {tool_name} right now. \
         Wait briefly and then try this action again. \
         If it keeps failing, continue with other tasks that don't require this action and come back to it later. \
         Note: reading files, searching code, and other read-only operations do not require the classifier and can still be used."
    )
}

/// `mergeAdjacentUserMessages` (`src/utils/messages.ts:2451-2464`) — the fold
/// `normalizeMessagesForAPI` applies to every request.
///
/// The inline merge in the `case 'user'` arm (`messages.ts:2187-2195`, "If the
/// last message is also a user message, merge them") and the later
/// `mergeAdjacentUserMessages` pass (`:2337`) share this rule: a user turn is
/// folded into the immediately preceding user turn; every other role is a
/// boundary and starts a new turn. The input is never mutated.
pub fn merge_adjacent_user_messages(history: &[RichMessage]) -> Vec<RichMessage> {
    let mut merged: Vec<RichMessage> = Vec::with_capacity(history.len());
    for message in history {
        match merged.last_mut() {
            Some(previous) if previous.role == "user" && message.role == "user" => {
                *previous = merge_user_messages(previous, message);
            }
            _ => merged.push(message.clone()),
        }
    }
    merged
}

/// `mergeUserMessages` (`src/utils/messages.ts:2411-2449`).
///
/// The result keeps the first message's role and `isMeta`: legacy spreads
/// `...a` and only replaces `uuid` (`a.isMeta ? b.uuid : a.uuid`). The
/// `HISTORY_SNIP` branch at `:2414-2438` is the only one that recomputes
/// `isMeta`, and that feature is OFF in this build, so its rule does not
/// apply. `uuid` itself is not carried by [`RichMessage`].
fn merge_user_messages(a: &RichMessage, b: &RichMessage) -> RichMessage {
    RichMessage {
        role: a.role.clone(),
        content: hoist_tool_results(join_text_at_seam(&a.content, &b.content)),
        is_meta: a.is_meta,
    }
}

/// `joinTextAtSeam` (`src/utils/messages.ts:2505-2515`).
///
/// Concatenates the two content arrays, appending `\n` to `a`'s last text block
/// when the seam is text-text. Without the separator the API renders two
/// adjacent text blocks with no break, so queued prompts `"2 + 2"` + `"3 + 3"`
/// would arrive as `"2 + 23 + 3"`. The newline goes on `a`'s side so `b`'s
/// first block keeps its `startsWith` classification (the
/// `<system-reminder>` sibling logic depends on it). A non-text block on either
/// side of the seam gets no separator.
fn join_text_at_seam(a: &[ContentBlock], b: &[ContentBlock]) -> Vec<ContentBlock> {
    let mut content = a.to_vec();
    if matches!(
        (a.last(), b.first()),
        (Some(ContentBlock::Text(_)), Some(ContentBlock::Text(_)))
    ) && let Some(ContentBlock::Text(text)) = content.last_mut()
    {
        text.push('\n');
    }
    content.extend_from_slice(b);
    content
}

/// `hoistToolResults` (`src/utils/messages.ts:2470-2483`).
///
/// Stable partition: every result block moves ahead of the others, in its
/// original relative order, because the API rejects a `tool_result` that does
/// not follow its `tool_use`. `ToolReferences` is this port's second spelling
/// of a result — it encodes AS `{"type":"tool_result",...}` on every wire
/// (`providers.rs:456`, `:507`, `:568`) — so it is hoisted with
/// `ToolResult`, exactly as legacy hoists the containing `tool_result` block.
fn hoist_tool_results(content: Vec<ContentBlock>) -> Vec<ContentBlock> {
    let (results, others): (Vec<_>, Vec<_>) = content.into_iter().partition(|block| {
        matches!(
            block,
            ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. }
        )
    });
    results.into_iter().chain(others).collect()
}

// ---------------------------------------------------------------------------
// Request normalization — the filtering tail of `normalizeMessagesForAPI`
// ---------------------------------------------------------------------------
//
// `normalizeMessagesForAPI` (`src/utils/messages.ts:1989-2370`) runs on every
// outbound request (`src/services/api/claude.ts:1272`). This port originally
// carried only the adjacent-user merge; the filters below are the part of the
// same request copy that turn a resumed transcript into a shape every provider
// accepts. They are pure, so the unit tests can pin each rule separately while
// `tests/messages_wire_fixture.rs` pins the serialized request body.

/// `isThinkingBlock` (`src/utils/messages.ts:4776-4783`).
fn is_thinking_block(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
    )
}

/// `hasOnlyWhitespaceTextContent` (`src/utils/messages.ts:4840-4872`).
///
/// Empty content is NOT whitespace-only here — legacy's first line returns
/// `false`, so an empty assistant array survives this filter and is handled by
/// [`ensure_non_empty_assistant_content`] instead.
fn has_only_whitespace_text_content(content: &[ContentBlock]) -> bool {
    !content.is_empty()
        && content.iter().all(|block| match block {
            ContentBlock::Text(text) => js_trim(text).is_empty(),
            _ => false,
        })
}

/// `filterTrailingThinkingFromLastAssistant` (`src/utils/messages.ts:4786-4838`).
///
/// The API rejects an assistant message that ends on a thinking block, which is
/// the shape a cancelled or resumed prefill leaves behind. When every block is
/// thinking, legacy substitutes `[No message content]`; otherwise it keeps the
/// prefix up to the last non-thinking block.
fn filter_trailing_thinking_from_last_assistant(history: &[RichMessage]) -> Vec<RichMessage> {
    let mut messages = history.to_vec();
    let Some(last) = messages.last_mut() else {
        return messages;
    };
    if last.role != "assistant"
        || last.content.is_empty()
        || !is_thinking_block(last.content.last().expect("content is nonempty"))
    {
        return messages;
    }
    let last_valid = last
        .content
        .iter()
        .rposition(|block| !is_thinking_block(block));
    last.content = match last_valid {
        Some(index) => last.content[..=index].to_vec(),
        None => vec![ContentBlock::Text("[No message content]".into())],
    };
    messages
}

/// `filterWhitespaceOnlyAssistantMessages` (`src/utils/messages.ts:4874-4934`).
///
/// A stream cancelled after `"\n\n"` persists an assistant message the Anthropic
/// API rejects ("text content blocks must contain non-whitespace text"). Removing
/// it can leave two user turns adjacent, which legacy re-merges in the same
/// function; [`merge_adjacent_user_messages`] applies the identical rule here.
fn filter_whitespace_only_assistant_messages(history: &[RichMessage]) -> Vec<RichMessage> {
    let mut removed = false;
    let filtered: Vec<RichMessage> = history
        .iter()
        .filter(|message| {
            let whitespace_only =
                message.role == "assistant" && has_only_whitespace_text_content(&message.content);
            removed |= whitespace_only;
            !whitespace_only
        })
        .cloned()
        .collect();
    if removed {
        merge_adjacent_user_messages(&filtered)
    } else {
        filtered
    }
}

/// `ensureNonEmptyAssistantContent` (`src/utils/messages.ts:4936-4989`).
///
/// The API allows an empty FINAL assistant message (prefill) but not an empty
/// one earlier in the history. Legacy inserts `NO_CONTENT_MESSAGE`; the
/// `citations: []` it also carries has no representation in this port's
/// `Text` block and is not required by any provider wire.
fn ensure_non_empty_assistant_content(history: &[RichMessage]) -> Vec<RichMessage> {
    if history.is_empty() {
        return Vec::new();
    }
    let last = history.len() - 1;
    history
        .iter()
        .enumerate()
        .map(|(index, message)| {
            if index != last && message.role == "assistant" && message.content.is_empty() {
                RichMessage {
                    role: message.role.clone(),
                    content: vec![ContentBlock::Text(NO_CONTENT_MESSAGE.into())],
                    is_meta: message.is_meta,
                }
            } else {
                message.clone()
            }
        })
        .collect()
}

/// The request copy [`crate::api`] sends: the tail of `normalizeMessagesForAPI`
/// (`src/utils/messages.ts:2330-2368`), in legacy's order.
///
/// Not ported, each because the data model cannot carry it:
/// * `filterOrphanedThinkingOnlyMessages` (`:4996-5069`) groups by
///   `message.message.id`; [`RichMessage`] has no message id, so "another
///   message with the same id has non-thinking content" cannot be evaluated.
/// * `relocateToolReferenceSiblings` (`:1933-1987`) and the `[id:]` tagging are
///   gated behind Statsig `tengu_toolref_defer_j8m` / `HISTORY_SNIP`, both off
///   in this build (the same gates `tool_pairing.rs` documents).
/// * `sanitizeErrorToolResultContent` (`:1884-1931`) is already applied at the
///   wire encoder for `is_error` results (`providers.rs:420-448`).
pub fn normalize_history_for_api(history: &[RichMessage]) -> Vec<RichMessage> {
    let messages = filter_trailing_thinking_from_last_assistant(history);
    let messages = filter_whitespace_only_assistant_messages(&messages);
    let messages = ensure_non_empty_assistant_content(&messages);
    merge_adjacent_user_messages(&messages)
}

// ---------------------------------------------------------------------------
// SDK mappers — `src/utils/messages/mappers.ts`
// ---------------------------------------------------------------------------
//
// The legacy functions take and return the runtime `Message` / `SDKMessage`
// unions. This port keeps both sides as `serde_json::Value` objects for the
// same reason `remote_session.rs`'s `sdkMessageAdapter` port does: SDK messages
// arrive from stdin/bridge as JSON, the round-trip is key-for-key, and a golden
// fixture can pin every key. Clock and RNG are parameters because legacy calls
// `new Date().toISOString()` / `randomUUID()` inline.

/// `EXIT_PLAN_MODE_V2_TOOL_NAME` (`src/tools/ExitPlanModeTool/constants.ts:2`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const EXIT_PLAN_MODE_V2_TOOL_NAME: &str = "ExitPlanMode";

/// `LOCAL_COMMAND_STDOUT_TAG` (`src/constants/xml.ts:11`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const LOCAL_COMMAND_STDOUT_TAG: &str = "local-command-stdout";

/// `LOCAL_COMMAND_STDERR_TAG` (`src/constants/xml.ts:12`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const LOCAL_COMMAND_STDERR_TAG: &str = "local-command-stderr";

/// `SYNTHETIC_MODEL` (`src/utils/messages.ts:300`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const SYNTHETIC_MODEL: &str = "<synthetic>";

/// JavaScript truthiness for the handful of values these mappers branch on.
/// JSON has no `undefined`; a missing key is the `undefined` case and callers
/// test it with `Option::is_some_and(js_truthy)`.
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JS `String.prototype.trim` removes WhiteSpace ∪ LineTerminator, which
/// includes U+FEFF and excludes U+0085 — neither Rust `str::trim` set matches.
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

fn insert_present(map: &mut Map<String, Value>, key: &str, value: Option<&Value>) {
    if let Some(value) = value {
        map.insert(key.to_owned(), value.clone());
    }
}

/// `toInternalMessages` (`src/utils/messages/mappers.ts:26-74`).
///
/// Converts SDK stream messages back to the internal shape:
/// - `assistant` keeps `message`/`uuid` and stamps `timestamp` (legacy also
///   writes `requestId: undefined`, which serializes away);
/// - `user` falls back to a fresh UUID and the current time only for
///   `null`/missing fields (JS `??`, not `||`), and renames `isSynthetic` to
///   `isMeta`;
/// - `system/compact_boundary` becomes the internal informational message with
///   camelCase `compactMetadata`;
/// - every other subtype/type is dropped.
///
/// `now_iso` replaces `new Date().toISOString()`; `new_uuid` replaces
/// `randomUUID()`.
pub fn to_internal_messages(
    messages: &[Value],
    now_iso: &str,
    new_uuid: &mut dyn FnMut() -> String,
) -> Vec<Value> {
    let mut out = Vec::new();
    for message in messages {
        match message.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let mut map = Map::new();
                map.insert("type".into(), json!("assistant"));
                insert_present(&mut map, "message", message.get("message"));
                insert_present(&mut map, "uuid", message.get("uuid"));
                map.insert("timestamp".into(), json!(now_iso));
                out.push(Value::Object(map));
            }
            Some("user") => {
                let uuid = match message.get("uuid") {
                    Some(value) if !value.is_null() => value.clone(),
                    _ => json!(new_uuid()),
                };
                let timestamp = match message.get("timestamp") {
                    Some(value) if !value.is_null() => value.clone(),
                    _ => json!(now_iso),
                };
                let mut map = Map::new();
                map.insert("type".into(), json!("user"));
                insert_present(&mut map, "message", message.get("message"));
                map.insert("uuid".into(), uuid);
                map.insert("timestamp".into(), timestamp);
                insert_present(&mut map, "isMeta", message.get("isSynthetic"));
                out.push(Value::Object(map));
            }
            Some("system")
                if message.get("subtype").and_then(Value::as_str) == Some("compact_boundary") =>
            {
                let compact_metadata = message
                    .get("compact_metadata")
                    .map(from_sdk_compact_metadata)
                    .unwrap_or_else(|| Value::Object(Map::new()));
                let mut map = Map::new();
                map.insert("type".into(), json!("system"));
                map.insert("content".into(), json!("Conversation compacted"));
                map.insert("level".into(), json!("info"));
                map.insert("subtype".into(), json!("compact_boundary"));
                map.insert("compactMetadata".into(), compact_metadata);
                insert_present(&mut map, "uuid", message.get("uuid"));
                map.insert("timestamp".into(), json!(now_iso));
                out.push(Value::Object(map));
            }
            _ => {}
        }
    }
    out
}

/// `toSDKCompactMetadata` (`src/utils/messages/mappers.ts:78-93`).
///
/// Internal camelCase → SDK snake_case. `preserved_segment` is emitted only
/// when the internal segment is truthy (JS `seg && {…}`); a segment object with
/// missing members keeps only the members it has, because `JSON.stringify`
/// drops `undefined` properties.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_sdk_compact_metadata(meta: &Value) -> Value {
    let mut out = Map::new();
    insert_present(&mut out, "trigger", meta.get("trigger"));
    insert_present(&mut out, "pre_tokens", meta.get("preTokens"));
    if let Some(segment) = meta
        .get("preservedSegment")
        .filter(|value| js_truthy(value))
    {
        let mut preserved = Map::new();
        insert_present(&mut preserved, "head_uuid", segment.get("headUuid"));
        insert_present(&mut preserved, "anchor_uuid", segment.get("anchorUuid"));
        insert_present(&mut preserved, "tail_uuid", segment.get("tailUuid"));
        out.insert("preserved_segment".into(), Value::Object(preserved));
    }
    Value::Object(out)
}

/// `fromSDKCompactMetadata` (`src/utils/messages/mappers.ts:98-113`).
///
/// SDK snake_case → internal camelCase. This is the same conversion
/// `remote_session.rs` keeps privately for `convertCompactBoundaryMessage`;
/// the duplicate is recorded as a caller gap because that module is outside
/// this lane's write set.
pub fn from_sdk_compact_metadata(meta: &Value) -> Value {
    let mut out = Map::new();
    insert_present(&mut out, "trigger", meta.get("trigger"));
    insert_present(&mut out, "preTokens", meta.get("pre_tokens"));
    if let Some(segment) = meta
        .get("preserved_segment")
        .filter(|value| js_truthy(value))
    {
        let mut preserved = Map::new();
        insert_present(&mut preserved, "headUuid", segment.get("head_uuid"));
        insert_present(&mut preserved, "anchorUuid", segment.get("anchor_uuid"));
        insert_present(&mut preserved, "tailUuid", segment.get("tail_uuid"));
        out.insert("preservedSegment".into(), Value::Object(preserved));
    }
    Value::Object(out)
}

/// `isNotEmptyMessage` (`src/utils/messages.ts:689-720`).
///
/// The predicate legacy applies to every message on its way to the SDK wire
/// (`normalizeMessage`, `src/utils/queryHelpers.ts:102-131`) and to the TUI
/// list (`src/components/Messages.tsx:379`). Only a **single-block** text
/// message can be empty: a multi-block message is kept unconditionally
/// (`content.length > 1 → true`, "Skip multi-block messages for now"), as is
/// any message whose single block is not `text`. The three rejections are a
/// whitespace-only `text` and the two sentinels `NO_CONTENT_MESSAGE` /
/// `INTERRUPT_MESSAGE_FOR_TOOL_USE`, compared verbatim (untrimmed) once the
/// trim test passes.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_not_empty_message(message: &Value) -> bool {
    // `progress`, `attachment` and `system` messages are never filtered.
    if matches!(
        message.get("type").and_then(Value::as_str),
        Some("progress" | "attachment" | "system")
    ) {
        return true;
    }
    match message.get("message") {
        Some(body) => content_is_not_empty(body.get("content")),
        // Legacy dereferences `message.message` unconditionally; a value that
        // lacks it cannot be judged empty, so it passes through.
        None => true,
    }
}

/// The `message.message.content` half of [`is_not_empty_message`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn content_is_not_empty(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(blocks)) => content_blocks_are_not_empty(blocks),
        _ => true,
    }
}

/// The block-list half of [`is_not_empty_message`], shared with `output.rs`
/// whose `StructuredMessage` content blocks are the same JSON shape.
pub fn content_blocks_are_not_empty(blocks: &[Value]) -> bool {
    if blocks.is_empty() {
        return false;
    }
    if blocks.len() > 1 {
        return true;
    }
    let block = &blocks[0];
    if block.get("type").and_then(Value::as_str) != Some("text") {
        return true;
    }
    match block.get("text").and_then(Value::as_str) {
        Some(text) => {
            !text.trim().is_empty()
                && text != NO_CONTENT_MESSAGE
                && text != INTERRUPT_MESSAGE_FOR_TOOL_USE
        }
        // A `text` block without a string payload cannot match either
        // sentinel, so it is kept.
        None => true,
    }
}

/// `toSDKMessages` (`src/utils/messages/mappers.ts:115-181`).
///
/// Internal → SDK for the bridge/print replay paths. `session_id` is legacy's
/// `getSessionId()`; `plan` is `getPlan()` for the `ExitPlanMode` input
/// injection; `new_id` replaces the `randomUUID()` inside the synthetic
/// assistant message's `message.id`.
///
/// Assistant output also passes legacy's `isNotEmptyMessage` gate
/// (`src/utils/queryHelpers.ts:107`, `:129`): a single text block that is
/// whitespace-only, `NO_CONTENT_MESSAGE` or `INTERRUPT_MESSAGE_FOR_TOOL_USE`
/// produces no SDK message at all. `toSDKMessages` itself (`mappers.ts:115`)
/// has no such filter — legacy gets it from the `normalizeMessage` generator
/// that feeds every emit site — so the gate lives here, at the one Rust
/// boundary that turns internal messages into SDK messages.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_sdk_messages(
    messages: &[Value],
    session_id: &str,
    plan: Option<&str>,
    new_id: &mut dyn FnMut() -> String,
) -> Vec<Value> {
    let mut out = Vec::new();
    for message in messages {
        match message.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if !is_not_empty_message(message) {
                    continue;
                }
                let mut map = Map::new();
                map.insert("type".into(), json!("assistant"));
                insert_present(
                    &mut map,
                    "message",
                    Some(&normalize_assistant_message_for_sdk(message, plan)),
                );
                map.insert("session_id".into(), json!(session_id));
                map.insert("parent_tool_use_id".into(), Value::Null);
                insert_present(&mut map, "uuid", message.get("uuid"));
                insert_present(&mut map, "error", message.get("error"));
                out.push(Value::Object(map));
            }
            Some("user") => {
                let mut map = Map::new();
                map.insert("type".into(), json!("user"));
                if let Some(inner) = message.get("message") {
                    map.insert("message".into(), crate::api::responses_reasoning::public_message_value(inner));
                }
                map.insert("session_id".into(), json!(session_id));
                map.insert("parent_tool_use_id".into(), Value::Null);
                insert_present(&mut map, "uuid", message.get("uuid"));
                insert_present(&mut map, "timestamp", message.get("timestamp"));
                if let Some(is_synthetic) = synthetic_flag(message) {
                    map.insert("isSynthetic".into(), json!(is_synthetic));
                }
                // `toolUseResult !== undefined`, so an explicit `null` rides
                // through and a missing key does not.
                insert_present(&mut map, "tool_use_result", message.get("toolUseResult"));
                out.push(Value::Object(map));
            }
            Some("system")
                if message.get("subtype").and_then(Value::as_str) == Some("compact_boundary") =>
            {
                let Some(compact_metadata) = message
                    .get("compactMetadata")
                    .filter(|value| js_truthy(value))
                else {
                    continue;
                };
                let mut map = Map::new();
                map.insert("type".into(), json!("system"));
                map.insert("subtype".into(), json!("compact_boundary"));
                map.insert("session_id".into(), json!(session_id));
                insert_present(&mut map, "uuid", message.get("uuid"));
                map.insert(
                    "compact_metadata".into(),
                    to_sdk_compact_metadata(compact_metadata),
                );
                out.push(Value::Object(map));
            }
            Some("system")
                if message.get("subtype").and_then(Value::as_str) == Some("local_command") =>
            {
                let Some(content) = message.get("content").and_then(Value::as_str) else {
                    continue;
                };
                // The same subtype also carries command *input* metadata
                // (`<command-name>…</command-name>`), which must not leak to
                // the remote UI.
                if !content.contains(&format!("<{LOCAL_COMMAND_STDOUT_TAG}>"))
                    && !content.contains(&format!("<{LOCAL_COMMAND_STDERR_TAG}>"))
                {
                    continue;
                }
                out.push(local_command_output_to_sdk_assistant_message(
                    content,
                    message.get("uuid").and_then(Value::as_str),
                    session_id,
                    &new_id(),
                ));
            }
            _ => {}
        }
    }
    out
}

/// `isSynthetic: message.isMeta || message.isVisibleInTranscriptOnly`
/// (`mappers.ts:138`).
///
/// The expression returns its *last* operand when both are falsy, so a missing
/// `isVisibleInTranscriptOnly` after a false/missing `isMeta` yields
/// `undefined` (the key is omitted), while an explicit `false` yields `false`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn synthetic_flag(message: &Value) -> Option<bool> {
    let is_meta = message.get("isMeta");
    if is_meta.is_some_and(js_truthy) {
        return Some(true);
    }
    message.get("isVisibleInTranscriptOnly").map(js_truthy)
}

/// `normalizeAssistantMessageForSDK` (`src/utils/messages/mappers.ts:260-290`).
///
/// Only array content is rewritten. Every `ExitPlanMode` tool_use block gets
/// `plan` merged into its `input` (the V2 tool reads the plan from a file, but
/// SDK consumers expect `tool_input.plan`). Legacy skips the injection when
/// `getPlan()` returns `null`/`''`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn normalize_assistant_message_for_sdk(message: &Value, plan: Option<&str>) -> Value {
    let Some(inner) = message.get("message") else {
        return Value::Null;
    };
    let public_inner = crate::api::responses_reasoning::public_message_value(inner);
    let inner = &public_inner;
    let Some(content) = inner.get("content").and_then(Value::as_array) else {
        return inner.clone();
    };
    let plan = plan.filter(|plan| !plan.is_empty());
    let normalized: Vec<Value> = content
        .iter()
        .map(|block| {
            let is_exit_plan_mode = block.get("type").and_then(Value::as_str) == Some("tool_use")
                && block.get("name").and_then(Value::as_str) == Some(EXIT_PLAN_MODE_V2_TOOL_NAME);
            let (Some(plan), true) = (plan, is_exit_plan_mode) else {
                return block.clone();
            };
            let mut block = block.as_object().cloned().unwrap_or_default();
            // `{...block.input}` tolerates a missing/non-object input.
            let mut input = block
                .get("input")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            input.insert("plan".into(), json!(plan));
            block.insert("input".into(), Value::Object(input));
            Value::Object(block)
        })
        .collect();
    let mut inner = inner.as_object().cloned().unwrap_or_default();
    inner.insert("content".into(), Value::Array(normalized));
    Value::Object(inner)
}

#[cfg(test)]
mod native_sdk_projection_tests {
    use super::*;

    #[test]
    fn native_storage_envelopes_cannot_escape_to_public_sdk_messages() {
        let raw = json!({"type":"reasoning","id":"rs-sdk","summary":[{"type":"summary_text","text":"safe summary"}],"encrypted_content":"opaque-sdk-canary"});
        let item = crate::api::ResponsesReasoningItem::received(&raw).unwrap();
        let message = json!({"message":{"role":"assistant","content":[item.storage_value()]}});
        let public = normalize_assistant_message_for_sdk(&message, None).to_string();
        assert!(public.contains("safe summary"));
        for forbidden in ["opaque-sdk-canary", "encrypted_content", "endpoint_sha256", "codeness_responses_reasoning"] {
            assert!(!public.contains(forbidden), "{forbidden}");
        }
        let malformed = json!({"message":{"role":"assistant","content":[{"type":"codeness_responses_reasoning","payload":{"untrusted":"opaque-sdk-canary"}}]}});
        assert!(!normalize_assistant_message_for_sdk(&malformed, None).to_string().contains("opaque-sdk-canary"));
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn stdout_wrapper_re() -> &'static Regex {
    static WRAPPER: OnceLock<Regex> = OnceLock::new();
    WRAPPER.get_or_init(|| {
        Regex::new(r"<local-command-stdout>([\s\S]*?)</local-command-stdout>")
            .expect("stdout wrapper regex")
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn stderr_wrapper_re() -> &'static Regex {
    static WRAPPER: OnceLock<Regex> = OnceLock::new();
    WRAPPER.get_or_init(|| {
        Regex::new(r"<local-command-stderr>([\s\S]*?)</local-command-stderr>")
            .expect("stderr wrapper regex")
    })
}

/// `localCommandOutputToSDKAssistantMessage`
/// (`src/utils/messages/mappers.ts:196-215`).
///
/// Local command output (`/cost`, `/voice`, …) is emitted as an assistant
/// message rather than the dedicated `system/local_command_output` subtype so
/// mobile SDK consumers can parse it. Strips ANSI, unwraps the first
/// stdout/stderr XML wrapper of each kind, trims JS whitespace, and falls back
/// to `NO_CONTENT_MESSAGE` for empty output. `message_id` is the
/// `randomUUID()` legacy mints inside `createAssistantMessage`; `uuid` is the
/// originating system message's uuid (`None` omits the key).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn local_command_output_to_sdk_assistant_message(
    raw_content: &str,
    uuid: Option<&str>,
    session_id: &str,
    message_id: &str,
) -> Value {
    let cleaned = strip_ansi(raw_content);
    let cleaned = stdout_wrapper_re().replace(&cleaned, "$1");
    let cleaned = stderr_wrapper_re().replace(&cleaned, "$1");
    let text = js_trim(&cleaned);
    let text = if text.is_empty() {
        NO_CONTENT_MESSAGE
    } else {
        text
    };

    // `createAssistantMessage({content})` (`src/utils/messages.ts:411-431`)
    // builds the complete APIAssistantMessage downstream deserializers expect.
    let synthetic = json!({
        "id": message_id,
        "container": Value::Null,
        "model": SYNTHETIC_MODEL,
        "role": "assistant",
        "stop_reason": "stop_sequence",
        "stop_sequence": "",
        "type": "message",
        "usage": {
            "input_tokens": 0,
            "output_tokens": 0,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
            "service_tier": Value::Null,
            "cache_creation": {
                "ephemeral_1h_input_tokens": 0,
                "ephemeral_5m_input_tokens": 0,
            },
            "inference_geo": Value::Null,
            "iterations": Value::Null,
            "speed": Value::Null,
        },
        "content": [{"type": "text", "text": text}],
        "context_management": Value::Null,
    });

    let mut message = Map::new();
    message.insert("type".into(), json!("assistant"));
    message.insert("message".into(), synthetic);
    message.insert("parent_tool_use_id".into(), Value::Null);
    message.insert("session_id".into(), json!(session_id));
    if let Some(uuid) = uuid {
        message.insert("uuid".into(), json!(uuid));
    }
    Value::Object(message)
}

/// `toSDKRateLimitInfo` (`src/utils/messages/mappers.ts:221-252`).
///
/// Maps the internal limits object onto the SDK-facing one, dropping
/// internal-only fields such as `unifiedRateLimitFallbackAvailable`. Every
/// optional field is presence-based (`value !== undefined`), so an explicit
/// `null` is preserved.
pub fn to_sdk_rate_limit_info(limits: Option<&Value>) -> Option<Value> {
    let limits = limits?;
    if !js_truthy(limits) {
        return None;
    }
    let mut out = Map::new();
    for field in [
        "status",
        "resetsAt",
        "rateLimitType",
        "utilization",
        "overageStatus",
        "overageResetsAt",
        "overageDisabledReason",
        "isUsingOverage",
        "surpassedThreshold",
    ] {
        insert_present(&mut out, field, limits.get(field));
    }
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::{auto_reject_message, dont_ask_reject_message};

    #[test]
    fn auto_reject_message_matches_legacy() {
        assert_eq!(
            auto_reject_message("Bash"),
            "Permission to use Bash has been denied. IMPORTANT: You *may* attempt to accomplish this action using other tools that might naturally be used to accomplish this goal, e.g. using head instead of cat. But you *should not* attempt to work around this denial in malicious ways, e.g. do not use your ability to run tests to execute non-test actions. You should only try to work around this restriction in reasonable ways that do not attempt to bypass the intent behind this denial. If you believe this capability is essential to complete the user's request, STOP and explain to the user what you were trying to do and why you need this permission. Let the user decide how to proceed."
        );
    }

    #[test]
    fn dont_ask_reject_message_matches_legacy() {
        assert_eq!(
            dont_ask_reject_message("Bash"),
            "Permission to use Bash has been denied because Claude Code is running in don't ask mode. IMPORTANT: You *may* attempt to accomplish this action using other tools that might naturally be used to accomplish this goal, e.g. using head instead of cat. But you *should not* attempt to work around this denial in malicious ways, e.g. do not use your ability to run tests to execute non-test actions. You should only try to work around this restriction in reasonable ways that do not attempt to bypass the intent behind this denial. If you believe this capability is essential to complete the user's request, STOP and explain to the user what you were trying to do and why you need this permission. Let the user decide how to proceed."
        );
    }

    #[test]
    fn is_classifier_denial_matches_legacy() {
        assert!(is_classifier_denial(
            "Permission for this action has been denied. Reason: nope"
        ));
        // The trailing space is part of the prefix.
        assert!(!is_classifier_denial(
            "Permission for this action has been denied."
        ));
        assert!(!is_classifier_denial(
            "Permission to use Bash has been denied."
        ));
        assert!(!is_classifier_denial(""));
    }

    #[test]
    fn yolo_rejection_message_matches_legacy() {
        // Expected bytes captured from the legacy function under bun
        // (`.loop/r90-laneD/probe2.ts`, `feature('BASH_CLASSIFIER')` = false).
        assert_eq!(
            build_yolo_rejection_message("rm -rf /", false),
            "Permission for this action has been denied. Reason: rm -rf /. If you have other tasks that don't depend on this action, continue working on those. IMPORTANT: You *may* attempt to accomplish this action using other tools that might naturally be used to accomplish this goal, e.g. using head instead of cat. But you *should not* attempt to work around this denial in malicious ways, e.g. do not use your ability to run tests to execute non-test actions. You should only try to work around this restriction in reasonable ways that do not attempt to bypass the intent behind this denial. If you believe this capability is essential to complete the user's request, STOP and explain to the user what you were trying to do and why you need this permission. Let the user decide how to proceed. To allow this type of action in the future, the user can add a Bash permission rule to their settings."
        );

        // `feature('BASH_CLASSIFIER')` on: only the rule hint changes.
        assert_eq!(
            build_yolo_rejection_message("rm -rf /", true),
            "Permission for this action has been denied. Reason: rm -rf /. If you have other tasks that don't depend on this action, continue working on those. IMPORTANT: You *may* attempt to accomplish this action using other tools that might naturally be used to accomplish this goal, e.g. using head instead of cat. But you *should not* attempt to work around this denial in malicious ways, e.g. do not use your ability to run tests to execute non-test actions. You should only try to work around this restriction in reasonable ways that do not attempt to bypass the intent behind this denial. If you believe this capability is essential to complete the user's request, STOP and explain to the user what you were trying to do and why you need this permission. Let the user decide how to proceed. To allow this type of action in the future, the user can add a permission rule like Bash(prompt: <description of allowed action>) to their settings. At the end of your session, recommend what permission rules to add so you don't get blocked again."
        );
    }

    #[test]
    fn classifier_unavailable_message_matches_legacy() {
        assert_eq!(
            build_classifier_unavailable_message("Bash", "claude-haiku-4-5"),
            "claude-haiku-4-5 is temporarily unavailable, so auto mode cannot determine the safety of Bash right now. Wait briefly and then try this action again. If it keeps failing, continue with other tasks that don't require this action and come back to it later. Note: reading files, searching code, and other read-only operations do not require the classifier and can still be used."
        );
    }

    fn text_of(block: &ContentBlock) -> &str {
        match block {
            ContentBlock::Text(text) => text,
            other => panic!("expected a text block, got {other:?}"),
        }
    }

    #[test]
    fn text_text_merge_puts_the_legacy_seam_newline_on_the_first_block() {
        let history = vec![RichMessage::user("2 + 2"), RichMessage::user("3 + 3")];
        let merged = merge_adjacent_user_messages(&history);
        assert_eq!(merged.len(), 1, "two adjacent user turns become one");
        assert_eq!(merged[0].role, "user");
        assert_eq!(merged[0].content.len(), 2, "the blocks stay separate");
        // `joinTextAtSeam` appends `\n` to `a`'s last text block; `b` keeps its
        // own text byte-for-byte (the `<system-reminder>` sibling classification
        // is `startsWith`-based and must not see a prefixed block).
        assert_eq!(text_of(&merged[0].content[0]), "2 + 2\n");
        assert_eq!(text_of(&merged[0].content[1]), "3 + 3");
    }

    #[test]
    fn a_tool_result_merged_behind_text_is_hoisted_first() {
        let history = vec![
            RichMessage::user("run it"),
            RichMessage::tool_results([crate::tools::ToolResult::success("toolu_1", "ok")]),
        ];
        let merged = merge_adjacent_user_messages(&history);
        assert_eq!(merged.len(), 1);
        assert!(
            matches!(&merged[0].content[0], ContentBlock::ToolResult(result) if result.id == "toolu_1"),
            "tool_result must precede text after the merge: {:?}",
            merged[0].content
        );
        // The seam here is text -> tool_result, so `joinTextAtSeam` adds no
        // newline.
        assert_eq!(text_of(&merged[0].content[1]), "run it");
    }

    #[test]
    fn an_assistant_between_user_turns_is_not_merged() {
        let assistant = RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::Text("done".into())],
            is_meta: None,
        };
        let history = vec![
            RichMessage::user("first"),
            assistant,
            RichMessage::user("second"),
        ];
        let merged = merge_adjacent_user_messages(&history);
        assert_eq!(
            merged
                .iter()
                .map(|message| message.role.as_str())
                .collect::<Vec<_>>(),
            vec!["user", "assistant", "user"],
            "assistant is a boundary"
        );
        assert_eq!(text_of(&merged[0].content[0]), "first");
        assert_eq!(text_of(&merged[2].content[0]), "second");
    }

    #[test]
    fn a_single_message_is_returned_unchanged() {
        let history = vec![RichMessage::meta_user("only turn")];
        let merged = merge_adjacent_user_messages(&history);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].role, "user");
        assert_eq!(merged[0].is_meta, Some(true), "isMeta survives untouched");
        assert_eq!(merged[0].content.len(), 1);
        assert_eq!(text_of(&merged[0].content[0]), "only turn");
        // The input is not mutated either.
        assert_eq!(text_of(&history[0].content[0]), "only turn");
    }

    #[test]
    fn three_user_turns_fold_left_in_order() {
        let history = vec![
            RichMessage::user("a"),
            RichMessage::user("b"),
            RichMessage::user("c"),
        ];
        let merged = merge_adjacent_user_messages(&history);
        assert_eq!(merged.len(), 1);
        let texts: Vec<_> = merged[0].content.iter().map(text_of).collect();
        assert_eq!(texts, vec!["a\n", "b\n", "c"]);
    }

    // -- request normalization (`normalizeMessagesForAPI` tail) -------------

    fn assistant(blocks: Vec<ContentBlock>) -> RichMessage {
        RichMessage {
            role: "assistant".into(),
            content: blocks,
            is_meta: None,
        }
    }

    #[test]
    fn a_whitespace_only_assistant_turn_is_dropped_and_the_users_re_merge() {
        // `"\u{a0}\u{feff}"` is whitespace to JS `trim` but not to Rust `trim`;
        // the filter must use the JS set (`messages.ts:4859`).
        let history = vec![
            RichMessage::user("first prompt"),
            assistant(vec![ContentBlock::Text(" \n\t\u{a0}\u{feff}".into())]),
            RichMessage::user("second prompt"),
        ];
        let normalized = normalize_history_for_api(&history);
        assert_eq!(
            normalized.len(),
            1,
            "the blank turn is gone, the users folded"
        );
        assert_eq!(normalized[0].role, "user");
        let texts: Vec<_> = normalized[0].content.iter().map(text_of).collect();
        assert_eq!(texts, vec!["first prompt\n", "second prompt"]);
        // The persisted history is never rewritten by the request copy.
        assert_eq!(history.len(), 3);
        assert_eq!(text_of(&history[1].content[0]), " \n\t\u{a0}\u{feff}");
    }

    #[test]
    fn whitespace_text_beside_a_non_text_block_keeps_the_assistant() {
        let with_tool = assistant(vec![
            ContentBlock::Text(" ".into()),
            ContentBlock::ToolUse(crate::tools::ToolCall {
                id: "toolu_1".into(),
                name: "Read".into(),
                input: json!({}),
            }),
        ]);
        let normalized = normalize_history_for_api(&[RichMessage::user("q"), with_tool]);
        assert_eq!(
            normalized.len(),
            2,
            "any non-text block makes the turn valid"
        );
        assert_eq!(normalized[1].content.len(), 2);

        // Empty content is not whitespace-only either; it is handled by the
        // placeholder rule and only when it is not the final message.
        let normalized =
            normalize_history_for_api(&[assistant(vec![]), RichMessage::user("after")]);
        assert_eq!(
            text_of(&normalized[0].content[0]),
            NO_CONTENT_MESSAGE,
            "a non-final empty assistant becomes the placeholder"
        );
    }

    #[test]
    fn only_a_non_final_empty_assistant_gets_the_placeholder() {
        let normalized = normalize_history_for_api(&[
            RichMessage::user("q"),
            assistant(vec![]),
            RichMessage::user("again"),
            assistant(vec![]),
        ]);
        assert_eq!(normalized[0].content.len(), 1, "user unchanged");
        assert_eq!(text_of(&normalized[1].content[0]), NO_CONTENT_MESSAGE);
        assert!(
            normalized[3].content.is_empty(),
            "the final assistant may stay empty for prefill"
        );
    }

    #[test]
    fn a_trailing_thinking_block_on_the_last_assistant_is_removed() {
        let thinking = ContentBlock::Thinking {
            thinking: "private".into(),
            signature: "sig".into(),
        };
        // A non-thinking block before the thinking block survives.
        let normalized = normalize_history_for_api(&[
            RichMessage::user("q"),
            assistant(vec![ContentBlock::Text("answer".into()), thinking.clone()]),
        ]);
        assert_eq!(normalized[1].content.len(), 1);
        assert_eq!(text_of(&normalized[1].content[0]), "answer");

        // All-thinking replaces the content rather than emptying it.
        let normalized =
            normalize_history_for_api(&[RichMessage::user("q"), assistant(vec![thinking.clone()])]);
        assert_eq!(text_of(&normalized[1].content[0]), "[No message content]");

        // A last assistant that does not end on thinking is untouched.
        let normalized = normalize_history_for_api(&[
            RichMessage::user("q"),
            assistant(vec![thinking.clone(), ContentBlock::Text("answer".into())]),
        ]);
        assert_eq!(normalized[1].content.len(), 2);

        // Only the LAST message is inspected: an earlier assistant keeps its
        // trailing thinking block (`messages.ts:4789-4794`).
        let normalized =
            normalize_history_for_api(&[assistant(vec![thinking]), RichMessage::user("q")]);
        assert!(matches!(
            normalized[0].content.last(),
            Some(ContentBlock::Thinking { .. })
        ));
    }

    #[test]
    fn normalization_is_idempotent() {
        let history = vec![
            RichMessage::user("first"),
            assistant(vec![ContentBlock::Text("\n\n".into())]),
            RichMessage::user("second"),
            assistant(vec![]),
            RichMessage::user("third"),
            assistant(vec![]),
        ];
        let once = normalize_history_for_api(&history);
        let twice = normalize_history_for_api(&once);
        assert_eq!(
            serde_json::to_value(&once).unwrap(),
            serde_json::to_value(&twice).unwrap()
        );
    }

    // -- SDK mappers (`src/utils/messages/mappers.ts`) ----------------------

    fn mapper_fixture() -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/r138_messages_mappers.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        serde_json::from_str(&text).expect("mapper fixture is JSON")
    }

    /// Replace the oracle's injected-clock placeholders with this test's
    /// deterministic values.
    fn materialize(value: &Value, now_iso: &str, uuid: &str) -> Value {
        match value {
            Value::String(text) if text == "<TS>" => json!(now_iso),
            Value::String(text) if text == "<UUID>" => json!(uuid),
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| materialize(item, now_iso, uuid))
                    .collect(),
            ),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), materialize(value, now_iso, uuid)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    #[test]
    fn to_sdk_compact_metadata_matches_the_legacy_oracle() {
        let fixture = mapper_fixture();
        let cases = fixture["toSDKCompactMetadata"].as_array().expect("cases");
        assert_eq!(cases.len(), 3);
        for case in cases {
            assert_eq!(
                to_sdk_compact_metadata(&case["input"]),
                case["expected"],
                "input {}",
                case["input"]
            );
        }
    }

    #[test]
    fn from_sdk_compact_metadata_matches_the_legacy_oracle() {
        let fixture = mapper_fixture();
        let cases = fixture["fromSDKCompactMetadata"].as_array().expect("cases");
        assert_eq!(cases.len(), 5);
        for case in cases {
            assert_eq!(
                from_sdk_compact_metadata(&case["input"]),
                case["expected"],
                "input {}",
                case["input"]
            );
        }
    }

    #[test]
    fn to_sdk_rate_limit_info_matches_the_legacy_oracle() {
        let fixture = mapper_fixture();
        let cases = fixture["toSDKRateLimitInfo"].as_array().expect("cases");
        assert_eq!(cases.len(), 5);
        for case in cases {
            let actual = match &case["input"] {
                Value::Null => to_sdk_rate_limit_info(None),
                input => to_sdk_rate_limit_info(Some(input)),
            };
            assert_eq!(
                actual.unwrap_or(Value::Null),
                case["expected"],
                "input {}",
                case["input"]
            );
        }
        // Truthiness, not just `null`, selects the `undefined` return.
        assert!(to_sdk_rate_limit_info(Some(&json!(false))).is_none());
        assert!(to_sdk_rate_limit_info(Some(&json!(""))).is_none());
    }

    #[test]
    fn to_internal_messages_matches_the_legacy_oracle() {
        let now = "2026-11-12T00:00:00.000Z";
        let fixture = mapper_fixture();
        let cases = fixture["toInternalMessages"].as_array().expect("cases");
        assert_eq!(cases.len(), 1);
        for case in cases {
            let input = case["input"].as_array().expect("input array");
            let actual = to_internal_messages(input, now, &mut || "generated-uuid".into());
            assert_eq!(
                Value::Array(actual),
                materialize(&case["expected"], now, "generated-uuid")
            );
        }
    }

    #[test]
    fn local_command_output_matches_the_legacy_oracle() {
        let fixture = mapper_fixture();
        let cases = fixture["localCommandOutput"].as_array().expect("cases");
        assert_eq!(cases.len(), 6);
        for case in cases {
            let input = case["input"].as_str().expect("input string");
            let actual = local_command_output_to_sdk_assistant_message(
                input,
                Some("u-local"),
                "session-abc",
                "generated-id",
            );
            assert_eq!(
                actual,
                materialize(&case["expected"], "unused", "generated-id"),
                "input {input:?}"
            );
        }
    }

    #[test]
    fn to_sdk_messages_matches_the_legacy_oracle() {
        let fixture = mapper_fixture();
        for (key, plan) in [
            ("toSDKMessages", Some("THE PLAN")),
            ("toSDKMessagesNoPlan", None),
        ] {
            let cases = fixture[key].as_array().expect("cases");
            assert_eq!(cases.len(), 1, "{key}");
            for case in cases {
                let input = case["input"].as_array().expect("input array");
                let actual =
                    to_sdk_messages(input, "session-abc", plan, &mut || "generated-id".into());
                assert_eq!(
                    Value::Array(actual),
                    materialize(&case["expected"], "unused", "generated-id"),
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn is_synthetic_follows_js_or_operand_semantics() {
        // `false || undefined` and `undefined || undefined` both omit the key.
        for message in [
            json!({"type": "user", "message": {"role": "user", "content": "x"}, "uuid": "u"}),
            json!({"type": "user", "message": {"role": "user", "content": "x"}, "uuid": "u", "isMeta": false}),
        ] {
            let rendered = to_sdk_messages(&[message], "s", None, &mut || "id".into());
            assert!(rendered[0].get("isSynthetic").is_none(), "{rendered:?}");
        }
        // An explicit `false` for the last operand is emitted.
        let rendered = to_sdk_messages(
            &[json!({
                "type": "user",
                "message": {"role": "user", "content": "x"},
                "uuid": "u",
                "isVisibleInTranscriptOnly": false,
            })],
            "s",
            None,
            &mut || "id".into(),
        );
        assert_eq!(rendered[0]["isSynthetic"], json!(false));
        // A truthy first operand wins.
        let rendered = to_sdk_messages(
            &[json!({
                "type": "user",
                "message": {"role": "user", "content": "x"},
                "uuid": "u",
                "isMeta": true,
                "isVisibleInTranscriptOnly": false,
            })],
            "s",
            None,
            &mut || "id".into(),
        );
        assert_eq!(rendered[0]["isSynthetic"], json!(true));
    }

    #[test]
    fn tool_use_result_riding_the_wire_keeps_an_explicit_null() {
        let rendered = to_sdk_messages(
            &[json!({
                "type": "user",
                "message": {"role": "user", "content": "x"},
                "uuid": "u",
                "toolUseResult": null,
            })],
            "s",
            None,
            &mut || "id".into(),
        );
        assert_eq!(rendered[0]["tool_use_result"], Value::Null);
        assert!(
            rendered[0]
                .as_object()
                .unwrap()
                .contains_key("tool_use_result")
        );
    }

    /// `isNotEmptyMessage` (`src/utils/messages.ts:689-720`), the predicate
    /// behind the SDK emit gate (`src/utils/queryHelpers.ts:107`).
    #[test]
    fn is_not_empty_message_matches_the_legacy_predicate() {
        let message =
            |content: Value| json!({"type": "assistant", "message": {"content": content}});
        // `progress` / `attachment` / `system` are never filtered.
        for kind in ["progress", "attachment", "system"] {
            assert!(
                is_not_empty_message(&json!({"type": kind, "message": {"content": []}})),
                "{kind}"
            );
        }
        // String content keeps only the trim test: both sentinels survive it.
        assert!(!is_not_empty_message(&message(json!("   \n\t "))));
        assert!(is_not_empty_message(&message(json!(NO_CONTENT_MESSAGE))));
        assert!(is_not_empty_message(&message(json!("hello"))));
        // An empty block list is empty; a multi-block list is kept unexamined
        // ("Skip multi-block messages for now").
        assert!(!is_not_empty_message(&message(json!([]))));
        assert!(is_not_empty_message(&message(json!([
            {"type": "text", "text": NO_CONTENT_MESSAGE},
            {"type": "text", "text": INTERRUPT_MESSAGE_FOR_TOOL_USE}
        ]))));
        // A single non-text block is kept.
        assert!(is_not_empty_message(&message(json!([
            {"type": "tool_use", "id": "t", "name": "Bash", "input": {}}
        ]))));
        // A single text block is kept only when it is non-blank and is neither
        // sentinel; the sentinel comparison is verbatim, not trimmed.
        assert!(!is_not_empty_message(&message(json!([
            {"type": "text", "text": NO_CONTENT_MESSAGE}
        ]))));
        assert!(!is_not_empty_message(&message(json!([
            {"type": "text", "text": INTERRUPT_MESSAGE_FOR_TOOL_USE}
        ]))));
        assert!(!is_not_empty_message(&message(json!([
            {"type": "text", "text": "  "}
        ]))));
        assert!(is_not_empty_message(&message(json!([
            {"type": "text", "text": format!(" {NO_CONTENT_MESSAGE} ")}
        ]))));
        assert!(is_not_empty_message(&message(json!([
            {"type": "text", "text": "hello"}
        ]))));
        // A text block with no string payload cannot match either sentinel.
        assert!(is_not_empty_message(&message(json!([{"type": "text"}]))));
    }

    /// The emit boundary: a no-content assistant message and a tool-use
    /// interrupt message produce no SDK message, a real message still does,
    /// and the same sentinel on a *user* message is untouched (legacy's
    /// generator only filters the assistant arm).
    #[test]
    fn to_sdk_messages_drops_empty_assistant_messages_only() {
        let assistant = |text: &str| {
            json!({
                "type": "assistant",
                "message": {"role": "assistant", "content": [{"type": "text", "text": text}]},
                "uuid": "u",
            })
        };
        for text in [NO_CONTENT_MESSAGE, INTERRUPT_MESSAGE_FOR_TOOL_USE, " \n\t"] {
            let rendered = to_sdk_messages(&[assistant(text)], "s", None, &mut || "id".into());
            assert!(rendered.is_empty(), "{text:?} must be suppressed");
        }
        let rendered = to_sdk_messages(&[assistant("hello")], "s", None, &mut || "id".into());
        assert_eq!(rendered.len(), 1);
        assert_eq!(rendered[0]["type"], json!("assistant"));
        assert_eq!(rendered[0]["message"]["content"][0]["text"], json!("hello"));
        // Dropping one message leaves its neighbours in order.
        let rendered = to_sdk_messages(
            &[assistant(NO_CONTENT_MESSAGE), assistant("kept")],
            "s",
            None,
            &mut || "id".into(),
        );
        assert_eq!(rendered.len(), 1);
        assert_eq!(rendered[0]["message"]["content"][0]["text"], json!("kept"));
        // The user arm has no gate, so the interrupt marker still rides the
        // wire as the tool result legacy replaces.
        let rendered = to_sdk_messages(
            &[json!({
                "type": "user",
                "message": {"role": "user", "content": [{"type": "text", "text": INTERRUPT_MESSAGE_FOR_TOOL_USE}]},
                "uuid": "u",
            })],
            "s",
            None,
            &mut || "id".into(),
        );
        assert_eq!(rendered.len(), 1);
    }
    #[test]
    fn a_compact_boundary_without_metadata_is_dropped() {
        let rendered = to_sdk_messages(
            &[json!({"type": "system", "subtype": "compact_boundary", "uuid": "u"})],
            "s",
            None,
            &mut || "id".into(),
        );
        assert!(rendered.is_empty());
        // Same for a local_command that carries only command input metadata.
        let rendered = to_sdk_messages(
            &[json!({
                "type": "system",
                "subtype": "local_command",
                "uuid": "u",
                "content": "<command-name>/cost</command-name>",
            })],
            "s",
            None,
            &mut || "id".into(),
        );
        assert!(rendered.is_empty());
    }

    #[test]
    fn plan_injection_only_touches_exit_plan_mode_tool_use() {
        let input = json!({"message": {"content": [
            {"type": "tool_use", "id": "a", "name": "ExitPlanMode", "input": {"keep": 1}},
            {"type": "tool_use", "id": "b", "name": "Other", "input": {"keep": 1}},
            {"type": "text", "text": "unchanged"},
        ]}});
        let normalized = normalize_assistant_message_for_sdk(&input, Some("PLAN"));
        assert_eq!(
            normalized["content"][0]["input"],
            json!({"keep": 1, "plan": "PLAN"})
        );
        assert_eq!(normalized["content"][1]["input"], json!({"keep": 1}));
        assert_eq!(
            normalized["content"][2],
            json!({"type": "text", "text": "unchanged"})
        );
        // No plan (or an empty plan) leaves every block byte-identical.
        assert_eq!(
            normalize_assistant_message_for_sdk(&input, None),
            input["message"]
        );
        assert_eq!(
            normalize_assistant_message_for_sdk(&input, Some("")),
            input["message"]
        );
        // A tool_use without an input object acquires one.
        let missing_input = json!({"message": {"content": [
            {"type": "tool_use", "id": "a", "name": "ExitPlanMode"},
        ]}});
        assert_eq!(
            normalize_assistant_message_for_sdk(&missing_input, Some("P"))["content"][0]["input"],
            json!({"plan": "P"})
        );
    }

    #[test]
    fn local_command_output_strips_ansi_and_unwraps_the_first_tag_of_each_kind() {
        let rendered = local_command_output_to_sdk_assistant_message(
            "\u{1b}[31mred\u{1b}[0m <local-command-stdout>one</local-command-stdout> <local-command-stdout>two</local-command-stdout>",
            None,
            "s",
            "id",
        );
        // `String.prototype.replace` without /g touches one match per tag kind,
        // so the second stdout wrapper survives verbatim.
        assert_eq!(
            rendered["message"]["content"][0]["text"],
            json!("red one <local-command-stdout>two</local-command-stdout>")
        );
        assert!(
            rendered.get("uuid").is_none(),
            "a missing uuid omits the key"
        );
    }
}
