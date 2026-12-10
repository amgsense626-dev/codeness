//! Legacy's multi-server approval — `src/components/MCPServerMultiselectDialog.tsx`
//! (132 lines) with its shared copy `MCPServerDialogCopy.tsx`, reached from
//! `src/services/mcpServerApproval.tsx` when two or more `.mcp.json` project
//! servers are still `pending` (`getProjectMcpServerStatus() === 'pending'`).
//!
//! The legacy behaviour this port pins:
//!
//! * The shared state machine is `SelectMulti` (`SelectMulti.tsx`) over
//!   `useMultiSelectState.ts` + `use-select-navigation.ts`: every server starts
//!   **selected** (`defaultValue={serverNames}`), arrows / Ctrl+N / Ctrl+P /
//!   `j` / `k` move focus with wrap-around (page keys jump a full
//!   `visibleOptionCount`, 5 by default), Space toggles the focused row, Enter
//!   submits the current selection, and Esc cancels. This dialog passes
//!   `hideIndexes={true}`, so number keys are dead by design — no invisible
//!   index mapping (`use-multi-select-state.ts` gates the numeric branch on
//!   `!hideIndexes`).
//! * On submit the dialog partitions `serverNames` by membership in the
//!   submitted selection (`lodash-es/partition`): the `selected` half is
//!   appended to `enabledMcpjsonServers`, the `unselected` half to
//!   `disabledMcpjsonServers`, each deduped first-wins against the existing
//!   local settings (`[...new Set([...existing, ...new])]`). It logs
//!   `tengu_mcp_multidialog_choice {approved, rejected}` with the two counts.
//! * Esc (`onCancel` = `handleEscRejectAll`) rejects **all** servers: every name
//!   is appended to `disabledMcpjsonServers` (deduped), nothing is enabled,
//!   and `onDone()` closes the dialog. Enter-submitting with nothing selected
//!   lands in the same place through the partition (all rejected, none
//!   approved) — the only difference is the telemetry `approved: 0` count.
//! * [`show_dialog`] folds the caller-side gate from
//!   `mcpServerApproval.tsx:24-26`: a single pending server goes to the
//!   single-server `MCPServerApprovalDialog`, zero pending servers skips, and
//!   **two or more** show this dialog.
//! * The copy is legacy-verbatim: title `` `${n} new MCP servers found in
//!   .mcp.json` ``, subtitle `"Select any you wish to enable."`, and the
//!   `MCPServerDialogCopy` body `"MCP servers may execute code or access
//!   system resources. All tool calls require approval. Learn more in the
//!   MCP documentation."` with the `https://code.claude.com/docs/en/mcp`
//!   link. The footer names the three keys: `Space select · Enter confirm ·
//!   Esc reject all`.
//!
//! NOT replicated, stated rather than implied: the `Dialog` box chrome
//! (border, colour, padding) and the `ListItem` colours are this port's dialog
//! idiom rather than legacy's Ink component; the `Link` renders as text
//! because this port emits no OSC 8 hyperlinks (a documented, port-wide
//! limitation), so the URL is displayed beside its text; the
//! `tengu_mcp_multidialog_choice` event is modelled as the returned counts
//! rather than dispatched, because the Rust analytics layer has no live sink
//! wired into the TUI yet, and the `updateSettingsForSource("localSettings",
// …)` writes stay with the caller — this port returns the partition and the
//! caller applies [`apply_choice`] to the settings object it holds. The
//! `useExitOnCtrlCDWithKeybindings` Ctrl-C arm (`Dialog.tsx`) is also
//! modelled: the first Ctrl-C only arms the pending state, the second takes
//! the Esc exit (reject-all).

use std::io::{self, IsTerminal, Write};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::queue;
use crossterm::style::Print;
use crossterm::terminal::{
    Clear, ClearType, disable_raw_mode, enable_raw_mode, size as terminal_size,
};

