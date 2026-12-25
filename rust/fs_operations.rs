//! The chunked file readers of `src/utils/fsOperations.ts` (633-770): reads
//! bounded by bytes instead of lines, so a caller can touch the head or tail of
//! a file that never fits in memory.
//!
//! The path-resolution half of that legacy module already has owners here
//! (`safeResolvePath` → `permissions::safe_resolve_path`,
//! `resolveDeepestExistingAncestorSync` → `permissions::resolve_deepest_existing_ancestor`,
//! the workspace resolvers → `tools::workspace`); these three readers are the
//! half no Rust file had taken. They are pure `File` + `Seek` code with no
//! dependency on the tool layer, which is why they are their own module.
//!
//! # Consumers
//!
//! Legacy's readers feed the prompt-history loop (`history.ts:118` iterates
//! `readLinesReverse(historyPath)` newest-first) and the background-task output
//! views (`utils/task/diskOutput.ts:310` resumes `readFileRange` from a byte
//! offset, while `:336` tails 8 MiB through `tailFile`). Each reader has a
//! production consumer here:
//!
//! * `read_lines_reverse` streams `tty.rs::read_history` newest-first.
//! * `tail_file` is the bounded read behind
//!   `tools/background_tasks.rs::read_output`/`output_text`, the live
//!   `TaskOutput` path, including legacy's `[NKB of earlier output omitted]`
//!   marker for files past the 8 MiB window.
//! * `read_file_range` backs `BackgroundTasks::read_output_delta`/
//!   `read_output_range`, the ported `getTaskOutputDelta` byte-offset view, and
//!   `BackgroundTasks::collect_output_offsets`/`apply_output_offsets`, the
//!   offset half of `utils/task/framework.ts`'s attachment loop (`:189-249`).
//!   The poll loop still has no runtime caller — `/tasks` is the lifecycle
//!   registry and the interactive host does not poll tool tasks — so this is
//!   production API without a live call site; the tail view is live.
//!
//! ## r98 verdict: WIRE — behaviour confirmed live
//!
//! The legacy readers are reachable from this tree (not gated); re-probed under
//! bun against the real `src/utils/fsOperations.ts` (`.tmp-probe/fs-ops-probe.ts`),
//! every observable result matches this module's unit tests byte-for-byte
//! (window/clamp/at-end, tail, newest-first, `\r` retention, 4 KiB-spanning line,
//! interior-blank skip). Live legacy consumers:
//! `history.ts:118` (`readLinesReverse`), `utils/task/diskOutput.ts:310` +
//! `TaskOutput.ts:114,300` + `LocalShellTask.tsx:60` + `ShellDetailDialog.tsx:37`
//! (`readFileRange`/`tailFile`).
//!
//! The two Rust consumers were in files the r98 lane did not own, so that round
//! returned hunks instead of applying them:
//! 1. `rust/tty.rs::read_history` — wired in r98: streams `read_lines_reverse`.
//! 2. `rust/tools/background_tasks.rs::read_output` — wired in r152: the live
//!    `TaskOutput` path tails through `tail_file`, and the byte-offset view is
//!    `read_output_range`/`read_output_delta` over `read_file_range`.
//!
//! # This module is not `readFileInRange.ts`
//!
//! `src/utils/readFileInRange.ts` is the LINE-oriented reader the `Read` tool
//! calls (`FileReadTool.ts:1022`), and its port lives in
//! `crate::attachments::{read_file_in_range, read_file_in_range_from_str}`
//! (including `FileTooLargeError` and the `truncateOnByteLimit` clamp). The
//! `read_file_range` above is the BYTE-window reader of
//! `src/utils/fsOperations.ts:644-680`, which serves background-task output and
//! history; it cannot satisfy a line range, so it is not wired into `Read`.
//! `tools/file_tools.rs::render_read_output` calls the attachments reader for
//! selection, which is the wiring recorded in this round's inventory row.

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[path = "platform.rs"]
pub(crate) mod platform;

/// `ReadFileRangeResult` (`src/utils/fsOperations.ts:633-638`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadFileRangeResult {
    pub content: String,
    pub bytes_read: usize,
    pub bytes_total: u64,
}

/// `readFileRange` (`src/utils/fsOperations.ts:644-680`): up to `max_bytes`
/// from `offset`, or `None` when the file is not larger than the offset.
///
/// `content` decodes with `String::from_utf8_lossy`, which is
/// `Buffer.toString('utf8')`'s replacement semantics: a multi-byte sequence
/// split by the edge of the window becomes U+FFFD rather than panicking.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_file_range(
    path: &Path,
    offset: u64,
    max_bytes: u64,
) -> std::io::Result<Option<ReadFileRangeResult>> {
    let mut file = std::fs::File::open(path)?;
    let size = file.seek(SeekFrom::End(0))?;
    if size <= offset {
        // `fsOperations.ts:652-654`: "Returns null if the file is smaller than
        // the offset" — equality included.
        return Ok(None);
    }
    let to_read = std::cmp::min(size - offset, max_bytes);
    let mut bytes = vec![0u8; to_read as usize];
    file.seek(SeekFrom::Start(offset))?;
    let filled = read_into(&mut file, &mut bytes);
    Ok(Some(ReadFileRangeResult {
        content: String::from_utf8_lossy(&bytes[..filled]).into_owned(),
        bytes_read: filled,
        bytes_total: size,
    }))
}

