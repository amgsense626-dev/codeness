//! Global Search dialog core (`src/components/GlobalSearchDialog.tsx`).
//!
//! The legacy QUICK_SEARCH surface is feature-gated off on the upstream build,
//! but this module pins the pure behavior the proposed dialog uses: bounded
//! workspace text search, ripgrep output parsing, client-side narrowing,
//! match-label and empty-state strings, the `FuzzyPicker` frame
//! (`direction='up'`, preview on the right at 140 columns, `selectAction`
//! "open in editor", `onTab`/`onShiftTab` mention/insert-path), and the
//! Enter-into-external-editor outcome (`openFileInExternalEditor`).
//!
//! `search_workspace` walks the tree itself (this port never spawns `rg`), so
//! [`parse_ripgrep_line`] — legacy's `parseRipgrepLine`, which only the
//! streaming path calls — is retained with its legacy anchor but has no
//! caller here. Its doc records why, and when to delete it.
//!
//! The dialog is mountable: [`GlobalSearchState`] owns the query, results,
//! focus, and preview slot; the host supplies the key events
//! ([`SearchKey`]), the workspace root ([`GlobalSearchState::run_search`],
//! [`GlobalSearchState::sync_preview`]), and the `openFileInExternalEditor`
//! spawn ([`SearchOutcome::Open`]). See `LANE-REPORT`/the mount note in
//! `tty.rs` for the wiring: `app:globalSearch` (`ctrl+shift+f`,
//! `defaultBindings.ts:54`) -> `InputEvent` -> [`SearchKey`] -> render.

use std::collections::HashSet;
use std::path::Path;

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use super::theme;

pub const VISIBLE_RESULTS: usize = 12;
pub const MAX_MATCHES_PER_FILE: usize = 10;
pub const MAX_TOTAL_MATCHES: usize = 500;
pub const PREVIEW_CONTEXT_LINES: usize = 4;

/// `FuzzyPicker.tsx:66,67` — the picker's chrome budget (rows) and floor.
pub const CHROME_ROWS: usize = 10;
pub const MIN_VISIBLE: usize = 2;

/// `GlobalSearchDialog.tsx:31` — the `FuzzyPicker` title.
pub const TITLE: &str = "Global Search";
/// `FuzzyPicker.tsx` default placeholder and `GlobalSearchDialog.tsx`'s
/// explicit `placeholder={"Type to search…"}` — the same string.
pub const PLACEHOLDER: &str = "Type to search\u{2026}";
/// `GlobalSearchDialog.tsx`: `selectAction="open in editor"`.
pub const SELECT_ACTION: &str = "open in editor";
/// `FuzzyPicker.tsx:23-26` — `onTab`/`onShiftTab` hint labels.
pub const TAB_ACTION: &str = "mention";
pub const SHIFT_TAB_ACTION: &str = "insert path";

/// Legacy `Match` (`GlobalSearchDialog.tsx`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub file: String,
    pub line: u64,
    pub text: String,
}

impl Match {
    pub fn key(&self) -> String {
        format!("{}:{}", self.file, self.line)
    }
}

/// Parse one `rg -n --no-heading` line: `path:line:text`.
///
/// The legacy regex is `^(.*?):(\d+):(.*)$`, which captures up to the first
/// `:<digits>:` — the form Windows drive paths (`C:\...`) require.
///
/// Retained on purpose, not dead by oversight: this is the port of legacy
/// `parseRipgrepLine` (`src/components/GlobalSearchDialog.tsx:331`, marked
/// there `@internal exported for testing`), whose only caller is the streaming
/// `ripGrepStream` callback `_temp4` (`:274`, `rg` argv at `:268`). This port
/// does not spawn `rg` — [`search_workspace`]'s `walk`/`scan_file` build
/// [`Match`] values directly — so there is no second implementation to
/// converge with, and nothing to call it. Kept because the rule it encodes (a
/// colon that is not `:<digits>:` stays part of the path) is real, is not
/// implemented anywhere else in the crate, and is pinned only by its own test
/// `parses_ripgrep_lines_including_drive_paths` plus the round-trip test
/// `parsed_ripgrep_lines_round_trip_workspace_hits`, which keeps this parser's
/// accepted format identical to what the walker emits. Delete only together
/// with the streaming path's reinstatement note in [`GlobalSearchState::run_search`].
#[allow(dead_code)]
pub fn parse_ripgrep_line(line: &str) -> Option<Match> {
    let bytes = line.as_bytes();
    let mut colon = None;
    for i in 0..bytes.len() {
        if bytes[i] == b':' {
            // Find first colon whose remainder starts with digits then colon.
            let mut j = i + 1;
            let mut saw_digit = false;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
                saw_digit = true;
            }
            if saw_digit && j < bytes.len() && bytes[j] == b':' {
                colon = Some((i, j));
                break;
            }
            // A colon not forming `:digits:` is part of the path candidate;
            // keep scanning for a later `:<digits>:` (e.g. `C:\a:b:12:text`).
        }
    }
    let (c1, c2) = colon?;
    let file = &line[..c1];
    if file.is_empty() {
        return None;
    }
    let line_num: u64 = line[c1 + 1..c2].parse().ok()?;
    let text = &line[c2 + 1..];
    Some(Match {
        file: file.to_owned(),
        line: line_num,
        text: text.to_owned(),
    })
}

/// `matchesForQuery` client-side narrowing (`GlobalSearchDialog.tsx`):
/// case-insensitive substring over `m.text`, order-preserving.
pub fn narrow_matches(previous: &[Match], query: &str) -> Vec<Match> {
    let lowered = query.to_lowercase();
    if lowered.is_empty() {
        return previous.to_vec();
    }
    previous
        .iter()
        .filter(|m| m.text.to_lowercase().contains(&lowered))
        .cloned()
        .collect()
}