/// How many rows the list shows at once — `SelectMulti`'s default
/// `visibleOptionCount` (`SelectMulti.tsx`, `visibleOptionCount = 5`).
pub const VISIBLE_OPTION_COUNT: usize = 5;
/// The dialog's title body (`MCPServerMultiselectDialog.tsx`, `t3`).
pub const DIALOG_TITLE_TAIL: &str = "new MCP servers found in .mcp.json";
/// The dialog's subtitle (`subtitle="Select any you wish to enable."`).
pub const DIALOG_SUBTITLE: &str = "Select any you wish to enable.";
/// The shared copy body (`MCPServerDialogCopy.tsx`).
pub const DIALOG_BODY: &str = "MCP servers may execute code or access system resources. All tool calls require approval. Learn more in the MCP documentation.";
/// The link's text (`MCPServerDialogCopy.tsx`).
pub const DIALOG_LINK_TEXT: &str = "MCP documentation";
/// The link's target. Shown as text because this port emits no OSC 8 hyperlinks.
pub const DIALOG_LINK_URL: &str = "https://code.claude.com/docs/en/mcp";
/// The footer (`KeyboardShortcutHint`/`ConfigurableShortcutHint` byline).
pub const DIALOG_HINT: &str = "Space select · Enter confirm · Esc reject all";
/// The marker this port uses for a focused row, as the prompt does.
const POINTER: &str = "❯";
/// The check mark for a selected row (`figures.tick`, `ListItem.tsx`).
const TICK: &str = "✔";

/// The dialog's title (`${n} new MCP servers found in .mcp.json`).
pub fn dialog_title(server_count: usize) -> String {
    format!("{server_count} {DIALOG_TITLE_TAIL}")
}

/// Whether this dialog must appear for a set of pending server names.
///
/// Pure so the gate is testable without a terminal: `mcpServerApproval.tsx`
/// only calls this dialog when at least two servers are pending; a single one
/// goes to the single-server dialog and an empty set skips entirely.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn show_dialog(pending_servers: &[String]) -> bool {
    pending_servers.len() >= 2
}

/// One append ignoring duplicates, first occurrence wins — the `Set`
/// de-duplication in `[...new Set([...existing, ...new])]`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn append_deduped(existing: &[String], new: &[String]) -> Vec<String> {
    let mut out: Vec<String> = existing.to_vec();
    for name in new {
        if !out.iter().any(|seen| seen == name) {
            out.push(name.clone());
        }
    }
    out
}

/// The two settings lists that follow a choice, in legacy's shape.
///
/// `enabled` / `disabled` are the current `enabledMcpjsonServers` /
/// `disabledMcpjsonServers` local settings; `selected` is the submitted
/// selection (the rows the user left checked). The partition
/// (`approvedServers` / `rejectedServers`) is `server_names` split by
/// membership in `selected`, each half appended deduped — the exact
/// `updateSettingsForSource("localSettings", …)` payloads. When `approved` is
/// empty the legacy code skips the enabled write entirely, so an empty
/// `enabled` here is the "leave the key alone" signal only in the sense that
/// it changes nothing — [`McpChoice::approved`]/[`McpChoice::rejected`] carry
/// the partition itself for the caller's telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct McpSettingsUpdate {
    /// The new `enabledMcpjsonServers` (`approvedServers` appended).
    pub enabled: Vec<String>,
    /// The new `disabledMcpjsonServers` (`rejectedServers` appended).
    pub disabled: Vec<String>,
    /// `approvedServers` — the submitted names that stay enabled.
    pub approved: Vec<String>,
    /// `rejectedServers` — the submitted names that are disabled.
    pub rejected: Vec<String>,
}

