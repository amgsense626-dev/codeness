//! Prompt-editor handoff from `src/utils/promptEditor.ts`.
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
};

use anyhow::{Context, Result};
use regex::Regex;
use sha2::{Digest, Sha256};

pub type PastedContents = serde_json::Map<String, serde_json::Value>;

/// A cached paste is optional history backing data. Bound the text loaded from
/// disk so a forged or damaged history reference cannot allocate without limit.
const MAX_PASTE_CACHE_ENTRY_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Editor {
    pub command: String,
    pub alternate_screen: bool,
}

impl Editor {
    pub fn new(command: String) -> Self {
        let alternate_screen = !is_gui_editor(&command);
        Self {
            command,
            alternate_screen,
        }
    }

    fn invocation(&self) -> &str {
        match self.command.as_str() {
            "code" => "code -w",
            "subl" => "subl --wait",
            command => command,
        }
    }

    fn run(&self, path: &Path) -> io::Result<std::process::ExitStatus> {
        // The editor is a user-configured shell command, but the generated
        // filename is data. It is passed through an environment variable, never
        // interpolated into the command line. The POSIX `/bin/sh` arm was deleted
        // with the non-Windows targets (round 120).
        let mut command = {
            use std::os::windows::process::CommandExt;
            let mut command =
                Command::new(std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into()));
            command
                .args(["/D", "/V:OFF", "/S", "/C"])
                .raw_arg(format!(
                    "\"{} \"%CODENESS_PROMPT_EDITOR_FILE%\"\"",
                    self.invocation()
                ))
                .env("CODENESS_PROMPT_EDITOR_FILE", path);
            command
        };
        command
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
    }
}

fn is_gui_editor(command: &str) -> bool {
    let executable = command.split(' ').next().unwrap_or("");
    let base = Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(executable);
    [
        "code",
        "cursor",
        "windsurf",
        "codium",
        "subl",
        "atom",
        "gedit",
        "notepad++",
        "notepad",
    ]
    .iter()
    .any(|family| base.contains(family))
}

fn select_editor(
    visual: Option<&str>,
    editor: Option<&str>,
    windows: bool,
    available: impl Fn(&str) -> bool,
) -> Option<Editor> {
    visual
        .into_iter()
        .chain(editor)
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            if windows {
                Some("start /wait notepad".to_owned())
            } else {
                ["code", "vi", "nano"]
                    .into_iter()
                    .find(|name| available(name))
                    .map(str::to_owned)
            }
        })
        .map(Editor::new)
}

pub fn external_editor() -> Option<Editor> {
    static EDITOR: OnceLock<Option<Editor>> = OnceLock::new();
    EDITOR
        .get_or_init(|| {
            select_editor(
                std::env::var("VISUAL").ok().as_deref(),
                std::env::var("EDITOR").ok().as_deref(),
                cfg!(windows),
                |name| {
                    std::env::var_os("PATH").is_some_and(|path| {
                        std::env::split_paths(&path).any(|directory| directory.join(name).is_file())
                    })
                },
            )
        })
        .clone()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalEffect {
    Clear,
    Capture(bool),
    Raw(bool),
    /// Give the child its screen, then restore the caller's screen. An owned
    /// session viewport suspends/resumes its alternate screen here; a caller
    /// without a viewport enters/leaves a temporary child alternate screen.
    Alternate(bool),
}

pub trait EditorTerminal {
    fn apply(&mut self, effect: TerminalEffect) -> io::Result<()>;

    fn size(&self) -> io::Result<Option<(u16, u16)>> {
        Ok(None)
    }
}

struct Handoff<'a, T: EditorTerminal> {
    terminal: &'a mut T,
    raw_released: bool,
    capture_released: bool,
    child_screen_owned: bool,
}

impl<'a, T: EditorTerminal> Handoff<'a, T> {
    fn enter(terminal: &'a mut T, alternate_screen: bool) -> io::Result<Self> {
        let mut handoff = Self {
            terminal,
            raw_released: false,
            capture_released: false,
            child_screen_owned: false,
        };
        handoff.terminal.apply(TerminalEffect::Clear)?;
        // Mark each transition before applying it: a partial terminal write
        // must still be reversed if the write or flush fails.
        handoff.capture_released = true;
        handoff.terminal.apply(TerminalEffect::Capture(false))?;
        handoff.raw_released = true;
        handoff.terminal.apply(TerminalEffect::Raw(false))?;
        if alternate_screen {
            handoff.child_screen_owned = true;
            handoff.terminal.apply(TerminalEffect::Alternate(true))?;
        }
        Ok(handoff)
    }

