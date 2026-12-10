//! Busy-turn keyboard: the prompt stays live while a turn is in flight.
//!
//! ## The defect this closes
//!
//! `run_tui`'s event loop runs a turn *inline*: the `Submit` arm parks the
//! loop inside the host handler, so `event::read` never runs again until the
//! answer is printed. The queue's busy-enqueue producer
//! (`InteractiveState::submit`'s `self.busy` branch, porting
//! `handlePromptSubmit.ts:314-351`) was therefore runtime-dead: a real user
//! typing "while Claude is thinking" hit a terminal that answered nothing,
//! and no keystroke ever reached the shared [`TurnQueue`]. The drain side was
//! fully wired and test-pinned (`tests/command_queue_e2e.rs`); only this
//! producer was unreachable.
//!
//! ## The legacy contract this restores
//!
//! * `src/utils/handlePromptSubmit.ts:314-351` - while `queryGuard.isActive`,
//!   Enter routes the trimmed buffer to `enqueue({value, mode:'prompt'})`
//!   (default priority `next`, `messageQueueManager.ts:128-135`), clears the
//!   buffer, and starts no nested query. An explicit single-line `/effort`
//!   and the thinking shortcut are local controls for the next request, not prompts.
//! * `src/hooks/useCancelRequest.ts:87-167` - while a task runs, Esc
//!   (`chat:cancel`) and Ctrl+C (`app:interrupt`) abort *only* the task; the
//!   queue and the draft survive (`handleCancel` priority 1, `:95-102`). The
//!   pop-queue branch (`:104-110`) belongs to the idle loop (wired in
//!   `InteractiveState::apply`'s Cancel/Interrupt arms), as does the
//!   double-press exit: neither is reachable from here by design.
//! * The prompt stays visible during the turn (`REPL.tsx` keeps `PromptInput`
//!   mounted while `isLoading`); this port paints the draft as rows under
//!   the live stream band. In explicit multiline mode Enter edits and Esc
//!   leaves the editor without cancelling. Only ordinary mode enqueues and
//!   lets bare PgUp/PgDn page the stream preview without editing the draft.
//!
//! ## Shape: a pure state machine plus one reader thread
//!
//! [`BusyKeyboard`] is the key-buffer-queue machine: no terminal, no clock,
//! no I/O, driven by [`BusyKeyboard::handle`] exactly like
//! [`InteractiveState::apply`] is on the idle path. [`start`] spawns the one
//! reader thread the architecture allows: crossterm keeps a *single*
//! process-wide input source behind a mutex, so while the pump runs, no other
//! code may read events - the permission dialog path therefore pauses the
//! pump (joining the reader, [`DialogPause`]) around itself and resumes it
//! after. Draft paints, preview paging and spinner ticks use the band's lock,
//! serializing with [`super::report_turn_event`]. The reader releases the
//! keyboard lock before requesting any of these paints.
//!
//! ## The raw-mode platform split
//!
//! * **Windows**: crossterm's raw mode flips *input* console flags only
//!   (`ENABLE_PROCESSED_INPUT|LINE_INPUT|ECHO_INPUT`); there is no output
//!   side to raw, so the host's plain `\n` stdout writes are unaffected
//!   while the pump holds raw, the driver echo is off (the draft block *is*
//!   the input display), and Ctrl+C arrives as a *key* routed through
//!   [`BusyKeyboard::handle`] instead of the console CTRL_C event (raw
//!   suppresses it). This is the full live busy-typing UX: per key, painted.
//! * **Unix**: the pump does not run at all (`start` is gated on
//!   `cfg!(windows)` in `run_tui`). Neither console mode is safe for a
//!   second reader while the live band paints: `enable_raw_mode` is
//!   `cfmakeraw`, which clears `OPOST` and staircases every plain `\n` the
//!   *host* writes during the turn; and cooked mode's tty echo paints typed
//!   characters at a cursor position below the band that the band's
//!   `visible` row count never learns, so the next `report_turn_event`
//!   erase walks back over the wrong number of rows - the exact scrollback
//!   corruption [`LiveBand`]'s doc forbids. (With `publish_busy_draft`
//!   gated to non-painting on Unix the pump's *own* writes stay harmless,
//!   but the echoed input already breaks the band arithmetic on its own.)
//!   Legacy dodges this because *all* output flows through Ink's one raw
//!   writer; this port's host writes raw stdout inside the handler, so Unix
//!   needs a coordinated writer (or a termios half-raw: ECHO|ICANON off,
//!   OPOST on - which needs a libc/rustix dependency this crate does not
//!   have) before a busy pump can join. Ctrl+C on Unix keeps its existing
//!   SIGINT route, which already cancels the provider token; busy typing
//!   there keeps its pre-existing unreachability.
//!
//! ## Known gaps (reported, not papered over)
//!
//! * **Unix busy typing is still unreachable** (the platform split above).
//!   The P0 producer is fixed on Windows; Unix needs a coordinated writer or
//!   a half-raw termios dependency first. The idle-loop pop-queue wiring and
//!   the queue itself are platform-independent.
//! * The pump starts only for prompt turns. A slash turn's handler owns its
//!   own event-reading UX (pickers, confirmations) and crossterm serves one
//!   reader, so slash turns keep the pre-existing behaviour.
//! * With no spare display row the reader still captures the draft; it becomes
//!   visible again when the idle prompt takes over.
//! * A provider request that has parked in a blocking call between two
//!   `cancel.check()` boundaries only unwinds once it reaches the next one
//!   (`api.rs`'s transport workers poll the flag between reads; `reqwest`'s
//!   socket is never aborted mid-read - the same bound SIGINT already lives
//!   under).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEvent, KeyEventKind, MouseEvent};
#[cfg(windows)]
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

use super::{
    InputEvent, InteractiveState, MultiLineInput, cursor::MeasuredText, keybindings,
    live_review::Direction, map_key, multiline, prompt_editor,
};
use crate::command_queue::TurnQueue;

/// Maximum visual rows the busy draft asks for, including a status row.
/// The band trims the request to the rows its answer leaves free, so answer
/// + draft never scroll the last screen row.
pub(crate) const BUSY_DRAFT_MAX_ROWS: usize = 3;

/// The pump's poll cadence while waiting for a keystroke.
const PUMP_POLL: Duration = Duration::from_millis(50);

/// How long [`stop_and_join`] waits for the reader to leave the terminal.
/// Must exceed [`PUMP_POLL`] so a blocked poll always has time to notice the
/// stop flag.
const PUMP_JOIN: Duration = Duration::from_millis(400);

/// What a busy-turn keystroke resolved to, after the buffer/queue work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BusyKeyAction {
    /// Ordinary editing (or a dropped key): the draft block may have changed.
    Redraw,
    ModeChanged(crate::permissions::PermissionMode),
    PageStreamPreview(Direction),
    /// Enter committed the draft; it is already in the shared queue.
    Queued(String),
    /// Esc/Ctrl+C with a live task: abort it. The draft and the queue stay
    /// untouched (`useCancelRequest.ts:95-102`).
    Interrupt,
}