/// Apply a submitted selection to the current settings lists.
///
/// Mirrors `onSubmit` in `MCPServerMultiselectDialog.tsx`: partition
/// `server_names` by membership in `selected`, then append each half deduped
/// to the matching existing list.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn apply_choice(
    server_names: &[String],
    selected: &[String],
    enabled: &[String],
    disabled: &[String],
) -> McpSettingsUpdate {
    let mut approved: Vec<String> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();
    for name in server_names {
        if selected.iter().any(|chosen| *chosen == **name) {
            approved.push(name.clone());
        } else {
            rejected.push(name.clone());
        }
    }
    McpSettingsUpdate {
        enabled: append_deduped(enabled, &approved),
        disabled: append_deduped(disabled, &rejected),
        approved,
        rejected,
    }
}

/// The dialog's state: the candidate servers, which rows are checked, where
/// focus sits, which page of rows is shown, and whether a first Ctrl-C has
/// been seen.
///
/// Every server starts checked, exactly like `defaultValue={serverNames}`.
/// Focus wraps at both ends (`use-select-navigation.ts`); the viewport
/// scrolls one row at a time and page keys jump one `VISIBLE_OPTION_COUNT`
/// page.
pub struct McpMultiselectDialog {
    server_names: Vec<String>,
    checked: Vec<bool>,
    focused: usize,
    visible_from: usize,
    interrupt_pending: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl McpMultiselectDialog {
    /// A dialog over `server_names` with every row checked and focus on the
    /// first row, matching `SelectMulti`'s mount state.
    pub fn new(server_names: Vec<String>) -> Self {
        let checked = vec![true; server_names.len()];
        Self {
            server_names,
            checked,
            focused: 0,
            visible_from: 0,
            interrupt_pending: false,
        }
    }

    /// The checked rows, in the order `SelectMulti` submits them
    /// (`selectedValues` — toggled order is preserved in legacy, but the
    /// partition only tests membership, so dialog order is equivalent).
    pub fn selected(&self) -> Vec<String> {
        self.server_names
            .iter()
            .zip(self.checked.iter())
            .filter_map(|(name, checked)| checked.then(|| name.clone()))
            .collect()
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn focused(&self) -> usize {
        self.focused
    }

    pub fn is_checked(&self, index: usize) -> bool {
        self.checked.get(index).copied().unwrap_or(false)
    }

    pub fn interrupt_pending(&self) -> bool {
        self.interrupt_pending
    }

    /// The first visible row index after scrolling to keep `focused` in view.
    fn scroll_to_focus(&mut self) {
        let count = self.server_names.len();
        if count <= VISIBLE_OPTION_COUNT {
            self.visible_from = 0;
            return;
        }
        if self.focused < self.visible_from {
            self.visible_from = self.focused;
        } else if self.focused >= self.visible_from + VISIBLE_OPTION_COUNT {
            self.visible_from = self.focused + 1 - VISIBLE_OPTION_COUNT;
        }
    }

    fn focus_next(&mut self) {
        if self.server_names.is_empty() {
            return;
        }
        self.focused = (self.focused + 1) % self.server_names.len();
        self.scroll_to_focus();
    }

    fn focus_previous(&mut self) {
        if self.server_names.is_empty() {
            return;
        }
        let count = self.server_names.len();
        self.focused = (self.focused + count - 1) % count;
        self.scroll_to_focus();
    }

    fn focus_next_page(&mut self) {
        if self.server_names.is_empty() {
            return;
        }
        self.focused = (self.focused + VISIBLE_OPTION_COUNT).min(self.server_names.len() - 1);
        self.scroll_to_focus();
    }

    fn focus_previous_page(&mut self) {
        if self.server_names.is_empty() {
            return;
        }
        self.focused = self.focused.saturating_sub(VISIBLE_OPTION_COUNT);
        self.scroll_to_focus();
    }

    fn toggle_focused(&mut self) {
        if let Some(checked) = self.checked.get_mut(self.focused) {
            *checked = !*checked;
        }
    }

    /// One key, one outcome. `None` means the dialog stays up.
    ///
    /// The key handling is `useMultiSelectState.ts` for this dialog's props:
    /// Down/Ctrl+N/`j` and Up/Ctrl+P/`k` move focus, PageUp/PageDown jump a
    /// page, Space toggles the focused row, Enter submits, Esc rejects all.
    /// Number keys are ignored because `hideIndexes={true}` disables the
    /// numeric branch. The first Ctrl-C only arms the pending state (the
    /// `Dialog`'s `useExitOnCtrlCDWithKeybindings`); the second takes the Esc
    /// exit, i.e. reject-all.
    pub fn handle_key_event(&mut self, key: &KeyEvent) -> Option<McpChoice> {
        // Windows delivers a Press and a Release for every key; only the press
        // is a key. Without this a single Space would toggle twice.
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if self.interrupt_pending {
                return Some(McpChoice::reject_all(&self.server_names));
            }
            self.interrupt_pending = true;
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Enter => Some(McpChoice::Submitted(self.selected())),
            KeyCode::Esc => Some(McpChoice::reject_all(&self.server_names)),
            KeyCode::Down => {
                self.focus_next();
                None
            }
            KeyCode::Up => {
                self.focus_previous();
                None
            }
            KeyCode::PageDown => {
                self.focus_next_page();
                None
            }
            KeyCode::PageUp => {
                self.focus_previous_page();
                None
            }
            KeyCode::Char(' ') => {
                self.toggle_focused();
                None
            }
            KeyCode::Char('n') if ctrl => {
                self.focus_next();
                None
            }
            KeyCode::Char('p') if ctrl => {
                self.focus_previous();
                None
            }
            KeyCode::Char('j') if !ctrl && !shift => {
                self.focus_next();
                None
            }
            KeyCode::Char('k') if !ctrl && !shift => {
                self.focus_previous();
                None
            }
            _ => None,
        }
    }

    /// The dialog's rows, wrapped to `width`.
    ///
    /// Legacy lays out title, subtitle, copy, the option list and the byline
    /// under a `flexDirection="column"` flow with gaps (`Dialog.tsx`), so the
    /// blank rows between groups are real rows. The scroll arrows
    /// (`figures.arrowUp`/`arrowDown` on the page edges, `ListItem.tsx`)
    /// stand in for the pointer when rows are scrolled out of view.
    pub fn lines(&self, width: usize) -> Vec<String> {
        let mut rows: Vec<String> = Vec::new();
        rows.push(dialog_title(self.server_names.len()));
        rows.push(DIALOG_SUBTITLE.to_owned());
        rows.push(String::new());
        for row in wrap(DIALOG_BODY, width) {
            rows.push(row);
        }
        rows.push(DIALOG_LINK_TEXT.to_owned());
        rows.push(DIALOG_LINK_URL.to_owned());
        rows.push(String::new());
        let count = self.server_names.len();
        let visible_to = (self.visible_from + VISIBLE_OPTION_COUNT).min(count);
        for (index, name) in self.server_names[self.visible_from..visible_to]
            .iter()
            .enumerate()
        {
            let index = self.visible_from + index;
            let is_focused = index == self.focused;
            let marker = if is_focused {
                POINTER
            } else if index == self.visible_from && self.visible_from > 0 {
                "↑"
            } else if index == visible_to.saturating_sub(1) && visible_to < count {
                "↓"
            } else {
                " "
            };
            let tick = if self.checked[index] { TICK } else { " " };
            rows.push(format!("{marker} {tick} {name}"));
        }
        rows.push(String::new());
        rows.push(if self.interrupt_pending {
            "Press Ctrl-C again to exit".to_owned()
        } else {
            DIALOG_HINT.to_owned()
        });
        // The row count is the erase accounting (`repaint`/`erase` walk back
        // over it), so no row may exceed the terminal width: the terminal would
        // soft-wrap it into a second screen row and the next erase would land
        // one row off. Only the body used to be wrapped; the title, link,
        // option names (which can be CJK) and hint are clipped here.
        rows.into_iter()
            .map(|row| super::truncate_to_width(&row, width))
            .collect()
    }
}

/// The dialog's outcome: which servers are approved and which rejected.
///
/// `Submitted` carries the `onSubmit` partition of the checked rows; the
/// reject-all exit (`handleEscRejectAll`, and the Ctrl-C-twice path through
/// the `Dialog`'s `onCancel`) approves nothing and rejects every server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpChoice {
    /// Enter (`onSubmit`): `selected` is the checked rows at submit time.
    Submitted(Vec<String>),
    /// Esc or second Ctrl-C (`handleEscRejectAll`): everything is rejected;
    /// `rejected` is every offered server name.
    RejectedAll {
        /// Every offered server name, in dialog order.
        rejected: Vec<String>,
    },
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl McpChoice {
    /// The reject-all outcome over `server_names`.
    ///
    /// The Esc path appends every name to `disabledMcpjsonServers`
    /// (`handleEscRejectAll`); keeping it a constructor makes the empty
    /// `approved` half impossible to fake.
    pub fn reject_all(server_names: &[String]) -> Self {
        Self::RejectedAll {
            rejected: server_names.to_vec(),
        }
    }

    /// The approved half (`approvedServers`; empty for reject-all).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn approved(&self, server_names: &[String]) -> Vec<String> {
        match self {
            Self::Submitted(selected) => server_names
                .iter()
                .filter(|name| selected.iter().any(|chosen| *chosen == **name))
                .cloned()
                .collect(),
            Self::RejectedAll { .. } => Vec::new(),
        }
    }

