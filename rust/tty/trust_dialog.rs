//! Legacy's workspace-trust dialog — `src/components/TrustDialog/TrustDialog.tsx`
//! (290 lines) with its helper `utils.ts`.
//!
//! This is the FIRST-RUN gate: `config::resolve_workspace_trust`
//! (`config.rs:3897-3927`) decides whether it is needed and returns
//! [`crate::config::TrustOutcome::NeedsPrompt`]; this module renders it and
//! reports which of the three exits the user took. Persistence is the caller's
//! job on purpose — legacy decides where acceptance is recorded from
//! `is_home_dir` (`TrustDialog.tsx:174-178`), and that decision belongs beside
//! the config writer, not here.
//!
//! Every string below is legacy's, verbatim, including the hint's `·`. The key
//! semantics are legacy's too, and one of them is easy to get wrong: **Esc and
//! "No, exit" are NOT the same outcome.** `onChange('exit')` and the
//! Ctrl-C-twice path call `gracefulShutdownSync(1)`; the `confirm:no` keybinding
//! (Esc) calls `gracefulShutdownSync(0)` (`TrustDialog.tsx:157-160`,
//! `:188-198`). [`TrustAnswer`] keeps them apart so the caller cannot collapse
//! the exit codes.
//!
//! NOT replicated, stated rather than implied: the `PermissionDialog` box chrome
//! (border, colour, padding) is this port's dialog idiom rather than legacy's
//! component; the `Security guide` `Link` renders as text because this port emits
//! no OSC 8 hyperlinks (a documented, port-wide limitation), so the URL is
//! displayed beside it rather than being clickable; and the two telemetry events
//! the dialog logs (`tengu_trust_dialog_shown`, `tengu_trust_dialog_accept`) are
//! not sent, since this port's analytics layer is a separate surface.

use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::text::{Line, Span};

/// The dialog's title (`TrustDialog.tsx:257`, `title="Accessing workspace:"`).
pub const TRUST_TITLE: &str = "Accessing workspace:";
/// The first body line, verbatim (`:208`). The apostrophe is ASCII: legacy
/// writes it as `{"'"}` to get past the JSX text rules.
pub const TRUST_BODY: &str = "Quick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source project, or work from your team). If not, take a moment to review what's in this folder first.";
/// The second body line, verbatim (`:209`).
pub const TRUST_CAPABILITY: &str = "Claude Code'll be able to read, edit, and execute files here.";
/// The link's text (`:220`).
pub const TRUST_LINK_TEXT: &str = "Security guide";
/// The link's target (`:220`). Shown beside the text because this port emits no
/// OSC 8 hyperlinks.
pub const TRUST_LINK_URL: &str = "https://code.claude.com/docs/en/security";
/// The option labels, in legacy's order (`:227-233`).
pub const TRUST_OPTIONS: [&str; 2] = ["Yes, I trust this folder", "No, exit"];
/// The idle hint (`:248`).
pub const TRUST_HINT: &str = "Enter to confirm · Esc to cancel";
/// Legacy's `DOUBLE_PRESS_TIMEOUT_MS` (`src/hooks/useDoublePress.ts:6`): the
/// second Ctrl-C has to land within this window; a later press is a fresh
/// first press that re-arms instead of exiting.
const DOUBLE_PRESS_TIMEOUT: Duration = Duration::from_millis(800);
/// The marker this port uses for a focused row, as the prompt does.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const POINTER: &str = "❯";

/// How the user left the trust dialog.
///
/// Three variants because legacy has three exits with TWO different statuses:
/// the accept path continues, `No, exit`/`onCancel`/Ctrl-C exit 1, and the
/// `confirm:no` binding exits 0. Returning one "declined" variant would lose
/// that, which is exactly the kind of flattening this port has been burned by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustAnswer {
    /// `enable_all` — "Yes, I trust this folder" (`:157-180`). The caller writes
    /// session trust or the persisted project key; see the module note.
    Accept,
    /// "No, exit" or `Select`'s `onCancel`, both `gracefulShutdownSync(1)`
    /// (`:157-160`, `:240`), and the Ctrl-C-twice path (`:269-271`).
    Exit,
    /// The `confirm:no` keybinding — Esc — `gracefulShutdownSync(0)`
    /// (`:198`, `:266-268`).
    Cancel,
}