    fn restore(&mut self) -> io::Result<()> {
        let mut failure = None;
        for (needed, effect) in [
            (
                &mut self.child_screen_owned,
                TerminalEffect::Alternate(false),
            ),
            (&mut self.raw_released, TerminalEffect::Raw(true)),
            (&mut self.capture_released, TerminalEffect::Capture(true)),
        ] {
            if *needed {
                match self.terminal.apply(effect) {
                    Ok(()) => *needed = false,
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

impl<T: EditorTerminal> Drop for Handoff<'_, T> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Keep terminal ownership limited to the external operation. Restoring here
/// also covers a spawn error and unwinding, before callers inspect its output
/// or read the edited file. Other external editor paths can share this lease.
pub(super) fn with_terminal_handoff<T: EditorTerminal, R>(
    terminal: &mut T,
    terminal_editor: bool,
    run: impl FnOnce() -> R,
) -> Result<R> {
    let mut handoff =
        Handoff::enter(terminal, terminal_editor).context("could not hand terminal to editor")?;
    let outcome = run();
    // A failed restore is fatal to the TUI; an editor exit or spawn error is
    // returned to the caller only after the terminal has been reclaimed.
    handoff
        .restore()
        .context("could not restore terminal after editor")?;
    Ok(outcome)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct EditorResult {
    pub content: Option<String>,
    pub error: Option<String>,
}

/// `generateTempFilePath()` (`src/utils/tempfile.ts:19-31`) with its defaults,
/// composed from [`legacy_temp_dir`] + `randomUUID()` + `.md`.
///
/// The name is NOT cosmetic. Legacy hands this path to the user's editor
/// command, so `claude-prompt-<uuid>.md` is what an editor's filetype
/// detection and syntax highlighting key off; the port's earlier
/// `codeness prompt-<random>.txt` was observable there. `src/bootstrap/state.ts:1573`
/// also matches the literal `claude-prompt-` substring when deciding whether a
/// slow operation came from an editor excursion.
pub fn prompt_temp_path(temp_dir: &Path) -> PathBuf {
    temp_dir.join(format!("claude-prompt-{}.md", crate::api::new_uuid()))
}

/// `os.tmpdir()` (`libuv uv_os_tmpdir`) — NOT `std::env::temp_dir()`.
///
/// Measured divergence, in-process on this box (the two disagree in both
/// directions, so this is not a portability nicety):
///
/// | env                          | Node/Bun `os.tmpdir()` | `std::env::temp_dir()` |
/// |------------------------------|------------------------|------------------------|
/// | `TEMP=…` only                | `TEMP`                 | `TEMP`                 |
/// | `TMP=…` only                 | `TMP`                  | `TMP`                  |
/// | `TEMP=… TMP=other`           | `TEMP`                 | `TMP`   ← differs      |
/// | `TEMP="" TMP=…`              | `TMP`                  | `TMP`                  |
/// | `TMPDIR=…` only (Windows)    | ignored, falls through | ignored, `%USERPROFILE%` |
/// | neither set                  | `%SystemRoot%\temp`    | `%USERPROFILE%` |
///
/// On Windows libuv delegates to `GetTempPathW`, whose documented order is
/// `TMP`, `TEMP`, `USERPROFILE`, the Windows dir — but Node 24 and Bun 1.4
/// both return `TEMP` when the two disagree, so **Node's observed behaviour**
/// is the oracle here, not the MSDN sentence. On POSIX libuv reads
/// `TMPDIR`, `TMP`, `TEMP`, `TEMPDIR`, then `/tmp`. `TMPDIR` is consequently
/// ignored on Windows and honoured first on POSIX: precedence cannot be
/// expressed by trying `std::env::temp_dir()` on any platform.
pub fn legacy_temp_dir() -> PathBuf {
    select_temp_dir(|name| std::env::var_os(name), cfg!(windows))
}

/// The precedence itself, with the environment injected, so the whole matrix
/// can be pinned without `std::env::set_var` — which is process-global and
/// would race every other env-reading test in this binary.
fn select_temp_dir(get: impl Fn(&str) -> Option<std::ffi::OsString>, windows: bool) -> PathBuf {
    // JS `process.env.X` for an empty string is FALSY, so `TEMP=""` falls
    // through exactly like an unset variable. Measured: `TEMP="" TMP=B` → `TMP`.
    let first = |names: &[&str]| {
        names
            .iter()
            .filter_map(|name| get(name))
            .find(|value| !value.is_empty())
    };
    if windows {
        first(&["TEMP", "TMP"])
            .map(PathBuf::from)
            // libuv: `GetTempPathW`, which on this box falls to
            // `%SystemRoot%\temp` when neither variable is usable. Measured:
            // `USERPROFILE` alone does NOT change the result.
            .or_else(|| first(&["SystemRoot"]).map(|root| PathBuf::from(root).join("temp")))
            // `%SystemRoot%` is present in every Windows process; the literal
            // only keeps a fully-env-stripped process off a relative temp path.
            .unwrap_or_else(|| PathBuf::from("C:\\Windows\\temp"))
    } else {
        first(&["TMPDIR", "TMP", "TEMP", "TEMPDIR"])
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
    }
}

/// The `message` Node's `writeFileSync` would have produced, so the text the
/// user sees is byte-identical rather than merely similar.
///
/// Node spells an errno error as `CODE: strerror, open '<path>'`, with the
/// strerror half coming from `uv_translate_sys_error` + `strerror()`. Only the
/// codes a temp-file create can actually produce are mapped; everything else
/// keeps the OS text behind the same `open '<path>'` suffix rather than
/// guessing a code. Measured on this box (`node -e` against real paths):
/// `ENOENT: no such file or directory`, `EPERM: operation not permitted`,
/// `EISDIR: illegal operation on a directory`, `EACCES: permission denied`.
fn node_open_error(error: &io::Error, path: &Path) -> String {
    let code = match error.kind() {
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::AlreadyExists => "EEXIST",
        io::ErrorKind::InvalidInput => "EINVAL",
        _ => match error.raw_os_error() {
            Some(5) => "EACCES",
            Some(32) => "EBUSY",
            Some(112) => "ENOSPC",
            Some(123) => "EINVAL",
            Some(145) => "ENOTEMPTY",
            Some(206) => "ENAMETOOLONG",
            _ => "UNKNOWN",
        },
    };
    let message = match code {
        "ENOENT" => "no such file or directory",
        "EACCES" => "permission denied",
        "EEXIST" => "file already exists",
        "EINVAL" => "invalid argument",
        "EBUSY" => "resource busy or locked",
        "ENOSPC" => "no space left on device",
        "ENOTEMPTY" => "directory not empty",
        "ENAMETOOLONG" => "name too long",
        _ => "unknown error",
    };
    format!("{code}: {message}, open '{}'", path.display())
}

/// `writeFileSync_DEPRECATED(tempFile, expandedPrompt, {encoding:'utf-8',
/// flush:true})` (`src/utils/promptEditor.ts:152-155`, `slowOperations.ts:262-280`):
/// an exclusive-free `open(w)`, the write, then `fsync` before close, which is
/// exactly what legacy's manual flush branch does.
///
/// The handle is closed before the editor is launched, so a Windows editor may
/// atomically replace the file. `TempPath` owns unconditional cleanup, which is
/// the equivalent of `editPromptInEditor`'s `finally { fs.unlinkSync(tempFile) }`
/// — including its "ignore cleanup errors" behaviour.
fn create_prompt_file(temp_dir: &Path, content: &str) -> Result<tempfile::TempPath, String> {
    let path = prompt_temp_path(temp_dir);
    let created = (|| -> io::Result<()> {
        let mut file = std::fs::File::create(&path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()
    })();
    if let Err(error) = created {
        // Legacy's `finally` unlinks the path it generated even when the write
        // threw; a partial file left behind by a failed create must not survive.
        let _ = std::fs::remove_file(&path);
        return Err(node_open_error(&error, &path));
    }
    tempfile::TempPath::try_from_path(path.clone())
        .map_err(|error| format!("{error}: {}", path.display()))
}

/// This is the production path called by the TUI, not a test-only launcher.
/// Tests explicitly pass a fixture editor; they never inspect the user's env.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn edit_prompt(
    editor: Option<&Editor>,
    current: &str,
    pasted: &PastedContents,
    terminal: &mut impl EditorTerminal,
) -> Result<EditorResult> {
    edit_prompt_in(editor, current, pasted, terminal, legacy_temp_dir())
}

/// [`edit_prompt`] with an explicit temp root, so the failure path is testable
/// without mutating process-wide environment (which would race the other
/// env-reading tests in this binary).
pub fn edit_prompt_in(
    editor: Option<&Editor>,
    current: &str,
    pasted: &PastedContents,
    terminal: &mut impl EditorTerminal,
    temp_dir: PathBuf,
) -> Result<EditorResult> {
    let Some(editor) = editor else {
        return Ok(EditorResult::default());
    };
    let expanded = expand_pasted_text(current, pasted);
    let prepared = create_prompt_file(&temp_dir, &expanded);
    let path = match prepared {
        Ok(path) => path,
        Err(error) => {
            // `editPromptInEditor` (`src/utils/promptEditor.ts:141-188`) has no
            // try/catch around its write, so a failed create throws out of the
            // function. Every caller that shows an error — `PromptInput.tsx:1338-1347`
            // (`ctrl+g`), `ExitPlanModePermissionRequest.tsx` — catches it and
            // renders `External editor failed: ${errorMessage(err)}`, and
            // `errorMessage` (`src/utils/errors.ts:119-121`) is `e.message`. So
            // the user-visible string is that prefix plus Node's errno text.
            return Ok(EditorResult {
                content: None,
                error: Some(format!("External editor failed: {error}")),
            });
        }
    };
    let exit = with_terminal_handoff(terminal, editor.alternate_screen, || editor.run(&path))?;
    let outcome = match exit {
        Ok(status) if status.success() => match std::fs::read(&path) {
            Ok(content) => EditorResult {
                content: Some(finish_content(
                    &String::from_utf8_lossy(&content),
                    current,
                    &expanded,
                    pasted,
                )),
                error: None,
            },
            Err(_) => EditorResult::default(),
        },
        Ok(status) => EditorResult {
            content: None,
            error: status.code().map(|code| {
                format!(
                    "{} exited with code {code}",
                    crate::ide::to_ide_display_name(Some(&editor.command), cfg!(windows))
                )
            }),
        },
        Err(_) => EditorResult::default(),
    };
    Ok(outcome)
}

fn references() -> &'static Regex {
    static REFERENCES: OnceLock<Regex> = OnceLock::new();
    REFERENCES.get_or_init(|| {
        Regex::new(
            r"\[(?:Pasted text|Image|\.\.\.Truncated text) #([0-9]+)(?: \+[0-9]+ lines)?\.*\]",
        )
        .expect("constant pasted reference regex")
    })
}

/// One reference chip in a prompt buffer, addressed in **char** offsets.
///
/// [`references`] matches bytes; a caret is a char offset, so a boundary
/// question ("is the caret inside the chip?", "where does the chip end?") needs
/// this form. Every chip is ASCII, so its display width equals its char span —
/// which is what lets `cursor::MeasuredText`'s wrapped-row walk treat a chip
/// like ordinary text.
///
/// `start`/`end` are read by the tests today; the caret work that consumes
/// them lives in `tty.rs` (outside this lane's write set), which is why the
/// allowance stays until V1 wires it.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReferenceSpan {
    /// Char offset of the opening `[`.
    pub start: usize,
    /// Char offset one past the closing `]`.
    pub end: usize,
    pub id: u64,
}

/// Every `[Pasted text #N …]`, `[Image #N]` and `[...Truncated text #N …]`
/// chip in `text`, in order, with char offsets.
///
/// This is the span view of the same grammar [`referenced_ids`] and
/// [`expand_pasted_text`] use; V1's caret work (`tty.rs`'s `snap_out_of_image_ref`
/// / `trailing_reference_start` are two hand-written copies) can consume it
/// instead of re-deriving boundaries.
pub fn reference_spans(text: &str) -> Vec<ReferenceSpan> {
    references()
        .find_iter(text)
        .filter_map(|found| {
            let chip = found.as_str();
            let body = chip.find('#')? + 1;
            let digits = chip[body..]
                .chars()
                .take_while(char::is_ascii_digit)
                .count();
            let id = chip[body..body + digits].parse::<u64>().ok()?;
            let start = text[..found.start()].chars().count();
            let end = start + chip.chars().count();
            Some(ReferenceSpan { start, end, id })
        })
        .collect()
}

pub fn referenced_ids(text: &str) -> Vec<String> {
    reference_spans(text)
        .into_iter()
        .filter(|span| span.id > 0)
        .map(|span| span.id.to_string())
        .collect()
}

pub fn expand_pasted_text(text: &str, pasted: &PastedContents) -> String {
    expand_paste_refs(text, pasted, |_, _| true)
}

pub(super) fn retained_image_pastes(text: &str, pasted: &PastedContents) -> Vec<serde_json::Value> {
    let referenced = referenced_ids(text);
    let mut images: Vec<(u64, serde_json::Value)> = pasted
        .iter()
        .filter(|(id, value)| {
            value["type"] == "image"
                && referenced.iter().any(|reference| reference == *id)
                && value["content"]
                    .as_str()
                    .is_some_and(|content| !content.is_empty())
        })
        .filter_map(|(id, value)| Some((id.parse().ok()?, (*value).clone())))
        .collect();
    images.sort_by_key(|(id, _)| *id);
    images.into_iter().map(|(_, value)| value).collect()
}

pub(super) fn expand_history_text(text: &str, pasted: &PastedContents) -> String {
    expand_paste_refs(text, pasted, |chip, body| {
        !chip.starts_with("[Image #") && !body.is_empty()
    })
}

fn expand_paste_refs(
    text: &str,
    pasted: &PastedContents,
    allow: impl Fn(&str, &str) -> bool,
) -> String {
    if pasted.is_empty() {
        return text.to_owned();
    }
    // Scan only the original input: a paste may itself quote another reference.
    references()
        .replace_all(text, |capture: &regex::Captures<'_>| {
            let chip = &text[capture.get(0).unwrap().range()];
            capture[1]
                .parse::<u64>()
                .ok()
                .filter(|id| *id > 0)
                .and_then(|id| pasted.get(&id.to_string()))
                .filter(|value| value["type"] == "text")
                .and_then(|value| value["content"].as_str())
                .filter(|body| allow(chip, body))
                .unwrap_or(chip)
        })
        .into_owned()
}

pub fn pasted_line_count(text: &str) -> usize {
    let mut previous_cr = false;
    let mut count = 0;
    for character in text.chars() {
        if character == '\r' || (character == '\n' && !previous_cr) {
            count += 1;
        }
        previous_cr = character == '\r';
    }
    count
}

pub fn pasted_reference(id: u64, text: &str) -> String {
    let lines = pasted_line_count(text);
    if lines == 0 {
        format!("[Pasted text #{id}]")
    } else {
        format!("[Pasted text #{id} +{lines} lines]")
    }
}

/// Legacy measures every pasted-text length in UTF-16 CODE UNITS
/// (`text.length` in `onTextPaste`, `addToPromptHistory`, and
/// `maybeTruncateMessageForInput`). Rust's `str::len()` is UTF-8 BYTES, so a
/// byte-based length diverges on every non-ASCII paste:
/// probe `.tmp-vim-probe/paste-oracle-2.ts` prints `😀`×267 as
/// `jsLength: 534` (`overThreshold: false`) against `utf8Bytes: 1068`,
/// so a byte port would placeholder a paste legacy inserts verbatim.
pub(crate) fn js_utf16_length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Take the first `count` UTF-16 code units of `text` the way JS
/// `text.slice(0, count)` does, including when the cut falls in the middle
/// of an astral character. JS slices CODE UNITS: cutting between the two
/// halves of a surrogate pair keeps the lone half, which is then persisted
/// verbatim. Rust `&str` slices cannot land inside a `char`, so both halves
/// are materialized: a cut after the high-surrogate yields
/// `char::try_from`'s `U+FFFD`, a cut before the low-surrogate drops it.
/// What both sides keep is the SHAPE the caller asserts on — the start
/// preview ends with exactly one replacement character and the placeholder
/// content starts with exactly one — not the byte-identical lone surrogate,
/// which is not representable in a Rust `String`.
pub(crate) fn js_utf16_slice_prefix(text: &str, count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut units = 0usize;
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width <= count {
            out.push(character);
            units += width;
        } else {
            // The cut falls inside this character: legacy keeps only the
            // first surrogate half. Rust has no lone-surrogate value, so
            // emit the replacement for that half and stop.
            if width == 2 && units + 1 == count {
                out.push('\u{fffd}');
            }
            break;
        }
    }
    out
}

/// The tail `count` UTF-16 code units of `text` (`text.slice(-count)`),
/// with the same inside-pair rule as [`js_utf16_slice_prefix`]. The first
/// stored unit of a straddled astral tail is the low surrogate alone; Rust
/// has no value for it, so it collapses to `U+FFFD` (one unit, replacing the
/// two-unit original — the straddled character itself is NOT also emitted).
pub(crate) fn js_utf16_slice_suffix(text: &str, count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let total = js_utf16_length(text);
    let keep = total.saturating_sub(count);
    // Skip `keep` code units; if the skip ends inside a pair, emit U+FFFD
    // for the lone low half (see js_utf16_slice_prefix). The straddled
    // character is consumed by that replacement and must not also appear
    // whole: its first unit belonged to the skipped prefix.
    let mut out = String::new();
    let mut units = 0usize;
    for character in text.chars() {
        if units + character.len_utf16() <= keep {
            units += character.len_utf16();
            continue;
        }
        if units < keep {
            out.push('\u{fffd}');
            units += character.len_utf16();
            continue;
        }
        out.push(character);
        units += character.len_utf16();
    }
    out
}

fn finish_content(edited: &str, current: &str, expanded: &str, pasted: &PastedContents) -> String {
    // Preserve the original chip positions and caret on an unchanged save.
    // Replacing bodies by value is ambiguous when the same text occurs twice.
    if edited == expanded {
        return current.to_owned();
    }
    let mut content = edited.replace("\r\n", "\n");
    // Preserve explicit prompt newlines and blank lines. A paste's own final
    // LF appears only in the expanded file and may disappear during the edit.
    let can_strip_final_lf = !current.ends_with('\n') && !content.ends_with("\n\n");
    if content == expanded || (can_strip_final_lf && content.strip_suffix('\n') == Some(expanded)) {
        return current.to_owned();
    }
    // JS Object.entries visits integer keys numerically, not lexically.
    let mut entries: Vec<_> = pasted
        .iter()
        .filter_map(|(id, value)| id.parse::<u64>().ok().map(|id| (id, value)))
        .collect();
    entries.sort_by_key(|(id, _)| *id);
    for (id, value) in entries {
        if value["type"] == "text" {
            if let Some(text) = value["content"].as_str() {
                content = content.replacen(text, &pasted_reference(id, text), 1);
            }
        }
    }
    // Restore complete paste bodies first, including their trailing LF. Only
    // a remaining terminator can hide a backslash continuation on submit.
    if can_strip_final_lf && content.ends_with('\n') {
        content.pop();
    }
    content
}

#[cfg(test)]
mod editor_roundtrip_tests {
    use super::*;
    use crate::tty::{HistoryStore, InputEvent, InteractiveOutcome, InteractiveState};
    use std::time::Instant;

    fn save_editor(state: &mut InteractiveState, edited: &str, now: Instant) {
        assert_eq!(
            state.apply(InputEvent::ExternalEditor, now),
            InteractiveOutcome::ExternalEditor
        );
        let current = state.input.text();
        let expanded = expand_pasted_text(&current, &state.pasted_contents);
        let content = finish_content(edited, &current, &expanded, &state.pasted_contents);
        state.apply_editor_result(
            EditorResult {
                content: Some(content),
                error: None,
            },
            now,
        );
    }

    #[test]
    fn replacing_final_paste_preserves_backslash_continuation() {
        let now = Instant::now();
        for edited in ["说明\\\n", "说明\\\r\n"] {
            let mut state =
                InteractiveState::with_history(HistoryStore::in_memory("test", None), (80, 24));
            state.apply(InputEvent::Paste("甲\n乙\n丙\n".into()), now);
            assert_eq!(state.input.text(), "[Pasted text #1 +3 lines]");
            save_editor(&mut state, edited, now);
            assert_eq!(state.input.text(), "说明\\");
            assert_eq!(
                state.apply(InputEvent::Submit, now),
                InteractiveOutcome::Redraw
            );
            assert_eq!(state.input.text(), "说明\n");
        }
    }

    #[test]
    fn deleting_suffix_restores_final_paste_across_crlf_saves() {
        let mut state =
            InteractiveState::with_history(HistoryStore::in_memory("test", None), (80, 24));
        let now = Instant::now();
        state.apply(InputEvent::Paste("甲\r\n乙\r\n丙\r\n".into()), now);
        state.apply(InputEvent::Char('尾'), now);
        assert_eq!(state.input.text(), "[Pasted text #1 +3 lines]尾");
        for edited in ["甲\r\n乙\r\n丙\r\n", "甲\n乙\n丙\n", "甲\r\n乙\r\n丙\r\n"] {
            save_editor(&mut state, edited, now);
            assert_eq!(state.input.text(), "[Pasted text #1 +3 lines]");
            assert_eq!(
                expand_pasted_text(&state.input.text(), &state.pasted_contents),
                "甲\n乙\n丙\n"
            );
        }
    }

    #[test]
    fn ctrl_g_empty_draft_strips_one_terminator_but_keeps_blank_lines() {
        let mut state =
            InteractiveState::with_history(HistoryStore::in_memory("test", None), (80, 24));
        let now = Instant::now();
        save_editor(&mut state, "\r\n", now);
        assert_eq!(state.input.text(), "");
        save_editor(&mut state, "说明\\\r\n", now);
        assert_eq!(state.input.text(), "说明\\");
        save_editor(&mut state, "说明\r\n\r\n", now);
        assert_eq!(state.input.text(), "说明\n\n");
    }

    #[test]
    fn unchanged_save_keeps_multiline_paste_and_unicode_caret() {
        let mut state =
            InteractiveState::with_history(HistoryStore::in_memory("test", None), (80, 24));
        let now = Instant::now();
        state.input.set_text("中😀 ");
        state.apply(InputEvent::Paste("甲\r\n乙\r\n丙\r\n".into()), now);
        state.input.set_offset(2);
        let current = state.input.text();
        assert_eq!(current, "中😀 [Pasted text #1 +3 lines]");
        let expanded = expand_pasted_text(&current, &state.pasted_contents);
        assert_eq!(expanded, "中😀 甲\n乙\n丙\n");
        for edited in [&expanded, &expanded.replace('\n', "\r\n")] {
            save_editor(&mut state, edited, now);
            assert_eq!(state.input.text(), current);
            assert_eq!(state.input.offset(), 2);
        }
        let changed = finish_content(
            "新 甲\r\n乙\r\n丙\r\n",
            &current,
            &expanded,
            &state.pasted_contents,
        );
        assert_eq!(changed, "新 [Pasted text #1 +3 lines]");
    }

    #[test]
    fn automatic_final_crlf_preserves_truncated_reference_position() {
        let expanded = "a".repeat(TRUNCATION_THRESHOLD_UTF16 + 1);
        let (current, pasted) = maybe_truncate_input(&expanded, &PastedContents::new());
        let edited = format!("{expanded}\r\n");
        assert_eq!(
            finish_content(&edited, &current, &expanded, &pasted),
            current
        );
    }
}

pub fn hydrate_history_pastes(pasted: &mut PastedContents, config_dir: &Path) {
    pasted.retain(|_, value| {
        if value["content"]
            .as_str()
            .is_some_and(|content| !content.is_empty())
        {
            return true;
        }
        let Some(hash) = value["contentHash"].as_str() else {
            return false;
        };
        // Legacy writes 16 hex characters. Never let foreign history data
        // turn this cache read into a path outside paste-cache.
        if hash.len() != 16 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return false;
        }
        let path = config_dir.join("paste-cache").join(format!("{hash}.txt"));
        let Ok(content) = read_paste_cache_entry(&path) else {
            return false;
        };
        if content.is_empty() {
            return false;
        }
        value["content"] = content.into();
        true
    });
}

fn read_paste_cache_entry(path: &Path) -> io::Result<String> {
    read_paste_cache_entry_with_limit(path, MAX_PASTE_CACHE_ENTRY_BYTES)
}

fn read_paste_cache_entry_with_limit(path: &Path, max_bytes: u64) -> io::Result<String> {
    use std::io::Read as _;

    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "paste-cache entry is not a regular file",
        ));
    }
    read_paste_cache_entry_from_reader(file, metadata.len(), max_bytes)
}

