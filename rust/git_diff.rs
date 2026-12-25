//! Git diff parsers — port of the pure half of `src/utils/gitDiff.ts`.
//!
//! Legacy's module has three parsers plus three async fetchers:
//!
//! * [`parse_shortstat`] (`:371-382`) — the O(1) probe over
//!   `git diff --shortstat`.
//! * [`parse_git_numstat`] (`:148-189`) — `git diff --numstat` into totals and
//!   per-file counts, including git's `-`/`-` binary marker.
//! * [`parse_git_diff`] (`:200-298`) — unified `git diff` into per-file hunks,
//!   with the legacy 50-file / 1 MB / 400-line caps.
//! * [`parse_raw_diff_to_tool_use_diff`] (`:448-481`) and
//!   [`synthetic_diff_from_content`] (`:504-531`) — the pure builders behind
//!   `fetchSingleFileGitDiff`.
//!
//! The `/diff` dialog fetches through `tty::diff_dialog::DiffData::load` and
//! uses these parsers and bounds so its 50-file / 1 MB / 400-line behaviour is
//! shared with the pure parser tests. FileEdit/FileWrite use their own content
//! diff path; `fetchSingleFileGitDiff` remains unported.
//!
//! # JS fidelity
//!
//! Two behaviours are easy to get wrong and are pinned by the golden fixture:
//!
//! 1. **Maps keep insertion order.** `perFileStats` and `hunks` are JS `Map`s;
//!    [`OrderedMap`] preserves that order (and `set`'s replace-in-place rule)
//!    instead of sorting like `BTreeMap`.
//! 2. **JavaScript string semantics.** `trim`, `split`, regex `\s`, `\d`,
//!    `parseInt`, and `.` are all JS-defined, not Rust-defined. `trim` uses the
//!    JS whitespace set (U+FEFF included, U+0085 excluded); `\d` is `[0-9]`;
//!    `.` in the file header excludes all four JS line terminators, which is
//!    why a CRLF unified diff yields no files at all (the trailing `\r` makes
//!    the header regex fail); `.length` counts UTF-16 code units, not bytes;
//!    and the `diff --git` split recognizes `\n`, `\r`, U+2028 and U+2029 as
//!    line starts.

use std::{collections::HashSet, sync::OnceLock};

use regex::Regex;

use crate::attachments::PatchHunk;

/// `MAX_FILES` (`src/utils/gitDiff.ts:36`): per-file detail cap.
pub const MAX_FILES: usize = 50;

/// `MAX_DIFF_SIZE_BYTES` (`src/utils/gitDiff.ts:37`): skip diffs larger than
/// 1 MB, measured the way JS measures `.length` (UTF-16 code units).
pub const MAX_DIFF_SIZE_BYTES: usize = 1_000_000;

/// `MAX_LINES_PER_FILE` (`src/utils/gitDiff.ts:38`): GitHub's auto-load limit.
/// `tty/diff.rs` carries its own copy for the renderer.
pub const MAX_LINES_PER_FILE: usize = 400;

/// `MAX_FILES_FOR_DETAILS` (`src/utils/gitDiff.ts:39`): above this many files
/// the fetcher returns totals only.
pub const MAX_FILES_FOR_DETAILS: usize = 500;

/// `GitDiffStats` (`src/utils/gitDiff.ts:16-20`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitDiffStats {
    pub files_count: usize,
    pub lines_added: i64,
    pub lines_removed: i64,
}

/// `PerFileStats` (`src/utils/gitDiff.ts:22-27`).
///
/// `is_untracked` is `Option<bool>` because legacy's field is optional
/// (`isUntracked?: boolean`): tracked entries omit the key entirely, and only
/// `fetchUntrackedFiles` sets it to `true`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerFileStats {
    pub added: i64,
    pub removed: i64,
    pub is_binary: bool,
    pub is_untracked: Option<bool>,
    /// Source of a rename/copy in the machine-readable `-z` format.
    pub source_path: Option<String>,
}

/// An insertion-ordered map with JS `Map`'s `set` semantics: assigning an
/// existing key replaces the value in place and keeps the original position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderedMap<T> {
    entries: Vec<(String, T)>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<T> OrderedMap<T> {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&T> {
        self.entries
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value)
    }

    /// `Map.prototype.set`, including the replace-in-place rule.
    pub fn insert(&mut self, key: impl Into<String>, value: T) {
        let key = key.into();
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|(existing, _)| existing == &key)
        {
            entry.1 = value;
        } else {
            self.entries.push((key, value));
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &T)> {
        self.entries
            .iter()
            .map(|(key, value)| (key.as_str(), value))
    }

    pub fn entries(&self) -> &[(String, T)] {
        &self.entries
    }

    pub fn into_entries(self) -> Vec<(String, T)> {
        self.entries
    }
}

