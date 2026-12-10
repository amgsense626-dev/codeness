//! Session-list model and formatters, ported from `src/components/ResumeTask.tsx`
//! (and the `LogSelector` helpers it overlaps).
//!
//! This is the **data core** for the legacy `/resume` and `ResumeTask`
//! dialog: the repo filter, the `updated_at` sort, the
//! `formatRelativeTime` narrow render, and the padded `Updated` +
//! `Session Title` rows.
//!
//! The interactive `/resume` overlay lives in `rust/tty.rs`
//! ([`SessionPickerState`](crate::tty::SessionPickerState)) and is a
//! `LogSelector`-shaped list over the Rust session store, so it shares
//! this module's layout arithmetic
//! ([`max_visible_options`], [`show_scroll_position`],
//! [`FOCUSED_INDEX_INITIAL`]) while taking its row text from the
//! `log_selector` core. The Teleport `ResumeTask` dialog's network
//! loader (`ResumeTask.tsx:118-221`, `fetchCodeSessionsFromSessionsAPI`)
//! is not ported: this CLI's `/resume` restores local sessions, and
//! there is no Teleport session API in the Rust tree. What this module
//! pins is the pure data contract, because that contract has two known
//! legacy quirks the port must not smooth over:
//!
//! * the time column is padded with [`pad_end`] before the two-space
//!   gap — `'5m ago'` vs `'2h ago'` align on the widest entry, and the
//!   header `'Updated'` is itself padded to the same width
//!   (`ResumeTask.tsx:160, 166, 195`). A `format!("{:width$}")`-style pad
//!   on a `char` count would be wrong for CJK titles; [`pad_end`] pads on
//!   [`ratatui::text::Span`] width, matching `truncate.ts`'s
//!   width-aware pad.
//! * `focusedIndex` starts at `1`, not `0` (`ResumeTask.tsx:41`), so the
//!   title's scroll-position suffix (`({focusedIndex} of {total})`, line
//!   188) reads `1 of N` while the first row is highlighted. The port
//!   keeps the initial value as a named constant
//!   [`FOCUSED_INDEX_INITIAL`] so a future interactive port does not
//!   "fix" it into a 0-based index and change the visible bytes.
//!
//! `determineErrorType` (`ResumeTask.tsx:227-239`) and
//! `renderErrorSpecificGuidance` (`:244-266`) are ported as
//! [`classify_load_error`] and [`load_error_guidance`] — pure functions
//! over the error message string, no UI surface, fully testable.
//! [`load_error_view`] stacks them into the full error-state body
//! (heading + guidance + the `Ctrl+R` retry footer, `:129-141`) so the
//! Teleport picker in `tty.rs` can mount the legacy error screen instead
//! of printing the raw loader message.

use crate::commands::TeleportResumeRow;
use ratatui::text::Span;

/// The `Updated` column header (`ResumeTask.tsx:23`), padded to the widest
/// time string before rendering (`:195`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const UPDATED_HEADER: &str = "Updated";

/// The two-space gap between the time column and the title
/// (`ResumeTask.tsx:24`): the label template at `:170` emits
/// `{paddedTime}  {title}` — two literal spaces, not `' · '` as
/// `formatLogMetadata` uses on the `LogSelector` side.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const COLUMN_GAP: &str = "  ";

/// The initial `focusedIndex` as legacy stores it (`ResumeTask.tsx:41`):
/// `useState(1)`. The scroll-position suffix (`:188`) reads this value
/// straight, so the first render of a list that needs scrolling says
/// `(1 of N)` while `Select`'s first row is the highlighted one. Kept as
/// a constant rather than a comment so the interactive port that
/// eventually wires this up has to name the quirk instead of re-deriving
/// it.
pub const FOCUSED_INDEX_INITIAL: usize = 1;

/// The layout overhead constant (`ResumeTask.tsx:177`): padding (2) +
/// title (1) + marginY (2) + header (1) + footer (1) = 7. Carried as the
/// same named constant so a future interactive port can share the same
/// arithmetic when it computes `maxVisibleOptions`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const LAYOUT_OVERHEAD: usize = 7;