    /// The rejected half (`rejectedServers`; everything for reject-all).
    pub fn rejected(&self, server_names: &[String]) -> Vec<String> {
        match self {
            Self::Submitted(selected) => server_names
                .iter()
                .filter(|name| !selected.iter().any(|chosen| *chosen == **name))
                .cloned()
                .collect(),
            Self::RejectedAll { rejected } => rejected.clone(),
        }
    }

    /// The `tengu_mcp_multidialog_choice` counts (`approved`, `rejected`),
    /// for the caller's telemetry.
    pub fn telemetry_counts(&self, server_names: &[String]) -> (usize, usize) {
        (
            self.approved(server_names).len(),
            self.rejected(server_names).len(),
        )
    }

    /// Whether this was the Esc / Ctrl-C exit (`handleEscRejectAll`).
    pub fn is_reject_all(&self) -> bool {
        matches!(self, Self::RejectedAll { .. })
    }
}

/// Greedy word wrap measured in display columns (not characters, so a CJK
/// word is not counted as half its painted width). A word wider than the room
/// is broken on a grapheme boundary rather than emitted whole: this dialog
/// paints with `Print`, so an over-wide row would soft-wrap and desynchronise
/// the erase count. The caller still clips every row, which is the final guard.
fn wrap(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_owned()];
    }
    let mut rows: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    for word in text.split(' ') {
        let word_width = super::band_width(word);
        if !current.is_empty() {
            if used + 1 + word_width <= width {
                current.push(' ');
                current.push_str(word);
                used += 1 + word_width;
                continue;
            }
            rows.push(std::mem::take(&mut current));
        }
        if word_width <= width {
            current.push_str(word);
            used = word_width;
            continue;
        }
        // Break an unbreakable word on display-column boundaries.
        let mut piece = String::new();
        let mut piece_width = 0usize;
        for glyph in
            ratatui::text::Span::raw(word).styled_graphemes(ratatui::style::Style::default())
        {
            let cells = super::band_width(glyph.symbol);
            if piece_width + cells > width && !piece.is_empty() {
                rows.push(std::mem::take(&mut piece));
                piece_width = 0;
            }
            piece.push_str(glyph.symbol);
            piece_width += cells;
        }
        current = piece;
        used = piece_width;
    }
    if !current.is_empty() {
        rows.push(current);
    }
    rows
}