/// `tailFile` (`src/utils/fsOperations.ts:682-720`): the last `max_bytes` of
/// the file, or the whole file when it is smaller. An empty file yields empty
/// content with zero counts.
pub fn tail_file(path: &Path, max_bytes: u64) -> std::io::Result<ReadFileRangeResult> {
    let mut file = std::fs::File::open(path)?;
    let size = file.seek(SeekFrom::End(0))?;
    if size == 0 {
        // `fsOperations.ts:687-689`.
        return Ok(ReadFileRangeResult {
            content: String::new(),
            bytes_read: 0,
            bytes_total: 0,
        });
    }
    let offset = size.saturating_sub(max_bytes);
    let to_read = (size - offset) as usize;
    let mut bytes = vec![0u8; to_read];
    file.seek(SeekFrom::Start(offset))?;
    let filled = read_into(&mut file, &mut bytes);
    Ok(ReadFileRangeResult {
        content: String::from_utf8_lossy(&bytes[..filled]).into_owned(),
        bytes_read: filled,
        bytes_total: size,
    })
}

/// The `CHUNK_SIZE` constant of `readLinesReverse` (`fsOperations.ts:728`):
/// 4 KiB, with the raw-byte remainder carrying a split line — and a split
/// multi-byte character — across chunk boundaries.
const REVERSE_CHUNK_SIZE: usize = 1024 * 4;

/// `readLinesReverse` (`src/utils/fsOperations.ts:722-768`) as a lazy iterator:
/// lines from the end of the file, 4 KiB of it at a time, so the newest history
/// entries cost one chunk instead of the whole file.
///
/// Byte-exactness notes, each load-bearing:
///
/// * The remainder between chunks is **raw bytes**, never a decoded string —
///   decoding per chunk would turn a multi-byte sequence split at the boundary
///   into U+FFFD on both sides, which for `history.jsonl` means `JSON.parse`
///   throws and the entry is silently dropped (`fsOperations.ts:734-737` says
///   exactly this).
/// * Each window is scanned backwards up to the next `\n`. Only the unfinished
///   line spans windows; bytes already scanned are not searched again.
/// * Empty lines are skipped (`if (line)`, `:756`), so a trailing `\n` yields
///   nothing for the position after it. `\r\n` files keep the `\r` — legacy
///   never strips it.
/// * The file's first line has no preceding newline; whatever the final
///   remainder holds is yielded when position reaches 0 (`:761-763`).
///
/// Divergence, disclosed: legacy propagates a mid-iteration read error to the
/// consumer (`history.ts:113` catches it and treats the whole read as "no
/// entries"). Here the file is opened and sized by [`read_lines_reverse`], and
/// a failure *after* that ends the iteration quietly. Short reads are filled
/// and interruptions retried; unexpected EOF (e.g. truncation) drops the
/// incomplete window instead of joining discontinuous bytes into a line.
pub fn read_lines_reverse(path: &Path) -> std::io::Result<ReverseLines<std::fs::File>> {
    let file = std::fs::File::open(path)?;
    ReverseLines::new(file)
}

/// The iterator behind [`read_lines_reverse`]; generic over the source so a
/// test can drive it from an in-memory cursor.
pub struct ReverseLines<F> {
    file: F,
    position: u64,
    chunk: Vec<u8>,
    end: usize,
}

impl<F: Read + Seek> ReverseLines<F> {
    /// Wrap an already-open, seekable source; its length is the end position.
    pub fn new(mut file: F) -> std::io::Result<Self> {
        let position = Self::seek(&mut file, SeekFrom::End(0))?;
        Ok(Self {
            file,
            position,
            chunk: vec![0u8; REVERSE_CHUNK_SIZE],
            end: 0,
        })
    }