/// `maxVisibleOptions` (`ResumeTask.tsx:178`):
/// `Math.max(1, isEmbedded ? Math.min(sessions.length, 5, rows - 6 - overhead)
/// : Math.min(sessions.length, rows - 1 - overhead))`, with the
/// `Math.max(1, …)` floor applied to the outer expression. `rows` is the
/// terminal row count (`useTerminalSize().rows`). `sessions_len` is the
/// filtered-and-sorted session count.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn max_visible_options(sessions_len: usize, rows: usize, is_embedded: bool) -> usize {
    let capped = if is_embedded {
        sessions_len
            .min(5)
            .min(rows.saturating_sub(6 + LAYOUT_OVERHEAD))
    } else {
        sessions_len.min(rows.saturating_sub(1 + LAYOUT_OVERHEAD))
    };
    capped.max(1)
}

/// Whether the title shows the scroll position (`ResumeTask.tsx:182`):
/// `sessions.length > maxVisibleOptions`.
pub fn show_scroll_position(sessions_len: usize, max_visible: usize) -> bool {
    sessions_len > max_visible
}

/// One row of the resume list: the padded time and the title, exactly as
/// `ResumeTask.tsx:166-171` builds the `Select` option label
/// (`{paddedTime}  {title}`, time padded to the widest entry's width via
/// `String.prototype.padEnd`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resume_row_label(time_string: &str, title: &str, max_time_width: usize) -> String {
    format!(
        "{}{}{}",
        pad_end(time_string, max_time_width),
        COLUMN_GAP,
        title
    )
}

/// The widest time string across the metadata entries, with the `Updated`
/// header itself competing for the width (`ResumeTask.tsx:160`:
/// `Math.max(UPDATED_STRING.length, ...sessionMetadata.map(m =>
/// m.timeString.length))`). Width, not char count.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn max_time_string_width(time_strings: &[&str]) -> usize {
    time_strings
        .iter()
        .map(|s| Span::raw(*s).width())
        .max()
        .map_or(Span::raw(UPDATED_HEADER).width(), |widest| {
            widest.max(Span::raw(UPDATED_HEADER).width())
        })
}

/// The header row label (`ResumeTask.tsx:195`): `Updated` padded to the
/// same width as the time column, then the two-space gap, then
/// `Session Title`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn header_row_label(max_time_width: usize) -> String {
    format!(
        "{}{}Session Title",
        pad_end(UPDATED_HEADER, max_time_width),
        COLUMN_GAP
    )
}

/// Width-aware `String.prototype.padEnd` (`' '` fill): pad on
/// [`Span`] display width so a CJK time string aligns with an ASCII one
/// the same way `truncate.ts`'s width-aware helpers measure. If the
/// string already meets or exceeds `width` it is returned unchanged —
/// `padEnd` never truncates.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn pad_end(text: &str, width: usize) -> String {
    let current = Span::raw(text).width();
    if current >= width {
        return text.to_owned();
    }
    let mut out = text.to_owned();
    out.extend(std::iter::repeat(' ').take(width - current));
    out
}

/// `formatRelativeTime` (`src/utils/format.ts:144-184`), narrow style,
/// past (`diffInSeconds < 0`): `{N}{shortUnit} ago`. Units are the same
/// table at `:154-162` (`year`/`month`/`week`/`day`/`hour`/`minute`/
/// `second` → `y`/`mo`/`w`/`d`/`h`/`m`/`s`), selected by the first
/// interval whose seconds the absolute difference reaches, then truncated
/// toward zero (`Math.trunc`) — so `59.9s` renders `59s ago` and `60s`
/// renders `1m ago`, never `60s ago`.
///
/// `delta_seconds` is `date - now` in whole seconds (legacy computes
/// `Math.trunc((date - now) / 1000)` at `:151`); a negative value is a
/// past date. Positive (future) values render `in {N}{unit}` — kept for
/// symmetry with legacy though a resume list only ever shows past
/// timestamps. Zero renders `0s ago`.
pub fn format_relative_time_narrow(delta_seconds: i64) -> String {
    const INTERVALS: [(i64, &str); 7] = [
        (31_536_000, "y"),
        (2_592_000, "mo"),
        (604_800, "w"),
        (86_400, "d"),
        (3_600, "h"),
        (60, "m"),
        (1, "s"),
    ];
    for (interval_seconds, short_unit) in INTERVALS {
        // `unsigned_abs`, not `abs`: `i64::MIN.abs()` panics in debug builds.
        if delta_seconds.unsigned_abs() >= interval_seconds as u64 {
            let value = delta_seconds / interval_seconds;
            return if delta_seconds < 0 {
                format!("{}{short_unit} ago", value.unsigned_abs())
            } else {
                format!("in {value}{short_unit}")
            };
        }
    }
    if delta_seconds <= 0 {
        "0s ago".to_owned()
    } else {
        "in 0s".to_owned()
    }
}

