//! Repair tool_use / tool_result pairing before a request goes to the provider.
//!
//! Port of `ensureToolResultPairing` (`src/utils/messages.ts:5138-5400`), which
//! legacy applies to EVERY outbound request
//! (`src/services/api/claude.ts:1307`:
//! `messagesForAPI = ensureToolResultPairing(messagesForAPI)`) — not only on
//! resume. Without it, any history carrying an `tool_use` block with no matching
//! `tool_result` is rejected by the Anthropic API, and because the history is
//! also persisted, an interrupted session can become permanently unsendable.
//!
//! The gap this closes, stated as measured rather than as assumed.
//!
//! The shape this port can actually reach is a resumed or teleported transcript
//! that carries a mismatch — legacy's own comment describes it: an orphan handler
//! re-pushing an assistant with a fresh `message.id`, or a compaction that drops
//! the assistant whose `tool_result` survived (`src/utils/messages.ts:5144-5153`,
//! ticket CC-1212, "the API rejected … deadlocking the session"). Because the
//! history is also persisted, one such message makes the session permanently
//! unsendable. That is what legacy runs on EVERY request
//! (`src/services/api/claude.ts:1307`) and this port had no counterpart for at
//! all: `grep -rn ensureToolResultPairing rust/` returned one comment and zero
//! call sites.
//!
//! An earlier draft of this note claimed the cancel path in the turn loop
//! produced the same mismatch. That was WRONG and is corrected here rather than
//! quietly dropped: `conversation.push(turn.assistant_message())` runs at
//! `rust/main.rs:7251`, AFTER the per-call loop that ends at `:7250`, and the
//! result batch is pushed at `:7328` — so a mid-loop `cancel.check()?` returns
//! before the assistant message is ever appended, and no orphan is created. The
//! cancel path is not a source of this bug. What it CAN leave behind is the
//! inverse (a `tool_result` whose `tool_use` was never appended), which repair 1
//! handles.
//!
//! Four repairs, each ported as its own rule so each is individually assertable:
//!   1. strip results from a user message with no assistant before it
//!   2. dedupe `tool_use` ids across the whole request (first occurrence wins)
//!   3. insert synthetic `is_error` results for `tool_use` ids left unanswered
//!   4. strip orphaned and duplicate results from the pair message
//!
//! Repair 3 and 4 must agree on what "answered" means, and in this port a result
//! is carried by TWO `ContentBlock` variants — see [`answered_tool_use_id`].
//! Getting that wrong is not inert: it synthesizes a duplicate result for an id
//! that was answered properly, which is the one 400 repair 4 exists to remove.
//!
//! Deliberate divergences from legacy, each recorded rather than silent:
//!   * `server_tool_use` / `mcp_tool_use` stripping (`messages.ts:5241-5249`) is
//!     NOT ported: this port's `ContentBlock` (`rust/api.rs:80-113`) has no such
//!     variant, so there is nothing to strip. Revisit if server tools are added.
//!   * The `tengu_chair_sermon` re-smoosh of `system-reminder` siblings
//!     (`messages.ts:5382-5386`) is NOT ported: that gate is a Statsig feature
//!     flag, and this port's flag surface reads it as off
//!     (`CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS` plus no Statsig client), so the
//!     branch legacy would not take is the one skipped here.
//!   * A patched user message that empties out gets `"(no content)"` as a `Text`
//!     block (`NO_CONTENT_MESSAGE`, `src/constants/messages.ts:1`) instead of
//!     legacy's `createUserMessage({content: NO_CONTENT_MESSAGE, isMeta: true})`:
//!     `isMeta` has no representation in `RichMessage`, and the role-alternation
//!     guarantee that motivates the branch is carried by the text alone.
//!   * The assistant empty-content placeholder is applied only when stripping
//!     changed the message (`messages.ts:5252-5265` computes it into
//!     `finalContent` but rebuilds only under `assistantContentChanged`, so the
//!     push is discarded otherwise). An early version of this file injected it
//!     unconditionally and was caught by a clean history coming back altered.

