//! The `handlePromptSubmit` contract: one submitted buffer, one dispatch arm.
//!
//! `src/utils/handlePromptSubmit.ts` is the only place that rewrites what the
//! user typed before a turn starts: it strips the queue-processor early return,
//! drops blank input, expands `[Pasted text #N]` references, recognises a
//! leading slash command, and routes the result either to the live queue
//! (`:314-351`) or to `executeUserInput` (`:360-387`). The TUI already did all
//! of that inside [`super::InteractiveState::submit`], but as one unnamed block
//! of state mutation, so no test could say which arm a given buffer took.
//!
//! This module is that block extracted as a pure decision:
//!
//! * [`handle_prompt_submit`] takes the raw buffer, the paste store and the
//!   busy flag and returns a [`SubmitDecision`];
//! * the decision names the handler the arm belongs to ([`SubmitHandler`]) and,
//!   for a dispatch, carries the rewrite the handler receives
//!   ([`PromptSubmission`]);
//! * `InteractiveState::submit` still owns the state effects (history push,
//!   input clearing, the enqueue call) and maps the decision back onto the
//!   existing [`super::InteractiveOutcome`] variants, so routing the live path
//!   through this function changed no observable behaviour.
//!
//! Deliberate scope limits, matching the TUI's existing submit path:
//! * the legacy queue-processor arm (`queuedCommands?.length`, `:150-172`)
//!   belongs to `TurnQueue`'s drain, not to a keystroke, so it is not modelled
//!   here;
//! * `mode`/`skipSlashCommands` are not inputs: the TUI's buffer encodes bash
//!   mode as a leading `!` and has no bridge-origin submits, and both are
//!   carried through unchanged by every arm;
//! * `@`-mention files are surfaced on the submission but resolved by the
//!   prompt turn (`attachments::process_at_mentioned_files`), exactly where
//!   legacy's `processUserInput` does it. The contract owns the *dispatch*, not
//!   the attachment reads.

use super::prompt_editor::{self, PastedContents};
use super::trailing_backslashes;
use crate::attachments;

use super::local_slash_command_starts_turn;

/// The handler an arm is handed to. Tests assert this directly; the live TUI
/// maps `Slash` and `Prompt` onto the same [`super::InteractiveOutcome::Submit`]
/// because `run_tui` resolves both through the slash dispatcher (a plain prompt
/// degrades to `Action::Prompt`), while `Queue` is the one arm that must not
/// start a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubmitHandler {
    /// `slash::dispatch_with_plugins`: the host's `Action` handler.
    Slash,
    /// The prompt turn (`run_prompt`/`ask`), including the `@`-mention
    /// attachment resolution it performs.
    Prompt,
    /// `TurnQueue::enqueue_user_prompt`: the busy-period producer
    /// (`handlePromptSubmit.ts:314-351`).
    Queue,
}

/// A slash invocation parsed the way legacy parses it at
/// `handlePromptSubmit.ts:230-237`: the name ends at the first ASCII space and
/// the arguments are the trimmed remainder. This is only the *classification*;
/// alias resolution and enablement stay in `slash::dispatch`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SlashInvocation {
    pub name: String,
    pub args: String,
}

/// One submit after the contract's rewrites, as the chosen handler receives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromptSubmission {
    /// The value handed to the handler: trimmed, with `[Pasted text #N]`
    /// references expanded (`handlePromptSubmit.ts:216`).
    pub text: String,
    /// The trimmed value before expansion — legacy's `preExpansionValue`
    /// (`:339`, `:363`), which history and queued commands retain.
    pub pre_expansion: String,
    pub handler: SubmitHandler,
    /// `Some` only when the expanded text starts with `/`.
    pub slash: Option<SlashInvocation>,
    /// `@`-mentioned files in source order, deduplicated by the shared
    /// extractor (`attachments.ts:2755-2788`). Always empty for a slash arm:
    /// legacy lets the slash command own its own argument interpretation.
    pub mentions: Vec<String>,
    /// Live `[Pasted text #N]` references (`tengu_paste_text`'s
    /// `pastedTextCount`, `:220-224`).
    pub pasted_texts: usize,
    /// Their UTF-16 content length sum, because `String.length` is what legacy
    /// measures.
    pub pasted_text_bytes: usize,
    /// Image pastes whose `[Image #N]` placeholder is still in the text
    /// (`:178-187`). The TUI does not forward image payloads on this path yet;
    /// the count keeps the contract honest about what was dropped.
    pub images: usize,
}

/// Inputs to [`handle_prompt_submit`]. Borrowed so the contract never clones
/// the paste payloads just to classify them.
pub(crate) struct PromptSubmit<'a> {
    /// The raw prompt buffer, untrimmed.
    pub input: &'a str,
    pub pasted_contents: &'a PastedContents,
    /// `queryGuard.isActive || isExternalLoading` in legacy (`:314`).
    pub busy: bool,
    pub project: &'a std::path::Path,
}