/// Which layer owns a busy-turn key, before any buffer work.
///
/// Two handlers share one keyboard during a turn - the prompt (this module)
/// and the global screen handlers (`app:toggleTranscript` etc., registered
/// unconditionally in legacy). Keeping the split in one pure function makes
/// the difference between the busy and idle meaning of the *same physical
/// key* explicit - Enter: nested turn vs. enqueue; Esc: clear-buffer vs.
/// cancel - and keeps keys the prompt must never eat from being silently
/// swallowed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BusyRoute {
    /// Not prompt editing: the busy pump must not consume it. The pump has
    /// no way to forward such a key to the parked main loop, so it is
    /// dropped for the duration of the turn - the route exists to make that
    /// loss explicit and testable.
    NonPrompt,
    /// The busy pump owns the key.
    Prompt(InputEvent),
}

/// The busy-turn key table. See [`BusyRoute`].
pub(crate) fn busy_key_route(event: InputEvent) -> BusyRoute {
    match event {
        // Global screen handlers register alongside the prompt in legacy
        // (`useGlobalKeybindings.tsx`, `useCancelRequest.ts:156-220`) - the
        // prompt never claims ctrl+O / ctrl+T / ctrl+L.
        InputEvent::ToggleTranscript
        | InputEvent::ToggleTodos
        | InputEvent::Redraw
        | InputEvent::ToggleTeammatePreview
        | InputEvent::ScrollToTop
        | InputEvent::ScrollToBottom
        | InputEvent::CopySelection
        | InputEvent::ModelPicker
        | InputEvent::FastMode
        | InputEvent::Picker(_)
        | InputEvent::ToggleShowAll
        | InputEvent::TranscriptFind
        | InputEvent::TranscriptFindNext
        | InputEvent::TranscriptFindPrevious
        | InputEvent::ExitTranscript => BusyRoute::NonPrompt,
        // Ctrl+D during a turn is an exit gesture the pump may not eat; the
        // double-press quit logic lives in the idle loop.
        InputEvent::Eof => BusyRoute::NonPrompt,
        _ => BusyRoute::Prompt(event),
    }
}

/// The busy draft buffer plus the turn's keyboard bookkeeping.
///
/// Pure state machine: [`BusyKeyboard::handle`] takes a mapped [`InputEvent`]
/// and answers from its own [`TurnQueue`] clone; the pump feeds real
/// keystrokes, tests feed recorded ones. No clock, no terminal, no I/O.
#[derive(Debug)]
pub(crate) struct BusyKeyboard {
    input: MultiLineInput,
    multiline: multiline::DraftMode,
    // Keep an explicitly edited draft literal at handoff, even after Esc.
    literal_draft: bool,
    pasted_draft: bool,
    pasted_contents: prompt_editor::PastedContents,
    user_bindings: Vec<keybindings::Binding>,
    status: Option<String>,
    live: Option<super::LiveControls>,
    /// Enter commits, in submission order. Replayed into the real history
    /// store at the fold (the pump's in-memory pushes would race the main
    /// loop's writer for `history.jsonl`).
    commits: Vec<String>,
    committed_pastes: Vec<prompt_editor::PastedContents>,
    queue: TurnQueue,
    /// Bumped by every visible change; the pump repaints the draft when it
    /// moves and parks the counter when the rows land on screen.
    version: u64,
    painted_version: u64,
    /// Esc/Ctrl+C fired at least once this turn.
    interrupted: bool,
    mouse_capture_active: bool,
    right_click_selection_cleanup: bool,
}

impl BusyKeyboard {
    pub fn new(queue: TurnQueue) -> Self {
        Self {
            input: MultiLineInput::new(),
            multiline: multiline::DraftMode::default(),
            literal_draft: false,
            pasted_draft: false,
            pasted_contents: prompt_editor::PastedContents::new(),
            user_bindings: Vec::new(),
            status: None,
            live: None,
            commits: Vec::new(),
            committed_pastes: Vec::new(),
            queue,
            version: 0,
            painted_version: 0,
            interrupted: false,
            mouse_capture_active: false,
            right_click_selection_cleanup: false,
        }
    }

    /// The following three accessors are the fold result's fields surfaced on
    /// the live keyboard for the lifecycle tests; production reads them off
    /// [`BusyFold`] from [`fold`], which is why they look unused outside
    /// `cfg(test)`.
    #[allow(dead_code)]
    pub fn input(&self) -> &MultiLineInput {
        &self.input
    }

    #[allow(dead_code)]
    pub fn commits(&self) -> &[String] {
        &self.commits
    }

    #[allow(dead_code)]
    pub fn interrupted(&self) -> bool {
        self.interrupted
    }

    /// Whether the draft block changed since the pump last painted it.
    pub fn draft_dirty(&self) -> bool {
        self.version != self.painted_version
    }

    fn draft_snapshot(&self) -> DraftSnapshot {
        DraftSnapshot {
            text: self.input.text(),
            caret: self.input.offset(),
            status: self.status.clone(),
            multiline: self.multiline.active(),
        }
    }

    fn seed_draft(
        &mut self,
        input: MultiLineInput,
        multiline: multiline::DraftMode,
        status: Option<String>,
        pasted_contents: prompt_editor::PastedContents,
    ) {
        self.literal_draft = multiline.active() || !input.is_empty();
        self.pasted_draft = !input.is_empty();
        self.input = input;
        self.multiline = multiline;
        self.status = status;
        self.pasted_contents = pasted_contents;
        self.bump();
    }

    fn map_key(&self, key: &KeyEvent) -> InputEvent {
        let mut mapped = map_key(key);
        let page = matches!(mapped, InputEvent::PageUp | InputEvent::PageDown);
        if page && !key.modifiers.is_empty() {
            mapped = InputEvent::Unhandled;
        }
        if !self.user_bindings.is_empty()
            && let Some(stroke) = keybindings::keystroke_from_event(key)
        {
            match keybindings::resolve_key(&stroke, &["Global", "Chat"], &self.user_bindings) {
                keybindings::ResolveResult::Match(action) if action == "chat:cycleMode" => {
                    mapped = InputEvent::CycleMode;
                }
                keybindings::ResolveResult::Match(action) if action == "chat:thinkingToggle" => {
                    mapped = InputEvent::ThinkingToggle;
                }
                keybindings::ResolveResult::Match(action) if action == "chat:toggleMultiline" => {
                    mapped = InputEvent::ToggleMultiline;
                }
                keybindings::ResolveResult::Match(_) | keybindings::ResolveResult::Unbound
                    if page
                        || matches!(
                            mapped,
                            InputEvent::ToggleMultiline
                                | InputEvent::CycleMode
                                | InputEvent::ThinkingToggle
                        ) =>
                {
                    return InputEvent::Unhandled;
                }
                _ => {}
            }
        }
        if mapped == InputEvent::CycleMode && key.kind != KeyEventKind::Press {
            return InputEvent::Unhandled;
        }
        self.multiline.map_key(key, mapped)
    }