/// `formatFileSize` (`src/utils/format.ts:9-23`) — `bytes` / `KB` / `MB` /
/// `GB` with a `.0` suffix trimmed, e.g. `formatFileSize(1536) →
/// "1.5KB"`. The log-list side (`formatLogMetadata`,
/// `src/utils/format.ts:203-233`) reaches the same formatter through
/// the `fileSize` branch, so the resume/log list share this exact
/// rendering: the three implementations already in this tree
/// (`attachments`, `image_resizer`, `mcp`) duplicate it because each
/// port predates a shared helper. This one delegates the shared helper
/// rather than inventing a fourth: the rule is legacy's
/// `{kb.toFixed(1).replace(/\.0$/, '')}` applied at each decade — see
/// [`crate::attachments::format_file_size`] for the measured divergence
/// note (naive `{:.1}` multiplies before dividing back out, yielding
/// `10KB` for 1024).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_file_size(size_in_bytes: f64) -> String {
    crate::attachments::format_file_size(size_in_bytes)
}

/// Sort comparator for the resume list (`ResumeTask.tsx:66-70`): newest
/// `updated_at` first, `dateB - dateA`. `updated_ms` is epoch
/// milliseconds; the comparator takes the two timestamps and returns
/// whether `b` sorts before `a` — a stable `sort_by` over the borrowed
/// file list can map this onto `(mtime, id)` ordering without allocating.
///
/// Legacy sorts the *filtered* array (`:66`) — filtering happens first
/// (`:57-63`), sorting second. The caller's contract is: filter by repo
/// (that filter needs the repo-ownership lookup the Rust resume path
/// does not have; the production sorter
/// ([`sort_session_files`](crate::session_jsonl::sort_session_files)) only
/// implements the deterministic ordering half, and says so). Equal
/// timestamps keep insertion order (`Array.prototype.sort` is stable in
/// the engines legacy runs on); the Rust caller's `sort_by` is stable
/// too, so the tie case agrees.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn newest_first(a_modified_ms: u64, b_modified_ms: u64) -> std::cmp::Ordering {
    b_modified_ms.cmp(&a_modified_ms)
}

/// The error classification (`ResumeTask.tsx:227-239`): `network` when the
/// message mentions a fetch/network/timeout, `auth` for the auth/token/
/// permission/oauth family (including `403` and the `/login` /
/// `console account` breadcrumbs), `api` for the `api`/rate-limit/5xx
/// family, and `other` otherwise. Checks run in legacy's order, so an
/// auth message that also contains `api` stays `auth`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadErrorType {
    Network,
    Auth,
    Api,
    Other,
}

pub fn classify_load_error(message: &str) -> LoadErrorType {
    let lowered = message.to_ascii_lowercase();
    if lowered.contains("fetch") || lowered.contains("network") || lowered.contains("timeout") {
        return LoadErrorType::Network;
    }
    if lowered.contains("auth")
        || lowered.contains("token")
        || lowered.contains("permission")
        || lowered.contains("oauth")
        || lowered.contains("not authenticated")
        || lowered.contains("/login")
        || lowered.contains("console account")
        || lowered.contains("403")
    {
        return LoadErrorType::Auth;
    }
    if lowered.contains("api")
        || lowered.contains("rate limit")
        || lowered.contains("500")
        || lowered.contains("529")
    {
        return LoadErrorType::Api;
    }
    LoadErrorType::Other
}