/// Append `incoming` to `previous`, deduped by `file:line`, capped at
/// [`MAX_TOTAL_MATCHES`] (`_temp4`).
pub fn append_matches(previous: &[Match], incoming: &[Match]) -> (Vec<Match>, bool) {
    let mut seen: HashSet<String> = previous.iter().map(Match::key).collect();
    let fresh: Vec<Match> = incoming
        .iter()
        .filter(|m| seen.insert(m.key()))
        .cloned()
        .collect();
    if fresh.is_empty() {
        return (previous.to_vec(), false);
    }
    let mut next = previous.to_vec();
    next.extend(fresh);
    let truncated = next.len() > MAX_TOTAL_MATCHES;
    if truncated {
        next.truncate(MAX_TOTAL_MATCHES);
    }
    (next, truncated)
}

/// The `matchLabel` string (`GlobalSearchDialog.tsx`).
pub fn match_label(count: usize, truncated: bool, searching: bool) -> String {
    if count == 0 {
        return " ".to_owned();
    }
    let mut s = format!("{count}{} matches", if truncated { "+" } else { "" });
    if searching {
        s.push('\u{2026}');
    }
    s
}

/// The picker empty message (`t12`).
pub fn empty_message(searching: bool, query: &str) -> String {
    if searching {
        "Searching\u{2026}".to_owned()
    } else if !query.is_empty() {
        "No matches".to_owned()
    } else {
        "Type to search\u{2026}".to_owned()
    }
}

/// Insert text: `mention ? \`@${file}#L${line} \` : \`${file}:${line} \``.
pub fn insert_text(m: &Match, mention: bool) -> String {
    if mention {
        format!("@{}#L{} ", m.file, m.line)
    } else {
        format!("{}:{} ", m.file, m.line)
    }
}

/// `insertWithSpacing` (`PromptInput.tsx`): prepend a space unless the char
/// before the cursor is whitespace.
pub fn insert_with_spacing(text: &str, cursor_char: Option<char>) -> String {
    match cursor_char {
        Some(c) if c.is_whitespace() => text.to_owned(),
        _ => format!(" {text}"),
    }
}

/// Visible result count: `min(12, max(4, rows - 14))`.
pub fn visible_results(rows: u16) -> usize {
    VISIBLE_RESULTS.min((rows as usize).saturating_sub(14).max(4))
}

/// `FuzzyPicker.tsx:100` caps the caller's `visibleCount` so the picker never
/// exceeds the terminal height: `max(MIN_VISIBLE, min(requested, rows -
/// CHROME_ROWS - (matchLabel ? 1 : 0)))`.
pub fn capped_visible_results(rows: u16, has_match_label: bool) -> usize {
    let chrome = CHROME_ROWS + usize::from(has_match_label);
    let available = (rows as usize).saturating_sub(chrome);
    MIN_VISIBLE.max(visible_results(rows).min(available))
}

/// `FuzzyPicker.tsx:169` — the first visible index:
/// `clamp(focused - visible + 1, 0, len - visible)`.
pub fn window_start(focused: Option<usize>, len: usize, visible: usize) -> usize {
    let visible = visible.max(1);
    let raw = focused
        .map(|index| index.saturating_sub(visible - 1))
        .unwrap_or(0);
    raw.min(len.saturating_sub(visible))
}

/// `readFileInRange`'s content for a match, or [`PREVIEW_UNAVAILABLE`] when the
/// read fails or the file looks binary (legacy's `catch` arm).
fn read_preview(root: &Path, matched: &Match) -> Vec<String> {
    let Ok(bytes) = read_bounded_search_file(&root.join(&matched.file)) else {
        return vec![PREVIEW_UNAVAILABLE.to_owned()];
    };
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return vec![PREVIEW_UNAVAILABLE.to_owned()];
    }
    let text = String::from_utf8_lossy(&bytes);
    let content: Vec<String> = text.lines().map(str::to_owned).collect();
    preview_lines(&content, matched.line)
}

/// Preview is on the right when `columns >= 140`.
pub fn preview_on_right(columns: u16) -> bool {
    columns >= 140
}

/// Bounded case-insensitive literal search over the workspace.
///
/// Same caps as legacy: per-file matches are capped at
/// [`MAX_MATCHES_PER_FILE`], the merged list at [`MAX_TOTAL_MATCHES`]
/// (`truncated` is set exactly when the merge hits the cap).
/// Skips the directories [`file_suggestions`] skips, files > 1 MiB, and
/// binary content (best-effort NUL detection on the first 8 KiB).
/// Returns matches relative to `root` with `/` separators, text trimmed of
/// trailing `\r`, mirroring rg's line output choice.
pub fn search_workspace(root: &Path, query: &str) -> (Vec<Match>, bool) {
    if query.trim().is_empty() {
        return (Vec::new(), false);
    }
    let needle = query.to_lowercase();
    let mut out = Vec::new();
    let mut truncated = false;
    let mut visited = 0usize;
    walk(root, "", 0, &needle, &mut visited, &mut out, &mut truncated);
    (out, truncated)
}

const MAX_DEPTH: usize = 8;
const MAX_VISITED: usize = 20_000;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const SKIPPED_DIRECTORIES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
    "dist",
    "build",
];

fn walk(
    root: &Path,
    prefix: &str,
    depth: usize,
    needle: &str,
    visited: &mut usize,
    out: &mut Vec<Match>,
    truncated: &mut bool,
) {
    if depth > MAX_DEPTH || *visited >= MAX_VISITED || *truncated {
        return;
    }
    let directory = if prefix.is_empty() {
        root.to_path_buf()
    } else {
        root.join(prefix)
    };
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if *visited >= MAX_VISITED || *truncated {
            return;
        }
        *visited += 1;
        let name = entry.file_name().to_string_lossy().into_owned();
        if SKIPPED_DIRECTORIES.contains(&name.as_str()) {
            continue;
        }
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            walk(root, &rel, depth + 1, needle, visited, out, truncated);
        } else if ft.is_file() {
            scan_file(&entry.path(), &rel, needle, out, truncated);
        }
    }
}