    /// Map a wheel tick onto the reading key it stands for.
    ///
    /// The idle loop resolves `wheelup`/`wheeldown` through the `Scroll`
    /// context (`run_tui`'s `Event::Mouse` arm); the busy pump reads the same
    /// physical events but has no viewport to scroll, so a tick becomes the
    /// page it would otherwise reach: up is the older review page, down is the
    /// newer one. A user binding on `wheelup`/`wheeldown` in Global/Chat/Scroll
    /// still wins, exactly like the page keys below, so a remap is not eaten.
    fn map_wheel(&self, mouse: &MouseEvent) -> InputEvent {
        let Some(stroke) = keybindings::keystroke_from_mouse(mouse) else {
            return InputEvent::Unhandled;
        };
        let default = match mouse.kind {
            crossterm::event::MouseEventKind::ScrollUp => InputEvent::ScrollUp,
            crossterm::event::MouseEventKind::ScrollDown => InputEvent::ScrollDown,
            _ => return InputEvent::Unhandled,
        };
        if self.user_bindings.is_empty() {
            return default;
        }
        // A user binding is consulted with the same contexts the idle loop's
        // `Event::Mouse` arm mounts. A scroll action the user restated keeps
        // its direction; any other action or an explicit unbind means the
        // tick is not a review gesture, so the pump leaves it alone.
        match keybindings::resolve_key(&stroke, &["Scroll", "Global", "Chat"], &self.user_bindings)
        {
            keybindings::ResolveResult::None => default,
            keybindings::ResolveResult::Match(action) => match action.as_str() {
                "scroll:lineUp" | "scroll:pageUp" | "scroll:top" => InputEvent::ScrollUp,
                "scroll:lineDown" | "scroll:pageDown" | "scroll:bottom" => InputEvent::ScrollDown,
                _ => InputEvent::Unhandled,
            },
            keybindings::ResolveResult::Unbound => InputEvent::Unhandled,
        }
    }

    fn owned_mouse_event_with(
        &mut self,
        event: Event,
        mut policy: super::right_click::RightClickPolicy,
        read_text_once: impl FnOnce() -> Option<String>,
    ) -> Option<Event> {
        use super::right_click::{OwnedMousePaste, owned_right_click_paste};
        policy.capture_active &= self.mouse_capture_active;
        match owned_right_click_paste(&event, policy, read_text_once) {
            OwnedMousePaste::NotClaimed => Some(event),
            OwnedMousePaste::NoText => {
                self.right_click_selection_cleanup = true;
                None
            }
            OwnedMousePaste::Paste(paste) => {
                self.right_click_selection_cleanup = true;
                Some(paste)
            }
        }
    }

    fn pump_event_with_notice(
        &mut self,
        event: Event,
        task_live: bool,
        notice: Option<&str>,
    ) -> Option<BusyKeyAction> {
        let action = self.pump_event(event, task_live);
        if notice.is_some() {
            // Paste insertion clears status. Apply the broker's failed-read
            // notice afterwards so the draft paint and busy-to-idle fold keep it.
            super::apply_composer_notice(&mut self.status, notice);
            Some(self.bump())
        } else {
            action
        }
    }