    fn seek(file: &mut F, pos: SeekFrom) -> std::io::Result<u64> {
        loop {
            match file.seek(pos) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
}

impl<F: Read + Seek> Iterator for ReverseLines<F> {
    type Item = String;

    fn next(&mut self) -> Option<String> {
        let mut reversed = Vec::new();
        loop {
            if self.end == 0 {
                let take = self.position.min(self.chunk.len() as u64) as usize;
                if take == 0 {
                    return None;
                }
                let start = self.position - take as u64;
                if Self::seek(&mut self.file, SeekFrom::Start(start)).ok() != Some(start)
                    || self.file.read_exact(&mut self.chunk[..take]).is_err()
                {
                    self.position = 0;
                    return None;
                }
                self.position = start;
                self.end = take;
            }

            let window = &self.chunk[..self.end];
            let newline = window.iter().rposition(|&byte| byte == b'\n');
            let bytes = &window[newline.map_or(0, |i| i + 1)..];
            self.end = newline.unwrap_or(0);
            let complete = newline.is_some() || self.position == 0;
            if complete && reversed.is_empty() {
                if !bytes.is_empty() {
                    return Some(String::from_utf8_lossy(bytes).into_owned());
                }
                continue;
            }
            // Append in scan order so extending a long line never prepends to or
            // rescans its accumulated suffix. Restore byte order once at its start.
            reversed.extend(bytes.iter().rev().copied());
            if complete {
                reversed.reverse();
                return Some(String::from_utf8(reversed).unwrap_or_else(|invalid| {
                    String::from_utf8_lossy(invalid.as_bytes()).into_owned()
                }));
            }
        }
    }
}

/// Fill `buffer` from the current position; returns how many bytes landed.
/// A short read is the normal EOF case, not an error.
fn read_into(file: &mut std::fs::File, buffer: &mut [u8]) -> usize {
    let mut filled = 0usize;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    filled
}

// ===========================================================================
// `src/utils/file.ts` helpers not owned by another module
// ===========================================================================
//
// Already covered elsewhere, so deliberately not duplicated here:
//
// * `MAX_OUTPUT_SIZE` / `isFileWithinReadSizeLimit` →
//   `attachments::{MAX_OUTPUT_SIZE, is_file_within_read_size_limit}`.
// * `addLineNumbers` → `attachments::{add_line_numbers, add_line_numbers_compact}`.
// * `convertLeadingTabsToSpaces` → `tty::diff::convert_leading_tabs_to_spaces`.
// * `getDisplayPath`'s raw relative-path half → `attachments::display_path`
//   (the tilde and original-string fallbacks are added below).
// * `readFileSyncWithMetadata` / `writeTextContent`'s CRLF + UTF-16LE round
//   trip → the private reader in `tools/file_tools.rs` plus the named writer
//   below; `tools/file_tools.rs::write_editable_file` now delegates to
//   [`write_file_sync_and_flush`], so the atomic temp + fsync + rename path is
//   live on Edit/Write.
//
// The three remaining named gaps in R1250 live below:
// [`get_desktop_path`], [`FileReadCache`] (the `fileReadCache.ts` singleton as
// an explicit type rather than a new process global) and
// [`write_file_sync_and_flush`].

/// `FILE_NOT_FOUND_CWD_NOTE` (`src/utils/file.ts:209`). UI renderers check for
/// this marker to shorten a file-not-found error.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const FILE_NOT_FOUND_CWD_NOTE: &str = "Note: your current working directory is";

/// File encodings the editor round-trips (`BufferEncoding` as far as
/// `detectEncodingForResolvedPath` distinguishes).
///
/// `Utf16Be` is an addition, not a legacy detection: legacy only recognises
/// `FF FE`, but `rust/tools/workspace.rs` decodes a `FE FF` file on Read, so
/// the Edit/Write side needs the same byte order to write it back instead of
/// silently re-encoding it as UTF-8. [`detect_file_encoding`] still never
/// returns it, so every legacy detection call site keeps its two-way answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

/// `LineEndingType` (`src/utils/fileRead.ts:18`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum LineEndingType {
    Crlf,
    Lf,
}

/// `isCompactLinePrefixEnabled` (`src/utils/file.ts:278-285`).
///
/// The GrowthBook killswitch is a caller argument because this build has no
/// GrowthBook. `killswitch_on = false` (the 3P default) enables the compact
/// `N\t` prefix.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_compact_line_prefix_enabled(killswitch_on: bool) -> bool {
    !killswitch_on
}

/// `stripLineNumberPrefix` (`src/utils/file.ts:328-332`): strips a leading
/// `\s*<digits>→` or `\s*<digits>\t` prefix; a line without one is unchanged.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn strip_line_number_prefix(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() && is_js_whitespace(bytes[index] as char) {
        index += 1;
    }
    let digit_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == digit_start || index >= bytes.len() {
        return line;
    }
    let rest = &line[index..];
    let Some(stripped) = rest
        .strip_prefix('\u{2192}')
        .or_else(|| rest.strip_prefix('\t'))
    else {
        return line;
    };
    stripped
}

/// ECMAScript whitespace for the byte-level prefix scan above. The characters
/// are all ASCII up to U+FEFF, and `strip_line_number_prefix` only walks ASCII
/// leading whitespace in practice; the wider set is kept for parity.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\u{000b}' | '\u{000c}' | '\r' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `getAbsoluteAndRelativePaths` (`src/utils/file.ts:144-153`).
///
/// `expandPath` is reused from `attachments`, including its `~/` and
/// drive-letter handling.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_absolute_and_relative_paths(
    path: Option<&str>,
    cwd: &Path,
    home: &Path,
    is_windows: bool,
) -> (Option<PathBuf>, Option<String>) {
    let Some(path) = path else {
        return (None, None);
    };
    let absolute = crate::attachments::expand_path(path, cwd, home, is_windows);
    let relative = crate::attachments::relative_path(cwd, &absolute, is_windows);
    (Some(absolute), Some(relative))
}

/// `getDisplayPath` (`src/utils/file.ts:155-169`).
///
/// 1. a relative path that does not start with `..`;
/// 2. `~`-notation for a path under the home directory;
/// 3. otherwise the ORIGINAL string, not the expanded absolute path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_display_path(file_path: &str, cwd: &Path, home: &Path, is_windows: bool) -> String {
    let (_, relative) = get_absolute_and_relative_paths(Some(file_path), cwd, home, is_windows);
    if let Some(relative) = relative
        && !relative.starts_with("..")
    {
        return relative;
    }

    let home_text = home.to_string_lossy();
    let separator = if is_windows { '\\' } else { '/' };
    let home_prefix = format!("{home_text}{separator}");
    if file_path.starts_with(&home_prefix) {
        return format!("~{}", &file_path[home_text.len()..]);
    }
    file_path.to_owned()
}

/// `pathExists` (`src/utils/file.ts:29-36`): `stat` succeeding is existence.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn path_exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

/// The platform branches `getDesktopPath` distinguishes
/// (`src/utils/file.ts:480-537`). The crate is Windows-only, but the branches
/// stay injectable so the legacy macOS and Linux/unknown fallbacks are testable
/// without touching the host's desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum DesktopPlatform {
    Macos,
    Windows,
    Linux,
}