fn scan_file(path: &Path, rel: &str, needle: &str, out: &mut Vec<Match>, truncated: &mut bool) {
    let Ok(bytes) = read_bounded_search_file(path) else {
        return;
    };
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return;
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut per_file = 0usize;
    for (i, raw) in text.lines().enumerate() {
        if raw.to_lowercase().contains(needle) {
            per_file += 1;
            if per_file > MAX_MATCHES_PER_FILE {
                break;
            }
            out.push(Match {
                file: rel.to_owned(),
                line: (i + 1) as u64,
                text: raw.to_owned(),
            });
            if out.len() >= MAX_TOTAL_MATCHES {
                out.truncate(MAX_TOTAL_MATCHES);
                *truncated = true;
                return;
            }
        }
    }
}

/// Read one search or preview file through the same handle used for its size
/// check. The extra byte makes growth after metadata inspection observable
/// without allowing an unbounded allocation.
fn read_bounded_search_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "workspace search input is not a regular file",
        ));
    }
    read_search_file_from_reader(file, metadata.len())
}

fn read_search_file_from_reader(
    mut reader: impl std::io::Read,
    initial_len: u64,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;

    if initial_len > MAX_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "workspace search input exceeds 1 MiB",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(initial_len).unwrap_or(0));
    reader
        .by_ref()
        .take(MAX_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "workspace search input exceeds 1 MiB",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod search_file_read_bounds_tests {
    use super::{
        MAX_FILE_BYTES, Match, PREVIEW_UNAVAILABLE, read_bounded_search_file, read_preview,
        read_search_file_from_reader, scan_file,
    };
    use std::io::{Cursor, Read};

    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        bytes_read: usize,
    }

    impl CountingReader {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                inner: Cursor::new(bytes),
                bytes_read: 0,
            }
        }
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let read = self.inner.read(buffer)?;
            self.bytes_read += read;
            Ok(read)
        }
    }

    #[test]
    fn search_file_reader_accepts_exact_limit_and_rejects_one_byte_over() {
        let directory = tempfile::tempdir().expect("temporary global search directory");
        let path = directory.path().join("search.txt");
        std::fs::write(&path, vec![b'x'; MAX_FILE_BYTES as usize]).unwrap();
        assert_eq!(
            read_bounded_search_file(&path).unwrap().len() as u64,
            MAX_FILE_BYTES
        );

        std::fs::write(&path, vec![b'x'; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert_eq!(
            read_bounded_search_file(&path).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn search_file_reader_rejects_oversized_metadata_without_reading() {
        let mut reader = CountingReader::new(vec![b'x'; MAX_FILE_BYTES as usize + 1]);
        let error = read_search_file_from_reader(&mut reader, MAX_FILE_BYTES + 1)
            .expect_err("initial oversized metadata is rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(reader.bytes_read, 0);
    }

    #[test]
    fn search_file_reader_stops_at_limit_plus_one_after_growth() {
        let mut reader = CountingReader::new(vec![b'x'; MAX_FILE_BYTES as usize + 64]);
        let error = read_search_file_from_reader(&mut reader, 1)
            .expect_err("growth after metadata inspection is rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(reader.bytes_read as u64, MAX_FILE_BYTES + 1);
    }

    #[test]
    fn oversized_preview_falls_back_to_unavailable() {
        let directory = tempfile::tempdir().expect("temporary global search directory");
        std::fs::write(
            directory.path().join("search.txt"),
            vec![b'x'; MAX_FILE_BYTES as usize + 1],
        )
        .unwrap();
        let matched = Match {
            file: "search.txt".to_owned(),
            line: 1,
            text: "x".to_owned(),
        };
        assert_eq!(
            read_preview(directory.path(), &matched),
            vec![PREVIEW_UNAVAILABLE.to_owned()]
        );
    }

    #[test]
    fn workspace_scan_uses_the_bounded_file_reader() {
        let directory = tempfile::tempdir().expect("temporary global search directory");
        let path = directory.path().join("search.txt");
        let mut content = b"needle\n".to_vec();
        content.resize(MAX_FILE_BYTES as usize, b'x');
        std::fs::write(&path, content).unwrap();

        let mut matches = Vec::new();
        let mut truncated = false;
        scan_file(&path, "search.txt", "needle", &mut matches, &mut truncated);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].line, 1);
        assert!(!truncated);
    }
}

// ---------------------------------------------------------------------------
// Interactive dialog state (`GlobalSearchDialog.tsx` + `FuzzyPicker.tsx`)
// ---------------------------------------------------------------------------

/// Which face the dialog was opened from. Legacy mounts the same
/// `GlobalSearchDialog` for both (`PromptInput.tsx:1698-1715` —
/// `showGlobalSearch` for `app:globalSearch`); the two `QUICK_SEARCH`
/// bindings only differ in idle context, and this port models only the
/// `app:globalSearch` (`ctrl+shift+f`) face.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GlobalSearchOrigin {
    #[default]
    Hotkey,
}

/// What a keypress does to the dialog. Mirrors the `FuzzyPicker` keys
/// (`handleKeyDown`): arrows step the focus, Enter selects, Tab/Shift+Tab
/// are `onTab`/`onShiftTab`, and the search box itself is text input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchInput {
    Next,
    Previous,
    Accept,
    Cancel,
    Mention,
    InsertPath,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Ignore,
}

/// What the dialog hands back after an input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchOutcome {
    /// Re-render with the same committed state.
    Redraw,
    /// The `onCancel` arm ran (`Esc` / `ctrl+c` / `ctrl+d` / `onExit`):
    /// the dialog closes without any insertion.
    Cancel,
    /// `handleOpen` (`onSelect`): `openFileInExternalEditor` +
    /// `onDone`. Carries the focused match; the caller owns the spawn.
    Open(Match),
    /// `handleInsert` (`onTab` mention / `onShiftTab` path): the text to
    /// insert into the prompt is already built with `insert_text` — the
    /// caller adds spacing via [`insert_with_spacing`] and closes.
    Insert(String),
    /// A real interaction (typing/backspace) that the host must re-run the
    /// search for. Carries the new query; results are NOT yet refreshed.
    QueryChanged(String),
}