    fn pump_event(&mut self, event: Event, task_live: bool) -> Option<BusyKeyAction> {
        let input = match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.map_key(&key)
            }
            Event::Paste(text) => InputEvent::Paste(text),
            Event::Resize(width, height) => {
                super::session_viewport::invalidate();
                InputEvent::Resize(width, height)
            }
            // Only wheel ticks carry an intent the band can serve. Motion,
            // presses and drags are the selection path's business, and the
            // pump has no viewport to hand them to, so they stay unread here
            // (the idle loop ignores them on the keybinding path too).
            Event::Mouse(mouse) => match mouse.kind {
                crossterm::event::MouseEventKind::ScrollUp
                | crossterm::event::MouseEventKind::ScrollDown => self.map_wheel(&mouse),
                _ => return None,
            },
            _ => return None,
        };
        Some(self.handle(input, task_live))
    }

    /// Apply one mapped input event while the turn is busy.
    ///
    /// `task_live` is the `abortSignal` answer of
    /// `useCancelRequest.ts:129-153`: Ctrl+C and ordinary-mode Esc abort a live
    /// task without touching the queue. In multiline mode Esc finishes editing.
    pub fn handle(&mut self, event: InputEvent, task_live: bool) -> BusyKeyAction {
        if super::composer_edits_draft(&event) {
            self.status = None;
        }
        if self.input.is_empty() {
            self.pasted_draft = false;
        }
        if matches!(&event, InputEvent::Paste(_)) {
            self.pasted_draft = true;
        }
        let event = if self.multiline.active()
            && matches!(
                event,
                InputEvent::PageUp
                    | InputEvent::PageDown
                    | InputEvent::ScrollUp
                    | InputEvent::ScrollDown
            ) {
            // The multiline draft is the focused editor: paging keys belong to
            // it (PgUp/PgDn are reserved for review only in ordinary mode), and
            // it must not page the stream out from under the text being typed.
            InputEvent::Unhandled
        } else {
            event
        };
        if event != InputEvent::ThinkingToggle && self.multiline.handle(&event, &mut self.input) {
            if event == InputEvent::Unhandled {
                return BusyKeyAction::Redraw;
            }
            self.literal_draft =
                self.multiline.active() || self.input.row_count() != 1 || !self.input.is_empty();
            if matches!(event, InputEvent::ToggleMultiline | InputEvent::Cancel) {
                self.status = None;
            }
            return self.bump();
        }
        if self.literal_draft
            && !self.multiline.active()
            && self.input.row_count() == 1
            && self.input.is_empty()
        {
            // The old literal was erased. A new ordinary draft can contain a control again.
            self.literal_draft = false;
        }
        match busy_key_route(event) {
            BusyRoute::NonPrompt => BusyKeyAction::Redraw,
            BusyRoute::Prompt(event) => match event {
                InputEvent::CycleMode => {
                    let Some(live) = self.live.as_ref() else {
                        return BusyKeyAction::Redraw;
                    };
                    let mode = live.cycle();
                    self.status = None;
                    self.bump();
                    BusyKeyAction::ModeChanged(mode)
                }
                InputEvent::ThinkingToggle => {
                    self.status = Some(self.live.as_ref().map_or_else(
                        || "Busy effort controls unavailable".into(),
                        |live| live.effort.toggle(),
                    ));
                    self.bump()
                }
                // Page/scroll keys page the live review instead of being a
                // no-op. While the turn streams the main viewport is parked,
                // so the band is the only transcript the reader can move;
                // legacy routes the same wheel/PgUp to the scroll handler.
                // `ScrollUp`/`ScrollDown` arrive here only from the wheel
                // (`map_wheel`) or a direct call; they share the page's
                // direction rather than pretending to move one line, because
                // the band paints whole pages.
                InputEvent::PageUp | InputEvent::ScrollUp => {
                    BusyKeyAction::PageStreamPreview(Direction::Older)
                }
                InputEvent::PageDown | InputEvent::ScrollDown => {
                    BusyKeyAction::PageStreamPreview(Direction::Newer)
                }
                InputEvent::Unhandled => BusyKeyAction::Redraw,
                InputEvent::Char(character) => {
                    self.input.insert_char(character);
                    self.status = None;
                    self.bump()
                }
                InputEvent::Paste(text) => {
                    self.input.insert_str(&super::clean_multiline_text(&text));
                    self.status = None;
                    self.bump()
                }
                InputEvent::Newline => {
                    self.input.newline();
                    self.bump()
                }
                InputEvent::Backspace => {
                    self.input.backspace();
                    self.bump()
                }
                InputEvent::Delete => {
                    self.input.delete();
                    self.bump()
                }
                InputEvent::Left => {
                    self.input.move_left();
                    self.bump()
                }
                InputEvent::Right => {
                    self.input.move_right();
                    self.bump()
                }
                InputEvent::Home => {
                    self.input.home();
                    self.bump()
                }
                InputEvent::End | InputEvent::CtrlE => {
                    self.input.end();
                    self.bump()
                }
                InputEvent::Up | InputEvent::Down => {
                    if event == InputEvent::Up {
                        self.input.move_up();
                    } else {
                        self.input.move_down();
                    }
                    self.bump()
                }
                InputEvent::WordLeft | InputEvent::WordRight => {
                    if event == InputEvent::WordLeft {
                        self.input.word_left();
                    } else {
                        self.input.word_right();
                    }
                    self.bump()
                }
                InputEvent::KillToStart | InputEvent::KillToEnd | InputEvent::KillWordBefore => {
                    match event {
                        InputEvent::KillToStart => self.input.kill_to_start(),
                        InputEvent::KillToEnd => self.input.kill_to_end(),
                        _ => self.input.kill_word_before(),
                    };
                    self.bump()
                }
                InputEvent::DeleteWordAfter => {
                    self.input.delete_word_after();
                    self.bump()
                }
                InputEvent::BackspaceToken => {
                    if self.input.delete_token_before().is_none() {
                        self.input.backspace();
                    }
                    self.bump()
                }
                InputEvent::Resize(width, _) => {
                    self.input
                        .set_columns(super::input_body_columns_for(width, true));
                    self.bump()
                }
                InputEvent::Tab | InputEvent::BackTab => self.bump(),
                InputEvent::ToggleHelp => {
                    // `map_key` routes `?` here, and the idle prompt decides
                    // "empty -> open help / text -> insert". The pump has no
                    // help panel, so while busy `?` always means the literal
                    // character - a human composing "what?" mid-turn gets
                    // their `?`.
                    self.input.insert_char('?');
                    self.status = None;
                    self.bump()
                }
                InputEvent::Submit => {
                    // `handlePromptSubmit.ts:314-351`: trim, enqueue
                    // `prompt`/`next`, clear the buffer. No nested turn is
                    // started - the commit belongs to the queue.
                    let raw = self.input.text();
                    let trimmed = raw.trim();
                    if trimmed.is_empty() || trimmed == "/" {
                        return self.bump();
                    }
                    if !self.literal_draft
                        && !raw.contains(['\n', '\r'])
                        && let Some(command) = crate::slash::parse(trimmed)
                        && command.name == "bypass"
                        && !command.is_mcp
                    {
                        self.input.clear();
                        let Some(live) = &self.live else {
                            self.status =
                                Some("Bypass requires a local interactive session.".into());
                            return self.bump();
                        };
                        let change = match command.arguments.trim() {
                            "on" => Some(true),
                            "off" => Some(false),
                            _ => None,
                        };
                        if !live.slash_enabled || (self.pasted_draft && change == Some(true)) {
                            self.status = Some(
                                "Bypass not changed. Type /bypass on in a local prompt to opt in."
                                    .into(),
                            );
                        } else if let Some(on) = change {
                            match live.set_bypass(on) {
                                Ok(mode) => {
                                    self.status = None;
                                    self.bump();
                                    return BusyKeyAction::ModeChanged(mode);
                                }
                                Err(error) => self.status = Some(error.to_string()),
                            }
                        } else {
                            self.status = Some(format!(
                                "Permission: {}. Usage: /bypass on | /bypass off",
                                live.mode().as_str()
                            ));
                        }
                        return self.bump();
                    }
                    if !self.literal_draft
                        && !raw.contains(['\n', '\r'])
                        && self.live.as_ref().is_none_or(|live| live.slash_enabled)
                        && let Some(command) = crate::slash::parse(trimmed)
                        && command.name == "effort"
                        && !command.is_mcp
                    {
                        self.status = Some(self.live.as_ref().map_or_else(
                            || "Busy effort controls unavailable".into(),
                            |live| live.effort.command(command.arguments),
                        ));
                        self.input.clear();
                        return self.bump();
                    }
                    let submitted =
                        prompt_editor::expand_pasted_text(trimmed, &self.pasted_contents);
                    let images =
                        prompt_editor::retained_image_pastes(trimmed, &self.pasted_contents);
                    // Bounded admission: the pump is the live producer while a
                    // turn runs, so it must not grow the shared queue without
                    // limit. On a rejection the draft stays in the editor (the
                    // pump does not clear it) and the footer says why.
                    match self.queue.try_enqueue_user_prompt_with_routing(
                        &submitted,
                        images,
                        crate::command_queue::MAX_PENDING_TURN_COMMANDS,
                        self.literal_draft,
                    ) {
                        crate::command_queue::PromptEnqueueOutcome::Enqueued(_) => {
                            self.input.clear();
                            self.literal_draft = false;
                            self.status = Some("queued for next turn".into());
                            self.commits.push(trimmed.to_owned());
                            self.committed_pastes
                                .push(std::mem::take(&mut self.pasted_contents));
                            self.bump();
                            BusyKeyAction::Queued(submitted)
                        }
                        crate::command_queue::PromptEnqueueOutcome::Duplicate => {
                            self.status = Some("already queued - prompt kept in the editor".into());
                            self.bump()
                        }
                        crate::command_queue::PromptEnqueueOutcome::Full => {
                            self.status = Some("queue full - prompt kept in the editor".into());
                            self.bump()
                        }
                        // Empty is rejected by the trim guard above, so this is
                        // unreachable; keep the key a no-op rather than panic.
                        crate::command_queue::PromptEnqueueOutcome::Empty => self.bump(),
                    }
                }
                InputEvent::Interrupt | InputEvent::Cancel => {
                    if task_live {
                        // `useCancelRequest.ts:95-102`: abort only the task;
                        // the draft and every queued entry survive.
                        self.interrupted = true;
                        self.status = Some("interrupting...".into());
                        self.bump();
                        return BusyKeyAction::Interrupt;
                    }
                    // Task already ended: `handleCancel` priority 2 (pop the
                    // queue into the prompt) is the idle loop's job.
                    self.bump()
                }
                _ => self.bump(),
            },
        }
    }

    /// The turn's fold result: the unsubmitted draft, the committed texts,
    /// the last status line, and whether the turn was interrupted.
    fn into_fold(self) -> BusyFold {
        BusyFold {
            draft: self.input.text(),
            caret: self.input.offset(),
            multiline: self.multiline,
            literal_draft: self.literal_draft,
            pasted_contents: self.pasted_contents,
            commits: self.commits,
            committed_pastes: self.committed_pastes,
            status: self.status,
            interrupted: self.interrupted,
            right_click_selection_cleanup: self.right_click_selection_cleanup,
        }
    }

    fn bump(&mut self) -> BusyKeyAction {
        self.version = self.version.wrapping_add(1);
        BusyKeyAction::Redraw
    }
}