/// Whether this process can receive the keypresses the dialog is built on.
///
/// [`run`] reads crossterm's events from the process's OWN stdin, so this is the
/// one fd whose terminal-ness decides whether a key can ever arrive. See
/// `cost_threshold_dialog::keypresses_can_arrive` for the measured divergence
/// this prevents: a redirected stdin makes `poll` never report an event,
/// painting a fresh frame every 200 ms forever.
fn keypresses_can_arrive() -> bool {
    std::io::stdin().is_terminal()
}

/// The refusal the dialog returns for a stdin that cannot deliver a keypress, or
/// `None` when a real terminal is attached. Pure, and split out of [`run`] so
/// BOTH arms are assertable without blocking the test process — see
/// `trust_dialog::refusal_for`.
fn refusal_for(stdin_is_terminal: bool) -> Option<io::Error> {
    if stdin_is_terminal {
        return None;
    }
    Some(io::Error::new(
        io::ErrorKind::Unsupported,
        "mcp multiselect dialog needs a terminal to receive a keypress; use -p for piped input",
    ))
}

/// Paint the dialog and drive it from the terminal.
///
/// Raw mode is enabled here and restored on every exit path, the same contract
/// the approval dialog documents: the host runs its turn loop with raw mode OFF
/// and gets the terminal back exactly as it handed it over. Refuses BEFORE
/// taking the terminal into raw mode or printing a single byte when no keypress
/// could reach it — see [`refusal_for`].
pub fn run<W: Write>(out: &mut W, dialog: &mut McpMultiselectDialog) -> io::Result<McpChoice> {
    run_with_terminal(out, dialog, keypresses_can_arrive())
}