impl DesktopPlatform {
    /// `getPlatform()`'s branch that `getDesktopPath` tests
    /// (`src/utils/platform.ts:13-49`). WSL reports `wsl` there, so legacy's
    /// `platform === 'windows'` arm runs only on native Windows — where its
    /// `/mnt/c` probes fail and the shared home fallback answers. The arm is
    /// preserved as-is rather than "fixed", because the native result is the
    /// same `%USERPROFILE%\Desktop` the fallback produces.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

/// `getDesktopPath` (`src/utils/file.ts:480-537`).
///
/// The Windows arm is legacy's WSL probe, not `dirs::desktop_dir`:
///
/// 1. `USERPROFILE` has `\` rewritten to `/` and an UPPERCASE drive prefix
///    (`^[A-Z]:`) removed, then `/mnt/c<rest>/Desktop` is probed.
/// 2. `/mnt/c/Users` is listed and the first non-system profile with a
///    `Desktop` wins; `Public`, `Default`, `Default User` and `All Users` are
///    skipped.
/// 3. The Linux/unknown fallback is then shared by every non-macOS platform:
///    `home/Desktop` when it exists, otherwise `home`.
///
/// On a native Windows host step 1 and 2 probe paths that do not exist, so the
/// result is `%USERPROFILE%\Desktop` when that folder exists and
/// `%USERPROFILE%` otherwise. `exists` and `list_dir` are injected because the
/// legacy probes are the whole test surface and a unit test must never consult
/// the real desktop.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_desktop_path_with(
    platform: DesktopPlatform,
    home: &Path,
    user_profile: Option<&str>,
    exists: impl Fn(&Path) -> bool,
    list_dir: impl Fn(&Path) -> Option<Vec<String>>,
) -> PathBuf {
    match platform {
        DesktopPlatform::Macos => return home.join("Desktop"),
        DesktopPlatform::Windows => {
            if let Some(user_profile) = user_profile.filter(|value| !value.is_empty()) {
                let windows_home = user_profile.replace('\\', "/");
                // `/^[A-Z]:/` — uppercase only, exactly like the literal.
                let wsl_path = match windows_home.as_bytes() {
                    [drive, b':', ..] if drive.is_ascii_uppercase() => &windows_home[2..],
                    _ => windows_home.as_str(),
                };
                let desktop = PathBuf::from(format!("/mnt/c{wsl_path}/Desktop"));
                if exists(&desktop) {
                    return desktop;
                }
            }

            let users_dir = Path::new("/mnt/c/Users");
            if let Some(users) = list_dir(users_dir) {
                for user in users {
                    if matches!(
                        user.as_str(),
                        "Public" | "Default" | "Default User" | "All Users"
                    ) {
                        continue;
                    }
                    let desktop = PathBuf::from(format!("/mnt/c/Users/{user}/Desktop"));
                    if exists(&desktop) {
                        return desktop;
                    }
                }
            }
        }
        DesktopPlatform::Linux => {}
    }

    let desktop = home.join("Desktop");
    if exists(&desktop) {
        desktop
    } else {
        home.to_path_buf()
    }
}

/// The process-environment wrapper around [`get_desktop_path_with`]: home and
/// `USERPROFILE` are read the way `homedir()` and `process.env.USERPROFILE`
/// are. No directory is created and the returned path need not exist — legacy
/// returns `homedir()` in that case.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_desktop_path() -> PathBuf {
    let home = crate::config::home_dir().unwrap_or_default();
    let user_profile = std::env::var("USERPROFILE")
        .ok()
        .filter(|value| !value.is_empty());
    get_desktop_path_with(
        DesktopPlatform::current(),
        &home,
        user_profile.as_deref(),
        |candidate| candidate.exists(),
        |directory| {
            std::fs::read_dir(directory).ok().map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
        },
    )
}

/// `readFileSafe` (`src/utils/file.ts:43-50`): read as UTF-8, `None` on any
/// I/O error. `Buffer.toString('utf8')` replaces invalid sequences, so
/// `from_utf8_lossy` is the matching decode.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_file_safe(path: &Path) -> Option<String> {
    std::fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn millis_since_epoch(modified: std::io::Result<std::time::SystemTime>) -> Option<i64> {
    let modified = modified.ok()?;
    match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => Some(duration.as_millis() as i64),
        // Pre-epoch mtimes are legal; JS reports them as negative milliseconds.
        Err(error) => Some(-(error.duration().as_millis() as i64)),
    }
}

/// `getFileModificationTime` (`src/utils/file.ts:57-61`): floor to whole
/// milliseconds, which is what suppresses sub-millisecond IDE touches.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_file_modification_time(path: &Path) -> Option<i64> {
    millis_since_epoch(std::fs::metadata(path).and_then(|metadata| metadata.modified()))
}

/// `getFileModificationTimeAsync` (`src/utils/file.ts:70-75`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub async fn get_file_modification_time_async(path: &Path) -> Option<i64> {
    millis_since_epoch(
        tokio::fs::metadata(path)
            .await
            .and_then(|metadata| metadata.modified()),
    )
}

/// `detectFileEncoding` (`src/utils/file.ts:100-120`): UTF-16LE only when the
/// first two bytes are `FF FE`; everything else, including an empty file and a
/// UTF-8 BOM, is UTF-8. Unreadable files fall back to UTF-8.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn detect_file_encoding(path: &Path) -> TextEncoding {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return TextEncoding::Utf8,
    };
    let mut head = [0u8; 4096];
    let read = file.read(&mut head).unwrap_or(0);
    if read >= 2 && head[0] == 0xff && head[1] == 0xfe {
        TextEncoding::Utf16Le
    } else {
        TextEncoding::Utf8
    }
}

/// `fileReadCache.ts`'s `maxCacheSize` (`:16`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const FILE_READ_CACHE_MAX_ENTRIES: usize = 1000;