struct DraftSnapshot {
    text: String,
    caret: usize,
    status: Option<String>,
    multiline: bool,
}

pub(super) fn next_turn_draft(
    width: u16,
    budget: usize,
) -> (Vec<String>, bool, Option<(u16, usize)>) {
    with_keyboard(|kb| {
        kb.status = None;
        let snapshot = kb.draft_snapshot();
        kb.painted_version = kb.version;
        let (rows, caret) = snapshot.layout_with_budget(width, budget);
        (rows, snapshot.multiline, caret)
    })
    .unwrap_or_default()
}

/// What a finished turn hands back to the main loop.
#[derive(Default)]
pub(crate) struct BusyFold {
    pub draft: String,
    caret: usize,
    multiline: multiline::DraftMode,
    literal_draft: bool,
    pasted_contents: prompt_editor::PastedContents,
    pub commits: Vec<String>,
    committed_pastes: Vec<prompt_editor::PastedContents>,
    pub status: Option<String>,
    pub interrupted: bool,
    right_click_selection_cleanup: bool,
}

// ---------------------------------------------------------------------------
// The turn-interrupt registration: how Esc/Ctrl+C aborts a running request
// ---------------------------------------------------------------------------

struct InterruptSlot {
    token: crate::api::CancellationToken,
}

fn interrupt_slot() -> &'static Mutex<Option<InterruptSlot>> {
    static SLOT: OnceLock<Mutex<Option<InterruptSlot>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Register the provider cancellation token of the turn about to run, so the
/// busy keyboard can abort it (`useCancelRequest.ts`'s `abortSignal.abort()`).
/// The stored clone shares the `Arc<AtomicBool>` the provider's transport
/// workers poll between reads (`crate::api::CancellationToken` and the
/// `check()`/`recv_timeout` loops in `api.rs`), so cancelling it stops
/// in-flight reads without a socket abort - the same effect SIGINT has today.
///
/// Nesting is stack-disciplined: a newer registration overwrites the slot and
/// stores the previous occupant, and its guard restores that on drop, so a
/// subagent turn finishing never strands the outer turn's cancellation.
///
/// `pub(crate)` for the `main.rs` host wiring: `ask_with_cancel` calls this for
/// every turn the busy keyboard owns (gated on [`busy_turn_active`], since the
/// slot's only consumer is the pump and `-p`/piped/headless routes have none).
/// The `#[allow(dead_code)]` that covered the delivered-but-unapplied window is
/// deliberately gone: if the call site is ever removed, the compiler should say
/// so instead of the attribute hiding an unwiring.
pub(crate) fn register_turn_interrupt(token: &crate::api::CancellationToken) -> TurnInterruptGuard {
    let previous = if let Ok(mut slot) = interrupt_slot().lock() {
        slot.replace(InterruptSlot {
            token: token.clone(),
        })
    } else {
        None
    };
    TurnInterruptGuard(previous)
}

/// Releases the turn's interrupt registration; see [`register_turn_interrupt`].
/// Cleared when the prompt function returns, so a finished turn can never be
/// cancelled twice and a `-p` run never sees a stale registration. Holds the
/// slot's previous occupant and restores it on drop (stack discipline).
pub(crate) struct TurnInterruptGuard(Option<InterruptSlot>);

impl Drop for TurnInterruptGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = interrupt_slot().lock() {
            *slot = self.0.take();
        }
    }
}

/// Whether a registered live turn can still be interrupted - the busy
/// handler's `task_live` gate. A token already flipped by Ctrl+C or a real
/// SIGINT reads as not-live: there is nothing left to cancel, and
/// `useCancelRequest.ts:129` requires `!abortSignal.aborted` to claim the key.
pub(crate) fn turn_is_live() -> bool {
    interrupt_slot()
        .lock()
        .map(|slot| {
            slot.as_ref()
                .map(|registered| !registered.token.is_cancelled())
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// Set when the *keyboard* (not a signal, not a dialog) cancelled the turn.
/// The `run_tui` submit arm takes this flag to turn the provider's
/// cancellation error back into a normal "return to the prompt" outcome -
/// legacy's cancel ends the task and keeps the REPL, it never exits the app.
static KEYBOARD_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Fire the registered turn's cancellation. Returns whether a live turn was
/// actually aborted (the draft and the queue are never touched here -
/// `useCancelRequest.ts` keeps both).
pub(crate) fn cancel_registered_turn() -> bool {
    let Ok(slot) = interrupt_slot().lock() else {
        return false;
    };
    let Some(registered) = slot.as_ref() else {
        return false;
    };
    if registered.token.is_cancelled() {
        return false;
    }
    // Publish the source before waking the host. Once it sees the cancelled
    // token it can return from ask and consume the marker immediately.
    KEYBOARD_CANCELLED.store(true, Ordering::SeqCst);
    registered.token.cancel();
    true
}

/// Take the keyboard-cancel flag (read + reset). True only if the *last*
/// cancellation of a live turn came from this module's Esc/Ctrl+C path, so a
/// SIGINT- or dialog-driven unwind is never mistaken for a busy-key cancel.
pub(crate) fn take_keyboard_cancel() -> bool {
    KEYBOARD_CANCELLED.swap(false, Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// The pump thread
// ---------------------------------------------------------------------------

fn keyboard_slot() -> &'static Mutex<Option<BusyKeyboard>> {
    static KEYBOARD: OnceLock<Mutex<Option<BusyKeyboard>>> = OnceLock::new();
    KEYBOARD.get_or_init(|| Mutex::new(None))
}

fn reader_slot() -> &'static Mutex<Option<JoinHandle<()>>> {
    static READER: OnceLock<Mutex<Option<JoinHandle<()>>>> = OnceLock::new();
    READER.get_or_init(|| Mutex::new(None))
}

/// Result of a bounded reader handoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandoffError {
    TimedOut,
}

impl std::fmt::Display for HandoffError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => formatter.write_str("busy keyboard reader did not stop in time"),
        }
    }
}

