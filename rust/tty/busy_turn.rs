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
//! and no keystroke ever reached the shared [`TurnQueue`]. The Windows pump
//! below now connects that producer to the busy-turn path.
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
//! * Prompt-bearing slash turns can also start the pump. Local slash controls
//!   that do not start a prompt keep their handler-specific event-reading UX.
//! * With no spare display row the reader still captures the draft; it becomes
//!   visible again when the idle prompt takes over.
//! * A provider request that has parked in a blocking call between two
//!   `cancel.check()` boundaries only unwinds once it reaches the next one
//!   (`api.rs`'s transport workers poll the flag between reads; `reqwest`'s
//!   socket is never aborted mid-read - the same bound SIGINT already lives
//!   under).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, mpsc::Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEvent, KeyEventKind, MouseEvent};
#[cfg(windows)]
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

use super::{
    InputEvent, InteractiveState, MultiLineInput, Suggestion, cursor::MeasuredText, keybindings,
    live_review::Direction, map_key, multiline, prompt_editor,
};
use crate::command_queue::TurnQueue;

/// Maximum visual rows for the draft text and status. Command completions
/// use the same six-row scrolling window as the idle composer.
/// The band trims the request to the rows its answer leaves free, so answer
/// + draft never scroll the last screen row.
pub(crate) const BUSY_DRAFT_MAX_ROWS: usize = 3;
const MAX_COMMAND_ROWS: usize = 6;

/// The pump's poll cadence while waiting for a keystroke.
const PUMP_POLL: Duration = Duration::from_millis(50);

/// How long [`stop_and_join`] waits for the reader to leave the terminal.
/// Must exceed [`PUMP_POLL`] so a blocked poll always has time to notice the
/// stop flag.
const PUMP_JOIN: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalPanelRequest {
    Help,
    Effort,
    Status,
    Model,
}

impl LocalPanelRequest {
    pub(super) fn from_name(name: &str) -> Option<Self> {
        match name {
            "help" => Some(Self::Help),
            "effort" => Some(Self::Effort),
            "status" => Some(Self::Status),
            "model" => Some(Self::Model),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Help => "/help",
            Self::Effort => "/effort",
            Self::Status => "/status",
            Self::Model => "/model",
        }
    }
}