/// One cache entry: the decoded LF-normalised text, its detected encoding and
/// the `mtimeMs` the entry was built from (`CachedFileData`,
/// `src/utils/fileReadCache.ts:4-8`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct CachedFileData {
    content: String,
    encoding: TextEncoding,
    modified: std::time::SystemTime,
}

/// What `FileReadCache::read_file` returns — legacy's
/// `{ content, encoding }` (`fileReadCache.ts:22-67`). `readFileSyncCached`
/// discards the encoding and returns only `content`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CachedFileRead {
    pub content: String,
    pub encoding: TextEncoding,
}

/// `getStats()` (`fileReadCache.ts:87-92`): entry count and insertion order.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FileReadCacheStats {
    pub size: usize,
    pub entries: Vec<String>,
}

/// `FileReadCache` (`src/utils/fileReadCache.ts:14-93`).
///
/// This is an explicit instance rather than a new process-global: legacy exports
/// a singleton (`fileReadCache`), but this crate has no process-global tool
/// state, and a global map would outlive the session or workspace it describes.
/// A caller that wants legacy's singleton lifetime holds one cache for the
/// session and passes it to [`read_file_sync_cached`].
///
/// Legacy's semantics, all preserved:
///
/// * key = the **raw** `filePath` string (no canonicalisation, no case folding);
/// * invalidation = `mtimeMs` inequality, nothing else;
/// * a failing `stat` deletes the entry and rethrows;
/// * content is `replaceAll('\r\n','\n')` in the detected encoding;
/// * at 1001 entries the **oldest inserted** entry is evicted. A hit does not
///   refresh recency, and overwriting a stale entry does not move it either —
///   that is JavaScript `Map` insertion order, which `order` reproduces.
#[derive(Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FileReadCache {
    entries: HashMap<String, CachedFileData>,
    order: VecDeque<String>,
    max_entries: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl FileReadCache {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::with_max_entries(FILE_READ_CACHE_MAX_ENTRIES)
    }

    fn with_max_entries(max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            max_entries,
        }
    }

    /// `fileReadCache.readFile(filePath)` (`fileReadCache.ts:22-67`).
    pub fn read_file(&mut self, path: &Path) -> std::io::Result<CachedFileRead> {
        let key = path.to_string_lossy().into_owned();
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) => {
                // `fileReadCache.ts:29-33`: a deleted file leaves no entry.
                self.remove(&key);
                return Err(error);
            }
        };
        let modified = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);

        if let Some(cached) = self.entries.get(&key)
            && cached.modified == modified
        {
            return Ok(CachedFileRead {
                content: cached.content.clone(),
                encoding: cached.encoding,
            });
        }

        let encoding = detect_file_encoding(path);
        let bytes = std::fs::read(path)?;
        let content = decode_text(&bytes, encoding).replace("\r\n", "\n");
        self.insert(
            key,
            CachedFileData {
                content: content.clone(),
                encoding,
                modified,
            },
        );
        Ok(CachedFileRead { content, encoding })
    }

    /// `clear()` (`fileReadCache.ts:73-75`).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    /// `invalidate(filePath)` (`fileReadCache.ts:80-82`).
    pub fn invalidate(&mut self, path: &Path) {
        self.remove(&path.to_string_lossy());
    }

    /// `getStats()` (`fileReadCache.ts:87-92`).
    pub fn get_stats(&self) -> FileReadCacheStats {
        FileReadCacheStats {
            size: self.entries.len(),
            entries: self.order.iter().cloned().collect(),
        }
    }

    fn insert(&mut self, key: String, data: CachedFileData) {
        if self.entries.insert(key.clone(), data).is_none() {
            self.order.push_back(key);
        }
        while self.entries.len() > self.max_entries {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn remove(&mut self, key: &str) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|entry| entry != key);
        }
    }
}

/// `readFileSyncCached(filePath)` (`src/utils/file.ts:349-352`): the cached
/// read's content, discarding the encoding.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_file_sync_cached(cache: &mut FileReadCache, path: &Path) -> std::io::Result<String> {
    Ok(cache.read_file(path)?.content)
}

/// `readFileSyncWithMetadata` (`src/utils/fileRead.ts:81-106`): the content,
/// the detected encoding and the original line endings from one read. The
/// cache owns the per-file stat (its `read_file` compares the mtime), while the
/// line endings are read from a 4096-byte head because the cache normalises
/// CRLF before callers see the content.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FileReadMetadata {
    pub content: String,
    pub encoding: TextEncoding,
    pub line_endings: LineEndingType,
}

/// The cached read behind [`crate::tools::file_tools`]'s editor round-trip:
/// `readFileSyncWithMetadata` with [`FileReadCache`]'s stat-backed invalidation.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_file_sync_with_metadata(
    cache: &mut FileReadCache,
    path: &Path,
) -> std::io::Result<FileReadMetadata> {
    let cached = cache.read_file(path)?;
    let mut file = std::fs::File::open(path)?;
    let mut head = [0u8; 4096];
    let read = file.read(&mut head).unwrap_or(0);
    let line_endings = detect_line_endings_for_string(&decode_text(&head[..read], cached.encoding));
    Ok(FileReadMetadata {
        content: cached.content,
        encoding: cached.encoding,
        line_endings,
    })
}