impl std::error::Error for HandoffError {}

static PUMP_RUNNING: AtomicBool = AtomicBool::new(false);
// A dialog's caller may translate the failure into a tool result or MCP
// Cancel. Keep it latched so run_tui still exits even if cleanup later joins.
static HANDOFF_FAILED: AtomicBool = AtomicBool::new(false);

pub(crate) fn check_handoff() -> Result<(), HandoffError> {
    if HANDOFF_FAILED.load(Ordering::SeqCst) {
        Err(HandoffError::TimedOut)
    } else {
        Ok(())
    }
}

/// Whether the busy pump owns the keyboard.
pub(crate) fn pump_is_running() -> bool {
    PUMP_RUNNING.load(Ordering::SeqCst)
}

/// Start the busy keyboard pump for the turn that just armed the live band.
///
/// `run_tui` starts this for prompt-bearing actions on Windows. Installs a fresh
/// [`BusyKeyboard`] sharing the host's [`TurnQueue`], then spawns the reader.
pub(crate) fn start(
    queue: TurnQueue,
    user_bindings: &[keybindings::Binding],
    live: Option<super::LiveControls>,
    seed: Option<(
        MultiLineInput,
        multiline::DraftMode,
        Option<String>,
        prompt_editor::PastedContents,
    )>,
    mouse_capture_active: bool,
) -> Result<(), HandoffError> {
    install_with_bindings(queue, user_bindings, live)?;
    with_keyboard(|keyboard| keyboard.mouse_capture_active = mouse_capture_active);
    if let Some((input, multiline, status, pasted_contents)) = seed {
        with_keyboard(|keyboard| keyboard.seed_draft(input, multiline, status, pasted_contents));
    }
    spawn_reader();
    check_handoff()
}




 

/// Stop and join any previous reader before replacing the turn's keyboard.
fn install_with_bindings(
    queue: TurnQueue,
    user_bindings: &[keybindings::Binding],
    live: Option<super::LiveControls>,
) -> Result<(), HandoffError> {
    stop_and_join()?;
    check_handoff()?;
    // A cancel that was never folded (a handler that returned early with `?`)
    // must not mislabel the next turn's outcome.
    KEYBOARD_CANCELLED.store(false, Ordering::SeqCst);
    if let Ok(mut slot) = keyboard_slot().lock() {
        let mut keyboard = BusyKeyboard::new(queue);
        keyboard.user_bindings = user_bindings.to_vec();
        keyboard.live = live;
        *slot = Some(keyboard);
    }
    Ok(())
}

/// Whether a busy keyboard is installed for the current turn (pump running
/// or paused by a dialog). `run_tui` uses this to decide whether to fold.
pub(crate) fn busy_turn_active() -> bool {
    keyboard_slot()
        .lock()
        .map(|slot| slot.is_some())
        .unwrap_or(false)
}

fn spawn_reader() {
    let mut slot = reader_slot().lock().unwrap_or_else(|err| err.into_inner());
    if slot.is_some() || check_handoff().is_err() {
        return;
    }
    #[cfg(windows)]
    if enable_raw_mode().is_err() {
        return;
    }
    PUMP_RUNNING.store(true, Ordering::SeqCst);
    match thread::Builder::new()
        .name("codeness-busy-keyboard".into())
        .spawn(pump_loop)
    {
        Ok(handle) => *slot = Some(handle),
        Err(_) => {
            PUMP_RUNNING.store(false, Ordering::SeqCst);
            #[cfg(windows)]
            let _ = disable_raw_mode();
        }
    }
}

/// Stop the pump (leaving the keyboard installed so a dialog can resume it).
fn stop_and_join() -> Result<(), HandoffError> {
    let mut slot = reader_slot().lock().unwrap_or_else(|err| err.into_inner());
    PUMP_RUNNING.store(false, Ordering::SeqCst);
    match join_reader(&mut slot, PUMP_JOIN) {
        Ok(false) => {}
        Ok(true) => {
            // Only a pump that had a handle owned raw mode. An idempotent
            // second fold must not take it away from the idle loop.
            #[cfg(windows)]
            let _ = disable_raw_mode();
        }
        Err(error) => {
            HANDOFF_FAILED.store(true, Ordering::SeqCst);
            return Err(error);
        }
    }
    // A successful join clears a previously latched failure: without this,
    // one transient timeout wedged every later turn ("reader did not stop")
    // for the rest of the process even after the pump stopped cleanly.
    HANDOFF_FAILED.store(false, Ordering::SeqCst);
    Ok(())
}

fn join_reader(slot: &mut Option<JoinHandle<()>>, timeout: Duration) -> Result<bool, HandoffError> {
    let Some(handle) = slot.as_ref() else {
        return Ok(false);
    };
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // Keep the handle in the slot; never detach a reader on timeout.
            return Err(HandoffError::TimedOut);
        }
        thread::sleep(remaining.min(Duration::from_millis(5)));
    }
    let _ = slot.take().unwrap().join();
    Ok(true)
}

/// Fold the pump result. Stops the reader, releases raw mode, and takes the
/// [`BusyKeyboard`] out so the main loop owns the draft again. Returns `None`
/// when no pump ran this turn, so the caller can fold unconditionally.
pub(crate) fn fold() -> Option<BusyFold> {
    if stop_and_join().is_err() {
        return None;
    }
    let keyboard = keyboard_slot()
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())?;
    // Draft rows still on screen are the band's to carry: the band slot is
    // released by the turn's guard before the viewport repaints, and stray
    // draft lines are ordinary scrollback of prompt text the human typed -
    // the same contract a committed tool row gets (`StreamBandGuard`'s doc).
    Some(keyboard.into_fold())
}

/// Resume the pump after a pause (the dialog closed, the turn continues).
/// No-op when the keyboard was already folded away (the turn ended while the
/// dialog was up) or the pump already runs.
fn resume_reader() {
    if pump_is_running() {
        return;
    }
    let installed = keyboard_slot()
        .lock()
        .map(|slot| slot.is_some())
        .unwrap_or(false);
    if installed {
        spawn_reader();
    }
}

/// RAII pause for the approval/trust dialog paths: stops the reader before
/// the dialog paints or reads, and resumes it when the dialog is done. While
/// the guard is alive the busy keyboard is frozen - the dialog owns the
/// terminal, and its own Esc/`n` is the abort path for the tool it guards.
pub(crate) struct DialogPause {
    _session_paint: super::SessionModalPaintGuard,
    resume_pending: &'static Mutex<bool>,
}