/// The contract's result. The three non-dispatch arms are legacy's silent
/// returns; the TUI turns them back into `Ignore`/`Redraw`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SubmitDecision {
    /// `input.trim() === ''` (`handlePromptSubmit.ts:188-190`).
    Empty,
    /// A bare `/` keeps the live command list visible instead of submitting
    /// (this is the TUI's own guard at `tty.rs`'s `submit`).
    CommandList,
    /// An odd number of trailing backslashes continues on a fresh line rather
    /// than submitting.
    Continue,
    Dispatch(PromptSubmission),
}

/// Port of `handlePromptSubmit`'s input preprocessing and dispatch choice.
///
/// Order is legacy's own: blank input, the bare-slash guard, the continuation
/// check, paste expansion, slash classification, then the busy enqueue. The
/// first four checks run on the raw/trimmed buffer; only the classification
/// sees the expanded text, so a pasted `/model` expands first and then routes
/// as a slash command, exactly as `finalInput` does at `:216-229`.
pub(crate) fn handle_prompt_submit(request: PromptSubmit<'_>) -> SubmitDecision {
    let trimmed = request.input.trim();
    if trimmed.is_empty() {
        return SubmitDecision::Empty;
    }
    if trimmed == "/" {
        return SubmitDecision::CommandList;
    }
    // The TUI's continuation key (`tty.rs`'s `submit`) reads the untrimmed
    // buffer, and so does legacy's trailing-backslash check.
    if trailing_backslashes(request.input) % 2 == 1 {
        return SubmitDecision::Continue;
    }

    let text = prompt_editor::expand_pasted_text(trimmed, request.pasted_contents);
    let slash = slash_invocation(&text);
    let local_panel = slash.as_ref().is_some_and(|invocation| {
        invocation.args.is_empty()
            && matches!(invocation.name.as_str(), "model" | "effort" | "status")
    });
    let mentions = match slash {
        Some(_) => Vec::new(),
        None => attachments::extract_at_mentioned_files(&text),
    };
    // Local slash commands belong to the still-mounted prompt, not the prompt
    // queue. Model-backed commands remain ordinary submissions so the host can
    // queue their expanded prompt instead of starting a nested turn.
    let handler = if request.busy && local_panel {
        SubmitHandler::Slash
    } else if request.busy
        && !slash.as_ref().as_ref().is_some_and(|invocation| {
            !local_slash_command_starts_turn(request.project, &invocation.name)
        })
    {
        SubmitHandler::Queue
    } else if slash.is_some() {
        SubmitHandler::Slash
    } else {
        SubmitHandler::Prompt
    };
    let (pasted_texts, pasted_text_bytes) = pasted_text_stats(trimmed, request.pasted_contents);
    let images = retained_image_count(trimmed, request.pasted_contents);

    SubmitDecision::Dispatch(PromptSubmission {
        text,
        pre_expansion: trimmed.to_owned(),
        handler,
        slash,
        mentions,
        pasted_texts,
        pasted_text_bytes,
        images,
    })
}

/// `finalInput.trim().startsWith('/')` plus the name/args split at
/// `handlePromptSubmit.ts:229-237`.
fn slash_invocation(text: &str) -> Option<SlashInvocation> {
    let rest = text.strip_prefix('/')?;
    Some(match rest.find(' ') {
        Some(space) => SlashInvocation {
            name: rest[..space].to_owned(),
            args: rest[space + 1..].trim().to_owned(),
        },
        None => SlashInvocation {
            name: rest.to_owned(),
            args: String::new(),
        },
    })
}

/// Legacy's `tengu_paste_text` pair (`:217-224`): only references whose store
/// entry is a text paste count, and the sum is `content.length` in UTF-16.
fn pasted_text_stats(text: &str, pasted: &PastedContents) -> (usize, usize) {
    let mut count = 0;
    let mut bytes = 0;
    for id in prompt_editor::referenced_ids(text) {
        let Some(value) = pasted.get(&id) else {
            continue;
        };
        if value["type"] != "text" {
            continue;
        }
        count += 1;
        bytes += value["content"]
            .as_str()
            .map(|content| content.encode_utf16().count())
            .unwrap_or(0);
    }
    (count, bytes)
}

/// Images survive a submit only while their `[Image #N]` placeholder is still
/// in the text (`:178-187`); a deleted pill drops the image. `isValidImagePaste`
/// is `type === 'image' && content !== ''`.
fn retained_image_count(text: &str, pasted: &PastedContents) -> usize {
    let references = prompt_editor::referenced_ids(text);
    pasted
        .iter()
        .filter(|(id, value)| {
            value["type"] == "image"
                && references.iter().any(|reference| reference == *id)
                && value["content"]
                    .as_str()
                    .is_some_and(|content| !content.is_empty())
        })
        .count()
}