/// `useSearchInput`'s caret motion (`left` / `right` / `home` / `end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorMove {
    Left,
    Right,
    Home,
    End,
}

/// One terminal key, in terms of the picker's behavior.
///
/// The host translates its own key events onto this: `KeyCode::Char(c)` ->
/// [`SearchKey::Char`], `KeyCode::Backspace` -> [`SearchKey::Backspace`],
/// `KeyCode::Delete` -> [`SearchKey::Delete`], `KeyCode::Left`/`Right` ->
/// [`SearchKey::Left`]/[`SearchKey::Right`], `KeyCode::Home`/`End` ->
/// [`SearchKey::Home`]/[`SearchKey::End`], `KeyCode::Up`/`Down` ->
/// [`SearchKey::Up`]/[`SearchKey::Down`] (`ctrl+p`/`ctrl+n` alias them,
/// `FuzzyPicker.tsx:124-135`), `KeyCode::Enter` -> [`SearchKey::Enter`],
/// `KeyCode::Tab` -> [`SearchKey::Tab`], `KeyCode::BackTab` ->
/// [`SearchKey::BackTab`], and `KeyCode::Esc` / `ctrl+c` / `ctrl+d` ->
/// [`SearchKey::Escape`] (all three run `onCancel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKey {
    Char(char),
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    Up,
    Down,
    Enter,
    Tab,
    BackTab,
    Escape,
}

/// The focused match's preview lines (`readFileInRange` in legacy:
/// `PREVIEW_CONTEXT_LINES * 2 + 1` lines starting at
/// `max(0, line - PREVIEW_CONTEXT_LINES - 1)`, 0-based).
pub fn preview_lines(content: &[String], match_line: u64) -> Vec<String> {
    let start = (match_line as usize).saturating_sub(PREVIEW_CONTEXT_LINES + 1);
    content
        .iter()
        .skip(start)
        .take(PREVIEW_CONTEXT_LINES * 2 + 1)
        .cloned()
        .collect()
}

/// The `readFileInRange` failure arm in legacy: the preview pane shows this
/// literal instead of file content.
pub const PREVIEW_UNAVAILABLE: &str = "(preview unavailable)";

/// Width helper: `Span::width`, as [`crate::tty::truncate_to_width`] does.
fn span_width(text: &str) -> usize {
    Span::raw(text).width()
}

/// `truncateStartToWidth` (`truncate.ts:82`): keep the tail, prefix `…`.
///
/// Iterated by grapheme cluster, not scalar. A path or filename ending in a
/// ZWJ family emoji split across scalars leaves a dangling joiner in the tail
/// and measures wider than the budget, so the very truncation meant to fit the
/// pane overran it.
fn truncate_start_to_width(text: &str, max_width: usize) -> String {
    if span_width(text) <= max_width {
        return text.to_owned();
    }
    if max_width <= 1 {
        return "\u{2026}".to_owned();
    }
    let span = Span::raw(text);
    let glyphs: Vec<_> = span.styled_graphemes(Style::default()).collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut width = 0usize;
    for glyph in glyphs.iter().rev() {
        let glyph_width = span_width(glyph.symbol);
        if width + glyph_width > max_width - 1 {
            break;
        }
        kept.push(glyph.symbol);
        width += glyph_width;
    }
    let tail: String = kept.into_iter().rev().collect();
    format!("\u{2026}{tail}")
}