impl DialogPause {
    pub(crate) fn new() -> Result<Self, HandoffError> {
        static RESUME_PENDING: Mutex<bool> = Mutex::new(false);
        // Serialize acquisition with the final release/resume, so a new
        // dialog cannot acquire a lease between that release and pump start.
        let mut resume_pending = RESUME_PENDING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Take the paint lease first: a final pump tick racing the join must
        // not replace the modal's frame. A failed handoff releases this local
        // lease without allowing the dialog to take the keyboard.
        let session_paint = super::SessionModalPaintGuard::new();
        if HANDOFF_FAILED.load(Ordering::SeqCst) {
            return Err(HandoffError::TimedOut);
        }
        let was_running = pump_is_running();
        join_before_modal_with(was_running, &mut resume_pending, stop_and_join)?;
        // The next owner may read crossterm directly. Preserve any unresolved
        // synthetic run before that owner can consume its prefix; a later tail
        // must return to the composer as editable text, never an Enter submit.
        super::prepare_composer_handoff();
        Ok(Self {
            _session_paint: session_paint,
            resume_pending: &RESUME_PENDING,
        })
    }
}

impl Drop for DialogPause {
    fn drop(&mut self) {
        let mut resume_pending = self
            .resume_pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Fields drop after this method. Explicitly release the paint lease
        // before restarting the pump, and let only the last modal resume it.
        // Share the resume request so overlapping dialogs can close in either
        // order without losing the original reader's restart.
        let last_modal = self._session_paint.release();
        let resume = last_modal && std::mem::take(&mut *resume_pending);
        // A dialog can outlive the turn that opened it: the tool result and
        // the final assistant message may both land before `ask()` returns.
        // `fold()` has then already cleared the interrupt token, and
        // restarting the pump here would hand it the keyboard forever —
        // `/exit` and the double Ctrl-C would be swallowed as draft text.
        // Resume only while the turn is still live; otherwise the main loop
        // owns stdin again.
        if resume && turn_is_live() {
            resume_reader();
        }
    }
}

fn join_before_modal_with(
    was_running: bool,
    resume_pending: &mut bool,
    stop_and_join: impl FnOnce() -> Result<(), HandoffError>,
) -> Result<(), HandoffError> {
    stop_and_join()?;
    if was_running {
        *resume_pending = true;
    }
    Ok(())
}

/// The reader loop: own the terminal's events while the main thread is parked
/// in the host handler, route them through the pure [`BusyKeyboard`] state
/// machine, and dispatch preview paging and draft repaints after releasing
/// the keyboard lock. Both paint paths serialize with `report_turn_event`.
///
/// The poll timeout doubles as the busy frame's clock ([`super::publish_turn_tick`]).
/// This thread is the only thing in the program that runs on a timer while a turn
/// is in flight, and audit §7 #1's frame needs exactly that: the input loop's own
/// `Tick` - the only thing that advances the spinner - cannot fire because the
/// loop is parked in the handler, so a frame painted once would have shown the
/// same glyph for the whole turn. Painting through the band lock is what makes
/// this safe: a tick and an answer paint serialize and can never interleave an
/// erase-and-reprint pair.
fn pump_loop() {
    // RAII: PUMP_RUNNING must clear on EVERY exit path. The loop below has
    // early returns (vanished console, lost event ownership) that previously
    // left the flag set forever, so resume/spawn decisions believed a dead
    // pump was still running and never respawned a reader.
    struct PumpRunningGuard;
    impl Drop for PumpRunningGuard {
        fn drop(&mut self) {
            PUMP_RUNNING.store(false, Ordering::SeqCst);
        }
    }
    let _guard = PumpRunningGuard;
    pump_loop_inner()
}

fn pump_loop_inner() {
    #[cfg(windows)]
    let clipboard = crate::image_paste::Win32Clipboard::new();
    while PUMP_RUNNING.load(Ordering::SeqCst) {
        match super::poll_composer_event(PUMP_POLL) {
            Ok(true) => {}
            Ok(false) => {
                // Nothing to read is the idle tick: advance the busy frame if
                // its interval has come round, then re-check the stop flag.
                super::publish_turn_tick();
                continue;
            }
            // A vanished console ends this reader. Do not poll again merely to
            // diagnose an error: that could prefetch a later event at handoff.
            Err(_) => return,
        }
        let Ok(Some(ev)) = read_owned_busy_event_with(
            || reader_owns_next_event(
                PUMP_RUNNING.load(Ordering::SeqCst),
                super::SESSION_MODAL_PAINTS.load(Ordering::SeqCst),
            ),
            super::read_composer_event,
        ) else {
            return;
        };
        let notice = super::take_composer_notice();
        let live = turn_is_live();
        let handled = with_keyboard(|kb| {
            let policy = super::right_click::RightClickPolicy {
                native_windows: cfg!(windows),
                remote: super::right_click::remote_environment(),
                capture_active: true,
                mouse_disabled: super::env_truthy(std::env::var("CLAUDE_CODE_DISABLE_MOUSE").ok().as_deref()),
                clicks_disabled: super::is_mouse_clicks_disabled(),
                text_focused: true,
                application_focused: super::right_click::application_focus().active(),
                owner_active: PUMP_RUNNING.load(Ordering::SeqCst),
                modal_active: super::SESSION_MODAL_PAINTS.load(Ordering::SeqCst) != 0,
            };
            let Some(ev) = kb.owned_mouse_event_with(ev, policy, || {
                #[cfg(windows)]
                {
                    match clipboard.try_read_text() {
                        crate::image_paste::ClipboardTextRead::Text(text) => Some(text),
                        _ => None,
                    }
                }
                #[cfg(not(windows))]
                None
            }) else {
                return (None, None);
            };
            // Keep the same binding/multiline mapping as pump_event. Only
            // actual user input follows the tail: resize/focus and key-up
            // events must leave an older review page where the user put it.
            let input = match &ev {
                Event::Key(key)
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    Some(kb.map_key(key))
                }
                Event::Paste(text) => Some(InputEvent::Paste(text.clone())),
                Event::Mouse(mouse)
                    if matches!(
                        mouse.kind,
                        crossterm::event::MouseEventKind::ScrollUp
                            | crossterm::event::MouseEventKind::ScrollDown
                    ) =>
                {
                    Some(kb.map_wheel(mouse))
                }
                _ => None,
            };
            (kb.pump_event_with_notice(ev, live, notice), input)
        });
        if let Some((Some(action), input)) = handled {
            // The follow paint can acquire the band lock; release the busy
            // keyboard first. Paging keeps review active across repeated
            // PgUp/PgDn or wheel events instead of jumping to the tail first.
            if let Some(input) = input
                && !matches!(
                    input,
                    InputEvent::PageUp
                        | InputEvent::PageDown
                        | InputEvent::ScrollUp
                        | InputEvent::ScrollDown
                )
                && super::follow_session_input(&input).is_err()
            {
                return;
            }
            match action {
                BusyKeyAction::ModeChanged(mode) => super::publish_busy_mode(mode),
                BusyKeyAction::PageStreamPreview(direction) => {
                    super::page_stream_preview(direction)
                }
                BusyKeyAction::Interrupt => {
                    cancel_registered_turn();
                }
                BusyKeyAction::Queued(_) | BusyKeyAction::Redraw => {}
            }
            refresh_draft();
        }
    }
}