impl<T> Default for OrderedMap<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// `NumstatResult` (`src/utils/gitDiff.ts:137-140`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NumstatResult {
    pub stats: GitDiffStats,
    pub per_file_stats: OrderedMap<PerFileStats>,
}

/// `GitDiffResult` (`src/utils/gitDiff.ts:29-33`). The fetcher returns the same
/// shape with empty maps when it only needs totals.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct GitDiffResult {
    pub stats: GitDiffStats,
    pub per_file_stats: OrderedMap<PerFileStats>,
    pub hunks: OrderedMap<Vec<PatchHunk>>,
}

/// `ToolUseDiff['status']` (`src/utils/gitDiff.ts:388`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ToolUseDiffStatus {
    Modified,
    Added,
}

impl ToolUseDiffStatus {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            ToolUseDiffStatus::Modified => "modified",
            ToolUseDiffStatus::Added => "added",
        }
    }
}

/// `ToolUseDiff` (`src/utils/gitDiff.ts:386-395`).
///
/// `repository` is the GitHub `owner/repo` from `getCachedRepository()`; the
/// pure parsers leave it `None` and `fetchSingleFileGitDiff` fills it in.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ToolUseDiff {
    pub filename: String,
    pub status: ToolUseDiffStatus,
    pub additions: i64,
    pub deletions: i64,
    pub changes: i64,
    pub patch: String,
    pub repository: Option<String>,
}

/// JS `String.prototype.trim`'s whitespace set: WhiteSpace ∪ LineTerminator.
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// JavaScript `.length`: UTF-16 code units, not UTF-8 bytes.
fn js_length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `parseInt(text, 10) || 0`.
///
/// Accepts the same prefix JS does (leading whitespace, one sign, then decimal
/// digits, stopping at the first non-digit). `NaN` and `0` both collapse to 0
/// through `|| 0`. Accumulation saturates instead of wrapping for absurd
/// inputs; git's counters never approach the bound.
fn js_parse_int10(text: &str) -> i64 {
    let text = js_trim(text);
    let mut characters = text.chars().peekable();
    let negative = match characters.peek() {
        Some('-') => {
            characters.next();
            true
        }
        Some('+') => {
            characters.next();
            false
        }
        _ => false,
    };
    let mut value: i64 = 0;
    let mut saw_digit = false;
    for character in characters {
        let Some(digit) = character.to_digit(10) else {
            break;
        };
        saw_digit = true;
        value = value.saturating_mul(10).saturating_add(i64::from(digit));
    }
    if !saw_digit {
        return 0;
    }
    if negative {
        value.saturating_neg()
    } else {
        value
    }
}

/// JS `\s` as a regex character class (safe to interpolate with `{JS_WS}`).
const JS_WS: &str = r"[\t\n\x0b\x0c\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";

/// `/^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/` (`gitDiff.ts:234-236`).
fn hunk_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^@@ -([0-9]+)(?:,([0-9]+))? \+([0-9]+)(?:,([0-9]+))? @@")
            .expect("hunk header regex")
    })
}