/// `truncateToWidthNoEllipsis` (`truncate.ts:108`): a prefix that fits, no `…`.
fn truncate_to_width_no_ellipsis(text: &str, max_width: usize) -> String {
    if span_width(text) <= max_width {
        return text.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut kept = String::new();
    let mut width = 0usize;
    // Cluster-wise for the same reason as `truncate_start_to_width`: never
    // split a ZWJ/VS sequence and never exceed the measured budget.
    for glyph in Span::raw(text).styled_graphemes(Style::default()) {
        let glyph_width = span_width(glyph.symbol);
        if width + glyph_width > max_width {
            break;
        }
        kept.push_str(glyph.symbol);
        width += glyph_width;
    }
    kept
}

/// `truncatePathMiddle` (`truncate.ts:16`): a long path keeps its filename and
/// as much of the directory head as fits — `directory + "…" + "/filename"`.
///
/// Measured against bun (`truncate.ts` transcribed verbatim, width = char
/// count for the ASCII fixtures):
///
/// | path | max | legacy |
/// |---|---|---|
/// | `src/very/long/path/to/file.txt` | 10 | `…/file.txt` |
/// | `a.rs` | 20 | `a.rs` |
/// | `src/components/deeply/nested/folder/MyComponent.tsx` | 30 | `src/component…/MyComponent.tsx` |
///
/// The first row takes the `truncateStartToWidth` arm rather than the directory
/// arm: the filename (`/file.txt`, width 9) is already `>= max_width - 1` (9).
/// The third row is the directory arm proper.
pub fn truncate_path_middle(path: &str, max_width: usize) -> String {
    if span_width(path) <= max_width {
        return path.to_owned();
    }
    if max_width == 0 {
        return "\u{2026}".to_owned();
    }
    if max_width < 5 {
        return truncate_start_to_width(path, max_width);
    }
    // `search_workspace` reports host-native paths. On Windows they use `\`,
    // and matching only `/` treated the whole path as a filename, so the
    // middle-truncation arm never ran and the directory context the tail is
    // supposed to keep was silently dropped.
    // Host-native separator only: on Unix a backslash is a legal filename byte,
    // so splitting on it would misread `a\b.rs` as a path suffix.
    let last_slash = if cfg!(windows) {
        path.rfind(['/', '\\'])
    } else {
        path.rfind('/')
    };
    let (directory, filename) = match last_slash {
        Some(index) => (&path[..index], &path[index..]),
        None => ("", path),
    };
    let filename_width = span_width(filename);
    if filename_width >= max_width - 1 {
        return truncate_start_to_width(path, max_width);
    }
    let available_for_dir = max_width - 1 - filename_width;
    if available_for_dir == 0 {
        return truncate_start_to_width(filename, max_width);
    }
    let truncated_dir = truncate_to_width_no_ellipsis(directory, available_for_dir);
    format!("{truncated_dir}\u{2026}{filename}")
}

/// `highlightMatch` (`highlightMatch.tsx`): every case-insensitive occurrence
/// of `query` in `text` becomes inverse video. Split into `(text, inverse)`
/// spans so tests can assert the segmentation without a terminal.
pub fn highlight_spans(text: &str, query: &str) -> Vec<(String, bool)> {
    if query.is_empty() {
        return vec![(text.to_owned(), false)];
    }
    let lowered_text = text.to_lowercase();
    let lowered_query = query.to_lowercase();
    if !lowered_text.contains(&lowered_query) {
        return vec![(text.to_owned(), false)];
    }

    // Each entry pairs the start byte of a source scalar with the start byte
    // of its lowercased spelling. For example, `İ` expands to `i\u{307}`.
    // Keep str::to_lowercase above to match the search's contextual Greek
    // sigma handling; both lowercase forms of sigma have the same byte width.
    let mut lowered_offset = 0;
    let mut boundaries: Vec<_> = text
        .char_indices()
        .map(|(source, character)| {
            let start = lowered_offset;
            lowered_offset += character.to_lowercase().map(char::len_utf8).sum::<usize>();
            (start, source)
        })
        .collect();
    boundaries.push((lowered_text.len(), text.len()));

    let mut matches: Vec<(usize, usize)> = Vec::new();
    for (start, matched) in lowered_text.match_indices(&lowered_query) {
        let end = start + matched.len();
        // If a hit covers only part of an expansion, highlight the whole
        // source scalar. Merge overlapping or adjacent source ranges.
        let first = boundaries.partition_point(|&(lower, _)| lower <= start) - 1;
        let last = boundaries.partition_point(|&(lower, _)| lower < end);
        let (source_start, source_end) = (boundaries[first].1, boundaries[last].1);
        if let Some(previous) = matches.last_mut()
            && source_start <= previous.1
        {
            previous.1 = previous.1.max(source_end);
        } else {
            matches.push((source_start, source_end));
        }
    }

    let mut spans = Vec::new();
    let mut offset = 0;
    for (start, end) in matches {
        if offset < start {
            spans.push((text[offset..start].to_owned(), false));
        }
        spans.push((text[start..end].to_owned(), true));
        offset = end;
    }
    if offset < text.len() {
        spans.push((text[offset..].to_owned(), false));
    }
    spans
}

/// The dialog model: query, results, focus, and the preview slot.
///
/// Pure value — no terminal, no filesystem, no spawning. The caller owns the
/// search (`search_workspace` / `narrow_matches`), the preview read
/// (`readFileInRange` in legacy), and the `openFileInExternalEditor` spawn.
#[derive(Clone, Debug, Default)]
pub struct GlobalSearchState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub origin: GlobalSearchOrigin,
    pub query: String,
    /// Flat char offset of the search-box cursor (`cursorOffset` in
    /// `useSearchInput`).
    pub cursor: usize,
    pub matches: Vec<Match>,
    pub truncated: bool,
    pub searching: bool,
    /// `undefined` in legacy until the first arrow — `focusedIndex` only
    /// exists once the user navigates or a result list exists. `None` means
    /// "nothing focused yet", which is what `focused()` reports as `None`
    /// and render draws rows with no pointer.
    pub focused: Option<usize>,
    /// Preview content lines for the focused match (`null` in legacy while
    /// loading). `None` renders the `Loading…` arm.
    pub preview: Option<Vec<String>>,
    /// `preview.file` / `preview.line` in legacy: the match the rows in
    /// [`Self::preview`] belong to. `renderPreview` only draws them when they
    /// equal the focused key, so a moved focus shows `Loading…` instead of the
    /// previous match's context.
    pub preview_for: Option<(String, u64)>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl GlobalSearchState {
    pub fn new(origin: GlobalSearchOrigin) -> Self {
        Self {
            origin,
            ..Default::default()
        }
    }

    /// The focused match (`focused = items[focusedIndex]` in legacy).
    pub fn focused(&self) -> Option<&Match> {
        self.focused.and_then(|index| self.matches.get(index))
    }

    /// Replace the result list (the `_temp4` / `handleQueryChange` merge).
    pub fn apply_results(&mut self, matches: Vec<Match>, truncated: bool, searching: bool) {
        self.matches = matches;
        self.truncated = truncated;
        self.searching = searching;
        // `useEffect` on `items.length`: clamp the focus into the new list.
        self.focused = self
            .focused
            .and_then(|index| (index < self.matches.len()).then_some(index));
        if self.focused.is_none() {
            // `onFocus(undefined)` -> `setPreview(null)`: the pane falls back to
            // the focus arm rather than keeping the dropped match's rows.
            self.preview = None;
            self.preview_for = None;
        }
    }

    fn step(&mut self, next: bool) {
        if self.matches.is_empty() {
            return;
        }
        // `direction='up'` (`GlobalSearchDialog.tsx`): arrows always match
        // screen direction, so `up` walks to `focusedIndex + 1` (items[0] is
        // nearest the input at the bottom).
        let target = match self.focused {
            None => 0,
            Some(index) => {
                if next {
                    // Visual down = next in the list order for `up` (the list
                    // is column-reversed, items[0] at the bottom).
                    if index + 1 < self.matches.len() {
                        index + 1
                    } else {
                        index
                    }
                } else if index > 0 {
                    index - 1
                } else {
                    index
                }
            }
        };
        self.focused = Some(target);
    }

    /// Type one char at the cursor like `useSearchInput` does, reporting
    /// that the host must re-run the search.
    pub fn insert_char(&mut self, character: char) -> SearchOutcome {
        let mut text = [0; 4];
        self.insert_text(character.encode_utf8(&mut text))
    }

    pub(super) fn insert_text(&mut self, text: &str) -> SearchOutcome {
        if text.is_empty() {
            return SearchOutcome::Redraw;
        }
        let offset = self.cursor.min(self.query.chars().count());
        self.query.insert_str(
            self.query
                .char_indices()
                .nth(offset)
                .map_or(self.query.len(), |(index, _)| index),
            text,
        );
        self.cursor = offset + text.chars().count();
        // Focus resets to the top of the new list (`setFocusedIndex(0)`).
        self.focused = None;
        self.preview = None;
        self.preview_for = None;
        SearchOutcome::QueryChanged(self.query.clone())
    }

    pub fn backspace(&mut self) -> SearchOutcome {
        if self.cursor == 0 || self.query.is_empty() {
            return SearchOutcome::Redraw;
        }
        let offset = self.cursor.min(self.query.chars().count());
        let remove = self
            .query
            .char_indices()
            .nth(offset - 1)
            .map(|(index, _)| index)
            .unwrap_or(0);
        self.query.remove(remove);
        self.cursor = offset - 1;
        self.focused = None;
        self.preview = None;
        self.preview_for = None;
        SearchOutcome::QueryChanged(self.query.clone())
    }

    pub fn apply(&mut self, input: SearchInput) -> SearchOutcome {
        match input {
            SearchInput::Next => {
                self.step(true);
                SearchOutcome::Redraw
            }
            SearchInput::Previous => {
                self.step(false);
                SearchOutcome::Redraw
            }
            SearchInput::Accept => match self.focused().cloned() {
                Some(matched) => SearchOutcome::Open(matched),
                None => SearchOutcome::Redraw,
            },
            SearchInput::Cancel => SearchOutcome::Cancel,
            SearchInput::Mention => match self.focused().cloned() {
                Some(matched) => SearchOutcome::Insert(insert_text(&matched, true)),
                None => SearchOutcome::Redraw,
            },
            SearchInput::InsertPath => match self.focused().cloned() {
                Some(matched) => SearchOutcome::Insert(insert_text(&matched, false)),
                None => SearchOutcome::Redraw,
            },
            SearchInput::Ignore => SearchOutcome::Redraw,
        }
    }

    /// Frame geometry (`GlobalSearchDialog.tsx`): `previewOnRight` at 140+
    /// columns, `listWidth` half the terminal on the right, `maxPathWidth` 40%
    /// of the list, `maxTextWidth` the rest.
    pub fn list_width(columns: u16) -> usize {
        if preview_on_right(columns) {
            ((columns as usize).saturating_sub(10) / 2).max(1)
        } else {
            (columns as usize).saturating_sub(8).max(1)
        }
    }

    /// `useSearchInput`'s caret motion: the query is unchanged, so the host
    /// must NOT re-run the search.
    pub fn move_cursor(&mut self, movement: CursorMove) -> SearchOutcome {
        let length = self.query.chars().count();
        self.cursor = match movement {
            CursorMove::Left => self.cursor.min(length).saturating_sub(1),
            CursorMove::Right => (self.cursor.min(length) + 1).min(length),
            CursorMove::Home => 0,
            CursorMove::End => length,
        };
        SearchOutcome::Redraw
    }

    /// Forward delete at the caret (`Delete`). A no-op at end of line.
    pub fn delete_forward(&mut self) -> SearchOutcome {
        let length = self.query.chars().count();
        let offset = self.cursor.min(length);
        if offset >= length {
            return SearchOutcome::Redraw;
        }
        let remove = self
            .query
            .char_indices()
            .nth(offset)
            .map(|(index, _)| index)
            .unwrap_or(0);
        self.query.remove(remove);
        // `useEffect` on `[query]`: `onQueryChange` + `setFocusedIndex(0)`.
        self.focused = None;
        self.preview = None;
        self.preview_for = None;
        SearchOutcome::QueryChanged(self.query.clone())
    }

    /// One terminal key, translated to the picker's behavior.
    ///
    /// The host maps its own key events onto [`SearchKey`]; see its doc for the
    /// one-to-one table. [`SearchOutcome::QueryChanged`] is the host's cue to
    /// call [`Self::run_search`], and any outcome that moves the focus is its
    /// cue to call [`Self::sync_preview`].
    pub fn handle_key(&mut self, key: SearchKey) -> SearchOutcome {
        match key {
            // `useSearchInput` does not treat control characters as text.
            SearchKey::Char(character) if character.is_control() => SearchOutcome::Redraw,
            SearchKey::Char(character) => self.insert_char(character),
            SearchKey::Backspace => self.backspace(),
            SearchKey::Delete => self.delete_forward(),
            SearchKey::Left => self.move_cursor(CursorMove::Left),
            SearchKey::Right => self.move_cursor(CursorMove::Right),
            SearchKey::Home => self.move_cursor(CursorMove::Home),
            SearchKey::End => self.move_cursor(CursorMove::End),
            // `direction='up'`: the up arrow is `step(+1)`.
            SearchKey::Up => self.apply(SearchInput::Next),
            SearchKey::Down => self.apply(SearchInput::Previous),
            // `onSelect`, `onTab` (`mention`), `onShiftTab` (`insert path`).
            SearchKey::Enter => self.apply(SearchInput::Accept),
            SearchKey::Tab => self.apply(SearchInput::Mention),
            SearchKey::BackTab => self.apply(SearchInput::InsertPath),
            SearchKey::Escape => self.apply(SearchInput::Cancel),
        }
    }

    /// `handleQueryChange`'s terminal half: refresh the list for the query.
    ///
    /// Legacy streams `rg` in 100 ms-debounced chunks and merges them with
    /// [`append_matches`]; this port searches synchronously and merges the same
    /// way, so the end state matches once `rg` has closed. The previous list is
    /// narrowed client-side first — `setMatches` filters it before the debounce
    /// fires — so something stays on screen instead of a blank flash.
    ///
    /// Wiring the streaming path means calling [`parse_ripgrep_line`] on each
    /// `rg -n --no-heading` chunk (legacy `_temp4`,
    /// `GlobalSearchDialog.tsx:268-282`) instead of walk-then-parse; that is
    /// the one change this port has deferred, which is why the parser is
    /// retained but unused.
    pub fn run_search(&mut self, root: &Path) {
        if self.query.trim().is_empty() {
            self.matches.clear();
            self.truncated = false;
            self.searching = false;
            self.focused = None;
            self.preview = None;
            self.preview_for = None;
            return;
        }
        self.matches = narrow_matches(&self.matches, &self.query);
        if self
            .focused
            .is_some_and(|index| index >= self.matches.len())
        {
            self.focused = None;
        }
        self.searching = true;
        let (found, truncated) = search_workspace(root, &self.query);
        let (merged, capped) = append_matches(&self.matches, &found);
        self.apply_results(merged, truncated || capped, false);
        self.sync_preview(root);
    }

    /// `readFileInRange` for the focused match, idempotent per `file:line`.
    ///
    /// The host calls this after any input that can move the focus; a repeat
    /// call for the match already on screen is a no-op, and an unreadable file
    /// (or binary content) lands on [`PREVIEW_UNAVAILABLE`] — legacy's `catch`
    /// arm for the preview pane.
    pub fn sync_preview(&mut self, root: &Path) {
        let Some(matched) = self.focused().cloned() else {
            self.preview = None;
            self.preview_for = None;
            return;
        };
        let key = (matched.file.clone(), matched.line);
        if self.preview.is_some() && self.preview_for.as_ref() == Some(&key) {
            return;
        }
        self.preview = Some(read_preview(root, &matched));
        self.preview_for = Some(key);
    }

    /// The visible query and the caret column within it. Align both ends of
    /// the scrolling window to graphemes so a wide character stays whole.
    fn query_window(&self, room: usize) -> (String, usize) {
        if self.query.is_empty() {
            return (crate::tty::truncate_to_width(PLACEHOLDER, room), 0);
        }
        let span = Span::raw(self.query.as_str());
        let mut glyphs = std::collections::VecDeque::new();
        // styled_graphemes omits control characters, including pasted tabs.
        let mut before_caret = self
            .query
            .chars()
            .take(self.cursor)
            .filter(|c| !c.is_control())
            .count();
        let mut cells = 0;
        let mut caret_cells = 0;
        let mut found_caret = false;
        for glyph in span.styled_graphemes(Style::default()) {
            let width = span_width(glyph.symbol);
            let chars = glyph.symbol.chars().count();
            if found_caret && cells + width > room {
                break;
            }
            cells += width;
            glyphs.push_back((glyph.symbol, width));
            if found_caret {
                continue;
            }
            found_caret = before_caret < chars;
            before_caret = before_caret.saturating_sub(chars);
            // An insertion point after the last glyph needs one free cell.
            // Within the query the cursor overlays the following glyph.
            let budget = room - usize::from(!found_caret);
            while cells > budget {
                cells -= glyphs
                    .pop_front()
                    .expect("window contains a visible glyph")
                    .1;
            }
            if found_caret && width > room {
                return ("…".into(), 0);
            }
            caret_cells = if found_caret { cells - width } else { cells };
        }
        (
            glyphs.into_iter().map(|(symbol, _)| symbol).collect(),
            caret_cells,
        )
    }

    fn render_inner(&self, width: u16, rows: u16, theme: &theme::Theme) -> super::ui::Rendered {
        let dim = Style::default().add_modifier(Modifier::DIM);
        let subtle = theme.style("subtle").unwrap_or(dim);
        let permission = theme
            .style("permission")
            .unwrap_or_default()
            .add_modifier(Modifier::BOLD);
        let suggestion = theme.style("suggestion").unwrap_or(dim);
        let inverse = Style::default().add_modifier(Modifier::REVERSED);
        let indent = Span::raw("  ");
        let w = usize::from(width.max(1));
        let on_right = preview_on_right(width);
        let list_w = Self::list_width(width);
        let max_path_width = (list_w.saturating_mul(2) / 5).max(20);
        let max_text_width = list_w.saturating_sub(max_path_width + 4).max(20);
        let preview_width = if on_right {
            (w.saturating_sub(list_w + 16)).max(40)
        } else {
            w.saturating_sub(6).max(1)
        };
        // `GlobalSearchDialog.tsx:50` then `FuzzyPicker.tsx:100`, which caps
        // the caller's count at the terminal height.
        let visible = capped_visible_results(rows, true);
        let start = window_start(self.focused, self.matches.len(), visible);
        let window_end = (start + visible).min(self.matches.len());

        // `Pane.tsx:55-80`: divider above the content, `paddingTop={1}`.
        let divider = Line::from(Span::styled(
            "\u{2500}".repeat(w.max(1)),
            theme.style("permission").unwrap_or(Style::default()),
        ));
        let mut lines = vec![Line::default(), divider];
        lines.push(Line::from(vec![
            indent.clone(),
            Span::styled(TITLE, permission),
        ]));
        lines.push(Line::default());
        // `direction='up'`: the list is column-reversed (`column-reverse`), so
        // items[0] renders nearest the search box at the bottom. Chrome rows
        // follow `CHROME_ROWS` + matchLabel when the list is empty.
        let mut list_rows: Vec<Line> = Vec::new();
        if self.matches.is_empty() {
            let empty = empty_message(self.searching, &self.query);
            list_rows.push(Line::from(vec![
                indent.clone(),
                Span::styled(empty, subtle),
            ]));
            for _ in 1..visible.max(1) {
                list_rows.push(Line::default());
            }
        } else {
            // Visible slice in reverse index order (items[0] at the bottom).
            for index in (start..window_end).rev() {
                let Some(matched) = self.matches.get(index) else {
                    continue;
                };
                let focused = self.focused == Some(index);
                let mut row = vec![indent.clone()];
                if focused {
                    row.push(Span::styled("\u{276f}", suggestion));
                    row.push(Span::raw(" "));
                } else {
                    row.push(Span::raw("  "));
                }
                let path = format!(
                    "{}:{}",
                    truncate_path_middle(&matched.file, max_path_width),
                    matched.line
                );
                row.push(Span::styled(path, subtle));
                row.push(Span::raw(" "));
                let snippet = crate::tty::truncate_to_width(
                    matched.text.trim_start(),
                    max_text_width.min(w.saturating_sub(4)),
                );
                for (text, inverse_) in highlight_spans(&snippet, &self.query) {
                    if inverse_ {
                        row.push(Span::styled(text, inverse));
                    } else {
                        row.push(Span::raw(text));
                    }
                }
                list_rows.push(Line::from(row));
            }
            // Pad the column to the full visible height (`Box height`).
            while list_rows.len() < visible {
                list_rows.push(Line::default());
            }
        }
        // `matchLabel` (`matches.length` > 0 ? "N+ matches…" : " ").
        let label = match_label(self.matches.len(), self.truncated, self.searching);
        let label_row = if self.matches.is_empty() {
            Line::from(vec![indent.clone(), Span::styled(label, subtle)])
        } else {
            Line::from(vec![indent.clone(), Span::styled(label, subtle)])
        };
        let focused_key = self
            .focused()
            .map(|matched| (matched.file.clone(), matched.line));
        // `renderPreview`'s gate: `preview.file === m.file && preview.line ===
        // m.line`, else the Loading arm. Without it a stale pane kept showing
        // the previous match's context after an arrow key.
        let preview_ready =
            self.preview.is_some() && self.preview_for.as_ref() == focused_key.as_ref();
        let mut preview_lines_buf: Vec<Line> = Vec::new();
        if preview_ready {
            if let (Some(content), Some(matched)) = (&self.preview, self.focused()) {
                let path = truncate_path_middle(&matched.file, preview_width);
                preview_lines_buf.push(Line::from(vec![
                    indent.clone(),
                    Span::styled(format!("{path}:{}", matched.line), subtle),
                ]));
                // One row per file line: legacy maps each content line to a
                // single `<Text>` holding all of its highlight spans. Emitting
                // a row per span split a matching line across three rows.
                for line in content {
                    let shown = crate::tty::truncate_to_width(line, preview_width.min(w));
                    let mut row = vec![indent.clone()];
                    for (text, inverse_) in highlight_spans(&shown, &self.query) {
                        if inverse_ {
                            row.push(Span::styled(text, inverse));
                        } else {
                            row.push(Span::raw(text));
                        }
                    }
                    preview_lines_buf.push(Line::from(row));
                }
            }
        } else if self.focused().is_some() {
            // `LoadingState message="Loading…"`: a match is focused but its
            // context has not been read yet, or the rows on hand belong to a
            // different match.
            preview_lines_buf.push(Line::from(vec![
                indent.clone(),
                Span::styled("Loading\u{2026}", subtle),
            ]));
        }
        // Compose: right preview = row, bottom preview = column.
        if on_right {
            let total = list_rows.len().max(preview_lines_buf.len());
            for row in 0..total.max(1) {
                let left = list_rows.get(row).cloned().unwrap_or_default();
                let right = preview_lines_buf.get(row).cloned().unwrap_or_default();
                let mut combined = left;
                combined.spans.push(Span::raw("  "));
                combined.extend(right.spans);
                lines.push(combined);
            }
            // matchLabel sits under the list block on the right arm.
            lines.push(label_row);
        } else {
            lines.extend(list_rows);
            lines.push(label_row);
            lines.extend(preview_lines_buf);
        }
        // The search box (`SearchBox.tsx`): first row inside its rounded
        // border, placeholder when empty, caret at the cursor offset.
        let (query_indent, budget) = if w > 8 { (2, w - 8) } else { (0, w) };
        let (shown, caret_cells) = self.query_window(budget);
        let search_row = lines.len() as u16;
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(query_indent)),
            Span::styled(shown, subtle),
        ]));
        // `Byline.tsx` hints: `↑/↓ navigate · Enter open in editor · Tab
        // mention · shift+tab insert path · Esc cancel`.
        let compact = width < 120;
        let mut hints = vec![
            Span::styled("\u{2191}/\u{2193}", subtle),
            Span::raw(if compact { " nav" } else { " navigate" }),
            Span::styled(" · Enter ", subtle),
            Span::raw(if compact { "open" } else { SELECT_ACTION }),
            Span::styled(" · Tab ", subtle),
            Span::raw(TAB_ACTION),
        ];
        if !compact {
            hints.push(Span::styled(" · shift+tab ", subtle));
            hints.push(Span::raw(SHIFT_TAB_ACTION));
        }
        hints.push(Span::styled(" · Esc ", subtle));
        hints.push(Span::raw("cancel"));
        lines.push(Line::from({
            let mut row = vec![indent.clone()];
            row.extend(hints);
            row
        }));
        let height = lines.len() as u16;
        let mut buffer = Buffer::empty(Rect::new(0, 0, width.max(1), height));
        Paragraph::new(lines).render(Rect::new(0, 0, width.max(1), height), &mut buffer);
        super::ui::Rendered::new(
            buffer,
            Some(((query_indent + caret_cells) as u16, search_row)),
        )
    }

    /// [`Self::render`] with an explicit palette (see
    /// `ModelPickerState::render_with_theme`).
    pub fn render_with_theme(
        &self,
        width: u16,
        rows: u16,
        theme: &theme::Theme,
    ) -> super::ui::Rendered {
        self.render_inner(width, rows, theme)
    }

    pub fn render(&self, width: u16, rows: u16) -> super::ui::Rendered {
        self.render_with_theme(width, rows, &theme::current())
    }
}
