//! Session-list model and formatters, ported from `src/components/MessageSelector.tsx`
//! (the `/rewind` message picker, 831 lines).
//!
//! This is the **non-interactive core**: the two exported pure helpers the
//! picker guards every restore path with, ported onto [`BridgeMessage`].
//! `src/components/MessageSelector.tsx` exports exactly two pure functions:
//!
//! * [`selectable_user_messages_filter`] — the pick-list predicate
//!   (`MessageSelector.tsx:767-792`), used at `:61` to build the options and
//!   by `QueryEngine.ts` three times (replayable-message filter, "skip
//!   non-user-authored" gate, file-history snapshot trigger).
//! * [`messages_after_are_only_synthetic`] — the skip-confirm check
//!   (`:799-830`), consumed by `REPL.tsx:3045` (user-cancel restore) and
//!   `:3806` (message-actions edit path).
//!
//! The interactive dialog lives in `rust/tty.rs`
//! ([`RewindPickerState`](crate::tty::RewindPickerState)): it mounts from
//! the bare `/rewind` slash dispatch, builds its pick list with
//! [`rewind_targets_from_messages`], windows it with
//! [`first_visible_index`], and dispatches the confirmed row through
//! `InteractiveRequest::Rewind`. The host applies the chosen arm:
//! conversation-only (`Session::rewind_to` without file history),
//! code-only (`FileHistory::rewind` without truncating messages), both,
//! and "Summarize from here" (`partialCompactConversation(...,
//! 'from')` → `Session::compact_from_with_boundary`). `Esc` steps back
//! from the confirm stage and then closes; arrows / `j`/`k` clamp
//! exactly like the legacy component.
//!
//! What is **not** ported: the virtual current-prompt row (`:61-66`; the
//! Rust prompt is not a session message until submitted),
//! `getRestoreOptions`' `summarize_up_to` arm (offered only when
//! `"external" === 'ant'` at `:121`, which is false in this build),
//! `computeDiffStatsBetweenMessages` (`:722-766`), and the diff-stat
//! render components. `canRestoreCode` is supplied by the host's
//! `FileHistory::diff_stats` rather than recomputed from tool results.
//!
//! The two helpers are ported against [`BridgeMessage`] because that struct
//! already carries the projection the bridge lane needed (`message_type`,
//! `is_meta`, `tool_use_result`, `is_compact_summary`, `content`) and
//! `bridge_init.rs` now carries the one remaining flag
//! (`is_visible_in_transcript_only`, `src/types/message.ts:13`). The missing
//! predicates already live in `bridge_init.rs`: [`is_synthetic_message`]
//! (bridge_init.rs:1454, over `SYNTHETIC_MESSAGES` at `:78`).
//! `isToolUseResultMessage` (`src/utils/messages.ts:843-852`) is re-expressed
//! on the bridge projection.
//!
//! Landed as `pub(crate) mod message_selector` in `rust/tty.rs`. The picker
//! mount consumes the filter, the window helper, the restore-option text and
//! the target builder; [`messages_after_are_only_synthetic`] still has no
//! call site because the Rust rewind path never pre-checks a skip-confirm
//! (the host truncates by count). The module-level `allow(dead_code)` keeps
//! that pinned predicate compiling without pretending it is wired — deleting
//! it would remove the contract a later RE/`QueryEngine`-shaped consumer
//! needs.

use crate::bridge_init::{BridgeMessage, MessageContent, is_synthetic_message};

// The seven "non-user-authored" tags `selectableUserMessagesFilter` excludes
// (`MessageSelector.tsx:788`). Values from `src/constants/xml.ts`:
// `BASH_STDOUT_TAG = 'bash-stdout'` (:9), `BASH_STDERR_TAG = 'bash-stderr'`
// (:10), `LOCAL_COMMAND_STDOUT_TAG = 'local-command-stdout'` (:11),
// `LOCAL_COMMAND_STDERR_TAG = 'local-command-stderr'` (:12),
// `TICK_TAG = 'tick'` (:25), `TASK_NOTIFICATION_TAG = 'task-notification'`
// (:28), `TEAMMATE_MESSAGE_TAG = 'teammate-message'` (:52).
//
// The legacy test is `messageText.indexOf('<' + TAG + '>') !== -1` — a
// substring search over the trimmed last-block (or whole string) text — for
// six of the tags. The teammate arm drops the `>` (`:789`):
// `messageText.indexOf(`<${TEAMMATE_MESSAGE_TAG}`) !== -1`, so a message with
// attributes (`<teammate-message from="…">`) is excluded too. The port keeps
// that asymmetry rather than "tidying" it.
// Do not reuse `crate::attribution::TERMINAL_OUTPUT_TAGS` here: that table
// is attribution's own (`src/constants/xml.ts:16-23`), which additionally
// contains `bash-input` and `local-command-caveat` and omits `tick`,
// `task-notification`, and `teammate-message` — swapping it in would exclude
// the wrong message set.
const NON_USER_AUTHORED_TAGS: [&str; 7] = [
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<bash-stdout>",
    "<bash-stderr>",
    "<task-notification>",
    "<tick>",
    "<teammate-message",
];