/// The dialog's state: which option is focused, the directory being trusted, and
/// whether a first Ctrl-C has been seen.
pub struct TrustDialog {
    cwd: String,
    selected: usize,
    /// When the first Ctrl-C armed "press again to exit". `None` once the
    /// 800 ms window lapses; the render and [`Self::interrupt_pending`] both
    /// consult it instead of a boolean that never expires.
    interrupt_armed_at: Option<Instant>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TrustDialog {
    pub fn new(cwd: impl Into<String>) -> Self {
        Self {
            cwd: cwd.into(),
            // `Select` focuses its first option, so the safe choice is under the
            // cursor and Enter never mistrusts by accident.
            selected: 0,
            interrupt_armed_at: None,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Whether the first Ctrl-C is still inside legacy's double-press window.
    pub fn interrupt_pending(&self) -> bool {
        self.interrupt_pending_at(Instant::now())
    }

    fn interrupt_pending_at(&self, now: Instant) -> bool {
        self.interrupt_armed_at
            .is_some_and(|armed| now.saturating_duration_since(armed) <= DOUBLE_PRESS_TIMEOUT)
    }

    /// `useDoublePress` (`src/hooks/useDoublePress.ts:28-64`): a press inside
    /// the window exits; anything else arms a fresh window. A press after the
    /// window is the FIRST press again, not the second.
    fn ctrl_c(&mut self, now: Instant) -> Option<TrustAnswer> {
        if self.interrupt_pending_at(now) {
            self.interrupt_armed_at = None;
            return Some(TrustAnswer::Exit);
        }
        self.interrupt_armed_at = Some(now);
        None
    }

    fn move_selection(&mut self, delta: isize) {
        let count = TRUST_OPTIONS.len() as isize;
        let current = self.selected as isize;
        self.selected = ((current + delta).rem_euclid(count)) as usize;
    }

    fn answer_for(&self, index: usize) -> TrustAnswer {
        if index == 0 {
            TrustAnswer::Accept
        } else {
            TrustAnswer::Exit
        }
    }

    /// One key, one answer. `None` means the dialog stays up.
    ///
    /// The Ctrl-C handling is legacy's: the FIRST Ctrl-C only arms the pending
    /// state, and a second within [`DOUBLE_PRESS_TIMEOUT`] answers
    /// [`TrustAnswer::Exit`]. A later press is a fresh first press, as
    /// `useDoublePress` treats it.
    pub fn handle_key_event(&mut self, key: &KeyEvent) -> Option<TrustAnswer> {
        // Windows delivers a Press and a Release for every key; only the press
        // is a key. Without this a single arrow moves twice.
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            return self.ctrl_c(Instant::now());
        }
        match key.code {
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            // `Select` binds Ctrl-P/Ctrl-N alongside the arrows
            // (`use-select-navigation.ts`, `use-select-input.ts:250-255`).
            KeyCode::Char('p') if control => self.move_selection(-1),
            KeyCode::Char('n') if control => self.move_selection(1),
            // A focused `Select` also answers a typed 1-based index
            // (`use-select-input.ts:258-285`), which is how the two options
            // can be chosen without moving the cursor first.
            KeyCode::Char(digit @ '1'..='2') => {
                let index = digit.to_digit(10).expect("1..=2 is a digit") as usize - 1;
                return Some(self.answer_for(index));
            }
            KeyCode::Enter => return Some(self.answer_for(self.selected)),
            KeyCode::Esc => return Some(TrustAnswer::Cancel),
            _ => {}
        }
        None
    }

    /// The dialog's rows, wrapped to `width`.
    ///
    /// Legacy lays these out in a `Box flexDirection="column" gap={1}
    /// paddingTop={1}` (`:257`), so the gaps between groups are real rows; they
    /// are reproduced rather than collapsed.
    pub fn lines(&self, width: usize) -> Vec<String> {
        self.layout(width).0
    }

    fn layout(&self, width: usize) -> (Vec<String>, usize) {
        let mut rows: Vec<String> = Vec::new();
        rows.push(TRUST_TITLE.to_owned());
        rows.push(String::new());
        // A path is one value: middle-elide it rather than wrapping a long
        // component onto an unindented row that reads like a new field.
        rows.push(super::main_header::truncate_path(self.cwd.as_str(), width));
        rows.push(String::new());
        for row in wrap(TRUST_BODY, width) {
            rows.push(row);
        }
        for row in wrap(TRUST_CAPABILITY, width) {
            rows.push(row);
        }
        rows.push(String::new());
        rows.push(TRUST_LINK_TEXT.to_owned());
        rows.push(super::truncate_to_width(TRUST_LINK_URL, width));
        rows.push(String::new());
        let mut focus = rows.len();
        for (index, option) in TRUST_OPTIONS.iter().enumerate() {
            let selected = index == self.selected;
            if selected {
                focus = rows.len();
            }
            let marker = if selected { "❯ " } else { "  " };
            let room = width.saturating_sub(Span::raw(marker).width());
            let option_rows = wrap(option, room);
            for (row_index, text) in option_rows.into_iter().enumerate() {
                rows.push(format!(
                    "{}{}",
                    if row_index == 0 { marker } else { "  " },
                    text
                ));
            }
        }
        rows.push(String::new());
        rows.push(if self.interrupt_pending() {
            super::truncate_to_width("Press Ctrl-C again to exit", width)
        } else if Span::raw(TRUST_HINT).width() <= width {
            TRUST_HINT.to_owned()
        } else {
            "Enter \u{b7} Esc".to_owned()
        });
        (rows, focus)
    }

    fn render_in(&self, width: u16, height: u16) -> super::ui::Rendered {
        let (lines, focus_row) = self.layout(usize::from(width));
        let lines = lines.into_iter().map(Line::from).collect();
        let frame = super::ui::dialog_frame_with_focus(lines, width, Some(focus_row));
        super::ui::fit_to_viewport(
            frame,
            super::ui::inline_row_limit(height),
            None,
            "PgUp/PgDn",
        )
    }
}

/// Greedy wrap, matching the approval dialog's rule: a word wider than the room
/// is emitted whole and the caller's terminal folds it, rather than this being
/// cut. The dialog's own rows are short except the body paragraph.
fn wrap(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_owned()];
    }
    let mut rows: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;
    for word in text.split(' ') {
        let word_width = Span::raw(word).width();
        if current.is_empty() {
            current.push_str(word);
            current_width = word_width;
        } else if current_width + 1 + word_width <= width {
            current.push(' ');
            current.push_str(word);
            current_width += 1 + word_width;
        } else {
            rows.push(std::mem::take(&mut current));
            current.push_str(word);
            current_width = word_width;
        }
    }
    if !current.is_empty() {
        rows.push(current);
    }
    rows
}