fn read_paste_cache_entry_from_reader(
    mut reader: impl io::Read,
    metadata_len: u64,
    max_bytes: u64,
) -> io::Result<String> {
    use std::io::Read as _;

    if metadata_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "paste-cache entry exceeds its size limit",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata_len).unwrap_or(0));
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "paste-cache entry grew past its size limit",
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod paste_cache_read_bounds_tests {
    use super::{read_paste_cache_entry_from_reader, read_paste_cache_entry_with_limit};
    use std::io::{self, Cursor, Read};

    struct CountingReader {
        remaining: usize,
        consumed: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(output.len());
            output[..count].fill(b'x');
            self.remaining -= count;
            self.consumed += count;
            Ok(count)
        }
    }

    struct NoRead;

    impl Read for NoRead {
        fn read(&mut self, _output: &mut [u8]) -> io::Result<usize> {
            panic!("oversized paste-cache metadata must reject before reading")
        }
    }

    #[test]
    fn paste_cache_file_reader_accepts_exact_limit_and_skips_oversize_entry() {
        let directory = tempfile::tempdir().expect("paste cache directory");
        assert!(read_paste_cache_entry_with_limit(directory.path(), 4).is_err());
        let path = directory.path().join("entry.txt");
        std::fs::write(&path, b"four").expect("write exact-limit entry");
        assert_eq!(read_paste_cache_entry_with_limit(&path, 4).unwrap(), "four");

        let file = std::fs::File::create(&path).expect("recreate oversized entry");
        file.set_len(5).expect("expand entry past the limit");
        assert!(read_paste_cache_entry_with_limit(&path, 4).is_err());
    }

    #[test]
    fn paste_cache_reader_detects_growth_after_metadata_at_cap_plus_one() {
        let mut reader = CountingReader {
            remaining: 100,
            consumed: 0,
        };
        assert!(read_paste_cache_entry_from_reader(&mut reader, 1, 8).is_err());
        assert_eq!(reader.consumed, 9);
    }

    #[test]
    fn paste_cache_reader_rejects_oversized_metadata_without_reading() {
        assert!(read_paste_cache_entry_from_reader(NoRead, 9, 8).is_err());
        assert_eq!(
            read_paste_cache_entry_from_reader(Cursor::new(b"short"), 5, 8).unwrap(),
            "short"
        );
    }
}