/// The `Revise` vs `Rewind` confirm text (`MessageSelector.tsx:402-415`,
/// `getRestoreOptionConversationText`). The dialog's restore options carry
/// these descriptions; the data core is the pure string table so a future
/// interactive port has the bytes pinned.
pub fn restore_option_conversation_text(option: &str) -> &'static str {
    match option {
        "summarize" => "Messages after this point will be summarized.",
        "summarize_up_to" => {
            "Preceding messages will be summarized. This and subsequent messages will remain unchanged — you will stay at the end of the conversation."
        }
        "both" | "conversation" => "The conversation will be forked.",
        "code" | "nevermind" => "The conversation will be unchanged.",
        // Legacy has no `default` arm — an unknown `RestoreOption` falls
        // through the `switch` and returns `undefined`. The port takes a
        // closed `&str` and must name the hole: empty is the honest
        // "no description" value, and the caller never passes an unknown key.
        _ => "",
    }
}

/// One selectable row of the `/rewind` pick list, projected from the
/// Rust session's plain message vector.
///
/// Legacy's `MessageSelector` receives the full `Message[]` and keeps
/// `messageOptions = messages.filter(selectableUserMessagesFilter)`
/// (`MessageSelector.tsx:61`), then restores the conversation to the
/// point *before* the chosen message. The Rust session stores the
/// same turns as role/content pairs (`crate::api::Message`), so the
/// index in that vector is the rewind count the existing
/// `Session::rewind_to(count)` seam takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindTarget {
    /// Position in the session's message vector — the argument
    /// `Session::rewind_to` / `Action::Rewind` expects.
    pub index: usize,
    /// The prompt text the pick list renders.
    pub text: String,
    /// Whether the file-history snapshot for this message would change any
    /// tracked file. Legacy's `canRestoreCode`:
    /// `isFileHistoryEnabled && diffStatsForRestore?.filesChanged?.length > 0`
    /// (`MessageSelector.tsx:313`); the option list uses it to offer
    /// "Restore code" / "Restore code and conversation".
    pub can_restore_code: bool,
    /// `(current)` is the virtual row `MessageSelector.tsx:60-66` appends
    /// after every real prompt. Selecting it closes the picker without
    /// rewinding anything.
    pub is_current: bool,
    /// `computeDiffStatsBetweenMessages()` output for this row. `None` means
    /// the host could not load file-history metadata, which legacy paints as
    /// `⚠ No code restore`.
    pub diff_stats: Option<RewindDiffStats>,
    /// The transcript entry's ISO timestamp, so the confirm stage can print
    /// legacy's `(<relative time>)` row under the restored prompt
    /// (`MessageSelector.tsx:336-339`). `None` when the session predates
    /// timestamps.
    pub timestamp: Option<String>,
}

/// The subset of `DiffStats` the picker renders.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RewindDiffStats {
    pub files_changed: Vec<String>,
    pub insertions: usize,
    pub deletions: usize,
}