/// Whether this process can receive the keypresses the dialog is built on.
///
/// [`run`] reads crossterm's events from the process's OWN stdin, so this is the
/// one fd whose terminal-ness decides whether a key can ever arrive. It is
/// deliberately NOT legacy's dialog-visibility rule — that one is keyed on stdout
/// (`src/main.tsx:806-809`) and lives beside the gate that decides whether to call
/// `run` at all (`resolve_workspace_trust` answering `Skipped(NonInteractive)`).
/// This is the lower guard: it answers "can this dialog be answered?", not "should
/// it be shown?".
///
/// The failure it prevents is measured, not hypothetical: with stdin redirected,
/// `poll(200ms)` never reports an event and never errors, so the paint loop below
/// `continue`s forever — 66,908 bytes of the same frame in 30 s. crossterm's
/// `read()` cannot report it either, because a non-tty stdin is simply never ready.
fn keypresses_can_arrive() -> bool {
    std::io::stdin().is_terminal()
}

/// The refusal the dialog returns for a stdin that cannot deliver a keypress, or
/// `None` when a real terminal is attached.
///
/// Pure, and split out of [`run`] so BOTH arms are assertable without blocking the
/// test process: driving the refusal through `run` would depend on the suite's own
/// stdin (a `cargo test` from a real terminal is a TTY, so the guard would not
/// fire), and driving the `None` arm through `run` would block on a keypress in
/// every environment. The `None` arm is the security affordance — an attached
/// terminal still paints the dialog and still waits for the human; nothing here
/// answers the prompt on the human's behalf.
fn refusal_for(stdin_is_terminal: bool) -> Option<io::Error> {
    if stdin_is_terminal {
        return None;
    }
    // `Unsupported`, and NOT one of the two negative [`TrustAnswer`]s, on purpose:
    // `Exit` and `Cancel` are legacy's USER answers with their own exit codes
    // (`TrustDialog.tsx:157-160`, `:198`, `:240`), so manufacturing one would let a
    // silent environment decide a security prompt. As an error this reaches
    // `main`'s `codeness:` path (rc=1), the answer this port already gives a
    // non-terminal interactive run (`main.rs`, "interactive mode needs a
    // terminal").
    Some(io::Error::new(
        io::ErrorKind::Unsupported,
        "trust dialog needs a terminal to receive a keypress; use -p for piped input",
    ))
}