/// Git C-quotes individual pathnames. Octal escapes encode bytes of a single
/// UTF-8 string, so decode the bytes together, including any literal runs.
fn unquote_git_path(path: &str) -> Option<String> {
    let mut bytes = path.strip_prefix('"')?.strip_suffix('"')?.bytes();
    let mut out = Vec::with_capacity(bytes.len());
    while let Some(byte) = bytes.next() {
        out.push(match byte {
            b'"' => return None,
            b'\\' => match bytes.next()? {
                escaped @ (b'\\' | b'"') => escaped,
                b'a' => 7,
                b'b' => 8,
                b't' => b'\t',
                b'n' => b'\n',
                b'v' => 11,
                b'f' => 12,
                b'r' => b'\r',
                first @ b'0'..=b'3' => {
                    let (second @ b'0'..=b'7', third @ b'0'..=b'7') =
                        (bytes.next()?, bytes.next()?)
                    else {
                        return None;
                    };
                    (first - b'0') * 64 + (second - b'0') * 8 + (third - b'0')
                }
                _ => return None,
            },
            literal => literal,
        });
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// The two paths in the first line can each contain " b/". Git spells out
/// the exact destination before the first hunk, or the source for deletions.
fn patch_path(file_diff: &str) -> Option<String> {
    let mut lines = file_diff.split('\n');
    let header = lines.next()?;
    if !(header.starts_with("a/") || header.starts_with("\"a/"))
        || header.contains(['\r', '\u{2028}', '\u{2029}'])
    {
        return None;
    }
    let mut source = None;
    for line in lines.take_while(|line| !line.starts_with("@@")) {
        if let Some(path) = line.strip_prefix("--- ") {
            source = Some(path);
        } else if let Some(path) = line.strip_prefix("+++ ") {
            let (name, prefix) = if path == "/dev/null" {
                (source?, "a/")
            } else {
                (path, "b/")
            };
            let name = name.strip_suffix('\t').unwrap_or(name);
            let decoded = unquote_git_path(name);
            return decoded
                .as_deref()
                .unwrap_or(name)
                .strip_prefix(prefix)
                .map(str::to_owned);
        } else if let Some(path) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            return Some(unquote_git_path(path).unwrap_or_else(|| path.to_owned()));
        }
    }
    // Abbreviated patches may contain only the two-path header and hunks.
    if let Some(index) = header.find(" \"b/") {
        return unquote_git_path(&header[index + 1..])?
            .strip_prefix("b/")
            .map(str::to_owned);
    }
    if let Some((old, new)) = header.split_at_checked(header.len() / 2)
        && let Some(path) = old.strip_prefix("a/")
        && new.strip_prefix(" b/") == Some(path)
    {
        return Some(path.to_owned());
    }
    let separator = if header.starts_with('"') {
        "\" b/"
    } else {
        " b/"
    };
    let (_, path) = header.split_once(separator)?;
    (!path.is_empty()).then(|| path.to_owned())
}

/// `/^diff --git /m` (`gitDiff.ts:207`).
///
/// Rust's `(?m)` only treats `\n` as a line start, while JS also starts lines
/// after `\r`, U+2028 and U+2029; this splitter implements the JS rule and
/// removes the marker, exactly like `String.prototype.split`.
fn split_file_diffs(stdout: &str) -> Vec<&str> {
    const MARKER: &str = "diff --git ";
    let mut starts = Vec::new();
    if stdout.starts_with(MARKER) {
        starts.push(0);
    }
    for (index, character) in stdout.char_indices() {
        if matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            let start = index + character.len_utf8();
            if stdout[start..].starts_with(MARKER) {
                starts.push(start);
            }
        }
    }
    if starts.is_empty() {
        return if stdout.is_empty() {
            Vec::new()
        } else {
            vec![stdout]
        };
    }
    let mut segments = Vec::new();
    let mut consumed = 0;
    for start in starts {
        if start > consumed {
            segments.push(&stdout[consumed..start]);
        }
        consumed = start + MARKER.len();
    }
    if consumed < stdout.len() {
        segments.push(&stdout[consumed..]);
    }
    // `.filter(Boolean)`: drop empty split segments.
    segments
        .into_iter()
        .filter(|segment| !segment.is_empty())
        .collect()
}

/// In human-readable numstat, Git compresses shared directories around a
/// rename. The dialog uses `-z` to keep literal braces and arrows unambiguous.
fn numstat_path(path: &str) -> String {
    if let Some(decoded) = unquote_git_path(path) {
        return decoded;
    }
    let Some((from, to)) = path.split_once(" => ") else {
        return path.to_owned();
    };
    if let (Some((prefix, _)), Some((new, suffix))) = (from.rsplit_once('{'), to.split_once('}')) {
        return format!("{prefix}{new}{suffix}");
    }
    unquote_git_path(to).unwrap_or_else(|| to.to_owned())
}