/// The paste-cache directory under `config_dir` (`pasteStore.ts:8`
/// `PASTE_STORE_DIR = 'paste-cache'`).
pub(crate) fn paste_store_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("paste-cache")
}

/// `hashPastedText` (`src/utils/pasteStore.ts:21`): SHA-256 hex, first 16
/// characters. Probe `.tmp-vim-probe/paste-oracle.ts` prints:
/// "empty string" → `e3b0c44298fc1c14`, "hello" → `2cf24dba5fb0a30e`,
/// "with newline" → `7e18f737311b2dc3`,
/// "utf8 non-ascii" (`'é'.repeat(10) + " hello"`) → `3c48591d8d098a45`.
pub fn hash_pasted_text(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex[..16].to_owned()
}

/// `storePastedText` (`src/utils/pasteStore.ts:37-55`): writes `{hash}.txt`
/// under `paste-cache/` with mode `0o600` on Unix, swallowing the failure
/// (`catch` → `logForDebugging`, no throw). Rust mirrors the async
/// fire-and-forget contract: the caller decides the hash BEFORE this
/// synchronous write, and a failed write is reported to the caller so it can
/// fall back to storing inline — a pasted text must never vanish because its
/// cache file could not be written. The `0o600` is unix-only in legacy and the
/// unix arm is gone (round 120): Windows has no POSIX mode.
pub fn store_pasted_text(config_dir: &Path, hash: &str, content: &str) -> io::Result<()> {
    let dir = paste_store_dir(config_dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{hash}.txt"));
    std::fs::write(&path, content)
}

/// `MAX_PASTED_CONTENT_LENGTH = 1024` (`src/history.ts:20`), measured in JS
/// UTF-16 units (`content.content.length <= 1024`). Content at or below the
/// cap is stored inline; above it, the history entry drops the inline text
/// and stores `contentHash` instead. Probe `paste-oracle.ts` pins the
/// classifier shape: the same pasted body either holds `content` or
/// `contentHash`, never both.
pub(crate) const MAX_INLINE_PASTED_UTF16_LEN: usize = 1024;

/// Prepare `pasted` for a history entry, the Rust half of
/// `addToPromptHistory` (`src/history.ts:358-396`): image entries are
/// skipped (they live in `image-cache`), and every text entry whose
/// UTF-16 length exceeds 1024 is replaced by a `contentHash` reference
/// after an attempted cache write. The in-memory `pasted` the prompt state
/// keeps is untouched — only the persisted entry is rewritten — and a
/// failed cache write keeps the inline content, because dropping it without
/// the backing file would lose the paste with no recovery path.
pub fn persisted_pastes(pasted: &PastedContents, config_dir: Option<&Path>) -> PastedContents {
    let mut out = PastedContents::new();
    for (id, value) in pasted {
        if value["type"] != "text" {
            continue;
        }
        let Some(content) = value["content"].as_str() else {
            continue;
        };
        if js_utf16_length(content) <= MAX_INLINE_PASTED_UTF16_LEN {
            out.insert(id.clone(), value.clone());
            continue;
        }
        let Some(config_dir) = config_dir else {
            out.insert(id.clone(), value.clone());
            continue;
        };
        let hash = hash_pasted_text(content);
        if store_pasted_text(config_dir, &hash, content).is_ok() {
            out.insert(
                id.clone(),
                serde_json::json!({
                    "id": value["id"].clone(),
                    "type": "text",
                    "contentHash": hash,
                }),
            );
        } else {
            out.insert(id.clone(), value.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Truncation (inputPaste.ts)
// ---------------------------------------------------------------------------

/// `TRUNCATION_THRESHOLD = 10000`, `PREVIEW_LENGTH = 1000`
/// (`src/components/PromptInput/inputPaste.ts:4-5`). At or below 10000 UTF-16
/// units the input is used verbatim; above it, a 500-unit head and tail are
/// kept around a `[...Truncated text #N +M lines...]` reference whose body
/// goes to `pasted_contents` under the same id.
pub(crate) const TRUNCATION_THRESHOLD_UTF16: usize = 10_000;
pub(crate) const TRUNCATION_PREVIEW_UTF16: usize = 1_000;

/// `formatTruncatedTextRef` (`inputPaste.ts:57-58`): the `+N lines` clause is
/// present even when `N` is 0.
fn truncated_text_reference(id: u64, num_lines: usize) -> String {
    format!("[...Truncated text #{id} +{num_lines} lines...]")
}

/// `maybeTruncateMessageForInput` (`inputPaste.ts:20-54`). The gate and both
/// preview cuts are in UTF-16 units (`text.length`, `text.slice()`), so an
/// astral character straddling the 500-unit cut is split exactly as
/// `js_utf16_slice_prefix`/`js_utf16_slice_suffix` document. Probe
/// `paste-oracle-2.ts` prints for `'a'×499 + '😀'×6 + 'b'×9501` (10012 units)
/// a 1034-unit `truncatedText` ending its head in a lone `\ud83d` and a
/// `placeholderContent` starting with a lone `\ude00`.
pub(crate) fn maybe_truncate_message_for_input(text: &str, next_paste_id: u64) -> (String, String) {
    if js_utf16_length(text) <= TRUNCATION_THRESHOLD_UTF16 {
        return (text.to_owned(), String::new());
    }
    let half = TRUNCATION_PREVIEW_UTF16 / 2;
    let start_text = js_utf16_slice_prefix(text, half);
    let end_text = js_utf16_slice_suffix(text, half);
    let total = js_utf16_length(text);
    // The middle slice is the original string with `half` units dropped from
    // each end. Both helper cuts run on the ORIGINAL text (never on a string
    // a previous cut already rewrote), so a straddled astral character is
    // attributed to exactly one side.
    let placeholder_content = js_utf16_slice_narrow(text, half, total - half);
    let truncated_lines = pasted_line_count(&placeholder_content);
    debug_assert_eq!(js_utf16_length(&placeholder_content), total - 2 * half);
    let truncated_text = format!(
        "{start_text}{}{end_text}",
        truncated_text_reference(next_paste_id, truncated_lines)
    );
    (truncated_text, placeholder_content)
}

/// The UTF-16 window `[start, end)` of `text` — `text.slice(start, end)` —
/// with the inside-pair rule `js_utf16_slice_prefix` documents: a window that
/// begins inside a surrogate pair starts with `U+FFFD`, and a window that
/// ends inside one ends with `U+FFFD`.
pub(crate) fn js_utf16_slice_narrow(text: &str, start: usize, end: usize) -> String {
    if start >= end {
        return String::new();
    }
    let mut out = String::new();
    let mut units = 0usize;
    for character in text.chars() {
        let width = character.len_utf16();
        let next = units + width;
        if next <= start {
            units = next;
            continue;
        }
        if units < start {
            // The window starts inside this character (astral only — a BMP
            // character is one unit and cannot straddle a unit boundary).
            // The kept low half collapses to U+FFFD; the character is NOT
            // also emitted whole, since its high half belonged to the prefix
            // outside the window.
            out.push('\u{fffd}');
            units = next;
            continue;
        }
        if next <= end {
            out.push(character);
            units = next;
        } else {
            // The window ends inside this character: keep the lone first
            // half as U+FFFD (see js_utf16_slice_prefix).
            if units + 1 == end {
                out.push('\u{fffd}');
            }
            break;
        }
    }
    out
}

/// `maybeTruncateInput` (`inputPaste.ts:61-92`): the fresh id is
/// `max(existing) + 1` (or 1 for an empty store), and a short input returns
/// the store verbatim ("short input keeps store verbatim" in probe
/// `paste-oracle.ts`).
pub(crate) fn maybe_truncate_input(
    input: &str,
    pasted_contents: &PastedContents,
) -> (String, PastedContents) {
    let next_paste_id = pasted_contents
        .keys()
        .filter_map(|id| id.parse::<u64>().ok())
        .max()
        .map_or(1, |max| max.saturating_add(1));
    let (truncated_text, placeholder_content) =
        maybe_truncate_message_for_input(input, next_paste_id);
    if placeholder_content.is_empty() {
        return (input.to_owned(), pasted_contents.clone());
    }
    let mut new_contents = pasted_contents.clone();
    new_contents.insert(
        next_paste_id.to_string(),
        serde_json::json!({
            "id": next_paste_id,
            "type": "text",
            "content": placeholder_content,
        }),
    );
    (truncated_text, new_contents)
}