/// The troubleshooting guidance per error class
/// (`renderErrorSpecificGuidance`, `ResumeTask.tsx:244-266`), as plain
/// lines so the bytes can be pinned without the Ink chrome.
pub fn load_error_guidance(error_type: LoadErrorType) -> &'static [&'static str] {
    match error_type {
        LoadErrorType::Network => &["Check your internet connection"],
        LoadErrorType::Auth => &[
            "Teleport requires a Claude account",
            "Run /login and select \"Claude account with subscription\"",
        ],
        LoadErrorType::Api => &["Sorry, Claude encountered an error"],
        LoadErrorType::Other => &["Sorry, Claude Code encountered an error"],
    }
}

/// The error-state heading (`ResumeTask.tsx:131-133`): legacy renders it
/// bold with `color="error"`. The raw loader message is *not* shown in the
/// error state — `:129-141` renders only this heading, the class-specific
/// guidance, and the retry footer.
pub const LOAD_ERROR_HEADING: &str = "Error loading Claude Code sessions";

/// The error-state footer (`ResumeTask.tsx:137-140`):
/// `Press Ctrl+R to retry · Press {escKey} to cancel`. `cancel_shortcut` is
/// the resolved `confirm:no` display name (`useShortcutDisplay('confirm:no',
/// 'Confirmation', 'Esc')`, `:42`). The retry key is a hard-coded `Ctrl+R`
/// read by `useInput` (`:98`), not a rebindable shortcut, so it stays a
/// literal here too.
pub fn load_error_retry_hint(cancel_shortcut: &str) -> String {
    format!("Press Ctrl+R to retry \u{b7} Press {cancel_shortcut} to cancel")
}

/// The full error-state body, one string per rendered text line: the
/// heading, then the guidance for the classified failure, then the retry
/// footer. This is the mount surface for the Teleport picker's error branch
/// in `tty.rs` (`TeleportPickerState::render`): classify the loader message
/// with [`classify_load_error`], replace the raw-error line with these
/// lines, and gate `Ctrl+R` on the error being present — legacy retries
/// only while `loadErrorType` is set (`ResumeTask.tsx:98`) and reloads via
/// `handleRetry` → `loadSessions` (`:81-84`).
pub fn load_error_view(message: &str, cancel_shortcut: &str) -> Vec<String> {
    let mut lines = vec![LOAD_ERROR_HEADING.to_owned()];
    lines.extend(
        load_error_guidance(classify_load_error(message))
            .iter()
            .map(|line| (*line).to_owned()),
    );
    lines.push(load_error_retry_hint(cancel_shortcut));
    lines
}

// ---------------------------------------------------------------------------
// The retry half: `Ctrl+R` on the error screen
// ---------------------------------------------------------------------------

/// What one keystroke asks of the session loader (`ResumeTask.tsx:98`):
/// `if (key.ctrl && input === 'r' && loadErrorType) { handleRetry(); }`.
///
/// Legacy retries **only** while `loadErrorType` is set — the same predicate
/// that decides the error branch (`:129`), so `Ctrl+R` is inert on the loading
/// screen, the empty list and the populated list. The comparison is exact and
/// lower-case (legacy does not lower-case here, unlike `determineErrorType`),
/// so `Ctrl+Shift+R` is not a retry. `Enter` on the error screen (`:104-107`)
/// is deliberately not modelled: it cancels into the regular flow instead of
/// asking the loader for anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadAction {
    /// Nothing to reload; the picker keeps its current screen.
    None,
    /// The user asked for a retry: the host calls the loader again and feeds
    /// the result through [`TeleportLoadState::apply_load_result`].
    RetryRequested,
}