/// [`run`] with the stdin terminal-ness supplied, so the refusal and the
/// no-paint-before-it are testable.
fn run_with_terminal<W: Write>(
    out: &mut W,
    dialog: &mut McpMultiselectDialog,
    stdin_is_terminal: bool,
) -> io::Result<McpChoice> {
    if let Some(refusal) = refusal_for(stdin_is_terminal) {
        return Err(refusal);
    }
    let _input = super::NontextComposerGuard::new()?;
    enable_raw_mode()?;
    let _raw = RawRestore;
    run_with_events(
        out,
        dialog,
        super::poll_composer_event,
        super::read_nontext_composer_event,
    )
}

/// Keep terminal ownership outside the production loop so tests can supply
/// broker deferrals and real keys without opening the process console.
fn run_with_events<W: Write>(
    out: &mut W,
    dialog: &mut McpMultiselectDialog,
    mut poll: impl FnMut(std::time::Duration) -> io::Result<bool>,
    mut read: impl FnMut() -> io::Result<Option<Event>>,
) -> io::Result<McpChoice> {
    let mut width = terminal_size()
        .map(|(width, _)| width as usize)
        .unwrap_or(80);
    let mut painted = 0usize;
    let choice = loop {
        repaint(out, dialog, width, &mut painted)?;
        if !poll(std::time::Duration::from_millis(200))? {
            continue;
        }
        let Some(event) = read()? else { continue };
        match event {
            Event::Key(key) => {
                if let Some(choice) = dialog.handle_key_event(&key) {
                    break choice;
                }
            }
            Event::Resize(columns, _) => {
                // The terminal has already reflowed the rows painted at the old
                // width, so a plain repaint would desync `painted` from the
                // physical screen. Clear everything and repaint at the new
                // width instead.
                let next = usize::from(columns).max(1);
                if next != width {
                    width = next;
                    queue!(out, crossterm::cursor::MoveTo(0, 0), Clear(ClearType::All))?;
                    painted = 0;
                }
            }
            _ => {}
        }
    };
    erase(out, painted)?;
    Ok(choice)
}

fn repaint<W: Write>(
    out: &mut W,
    dialog: &McpMultiselectDialog,
    width: usize,
    painted: &mut usize,
) -> io::Result<()> {
    erase(out, *painted)?;
    *painted = 0;
    for row in dialog.lines(width) {
        queue!(out, Print(row.as_str()), Print("\r\n"))?;
        *painted += 1;
    }
    out.flush()
}