/// What a busy-turn keystroke resolved to, after the buffer/queue work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BusyKeyAction {
    /// Ordinary editing (or a dropped key): the draft block may have changed.
    Redraw,
    LocalPanel(LocalPanelRequest),
    ModeChanged(crate::permissions::PermissionMode),
    PageStreamPreview(Direction),
    /// Enter committed the draft; it is already in the shared queue.
    Queued(String),
    /// A local busy command changed session controls and carries a transcript
    /// breadcrumb/result for the retained conversation.
    LocalCommand {
        command: String,
        result: String,
        mode: Option<crate::permissions::PermissionMode>,
        committed: bool,
    },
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
    command_catalog: Vec<crate::command_registry::DiscoveredCommand>,
    command_prefix: Option<String>,
    suggestions: Vec<Suggestion>,
    selected_suggestion: Option<usize>,
    suggestion_navigated: bool,
    /// Enter commits, in submission order. Replayed into the real history
    /// store at the fold (the pump's in-memory pushes would race the main
    /// loop's writer for `history.jsonl`).
    commits: Vec<String>,
    committed_pastes: Vec<prompt_editor::PastedContents>,
    local_command_history: Vec<(String, String, bool)>,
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
            command_catalog: Vec::new(),
            command_prefix: None,
            suggestions: Vec::new(),
            selected_suggestion: None,
            suggestion_navigated: false,
            commits: Vec::new(),
            committed_pastes: Vec::new(),
            local_command_history: Vec::new(),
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
            suggestions: self.suggestions.clone(),
            selected_suggestion: self.selected_suggestion,
        }
    }

    fn set_command_catalog(&mut self, catalog: Vec<crate::command_registry::DiscoveredCommand>) {
        self.command_catalog = catalog;
        self.command_prefix = None;
        self.refresh_suggestions();
    }

    fn refresh_suggestions(&mut self) {
        let query = if self.multiline.active() || self.literal_draft {
            None
        } else {
            super::suggestion_query(&self.input.text(), self.input.offset())
        };
        let Some(super::SuggestionQuery::Command(prefix)) = query else {
            self.command_prefix = None;
            self.suggestions.clear();
            self.selected_suggestion = None;
            self.suggestion_navigated = false;
            return;
        };
        // Moving the highlight or resizing must not rerank the menu under it.
        if self.command_prefix.as_ref() == Some(&prefix) {
            return;
        }
        let suggestions =
            crate::command_registry::suggestion_rows_from_catalog(&self.command_catalog, &prefix)
                .into_iter()
                .filter(|row| row.command.name != "advisor")
                .map(|suggestion| {
                    Suggestion::command_display(
                        suggestion.command.name,
                        suggestion.display_text,
                        suggestion.description,
                    )
                })
                .collect::<Vec<_>>();
        // Only arrow-key navigation pins a command. The automatic highlight
        // must follow the best match as typing narrows /stat to /status,
        // even though /stats remains a lower-ranked fuzzy match.
        let retained = self
            .selected_suggestion
            .filter(|_| self.suggestion_navigated)
            .and_then(|index| self.suggestions.get(index))
            .and_then(|selected| suggestions.iter().position(|row| row.name == selected.name));
        self.command_prefix = Some(prefix);
        self.suggestion_navigated = retained.is_some();
        self.selected_suggestion = retained.or((!suggestions.is_empty()).then_some(0));
        self.suggestions = suggestions;
    }

    fn accept_selected_suggestion(&mut self) -> bool {
        let Some(suggestion) = self
            .selected_suggestion
            .and_then(|index| self.suggestions.get(index))
            .cloned()
        else {
            return false;
        };
        self.input.set_text(&format!("/{} ", suggestion.name));
        self.input.end();
        self.status = None;
        self.refresh_suggestions();
        true
    }

    /// A queued slash command starts another turn without submitting the
    /// editor. Move its draft before the idle frame becomes the band's tail.
    pub(super) fn take_draft(state: &mut InteractiveState) -> Self {
        let mut keyboard = Self::new(state.queue.clone());
        keyboard.input = std::mem::take(&mut state.input);
        keyboard.multiline = std::mem::take(&mut state.multiline);
        keyboard.pasted_contents = std::mem::take(&mut state.pasted_contents);
        keyboard.status = state.status.take();
        if keyboard
            .status
            .as_deref()
            .is_some_and(|text| text.starts_with("Queued for next turn:"))
            && keyboard.queue.is_empty()
        {
            keyboard.status = None;
        }
        keyboard.suggestions = std::mem::take(&mut state.suggestions);
        keyboard.selected_suggestion = state.selected_suggestion.take();
        keyboard.suggestion_navigated = state.busy_draft.navigated
            || keyboard.selected_suggestion.is_some_and(|index| index != 0);
        keyboard.literal_draft = state.busy_draft.literal
            || keyboard.multiline.active()
            || keyboard.input.row_count() != 1;
        // A prefilled argument must never authorize /bypass on.
        keyboard.pasted_draft = !keyboard.input.is_empty();
        state.busy_draft = DraftFlags::default();
        state.dismissed_suggestion = None;
        state.pending_file_suggestions = false;
        state.input.set_columns(keyboard.input.columns);
        keyboard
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
        if mapped == InputEvent::CycleMode {
            mapped
        } else {
            self.multiline.map_key(key, mapped)
        }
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
        if !matches!(event, InputEvent::ThinkingToggle | InputEvent::CycleMode)
            && self.multiline.handle(&event, &mut self.input)
        {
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
                    if self.input.row_count() == 1 && !self.input.is_empty() {
                        self.literal_draft = false;
                    }
                    self.status = None;
                    self.bump()
                }
                InputEvent::Paste(text) => {
                    self.input.insert_str(&super::clean_multiline_text(&text));
                    if self.input.row_count() == 1 && !self.input.is_empty() {
                        self.literal_draft = false;
                    }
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
                    if !self.suggestions.is_empty() {
                        let len = self.suggestions.len();
                        let current = self.selected_suggestion.unwrap_or(0);
                        self.suggestion_navigated = true;
                        self.selected_suggestion = Some(if event == InputEvent::Up {
                            (current + len - 1) % len
                        } else {
                            (current + 1) % len
                        });
                    } else if event == InputEvent::Up {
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
                InputEvent::Tab => {
                    self.accept_selected_suggestion();
                    self.bump()
                }
                InputEvent::BackTab => self.bump(),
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
                    if !self.suggestions.is_empty() {
                        self.accept_selected_suggestion();
                    }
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
                            return self.finish_local_command(
                                trimmed,
                                "Bypass requires a local interactive session.".into(),
                                None,
                            );
                        };
                        let change = match command.arguments.trim() {
                            "on" => Some(true),
                            "off" => Some(false),
                            _ => None,
                        };
                        if !live.slash_enabled || (self.pasted_draft && change == Some(true)) {
                            return self.finish_local_command(
                                trimmed,
                                "Bypass not changed; use /bypass on in a local prompt.".into(),
                                None,
                            );
                        } else if let Some(on) = change {
                            match live.set_bypass(on) {
                                Ok(mode) => {
                                    return self.finish_local_command(
                                        trimmed,
                                        if on {
                                            "Bypass permissions enabled".into()
                                        } else {
                                            "Bypass permissions disabled".into()
                                        },
                                        Some(mode),
                                    );
                                }
                                Err(error) => {
                                    return self.finish_local_command(
                                        trimmed,
                                        error.to_string(),
                                        None,
                                    );
                                }
                            }
                        } else {
                            return self.finish_local_command(
                                trimmed,
                                format!(
                                    "Permission: {}. Usage: /bypass on | /bypass off",
                                    live.mode().as_str()
                                ),
                                None,
                            );
                        }
                    }
                    if !self.literal_draft
                        && !raw.contains(['\n', '\r'])
                        && self.live.as_ref().is_none_or(|live| live.slash_enabled)
                        && let Some(command) = crate::slash::parse(trimmed)
                        && !command.is_mcp
                    {
                        if command.arguments.trim().is_empty()
                            && let Some(panel) = LocalPanelRequest::from_name(command.name)
                        {
                            self.input.clear();
                            self.status = None;
                            self.commits.push(trimmed.to_owned());
                            self.committed_pastes
                                .push(std::mem::take(&mut self.pasted_contents));
                            self.bump();
                            return BusyKeyAction::LocalPanel(panel);
                        }
                        if command.name == "effort" {
                            let result = self.live.as_ref().map_or_else(
                                || "Busy effort controls unavailable".into(),
                                |live| live.effort.command(command.arguments),
                            );
                            self.input.clear();
                            return self.finish_local_command(trimmed, result, None);
                        }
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
                            self.status = Some(format!("Queued for next turn: {trimmed}"));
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
    pub(crate) fn into_fold(self) -> BusyFold {
        BusyFold {
            draft: self.input.text(),
            caret: self.input.offset(),
            suggestions: self.suggestions,
            selected_suggestion: self.selected_suggestion,
            multiline: self.multiline,
            flags: DraftFlags {
                literal: self.literal_draft,
                navigated: self.suggestion_navigated,
            },
            pasted_contents: self.pasted_contents,
            commits: self.commits,
            committed_pastes: self.committed_pastes,
            local_command_history: self.local_command_history,
            status: self.status,
            interrupted: self.interrupted,
            right_click_selection_cleanup: self.right_click_selection_cleanup,
        }
    }

    fn bump(&mut self) -> BusyKeyAction {
        self.refresh_suggestions();
        self.version = self.version.wrapping_add(1);
        BusyKeyAction::Redraw
    }

    fn finish_local_command(
        &mut self,
        command: &str,
        result: String,
        mode: Option<crate::permissions::PermissionMode>,
    ) -> BusyKeyAction {
        self.status = Some(format!("{command} · {result}"));
        self.commits.push(command.to_owned());
        self.committed_pastes
            .push(std::mem::take(&mut self.pasted_contents));
        self.local_command_history
            .push((command.to_owned(), result.clone(), false));
        self.bump();
        BusyKeyAction::LocalCommand {
            command: command.to_owned(),
            result,
            mode,
            committed: false,
        }
    }
}

struct DraftSnapshot {
    text: String,
    caret: usize,
    status: Option<String>,
    multiline: bool,
    suggestions: Vec<Suggestion>,
    selected_suggestion: Option<usize>,
}

pub(super) fn next_turn_draft(
    width: u16,
    budget: usize,
) -> (Vec<String>, bool, Option<(u16, usize)>) {
    let framed = super::session_viewport::diagnostics().owned;
    let snapshot = with_keyboard(|kb| {
        let snapshot = kb.draft_snapshot();
        kb.painted_version = kb.version;
        snapshot
    });
    snapshot.map_or_else(Default::default, |snapshot| {
        let (rows, caret) = snapshot.layout_with_budget(width, budget, framed);
        (rows, snapshot.multiline, caret)
    })
}

/// A single line can be a literal after leaving multiline mode, and even
/// the first matching command can have been explicitly selected.
#[derive(Default)]
pub(super) struct DraftFlags {
    literal: bool,
    navigated: bool,
}

/// What a finished turn hands back to the main loop.
#[derive(Default)]
pub(crate) struct BusyFold {
    pub draft: String,
    caret: usize,
    suggestions: Vec<Suggestion>,
    selected_suggestion: Option<usize>,
    multiline: multiline::DraftMode,
    flags: DraftFlags,
    pasted_contents: prompt_editor::PastedContents,
    pub commits: Vec<String>,
    committed_pastes: Vec<prompt_editor::PastedContents>,
    pub local_command_history: Vec<(String, String, bool)>,
    pub status: Option<String>,
    pub interrupted: bool,
    right_click_selection_cleanup: bool,
}

fn local_commands_for_persistence(commands: Vec<(String, String, bool)>) -> Vec<(String, String)> {
    commands
        .into_iter()
        .map(|(command, result, _displayed_in_tui)| (command, result))
        .collect()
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
    ReaderUnavailable,
}

impl std::fmt::Display for HandoffError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => formatter.write_str("busy keyboard reader did not stop in time"),
            Self::ReaderUnavailable => formatter.write_str("busy keyboard reader could not start"),
        }
    }
}

impl std::error::Error for HandoffError {}

static PUMP_RUNNING: AtomicBool = AtomicBool::new(false);
// A dialog's caller may translate the failure into a tool result or MCP
// Cancel. Keep it latched so run_tui still exits even if cleanup later joins.
static HANDOFF_FAILED: AtomicBool = AtomicBool::new(false);
static LIVE_CONTROLS: OnceLock<Mutex<Option<super::LiveControls>>> = OnceLock::new();
static LOCAL_PANEL: OnceLock<Mutex<Option<Sender<LocalPanelRequest>>>> = OnceLock::new();

pub(crate) fn install_local_panel(sender: Sender<LocalPanelRequest>) {
    *LOCAL_PANEL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(sender);
}

