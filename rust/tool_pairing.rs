//! Repair outbound tool-call/result adjacency after resume or compaction.
//!
//! Calls are globally unique (first occurrence wins). Each assistant call has
//! exactly one result in the immediately following user turn. Missing results
//! become explicit errors; orphan and duplicate results are removed. Structured
//! ToolSearch references count as results. Retained messages keep their metadata.
//! The owned input is consumed without cloning message bodies.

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
pub fn ensure_tool_result_pairing(messages: Vec<RichMessage>) -> (Vec<RichMessage>, PairingRepair) {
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
                            is_meta: message.is_meta,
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
                            is_meta: message.is_meta,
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
            is_meta: message.is_meta,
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

        let per_message_set: HashSet<&str> = per_message.iter().map(String::as_str).collect();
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

        let next_message = if next_is_user {
            queue.pop_front()
        } else {
            None
        };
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
                    is_meta: next_message.is_meta,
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
                    is_meta: next_message.is_meta,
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












































































































































































































































































































































































































 