/// Walk back over the rows the last repaint printed and clear down from there.
fn erase<W: Write>(out: &mut W, rows: usize) -> io::Result<()> {
    if rows == 0 {
        return Ok(());
    }
    queue!(
        out,
        crossterm::cursor::MoveToColumn(0),
        crossterm::cursor::MoveUp(rows as u16),
        Clear(ClearType::FromCursorDown)
    )?;
    out.flush()
}

/// Restores cooked mode when the loop ends, including on an early return.
struct RawRestore;

impl Drop for RawRestore {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

/// Paint the SINGLE-server approval dialog and drive it from the terminal.
///
/// Legacy renders this as a `Select` over [`SINGLE_APPROVAL_OPTIONS`]
/// (`MCPServerApprovalDialog.tsx:94-108`) inside a warning-coloured `Dialog`
/// whose cancel handler is `onChange("no")`. Returns the chosen index; an Esc or
/// second Ctrl-C is the caller's `onCancel`, which maps to the reject arm through
/// [`single_approval_choice`]'s out-of-range fallback -- passed back as
/// `SINGLE_APPROVAL_OPTIONS.len()` so the caller cannot confuse it with a real
/// row.
///
/// Raw mode has the same enable/restore contract as [`run`], and the same
/// no-paint-before-refusal rule.
pub fn run_single<W: Write>(out: &mut W, server_name: &str) -> io::Result<usize> {
    run_single_with_terminal(out, server_name, keypresses_can_arrive())
}

fn run_single_with_terminal<W: Write>(
    out: &mut W,
    server_name: &str,
    stdin_is_terminal: bool,
) -> io::Result<usize> {
    if let Some(refusal) = refusal_for(stdin_is_terminal) {
        return Err(refusal);
    }
    let _input = super::NontextComposerGuard::new()?;
    enable_raw_mode()?;
    let _raw = RawRestore;
    run_single_with_events(
        out,
        server_name,
        super::poll_composer_event,
        super::read_nontext_composer_event,
    )
}

fn run_single_with_events<W: Write>(
    out: &mut W,
    server_name: &str,
    mut poll: impl FnMut(std::time::Duration) -> io::Result<bool>,
    mut read: impl FnMut() -> io::Result<Option<Event>>,
) -> io::Result<usize> {
    let mut focused = 0usize;
    let mut interrupt_pending = false;
    // The 200ms poll loop rebuilds this frame every iteration; writing it
    // unconditionally stacked a fresh copy of the dialog on screen every
    // tick. Only repaint when the rendered frame actually changed.
    let mut painted: Option<String> = None;
    loop {
        let mut frame = String::new();
        frame.push_str(&single_approval_title(server_name));
        frame.push('\r');
        frame.push('\n');
        for (index, label) in SINGLE_APPROVAL_OPTIONS.iter().enumerate() {
            let marker = if index == focused { '\u{276f}' } else { ' ' };
            frame.push_str(&format!("{marker} {label}\r\n"));
        }
        if interrupt_pending {
            frame.push_str("Press Ctrl-C again to reject all\r\n");
        }
        if painted.as_deref() != Some(frame.as_str()) {
            out.write_all(frame.as_bytes())?;
            out.flush()?;
            painted = Some(frame);
        }
        if !poll(std::time::Duration::from_millis(200))? {
            continue;
        }
        let Some(Event::Key(key)) = read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if interrupt_pending {
                return Ok(SINGLE_APPROVAL_OPTIONS.len());
            }
            interrupt_pending = true;
            continue;
        }
        interrupt_pending = false;
        match key.code {
            KeyCode::Esc => return Ok(SINGLE_APPROVAL_OPTIONS.len()),
            KeyCode::Enter => return Ok(focused),
            KeyCode::Up | KeyCode::Char('k') => {
                focused = if focused == 0 {
                    SINGLE_APPROVAL_OPTIONS.len() - 1
                } else {
                    focused - 1
                };
            }
            KeyCode::Down | KeyCode::Char('j') => {
                focused = (focused + 1) % SINGLE_APPROVAL_OPTIONS.len();
            }
            KeyCode::Char('1') => return Ok(0),
            KeyCode::Char('2') => return Ok(1),
            KeyCode::Char('3') => return Ok(2),
            _ => {}
        }
    }
}