/// `Buffer.toString(encoding)` for the encodings
/// `detectEncodingForResolvedPath` distinguishes (`fileRead.ts:20-49`), plus
/// the UTF-16BE order this port recognises on Read.
/// Replacement semantics match Node: invalid UTF-8 bytes become U+FFFD and a
/// trailing odd UTF-16 byte is dropped (`Buffer.toString('utf16le')`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn decode_text(bytes: &[u8], encoding: TextEncoding) -> String {
    match encoding {
        TextEncoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        TextEncoding::Utf16Le => utf16_lossy(bytes, u16::from_le_bytes),
        TextEncoding::Utf16Be => utf16_lossy(bytes, u16::from_be_bytes),
    }
}

/// Decode UTF-16 bytes lossily, in whichever byte order. A trailing odd byte is
/// dropped, matching `Buffer.toString('utf16le')` (see [`decode_text`]).
fn utf16_lossy(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| unit([pair[0], pair[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// `detectLineEndingsForString` (`src/utils/fileRead.ts:51-66`): CRLF wins
/// only when it is the majority ending.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn detect_line_endings_for_string(content: &str) -> LineEndingType {
    let mut crlf = 0usize;
    let mut lf = 0usize;
    let mut previous = None;
    for character in content.chars() {
        if character == '\n' {
            if previous == Some('\r') {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
        previous = Some(character);
    }
    if crlf > lf {
        LineEndingType::Crlf
    } else {
        LineEndingType::Lf
    }
}

/// `detectLineEndings` (`src/utils/file.ts:122-135`): sample the first 4096
/// bytes and decode with the file's own encoding.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn detect_line_endings(path: &Path, encoding: TextEncoding) -> LineEndingType {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return LineEndingType::Lf,
    };
    let mut head = [0u8; 4096];
    let read = file.read(&mut head).unwrap_or(0);
    let bytes = &head[..read];
    let content = decode_text(bytes, encoding);
    detect_line_endings_for_string(&content)
}

/// The CRLF re-application inside `writeTextContent` (`src/utils/file.ts:84-98`).
///
/// Normalises existing CRLF first, so a `new_string` that already contains
/// `\r\n` cannot become `\r\r\n`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn apply_line_endings_for_write(content: &str, endings: LineEndingType) -> String {
    match endings {
        LineEndingType::Lf => content.to_owned(),
        LineEndingType::Crlf => content.replace("\r\n", "\n").replace('\n', "\r\n"),
    }
}

/// `writeTextContent` (`src/utils/file.ts:84-98`): re-apply the file's line
/// endings, then hand the document to
/// [`write_file_sync_and_flush`] — which is exactly what legacy does at
/// `file.ts:97`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_text_content(
    path: &Path,
    content: &str,
    encoding: TextEncoding,
    endings: LineEndingType,
) -> std::io::Result<()> {
    let content = apply_line_endings_for_write(content, endings);
    write_file_sync_and_flush(path, &content, encoding, None)
}

/// `writeFileSyncAndFlush_DEPRECATED` (`src/utils/file.ts:362-478`).
///
/// The sequence, preserved from legacy:
///
/// 1. resolve one level of symlink so the link itself survives and the target
///    file is rewritten (`:369-383`);
/// 2. stat the target once, preserving its permissions; `options.mode` applies
///    only when the target does not exist (`:388-404`);
/// 3. write a temp file beside the target, flush it with `sync_all` (legacy's
///    `flush: true`), apply permissions, and rename it over the target
///    (`:406-438`);
/// 4. a failed atomic commit leaves the destination untouched. Legacy retries
///    with a direct create/truncate/write (`:439-477`), but that fallback is the
///    torn-write path this port deliberately refuses: a failure after truncate
///    destroys the old document instead of preserving it.
///
/// Errors use Node's message shape because callers (and legacy's own tests)
/// distinguish `ENOENT`/`EISDIR`/`EPERM` by text: for example
/// `EISDIR: illegal operation on a directory, open '<target>'`, measured with
/// Node 24 on this host. `std::io::Error::kind()` is preserved, so Rust callers
/// can still match on the kind.
///
/// The `_DEPRECATED` suffix is deliberate on the legacy side (synchronous writes
/// block its event loop); this port keeps the synchronous behaviour because the
/// tool executor is synchronous, and the note is recorded rather than renamed
/// away.
pub fn write_file_sync_and_flush(
    path: &Path,
    content: &str,
    encoding: TextEncoding,
    mode: Option<u32>,
) -> std::io::Result<()> {
    let bytes = encode_text(content, encoding);
    write_bytes_sync_and_flush(path, &bytes, mode)
}

fn write_bytes_sync_and_flush(path: &Path, bytes: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    let target = resolve_symlink_target(path)?;
    let destination = crate::fs_atomic::persist_destination(&target)
        .map_err(|error| legacy_write_error(error, &target))?;

    // `file.ts:388-404`: a stat failure other than ENOENT is thrown before any
    // write; only "does not exist" falls through to the new-file arm.
    let existing = match std::fs::metadata(&destination) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(legacy_write_error(error, &target)),
    };

    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    // `file.ts:406-438`, without the destructive direct-write fallback.
    let atomic = (|| -> std::io::Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        // Legacy chmods the temp to the target's mode before the rename. The
        // file handle is already open for writing, so a read-only destination
        // does not block `write_all` here — the read-only flag only matters to
        // the rename, exactly where legacy's chmod lands.
        if let Some(metadata) = &existing {
            temporary
                .as_file()
                .set_permissions(metadata.permissions())?;
        }
        temporary.write_all(bytes)?;
        temporary.as_file().sync_all()?;
        if existing.is_none()
            && let Some(mode) = mode
        {
            apply_mode(temporary.as_file(), mode)?;
        }
        temporary
            .persist(&destination)
            .map_err(|error| error.error)?;
        Ok(())
    })();
    atomic.map_err(|error| legacy_write_error(error, &target))
}