/// `messageOptions` over a Rust session's messages:
/// `messages.filter(selectableUserMessagesFilter)`.
///
/// The bridge projection is `BridgeMessage::user_text(&message.content)`
/// because a Rust session message is a single string, and the filter
/// still excludes synthetic prompts, meta turns and the seven
/// non-user-authored tags. Tool results and assistant turns are not
/// in this vector at all (the CLI stores those in `rich_history`), so
/// every accepted row is a genuine user prompt and its index is the
/// count of messages that preceded it.
///
/// `code_restore_indices` is the subset of message indexes whose
/// file-history snapshot has changed files (the host's
/// `FileHistory::diff_stats` result). Rows outside the subset keep the
/// legacy "No code restore" posture: the confirm list omits the code
/// arms for them.
pub fn rewind_targets_from_messages(
    messages: &[crate::api::Message],
    code_restore_indices: &[usize],
) -> Vec<RewindTarget> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == "user")
        .filter(|(_, message)| {
            selectable_user_messages_filter(&BridgeMessage::user_text(&message.content))
        })
        .map(|(index, message)| RewindTarget {
            index,
            text: message.content.clone(),
            can_restore_code: code_restore_indices.contains(&index),
            is_current: false,
            diff_stats: None,
            timestamp: None,
        })
        .collect()
}

/// `MAX_VISIBLE_MESSAGES = 7` (`MessageSelector.tsx:45`).
pub const MAX_VISIBLE_MESSAGES: usize = 7;

/// The first visible index of the pick list (`MessageSelector.tsx:70`):
/// `Math.max(0, Math.min(selectedIndex - floor(7 / 2), len - 7))` — the
/// selected row is oriented as the middle of the visible window. Integer
/// `saturating_sub` stands in for the `Math.max(0, …)` floor; the
/// `Math.min(…, len - 7)` cap only binds when the list overflows the window.
pub fn first_visible_index(selected_index: usize, options_len: usize) -> usize {
    let centered = selected_index.saturating_sub(MAX_VISIBLE_MESSAGES / 2);
    centered.min(options_len.saturating_sub(MAX_VISIBLE_MESSAGES))
}

/// `selectableUserMessagesFilter` (`MessageSelector.tsx:767-792`).
///
/// The predicate in legacy's order, bridged onto [`BridgeMessage`]:
///
/// 1. `message.type !== 'user'` → `false`. The bridge field is
///    `message_type: String` (default `""`), so the test is `!= "user"`.
/// 2. First content block is `{type: 'tool_result'}` → `false`. On the bridge
///    projection a `Blocks` arm whose first block has `block_type ==
///    "tool_result"` is the same shape; the `Text`/`Other` arms have no
///    first block and skip this arm.
/// 3. `isSyntheticMessage(message)` → `false`. Delegates to
///    [`is_synthetic_message`] (bridge_init.rs:1454), which already encodes
///    `src/utils/messages.ts:310`: type not `progress`/`attachment`/`system`
///    and a first `text` block whose exact text is in `SYNTHETIC_MESSAGES`.
///    Note the synthetic check runs *before* the tag scan — a synthetic
///    `<tick>` ping is excluded here whether or not its text was scanned.
/// 4. `isMeta` → `false`, `isCompactSummary || isVisibleInTranscriptOnly` →
///    `false`. The three flags are `is_meta` / `is_compact_summary` /
///    `is_visible_in_transcript_only` on the bridge projection.
/// 5. The last-block text (or whole string) must not contain any of the
///    seven [`NON_USER_AUTHORED_TAGS`]. The text extraction mirrors legacy:
///    `typeof content === 'string' ? content.trim() : lastBlock &&
///    isTextBlock(lastBlock) ? lastBlock.text.trim() : ''` — i.e. a `Text`
///    arm holds the whole string, a `Blocks` arm uses only the *last*
///    block and only when it is a `text` block, `Other` yields `""`.
pub fn selectable_user_messages_filter(message: &BridgeMessage) -> bool {
    // (1)
    if message.message_type != "user" {
        return false;
    }
    // (2)
    if let MessageContent::Blocks(blocks) = &message.content {
        if blocks
            .first()
            .is_some_and(|b| b.block_type == "tool_result")
        {
            return false;
        }
    }
    // (3)
    if is_synthetic_message(message) {
        return false;
    }
    // (4)
    if message.is_meta {
        return false;
    }
    if message.is_compact_summary || message.is_visible_in_transcript_only {
        return false;
    }
    // (5)
    let text = last_block_text(&message.content);
    if NON_USER_AUTHORED_TAGS.iter().any(|tag| text.contains(tag)) {
        return false;
    }
    true
}

/// The text `selectableUserMessagesFilter` scans (`MessageSelector.tsx:783-785`).
/// Split out so the extraction's legacy quirks are pinned separately from the
/// exclusion arms: only the last block of a `Blocks` arm is read, and only
/// when it is a `text` block; `Other` reads as `""`.
fn last_block_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text.trim().to_owned(),
        MessageContent::Blocks(blocks) => match blocks.last() {
            Some(block) if block.block_type == "text" => {
                block.text.as_deref().unwrap_or_default().trim().to_owned()
            }
            _ => String::new(),
        },
        MessageContent::Other => String::new(),
    }
}