/// [`LoadAction`] from the raw halves of a keystroke. `ctrl`/`ch` are passed
/// separately because this module does not own the picker's key vocabulary:
/// the `/resume` overlay maps `Ctrl+R` onto `OverlayKey::Rename`
/// (`rust/tty.rs:2394`), so the host arm passes `(true, 'r')`.
pub fn load_key_action(ctrl: bool, ch: char, error_is_set: bool) -> LoadAction {
    if ctrl && ch == 'r' && error_is_set {
        LoadAction::RetryRequested
    } else {
        LoadAction::None
    }
}

/// What a fresh loader result did to the picker, so the host knows whether its
/// focus index still points at a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadApply {
    /// Success (`ResumeTask.tsx:44-71`): the error is cleared and the rows are
    /// replaced, so a focus index from the old list is meaningless — reset it
    /// to `0`, where legacy's `Select` starts.
    RowsReplaced,
    /// Failure (`ResumeTask.tsx:72-79`): the message is set — replacing the
    /// one already up — and `sessions` is left untouched, because the `catch`
    /// arm never calls `setSessions`. The focus index survives unchanged.
    Failed,
}

/// The Teleport loader's visible state: the rows and the error screen.
///
/// These are exactly the two fields
/// [`TeleportPickerState`](crate::tty::TeleportPickerState) holds, lifted here
/// so the retry path is testable without a terminal: the picker asks
/// [`TeleportLoadState::key_action`] what a keystroke means, and rebuilds
/// itself from whatever the loader returns through
/// [`TeleportLoadState::apply_load_result`]. The host's half of the retry is
/// therefore just `handleRetry`'s one line (`ResumeTask.tsx:81-84`): call
/// `loadSessions` again, hand the result back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TeleportLoadState {
    rows: Vec<TeleportResumeRow>,
    error: Option<String>,
}

impl TeleportLoadState {
    pub fn new(rows: Vec<TeleportResumeRow>, error: Option<String>) -> Self {
        Self { rows, error }
    }

    /// The rows the list branch renders (`ResumeTask.tsx:166-196`).
    pub fn rows(&self) -> &[TeleportResumeRow] {
        &self.rows
    }

    /// The raw loader message while the error screen is up
    /// (`ResumeTask.tsx:129`). Never rendered as-is: the screen shows
    /// [`classify_load_error`]'s guidance instead.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// `if (loadErrorType)` (`ResumeTask.tsx:129`).
    pub fn is_error(&self) -> bool {
        self.error.is_some()
    }

    /// Rebuild the state from one loader result — the initial load and every
    /// retry take the same path, exactly as `loadSessions` does
    /// (`ResumeTask.tsx:43-80`). Feed [`TeleportLoadState::error`] back into
    /// [`load_error_view`] when [`LoadApply::Failed`] comes back.
    pub fn apply_load_result(
        &mut self,
        rows: Vec<TeleportResumeRow>,
        error: Option<String>,
    ) -> LoadApply {
        match error {
            None => {
                self.rows = rows;
                self.error = None;
                LoadApply::RowsReplaced
            }
            Some(message) => {
                // `catch` arm: `setLoadErrorType(...)` runs, `setSessions`
                // does not — the rows are kept even though nothing renders
                // them while the error screen is up.
                self.error = Some(message);
                LoadApply::Failed
            }
        }
    }

    /// What `ctrl` + `ch` asks of the loader in the state the picker is in.
    pub fn key_action(&self, ctrl: bool, ch: char) -> LoadAction {
        load_key_action(ctrl, ch, self.is_error())
    }

    /// The error screen's retry footer, or `None` on every other screen: the
    /// footer lives inside the error branch (`ResumeTask.tsx:137-140`) and is
    /// not part of the loading, empty or list renders.
    pub fn retry_hint(&self, cancel_shortcut: &str) -> Option<String> {
        self.error
            .as_ref()
            .map(|_| load_error_retry_hint(cancel_shortcut))
    }

    /// [`load_error_view`] for the message the state is holding, or an empty
    /// vector while no error is up (legacy renders no error body then).
    pub fn error_view(&self, cancel_shortcut: &str) -> Vec<String> {
        self.error
            .as_deref()
            .map(|message| load_error_view(message, cancel_shortcut))
            .unwrap_or_default()
    }
}






















































































































































































































































































































































































































 