/// `file.ts:373-383`: `readlinkSync` succeeds only for a symlink; absolute
/// targets are used as-is and relative targets resolve against `dirname(path)`.
/// Every readlink error is swallowed, exactly like legacy's bare `catch`.
fn resolve_symlink_target(path: &Path) -> std::io::Result<PathBuf> {
    let Ok(link) = std::fs::read_link(path) else {
        return Ok(path.to_path_buf());
    };
    if link.is_absolute() {
        return Ok(link);
    }
    let base = match path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        Some(parent) => parent.to_path_buf(),
        None => std::env::current_dir()?,
    };
    Ok(base.join(link))
}

fn encode_text(content: &str, encoding: TextEncoding) -> Vec<u8> {
    match encoding {
        TextEncoding::Utf8 => content.as_bytes().to_vec(),
        TextEncoding::Utf16Le => content
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<u8>>(),
        // The big-endian inverse of the decoder above. The BOM is not added
        // here: like the LE arm, it is an ordinary U+FEFF in `content` (the
        // decoders keep it), so re-encoding reproduces `FE FF` only when the
        // caller round-trips decoded text rather than inventing new content.
        TextEncoding::Utf16Be => content
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect::<Vec<u8>>(),
    }
}

/// Node's `chmodSync` on Windows is the read-only flag: the owner-write bit is
/// the one bit it can express. Legacy asks for `0o600` on new config files,
/// which is writable, and preserves an existing target's permissions instead of
/// applying `mode` (`file.ts:429-432`). POSIX mode bits are kept for the
/// `#[cfg(unix)]` arm so this file stays buildable if the Windows-only guard is
/// ever lifted.
#[cfg(windows)]
fn apply_mode(file: &std::fs::File, mode: u32) -> std::io::Result<()> {
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(mode & 0o200 == 0);
    file.set_permissions(permissions)
}

#[cfg(unix)]
fn apply_mode(file: &std::fs::File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// Node's write-error text for the codes callers branch on. `fs.writeFileSync`
/// on Windows reports a directory target as `EISDIR` even though the underlying
/// open returns `ERROR_ACCESS_DENIED`, so `PermissionDenied` + a directory stat
/// is the EISDIR arm.
fn legacy_write_error(error: std::io::Error, path: &Path) -> std::io::Error {
    use std::io::ErrorKind;
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        return std::io::Error::new(
            ErrorKind::IsADirectory,
            format!(
                "EISDIR: illegal operation on a directory, open '{}'",
                path.display()
            ),
        );
    }
    let kind = error.kind();
    let code = match kind {
        ErrorKind::NotFound => "ENOENT: no such file or directory",
        ErrorKind::IsADirectory => "EISDIR: illegal operation on a directory",
        ErrorKind::NotADirectory => "ENOTDIR: not a directory",
        ErrorKind::PermissionDenied => "EPERM: operation not permitted",
        _ => return error,
    };
    std::io::Error::new(kind, format!("{code}, open '{}'", path.display()))
}

/// `isDirEmpty` (`src/utils/file.ts:337-348`): a missing directory is empty;
/// any other error means "not empty".
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_dir_empty(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// `findSimilarFile` (`src/utils/file.ts:178-207`): the first sibling with the
/// same stem and a different extension, in directory-entry order, as a bare
/// file name.
///
/// Legacy does not sort: `readdirSync` order decides. [`find_similar_file_from_entries`]
/// keeps that order injectable so the rule is testable.
pub fn find_similar_file(path: &Path) -> Option<String> {
    let directory = path.parent()?;
    let entries = std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned());
    find_similar_file_from_entries(path, entries)
}

/// The pure core of [`find_similar_file`]; `entries` is readdir order.
pub fn find_similar_file_from_entries(
    path: &Path,
    entries: impl IntoIterator<Item = String>,
) -> Option<String> {
    let directory = path.parent()?;
    let stem = path.file_stem()?;
    entries.into_iter().find(|name| {
        let candidate = directory.join(name.as_str());
        candidate.as_path() != path && candidate.file_stem() == Some(stem)
    })
}