use crate::api::{ContentBlock, RichMessage};
use crate::tools::ToolResult;
use std::collections::HashSet;

/// `SYNTHETIC_TOOL_RESULT_PLACEHOLDER` (`src/utils/messages.ts:246-247`).
///
/// Legacy's comment above it explains why the text is this specific lie: the API
/// rejects any payload containing an empty result, so a placeholder is required,
/// but the content is fake, which would poison training data if submitted as a
/// real result. Keep this string byte-identical.
pub const SYNTHETIC_TOOL_RESULT_PLACEHOLDER: &str = "[Tool result missing due to internal error]";

/// `NO_CONTENT_MESSAGE` (`src/constants/messages.ts:1`).
pub const NO_CONTENT_MESSAGE: &str = "(no content)";

/// The text `messages.ts:5257-5258` puts in an assistant message whose content
/// array emptied out after orphan stripping.
const INTERRUPTED_TOOL_USE_PLACEHOLDER: &str = "[Tool use interrupted]";

/// The text `messages.ts:5186-5191` puts in a user message left empty by
/// orphaned-`tool_result` stripping when nothing has been emitted yet.
const ORPHANED_TOOL_RESULT_NOTE: &str = "[Orphaned tool result removed due to conversation resume]";

/// Whether any repair was applied. Surfaced so a caller can log or assert that a
/// request needed repair at all — silent repair is how this class of bug hides.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PairingRepair {
    /// A `tool_use` id appeared twice and the second was dropped.
    pub deduped_tool_uses: usize,
    /// An assistant message was followed by an unanswered `tool_use`; synthetic
    /// error results were inserted.
    pub synthesized_results: usize,
    /// A `tool_result` with no matching `tool_use` in the pair was dropped.
    pub stripped_orphan_results: usize,
    /// A user message was emptied by stripping and replaced with a placeholder.
    pub placeholder_messages: usize,
}

impl PairingRepair {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn any(&self) -> bool {
        self.deduped_tool_uses > 0
            || self.synthesized_results > 0
            || self.stripped_orphan_results > 0
            || self.placeholder_messages > 0
    }
}

/// The `tool_use_id` a block ANSWERS, if it answers one.
///
/// Two variants carry a result in this port, and a pairing check that sees only
/// one of them manufactures the exact bug it exists to prevent:
///   * `ToolResult` — the ordinary result.
///   * `ToolReferences { id, .. }` — a ToolSearch result, which retains
///     structured references instead of flattened text (`rust/api.rs:86-91`) and
///     is encoded on the wire AS a `tool_result`
///     (`providers.rs:299` → `{"type":"tool_result","tool_use_id":id,...}`; the
///     Chat and Responses arms at `:344` and `:401` do the same for their shapes).
/// Legacy has only the first, because in TS a ToolSearch result already IS a
/// `tool_result` block with array content — the split into two variants is this
/// port's representation, so the split has to be re-merged here.
///
/// Measured the hard way: with only `ToolResult` recognised,
/// `tests/conditional_instruction_fixture.rs::mixed_toolsearch_references_and_
/// instruction_siblings_survive_resume_without_metadata_loss` went red, because
/// the port answered `search` with a `ToolReferences` block, this file called it
/// unanswered, and a second result for the same id was synthesized on top of the
/// real one.
fn answered_tool_use_id(block: &ContentBlock) -> Option<&str> {
    match block {
        ContentBlock::ToolResult(result) => Some(&result.id),
        ContentBlock::ToolReferences { id, .. } => Some(id),
        _ => None,
    }
}

/// The ids of the `tool_use` blocks this assistant message carries, in order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn tool_use_ids(message: &RichMessage) -> Vec<&str> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse(call) => Some(call.id.as_str()),
            _ => None,
        })
        .collect()
}