/// `parseGitNumstat` (`src/utils/gitDiff.ts:148-189`).
///
/// Format: `<added>\t<removed>\t<filename>`. Lines with fewer than three
/// tab-separated fields are ignored *and* do not count as files. A `-` in
/// either count marks a binary file and zeroes both counts. `filesCount` covers
/// every valid line; `per_file_stats` stores only the first [`MAX_FILES`] keys.
/// With `-z`, rename/copy entries use `<added>\t<removed>\t\0old\0new\0`.
pub fn parse_git_numstat(stdout: &str) -> NumstatResult {
    let mut stats = GitDiffStats::default();
    let mut per_file_stats = OrderedMap::new();
    let nul = stdout.contains('\0');
    let mut records = stdout.split_terminator(if nul { '\0' } else { '\n' });
    while let Some(line) = records.next() {
        let mut fields = line.splitn(3, '\t');
        let (Some(add), Some(remove), Some(mut path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let source_path = if nul && path.is_empty() {
            let (Some(source), Some(destination)) = (records.next(), records.next()) else {
                break;
            };
            path = destination;
            Some(source)
        } else {
            None
        };
        stats.files_count = stats.files_count.saturating_add(1);
        let is_binary = add == "-" || remove == "-";
        let file_added = if is_binary { 0 } else { js_parse_int10(add) };
        let file_removed = if is_binary { 0 } else { js_parse_int10(remove) };
        // A crafted numstat document can repeat `i64::MAX`; saturate instead of
        // panicking in debug builds.
        stats.lines_added = stats.lines_added.saturating_add(file_added);
        stats.lines_removed = stats.lines_removed.saturating_add(file_removed);
        if per_file_stats.len() < MAX_FILES {
            per_file_stats.insert(
                if nul {
                    path.to_owned()
                } else {
                    numstat_path(path.trim_end_matches('\r'))
                },
                PerFileStats {
                    added: file_added,
                    removed: file_removed,
                    is_binary,
                    is_untracked: None,
                    source_path: source_path.map(str::to_owned),
                },
            );
        }
    }

    NumstatResult {
        stats,
        per_file_stats,
    }
}

/// Missing hunks are normal for mode changes, empty files and pure renames.
/// Keep the actual limits hit by the parser alongside the hunk map.
#[derive(Default)]
pub(crate) struct ParsedPatch {
    pub hunks: OrderedMap<Vec<PatchHunk>>,
    pub oversized: HashSet<String>,
    pub truncated: HashSet<String>,
}

/// `parseGitDiff` (`src/utils/gitDiff.ts:200-298`).
///
/// Splits on `diff --git`, takes the `b/` path from each header (rename-safe:
/// the new path wins), and collects hunk content. Metadata lines (`index`,
/// `---`, `+++`, mode/new/deleted file, `Binary files`) are skipped, as is a
/// binary diff's missing hunk. A file without hunks is absent from the result.
///
/// Caps: at most [`MAX_FILES`] files, files whose diff exceeds
/// [`MAX_DIFF_SIZE_BYTES`] are skipped entirely, and only the first
/// [`MAX_LINES_PER_FILE`] content lines per file are retained.
#[allow(dead_code)] // Map-only interface for callers that don't display limits.
pub fn parse_git_diff(stdout: &str) -> OrderedMap<Vec<PatchHunk>> {
    parse_git_diff_with_limits(stdout).hunks
}

pub(crate) fn parse_git_diff_with_limits(stdout: &str) -> ParsedPatch {
    let mut result = ParsedPatch::default();
    if js_trim(stdout).is_empty() {
        return result;
    }

    for file_diff in split_file_diffs(stdout) {
        if result.hunks.len() >= MAX_FILES {
            break;
        }
        let Some(file_path) = patch_path(file_diff) else {
            continue;
        };
        if js_length(file_diff) > MAX_DIFF_SIZE_BYTES {
            result.oversized.insert(file_path);
            continue;
        }

        let mut file_hunks: Vec<PatchHunk> = Vec::new();
        let mut current_hunk: Option<PatchHunk> = None;
        let mut line_count = 0usize;

        for line in file_diff.split_terminator('\n').skip(1) {
            if let Some(captures) = hunk_header_re().captures(line) {
                if line_count >= MAX_LINES_PER_FILE {
                    result.truncated.insert(file_path.clone());
                    break;
                }
                if let Some(hunk) = current_hunk.take() {
                    file_hunks.push(hunk);
                }
                current_hunk = Some(PatchHunk {
                    old_start: capture_u64(&captures, 1, 0),
                    old_lines: capture_u64(&captures, 2, 1),
                    new_start: capture_u64(&captures, 3, 0),
                    new_lines: capture_u64(&captures, 4, 1),
                    lines: Vec::new(),
                });
                continue;
            }

            // Inside a hunk, `+++` and `---` are ordinary changed text.
            if let Some(hunk) = current_hunk.as_mut()
                && (line.starts_with('+')
                    || line.starts_with('-')
                    || line.starts_with(' ')
                    || line.is_empty())
            {
                if line_count >= MAX_LINES_PER_FILE {
                    result.truncated.insert(file_path.clone());
                    break;
                }
                hunk.lines.push(line.to_owned());
                line_count += 1;
            }
        }

        if let Some(hunk) = current_hunk {
            file_hunks.push(hunk);
        }
        if !file_hunks.is_empty() {
            result.hunks.insert(file_path, file_hunks);
        }
    }

    result
}

fn capture_u64(captures: &regex::Captures<'_>, index: usize, default: u64) -> u64 {
    match captures.get(index) {
        // The hunk-header regex only admits ASCII digits. Accumulate with
        // saturation so a crafted header cannot panic or silently wrap.
        Some(capture) => capture.as_str().bytes().fold(0u64, |value, byte| {
            value
                .saturating_mul(10)
                .saturating_add(u64::from(byte - b'0'))
        }),
        None => default,
    }
}

/// `parseShortstat` (`src/utils/gitDiff.ts:371-382`).
///
/// Matches `"N files changed[, N insertions(+)][, N deletions(-)]"` anywhere in
/// the output, with JS `\s` between tokens and optional counts defaulting to 0.
/// Returns `None` when the line does not match at all.
pub fn parse_shortstat(stdout: &str) -> Option<GitDiffStats> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let regex = RE.get_or_init(|| {
        Regex::new(&format!(
            r"([0-9]+){JS_WS}+files?{JS_WS}+changed(?:,{JS_WS}+([0-9]+){JS_WS}+insertions?\(\+\))?(?:,{JS_WS}+([0-9]+){JS_WS}+deletions?\(-\))?"
        ))
        .expect("shortstat regex")
    });
    let captures = regex.captures(stdout)?;
    Some(GitDiffStats {
        // `[0-9]+` can describe more than the destination type holds in a
        // malformed/hostile output; saturate rather than wrap.
        files_count: usize::try_from(capture_u64(&captures, 1, 0)).unwrap_or(usize::MAX),
        lines_added: i64::try_from(capture_u64(&captures, 2, 0)).unwrap_or(i64::MAX),
        lines_removed: i64::try_from(capture_u64(&captures, 3, 0)).unwrap_or(i64::MAX),
    })
}

/// `parseRawDiffToToolUseDiff` (`src/utils/gitDiff.ts:448-481`).
///
/// Keeps only the hunk content (from the first `@@`) as `patch` and counts
/// `+`/`-` lines, excluding the `+++`/`---` file headers. A diff without hunks
/// yields an empty patch and zero counts.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_raw_diff_to_tool_use_diff(
    filename: &str,
    raw_diff: &str,
    status: ToolUseDiffStatus,
) -> ToolUseDiff {
    let mut patch_lines: Vec<&str> = Vec::new();
    let mut in_hunks = false;
    let mut additions = 0i64;
    let mut deletions = 0i64;
    for line in raw_diff.split('\n') {
        if line.starts_with("diff --git ") {
            in_hunks = false;
        } else if line.starts_with("@@") {
            in_hunks = true;
        }
        if in_hunks {
            patch_lines.push(line);
            if line.starts_with('+') {
                additions = additions.saturating_add(1);
            } else if line.starts_with('-') {
                deletions = deletions.saturating_add(1);
            }
        }
    }
    ToolUseDiff {
        filename: filename.to_owned(),
        status,
        additions,
        deletions,
        changes: additions.saturating_add(deletions),
        patch: patch_lines.join("\n"),
        repository: None,
    }
}

