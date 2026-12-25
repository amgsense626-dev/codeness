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

use std::borrow::Cow;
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

/// Read-only fast-path predicate for [`merge_adjacent_user_messages`]: returns
/// `true` iff any two adjacent turns both have `role == "user"`.
pub fn needs_adjacent_user_merge(history: &[RichMessage]) -> bool {
    history
        .windows(2)
        .any(|pair| pair[0].role == "user" && pair[1].role == "user")
}

/// `mergeAdjacentUserMessages` (`src/utils/messages.ts:2451-2464`) — the fold
/// `normalizeMessagesForAPI` applies to every request.
///
/// The inline merge in the `case 'user'` arm (`messages.ts:2187-2195`, "If the
/// last message is also a user message, merge them") and the later
/// `mergeAdjacentUserMessages` pass (`:2337`) share this rule: a user turn is
/// folded into the immediately preceding user turn; every other role is a
/// boundary and starts a new turn. Consumes the owned history so request
/// paths pay no defensive deep copy; callers that still need the input
/// clone it themselves.
pub fn merge_adjacent_user_messages(history: Vec<RichMessage>) -> Vec<RichMessage> {
    if !needs_adjacent_user_merge(&history) {
        return history;
    }
    let mut merged: Vec<RichMessage> = Vec::with_capacity(history.len());
    for message in history {
        let mergeable = message.role == "user"
            && merged
                .last()
                .is_some_and(|previous| previous.role == "user");
        if mergeable {
            let previous = merged.pop().expect("checked by mergeable");
            merged.push(merge_user_messages(previous, message));
        } else {
            merged.push(message);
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
fn merge_user_messages(a: RichMessage, b: RichMessage) -> RichMessage {
    RichMessage {
        role: a.role,
        content: hoist_tool_results(join_text_at_seam(a.content, b.content)),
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
fn join_text_at_seam(a: Vec<ContentBlock>, b: Vec<ContentBlock>) -> Vec<ContentBlock> {
    let mut content = a;
    if matches!(
        (content.last(), b.first()),
        (Some(ContentBlock::Text(_)), Some(ContentBlock::Text(_)))
    ) && let Some(ContentBlock::Text(text)) = content.last_mut()
    {
        text.push('\n');
    }
    content.extend(b);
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

fn has_trailing_thinking(message: &RichMessage) -> bool {
    message.role == "assistant" && message.content.last().is_some_and(is_thinking_block)
}

/// `filterTrailingThinkingFromLastAssistant` (`src/utils/messages.ts:4786-4838`).
///
/// Trimming a cancelled prefill can leave just whitespace. Dropping that turn
/// exposes a new tail, so keep checking the suffix until it is safe to send.
fn filter_trailing_thinking_from_last_assistant(history: &mut Vec<RichMessage>) {
    while let Some(last) = history.last_mut()
        && has_trailing_thinking(last)
    {
        let Some(index) = last
            .content
            .iter()
            .rposition(|block| !is_thinking_block(block))
        else {
            last.content = vec![ContentBlock::Text("[No message content]".into())];
            break;
        };
        last.content.truncate(index + 1);
        if !has_only_whitespace_text_content(&last.content) {
            break;
        }
        history.pop();
    }
}

/// `filterWhitespaceOnlyAssistantMessages` (`src/utils/messages.ts:4874-4934`).
fn is_whitespace_only_assistant(message: &RichMessage) -> bool {
    message.role == "assistant" && has_only_whitespace_text_content(&message.content)
}

/// `ensureNonEmptyAssistantContent` (`src/utils/messages.ts:4936-4989`).
///
/// The API allows an empty FINAL assistant message (prefill) but not an empty
/// one earlier in the history. Legacy inserts `NO_CONTENT_MESSAGE`; the
/// `citations: []` it also carries has no representation in this port's
/// `Text` block and is not required by any provider wire.
fn ensure_non_empty_assistant_content(mut history: Vec<RichMessage>) -> Vec<RichMessage> {
    if history.is_empty() {
        return history;
    }
    let last = history.len() - 1;
    for (index, message) in history.iter_mut().enumerate() {
        if index != last && message.role == "assistant" && message.content.is_empty() {
            message.content = vec![ContentBlock::Text(NO_CONTENT_MESSAGE.into())];
        }
    }
    history
}

fn needs_ensure_non_empty_assistant(history: &[RichMessage]) -> bool {
    history.split_last().is_some_and(|(_, prefix)| {
        prefix
            .iter()
            .any(|message| message.role == "assistant" && message.content.is_empty())
    })
}

/// Read-only fast-path predicate for [`normalize_history_for_api`]: returns
/// `true` iff any of the four normalization passes would modify `history`.
pub fn needs_normalize_history_for_api(history: &[RichMessage]) -> bool {
    history.last().is_some_and(has_trailing_thinking)
        || history.iter().any(is_whitespace_only_assistant)
        || needs_ensure_non_empty_assistant(history)
        || needs_adjacent_user_merge(history)
}

/// The request copy [`crate::api`] sends: the tail of `normalizeMessagesForAPI`
/// (`src/utils/messages.ts:2330-2368`).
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
pub fn normalize_history_for_api(mut history: Vec<RichMessage>) -> Vec<RichMessage> {
    if !needs_normalize_history_for_api(&history) {
        return history;
    }
    // Blank turns can hide a thinking suffix or separate two user turns.
    // Resolve the actual tail before filling non-final empty assistants.
    history.retain(|message| !is_whitespace_only_assistant(message));
    filter_trailing_thinking_from_last_assistant(&mut history);
    let messages = ensure_non_empty_assistant_content(history);
    merge_adjacent_user_messages(messages)
}

/// Borrowing fast-path variant of [`normalize_history_for_api`]: returns
/// `history` untouched (keeping `Cow::Borrowed` with zero allocations) when
/// [`needs_normalize_history_for_api`] is `false`.
pub fn normalize_history_for_api_cow<'a>(
    history: Cow<'a, [RichMessage]>,
) -> Cow<'a, [RichMessage]> {
    if !needs_normalize_history_for_api(&history) {
        return history;
    }
    Cow::Owned(normalize_history_for_api(history.into_owned()))
}

#[cfg(test)]
mod fast_path_tests {
    use super::*;

    #[test]
    fn clean_alternating_history_borrows_without_allocating() {
        let history = vec![
            RichMessage::user("first"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("reply".into())],
                is_meta: None,
            },
            RichMessage::user("second"),
        ];
        assert!(!needs_adjacent_user_merge(&history));
        assert!(!needs_normalize_history_for_api(&history));
        let cow = normalize_history_for_api_cow(Cow::Borrowed(&history));
        assert!(matches!(cow, Cow::Borrowed(_)));
        assert_eq!(
            serde_json::to_vec(cow.as_ref()).unwrap(),
            serde_json::to_vec(&merge_adjacent_user_messages(history.clone())).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(cow.as_ref()).unwrap(),
            serde_json::to_vec(&normalize_history_for_api(history)).unwrap()
        );
    }

    #[test]
    fn prepare_rich_messages_stabilizes_exposed_thinking_tails() {
        let assistant = |content| RichMessage {
            role: "assistant".into(),
            content,
            is_meta: None,
        };
        let thinking = ContentBlock::Thinking {
            thinking: "thought".into(),
            signature: "sig".into(),
        };
        let redacted = ContentBlock::RedactedThinking { data: "x".into() };
        let answer = ContentBlock::Text("answer".into());
        let blank = ContentBlock::Text(" \n\u{feff}".into());
        for (tail, expected) in [
            (
                vec![answer.clone(), thinking.clone(), redacted.clone()],
                vec![answer],
            ),
            (
                vec![thinking.clone()],
                vec![ContentBlock::Text("[No message content]".into())],
            ),
            (vec![], vec![]),
        ] {
            let history = [
                RichMessage::user("q"),
                assistant(tail),
                assistant(vec![blank.clone(), thinking.clone()]),
                assistant(vec![blank.clone(), redacted.clone()]),
                assistant(vec![blank.clone()]),
            ];
            let prepared = crate::api::prepare_rich_messages(&history).unwrap();
            assert_eq!(
                prepared.as_ref(),
                &[RichMessage::user("q"), assistant(expected)]
            );
            assert!(!needs_normalize_history_for_api(&prepared));
            let second = crate::api::prepare_rich_messages(&prepared).unwrap();
            assert!(matches!(second, Cow::Borrowed(_)));
            assert_eq!(second, prepared);
        }
    }

    #[test]
    fn dirty_histories_trigger_owned_normalization_and_match_owned_path() {
        let cases = vec![
            // Adjacent user turns
            vec![RichMessage::user("a"), RichMessage::user("b")],
            // Trailing thinking on last assistant
            vec![
                RichMessage::user("q"),
                RichMessage {
                    role: "assistant".into(),
                    content: vec![
                        ContentBlock::Text("ans".into()),
                        ContentBlock::Thinking {
                            thinking: "hmm".into(),
                            signature: "sig".into(),
                        },
                    ],
                    is_meta: None,
                },
            ],
            // Whitespace-only assistant between two users
            vec![
                RichMessage::user("a"),
                RichMessage {
                    role: "assistant".into(),
                    content: vec![ContentBlock::Text(" \n\t ".into())],
                    is_meta: None,
                },
                RichMessage::user("b"),
            ],
            // Empty non-final assistant
            vec![
                RichMessage::user("a"),
                RichMessage {
                    role: "assistant".into(),
                    content: vec![],
                    is_meta: None,
                },
                RichMessage::user("b"),
            ],
        ];
        for history in cases {
            assert!(needs_normalize_history_for_api(&history));
            let cow = normalize_history_for_api_cow(Cow::Borrowed(&history));
            assert!(matches!(cow, Cow::Owned(_)));
            assert_eq!(
                serde_json::to_vec(cow.as_ref()).unwrap(),
                serde_json::to_vec(&normalize_history_for_api(history)).unwrap()
            );
        }

        // Final empty assistant (prefill) is allowed and stays borrowed.
        let prefill = vec![
            RichMessage::user("a"),
            RichMessage {
                role: "assistant".into(),
                content: vec![],
                is_meta: None,
            },
        ];
        assert!(!needs_normalize_history_for_api(&prefill));
        assert!(matches!(
            normalize_history_for_api_cow(Cow::Borrowed(&prefill)),
            Cow::Borrowed(_)
        ));
    }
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
///   `isMeta` and `tool_use_result` to `toolUseResult`;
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
                insert_present(&mut map, "toolUseResult", message.get("tool_use_result"));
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
                    map.insert(
                        "message".into(),
                        crate::api::responses_reasoning::public_message_value(inner),
                    );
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
mod sdk_mapper_tests {
    use super::*;

    #[test]
    fn user_tool_result_metadata_round_trips_by_presence() {
        for metadata in [
            None,
            Some(Value::Null),
            Some(json!(false)),
            Some(json!({"stdout": "ok"})),
        ] {
            let mut input = json!({
                "type": "user",
                "message": {"role":"user", "content":[
                    {"type":"tool_result", "tool_use_id":"t", "content":"ok"}
                ]},
                "uuid": "u",
                "timestamp": "t",
                "session_id": "s",
                "parent_tool_use_id": null
            });
            if let Some(value) = &metadata {
                input["tool_use_result"] = value.clone();
            }
            let internal =
                to_internal_messages(std::slice::from_ref(&input), "now", &mut || unreachable!());
            assert_eq!(internal[0].get("toolUseResult"), metadata.as_ref());
            assert_eq!(
                to_sdk_messages(&internal, "s", None, &mut || unreachable!()),
                [input]
            );
        }
    }
}