/// The ids of the results this message carries, in order, with duplicates
/// preserved (the caller needs to SEE a duplicate to strip it).
fn tool_result_ids(message: &RichMessage) -> Vec<&str> {
    message
        .content
        .iter()
        .filter_map(answered_tool_use_id)
        .collect()
}

fn has_tool_results(message: &RichMessage) -> bool {
    message
        .content
        .iter()
        .any(|block| answered_tool_use_id(block).is_some())
}

fn is_assistant(message: &RichMessage) -> bool {
    message.role == "assistant"
}

fn is_user(message: &RichMessage) -> bool {
    message.role == "user"
}

/// A synthetic `is_error: true` result for a `tool_use` the model never got an
/// answer for.
///
/// `error_flag: Some(true)` is what puts `"is_error": true` on the wire
/// (`ToolResult::anthropic_block`, `rust/tools/mod.rs:303-313`); the tri-state
/// exists because most legacy tool mappers OMIT the key on success, whereas
/// legacy's synthetic blocks always carry it (`messages.ts:5325-5331`).
fn synthetic_result(id: &str) -> ContentBlock {
    ContentBlock::ToolResult(ToolResult {
        id: id.to_string(),
        content: SYNTHETIC_TOOL_RESULT_PLACEHOLDER.to_string(),
        // A synthetic pairing repair is text by definition — legacy's
        // `messages.ts:5325-5331` placeholder is a string — so no array shape.
        content_blocks: None,
        data: None,
        is_error: true,
        error_flag: Some(true),
    })
}