/// `generateSyntheticDiff` (`src/utils/gitDiff.ts:504-531`), with the file read
/// lifted out.
///
/// For an untracked file every line is an addition. The only trailing line
/// dropped is the empty string a final newline produces; a genuinely blank last
/// line is kept. `content` is assumed to have passed the caller's
/// [`MAX_DIFF_SIZE_BYTES`] check.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn synthetic_diff_from_content(filename: &str, content: &str) -> ToolUseDiff {
    let mut lines: Vec<&str> = content.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let line_count = lines.len();
    let added_lines = lines
        .iter()
        .map(|line| format!("+{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let patch = format!("@@ -0,0 +1,{line_count} @@\n{added_lines}");
    ToolUseDiff {
        filename: filename.to_owned(),
        status: ToolUseDiffStatus::Added,
        additions: i64::try_from(line_count).unwrap_or(i64::MAX),
        deletions: 0,
        changes: i64::try_from(line_count).unwrap_or(i64::MAX),
        patch,
        repository: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nul_numstat_preserves_literal_names_and_reads_rename_pairs() {
        let result = parse_git_numstat(concat!(
            "1\t2\t\0old\tname\0new\nname\0",
            "-\t-\t\"a => b\"\0",
            "3\t0\t trailing \0",
            "4\t0\t\0incomplete\0",
        ));
        assert_eq!(result.stats.files_count, 3);
        assert_eq!(
            (result.stats.lines_added, result.stats.lines_removed),
            (4, 2)
        );
        let stats = result.per_file_stats;
        assert_eq!(
            stats.get("new\nname").unwrap().source_path.as_deref(),
            Some("old\tname")
        );
        assert!(stats.get("\"a => b\"").unwrap().is_binary);
        assert_eq!(stats.get(" trailing ").unwrap().added, 3);
    }

    #[test]
    fn textual_numstat_matches_c_quoted_and_renamed_patches() {
        let quoted = r#"\344\270\255\346\226\207\t\"x\"\\y"#;
        let stats = parse_git_numstat(&format!(
            "1\t0\t\"{quoted}\"\n1\t0\tsrc/{{old dir => new dir}}/f\n"
        ));
        let hunks = parse_git_diff(&format!(
            "diff --git \"a/{quoted}\" \"b/{quoted}\"\n@@ -0,0 +1 @@\n+first\n\
             diff --git a/src/old dir/f b/src/new dir/f\nrename to src/new dir/f\n@@ -0,0 +1 @@\n+second\n"
        ));
        for name in ["中文\t\"x\"\\y", "src/new dir/f"] {
            assert_eq!(stats.per_file_stats.get(name).unwrap().added, 1);
            assert_eq!(hunks.get(name).unwrap()[0].lines.len(), 1);
        }
        assert!(unquote_git_path(r#""\400""#).is_none());
        assert!(unquote_git_path(r#""\10""#).is_none());
    }

    #[test]
    fn ambiguous_header_and_deleted_paths_keep_the_whole_name() {
        let hunks = parse_git_diff(concat!(
            "diff --git a/a b/path b/a b/path\n@@ -0,0 +1 @@\n+one\n",
            "diff --git a/old b/dir b/new b/name\n--- a/old b/dir\t\n+++ b/new b/name\t\n@@ -0,0 +1 @@\n+two\n",
            "diff --git a/gone b/f b/gone b/f\n--- a/gone b/f\t\n+++ /dev/null\n@@ -1 +0,0 @@\n-three\n",
        ));
        assert_eq!(hunks.get("a b/path").unwrap()[0].lines, ["+one"]);
        assert_eq!(hunks.get("new b/name").unwrap()[0].lines, ["+two"]);
        assert_eq!(hunks.get("gone b/f").unwrap()[0].lines, ["-three"]);
    }

    #[test]
    fn header_like_content_is_retained_and_counted_once() {
        let raw = "diff --git a/p b/p\n--- a/p\n+++ b/p\n@@ -1 +1 @@\n---old\n+++new\n";
        let hunks = parse_git_diff(raw);
        assert_eq!(hunks.get("p").unwrap()[0].lines, ["---old", "+++new"]);
        let tool = parse_raw_diff_to_tool_use_diff("p", raw, ToolUseDiffStatus::Modified);
        assert_eq!((tool.additions, tool.deletions), (1, 1));
    }

    #[test]
    fn exact_cap_is_complete_but_an_extra_context_row_or_hunk_is_truncated() {
        let exact = format!(
            "diff --git a/p b/p\n@@ -1,400 +1,400 @@\n{}",
            " context\n".repeat(MAX_LINES_PER_FILE)
        );
        assert!(parse_git_diff_with_limits(&exact).truncated.is_empty());
        for extra in [" context\n", "@@ -900 +900 @@\n-a\n+b\n"] {
            let patch = parse_git_diff_with_limits(&format!("{exact}{extra}"));
            assert!(patch.truncated.contains("p"));
            let hunks = patch.hunks.get("p").unwrap();
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].lines.len(), MAX_LINES_PER_FILE);
        }
    }

    #[test]
    fn only_oversized_patches_hit_the_size_limit() {
        let patch = parse_git_diff_with_limits(&format!(
            "diff --git a/old b/new\nrename from old\nrename to new\n\
             diff --git a/huge b/huge\n@@ -0,0 +1 @@\n+{}\n",
            "x".repeat(MAX_DIFF_SIZE_BYTES)
        ));
        assert!(patch.hunks.is_empty());
        assert_eq!(patch.oversized, HashSet::from(["huge".to_owned()]));
    }
}