fn reader_owns_next_event(running: bool, modal_depth: usize) -> bool {
    running && modal_depth == 0
}

fn read_owned_busy_event_with(
    owner_active: impl FnOnce() -> bool,
    read_event: impl FnOnce() -> std::io::Result<Event>,
) -> std::io::Result<Option<Event>> {
    if owner_active() {
        read_event().map(Some)
    } else {
        Ok(None)
    }
}

fn with_keyboard<R>(f: impl FnOnce(&mut BusyKeyboard) -> R) -> Option<R> {
    let Ok(mut slot) = keyboard_slot().lock() else {
        return None;
    };
    slot.as_mut().map(f)
}

/// Repaint the draft block even when the state machine did not move: a tool
/// commit (`record_transcript`) erases the band *including* the draft, and
/// the pump would otherwise not notice until the next keystroke. Forces a
/// snapshot of the current rows and publishes them.
pub(crate) fn republish_draft() {
    if (!pump_is_running() && !busy_turn_active()) || !super::band_frame_live() {
        return;
    }
    super::publish_busy_draft(&|width, budget| {
        let snapshot = with_keyboard(|kb| {
            kb.painted_version = kb.version;
            kb.draft_snapshot()
        });
        snapshot.map_or_else(Default::default, |draft| {
            let (rows, caret) = draft.layout_with_budget(width, budget);
            (rows, draft.multiline, caret)
        })
    });
}

impl DraftSnapshot {
    


     

    


     

    fn layout_with_budget(&self, width: u16, budget: usize) -> (Vec<String>, Option<(u16, usize)>) {
        if width == 0
            || budget == 0
            || (self.text.is_empty() && self.status.is_none() && !self.multiline)
        {
            return (Vec::new(), None);
        }
        let max_rows = if self.multiline {
            budget.saturating_sub(2).max(1)
        } else {
            BUSY_DRAFT_MAX_ROWS.min(budget)
        };
        let mut cursor = None;
        let status = self
            .status
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| MeasuredText::without_normalization(s, usize::from(width.max(1))));
        let minimum_text_rows = if self.multiline { max_rows.min(2) } else { 1 };
        let hint_rows = usize::from(self.multiline && max_rows > minimum_text_rows);
        let status_rows = status.as_ref().map_or(0, |s| {
            s.line_count().min(max_rows - minimum_text_rows - hint_rows)
        });
        let mut rows = Vec::new();
        if hint_rows > 0 {
            rows.push(multiline::hint(usize::from(width)).to_owned());
        }
        if let Some(status) = status {
            for index in status.line_count() - status_rows..status.line_count() {
                rows.push(status.line_text(index).to_owned());
            }
        }
        // The busy draft uses the same marker as the idle composer
        // (`❯` + NBSP), so the input line does not change shape when a turn
        // starts or ends. `input_prefix` already encodes the narrow-terminal
        // case (no marker below five columns).
        let marker = super::input_prefix(width, true);
        let marker_width = super::band_width(marker);
        if self.text.is_empty() {
            cursor = Some((marker_width as u16, rows.len()));
            rows.push(marker.to_owned());
        } else {
            let caret = self.caret
                + 3 * self
                    .text
                    .chars()
                    .take(self.caret)
                    .filter(|&c| c == '\t')
                    .count();
            let measured = MeasuredText::without_normalization(
                &self.text.replace('\t', "    "),
                super::input_body_columns_for(width, true),
            );
            let text_rows = max_rows - hint_rows - status_rows;
            // The band can trim this window from the head again on a short screen.
            let (caret_row, caret_col) = measured.position(caret);
            let end = caret_row + 1;
            let continuation = " ".repeat(marker_width);
            for index in end.saturating_sub(text_rows)..end {
                let prefix: &str = if marker.is_empty() {
                    ""
                } else if index == 0 {
                    marker
                } else {
                    &continuation
                };
                if index == caret_row {
                    // `caret_col` is a display-cell offset, so the marker must
                    // be measured in cells too: `❯` + NBSP is two cells but
                    // five UTF-8 bytes.
                    let column = (super::band_width(prefix) + caret_col)
                        .min(usize::from(width.saturating_sub(1)));
                    cursor = Some((column as u16, rows.len()));
                }
                rows.push(format!("{prefix}{}", measured.line_text(index)));
            }
        }
        (rows, cursor)
    }
}

/// Repaint the draft block if the state machine moved since the last paint.
/// The row build runs inside [`super::publish_busy_draft`]'s band-lock scope,
/// so geometry and paint see the same frame.
fn refresh_draft() {
    if !with_keyboard(|kb| kb.draft_dirty()).unwrap_or(false) {
        return;
    }
    republish_draft();
}

/// Fold the pump result into the viewport owner: the unsubmitted draft goes
/// back into the live prompt (legacy keeps `PromptInput` mounted across the
/// busy period, so a half-typed note is not lost when the answer lands), the
/// committed texts join the history the way `submit()` records them, and the
/// last status line carries over so "queued for next turn" / "interrupting"
/// survives into the idle frame.
pub(crate) fn apply_fold(state: &mut InteractiveState, folded: BusyFold) {
    let BusyFold {
        draft,
        caret,
        multiline,
        literal_draft,
        pasted_contents,
        commits,
        committed_pastes,
        status,
        interrupted,
        right_click_selection_cleanup,
    } = folded;
    if right_click_selection_cleanup {
        state.finish_right_click_selection();
    }
    for (index, text) in commits.into_iter().enumerate() {
        // Parity with `InteractiveState::submit`'s history push, replayed
        // through the real store now that the main thread owns the writer.
        let pasted = committed_pastes.get(index).cloned().unwrap_or_default();
        if let Err(error) = state.history.push_with_pastes(&text, &pasted) {
            state.status = Some(format!("history not saved: {error:#}"));
        }
    }
    if let Some(status) = status {
        state.status = Some(status);
    }
    if interrupted && state.status.is_none() {
        state.status = Some("turn interrupted - queued prompts kept".into());
    }
    if state.multiline.active() || state.input.row_count() != 1 || !state.input.is_empty() {
        return;
    }
    if multiline.active() || !draft.is_empty() {
        state.input.set_text(&draft);
        state.input.set_offset(caret);
        state.multiline = multiline;
        state.pasted_contents = pasted_contents;
        state.advance_paste_id();
        if !literal_draft {
            state.maybe_truncate_input_to_placeholder();
        }
    }
}






















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
