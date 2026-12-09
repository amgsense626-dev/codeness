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

#[cfg(test)]
fn install(queue: TurnQueue) -> Result<(), HandoffError> {
    install_with_bindings(queue, &[], None)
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
    #[cfg(test)]
    fn rows(&self, width: u16) -> Vec<String> {
        self.layout(width).0
    }

    #[cfg(test)]
    fn layout(&self, width: u16) -> (Vec<String>, Option<(u16, usize)>) {
        self.layout_with_budget(width, BUSY_DRAFT_MAX_ROWS + 2 * usize::from(self.multiline))
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_queue::{PromptInputMode, QueuePriority};
    use crate::tty::{HistoryStore, InteractiveState};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    /// The pump's state lives in process-wide slots (the turn registration,
    /// the keyboard, the band), exactly like the real loop runs one
    /// interactive TUI per process. `cargo test` runs test fns on parallel
    /// threads, so the slot-touching tests below take this lock - the
    /// serialization the production code gets from running one loop per
    /// process, re-created for the test harness.
    static SLOT_LOCK: Mutex<()> = Mutex::new(());

    /// Lock the process-wide slots for one test. Poisoned-on-panic recovery:
    /// an assertion failure here already failed the test, and the slots hold
    /// no invariant the next test cannot reset (`install`/`fold` clear them).
    fn slots() -> std::sync::MutexGuard<'static, ()> {
        SLOT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn press(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(text: &str) -> Vec<Event> {
        text.chars().map(|c| press(KeyCode::Char(c))).collect()
    }

    fn queued_texts(queue: &TurnQueue) -> Vec<String> {
        queue
            .snapshot()
            .iter()
            .map(|cmd| cmd.value.extract_text())
            .collect()
    }

    fn keyboard() -> (BusyKeyboard, TurnQueue) {
        let queue = TurnQueue::new();
        (BusyKeyboard::new(queue.clone()), queue)
    }

    fn right_click_policy() -> super::super::right_click::RightClickPolicy {
        super::super::right_click::RightClickPolicy {native_windows:true,remote:false,capture_active:true,mouse_disabled:false,clicks_disabled:false,text_focused:true,application_focused:true,owner_active:true,modal_active:false}
    }

    fn right_click_event() -> Event {
        Event::Mouse(crossterm::event::MouseEvent {kind:crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),modifiers:KeyModifiers::empty(),column:7,row:2})
    }

    #[test]
    fn modal_join_barrier_waits_for_a_stopping_reader_before_consuming_its_next_event() {
        let source = std::sync::Arc::new(Mutex::new(std::collections::VecDeque::from([
            Event::FocusLost,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty())),
        ])));
        let old_source = std::sync::Arc::clone(&source);
        let (at_read, ready) = std::sync::mpsc::channel();
        let (release_read, released) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            let event = read_owned_busy_event_with(|| true, || {
                at_read.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(old_source.lock().unwrap().pop_front().unwrap())
            }).unwrap().unwrap();
            assert_eq!(event, Event::FocusLost);
        });
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let slot = std::sync::Arc::new(Mutex::new(Some(reader)));
        let fold_slot = std::sync::Arc::clone(&slot);
        let running = std::sync::Arc::new(AtomicBool::new(true));
        let fold_running = std::sync::Arc::clone(&running);
        let (fold_stopping, stopping) = std::sync::mpsc::channel();
        let fold = thread::spawn(move || {
            let mut reader = fold_slot.lock().unwrap();
            fold_running.store(false, Ordering::SeqCst);
            fold_stopping.send(()).unwrap();
            join_reader(&mut reader, Duration::from_secs(2))
        });
        stopping.recv_timeout(Duration::from_secs(2)).unwrap();
        let modal_slot = std::sync::Arc::clone(&slot);
        let modal_source = std::sync::Arc::clone(&source);
        let (joining, join_started) = std::sync::mpsc::channel();
        let (consumed, modal_event) = std::sync::mpsc::channel();
        let modal = thread::spawn(move || {
            let mut resume_pending = false;
            join_before_modal_with(running.load(Ordering::SeqCst), &mut resume_pending, || {
                joining.send(()).unwrap();
                let mut reader = modal_slot.lock().unwrap();
                join_reader(&mut reader, Duration::from_secs(2)).map(|_| ())
            }).unwrap();
            assert!(!resume_pending);
            consumed.send(modal_source.lock().unwrap().pop_front().unwrap()).unwrap();
        });
        join_started.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(modal_event.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
        assert_eq!(source.lock().unwrap().len(), 2);
        release_read.send(()).unwrap();
        assert_eq!(fold.join().unwrap(), Ok(true));
        assert_eq!(modal_event.recv_timeout(Duration::from_secs(2)).unwrap(), Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty())));
        modal.join().unwrap();
        assert!(slot.lock().unwrap().is_none());
        assert!(source.lock().unwrap().is_empty());
    }

    #[test]
    fn modal_join_barrier_preserves_resume_intent_and_refuses_failed_handoffs() {
        for was_running in [false, true] {
            for already_pending in [false, true] {
                let calls = std::cell::Cell::new(0);
                let mut pending = already_pending;
                assert_eq!(join_before_modal_with(was_running, &mut pending, || { calls.set(calls.get()+1); Ok(()) }), Ok(()));
                assert_eq!(calls.get(),1);
                assert_eq!(pending, already_pending || was_running);
                let mut pending = already_pending;
                assert_eq!(join_before_modal_with(was_running, &mut pending, || Err(HandoffError::TimedOut)), Err(HandoffError::TimedOut));
                assert_eq!(pending, already_pending);
            }
        }
    }

    #[test]
    fn busy_focus_loss_and_ssh_markers_decline_without_reading_or_queueing() {
        let (mut keyboard, queue) = keyboard();
        keyboard.mouse_capture_active = true;
        keyboard.input.set_text("kept busy draft");
        let focus = super::super::right_click::ApplicationFocus::new();
        focus.observe(&Event::FocusLost);
        let mut candidate = right_click_policy();
        candidate.application_focused = focus.active();
        assert_eq!(keyboard.owned_mouse_event_with(right_click_event(),candidate,||panic!("unfocused busy clipboard read")),Some(right_click_event()));
        for marker in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            let mut candidate = right_click_policy();
            candidate.remote = super::super::right_click::remote_environment_with(|name| (name == marker).then(|| std::ffi::OsString::from("remote")));
            assert_eq!(keyboard.owned_mouse_event_with(right_click_event(),candidate,||panic!("SSH busy clipboard read")),Some(right_click_event()));
        }
        assert_eq!(keyboard.input.text(),"kept busy draft");
        assert!(!keyboard.right_click_selection_cleanup);
        assert!(queue.is_empty());
        focus.observe(&Event::FocusGained);
        candidate.application_focused = focus.active();
        assert!(matches!(keyboard.owned_mouse_event_with(right_click_event(),candidate,||Some("editable".into())),Some(Event::Paste(_))));
    }

    #[test]
    fn busy_owned_right_click_is_editable_until_a_distinct_physical_enter_and_cleans_fold_selection() {
        let (mut keyboard, queue) = keyboard();
        keyboard.mouse_capture_active = true;
        let reads = std::cell::Cell::new(0);
        let event = keyboard.owned_mouse_event_with(right_click_event(),right_click_policy(),|| { reads.set(reads.get()+1);Some("甲\r\n乙\n".into()) }).unwrap();
        assert_eq!(reads.get(),1);
        keyboard.pump_event(event,true).unwrap();
        assert_eq!(keyboard.input.text(),"甲\n乙\n");
        assert!(queue.is_empty());
        keyboard.pump_event(press(KeyCode::Char('改')),true).unwrap();
        assert!(queue.is_empty());
        let expected = keyboard.input.text();
        keyboard.pump_event(press(KeyCode::Enter),true).unwrap();
        assert_eq!(queued_texts(&queue),[expected]);
        let mut state = fixture_state();
        state.selection.is_dragging = true;
        state.mouse_clicks.count = 2;
        apply_fold(&mut state,keyboard.into_fold());
        assert!(!state.selection.is_dragging);
        assert_eq!(state.mouse_clicks.count,0);
        assert_eq!(reads.get(),1);
    }

    #[test]
    fn busy_no_text_keeps_draft_and_never_enqueues() {
        for payload in [None,Some(String::new())] {
            let (mut keyboard, queue) = keyboard();
            keyboard.mouse_capture_active = true;
            keyboard.input.set_text("kept");
            keyboard.status = Some("kept status".into());
            assert!(keyboard.owned_mouse_event_with(right_click_event(),right_click_policy(),||payload).is_none());
            assert_eq!(keyboard.input.text(),"kept");
            assert_eq!(keyboard.status.as_deref(),Some("kept status"));
            assert!(keyboard.right_click_selection_cleanup);
            assert!(queue.is_empty());
        }
    }

    #[test]
    fn busy_stop_or_modal_after_read_cannot_read_or_cache_clipboard_for_the_next_owner() {
        let (mut keyboard, queue) = keyboard();
        keyboard.mouse_capture_active = true;
        for stopped in [false,true] {
            let mut policy = right_click_policy();
            policy.owner_active = !stopped;
            policy.modal_active = !stopped;
            let owned = right_click_event();
            assert_eq!(keyboard.owned_mouse_event_with(owned.clone(),policy,||panic!("handoff read clipboard")),Some(owned));
        }
        assert!(!keyboard.right_click_selection_cleanup);
        assert!(keyboard.input.is_empty());
        assert!(queue.is_empty());
        for (running,depth) in [(false,0),(false,1),(true,1),(true,2)] {
            assert!(!reader_owns_next_event(running,depth));
        }
        assert!(reader_owns_next_event(true,0));
    }

    #[test]
    fn busy_modal_lease_after_poll_leaves_prefetched_event_in_its_source() {
        let mut source = std::collections::VecDeque::from([right_click_event(),press(KeyCode::Enter)]);
        let original = source.clone();
        let observed = read_owned_busy_event_with(||reader_owns_next_event(true,1),||Ok(source.pop_front().unwrap())).unwrap();
        assert_eq!(observed,None);
        assert_eq!(source,original);
        let (mut keyboard,queue) = keyboard();
        keyboard.mouse_capture_active = true;
        let modal_depth = std::cell::Cell::new(0);
        let owned = read_owned_busy_event_with(||reader_owns_next_event(true,modal_depth.get()),|| {
            let event = source.pop_front().unwrap();
            modal_depth.set(1);
            Ok(event)
        }).unwrap().unwrap();
        let mut policy = right_click_policy();
        policy.modal_active = modal_depth.get() != 0;
        let event = keyboard.owned_mouse_event_with(owned,policy,||panic!("post-read modal lease must forbid clipboard read")).unwrap();
        assert!(keyboard.pump_event(event,true).is_none());
        assert_eq!(source.pop_front(),Some(press(KeyCode::Enter)));
        assert!(queue.is_empty());
    }

    #[test]
    fn busy_modal_waits_for_the_owned_clipboard_read_to_finish_before_input_handoff() {
        let (read_started, started) = std::sync::mpsc::channel();
        let (release_read, released) = std::sync::mpsc::channel();
        let (draft_sent, draft_received) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let (mut keyboard,queue) = keyboard();
            keyboard.mouse_capture_active = true;
            let mut source = std::collections::VecDeque::from([right_click_event(),press(KeyCode::Enter)]);
            let owned = read_owned_busy_event_with(||reader_owns_next_event(true,0),||Ok(source.pop_front().unwrap())).unwrap().unwrap();
            let event = keyboard.owned_mouse_event_with(owned,right_click_policy(),|| {
                read_started.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(2)).unwrap();
                Some("owned composer draft\n尾".into())
            }).unwrap();
            keyboard.pump_event(event,true).unwrap();
            assert!(queue.is_empty());
            assert_eq!(source.pop_front(),Some(press(KeyCode::Enter)));
            draft_sent.send(keyboard.input.text()).unwrap();
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut reader = Some(handle);
        assert_eq!(join_reader(&mut reader,Duration::ZERO),Err(HandoffError::TimedOut));
        assert!(reader.is_some());
        let modal_input: std::collections::VecDeque<Event> = std::collections::VecDeque::new();
        release_read.send(()).unwrap();
        assert_eq!(join_reader(&mut reader,Duration::from_secs(2)),Ok(true));
        assert_eq!(draft_received.recv_timeout(Duration::from_secs(2)).unwrap(),"owned composer draft\n尾");
        assert!(modal_input.is_empty());
    }

    #[test]
    fn clipboard_failure_notice_preserves_busy_draft_and_survives_the_idle_fold() {
        const NOTICE: &str = "Clipboard read failed; input kept in draft, not sent.";
        let (mut kb, queue) = keyboard();
        assert_eq!(
            kb.pump_event_with_notice(Event::Paste("abc\n".into()), true, Some(NOTICE)),
            Some(BusyKeyAction::Redraw)
        );
        assert_eq!(kb.input.text(), "abc\n");
        assert!(queued_texts(&queue).is_empty());
        assert_eq!(kb.status.as_deref(), Some(NOTICE));
        assert!(
            kb.draft_snapshot()
                .rows(80)
                .iter()
                .any(|row| row.contains(NOTICE))
        );
        let mut state = InteractiveState::with_history(
            super::super::HistoryStore::in_memory("clipboard-retry-busy", None),
            (80, 30),
        );
        apply_fold(&mut state, kb.into_fold());
        assert_eq!(state.input.text(), "abc\n");
        assert_eq!(state.status.as_deref(), Some(NOTICE));
        let now = Instant::now();
        assert_eq!(
            state.apply(InputEvent::Char('!'), now),
            super::super::InteractiveOutcome::Redraw
        );
        assert_eq!(
            state.apply(InputEvent::Submit, now),
            super::super::InteractiveOutcome::Submit("abc\n!".into())
        );
        assert!(queued_texts(&queue).is_empty());
    }

    #[test]
    fn busy_multiline_notice_keeps_two_text_rows_and_survives_navigation() {
        const NOTICE: &str = "Input kept in draft. Press Enter to send.";
        let (mut kb, queue) = keyboard();
        kb.handle(InputEvent::ToggleMultiline, true);
        kb.pump_event_with_notice(
            Event::Paste("alpha  甲?\nbeta  乙".into()),
            true,
            Some(NOTICE),
        );
        let (rows, caret) = kb.draft_snapshot().layout_with_budget(74, 12);
        assert_eq!(
            rows,
            [multiline::HINT, NOTICE, "❯\u{a0}alpha  甲?", "  beta  乙",]
        );
        assert_eq!(caret, Some((10, 3)));
        kb.handle(InputEvent::Submit, true);
        kb.handle(InputEvent::Paste("busy-tail\nidle-tail".into()), true);
        let (expanded, caret) = kb.draft_snapshot().layout_with_budget(74, 12);
        assert_eq!(
            expanded,
            [
                multiline::HINT,
                "❯\u{a0}alpha  甲?",
                "  beta  乙",
                "  busy-tail",
                "  idle-tail",
            ]
        );
        assert_eq!(caret, Some((11, 4)));
        kb.status = Some(NOTICE.into());
        for event in [
            InputEvent::Tick,
            InputEvent::Resize(74, 30),
            InputEvent::Left,
            InputEvent::Right,
        ] {
            kb.handle(event, true);
            assert_eq!(kb.status.as_deref(), Some(NOTICE));
        }
        assert!(queue.is_empty());
        kb.handle(InputEvent::Backspace, true);
        assert_eq!(kb.status, None);
        assert_eq!(kb.input.text(), "alpha  甲?\nbeta  乙\nbusy-tail\nidle-tai");
    }

    #[test]
    fn queued_host_turn_seed_and_fold_preserve_the_unsent_draft_caret_mode_and_notice() {
        const NOTICE: &str = "Input kept in draft. Press Enter to send.";
        let mut state = InteractiveState::with_history(
            HistoryStore::in_memory("queued-host-seed", None),
            (74, 30),
        );
        state.apply(InputEvent::ToggleMultiline, std::time::Instant::now());
        state.input.set_text("alpha  甲?\nbeta  乙");
        state.input.set_offset(2);
        state.status = Some(NOTICE.into());
        let (mut keyboard, queue) = keyboard();
        keyboard.seed_draft(
            state.input.clone(),
            state.multiline.clone(),
            state.status.clone(),
            state.pasted_contents.clone(),
        );
        state.input.clear();
        state.multiline = multiline::DraftMode::default();
        state.status = None;
        keyboard.handle(InputEvent::Left, true);
        assert_eq!(keyboard.status.as_deref(), Some(NOTICE));
        keyboard.handle(InputEvent::Char('!'), true);
        apply_fold(&mut state, keyboard.into_fold());
        assert_eq!(state.input.text(), "a!lpha  甲?\nbeta  乙");
        assert_eq!(state.input.offset(), 2);
        assert!(state.multiline.active());
        assert_eq!(state.status, None);
        assert!(queue.is_empty());
        assert_eq!(state.history.entries().len(), 0);
    }

    #[test]
    fn busy_literal_slash_remains_a_model_prompt_after_finishing_multiline_editing() {
        let (mut keyboard, queue) = keyboard();
        keyboard.handle(InputEvent::ToggleMultiline, true);
        keyboard.handle(InputEvent::Paste("/status".into()), true);
        keyboard.handle(InputEvent::Cancel, true);
        keyboard.handle(InputEvent::Submit, true);
        assert!(queue.take_host_command().is_none());
        let queued = queue.take_turn_end();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].command.value.extract_text(), "/status");
        assert_eq!(queued[0].command.skip_slash_commands, Some(true));
    }

    #[test]
    fn seeded_busy_text_and_image_chips_reach_the_queue_wire_and_history_once() {
        let mut state = fixture_state();
        let display = "inspect [Pasted text #1] [Image #2]";
        state.input.set_text(display);
        state.pasted_contents.insert(
            "1".into(),
            serde_json::json!({
                "id": 1, "type": "text", "content": "first\n第二😀"
            }),
        );
        let image = serde_json::json!({
            "id": 2, "type": "image", "content": "AAAA", "mediaType": "image/png",
            "filename": "seed.png", "dimensions": {"width": 2, "height": 3}
        });
        state.pasted_contents.insert("2".into(), image.clone());
        state.pasted_contents.insert(
            "3".into(),
            serde_json::json!({
                "id": 3, "type": "image", "content": "DELETED"
            }),
        );
        let original = state.pasted_contents.clone();
        let (mut keyboard, queue) = keyboard();
        keyboard.seed_draft(
            state.input.clone(),
            state.multiline.clone(),
            None,
            original.clone(),
        );
        state.input.clear();
        state.pasted_contents.clear();
        assert_eq!(
            keyboard.handle(InputEvent::Submit, true),
            BusyKeyAction::Queued("inspect first\n第二😀 [Image #2]".into())
        );
        let commands = queue.snapshot();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].pasted_contents, vec![image]);
        assert_eq!(commands[0].skip_slash_commands, Some(true));
        let blocks = crate::attachments::queued_command_blocks(&commands);
        assert!(blocks.iter().any(|block| matches!(block, crate::api::ContentBlock::Image(url) if url == "data:image/png;base64,AAAA")));
        assert!(!format!("{blocks:?}").contains("DELETED"));
        apply_fold(&mut state, keyboard.into_fold());
        assert!(state.input.is_empty());
        assert!(state.pasted_contents.is_empty());
        assert_eq!(state.history.entries().len(), 1);
        assert_eq!(state.history.entries()[0].display, display);
        assert_eq!(state.history.entries()[0].pasted_contents, original);
    }

    #[test]
    fn seeded_busy_rejected_and_unsent_drafts_keep_paste_maps_and_caret() {
        for reject in [false, true] {
            let mut state = fixture_state();
            state.input.set_text("[Pasted text #8] [Image #9]");
            state.input.set_offset(3);
            state.pasted_contents.insert(
                "8".into(),
                serde_json::json!({
                    "id": 8, "type": "text", "content": "unsubmitted source"
                }),
            );
            state.pasted_contents.insert(
                "9".into(),
                serde_json::json!({
                    "id": 9, "type": "image", "content": "BBBB", "sourcePath": "seed.png"
                }),
            );
            let original = state.input_snapshot();
            let (mut keyboard, queue) = keyboard();
            keyboard.seed_draft(
                state.input.clone(),
                state.multiline.clone(),
                None,
                state.pasted_contents.clone(),
            );
            state.input.clear();
            state.pasted_contents.clear();
            if reject {
                for index in 0..crate::command_queue::MAX_PENDING_TURN_COMMANDS {
                    queue.enqueue_user_prompt(&format!("pending-{index}"));
                }
                assert_eq!(
                    keyboard.handle(InputEvent::Submit, true),
                    BusyKeyAction::Redraw
                );
                assert!(
                    keyboard
                        .status
                        .as_deref()
                        .unwrap()
                        .starts_with("queue full")
                );
            }
            apply_fold(&mut state, keyboard.into_fold());
            assert_eq!(state.input_snapshot(), original);
            assert_eq!(state.next_paste_id, 10);
            assert!(state.history.entries().is_empty());
        }
    }

    proptest::proptest! {
        #[test]
        fn busy_multiline_notice_frame_respects_narrow_and_short_terminal_geometry(
            width in 1u16..=80,
            height in 0usize..=12,
            first in proptest::sample::select(vec!["alpha 甲?", "a", "甲", "e\u{301}", "😀"]),
            second in proptest::sample::select(vec!["beta 乙", "b", "乙", "e\u{301}", "😀"]),
        ) {
            let (mut kb, queue) = keyboard();
            kb.handle(InputEvent::ToggleMultiline, true);
            let text = format!("{first}\n{second}");
            kb.pump_event_with_notice(
                Event::Paste(text.clone()),
                true,
                Some("Input kept in draft. Press Enter to send."),
            );
            let (rows, caret) = kb.draft_snapshot().layout_with_budget(width, height.saturating_sub(1));
            let mut band = super::super::LiveBand::with_rows(width, height.saturating_sub(1));
            band.set_editor(&mut Vec::new(), rows, true, caret).unwrap();
            let painted = band.block_parts();
            proptest::prop_assert!(painted.rows.len() <= height.saturating_sub(1));
            proptest::prop_assert!(painted.rows.iter().all(|row| row.width() <= usize::from(width)));
            if height > 1 {
                let (column, row) = painted.caret.expect("the draft tail keeps its caret");
                proptest::prop_assert!(column < width);
                proptest::prop_assert!(row < painted.rows.len());
            } else {
                proptest::prop_assert!(painted.rows.is_empty());
                proptest::prop_assert!(painted.caret.is_none());
            }
            proptest::prop_assert_eq!(kb.input.text(), text);
            proptest::prop_assert!(queue.is_empty());
        }
    }

    #[test]
    fn clipboard_failure_notice_still_allows_a_distinct_busy_enter_to_queue_once() {
        let (mut kb, queue) = keyboard();
        kb.pump_event_with_notice(
            Event::Paste("abc\n".into()),
            true,
            Some("Clipboard read failed; input kept in draft, not sent."),
        );
        kb.pump_event(press(KeyCode::Char('!')), true);
        assert!(queued_texts(&queue).is_empty());
        assert_eq!(
            kb.pump_event(press(KeyCode::Enter), true),
            Some(BusyKeyAction::Queued("abc\n!".into()))
        );
        assert_eq!(queued_texts(&queue), ["abc\n!"]);
    }

    /// A drive over recorded events - the same seam
    /// `approval_dialog::drive` uses, no thread and no terminal.
    fn drive(kb: &mut BusyKeyboard, events: Vec<Event>, task_live: bool) -> Vec<BusyKeyAction> {
        events
            .into_iter()
            .filter_map(|event| kb.pump_event(event, task_live))
            .collect()
    }

    // -----------------------------------------------------------------
    // The producer: typing while busy, Enter enqueues
    // -----------------------------------------------------------------

    fn key_record(code: KeyCode, kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind))
    }

    #[test]
    fn busy_multiline_coalesces_windows_enters_and_esc_keeps_the_draft() {
        let (mut kb, queue) = keyboard();
        let toggle = KeyCode::F(6);
        let ctrl_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
        drive(&mut kb, vec![press(toggle)], true);
        assert_eq!(
            kb.draft_snapshot().rows(80),
            [multiline::HINT, "\u{276f}\u{a0}"]
        );
        assert!(kb.draft_snapshot().rows(12)[0].contains("Esc"));
        let events = vec![
            key_record(toggle, KeyEventKind::Repeat),
            key_record(toggle, KeyEventKind::Release),
            press(KeyCode::Char('甲')),
            press(KeyCode::Enter),
            Event::Key(ctrl_enter),
            press(KeyCode::Enter),
            Event::Key(ctrl_enter),
            press(KeyCode::Char('?')),
        ];
        drive(&mut kb, events, true);
        assert!(kb.multiline.active());
        assert_eq!(kb.input.text(), "甲\n\n?");
        assert_eq!(kb.draft_snapshot().rows(80).len(), BUSY_DRAFT_MAX_ROWS);
        assert!(queue.is_empty());
        assert_eq!(
            kb.pump_event(press(KeyCode::Esc), true),
            Some(BusyKeyAction::Redraw)
        );
        assert!(!kb.multiline.active());
        assert!(!kb.interrupted());
        assert_eq!(kb.input.text(), "甲\n\n?");
        assert!(
            !kb.draft_snapshot()
                .rows(80)
                .iter()
                .any(|row| row == multiline::HINT)
        );
        drive(&mut kb, vec![press(KeyCode::Enter)], true);
        assert_eq!(queued_texts(&queue), ["甲\n\n?"]);
    }

    #[cfg(windows)]
    #[test]
    fn native_multiline_paste_waits_for_a_distinct_enter_in_the_busy_composer() {
        for text in [
            "first\r\nsecond",
            "first\rsecond",
            "first\r\nsecond\r\n",
            "甲👩‍💻\r\n尾\r\n",
            "one\n\ntwo\n",
        ] {
            for collapse_crlf in [false, true] {
                let (mut keyboard, queue) = keyboard();
                let mut events =
                    super::super::native_clipboard_paste::fixture_events(text, collapse_crlf)
                        .into_iter();
                keyboard.pump_event(events.next().unwrap(), true);
                assert!(
                    queue.is_empty(),
                    "clipboard newlines must not queue a prompt"
                );
                assert!(keyboard.commits().is_empty());
                assert_eq!(
                    keyboard.input().text(),
                    super::super::clean_multiline_text(text)
                );
                assert!(matches!(
                    keyboard.pump_event(events.next().unwrap(), true),
                    Some(BusyKeyAction::Queued(_))
                ));
                assert_eq!(
                    queued_texts(&queue),
                    [super::super::clean_multiline_text(text).trim().to_owned()]
                );
            }
        }
    }

    #[test]
    fn busy_multiline_only_binds_the_winning_toggle_and_respects_f6_overrides() {
        let binding = |context: &str, key: &str, action: Option<&str>| keybindings::Binding {
            context: Some(context.to_owned()),
            chord: keybindings::parse_chord(key),
            action: action.map(str::to_owned),
        };
        let (mut kb, queue) = keyboard();
        let toggle = Some("chat:toggleMultiline");
        kb.user_bindings = vec![
            binding("Chat", "f6", None),
            binding("Chat", "?", toggle),
            binding("Transcript", "f7", toggle),
            binding("Chat", "x", Some("chat:submit")),
        ];
        let keys = [KeyCode::F(6), KeyCode::F(7), KeyCode::Char('x')];
        drive(&mut kb, keys.map(press).to_vec(), true);
        assert!(!kb.multiline.active());
        assert_eq!(kb.input.text(), "x");
        assert!(queue.is_empty());
        let rebound = KeyCode::Char('?');
        drive(
            &mut kb,
            vec![
                press(rebound),
                key_record(rebound, KeyEventKind::Repeat),
                key_record(rebound, KeyEventKind::Release),
            ],
            true,
        );
        assert!(kb.multiline.active());
        assert_eq!(kb.input.text(), "x");
        drive(&mut kb, vec![press(rebound)], true);
        assert!(!kb.multiline.active());
        for action in [None, Some("unknown:action"), Some("chat:stash")] {
            kb.user_bindings = vec![
                binding("Chat", "f6", toggle),
                binding("Global", "f6", action),
            ];
            drive(&mut kb, vec![press(KeyCode::F(6))], true);
            assert!(!kb.multiline.active(), "F6 override: {action:?}");
        }
    }

    #[test]
    fn busy_page_records_review_without_editing_or_queuing() {
        let (mut kb, queue) = keyboard();
        drive(&mut kb, typed("ab"), true);
        kb.pump_event(press(KeyCode::Left), true);
        kb.status = Some("keep".into());
        let version = kb.version;
        for (key, direction) in [
            (KeyCode::PageUp, Direction::Older),
            (KeyCode::PageDown, Direction::Newer),
        ] {
            for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
                assert_eq!(
                    kb.pump_event(key_record(key, kind), true),
                    Some(BusyKeyAction::PageStreamPreview(direction))
                );
                for mods in [
                    KeyModifiers::SHIFT,
                    KeyModifiers::CONTROL,
                    KeyModifiers::ALT,
                    KeyModifiers::SUPER,
                ] {
                    let ev = Event::Key(KeyEvent::new_with_kind(key, mods, kind));
                    assert_eq!(kb.pump_event(ev, true), Some(BusyKeyAction::Redraw));
                }
            }
            assert_eq!(
                kb.pump_event(key_record(key, KeyEventKind::Release), true),
                None
            );
        }
        assert_eq!(kb.version, version);
        assert_eq!(kb.input.offset(), 1);
        assert_eq!(kb.input.text(), "ab");
        assert_eq!(kb.status.as_deref(), Some("keep"));
        assert!(queue.is_empty() && kb.commits.is_empty() && !kb.interrupted());
        kb.pump_event(press(KeyCode::Char('x')), true);
        assert_eq!(
            kb.pump_event(press(KeyCode::Enter), true),
            Some(BusyKeyAction::Queued("axb".into()))
        );
        let interrupt = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            kb.pump_event(interrupt, true),
            Some(BusyKeyAction::Interrupt)
        );
        assert_eq!(queued_texts(&queue), ["axb"]);
    }

    /// PgUp during a streaming turn must page the live review, not fall into
    /// the `Redraw` no-op the busy pump used to return. This is the behaviour
    /// that lets a reader scroll an answer while it is still arriving.
    #[test]
    fn busy_page_and_wheel_reach_the_stream_preview_instead_of_a_noop_redraw() {
        let (mut kb, _queue) = keyboard();
        // A page with an ordinary (empty) draft: the review keys are the
        // reader's, so the press is a preview action.
        assert_eq!(
            kb.pump_event(press(KeyCode::PageUp), true),
            Some(BusyKeyAction::PageStreamPreview(Direction::Older)),
            "PgUp during a live turn must page, not no-op"
        );
        assert_eq!(
            kb.pump_event(press(KeyCode::PageDown), true),
            Some(BusyKeyAction::PageStreamPreview(Direction::Newer))
        );

        // Wheel ticks map to the same preview pages. The idle loop resolves
        // `wheelup` through the `Scroll` context; the busy pump has no
        // viewport, so the tick becomes the page the review machinery takes.
        let wheel = |kind| {
            Event::Mouse(crossterm::event::MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
        };
        assert_eq!(
            kb.pump_event(wheel(crossterm::event::MouseEventKind::ScrollUp), true),
            Some(BusyKeyAction::PageStreamPreview(Direction::Older))
        );
        assert_eq!(
            kb.pump_event(wheel(crossterm::event::MouseEventKind::ScrollDown), true),
            Some(BusyKeyAction::PageStreamPreview(Direction::Newer))
        );

        // A non-wheel mouse event is not an input the pump should answer.
        assert_eq!(
            kb.pump_event(wheel(crossterm::event::MouseEventKind::Moved), true),
            None
        );

        // The draft is untouched by any of the above: paging is not editing.
        assert!(kb.input().is_empty());
        assert_eq!(kb.version, 0);
    }

    /// A user binding on the wheel keys still wins, matching the page keys'
    /// override rule: the review must not swallow a keystroke the user moved.
    #[test]
    fn busy_wheel_respects_a_user_binding() {
        let binding = |context: &str, key: &str, action: Option<&str>| keybindings::Binding {
            context: Some(context.into()),
            chord: keybindings::parse_chord(key),
            action: action.map(str::to_owned),
        };
        let (mut kb, _queue) = keyboard();
        kb.user_bindings = vec![binding("Scroll", "wheelup", Some("chat:stash"))];
        let up = Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(kb.pump_event(up, true), Some(BusyKeyAction::Redraw));
    }

    #[test]
    fn busy_page_respects_overrides_and_the_focused_multiline_editor() {
        let (mut kb, queue) = keyboard();
        let binding = |context: &str, action: Option<&str>| keybindings::Binding {
            context: Some(context.into()),
            chord: keybindings::parse_chord("pageup"),
            action: action.map(str::to_owned),
        };
        for context in ["Chat", "Global"] {
            for action in [None, Some("chat:stash"), Some("unknown:action")] {
                kb.user_bindings = vec![binding(context, action)];
                assert_eq!(
                    kb.pump_event(press(KeyCode::PageUp), true),
                    Some(BusyKeyAction::Redraw)
                );
                assert_eq!(kb.version, 0);
            }
        }
        kb.user_bindings = vec![binding("Transcript", None)];
        assert_eq!(
            kb.pump_event(press(KeyCode::PageUp), true),
            Some(BusyKeyAction::PageStreamPreview(Direction::Older))
        );
        kb.user_bindings
            .push(binding("Chat", Some("chat:toggleMultiline")));
        kb.pump_event(press(KeyCode::PageUp), true);
        assert!(kb.multiline.active());
        kb.user_bindings.clear();
        drive(
            &mut kb,
            vec![press(KeyCode::Char('x')), press(KeyCode::Enter)],
            true,
        );
        let version = kb.version;
        for key in [KeyCode::PageUp, KeyCode::PageDown] {
            assert_eq!(kb.pump_event(press(key), true), Some(BusyKeyAction::Redraw));
        }
        // Wheel paging is likewise the focused editor's, not the review's: it
        // must not scroll the stream out from under the multiline draft.
        for kind in [
            crossterm::event::MouseEventKind::ScrollUp,
            crossterm::event::MouseEventKind::ScrollDown,
        ] {
            let wheel = Event::Mouse(crossterm::event::MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            });
            assert_eq!(kb.pump_event(wheel, true), Some(BusyKeyAction::Redraw));
        }
        assert_eq!(kb.version, version);
        kb.pump_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            true,
        );
        assert_eq!(kb.input.text(), "x\n");
        assert!(kb.multiline.active() && queue.is_empty());
        assert_eq!(
            kb.pump_event(press(KeyCode::Esc), true),
            Some(BusyKeyAction::Redraw)
        );
        assert!(!kb.multiline.active() && !kb.interrupted());
        assert_eq!(
            kb.pump_event(press(KeyCode::PageUp), true),
            Some(BusyKeyAction::PageStreamPreview(Direction::Older))
        );
        assert_eq!(
            kb.pump_event(press(KeyCode::Esc), true),
            Some(BusyKeyAction::Interrupt)
        );
    }

    #[test]
    fn busy_effort_is_a_control_not_a_queued_prompt() {
        let (mut kb, queue) = keyboard();
        let live = super::super::LiveControls::new(
            crate::permissions::PermissionMode::Default,
            false,
            true,
        );
        kb.live = Some(live.clone());
        for arg in [
            "high",
            "low",
            "medium",
            "max",
            "none",
            "auto",
            "status",
            "bad argument",
        ] {
            drive(&mut kb, typed(&format!("/effort {arg}")), true);
            assert_eq!(
                kb.pump_event(press(KeyCode::Enter), true),
                Some(BusyKeyAction::Redraw)
            );
            assert!(kb.input().is_empty());
            assert!(kb.status.as_deref().unwrap().contains("next request"));
        }
        let mut saved = Vec::new();
        live.effort
            .commit(|level| {
                saved.push(level.map(str::to_owned));
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(
            saved.iter().map(Option::as_deref).collect::<Vec<_>>(),
            [
                Some("high"),
                Some("low"),
                Some("medium"),
                Some("max"),
                Some("none"),
                None
            ]
        );
        assert!(queue.is_empty() && kb.commits().is_empty() && !kb.interrupted());

        drive(&mut kb, typed("keep draft"), true);
        kb.pump_event(press(KeyCode::Left), true);
        let caret = kb.input().offset();
        let alt_t = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT);
        kb.pump_event(Event::Key(alt_t), true);
        assert!(
            kb.status
                .as_deref()
                .unwrap()
                .contains("thinking switch off")
        );
        assert_eq!(kb.input().text(), "keep draft");
        assert_eq!(kb.input().offset(), caret);
        assert!(queue.is_empty() && kb.commits().is_empty() && !kb.interrupted());
    }

    #[test]
    fn busy_effort_preserves_f6_literals_multiline_and_lookalikes() {
        let (mut kb, queue) = keyboard();
        drive(
            &mut kb,
            vec![
                press(KeyCode::F(6)),
                Event::Paste("/effort high".into()),
                press(KeyCode::Esc),
                press(KeyCode::Enter),
            ],
            true,
        );
        for raw in [
            "/effort high\ncontext",
            "/effort medium\n",
            "//effort auto",
            "/effortful low",
        ] {
            drive(
                &mut kb,
                vec![Event::Paste(raw.into()), press(KeyCode::Enter)],
                true,
            );
        }
        assert_eq!(
            queued_texts(&queue),
            [
                "/effort high",
                "/effort high\ncontext",
                "/effort medium",
                "//effort auto",
                "/effortful low"
            ]
        );
        let before = kb.commits().len();
        // Erasing the previous literal starts a new ordinary draft. Even a host
        // without live controls must never submit that control as model input.
        drive(
            &mut kb,
            vec![
                press(KeyCode::F(6)),
                press(KeyCode::Char('x')),
                press(KeyCode::Esc),
                press(KeyCode::Backspace),
                Event::Paste("/effort high".into()),
                press(KeyCode::Enter),
            ],
            true,
        );
        assert_eq!(kb.commits().len(), before);
        assert!(kb.status.as_deref().unwrap().contains("unavailable"));
    }

    #[test]
    fn ordinary_busy_key_records_can_queue_two_prompts_back_to_back() {
        let (mut kb, queue) = keyboard();
        let keys = [
            KeyCode::Char('a'),
            KeyCode::Enter,
            KeyCode::Char('b'),
            KeyCode::Enter,
        ];
        let actions = drive(&mut kb, keys.map(press).to_vec(), true);
        assert_eq!(actions[1], BusyKeyAction::Queued("a".into()));
        assert_eq!(actions[3], BusyKeyAction::Queued("b".into()));
        assert_eq!(queued_texts(&queue), ["a", "b"]);
    }

    #[test]
    fn characters_edit_the_draft_and_enter_enqueues_a_next_priority_prompt() {
        let (mut kb, queue) = keyboard();
        for c in "hello".chars() {
            assert_eq!(kb.handle(InputEvent::Char(c), true), BusyKeyAction::Redraw);
        }
        assert_eq!(kb.input().text(), "hello");
        assert!(queue.is_empty(), "no commit before Enter");
        assert_eq!(
            kb.handle(InputEvent::Submit, true),
            BusyKeyAction::Queued("hello".into())
        );
        // handlePromptSubmit.ts:314-344 -> messageQueueManager.ts:128-135:
        // enqueue({value, mode:'prompt'}) with the default priority `next`.
        assert_eq!(queued_texts(&queue), vec!["hello"]);
        let snapshot = queue.snapshot();
        assert_eq!(snapshot[0].mode, PromptInputMode::Prompt);
        assert_eq!(snapshot[0].effective_priority(), QueuePriority::Next);
        // :346-350: the buffer clears after enqueue.
        assert!(kb.input().is_empty());
        assert_eq!(kb.status.as_deref(), Some("queued for next turn"));
        assert!(kb.draft_dirty(), "the paint must follow the commit");
    }

    #[test]
    fn empty_and_bare_slash_submits_are_swallowed_like_the_idle_path() {
        let (mut kb, queue) = keyboard();
        kb.handle(InputEvent::Char(' '), true);
        assert_eq!(
            kb.handle(InputEvent::Submit, true),
            BusyKeyAction::Redraw,
            "whitespace-only input never enqueues (submit()'s trim guard)"
        );
        assert!(queue.is_empty());
        kb.handle(InputEvent::Char('/'), true);
        assert_eq!(
            kb.handle(InputEvent::Submit, true),
            BusyKeyAction::Redraw,
            "a bare `/` keeps the command list alive instead of submitting"
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn caret_and_erase_edits_survive_until_the_commit() {
        let (mut kb, queue) = keyboard();
        for c in "first second".chars() {
            kb.handle(InputEvent::Char(c), true);
        }
        // Cursor after "second"; one Left parks it before the `d`, and the
        // Backspace eats the `n` behind it - the same arithmetic as the idle
        // prompt's readline edit (delete-before-cursor).
        kb.handle(InputEvent::Left, true);
        kb.handle(InputEvent::Backspace, true);
        assert_eq!(kb.input().text(), "first secod");
        kb.handle(InputEvent::Submit, true);
        assert_eq!(queued_texts(&queue), vec!["first secod"]);
    }

    #[test]
    fn multiple_commits_keep_the_queue_order_and_the_draft() {
        let (mut kb, queue) = keyboard();
        for text in ["one", "two"] {
            for c in text.chars() {
                kb.handle(InputEvent::Char(c), true);
            }
            kb.handle(InputEvent::Submit, true);
        }
        assert_eq!(queued_texts(&queue), vec!["one", "two"]);
        assert_eq!(kb.commits(), ["one", "two"]);
        // More typing after a commit stays unsubmitted.
        for c in "next".chars() {
            kb.handle(InputEvent::Char(c), true);
        }
        let folded = kb.into_fold();
        assert_eq!(folded.draft, "next");
        assert_eq!(folded.commits.len(), 2);
        assert!(!folded.interrupted);
    }

    #[test]
    fn busy_paste_preserves_tabs_and_normalizes_line_endings_before_queueing() {
        let (mut kb, queue) = keyboard();
        kb.handle(
            InputEvent::Paste("line\tone\r\n\x1b[31mred\x1b[0m\x07 two\r\r\n尾".into()),
            true,
        );
        let expected = "line\tone\nred two\n\n尾";
        assert_eq!(kb.input().text(), expected);
        kb.handle(InputEvent::Submit, true);
        assert_eq!(queued_texts(&queue), [expected]);
    }

    // -----------------------------------------------------------------
    // Esc / Ctrl+C: the useCancelRequest.ts priority table
    // -----------------------------------------------------------------

    #[test]
    fn cancel_while_task_live_interrupts_and_keeps_buffer_and_queue() {
        let (mut kb, queue) = keyboard();
        queue.enqueue_user_prompt("earlier note");
        for c in "un".chars() {
            kb.handle(InputEvent::Char(c), true);
        }
        for event in [InputEvent::Cancel, InputEvent::Interrupt] {
            let label = format!("{event:?}");
            assert_eq!(
                kb.handle(event, true),
                BusyKeyAction::Interrupt,
                "{label}: the abortSignal branch fires first (:95-102)"
            );
            assert_eq!(kb.input().text(), "un", "the draft survives the cancel");
            assert_eq!(
                queued_texts(&queue),
                vec!["earlier note"],
                "ESC while a task runs leaves the queue intact"
            );
            assert!(kb.interrupted());
        }
    }

    #[test]
    fn cancel_after_the_task_ends_leaves_queue_and_draft_to_the_idle_loop() {
        // `handleCancel` priority 2 (popAllEditable) belongs to the idle
        // React tree; the busy pump must not pop while the main loop still
        // owns the prompt buffer.
        let (mut kb, queue) = keyboard();
        queue.enqueue_user_prompt("pending");
        for c in "keep".chars() {
            kb.handle(InputEvent::Char(c), true);
        }
        assert_eq!(kb.handle(InputEvent::Cancel, false), BusyKeyAction::Redraw);
        assert_eq!(queued_texts(&queue), vec!["pending"]);
        assert_eq!(kb.input().text(), "keep");
        assert!(!kb.interrupted());
    }

    // -----------------------------------------------------------------
    // The route table
    // -----------------------------------------------------------------

    #[test]
    fn route_hands_global_screen_keys_back_to_the_main_loop() {
        assert_eq!(
            busy_key_route(InputEvent::ToggleTranscript),
            BusyRoute::NonPrompt
        );
        assert_eq!(
            busy_key_route(InputEvent::Redraw),
            BusyRoute::NonPrompt,
            "ctrl+l is app:redraw, not prompt editing"
        );
        assert_eq!(
            busy_key_route(InputEvent::Eof),
            BusyRoute::NonPrompt,
            "ctrl+d during a turn is an exit gesture the pump may not eat"
        );
        assert_eq!(
            busy_key_route(InputEvent::Char('a')),
            BusyRoute::Prompt(InputEvent::Char('a'))
        );
        assert_eq!(
            busy_key_route(InputEvent::Submit),
            BusyRoute::Prompt(InputEvent::Submit)
        );
    }

    #[test]
    fn busy_mode_key_handles_both_windows_encodings_once_and_preserves_draft() {
        use crate::permissions::PermissionMode as Mode;
        let (mut kb, queue) = keyboard();
        let live = super::super::LiveControls::new(Mode::Plan, true, true);
        kb.live = Some(live.clone());
        drive(&mut kb, typed("next"), true);
        let mut key = KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT);
        assert_eq!(
            kb.pump_event(Event::Key(key), true),
            Some(BusyKeyAction::ModeChanged(Mode::BypassPermissions))
        );
        key.kind = KeyEventKind::Repeat;
        assert_eq!(
            kb.pump_event(Event::Key(key), true),
            Some(BusyKeyAction::Redraw)
        );
        assert_eq!(live.mode(), Mode::BypassPermissions);
        key.kind = KeyEventKind::Release;
        assert_eq!(kb.pump_event(Event::Key(key), true), None);
        assert_eq!(
            kb.pump_event(press(KeyCode::BackTab), true),
            Some(BusyKeyAction::ModeChanged(Mode::Default))
        );
        assert_eq!(kb.input().text(), "next");
        assert!(queue.is_empty());
        drive(
            &mut kb,
            vec![
                press(KeyCode::F(6)),
                Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)),
            ],
            true,
        );
        assert_eq!(live.mode(), Mode::Default);
    }

    #[test]
    fn busy_bypass_only_accepts_a_deliberate_local_input() {
        use crate::permissions::PermissionMode as Mode;
        let (mut kb, queue) = keyboard();
        let live = super::super::LiveControls::new(Mode::Default, false, true);
        kb.live = Some(live.clone());
        kb.handle(InputEvent::Paste("/bypass on".into()), true);
        kb.handle(InputEvent::Submit, true);
        assert_eq!(live.mode(), Mode::Default);
        drive(&mut kb, typed("/bypass on"), true);
        assert_eq!(
            kb.handle(InputEvent::Submit, true),
            BusyKeyAction::ModeChanged(Mode::BypassPermissions)
        );
        drive(&mut kb, typed("/bypass off"), true);
        assert_eq!(
            kb.handle(InputEvent::Submit, true),
            BusyKeyAction::ModeChanged(Mode::Default)
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn non_prompt_keys_never_reach_the_queue() {
        let (mut kb, queue) = keyboard();
        for c in "text".chars() {
            kb.handle(InputEvent::Char(c), true);
        }
        kb.handle(InputEvent::ToggleTranscript, true);
        kb.handle(InputEvent::CycleMode, true);
        kb.handle(InputEvent::Eof, true);
        assert_eq!(kb.input().text(), "text", "the draft is untouched");
        assert!(queue.is_empty());
    }

    // -----------------------------------------------------------------
    // The draft block: rows under the band
    // -----------------------------------------------------------------

    #[test]
    fn draft_rows_leave_an_empty_editor_to_the_idle_prompt_and_stay_inside_budget() {
        let (mut kb, _) = keyboard();
        assert!(kb.draft_snapshot().rows(40).is_empty());
        kb.handle(InputEvent::Cancel, true);
        assert_eq!(
            kb.draft_snapshot().rows(40),
            ["interrupting...", "\u{276f}\u{a0}"]
        );

        kb.status = None;
        for c in "a long queued note with several words that will wrap around".chars() {
            kb.handle(InputEvent::Char(c), true);
        }
        let rows = kb.draft_snapshot().rows(40);
        assert!(!rows.is_empty());
        assert!(rows.len() <= BUSY_DRAFT_MAX_ROWS, "{rows:?}");
        for row in &rows {
            assert!(
                ratatui::text::Span::raw(row.as_str()).width() <= 40,
                "row {row:?} overflows the width"
            );
        }
    }

    #[test]
    fn busy_draft_cursor_uses_terminal_columns_after_an_edit_or_queue() {
        let (mut kb, _) = keyboard();
        kb.handle(InputEvent::Paste("A中C".into()), true);
        assert_eq!(kb.draft_snapshot().layout(40).1, Some((6, 0)));
        kb.handle(InputEvent::Left, true);
        kb.handle(InputEvent::Char('B'), true);
        let (rows, cursor) = kb.draft_snapshot().layout(40);
        assert_eq!(rows, ["❯\u{a0}A中BC"]);
        assert_eq!(cursor, Some((6, 0)));
        kb.handle(InputEvent::Submit, true);
        let (rows, cursor) = kb.draft_snapshot().layout(40);
        assert_eq!(rows, ["queued for next turn", "❯\u{a0}"]);
        assert_eq!(cursor, Some((2, 1)));
    }

    #[test]
    fn draft_rows_preserve_empty_lines_spaces_and_unicode_on_resize() {
        let (mut kb, _) = keyboard();
        let text = "if  ok:\n\n\te\u{301}👩‍💻  中文";
        kb.handle(InputEvent::Paste(text.into()), true);
        let snapshot = kb.draft_snapshot();
        for width in [1, 2, 3, 8, 12, 24] {
            let rows = snapshot.rows(width);
            assert!(rows.len() <= BUSY_DRAFT_MAX_ROWS, "width {width}: {rows:?}");
            assert!(
                rows.iter()
                    .all(|row| ratatui::text::Span::raw(row.as_str()).width() <= usize::from(width)),
                "width {width}: {rows:?}"
            );
        }
        assert_eq!(
            snapshot.rows(24),
            ["\u{276f}\u{a0}if  ok:", "  ", "      e\u{301}👩‍💻  中文"]
        );
        assert_eq!(kb.input().text(), text);

        let (mut short, _) = keyboard();
        short.handle(InputEvent::Paste("e\u{301}👩‍💻".into()), true);
        assert_eq!(short.draft_snapshot().rows(2), ["e\u{301}", "👩‍💻"]);
        assert_eq!(short.draft_snapshot().rows(1), ["e\u{301}", "…"]);
    }

    #[test]
    fn draft_rows_follow_the_caret_and_resize_events_request_a_repaint() {
        let (mut kb, _) = keyboard();
        kb.handle(
            InputEvent::Paste("first editing area\nsecond editing area\nthird area".into()),
            true,
        );
        for _ in 0..kb.input().offset() {
            kb.handle(InputEvent::Left, true);
        }
        let rows = kb.draft_snapshot().rows(24);
        assert_eq!(rows, ["\u{276f}\u{a0}first editing area"]);

        kb.painted_version = kb.version;
        assert_eq!(
            kb.pump_event(Event::Resize(10, 18), true),
            Some(BusyKeyAction::Redraw)
        );
        assert!(kb.draft_dirty(), "resize must trigger a new measured paint");
        assert_eq!(
            kb.input.columns(),
            super::super::input_body_columns_for(10, true)
        );
        let resized = kb.draft_snapshot().rows(10);
        assert_ne!(rows, resized);
        assert!(resized[0].contains("first"), "{resized:?}");
        assert!(
            resized
                .iter()
                .all(|row| ratatui::text::Span::raw(row.as_str()).width() <= 10)
        );
    }

    #[test]
    fn question_mark_inserts_while_busy_like_a_typing_human() {
        let (mut kb, _) = keyboard();
        kb.handle(InputEvent::ToggleHelp, true);
        assert_eq!(kb.input().text(), "?");
    }

    // -----------------------------------------------------------------
    // The interrupt registration (the main.rs seam, tty side)
    // -----------------------------------------------------------------

    #[test]
    fn cancel_registered_turn_flips_the_providers_flag() {
        let _slots = slots();
        use crate::api::CancellationToken as ApiToken;
        let token = ApiToken::new();
        assert!(!turn_is_live());
        let _guard = register_turn_interrupt(&token);
        assert!(turn_is_live());
        assert!(!token.is_cancelled());
        assert!(
            cancel_registered_turn(),
            "a live registration is cancellable"
        );
        assert!(
            token.is_cancelled(),
            "the provider's own token flipped: in-flight reads stop"
        );
        assert!(
            !cancel_registered_turn(),
            "a cancelled turn is not cancelled twice"
        );
        assert!(!turn_is_live(), "a cancelled token is no longer live");
        assert!(take_keyboard_cancel(), "the keyboard owns this cancel");
        assert!(!take_keyboard_cancel(), "and the flag is one-shot");
        drop(_guard);
        assert!(!turn_is_live(), "the guard released the slot");
        assert!(!cancel_registered_turn(), "nothing to cancel after release");
    }

    #[test]
    fn host_can_read_keyboard_cancel_as_soon_as_the_token_is_cancelled() {
        let _slots = slots();
        let token = crate::api::CancellationToken::new();
        let guard = register_turn_interrupt(&token);
        thread::scope(|scope| {
            let pump = scope.spawn(cancel_registered_turn);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !token.is_cancelled() {
                assert!(
                    Instant::now() < deadline,
                    "busy pump never cancelled the turn"
                );
                thread::yield_now();
            }
            drop(guard);
            // Do not join the pump first: run_tui consumes the marker before
            // fold() joins it. Joining here would hide late publication.
            assert!(take_keyboard_cancel());
            assert!(!take_keyboard_cancel());
            assert!(pump.join().unwrap());
        });
    }

    #[test]
    fn nested_registration_releases_only_its_own_generation() {
        let _slots = slots();
        use crate::api::CancellationToken as ApiToken;
        let outer = ApiToken::new();
        let inner = ApiToken::new();
        let outer_guard = register_turn_interrupt(&outer);
        let inner_guard = register_turn_interrupt(&inner);
        assert!(turn_is_live());
        drop(inner_guard);
        assert!(turn_is_live(), "the outer turn's registration survives");
        assert!(cancel_registered_turn());
        assert!(outer.is_cancelled(), "and it is the outer token");
        drop(outer_guard);
        assert!(!turn_is_live());
        let _ = take_keyboard_cancel();
    }

    #[test]
    fn interrupt_through_the_keyboard_fires_the_registered_turn() {
        let _slots = slots();
        use crate::api::CancellationToken as ApiToken;
        let token = ApiToken::new();
        let _guard = register_turn_interrupt(&token);
        let (mut kb, _queue) = keyboard();
        assert_eq!(
            kb.handle(InputEvent::Cancel, turn_is_live()),
            BusyKeyAction::Interrupt
        );
        assert!(cancel_registered_turn());
        assert!(
            token.is_cancelled(),
            "the pump's Esc cancelled the provider"
        );
        let _ = take_keyboard_cancel();
    }

    // -----------------------------------------------------------------
    // Fold-back into the viewport owner
    // -----------------------------------------------------------------

    fn fixture_state() -> InteractiveState {
        InteractiveState::with_history(HistoryStore::in_memory("fixture", None), (80, 24))
    }

    #[test]
    fn busy_multiline_fold_carries_caret_and_crlf_state_into_the_idle_editor() {
        let (mut kb, queue) = keyboard();
        drive(
            &mut kb,
            vec![
                press(KeyCode::F(6)),
                Event::Paste("  甲\n\n乙丙".into()),
                press(KeyCode::Left),
                press(KeyCode::Enter),
            ],
            true,
        );
        let mut state = fixture_state();
        apply_fold(&mut state, kb.into_fold());
        assert!(state.multiline.active());
        assert_eq!(state.input.text(), "  甲\n\n乙\n丙");
        assert_eq!(state.input.offset(), 7);
        let lf = state.map_key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        state.apply(lf, Instant::now());
        assert_eq!(state.input.text(), "  甲\n\n乙\n丙");
        assert_eq!(state.input.offset(), 7);
        assert!(queue.is_empty());
        assert!(state.history.entries().is_empty());
    }

    #[test]
    fn busy_multiline_fold_keeps_blank_lines_and_does_not_replace_an_idle_draft() {
        let blank_draft = || {
            let (mut kb, _) = keyboard();
            drive(
                &mut kb,
                vec![
                    press(KeyCode::F(6)),
                    press(KeyCode::Enter),
                    press(KeyCode::Enter),
                    press(KeyCode::Esc),
                ],
                true,
            );
            kb.into_fold()
        };
        let mut state = fixture_state();
        apply_fold(&mut state, blank_draft());
        assert!(!state.multiline.active());
        assert_eq!(state.input.text(), "\n\n");
        assert_eq!(state.input.offset(), 2);

        state.input.set_text("\n");
        state.input.set_offset(0);
        apply_fold(&mut state, blank_draft());
        assert_eq!(state.input.text(), "\n");
        assert_eq!(state.input.offset(), 0);

        state.input.clear();
        state
            .multiline
            .handle(&InputEvent::ToggleMultiline, &mut state.input);
        apply_fold(&mut state, blank_draft());
        assert!(state.input.text().is_empty());
        assert!(state.multiline.active());
    }

    #[test]
    fn fold_restores_the_draft_and_records_commits_like_a_busy_submit() {
        let (mut kb, queue) = keyboard();
        for c in "note one".chars() {
            kb.handle(InputEvent::Char(c), true);
        }
        kb.handle(InputEvent::Submit, true);
        for c in "half typed".chars() {
            kb.handle(InputEvent::Char(c), true);
        }
        let folded = kb.into_fold();
        let mut state = fixture_state();
        apply_fold(&mut state, folded);
        // The draft returns to the live prompt, caret at the end - the human
        // who typed "half typed" while busy finishes it now.
        assert_eq!(state.input.text(), "half typed");
        // The commit landed in the queue during the turn (the producer side)
        // and in history at the fold (parity with `submit()`'s push).
        assert_eq!(queued_texts(&queue), vec!["note one"]);
        assert!(
            state
                .history
                .entries()
                .iter()
                .any(|entry| entry.display == "note one")
        );
    }

    /// Probe-settled against `bun .tmp-vim-probe/paste-oracle.ts` and
    /// `paste-oracle-2.ts` (W2-6): a busy draft over 10000 UTF-16 units is a
    /// set input to the already-mounted prompt, so `apply_fold` runs the same
    /// `useMaybeTruncateInput` post-pass legacy's prompt input fires for ANY
    /// set value. Oracle: `parseReferences` prints
    /// `"[...Truncated text #5 +9 lines...]" => id 5` (the truncation ref
    /// parses back as a pasted-content id), `truncate 10001 chars` is a
    /// 1034-unit `truncatedText` (500 head + 34 ref + 500 tail) with a
    /// 9001-unit body, and `truncateIds` is `max(existing) + 1`.
    #[test]
    fn fold_truncates_an_over_threshold_draft_to_the_placeholder() {
        let mut state = fixture_state();
        apply_fold(
            &mut state,
            BusyFold {
                draft: "a".repeat(10_001),
                caret: 10_001,
                ..BusyFold::default()
            },
        );
        let text = state.input.text();
        assert_eq!(text.chars().count(), 1034, "500 head + 34 ref + 500 tail");
        assert!(text.starts_with(&"a".repeat(500)));
        assert!(text.contains("[...Truncated text #1 +0 lines...]"));
        assert_eq!(state.pasted_contents.len(), 1);
        assert_eq!(state.pasted_contents["1"]["id"], 1);
        assert_eq!(
            state.pasted_contents["1"]["content"]
                .as_str()
                .unwrap()
                .len(),
            9_001
        );
        assert_eq!(state.input.offset(), text.chars().count(), "cursor at end");
    }

    #[test]
    fn fold_never_clobbers_a_prompt_the_human_was_already_typing() {
        let mut state = fixture_state();
        state.input.set_text("kept");
        state.input.set_offset(4);
        apply_fold(
            &mut state,
            BusyFold {
                draft: "stale busy draft".into(),
                ..BusyFold::default()
            },
        );
        assert_eq!(
            state.input.text(),
            "kept",
            "the idle buffer wins when it is not empty"
        );
    }

    #[test]
    fn fold_carries_the_interrupt_notice_and_the_status_line() {
        let mut state = fixture_state();
        apply_fold(
            &mut state,
            BusyFold {
                status: Some("queued for next turn".into()),
                interrupted: true,
                ..BusyFold::default()
            },
        );
        assert_eq!(state.status.as_deref(), Some("queued for next turn"));
        let mut second = fixture_state();
        apply_fold(
            &mut second,
            BusyFold {
                interrupted: true,
                ..BusyFold::default()
            },
        );
        assert_eq!(
            second.status.as_deref(),
            Some("turn interrupted - queued prompts kept")
        );
    }

    // -----------------------------------------------------------------
    // Pump lifecycle against the shared slots (no console: the reader thread
    // cannot be exercised here, but the slot protocol can)
    // -----------------------------------------------------------------

    #[test]
    fn reader_handoff_timeout_retains_handle_for_later_join() {
        let (release, blocked) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || blocked.recv().unwrap());
        let reader_id = reader.thread().id();
        let mut slot = Some(reader);

        // The reader cannot finish while the channel is open and empty.
        // A zero deadline exercises the real timeout without a sleep or TTY.
        assert_eq!(
            join_reader(&mut slot, Duration::ZERO),
            Err(HandoffError::TimedOut)
        );
        assert_eq!(slot.as_ref().unwrap().thread().id(), reader_id);

        release.send(()).unwrap();
        assert_eq!(join_reader(&mut slot, Duration::from_secs(2)), Ok(true));
        assert!(slot.is_none());
        assert_eq!(join_reader(&mut slot, Duration::ZERO), Ok(false));
    }

    #[test]
    fn install_fold_round_trip_the_keyboard_without_a_terminal() {
        let _slots = slots();
        let queue = TurnQueue::new();
        queue.enqueue_user_prompt("from a prior producer");
        // No console in a test process: exercise the slot protocol through
        // `install` directly (the spawn half of `start` is guarded on raw
        // mode by the platform and on the join bound by `stop_and_join`).
        install(queue.clone()).unwrap();
        assert!(busy_turn_active());
        // Simulate what the reader thread would have written.
        with_keyboard(|kb| {
            kb.handle(InputEvent::Char('z'), true);
            kb.handle(InputEvent::Submit, true);
        })
        .expect("the installed keyboard is reachable");
        let folded = fold().expect("the keyboard survives for the fold");
        assert_eq!(folded.draft, "");
        assert_eq!(queued_texts(&queue), vec!["from a prior producer", "z"]);
        assert!(fold().is_none(), "a second fold takes nothing");
        assert!(!busy_turn_active());
    }

    #[test]
    fn install_replaces_the_previous_keyboard() {
        let _slots = slots();
        let first = TurnQueue::new();
        let second = TurnQueue::new();
        install(first.clone()).unwrap();
        install(second.clone()).unwrap();
        with_keyboard(|kb| {
            kb.handle(InputEvent::Char('q'), true);
            kb.handle(InputEvent::Submit, true);
        })
        .unwrap();
        let folded = fold().unwrap();
        assert_eq!(queued_texts(&second), vec!["q"]);
        assert!(first.is_empty(), "the replaced queue receives nothing");
        assert_eq!(folded.commits, ["q"]);
    }

    #[test]
    fn dialog_pause_is_a_noop_without_a_pump() {
        let _slots = slots();
        // The approval dialog path runs in plain `-p` and test processes too;
        // a pause with no pump must not spawn or join anything.
        assert!(!pump_is_running());
        let pause = DialogPause::new().unwrap();
        assert!(!pump_is_running());
        drop(pause);
        assert!(!pump_is_running());
    }

    #[test]
    fn drive_helper_walks_recorded_events_like_the_real_pump() {
        let (mut kb, queue) = keyboard();
        let mut events = typed("pump me");
        events.push(press(KeyCode::Enter));
        let actions = drive(&mut kb, events, true);
        assert_eq!(
            actions.last(),
            Some(&BusyKeyAction::Queued("pump me".into()))
        );
        assert_eq!(queued_texts(&queue), vec!["pump me"]);
    }

    /// Bounded admission at the live busy producer: once the queue is at the
    /// interactive cap, Enter is refused loudly and the draft stays in the
    /// editor instead of being silently discarded.
    #[test]
    fn busy_submit_when_full_keeps_the_draft_and_reports_it() {
        let (mut kb, queue) = keyboard();
        let cap = crate::command_queue::MAX_PENDING_TURN_COMMANDS;
        for index in 0..cap {
            queue
                .enqueue_user_prompt(&format!("filler {index}"))
                .expect("filler is non-empty");
        }
        let mut events = typed("overflow");
        events.push(press(KeyCode::Enter));
        let actions = drive(&mut kb, events, true);
        assert_eq!(actions.last(), Some(&BusyKeyAction::Redraw));
        assert_eq!(queue.len(), cap, "a full queue must not grow");
        assert_eq!(kb.input.text(), "overflow", "the draft is kept");
        assert!(
            kb.commits().is_empty(),
            "a rejected submit is not a committed prompt"
        );
        assert!(
            kb.status
                .as_deref()
                .is_some_and(|status| status.contains("queue full")),
            "the draft footer explains the rejection: {:?}",
            kb.status
        );
    }

    /// The identical prompt already pending is not queued twice; the second
    /// Enter is a no-op that keeps the draft and says why.
    #[test]
    fn busy_submit_rejects_a_duplicate_and_keeps_the_draft() {
        let (mut kb, queue) = keyboard();
        let mut first = typed("again");
        first.push(press(KeyCode::Enter));
        let actions = drive(&mut kb, first, true);
        assert_eq!(actions.last(), Some(&BusyKeyAction::Queued("again".into())));
        assert_eq!(queued_texts(&queue), ["again"]);
        assert!(kb.input.is_empty());

        let mut second = typed("again");
        second.push(press(KeyCode::Enter));
        let actions = drive(&mut kb, second, true);
        assert_eq!(actions.last(), Some(&BusyKeyAction::Redraw));
        assert_eq!(queued_texts(&queue), ["again"], "no duplicate is added");
        assert_eq!(kb.input.text(), "again", "the draft is kept");
        assert!(
            kb.status
                .as_deref()
                .is_some_and(|status| status.contains("already queued")),
            "the draft footer explains the duplicate: {:?}",
            kb.status
        );
    }
}