/// Port of `ensureToolResultPairing` for this port's message shape.
///
/// Returns the repaired history plus what was repaired. Consumes the
/// owned history and never shortens below one message, so an empty
/// request stays an empty request.
pub fn ensure_tool_result_pairing(
    messages: Vec<RichMessage>,
) -> (Vec<RichMessage>, PairingRepair) {
    let mut repair = PairingRepair::default();
    let mut result: Vec<RichMessage> = Vec::with_capacity(messages.len());
    // Cross-message, not per-message: legacy's comment is explicit that a
    // duplicate living in a DIFFERENT assistant message is the case that
    // deadlocked sessions (CC-1212), and a per-message set cannot see it.
    let mut seen_tool_use_ids: HashSet<String> = HashSet::new();
    // Owned queue: messages move through exactly once (the assistant arm
    // also consumes the following user message), so the request path pays
    // no defensive deep copy of the history to repair it.
    let mut queue: std::collections::VecDeque<RichMessage> = messages.into();

    while let Some(message) = queue.pop_front() {
        if !is_assistant(&message) {
            // Repair 1: a user message whose `tool_result` blocks have no
            // assistant before them in the OUTPUT. The assistant lookahead below
            // only validates assistant->user adjacency, so it never sees index 0
            // or a user following another user — which is what a transcript that
            // starts mid-turn (compaction dropped the assistant) looks like.
            let last_was_assistant = result.last().is_some_and(is_assistant);
            if is_user(&message) && has_tool_results(&message) && !last_was_assistant {
                let original_len = message.content.len();
                let kept: Vec<ContentBlock> = message
                    .content
                    .into_iter()
                    // A `ToolReferences` block answers a call on the wire too, so
                    // it must be stripped by this rule as well — see
                    // [`answered_tool_use_id`].
                    .filter(|block| answered_tool_use_id(block).is_none())
                    .collect();
                if kept.len() != original_len {
                    repair.stripped_orphan_results += original_len - kept.len();
                    if !kept.is_empty() {
                        result.push(RichMessage {
                            role: message.role,
                            content: kept,
                            is_meta: None,
                        });
                    } else if result.is_empty() {
                        // Legacy keeps a placeholder here (messages.ts:5183-5193):
                        // dropping the message outright would make the payload
                        // START with an assistant message, which is a different
                        // 400 than the one being repaired.
                        repair.placeholder_messages += 1;
                        result.push(RichMessage {
                            role: message.role,
                            content: vec![ContentBlock::Text(
                                ORPHANED_TOOL_RESULT_NOTE.to_string(),
                            )],
                            is_meta: None,
                        });
                    }
                    // When `kept` is empty and something HAS been pushed, legacy
                    // drops the message entirely (content === null). Match that.
                    continue;
                }
                result.push(RichMessage {
                    role: message.role,
                    content: kept,
                    is_meta: message.is_meta,
                });
                continue;
            }
            result.push(message);
            continue;
        }

        // Repair 2: dedupe `tool_use` ids across the request. `per_message` is the
        // within-this-assistant view; the orphan/missing detection below needs it
        // rather than the cumulative set.
        let original_len = message.content.len();
        let mut per_message: Vec<String> = Vec::new();
        let mut kept: Vec<ContentBlock> = Vec::with_capacity(original_len);
        for block in message.content {
            if let ContentBlock::ToolUse(call) = &block {
                if !seen_tool_use_ids.insert(call.id.clone()) {
                    repair.deduped_tool_uses += 1;
                    continue;
                }
                per_message.push(call.id.clone());
            }
            kept.push(block);
        }
        if kept.is_empty() && kept.len() != original_len {
            // Legacy's placeholder applies only when stripping CHANGED the
            // content (`messages.ts:5252-5265`: the `push` mutates `finalContent`
            // but the rebuild at `:5262` is gated on `assistantContentChanged`,
            // so a push into an UNCHANGED array is discarded). The reachable
            // case in this port is the duplicate `tool_use` whose only block was
            // just stripped — an assistant that arrives with empty content stays
            // empty, byte-for-byte as legacy sends it.
            kept.push(ContentBlock::Text(
                INTERRUPTED_TOOL_USE_PLACEHOLDER.to_string(),
            ));
        }
        let assistant = RichMessage {
            role: message.role,
            content: kept,
            is_meta: None,
        };
        result.push(assistant);

        // The pair is this assistant and the user message IMMEDIATELY after it;
        // legacy only ever looks one ahead.
        let next_is_user = queue.front().is_some_and(is_user);

        let existing: Vec<String> = if next_is_user {
            tool_result_ids(queue.front().expect("checked by next_is_user"))
                .into_iter()
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };

        // Duplicate tool_results in the SAME user message: legacy strips the
        // second occurrence because the dedupe above already stripped the second
        // `tool_use`, and leaving both yields a duplicate-tool_result 400
        // (messages.ts:5274-5281).
        let mut unique_existing: Vec<String> = Vec::with_capacity(existing.len());
        let mut unique_existing_set: HashSet<String> = HashSet::with_capacity(existing.len());
        let mut saw_duplicate_result = false;
        for id in &existing {
            if !unique_existing_set.insert(id.clone()) {
                saw_duplicate_result = true;
                repair.stripped_orphan_results += 1;
                continue;
            }
            unique_existing.push(id.clone());
        }

        let per_message_set: HashSet<&str> =
            per_message.iter().map(String::as_str).collect();
        let missing: Vec<String> = per_message
            .iter()
            .filter(|id| !unique_existing_set.contains(id.as_str()))
            .cloned()
            .collect();
        let orphaned: HashSet<String> = unique_existing
            .iter()
            .filter(|id| !per_message_set.contains(id.as_str()))
            .cloned()
            .collect();

        if missing.is_empty() && orphaned.is_empty() && !saw_duplicate_result {
            continue;
        }

        let synthetic: Vec<ContentBlock> = missing
            .iter()
            .map(|id| {
                repair.synthesized_results += 1;
                synthetic_result(id)
            })
            .collect();

        let next_message = if next_is_user { queue.pop_front() } else { None };
        if let Some(next_message) = next_message {
            // Repair 3/4 land in the existing user message: synthetics go FIRST
            // (legacy's `[...syntheticBlocks, ...content]`, messages.ts:5365), then
            // orphans and duplicates are stripped from the rest.
            let mut patched: Vec<ContentBlock> = synthetic;
            let mut seen_here: HashSet<String> = HashSet::new();
            for block in next_message.content {
                // `answered_tool_use_id`, not a `ToolResult` match: a
                // `ToolReferences` block is this port's ToolSearch result and
                // answers its call exactly as fully — matching on `ToolResult`
                // here would strip the real answer and keep the synthetic
                // substitute for it.
                if let Some(id) = answered_tool_use_id(&block) {
                    if orphaned.contains(id) || !seen_here.insert(id.to_owned()) {
                        if orphaned.contains(id) {
                            repair.stripped_orphan_results += 1;
                        }
                        continue;
                    }
                }
                patched.push(block);
            }
            if !patched.is_empty() {
                result.push(RichMessage {
                    role: next_message.role,
                    content: patched,
                    is_meta: None,
                });
            } else {
                // Stripping emptied the message, but role alternation still needs
                // a user turn here — an assistant placeholder followed directly by
                // another assistant is a role-alternation 400
                // (messages.ts:5388-5395).
                repair.placeholder_messages += 1;
                result.push(RichMessage {
                    role: "user".to_string(),
                    content: vec![ContentBlock::Text(NO_CONTENT_MESSAGE.to_string())],
                    is_meta: None,
                });
            }
        } else if !synthetic.is_empty() {
            // No user message follows at all: insert one carrying the synthetics
            // (messages.ts:5397-5405).
            result.push(RichMessage {
                role: "user".to_string(),
                content: synthetic,
                is_meta: None,
            });
        }
    }

    (result, repair)
}