pub(crate) fn clear_local_panel() {
    *LOCAL_PANEL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
}

fn shared_live_controls() -> &'static Mutex<Option<super::LiveControls>> {
    LIVE_CONTROLS.get_or_init(|| Mutex::new(None))
}

pub(crate) fn current_mode() -> Option<crate::permissions::PermissionMode> {
    shared_live_controls()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .map(super::LiveControls::mode)
}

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
    mut keyboard: BusyKeyboard,
    state: &mut InteractiveState,
    live: Option<super::LiveControls>,
    command_catalog: Vec<crate::command_registry::DiscoveredCommand>,
    mouse_capture_active: bool,
) -> Result<(), HandoffError> {
    if let Err(error) = stop_and_join().and_then(|()| check_handoff()) {
        apply_fold(state, keyboard.into_fold());
        return Err(error);
    }
    *shared_live_controls()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = live.clone();
    // A cancel that was never folded (a handler that returned early with `?`)
    // must not mislabel the next turn's outcome.
    KEYBOARD_CANCELLED.store(false, Ordering::SeqCst);
    keyboard.user_bindings = state.user_bindings.clone();
    keyboard.live = live;
    keyboard.mouse_capture_active = mouse_capture_active;
    keyboard.set_command_catalog(command_catalog);
    let show_draft =
        !keyboard.input.is_empty() || keyboard.multiline.active() || keyboard.status.is_some();
    if let Ok(mut slot) = keyboard_slot().lock() {
        *slot = Some(keyboard);
    } else {
        apply_fold(state, keyboard.into_fold());
        return Err(HandoffError::ReaderUnavailable);
    }
    // The idle tail is empty after take_draft. Show the transferred text and
    // selection immediately, even if the user waits before pressing a key.
    if show_draft {
        republish_draft();
    }
    if let Err(error) = spawn_reader() {
        finish_handoff(state);
        return Err(error);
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

fn spawn_reader() -> Result<(), HandoffError> {
    let mut slot = reader_slot().lock().unwrap_or_else(|err| err.into_inner());
    check_handoff()?;
    if slot.is_some() {
        return Ok(());
    }
    #[cfg(windows)]
    enable_raw_mode().map_err(|_| HandoffError::ReaderUnavailable)?;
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
            return Err(HandoffError::ReaderUnavailable);
        }
    }
    Ok(())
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
    *shared_live_controls()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    if stop_and_join().is_err() {
        return None;
    }
    clear_local_panel();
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

pub(crate) fn finish_handoff(state: &mut InteractiveState) {
    if stop_and_join().is_ok()
        && let Some(folded) = fold()
    {
        apply_fold(state, folded);
    }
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
        let _ = spawn_reader();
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
    let mut transient_poll_errors = 0u8;
    let mut transient_read_errors = 0u8;
    while PUMP_RUNNING.load(Ordering::SeqCst) {
        match super::poll_composer_event(PUMP_POLL) {
            Ok(true) => {
                transient_poll_errors = 0;
            }
            Ok(false) => {
                transient_poll_errors = 0;
                // Nothing to read is the idle tick: advance the busy frame if
                // its interval has come round, then re-check the stop flag.
                super::publish_turn_tick();
                continue;
            }
            // A vanished console ends this reader. Do not poll again merely to
            // diagnose an error: that could prefetch a later event at handoff.
            Err(_) if turn_is_live() && transient_poll_errors < 8 => {
                transient_poll_errors += 1;
                super::publish_turn_tick();
                std::thread::sleep(PUMP_POLL);
                continue;
            }
            Err(_) => return,
        }
        let ev = match read_owned_busy_event_with(
            || {
                reader_owns_next_event(
                    PUMP_RUNNING.load(Ordering::SeqCst),
                    super::SESSION_MODAL_PAINTS.load(Ordering::SeqCst),
                )
            },
            || {
                super::read_composer_event_with(Some(&|| {
                    PUMP_RUNNING.load(Ordering::SeqCst)
                        && super::SESSION_MODAL_PAINTS.load(Ordering::SeqCst) == 0
                }))
            },
        ) {
            Ok(Some(event)) => {
                transient_read_errors = 0;
                event
            }
            Ok(None) => {
                // A modal can briefly own the terminal while the busy turn
                // remains alive. Do not kill the keyboard pump: resume on the
                // next poll once the modal releases its ownership.
                super::publish_turn_tick();
                continue;
            }
            Err(_) if turn_is_live() && transient_read_errors < 8 => {
                transient_read_errors += 1;
                super::publish_turn_tick();
                std::thread::sleep(PUMP_POLL);
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => return,
            Err(_) => return,
        };
        let notice = super::take_composer_notice();
        let live = turn_is_live();
        let handled = with_keyboard(|kb| {
            let policy = super::right_click::RightClickPolicy {
                native_windows: cfg!(windows),
                remote: super::right_click::remote_environment(),
                capture_active: true,
                mouse_disabled: super::env_truthy(
                    std::env::var("CLAUDE_CODE_DISABLE_MOUSE").ok().as_deref(),
                ),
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
                // Review restoration is best-effort. A stale/closing viewport
                // must not terminate the busy keyboard and make later input
                // appear dead; the next key will retry the follow operation.
            }
            match action {
                BusyKeyAction::ModeChanged(mode) => super::publish_busy_mode(mode),
                BusyKeyAction::LocalPanel(request) => {
                    // A successful handoff returns before the normal draft
                    // refresh. Clear the submitted command and its menu now,
                    // so closing the panel restores the empty composer.
                    refresh_draft();
                    let sender = LOCAL_PANEL
                        .get_or_init(|| Mutex::new(None))
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    if sender.is_some_and(|sender| sender.send(request).is_ok()) {
                        // Enter handed ownership to the panel. Leave the next
                        // key (especially an immediate Esc) for the main loop
                        // until its DialogPause or final fold joins us.
                        while PUMP_RUNNING.load(Ordering::SeqCst) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        return;
                    }
                    // If the receiver closed, keep the command editable.
                    with_keyboard(|keyboard| {
                        keyboard.commits.pop();
                        keyboard.pasted_contents =
                            keyboard.committed_pastes.pop().unwrap_or_default();
                        keyboard.input.set_text(request.as_str());
                        keyboard.input.end();
                        keyboard.bump();
                    });
                }
                BusyKeyAction::LocalCommand {
                    command,
                    result,
                    mode,
                    committed,
                } => {
                    if let Some(mode) = mode {
                        super::publish_busy_mode(mode);
                    }
                    let _ = with_keyboard(|keyboard| {
                        keyboard.status = Some(format!("{command} · {result}"));
                        keyboard.bump();
                    });
                    if !committed && super::commit_busy_local_command(&command, &result).is_ok() {
                        let _ = with_keyboard(|keyboard| {
                            if let Some(last) = keyboard.local_command_history.last_mut()
                                && last.0 == command
                            {
                                last.2 = true;
                            }
                            keyboard.bump();
                        });
                    }
                }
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
    let framed = super::session_viewport::diagnostics().owned;
    super::publish_busy_draft(&|width, budget| {
        let snapshot = with_keyboard(|kb| {
            kb.painted_version = kb.version;
            kb.draft_snapshot()
        });
        snapshot.map_or_else(Default::default, |draft| {
            let (rows, caret) = draft.layout_with_budget(width, budget, framed);
            (rows, draft.multiline, caret)
        })
    });
}

impl DraftSnapshot {
    fn layout_with_budget(
        &self,
        width: u16,
        budget: usize,
        framed: bool,
    ) -> (Vec<String>, Option<(u16, usize)>) {
        if width == 0
            || budget == 0
            || (self.text.is_empty()
                && self.status.is_none()
                && self.suggestions.is_empty()
                && !self.multiline)
        {
            return (Vec::new(), None);
        }
        let suggestion_count = if self.multiline {
            0
        } else {
            self.suggestions.len().min(MAX_COMMAND_ROWS)
        };
        let max_rows = if self.multiline {
            budget.saturating_sub(2).max(1)
        } else {
            BUSY_DRAFT_MAX_ROWS.min(budget)
        };
        let mut cursor = None;
        let width_cells = usize::from(width.max(1));
        let status_inset = super::ui::design::conversation_rail_inset(width);
        let status_room = width_cells.saturating_sub(status_inset);
        let status = self
            .status
            .as_deref()
            .filter(|status| !status.is_empty())
            .map(|status| {
                let queue_status = status.starts_with("Queued for next turn:")
                    || status.starts_with("queue full")
                    || status.starts_with("already queued");
                let prefix = if queue_status { "↳ " } else { "" };
                let available = status_room.saturating_sub(super::band_width(prefix));
                format!(
                    "{}{}{}",
                    " ".repeat(status_inset),
                    prefix,
                    super::truncate_to_width(status, available)
                )
            });
        let minimum_text_rows = if self.multiline { max_rows.min(2) } else { 1 };
        let hint_rows = usize::from(self.multiline && max_rows > minimum_text_rows);
        let status_rows = if suggestion_count == 0
            && status.is_some()
            && max_rows > minimum_text_rows + hint_rows
        {
            1
        } else {
            0
        };
        let mut rows = Vec::new();
        let content_inset = if framed {
            super::ui::design::conversation_rail_inset(width as u16)
        } else {
            super::ui::design::composer_outer_inset(width as u16)
        };
        if hint_rows > 0 {
            let available = width_cells.saturating_sub(content_inset).max(1);
            rows.push(format!(
                "{}{}",
                " ".repeat(content_inset),
                multiline::hint(available)
            ));
        }
        if let Some(status) = status.filter(|_| status_rows > 0) {
            rows.push(status);
        }
        // The busy draft uses the same marker as the idle composer
        // (`❯` + NBSP), so the input line does not change shape when a turn
        // starts or ends. `input_prefix` already encodes the narrow-terminal
        // case (no marker below five columns).
        let marker = super::ui::composer_input_prefix(width, true);
        let continuation = super::ui::composer_continuation_prefix(width, true);
        let marker_width = super::band_width(&marker);
        let theme = super::theme::current();
        let input_row = |row: String| {
            if framed && width >= 40 {
                super::ui::composer_frame_input(ratatui::text::Line::from(row), width, &theme)
                    .to_string()
            } else {
                row
            }
        };
        if self.text.is_empty() {
            cursor = Some((
                (marker_width
                    + if framed {
                        super::ui::design::composer_frame_offset(width)
                    } else {
                        0
                    }) as u16,
                rows.len(),
            ));
            rows.push(input_row(marker));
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
            for index in end.saturating_sub(text_rows)..end {
                let prefix = if index == 0 {
                    marker.as_str()
                } else {
                    continuation.as_str()
                };
                if index == caret_row {
                    // `caret_col` is a display-cell offset, so the marker must
                    // be measured in cells too: `❯` + NBSP is two cells but
                    // five UTF-8 bytes.
                    let column = (super::band_width(prefix)
                        + caret_col
                        + if framed {
                            super::ui::design::composer_frame_offset(width)
                        } else {
                            0
                        })
                    .min(usize::from(width.saturating_sub(1)));
                    cursor = Some((column as u16, rows.len()));
                }
                rows.push(input_row(format!("{prefix}{}", measured.line_text(index))));
            }
        }
        if suggestion_count > 0 {
            let available = width_cells.saturating_sub(content_inset);
            // Reserve room for the answer and frame on tall screens. Even a
            // two-row editor can still show the active choice under its caret.
            let free = budget.saturating_sub(rows.len());
            let visible = suggestion_count
                .min(free.saturating_sub(3).max(1))
                .min(free);
            let start = self
                .selected_suggestion
                .map_or(0, |index| (index + 1).saturating_sub(visible));
            for (index, suggestion) in self
                .suggestions
                .iter()
                .enumerate()
                .skip(start)
                .take(visible)
            {
                let marker = if self.selected_suggestion == Some(index) {
                    "› "
                } else {
                    "  "
                };
                let text = format!(
                    "{marker}{}  {}",
                    suggestion.display_text, suggestion.description
                );
                rows.push(format!(
                    "{}{}",
                    " ".repeat(content_inset),
                    super::truncate_to_width(&text, available)
                ));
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
/// last status line carries over unless saving history fails.
pub(crate) fn apply_fold(state: &mut InteractiveState, folded: BusyFold) -> Vec<(String, String)> {
    let BusyFold {
        draft,
        caret,
        suggestions,
        selected_suggestion,
        multiline,
        flags,
        pasted_contents,
        commits,
        committed_pastes,
        local_command_history,
        status,
        interrupted,
        right_click_selection_cleanup,
    } = folded;
    if right_click_selection_cleanup {
        state.finish_right_click_selection();
    }
    if let Some(status) = status {
        state.status = Some(status);
    }
    for (index, text) in commits.into_iter().enumerate() {
        // Parity with `InteractiveState::submit`'s history push, replayed
        // through the real store now that the main thread owns the writer.
        let pasted = committed_pastes.get(index).cloned().unwrap_or_default();
        if let Err(error) = state.history.push_with_pastes(&text, &pasted) {
            state.status = Some(format!("history not saved: {error:#}"));
        }
    }
    let pending = local_commands_for_persistence(local_command_history);
    if interrupted && state.status.is_none() {
        state.status = Some("turn interrupted - queued prompts kept".into());
    }
    if state.multiline.active() || state.input.row_count() != 1 || !state.input.is_empty() {
        return pending;
    }
    if multiline.active() || !draft.is_empty() {
        state.input.set_text(&draft);
        state.input.set_offset(caret);
        state.multiline = multiline;
        state.pasted_contents = pasted_contents;
        state.advance_paste_id();
        // Keep the focused command across the reader handoff. The next idle
        // refresh validates the names against the live catalog before Enter.
        state.set_suggestions(suggestions);
        state.selected_suggestion = selected_suggestion;
        state.dismissed_suggestion = None;
        if !flags.literal {
            state.maybe_truncate_input_to_placeholder();
        }
        state.busy_draft = flags;
    }
    pending
}

#[cfg(test)]
mod draft_layout_tests {
    use super::*;

    fn fold_queued_prompt(path: &std::path::Path, cancel: bool) -> InteractiveState {
        let mut history = crate::tty::HistoryStore::in_memory("fixture", None);
        history.path = Some(path.to_owned());
        let mut state = InteractiveState::with_history(history, (80, 24));
        let mut keyboard = BusyKeyboard::new(state.queue.clone());
        keyboard.handle(InputEvent::Paste("follow up".into()), true);
        assert_eq!(
            keyboard.handle(InputEvent::Submit, true),
            BusyKeyAction::Queued("follow up".into())
        );
        if cancel {
            keyboard.handle(InputEvent::Paste("draft".into()), true);
            assert_eq!(
                keyboard.handle(InputEvent::Cancel, true),
                BusyKeyAction::Interrupt
            );
        }

        assert!(apply_fold(&mut state, keyboard.into_fold()).is_empty());
        assert_eq!(state.queue.len(), 1);
        assert_eq!(state.queue.snapshot()[0].value.extract_text(), "follow up");
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history.entries()[0].display, "follow up");
        assert_eq!(state.input.text(), if cancel { "draft" } else { "" });
        state
    }

    #[test]
    fn busy_fold_keeps_queue_notice_after_saving_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let state = fold_queued_prompt(&path, false);
        assert_eq!(
            state.status.as_deref(),
            Some("Queued for next turn: follow up")
        );
        assert_eq!(
            crate::tty::read_history(&path, "fixture", None),
            state.history.entries()
        );
    }

    #[test]
    fn busy_fold_keeps_interrupt_notice_and_draft_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let state = fold_queued_prompt(&dir.path().join("history.jsonl"), true);
        assert_eq!(state.status.as_deref(), Some("interrupting..."));
    }

    #[test]
    fn busy_fold_history_failure_takes_priority_over_queue_and_cancel_notices() {
        let dir = tempfile::tempdir().unwrap();
        // An existing directory cannot be opened as a history file.
        for cancel in [false, true] {
            let state = fold_queued_prompt(dir.path(), cancel);
            let status = state.status.as_deref().unwrap();
            assert!(status.starts_with("history not saved:"), "{status}");
        }
    }

    #[test]
    fn busy_reader_keeps_ownership_only_when_no_modal_is_active() {
        assert!(reader_owns_next_event(true, 0));
        assert!(!reader_owns_next_event(true, 1));
        assert!(!reader_owns_next_event(false, 0));
    }

    #[test]
    fn busy_reader_returns_none_without_consuming_an_event_when_modal_owns_input() {
        let result = read_owned_busy_event_with(
            || false,
            || {
                panic!("event reader must not be called while a modal owns input");
            },
        );
        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn local_command_persistence_is_independent_of_tui_display_commit() {
        let commands = vec![
            (
                "/effort max".to_owned(),
                "set for next request".to_owned(),
                true,
            ),
            ("/bypass on".to_owned(), "enabled".to_owned(), false),
        ];
        assert_eq!(
            local_commands_for_persistence(commands),
            vec![
                ("/effort max".to_owned(), "set for next request".to_owned()),
                ("/bypass on".to_owned(), "enabled".to_owned()),
            ]
        );
    }

    #[test]
    fn busy_local_effort_command_returns_a_visible_command_result() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        keyboard.live = Some(super::super::LiveControls::new(
            crate::permissions::PermissionMode::Default,
            false,
            true,
        ));
        for character in "/effort max".chars() {
            keyboard.handle(InputEvent::Char(character), true);
        }

        let action = keyboard.handle(InputEvent::Submit, true);
        let BusyKeyAction::LocalCommand {
            command,
            result,
            mode,
            ..
        } = action
        else {
            panic!("busy /effort should be handled locally");
        };
        assert_eq!(command, "/effort max");
        assert!(result.contains("max"));
        assert_eq!(mode, None);
        assert!(keyboard.input().is_empty());
        assert!(keyboard.queue.snapshot().is_empty());
        let folded = keyboard.into_fold();
        assert_eq!(folded.commits, vec![command.clone()]);
        assert_eq!(folded.local_command_history, vec![(command, result, false)]);
    }

    #[test]
    fn busy_empty_local_panel_commands_clear_draft_and_typeahead() {
        for (text, expected) in [
            ("/help", LocalPanelRequest::Help),
            ("/effort", LocalPanelRequest::Effort),
            ("/status", LocalPanelRequest::Status),
            ("/model", LocalPanelRequest::Model),
        ] {
            let mut keyboard = BusyKeyboard::new(TurnQueue::default());
            keyboard.set_command_catalog(vec![crate::command_registry::DiscoveredCommand {
                name: text.trim_start_matches('/').to_owned(),
                aliases: Vec::new(),
                description: "local panel".to_owned(),
                source: "builtin".to_owned(),
                kind: crate::commands::CommandType::Local,
                availability: crate::command_registry::Availability::Ready,
                argument_hint: None,
            }]);
            for character in text.chars() {
                keyboard.handle(InputEvent::Char(character), true);
            }
            assert!(!keyboard.suggestions.is_empty());

            assert_eq!(
                keyboard.handle(InputEvent::Submit, true),
                BusyKeyAction::LocalPanel(expected)
            );
            assert!(keyboard.input().is_empty());
            assert!(keyboard.suggestions.is_empty());
            assert_eq!(keyboard.commits(), &[text.to_owned()]);
            assert!(keyboard.queue.snapshot().is_empty());
        }
    }

    #[test]
    fn busy_slash_queued_review_preserves_tab_and_enter_on_help() {
        for (draft, tab) in [("/hel", true), ("/help", false)] {
            let (mut state, mut keyboard) = resume_review(draft.chars().map(InputEvent::Char));
            if tab {
                keyboard.handle(InputEvent::Tab, true);
                assert_eq!(keyboard.input().text(), "/help ");
            } else {
                assert_eq!(
                    keyboard.handle(InputEvent::Submit, true),
                    BusyKeyAction::LocalPanel(LocalPanelRequest::Help)
                );
            }
            apply_fold(&mut state, keyboard.into_fold());
            assert_eq!(state.input.text(), if tab { "/help " } else { "" });
            assert!(state.queue.is_empty());
            assert_eq!(state.history.len(), if tab { 1 } else { 2 });
        }
    }

    fn resume_review(
        events: impl IntoIterator<Item = InputEvent>,
    ) -> (InteractiveState, BusyKeyboard) {
        let mut state = InteractiveState::with_history(
            crate::tty::HistoryStore::in_memory("queued-review", None),
            (112, 35),
        );
        let catalog = crate::slash::suggestions("/").unwrap();
        let mut keyboard = BusyKeyboard::new(state.queue.clone());
        keyboard.set_command_catalog(catalog.clone());
        for ch in "/review 42".chars() {
            keyboard.handle(InputEvent::Char(ch), true);
        }
        assert_eq!(
            keyboard.handle(InputEvent::Submit, true),
            BusyKeyAction::Queued("/review 42".into())
        );
        for event in events {
            keyboard.handle(event, true);
        }
        apply_fold(&mut state, keyboard.into_fold());
        let command = state.take_queued_host_command().unwrap();
        assert_eq!(command.value.extract_text(), "/review 42");
        let mut keyboard = BusyKeyboard::take_draft(&mut state);
        keyboard.set_command_catalog(catalog);
        assert!(state.input.is_empty());
        assert!(state.suggestions.is_empty());
        (state, keyboard)
    }

    #[test]
    fn busy_slash_queued_review_keeps_edits_to_plain_and_empty_drafts() {
        for draft in ["first", ""] {
            let (mut state, mut keyboard) = resume_review(draft.chars().map(InputEvent::Char));
            assert!(keyboard.status.is_none());
            keyboard.handle(InputEvent::Char('!'), true);
            apply_fold(&mut state, keyboard.into_fold());
            assert_eq!(state.input.text(), format!("{draft}!"));
            assert_eq!(state.history.len(), 1);
        }
    }

    #[test]
    fn busy_slash_queued_review_returns_unstarted_draft_with_its_caret() {
        let (mut state, keyboard) =
            resume_review([InputEvent::Paste("/help\nnotes".into()), InputEvent::Left]);
        assert!(keyboard.literal_draft);
        assert!(keyboard.suggestions.is_empty());
        apply_fold(&mut state, keyboard.into_fold());
        assert_eq!(state.input.text(), "/help\nnotes");
        assert_eq!(state.input.offset(), 10);
        assert_eq!(state.history.len(), 1);
        assert!(state.queue.is_empty());
    }

    #[test]
    fn busy_slash_queued_review_keeps_a_multiline_paste_literal_after_escape() {
        let (state, mut keyboard) = resume_review([
            InputEvent::ToggleMultiline,
            InputEvent::Paste("/help".into()),
            InputEvent::Cancel,
        ]);
        assert!(keyboard.suggestions.is_empty());
        assert_eq!(
            keyboard.handle(InputEvent::Submit, true),
            BusyKeyAction::Queued("/help".into())
        );
        assert_eq!(state.queue.snapshot()[0].skip_slash_commands, Some(true));
    }

    #[test]
    fn busy_slash_typing_follows_best_match_before_tab_or_enter() {
        let catalog = crate::slash::suggestions("/").unwrap();
        for (typed, complete) in [("/statu", true), ("/status", false)] {
            let mut keyboard = BusyKeyboard::new(TurnQueue::default());
            keyboard.set_command_catalog(catalog.clone());
            for character in typed.chars() {
                keyboard.handle(InputEvent::Char(character), true);
            }
            assert_eq!(keyboard.suggestions[0].name, "status");
            assert_eq!(keyboard.selected_suggestion, Some(0), "{typed}");
            if complete {
                keyboard.handle(InputEvent::Tab, true);
                assert_eq!(keyboard.input().text(), "/status ");
            }
            assert_eq!(
                keyboard.handle(InputEvent::Submit, true),
                BusyKeyAction::LocalPanel(LocalPanelRequest::Status)
            );
            assert!(keyboard.queue.snapshot().is_empty());
        }
    }

    #[test]
    fn busy_slash_menu_scrolls_through_the_catalog_and_keeps_focus_on_handoff() {
        let mut state = InteractiveState::with_history(
            crate::tty::HistoryStore::in_memory("busy-slash", None),
            (112, 35),
        );
        let mut keyboard = BusyKeyboard::new(state.queue.clone());
        let catalog: Vec<_> = (0..12)
            .map(|index| crate::command_registry::DiscoveredCommand {
                name: format!("fixture-{index:02}"),
                aliases: Vec::new(),
                description: "Fixture".into(),
                source: "builtin".into(),
                kind: crate::commands::CommandType::Local,
                availability: crate::command_registry::Availability::Ready,
                argument_hint: None,
            })
            .collect();
        keyboard.set_command_catalog(catalog.clone());
        keyboard.handle(InputEvent::Char('/'), true);
        assert_eq!(keyboard.suggestions.len(), 12);
        for event in [InputEvent::Up, InputEvent::Down, InputEvent::Down] {
            keyboard.handle(event, true);
            let snapshot = keyboard.draft_snapshot();
            let selected = &snapshot.suggestions[snapshot.selected_suggestion.unwrap()];
            for (width, budget, count) in [(112, 35, 6), (42, 2, 1)] {
                let (rows, caret) = snapshot.layout_with_budget(width, budget, true);
                assert_eq!(rows.len(), count + 1);
                assert_eq!(caret.unwrap().1, 0);
                let focused = format!("› {}", selected.display_text);
                assert!(rows.iter().any(|row| row.contains(&focused)), "{rows:?}");
            }
        }
        assert_eq!(keyboard.selected_suggestion, Some(1));
        let selected = keyboard.suggestions[1].display_text.clone();
        apply_fold(&mut state, keyboard.into_fold());
        super::super::refresh_suggestions(
            &mut state,
            &|prefix| {
                Ok(crate::command_registry::suggestions_from_catalog(
                    &catalog, prefix,
                ))
            },
            |_| Vec::new(),
        )
        .unwrap();
        assert_eq!(state.selected_suggestion, Some(1));
        assert_eq!(
            state.apply(InputEvent::Submit, Instant::now()),
            super::super::InteractiveOutcome::Submit(selected)
        );
    }

    #[test]
    fn busy_effort_edits_apply_to_the_next_request_in_order() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        let live = super::super::LiveControls::new(
            crate::permissions::PermissionMode::Default,
            false,
            true,
        );
        keyboard.live = Some(live.clone());
        for (command, expected) in [("/effort high", Some("high")), ("/effort auto", None)] {
            for character in command.chars() {
                keyboard.handle(InputEvent::Char(character), true);
            }
            assert!(matches!(
                keyboard.handle(InputEvent::Submit, true),
                BusyKeyAction::LocalCommand { .. }
            ));
            let mut options = crate::api::RichOptions::default();
            assert!(live.effort.apply_to_new_child(&mut options));
            assert_eq!(options.reasoning_effort.as_deref(), expected);
        }
        assert!(keyboard.queue.snapshot().is_empty());
    }

    #[test]
    fn busy_shift_tab_cycles_permission_mode_in_multiline_draft() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        keyboard.live = Some(super::super::LiveControls::new(
            crate::permissions::PermissionMode::Default,
            false,
            true,
        ));
        keyboard.handle(InputEvent::ToggleMultiline, true);
        let mapped = keyboard.map_key(&KeyEvent::new(
            crossterm::event::KeyCode::BackTab,
            crossterm::event::KeyModifiers::SHIFT,
        ));
        assert_eq!(mapped, InputEvent::CycleMode);

        let action = keyboard.handle(InputEvent::CycleMode, true);

        assert!(matches!(
            action,
            BusyKeyAction::ModeChanged(crate::permissions::PermissionMode::AcceptEdits)
        ));
    }

    #[test]
    fn busy_local_bypass_command_records_its_result_and_mode_change() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        keyboard.live = Some(super::super::LiveControls::new(
            crate::permissions::PermissionMode::Default,
            false,
            true,
        ));
        for character in "/bypass on".chars() {
            keyboard.handle(InputEvent::Char(character), true);
        }
        let action = keyboard.handle(InputEvent::Submit, true);
        let BusyKeyAction::LocalCommand {
            command,
            result,
            mode,
            ..
        } = action
        else {
            panic!("busy /bypass should be handled locally");
        };
        assert_eq!(command, "/bypass on");
        assert_eq!(result, "Bypass permissions enabled");
        assert_eq!(
            mode,
            Some(crate::permissions::PermissionMode::BypassPermissions)
        );
        assert!(keyboard.queue.snapshot().is_empty());
        let folded = keyboard.into_fold();
        assert_eq!(folded.commits, vec![command.clone()]);
        assert_eq!(folded.local_command_history, vec![(command, result, false)]);
    }

    #[test]
    fn busy_slash_prompt_is_visible_as_queued_status_and_runs_later() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        for character in "/review".chars() {
            keyboard.handle(InputEvent::Char(character), true);
        }

        let action = keyboard.handle(InputEvent::Submit, true);
        let BusyKeyAction::Queued(command) = action else {
            panic!("prompt command should queue for the next turn");
        };
        assert_eq!(command, "/review");
        let rendered = keyboard.draft_snapshot();
        assert!(rendered.status.as_deref().unwrap().contains("/review"));
        let queued = keyboard.queue.snapshot();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].value.extract_text(), "/review");
    }

    #[test]
    fn busy_slash_typeahead_filters_and_tab_accepts_a_command() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        keyboard.set_command_catalog(vec![crate::command_registry::DiscoveredCommand {
            name: "effort".to_owned(),
            aliases: Vec::new(),
            description: "Set effort level".to_owned(),
            source: "builtin".to_owned(),
            kind: crate::commands::CommandType::Local,
            availability: crate::command_registry::Availability::Ready,
            argument_hint: None,
        }]);
        for character in "/e".chars() {
            keyboard.handle(InputEvent::Char(character), true);
        }
        let snapshot = keyboard.draft_snapshot();
        assert_eq!(snapshot.suggestions.len(), 1);
        let (rows, caret) = snapshot.layout_with_budget(80, 4, false);
        assert!(rows[0].contains("/e"));
        assert!(rows.iter().any(|row| row.contains("/effort")));
        assert_eq!(caret, Some((4, 0)));

        keyboard.handle(InputEvent::Tab, true);
        assert_eq!(keyboard.input().text(), "/effort ");
        assert!(keyboard.suggestions.is_empty());
    }

    #[test]
    fn busy_suggestion_rows_share_the_framed_composer_rail() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        keyboard.set_command_catalog(vec![crate::command_registry::DiscoveredCommand {
            name: "effort".to_owned(),
            aliases: Vec::new(),
            description: "Set effort level".to_owned(),
            source: "builtin".to_owned(),
            kind: crate::commands::CommandType::Local,
            availability: crate::command_registry::Availability::Ready,
            argument_hint: None,
        }]);
        for character in "/e".chars() {
            keyboard.handle(InputEvent::Char(character), true);
        }

        let (framed, _) = keyboard.draft_snapshot().layout_with_budget(100, 4, true);
        let (standalone, _) = keyboard.draft_snapshot().layout_with_budget(100, 4, false);
        let framed_suggestion = framed
            .iter()
            .find(|row| row.contains("/effort"))
            .expect("busy slash suggestion");
        let standalone_suggestion = standalone
            .iter()
            .find(|row| row.contains("/effort"))
            .expect("standalone slash suggestion");
        let rail = super::super::ui::design::conversation_rail_inset(100);
        assert!(framed_suggestion.starts_with(&format!("{}› ", " ".repeat(rail))));
        assert!(standalone_suggestion.starts_with("› "));
    }

    #[test]
    fn busy_enter_on_selected_slash_suggestion_queues_command() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        keyboard.set_command_catalog(vec![crate::command_registry::DiscoveredCommand {
            name: "review".to_owned(),
            aliases: Vec::new(),
            description: "Review the current changes".to_owned(),
            source: "builtin".to_owned(),
            kind: crate::commands::CommandType::Prompt,
            availability: crate::command_registry::Availability::Ready,
            argument_hint: None,
        }]);
        for character in "/rev".chars() {
            keyboard.handle(InputEvent::Char(character), true);
        }
        let action = keyboard.handle(InputEvent::Submit, true);
        assert_eq!(action, BusyKeyAction::Queued("/review".into()));
        assert!(
            keyboard
                .draft_snapshot()
                .status
                .as_deref()
                .unwrap()
                .contains("/review")
        );
        assert_eq!(keyboard.queue.snapshot()[0].value.extract_text(), "/review");
    }

    #[test]
    fn busy_slash_filter_keeps_the_selected_command_and_enter_queues_it() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        // A three-character query has zero edits in the shared fuzzy matcher.
        // A longer common prefix also keeps names missing the final 'b'.
        keyboard.set_command_catalog(
            ["x-alpha", "x-bravo", "x-brown", "x-charlie"]
                .into_iter()
                .map(|name| crate::command_registry::DiscoveredCommand {
                    name: name.into(),
                    aliases: Vec::new(),
                    description: "Fixture command".into(),
                    source: "builtin".into(),
                    kind: crate::commands::CommandType::Prompt,
                    availability: crate::command_registry::Availability::Ready,
                    argument_hint: None,
                })
                .collect(),
        );

        for character in "/x-".chars() {
            keyboard.handle(InputEvent::Char(character), true);
        }
        keyboard.handle(InputEvent::Down, true);
        keyboard.handle(InputEvent::Down, true);
        assert_eq!(
            keyboard.suggestions[keyboard.selected_suggestion.unwrap()].name,
            "x-brown"
        );

        keyboard.handle(InputEvent::Char('b'), true);
        assert_eq!(
            keyboard
                .suggestions
                .iter()
                .map(|suggestion| suggestion.name.as_str())
                .collect::<Vec<_>>(),
            ["x-bravo", "x-brown"]
        );
        assert_eq!(
            keyboard.suggestions[keyboard.selected_suggestion.unwrap()].name,
            "x-brown"
        );

        assert_eq!(
            keyboard.handle(InputEvent::Submit, true),
            BusyKeyAction::Queued("/x-brown".into())
        );
        assert_eq!(
            keyboard.queue.snapshot()[0].value.extract_text(),
            "/x-brown"
        );
    }

    #[test]
    fn busy_slash_typeahead_uses_the_shared_command_registry() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        keyboard.set_command_catalog(vec![
            crate::command_registry::DiscoveredCommand {
                name: "export".into(),
                aliases: Vec::new(),
                description: "Export a file".into(),
                source: "builtin".into(),
                kind: crate::commands::CommandType::Local,
                availability: crate::command_registry::Availability::Ready,
                argument_hint: None,
            },
            crate::command_registry::DiscoveredCommand {
                name: "update-config".into(),
                aliases: Vec::new(),
                description: "Update configuration".into(),
                source: "builtin".into(),
                kind: crate::commands::CommandType::Local,
                availability: crate::command_registry::Availability::Ready,
                argument_hint: None,
            },
        ]);
        for character in "/fi".chars() {
            keyboard.handle(InputEvent::Char(character), true);
        }
        assert!(!keyboard.suggestions.is_empty());
        assert!(keyboard.suggestions.iter().any(|row| row.name == "export"));
    }

    #[test]
    fn busy_status_without_arguments_opens_a_local_panel() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        for character in "/status".chars() {
            keyboard.handle(InputEvent::Char(character), true);
        }
        assert_eq!(
            keyboard.handle(InputEvent::Submit, true),
            BusyKeyAction::LocalPanel(LocalPanelRequest::Status)
        );
        assert!(keyboard.queue.snapshot().is_empty());
    }

    #[test]
    fn busy_status_with_arguments_remains_queued_for_the_host() {
        let mut keyboard = BusyKeyboard::new(TurnQueue::default());
        for character in "/status details".chars() {
            keyboard.handle(InputEvent::Char(character), true);
        }
        assert_eq!(
            keyboard.handle(InputEvent::Submit, true),
            BusyKeyAction::Queued("/status details".into())
        );
        let queued = keyboard.queue.snapshot();
        assert_eq!(queued.len(), 1);
        assert!(crate::command_queue::is_host_command(&queued[0]));
    }

    #[test]
    fn busy_status_never_replaces_the_composer_when_one_row_is_available() {
        let snapshot = DraftSnapshot {
            caret: 0,
            text: String::new(),
            status: Some("/effort max · set for next request".into()),
            multiline: false,
            suggestions: Vec::new(),
            selected_suggestion: None,
        };
        let (rows, caret) = snapshot.layout_with_budget(30, 1, false);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains('❯'));
        assert!(!rows[0].contains("/effort max"));
        assert!(caret.is_some());
    }

    #[test]
    fn busy_draft_prefix_and_caret_follow_composer_geometry_after_resize() {
        for width in [17, 18, 39, 40, 88, 104] {
            let body_width = super::super::input_body_columns_for(width, true);
            let text = "x".repeat(body_width + 2);
            let snapshot = DraftSnapshot {
                caret: text.len(),
                text,
                status: None,
                multiline: false,
                suggestions: Vec::new(),
                selected_suggestion: None,
            };
            let (rows, caret) = snapshot.layout_with_budget(width, 4, true);
            let marker = super::super::ui::composer_input_prefix(width, true);
            let continuation = super::super::ui::composer_continuation_prefix(width, true);

            let border = if width >= 40 { "│" } else { "" };
            let first_marker = format!("{border}{marker}");
            let first_continuation = format!("{border}{continuation}");
            assert!(
                rows[0].starts_with(&first_marker),
                "width={width}, rows={rows:?}"
            );
            assert!(
                rows[1].starts_with(&first_continuation),
                "width={width}, rows={rows:?}"
            );
            if width >= 40 {
                assert!(rows.iter().all(|row| row.ends_with('│')));
            }
            assert!(
                rows.iter()
                    .all(|row| super::super::band_width(row) <= usize::from(width))
            );
            assert_eq!(
                caret,
                Some((
                    (super::super::band_width(&marker)
                        + 2
                        + super::super::ui::design::composer_frame_offset(width))
                        as u16,
                    1
                ),)
            );
        }
    }

    #[test]
    fn busy_multiline_hint_shares_the_framed_composer_rail() {
        let snapshot = DraftSnapshot {
            text: String::new(),
            caret: 0,
            status: None,
            multiline: true,
            suggestions: Vec::new(),
            selected_suggestion: None,
        };
        let (framed, _) = snapshot.layout_with_budget(100, 6, true);
        let (standalone, _) = snapshot.layout_with_budget(100, 6, false);
        let framed_hint = framed
            .iter()
            .find(|row| row.contains("Multiline"))
            .expect("busy multiline hint");
        let standalone_hint = standalone
            .iter()
            .find(|row| row.contains("Multiline"))
            .expect("standalone multiline hint");
        let rail = super::super::ui::design::conversation_rail_inset(100);
        assert!(framed_hint.starts_with(&" ".repeat(rail)));
        assert!(standalone_hint.starts_with("Multiline"));
    }

    #[test]
    fn busy_queue_status_is_one_clipped_row_on_the_composer_rail() {
        let width = 40;
        let snapshot = DraftSnapshot {
            text: "draft text".to_owned(),
            caret: 5,
            status: Some("queue full - prompt kept in the editor while the task continues".into()),
            multiline: false,
            suggestions: Vec::new(),
            selected_suggestion: None,
        };
        let (rows, caret) = snapshot.layout_with_budget(width, 4, true);
        let inset = super::super::ui::design::composer_outer_inset(width);

        assert_eq!(rows.len(), 2, "rows={rows:?}");
        assert!(rows[0].starts_with(&" ".repeat(inset)), "rows={rows:?}");
        assert!(rows[0].contains("queue full"), "rows={rows:?}");
        assert!(
            rows.iter()
                .all(|row| super::super::band_width(row) <= usize::from(width))
        );
        assert_eq!(
            caret.map(|(x, _)| x),
            Some(
                (super::super::band_width(&super::super::ui::composer_input_prefix(width, true))
                    + 5
                    + super::super::ui::design::composer_frame_offset(width))
                    as u16
            )
        );
    }

    #[test]
    fn queued_prompt_status_has_its_own_row_above_the_composer() {
        for width in [40, 80, 120] {
            let status = "Queued for next turn: follow-up text that can be clipped to the rail";
            let snapshot = DraftSnapshot {
                text: String::new(),
                caret: 0,
                status: Some(status.to_owned()),
                multiline: false,
                suggestions: Vec::new(),
                selected_suggestion: None,
            };
            let (rows, caret) = snapshot.layout_with_budget(width, 3, true);
            let inset = super::super::ui::design::conversation_rail_inset(width);

            assert_eq!(rows.len(), 2, "width={width} rows={rows:?}");
            assert!(
                rows[0].starts_with(&format!("{}↳ ", " ".repeat(inset))),
                "{rows:?}"
            );
            assert!(rows[0].contains("Queued for next turn:"), "{rows:?}");
            assert!(
                rows[1].starts_with("│") && rows[1].ends_with("│"),
                "{rows:?}"
            );
            assert!(
                rows.iter()
                    .all(|row| super::super::band_width(row) <= usize::from(width))
            );
            assert_eq!(caret.map(|(_, row)| row), Some(1));
        }
    }

    #[test]
    fn busy_keyboard_snapshot_keeps_the_editor_visible_across_small_budgets_and_resizes() {
        use crate::tty::{HistoryStore, InteractiveState, LiveBand, TurnFrame, ui};

        let now = std::time::Instant::now();
        let text = "保留中文输入🙂 and follow-up text ".repeat(5);
        for multiline in [false, true] {
            let mut keyboard = BusyKeyboard::new(TurnQueue::default());
            keyboard.handle(InputEvent::Paste(text.clone()), true);
            if multiline {
                keyboard.handle(InputEvent::ToggleMultiline, true);
            }
            for width in [120, 39, 40, 17, 18, 88] {
                keyboard.handle(InputEvent::Resize(width, 30), true);
                keyboard.status = Some("queue full - prompt kept in the editor".to_owned());
                let snapshot = keyboard.draft_snapshot();
                assert_eq!(snapshot.text, text);
                assert_eq!(snapshot.multiline, multiline);
                let mut state = InteractiveState::with_history(
                    HistoryStore::in_memory(
                        "busy-snapshot-handoff",
                        Some("busy-snapshot-handoff".to_owned()),
                    ),
                    (width, 30),
                );
                state.chrome = true;
                let rendered = ui::render(&state, width, now);
                let rows = ui::plain_rows(&rendered.buffer);
                let prompt_row = usize::from(rendered.caret.expect("idle editor caret").1);
                let editor_start = if width >= 40 {
                    prompt_row - 1
                } else {
                    prompt_row
                };
                let editor_end = if width >= 40 {
                    prompt_row + 2
                } else {
                    prompt_row + 1
                };
                let tail = rows[editor_start..editor_end].to_vec();
                let frame = TurnFrame {
                    show_status: false,
                    tip: None,
                    spinner: 0,
                    verb: "Thinking".to_owned(),
                    started_at: now,
                    ticked_at: now,
                };
                for budget in [0, 1, 2, 3, 4, 6, 12] {
                    let mut band = LiveBand::with_rows(width, budget);
                    band.composer = Some((frame.clone(), Vec::new()));
                    band.tail = tail.clone();
                    let (draft, caret) = snapshot.layout_with_budget(width, budget, true);
                    band.draft = draft;
                    band.draft_caret = caret;
                    band.draft_multiline = multiline;

                    let rendered = band.block_parts();
                    assert!(
                        rendered.rows.len() <= budget,
                        "width={width}, budget={budget}"
                    );
                    assert!(
                        rendered
                            .rows
                            .iter()
                            .all(|row| row.width() <= usize::from(width)),
                        "width={width}, budget={budget}, rows={:?}",
                        rendered.rows
                    );
                    if budget == 0 {
                        assert_eq!(rendered.caret, None);
                        continue;
                    }
                    let (column, row) = rendered.caret.expect("busy draft caret");
                    assert!(column < width);
                    assert!(row < rendered.rows.len());
                    if width >= 40 {
                        let input = rendered.rows[row].to_string();
                        assert!(input.starts_with('│') && input.ends_with('│'), "{input:?}");
                    }
                    if width >= 40 && budget >= 6 {
                        assert_eq!(
                            rendered
                                .rows
                                .iter()
                                .filter(|row| row.to_string().starts_with('╭'))
                                .count(),
                            1
                        );
                        assert_eq!(
                            rendered
                                .rows
                                .iter()
                                .filter(|row| row.to_string().starts_with('╰'))
                                .count(),
                            1
                        );
                    }
                }
            }
        }
    }
}