/// `suggestPathUnderCwd` (`src/utils/file.ts:222-266`).
///
/// Detects the "dropped repo folder" pattern: a requested absolute path that
/// does not exist, but whose tail under `cwd.parent()` does exist under `cwd`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn suggest_path_under_cwd(
    requested_path: &Path,
    cwd: &Path,
    is_windows: bool,
) -> Option<PathBuf> {
    // Legacy's `getCwd()` is already realpath-resolved; canonicalize here so a
    // caller passing the raw process cwd still compares like legacy. The
    // Windows verbatim prefix (`\\?\`) is stripped so the result is a normal
    // path.
    let cwd = canonical_without_verbatim(cwd);
    let cwd_parent = cwd.parent()?;

    let resolved_path = requested_path
        .parent()
        .and_then(|parent| std::fs::canonicalize(parent).ok())
        .map(|parent| parent.join(requested_path.file_name().unwrap_or_default()))
        .map(|path| canonical_without_verbatim(&path))
        .unwrap_or_else(|| requested_path.to_path_buf());

    if !resolved_path.starts_with(cwd_parent)
        || resolved_path.starts_with(&cwd)
        || resolved_path == cwd
    {
        return None;
    }

    let relative = crate::attachments::relative_path(cwd_parent, &resolved_path, is_windows);
    let corrected = cwd.join(relative);
    std::fs::metadata(&corrected).ok().map(|_| corrected)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn canonical_without_verbatim(path: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = canonical.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\")
        && !rest.starts_with("UNC\\")
    {
        return PathBuf::from(rest);
    }
    canonical
}

/// `normalizePathForComparison` (`src/utils/file.ts:562-579`).
///
/// Lexically normalises (`.` segments, duplicate separators and `..`), then on
/// Windows converts `/` to `\` and lowercases because those paths compare
/// case-insensitively. `is_windows` is injected instead of reading the host so
/// the rule is testable on every platform.
pub fn normalize_path_for_comparison(file_path: &str, is_windows: bool) -> String {
    let normalized = normalize_path_lexically(file_path, is_windows);
    if is_windows {
        normalized.replace('/', "\\").to_ascii_lowercase()
    } else {
        normalized
    }
}

fn normalize_path_lexically(path: &str, is_windows: bool) -> String {
    let separator = if is_windows { '\\' } else { '/' };
    let mut text = path.to_owned();
    if is_windows {
        text = text.replace('/', "\\");
    }

    let bytes = text.as_bytes();
    let drive =
        is_windows && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let mut rest = if drive { &text[2..] } else { text.as_str() };
    let rooted = rest.starts_with(separator);
    if rooted {
        rest = &rest[separator.len_utf8()..];
    }

    let mut segments: Vec<&str> = Vec::new();
    for segment in rest.split(separator) {
        match segment {
            "" | "." => {}
            ".." => match segments.last() {
                Some(last) if *last != ".." => {
                    segments.pop();
                }
                _ if !rooted && !drive => segments.push(".."),
                _ => {}
            },
            other => segments.push(other),
        }
    }

    let joined = segments.join(&separator.to_string());
    if drive {
        if rooted {
            format!("{}:{separator}{joined}", &text[..1])
        } else if joined.is_empty() {
            format!("{}:.", &text[..1])
        } else {
            format!("{}:{joined}", &text[..1])
        }
    } else if rooted {
        format!("{separator}{joined}")
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

/// `pathsEqual` (`src/utils/file.ts:581-583`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn paths_equal(path1: &str, path2: &str, is_windows: bool) -> bool {
    normalize_path_for_comparison(path1, is_windows)
        == normalize_path_for_comparison(path2, is_windows)
}

#[cfg(test)]
mod bounded_read_regressions {
    use super::{ReverseLines, read_file_range, tail_file};
    use std::io::Cursor;

    #[test]
    fn range_and_tail_reads_match_bounded_byte_windows() {
        let mut cases = vec![Vec::new(), vec![b'a'], vec![b'a', b'b', b'c']];
        let mut utf8_edges = vec![b'a'; 7];
        utf8_edges.extend_from_slice("😀z".as_bytes());
        cases.push(utf8_edges);
        cases.push(vec![0xF0, 0x9F, 0x98, 0x80, b'x']);

        for (case_index, bytes) in cases.iter().enumerate() {
            let file = tempfile::NamedTempFile::new().expect("create input file");
            std::fs::write(file.path(), bytes).expect("write input bytes");
            let length = bytes.len() as u64;
            let mut limits = vec![0, 1, 2, 3, length, length.saturating_add(2)];
            limits.sort_unstable();
            limits.dedup();

            for offset in 0..=length.saturating_add(1) {
                for &max_bytes in &limits {
                    let actual =
                        read_file_range(file.path(), offset, max_bytes).expect("read range");
                    if offset >= length {
                        assert!(
                            actual.is_none(),
                            "case {case_index}, offset {offset}, length {length}"
                        );
                        continue;
                    }

                    let start = offset as usize;
                    let end = bytes.len().min(start.saturating_add(max_bytes as usize));
                    let expected_bytes = &bytes[start..end];
                    let actual = actual.expect("offset before EOF returns a range");
                    assert_eq!(actual.bytes_read, expected_bytes.len());
                    assert_eq!(actual.bytes_total, length);
                    assert_eq!(
                        actual.content,
                        String::from_utf8_lossy(expected_bytes),
                        "case {case_index}, offset {offset}, max_bytes {max_bytes}"
                    );
                }
            }

            for &max_bytes in &limits {
                let actual = tail_file(file.path(), max_bytes).expect("read tail");
                let start = bytes.len().saturating_sub(max_bytes as usize);
                let expected_bytes = &bytes[start..];
                assert_eq!(actual.bytes_read, expected_bytes.len());
                assert_eq!(actual.bytes_total, length);
                assert_eq!(
                    actual.content,
                    String::from_utf8_lossy(expected_bytes),
                    "case {case_index}, tail max_bytes {max_bytes}"
                );
            }
        }
    }

    #[test]
    fn reverse_line_iteration_matches_reference_across_chunk_edges() {
        let mut inputs = vec![String::new(), "a".to_owned(), "a\n\nB\r\n".to_owned()];

        // With exactly 8 KiB of input, the reverse reader's chunk boundary is
        // byte 4096. Place the four-byte scalar across that boundary.
        let mut crossing = "x".repeat(4094);
        crossing.push('😀');
        crossing.push_str(&"y".repeat(8_192 - crossing.len()));
        inputs.push(crossing);

        // Long lines force the iterator to accumulate raw-byte remainders over
        // more than one full chunk before it can return the line.
        let mut long_line = "r".repeat(9_000);
        long_line.push_str("\nend");
        inputs.push(long_line);

        for (case_index, input) in inputs.iter().enumerate() {
            let expected = input
                .split('\n')
                .filter(|line| !line.is_empty())
                .rev()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let actual = ReverseLines::new(Cursor::new(input.as_bytes()))
                .expect("seek to input end")
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "case {case_index}");
        }
    }
}