/// The same repair, discarding the accounting — the shape a caller wires into a
/// request path.
pub fn repair_history(messages: Vec<RichMessage>) -> Vec<RichMessage> {
    ensure_tool_result_pairing(messages).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolCall;
    use serde_json::json;

    fn assistant(calls: Vec<(&str, &str)>) -> RichMessage {
        RichMessage {
            is_meta: None,
            role: "assistant".into(),
            content: calls
                .into_iter()
                .map(|(id, name)| {
                    ContentBlock::ToolUse(ToolCall {
                        id: id.into(),
                        name: name.into(),
                        input: json!({}),
                    })
                })
                .collect(),
        }
    }

    fn results(ids: &[&str]) -> RichMessage {
        RichMessage {
            is_meta: None,
            role: "user".into(),
            content: ids
                .iter()
                .map(|id| ContentBlock::ToolResult(ToolResult::success(*id, "output")))
                .collect(),
        }
    }

    fn user_text(text: &str) -> RichMessage {
        RichMessage::user(text)
    }

    /// Compare histories by their serialized form.
    ///
    /// `RichMessage` and `ContentBlock` derive `Clone, Debug, Serialize,
    /// Deserialize` and NOT `PartialEq` (`rust/api.rs:79-119`), so an
    /// `assert_eq!` on them does not compile. Adding the derive would widen a
    /// type used across the whole port to satisfy a test; the JSON form is also
    /// the more honest comparison here, because it is the shape the provider
    /// actually sees.
    fn shape(messages: &[RichMessage]) -> serde_json::Value {
        serde_json::to_value(messages).expect("history serializes")
    }

    /// [`shape`] for one message's content array.
    fn blocks_shape(blocks: &[ContentBlock]) -> serde_json::Value {
        serde_json::to_value(blocks).expect("blocks serialize")
    }

    #[test]
    fn a_clean_history_is_returned_unchanged_and_unrepaired() {
        let history = vec![
            user_text("hi"),
            assistant(vec![("t1", "Read")]),
            results(&["t1"]),
            assistant(vec![]),
            user_text("thanks"),
        ];
        let (repaired, repair) = ensure_tool_result_pairing(&history);
        assert!(
            !repair.any(),
            "clean history must report no repair: {repair:?}"
        );
        assert_eq!(repaired.len(), history.len());
        assert_eq!(shape(&repaired), shape(&history));
    }

    #[test]
    fn an_unanswered_tool_use_gets_a_synthetic_error_result() {
        // The ESC-mid-multi-tool shape: the assistant carries two calls and the
        // user message answers only the first.
        let history = vec![
            user_text("go"),
            assistant(vec![("t1", "Read"), ("t2", "Write")]),
            results(&["t1"]),
        ];
        let (repaired, repair) = ensure_tool_result_pairing(&history);
        assert_eq!(repair.synthesized_results, 1, "{repair:?}");
        let last = repaired.last().expect("user message");
        let ids: Vec<ContentBlock> = last.content.clone();
        // Synthetics are PREPENDED (legacy's `[...syntheticBlocks, ...content]`).
        match &ids[0] {
            ContentBlock::ToolResult(result) => {
                assert_eq!(result.id, "t2");
                assert!(result.is_error);
                assert_eq!(result.error_flag, Some(true));
                assert_eq!(
                    result.content, SYNTHETIC_TOOL_RESULT_PLACEHOLDER,
                    "the placeholder text must stay byte-identical to legacy"
                );
            }
            other => panic!("expected the synthetic first, got {other:?}"),
        }
        assert_eq!(ids.len(), 2, "the real t1 result must survive");
    }

    #[test]
    fn the_synthetic_result_puts_is_error_true_on_the_wire() {
        // Proves the tri-state is right, not just the struct: an omitted
        // `is_error` here would be accepted by the API as a SUCCESSFUL result for
        // a call that never ran, which is the worse failure.
        let (repaired, _) = ensure_tool_result_pairing(&[
            user_text("go"),
            assistant(vec![("t1", "Read")]),
            results(&[]),
        ]);
        let block = match &repaired.last().unwrap().content[0] {
            ContentBlock::ToolResult(result) => result.anthropic_block(),
            other => panic!("{other:?}"),
        };
        assert_eq!(block["is_error"], json!(true), "{block}");
        assert_eq!(block["tool_use_id"], json!("t1"), "{block}");
    }

    #[test]
    fn an_assistant_with_no_following_user_message_still_gets_a_user_turn() {
        // Truncated history ending on the assistant: role alternation requires a
        // user message, and legacy inserts a synthetic one.
        let (repaired, repair) =
            ensure_tool_result_pairing(&[user_text("go"), assistant(vec![("t9", "Bash")])]);
        assert_eq!(repair.synthesized_results, 1);
        assert_eq!(repaired.len(), 3, "{repaired:?}");
        assert_eq!(repaired[2].role, "user");
        assert!(matches!(
            repaired[2].content[0],
            ContentBlock::ToolResult(_)
        ));
    }

    #[test]
    fn a_duplicate_tool_use_id_across_assistants_is_stripped() {
        // CC-1212: two assistants with different message ids carrying the same
        // tool_use id. The API rejects duplicate ids and the session deadlocks.
        let history = vec![
            user_text("go"),
            assistant(vec![("dup", "Read")]),
            results(&["dup"]),
            assistant(vec![("dup", "Read")]),
            results(&["dup"]),
        ];
        let (repaired, repair) = ensure_tool_result_pairing(&history);
        assert_eq!(repair.deduped_tool_uses, 1, "{repair:?}");
        let all_ids: Vec<&str> = repaired.iter().flat_map(|m| tool_use_ids(m)).collect();
        assert_eq!(all_ids.len(), 1, "{all_ids:?}");
        // The stripped assistant must not leave an unmatched result behind:
        // its result is now the orphan and gets removed too.
        let result_ids: Vec<&str> = repaired.iter().flat_map(|m| tool_result_ids(m)).collect();
        assert_eq!(
            result_ids,
            vec!["dup"],
            "the second copy's result must go with its use"
        );
    }

    #[test]
    fn a_duplicate_tool_result_in_one_message_is_stripped_once() {
        let history = vec![
            user_text("go"),
            assistant(vec![("t1", "Read")]),
            results(&["t1", "t1"]),
        ];
        let (repaired, repair) = ensure_tool_result_pairing(&history);
        assert_eq!(repair.stripped_orphan_results, 1, "{repair:?}");
        assert_eq!(tool_result_ids(repaired.last().unwrap()), vec!["t1"]);
    }

    #[test]
    fn an_orphaned_tool_result_in_the_pair_is_stripped() {
        // The user answers a call the assistant never made.
        let history = vec![
            user_text("go"),
            assistant(vec![("t1", "Read")]),
            results(&["t1", "ghost"]),
        ];
        let (repaired, repair) = ensure_tool_result_pairing(&history);
        assert!(repair.stripped_orphan_results >= 1, "{repair:?}");
        assert_eq!(tool_result_ids(repaired.last().unwrap()), vec!["t1"]);
    }

    #[test]
    fn a_leading_tool_result_message_has_its_results_stripped_and_a_note_kept() {
        // Resume after compaction dropped the assistant: messages[0] is a
        // tool_result, which the API rejects as "messages.0.content: unexpected
        // tool_use_id".
        let (repaired, repair) =
            ensure_tool_result_pairing(&[results(&["gone"]), user_text("more")]);
        assert!(repair.stripped_orphan_results >= 1, "{repair:?}");
        assert_eq!(repaired.len(), 2, "{repaired:?}");
        assert_eq!(
            blocks_shape(&repaired[0].content),
            blocks_shape(&[ContentBlock::Text(ORPHANED_TOOL_RESULT_NOTE.into())]),
            "the payload must still start with a user turn: {repaired:?}"
        );
    }

    #[test]
    fn a_tool_result_message_after_another_user_message_is_stripped_too() {
        // The lookahead never sees a user preceded by a user, so this is the
        // second half of the same legacy branch: the orphan results must be gone
        // and no synthetic may be invented for them.
        let (repaired, repair) =
            ensure_tool_result_pairing(&[user_text("a"), results(&["x"]), user_text("b")]);
        assert_eq!(repair.synthesized_results, 0, "{repair:?}");
        assert!(
            tool_result_ids(&repaired[1]).is_empty(),
            "an orphan result behind a user message must be stripped: {:?}",
            repaired[1]
        );
    }

    #[test]
    fn a_user_message_emptied_by_stripping_still_maintains_role_alternation() {
        // assistant(t1) then a user carrying ONLY the orphan "ghost": the pair
        // message becomes empty once the missing t1 synthetic is accounted for,
        // and legacy substitutes NO_CONTENT_MESSAGE rather than dropping the turn.
        let history = vec![
            user_text("go"),
            assistant(vec![]),
            results(&["ghost"]),
            assistant(vec![("t2", "Read")]),
        ];
        let (repaired, _) = ensure_tool_result_pairing(&history);
        for pair in repaired.windows(2) {
            assert!(
                !(pair[0].role == "assistant" && pair[1].role == "assistant"),
                "two assistants in a row is a role-alternation 400: {:?}",
                repaired.iter().map(|m| &m.role).collect::<Vec<_>>()
            );
        }
    }

    /// A `ToolSearch` result, which is this port's `ToolReferences` variant.
    fn references(id: &str, names: &[&str]) -> RichMessage {
        RichMessage {
            is_meta: None,
            role: "user".into(),
            content: vec![ContentBlock::ToolReferences {
                id: id.into(),
                names: names.iter().map(|n| (*n).to_string()).collect(),
            }],
        }
    }

    /// The regression this file was rewritten for, and the reason the id helpers
    /// go through [`answered_tool_use_id`] rather than matching `ToolResult`.
    ///
    /// A ToolSearch call is answered by a `ToolReferences` block, which is
    /// encoded on the wire AS a `tool_result` (`providers.rs:299`). Recognising
    /// only `ToolResult` made this port look unanswered, so the repair prepended
    /// a synthetic `[Tool result missing due to internal error]` for the SAME id
    /// and left the real one in place — producing the duplicate-tool_result 400
    /// that legacy's dedupe (`messages.ts:5274-5281`) exists to remove, and
    /// destroying a ToolSearch answer that carried the tool names the next turn
    /// depends on. Caught by
    /// `tests/conditional_instruction_fixture.rs::mixed_toolsearch_references_
    /// and_instruction_siblings_survive_resume_without_metadata_loss`.
    #[test]
    fn a_tool_references_block_counts_as_an_answer_and_is_never_replaced() {
        let history = vec![
            user_text("go"),
            assistant(vec![("search", "ToolSearch"), ("read", "Read")]),
            {
                let mut both = references("search", &["mcp__one__fixture_echo"]);
                both.content
                    .push(ContentBlock::ToolResult(ToolResult::success(
                        "read", "output",
                    )));
                both
            },
        ];
        let (repaired, repair) = ensure_tool_result_pairing(&history);
        assert!(
            !repair.any(),
            "both calls are answered, one of them by a ToolReferences block: {repair:?}"
        );
        // Not merely "no repair reported" — assert the real answer survived.
        let last = repaired.last().expect("pair message");
        assert!(
            matches!(&last.content[0], ContentBlock::ToolReferences { id, names }
                if id == "search" && names == &["mcp__one__fixture_echo".to_string()]),
            "the structured references must be untouched: {:?}",
            last.content
        );
        assert_eq!(
            tool_result_ids(last),
            vec!["search", "read"],
            "no synthetic may be prepended for an id already answered"
        );
        assert_eq!(
            shape(&repaired),
            shape(&history),
            "byte-identical passthrough"
        );
    }

    #[test]
    fn a_tool_references_block_is_stripped_as_an_orphan_when_its_use_is_gone() {
        // The mirror case: a references block whose call was deduped away must be
        // stripped like any other result, or the payload carries an unpaired
        // tool_result id.
        let history = vec![
            user_text("go"),
            assistant(vec![("search", "ToolSearch")]),
            references("search", &["a"]),
            assistant(vec![("search", "ToolSearch")]),
            references("search", &["a"]),
        ];
        let (repaired, repair) = ensure_tool_result_pairing(&history);
        assert_eq!(repair.deduped_tool_uses, 1, "{repair:?}");
        let ids: Vec<&str> = repaired.iter().flat_map(|m| tool_result_ids(m)).collect();
        assert_eq!(
            ids,
            vec!["search"],
            "the second copy's references must go with its stripped use"
        );
    }

    #[test]
    fn empty_input_is_returned_empty() {
        let (repaired, repair) = ensure_tool_result_pairing(&[]);
        assert!(repaired.is_empty());
        assert!(!repair.any());
    }

    #[test]
    fn repair_never_mutates_the_input_history() {
        // The caller keeps `conversation` intact; only the outbound request is
        // repaired. If this ever shares ownership, an interrupted turn's real
        // results would be silently overwritten in the session record.
        let history = vec![user_text("go"), assistant(vec![("t1", "Read")])];
        let before = history.clone();
        let _ = repair_history(&history);
        assert_eq!(shape(&history), shape(&before));
    }

    #[test]
    fn a_history_that_survives_two_rounds_is_stable() {
        // Repair must be idempotent: a repaired request, repaired again, changes
        // nothing. Non-idempotence would mean the accounting lies about the second
        // round and could churn a persisted transcript forever.
        let history = vec![
            user_text("go"),
            assistant(vec![("t1", "Read"), ("t2", "Write")]),
            results(&["t1"]),
        ];
        let once = repair_history(&history);
        let twice = repair_history(&once);
        let (_, second_repair) = ensure_tool_result_pairing(&once);
        assert!(!second_repair.any(), "{second_repair:?}");
        assert_eq!(shape(&once), shape(&twice));
    }
}