/// What the approval prompt should do for a given pending set, decided without a
/// terminal.
///
/// Legacy's `handleMcpjsonServerApprovals` (`src/services/mcpServerApproval.tsx:20-46`)
/// mounts exactly three ways, and the two boundaries are the ones this enum
/// names: zero pending servers returns without rendering, one pending server uses
/// `MCPServerApprovalDialog` (three answers, including `yes_all`), and two or
/// more use `MCPServerMultiselectDialog`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalMount {
    /// No pending project servers — legacy returns before rendering anything.
    Nothing,
    /// Exactly one pending server: the single-server dialog.
    Single(String),
    /// Two or more: the multi-select dialog over the whole set.
    Multi(Vec<String>),
}

/// The mount decision. `pending` is
/// [`crate::mcp::pending_project_servers`]'s output.
pub fn approval_mount(pending: &[String]) -> ApprovalMount {
    match pending {
        [] => ApprovalMount::Nothing,
        [only] => ApprovalMount::Single(only.clone()),
        many => ApprovalMount::Multi(many.to_vec()),
    }
}

/// The single-server dialog's three choices, verbatim from
/// `MCPServerApprovalDialog.tsx:79-91`, in the order legacy renders them.
///
/// Cancel (Esc) maps to `Continue without using this MCP server` — the same
/// `onChange("no")` the dialog's `onCancel` calls (`:107`), which is why there is
/// no fourth "dismissed" state.
pub const SINGLE_APPROVAL_OPTIONS: [&str; 3] = [
    "Use this and all future MCP servers in this project",
    "Use this MCP server",
    "Continue without using this MCP server",
];

/// The single-server dialog's title (`MCPServerApprovalDialog.tsx:66`).
pub fn single_approval_title(server_name: &str) -> String {
    format!("New MCP server found in .mcp.json: {server_name}")
}

/// A single-server answer by index into [`SINGLE_APPROVAL_OPTIONS`].
///
/// Index-based because the dialog is a `Select` over that array; an out-of-range
/// index is the dialog's own `onCancel`, i.e. the reject arm.
pub fn single_approval_choice(server_name: &str, index: usize) -> crate::mcp::ProjectMcpChoice {
    use crate::mcp::ProjectMcpChoice;
    match index {
        0 => ProjectMcpChoice::EnableAll(server_name.to_owned()),
        1 => ProjectMcpChoice::EnableOne(server_name.to_owned()),
        _ => ProjectMcpChoice::RejectOne(server_name.to_owned()),
    }
}

/// Translate the multi-select dialog's outcome into the settings answer.
///
/// `offered` is the pending set the dialog was mounted with — needed because
/// `McpChoice::RejectedAll` carries every offered name and `Submitted` carries
/// only the checked ones, so the rejected half is the difference.
pub fn multiselect_choice(offered: &[String], choice: &McpChoice) -> crate::mcp::ProjectMcpChoice {
    let approved: Vec<String> = match choice {
        McpChoice::Submitted(selected) => selected.clone(),
        McpChoice::RejectedAll { .. } => Vec::new(),
    };
    let rejected: Vec<String> = offered
        .iter()
        .filter(|name| !approved.iter().any(|chosen| chosen == *name))
        .cloned()
        .collect();
    crate::mcp::ProjectMcpChoice::Multiselect {
        selected: (approved, rejected),
    }
}

































































































































































































































































































































































































































































































































































 