/// `isToolUseResultMessage` (`src/utils/messages.ts:843-852`) on the bridge
/// projection.
///
/// Legacy: `message.type === 'user' && ((Array.isArray(content) &&
/// content[0]?.type === 'tool_result') || Boolean(toolUseResult))`. The
/// second term maps onto the bridge's own `tool_use_result` flag (it exists
/// precisely because `isToolUseResultMessage` was the bridge's first
/// consumer — bridge_init.rs:122). The first term is the same `Blocks`-arm
/// read as the filter's arm (2) above.
fn is_tool_use_result_message(message: &BridgeMessage) -> bool {
    if message.message_type != "user" {
        return false;
    }
    if message.tool_use_result {
        return true;
    }
    matches!(
        &message.content,
        MessageContent::Blocks(blocks)
            if blocks.first().is_some_and(|b| b.block_type == "tool_result")
    )
}

/// `messagesAfterAreOnlySynthetic` (`MessageSelector.tsx:799-830`).
///
/// Scans `(from_index + 1, messages.len())` and returns `true` when there is
/// nothing meaningful to confirm after `messages[from_index]` — e.g. the
/// user hit enter then immediately cancelled (`REPL.tsx:3045`). Legacy's
/// arm order, each `continue`ing past a non-meaningful type:
///
/// 1. `isSyntheticMessage(msg)` → skip (bridge's [`is_synthetic_message`]).
/// 2. `isToolUseResultMessage(msg)` → skip ([`is_tool_use_result_message`]).
/// 3. `msg.type === 'progress' | 'system' | 'attachment'` → skip. These are
///    also the types [`is_synthetic_message`] refuses — the arms must stay
///    distinct because a `system` message with synthetic text is skipped
///    here and *not* by arm 1.
/// 4. `msg.type === 'user' && msg.isMeta` → skip.
/// 5. `msg.type === 'assistant'`: meaningful when any block is a non-empty
///    `text` (`block.text.trim()` truthy) or a `tool_use` —
///    `content.some(block => block.type === 'text' && block.text.trim() ||
///    block.type === 'tool_use')` — otherwise skip.
/// 6. `msg.type === 'user'` → meaningful (`return false`).
/// 7. anything else (e.g. `tombstone`) → skip.
///
/// Note the operator precedence in arm 5 is legacy's: `&&` binds tighter
/// than `||`, so the arm is `(type === 'text' && text.trim()) || type ===
/// 'tool_use'`. The bridge's `ContentBlock` carries `text: Option<String>`;
/// a `text` block with `None` reads as empty, and `Blocks` with no
/// `tool_use`/non-empty-`text` is skipped — including the empty-blocks case,
/// where `some` is false and execution reaches `continue`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn messages_after_are_only_synthetic(messages: &[BridgeMessage], from_index: usize) -> bool {
    // `from_index + 1` would overflow for `usize::MAX`; the scan past the end
    // must read as "nothing follows", so saturate instead of panicking.
    for msg in messages.iter().skip(from_index.saturating_add(1)) {
        // (1)
        if is_synthetic_message(msg) {
            continue;
        }
        // (2)
        if is_tool_use_result_message(msg) {
            continue;
        }
        // (3)
        if matches!(
            msg.message_type.as_str(),
            "progress" | "system" | "attachment"
        ) {
            continue;
        }
        // (4)
        if msg.message_type == "user" && msg.is_meta {
            continue;
        }
        // (5)
        if msg.message_type == "assistant" {
            if let MessageContent::Blocks(blocks) = &msg.content {
                let has_meaningful = blocks.iter().any(|block| {
                    (block.block_type == "text"
                        && block
                            .text
                            .as_deref()
                            .unwrap_or_default()
                            .trim()
                            .chars()
                            .next()
                            .is_some())
                        || block.block_type == "tool_use"
                });
                if has_meaningful {
                    return false;
                }
            }
            continue;
        }
        // (6)
        if msg.message_type == "user" {
            return false;
        }
        // (7) — any other type is non-meaningful; loop continues.
    }
    true
}

































































































































































































































































































































































































































 