/// Paint the dialog and drive it from the terminal.
///
/// Raw mode is enabled here and restored on every exit path, the same contract
/// the approval dialog documents: the host runs its turn loop with raw mode OFF
/// and gets the terminal back exactly as it handed it over.
///
/// Refuses BEFORE taking the terminal into raw mode or printing a single byte when
/// no keypress could reach it — see [`refusal_for`].
pub fn run<W: Write>(out: &mut W, dialog: &mut TrustDialog) -> io::Result<TrustAnswer> {
    run_with_terminal(out, dialog, keypresses_can_arrive())
}

/// [`run`] with the stdin terminal-ness supplied, so the refusal and the
/// no-paint-before-it are testable. A caller that does not know the answer is
/// asking the wrong question: only [`run`], which reads the real stdin, may decide
/// to show this dialog at all.
fn run_with_terminal<W: Write>(
    out: &mut W,
    dialog: &mut TrustDialog,
    stdin_is_terminal: bool,
) -> io::Result<TrustAnswer> {
    if let Some(refusal) = refusal_for(stdin_is_terminal) {
        return Err(refusal);
    }
    super::question_dialog::run_nontext_modal(
        out,
        dialog,
        TrustDialog::render_in,
        |dialog, event| match event {
            Event::Key(key) => dialog.handle_key_event(&key),
            _ => None,
        },
        TrustAnswer::Cancel,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_confirmed_trust_choice_stays_visible_when_the_terminal_is_short() {
        let mut dialog = TrustDialog::new("E:/project");
        for height in [4, 5, 8] {
            let selected = dialog.render_in(22, height);
            let selected = crate::tty::ui::plain_rows(&selected.buffer);
            assert!(
                selected
                    .windows(2)
                    .any(|rows| rows[0] == "❯ Yes, I trust this" && rows[1].trim() == "folder"),
                "{height}: {selected:?}"
            );

            dialog.handle_key_event(&KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
            let rejected = dialog.render_in(22, height);
            let rejected = crate::tty::ui::plain_rows(&rejected.buffer);
            assert!(
                rejected.iter().any(|row| row.contains("❯ No, exit")),
                "{height}: {rejected:?}"
            );
            dialog.handle_key_event(&KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn press(dialog: &mut TrustDialog, code: KeyCode) -> Option<TrustAnswer> {
        dialog.handle_key_event(&key(code))
    }

    #[test]
    fn the_first_option_is_focused_so_enter_accepts() {
        let mut dialog = TrustDialog::new("/tmp/project");
        assert_eq!(dialog.selected(), 0);
        assert_eq!(
            press(&mut dialog, KeyCode::Enter),
            Some(TrustAnswer::Accept)
        );
    }

    /// Esc and "No, exit" are DIFFERENT exits — `gracefulShutdownSync(0)` against
    /// `(1)` — so a single "declined" variant would lose legacy's status code.
    #[test]
    fn esc_cancels_and_the_second_option_exits_are_distinct_answers() {
        let mut dialog = TrustDialog::new("/tmp/project");
        assert_eq!(press(&mut dialog, KeyCode::Esc), Some(TrustAnswer::Cancel));

        let mut dialog = TrustDialog::new("/tmp/project");
        assert_eq!(press(&mut dialog, KeyCode::Down), None);
        assert_eq!(dialog.selected(), 1);
        assert_eq!(press(&mut dialog, KeyCode::Enter), Some(TrustAnswer::Exit));
    }

    #[test]
    fn selection_wraps_in_both_directions_and_a_release_is_not_a_key() {
        let mut dialog = TrustDialog::new("/tmp/project");
        assert_eq!(press(&mut dialog, KeyCode::Up), None);
        assert_eq!(dialog.selected(), 1, "up from the first wraps to the last");
        assert_eq!(press(&mut dialog, KeyCode::Down), None);
        assert_eq!(dialog.selected(), 0, "down from the last wraps back");

        // A key RELEASE must not move the selection: Windows sends one per press,
        // so counting it would move two steps.
        let mut dialog = TrustDialog::new("/tmp/project");
        let mut release = key(KeyCode::Down);
        release.kind = KeyEventKind::Release;
        assert_eq!(dialog.handle_key_event(&release), None);
        assert_eq!(dialog.selected(), 0);
    }

    /// Legacy's focused `Select` answers a typed 1-based index and moves with
    /// Ctrl-P/Ctrl-N as well as the arrows (`use-select-input.ts:250-285`). The
    /// digit path answers directly, so it must not leave the cursor behind.
    #[test]
    fn digits_answer_directly_and_ctrl_p_n_move_the_selection() {
        let mut dialog = TrustDialog::new("/tmp/project");
        assert_eq!(
            press(&mut dialog, KeyCode::Char('2')),
            Some(TrustAnswer::Exit)
        );
        assert_eq!(dialog.selected(), 0, "a digit answers, it does not focus");

        let mut dialog = TrustDialog::new("/tmp/project");
        assert_eq!(
            press(&mut dialog, KeyCode::Char('1')),
            Some(TrustAnswer::Accept)
        );

        let mut dialog = TrustDialog::new("/tmp/project");
        let ctrl_n = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL);
        let ctrl_p = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
        assert_eq!(dialog.handle_key_event(&ctrl_n), None);
        assert_eq!(dialog.selected(), 1);
        assert_eq!(dialog.handle_key_event(&ctrl_p), None);
        assert_eq!(dialog.selected(), 0);
        assert_eq!(dialog.handle_key_event(&ctrl_p), None);
        assert_eq!(dialog.selected(), 1, "Ctrl-P wraps like Up");
    }

    #[test]
    fn ctrl_c_arms_then_exits() {
        let mut dialog = TrustDialog::new("/tmp/project");
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(dialog.handle_key_event(&ctrl_c), None, "first arms");
        assert!(dialog.interrupt_pending());
        assert!(
            dialog
                .lines(80)
                .iter()
                .any(|row| row.contains("Press Ctrl-C again to exit")),
            "the armed state is shown, not silent"
        );
        assert_eq!(
            dialog.handle_key_event(&ctrl_c),
            Some(TrustAnswer::Exit),
            "second exits, with the 1 status legacy uses for this path"
        );
    }

    /// Legacy's window is 800 ms (`useDoublePress.ts:6,28-64`). At 799 ms the
    /// press still exits; at 801 ms it is a fresh first press that re-arms
    /// instead of exiting. A boolean that never expires would exit in both.
    #[test]
    fn the_second_ctrl_c_must_land_inside_the_eight_hundred_millisecond_window() {
        let t0 = Instant::now();
        let mut dialog = TrustDialog::new("/tmp/project");
        assert_eq!(dialog.ctrl_c(t0), None);
        assert!(dialog.interrupt_pending_at(t0 + Duration::from_millis(799)));
        assert_eq!(
            dialog.ctrl_c(t0 + Duration::from_millis(799)),
            Some(TrustAnswer::Exit)
        );

        let mut dialog = TrustDialog::new("/tmp/project");
        assert_eq!(dialog.ctrl_c(t0), None);
        assert!(!dialog.interrupt_pending_at(t0 + Duration::from_millis(801)));
        assert_eq!(dialog.ctrl_c(t0 + Duration::from_millis(801)), None);
        assert!(dialog.interrupt_pending_at(t0 + Duration::from_millis(801)));
    }

    /// `confirm:no` is registered unconditionally in `TrustDialog.tsx:196-202`,
    /// so Esc still cancels — with status 0 — while the second Ctrl-C is
    /// pending. Folding Esc into the armed state would lose that exit code.
    #[test]
    fn esc_after_the_first_ctrl_c_still_cancels_with_the_zero_status() {
        let mut dialog = TrustDialog::new("/tmp/project");
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(dialog.handle_key_event(&ctrl_c), None);
        assert!(dialog.interrupt_pending());
        assert_eq!(press(&mut dialog, KeyCode::Esc), Some(TrustAnswer::Cancel));
    }

    #[test]
    fn the_copy_is_legacy_verbatim() {
        let dialog = TrustDialog::new("/tmp/project");
        // Width chosen wide enough that nothing wraps, so this test is about the
        // COPY. Wrapping is asserted separately below; at 80 columns the body
        // paragraph is three rows and `contains(&TRUST_BODY)` is simply false.
        let rows = dialog.lines(400);
        assert_eq!(rows[0], "Accessing workspace:");
        assert!(rows.contains(&"/tmp/project".to_owned()));
        assert!(rows.contains(&TRUST_BODY.to_owned()), "{rows:?}");
        assert!(rows.contains(&TRUST_CAPABILITY.to_owned()));
        assert!(rows.contains(&TRUST_LINK_TEXT.to_owned()));
        assert!(rows.contains(&TRUST_LINK_URL.to_owned()));
        assert_eq!(rows[rows.len() - 1], "Enter to confirm · Esc to cancel");
        // The focused row carries the marker and the unfocused one does not.
        assert!(rows.contains(&format!("{POINTER} Yes, I trust this folder")));
        assert!(rows.contains(&"  No, exit".to_owned()));
        // Legacy's own wording, checked character by character where it is easy
        // to "fix" by accident.
        assert!(
            TRUST_BODY.contains("what's in this folder first."),
            "ASCII apostrophe"
        );
        assert!(TRUST_CAPABILITY.starts_with("Claude Code'll"));
    }

    #[test]
    fn the_body_wraps_to_the_width_without_breaking_a_word() {
        let dialog = TrustDialog::new("/tmp/project");
        let rows = dialog.lines(40);
        // Located by its own first and last words rather than by index, so adding
        // a row to the dialog does not silently turn this into a different test.
        let start = rows
            .iter()
            .position(|row| row.starts_with("Quick safety check:"))
            .expect("the body's first row");
        let end = rows
            .iter()
            .position(|row| row.ends_with("first."))
            .expect("the body's last row");
        assert!(end > start, "the body at 40 columns is more than one row");
        for row in &rows[start..=end] {
            assert!(row.chars().count() <= 40, "too wide at 40: {row}");
        }
        // Wrapping only ever splits at a space, so rejoining the rows must give
        // the paragraph back exactly — a broken word would not.
        assert_eq!(rows[start..=end].join(" "), TRUST_BODY);
    }

    /// A `Write` that refuses past a byte budget.
    ///
    /// This is what makes the RED bounded. Neutralising the guard sends the caller
    /// back into the paint loop, and a `Vec<u8>` would then grow for as long as the
    /// suite ran; this fails the loop's `flush` after `budget` bytes, so the test
    /// terminates either way and the byte count it reports is meaningful.
    struct BoundedSink {
        written: usize,
        budget: usize,
    }

    impl Write for BoundedSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.written + buf.len() > self.budget {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "sink budget exhausted",
                ));
            }
            self.written += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.written > self.budget {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "sink budget exhausted",
                ));
            }
            Ok(())
        }
    }

    /// The hang, and the fix, in one assertion: with a stdin that cannot deliver a
    /// keypress, `run` TERMINATES — with an error, not an answer — and it paints
    /// NOTHING. The measured red was 66,908 bytes of the same frame in 30 s, so
    /// "zero bytes" is the property; the error KIND plus its text are what
    /// distinguish the guard's refusal from a raw-mode or write failure further
    /// down the loop.
    ///
    /// Driven through [`run_with_terminal`] rather than [`run`] because [`run`]
    /// reads the process's OWN stdin: in a `cargo test` launched from a real
    /// terminal the guard would not fire and this would assert nothing. Crossterm's
    /// `poll`/`read` take no reader, so stdin's terminal-ness is the only input the
    /// loop has — and the only injectable one.
    #[test]
    fn a_stdin_that_cannot_deliver_a_keypress_is_refused_without_painting() {
        let mut dialog = TrustDialog::new("/tmp/project");
        let mut out = BoundedSink {
            written: 0,
            budget: 8192,
        };
        let error = run_with_terminal(&mut out, &mut dialog, false)
            .expect_err("no keypress can ever arrive, so the dialog must not be 'answered'");
        assert_eq!(out.written, 0, "a refusal paints nothing");
        assert_eq!(
            error.kind(),
            io::ErrorKind::Unsupported,
            "an environment failure must not be reported as the user's answer, nor as a write error: {error}"
        );
        assert!(
            error.to_string().contains("keypress"),
            "the refusal names the missing input: {error}"
        );
        assert!(error.to_string().contains("-p"), "and the way out: {error}");
    }

    /// The security half of the guard: a real terminal is NOT refused, and the
    /// refusal for a silent one is an `io::Error` rather than a `TrustAnswer`.
    /// That distinction is load-bearing — `Exit` and `Cancel` own legacy's exit
    /// codes (`gracefulShutdownSync(1)` and `(0)`, `TrustDialog.tsx:157-160`,
    /// `:198`, `:240`), so folding the guard into either would let a
    /// non-interactive environment borrow the status code of a human decision.
    /// A fix that auto-accepted, or that skipped the dialog unconditionally, would
    /// also read as a pass unless the `refusal_for(true)` arm is asserted too.
    #[test]
    fn an_attached_terminal_still_gets_the_dialog_and_a_silent_one_borrows_no_exit_code() {
        assert!(
            refusal_for(true).is_none(),
            "with a terminal attached the human must still be asked"
        );
        let refusal = refusal_for(false).expect("a non-tty stdin is refused");
        assert_eq!(refusal.kind(), io::ErrorKind::Unsupported);
        assert!(
            !refusal.to_string().contains("declined"),
            "the refusal says it cannot run, not that the folder was declined: {refusal}"
        );
    }

    #[test]
    fn a_long_cjk_workspace_path_is_one_value_at_every_width() {
        let dialog = TrustDialog::new(r"E:\用户\测试目录\Projects\项目\claudex-rust-main");
        for width in [24usize, 40, 60, 80, 120] {
            let rows = dialog.lines(width);
            assert!(
                rows.iter()
                    .all(|row| Span::raw(row.as_str()).width() <= width),
                "{width}: {rows:?}"
            );
            let path_rows = rows
                .iter()
                .filter(|row| row.contains("用户") || row.contains("claudex-rust-main"))
                .count();
            assert_eq!(path_rows, 1, "{width}: the path wrapped: {rows:?}");
            assert!(
                rows.iter().any(|row| row.contains("Esc")),
                "{width}: the exit hint fell off: {rows:?}"
            );
        }
    }
}
