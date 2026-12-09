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
    let prepared = create_prompt_file(&temp_dir, &expand_pasted_text(current, pasted));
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
                    String::from_utf8_lossy(&content).into_owned(),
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

fn finish_content(mut content: String, pasted: &PastedContents) -> String {
    if content.ends_with('\n') && !content.ends_with("\n\n") {
        content.pop();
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
    content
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
        let Ok(content) =
            std::fs::read_to_string(config_dir.join("paste-cache").join(format!("{hash}.txt")))
        else {
            return false;
        };
        if content.is_empty() {
            return false;
        }
        value["content"] = content.into();
        true
    });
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

#[cfg(test)]
pub(super) fn fixture_editor(mode: &str, audit: &Path) -> Editor {
    fn quote(text: &str) -> String {
        if cfg!(windows) {
            format!("\"{text}\"")
        } else {
            format!("'{}'", text.replace('\'', "'\\''"))
        }
    }
    let python = if cfg!(windows) { "python" } else { "python3" };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("prompt_editor_fixture.py");
    Editor::new(format!(
        "{python} {} {mode} {}",
        quote(&fixture.to_string_lossy()),
        quote(&audit.to_string_lossy()),
    ))
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct RecordingTerminal {
    pub effects: Vec<TerminalEffect>,
    pub fail_once: Option<TerminalEffect>,
    pub size: Option<(u16, u16)>,
}

#[cfg(test)]
impl EditorTerminal for RecordingTerminal {
    fn size(&self) -> io::Result<Option<(u16, u16)>> {
        Ok(self.size)
    }

    fn apply(&mut self, effect: TerminalEffect) -> io::Result<()> {
        self.effects.push(effect);
        if self.fail_once == Some(effect) {
            self.fail_once = None;
            return Err(io::Error::other("fixture terminal transition failed"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A scratch directory under the checkout, not under `%TEMP%`.
    ///
    /// `tempfile::tempdir()` resolves its parent through `std::env::temp_dir()`,
    /// so on a host whose temp root is not writable for this process every test
    /// that calls it fails before reaching the code under test — measured on
    /// this box by running the suite with `TEMP` pointed at a nonexistent
    /// directory: 14 passed, 6 failed, and all 6 panics were the
    /// `tempdir().unwrap()` of the scaffolding. Those are environmental;
    /// `tempdir_in` removes the dependency while keeping automatic cleanup, and
    /// no assertion changes.
    fn scratch_dir() -> tempfile::TempDir {
        let root = crate::test_support::root().join("prompt-editor-scratch");
        std::fs::create_dir_all(&root).unwrap();
        tempfile::Builder::new()
            .prefix("prompt-editor-")
            .tempdir_in(root)
            .unwrap()
    }

    #[test]
    fn editor_selection_matches_environment_and_platform_order() {
        let selected = select_editor(Some(" vi -f "), Some("nano"), false, |_| false).unwrap();
        assert_eq!(selected.command, "vi -f");
        assert!(selected.alternate_screen);
        assert_eq!(
            select_editor(Some(" "), Some(" nano "), false, |_| false)
                .unwrap()
                .command,
            "nano"
        );
        assert_eq!(
            select_editor(None, None, true, |_| panic!("Windows never probes PATH"))
                .unwrap()
                .command,
            "start /wait notepad"
        );
        assert_eq!(
            select_editor(None, None, false, |name| name == "vi" || name == "nano")
                .unwrap()
                .command,
            "vi"
        );
        assert!(select_editor(None, None, false, |_| false).is_none());
    }

    #[test]
    fn exact_wait_overrides_and_gui_classification_match_legacy() {
        assert_eq!(Editor::new("code".into()).invocation(), "code -w");
        assert_eq!(Editor::new("subl".into()).invocation(), "subl --wait");
        for command in ["code --wait", "code-insiders", "cursor", "/usr/bin/code"] {
            let editor = Editor::new(command.into());
            assert_eq!(editor.invocation(), command);
            assert!(!editor.alternate_screen, "{command}");
        }
        assert!(Editor::new("/home/code/bin/nvim".into()).alternate_screen);
        assert!(Editor::new("start /wait notepad".into()).alternate_screen);
        assert!(!Editor::new("notepad".into()).alternate_screen);
    }

    #[test]
    fn references_expand_only_original_offsets_and_text_payloads() {
        let pasted = json!({
            "1": {"type":"text","content":"literal [Pasted text #2]"},
            "2": {"type":"text","content":"two"},
            "3": {"type":"image","content":"binary"},
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            expand_pasted_text(
                "[Pasted text #1] + [Pasted text #2] [Image #3] [Pasted text #0]",
                &pasted
            ),
            "literal [Pasted text #2] + two [Image #3] [Pasted text #0]"
        );
        assert_eq!(
            expand_pasted_text(
                "[...Truncated text #2 +1 lines...] [Pasted text #02]",
                &pasted
            ),
            "two two"
        );
    }

    #[test]
    fn pasted_line_count_matches_legacy_get_pasted_text_ref_num_lines() {
        // `getPastedTextRefNumLines` (`src/history.ts:47-49`) is
        // `(text.match(/\r\n|\r|\n/g) || []).length`. The port counts `\r` and
        // counts `\n` only when the previous character was not `\r`
        // (`pasted_line_count`, above). The two expressions agree on every
        // input below — this table is the rule's pin, not a sample.
        //
        // Every expectation was produced by running the REAL legacy function
        // under bun (`.tmp-multiline-probe/line-count-oracle.ts`), so it comes
        // from the spec rather than from a re-reading of the port.
        for (text, expected) in [
            ("", 0),
            ("a", 0),
            ("a\rnb", 1), // literal backslash-n: not a newline
            ("\n", 1),
            ("\n\n", 2),
            ("a\n", 1),
            ("a\nb", 1),
            ("a\nb\n", 2),
            ("one\ntwo", 1),
            ("one\ntwo\n", 2),
            ("one\ntwo\nthree", 2),
            // CRLF counts as ONE separator, not two.
            ("a\r\nb", 1),
            ("a\r\nb\r\nc", 2),
            ("\r\n", 1),
            // Lone CR is a separator on its own, and CR followed by LF is not
            // a second one — but a doubled CR is two.
            ("a\rb", 1),
            ("a\r\rb", 2),
            // A CR then LF then LF: the first pair is one, the second LF is not
            // preceded by CR, so it adds one.
            ("a\r\n\nb", 2),
            // LF then CR: neither half of a CRLF, so both count.
            ("a\n\rb", 2),
        ] {
            assert_eq!(pasted_line_count(text), expected, "{text:?}");
        }
    }

    #[test]
    fn text_paste_reference_omits_the_line_clause_at_zero_and_pluralizes_otherwise() {
        // `formatPastedTextRef` (`src/history.ts:51-56`): the `+N lines` clause
        // appears only when `numLines !== 0`, and the word is always "lines"
        // even for one. Probe `line-count-oracle.ts` printed these exact refs.
        assert_eq!(pasted_reference(7, ""), "[Pasted text #7]");
        assert_eq!(pasted_reference(7, "a"), "[Pasted text #7]");
        assert_eq!(pasted_reference(7, "\n"), "[Pasted text #7 +1 lines]");
        assert_eq!(pasted_reference(7, "a\nb"), "[Pasted text #7 +1 lines]");
        assert_eq!(
            pasted_reference(7, "one\ntwo\n"),
            "[Pasted text #7 +2 lines]"
        );
        assert_eq!(
            pasted_reference(7, "one\ntwo\nthree"),
            "[Pasted text #7 +2 lines]"
        );
        assert_eq!(pasted_reference(7, "a\r\nb"), "[Pasted text #7 +1 lines]");
    }

    #[test]
    fn finish_content_strips_one_trailing_newline_before_recollapsing() {
        // `editPromptInEditor` (`src/utils/promptEditor.ts:164-177`) runs in a
        // fixed order: (1) drop ONE trailing newline when there is exactly one,
        // (2) then re-collapse any pasted blob still present verbatim.
        //
        // That order is a legacy BUG when the stored blob itself ends with a
        // newline: step (1) removes the trailing newline from the whole edited
        // prompt, so the blob no longer appears and step (2) silently leaves it
        // inlined instead of forming a `[Pasted text #N]` pill. This port shares
        // the bug, and this test pins it so a future "fix" shows up as a red
        // rather than as an unrecorded divergence from legacy.
        let mut pasted = PastedContents::new();
        pasted.insert(
            "1".into(),
            json!({"id": 1, "type": "text", "content": "one\ntwo\n"}),
        );
        assert_eq!(finish_content("one\ntwo\n".into(), &pasted), "one\ntwo");

        // The same blob WITHOUT a trailing newline does collapse, which is what
        // shows the difference is the newline strip and not the match itself.
        let mut no_newline = PastedContents::new();
        no_newline.insert(
            "1".into(),
            json!({"id": 1, "type": "text", "content": "one\ntwo"}),
        );
        assert_eq!(
            finish_content("one\ntwo".into(), &no_newline),
            "[Pasted text #1 +1 lines]"
        );

        // A trailing blank line ("\n\n") is NOT stripped (`:166` requires not
        // already ending in two), so the blob still matches and collapses.
        assert_eq!(
            finish_content("one\ntwo\n\n".into(), &pasted),
            "[Pasted text #1 +2 lines]\n"
        );
    }

    #[test]
    fn expanded_paste_content_keeps_real_newlines_for_the_editor() {
        // Question 5 of the audit: a multiline paste must reach the editor as a
        // buffer with REAL newlines, and only become a reference on the way in
        // (`InputEvent::Paste`) or on the way back out (`finish_content`).
        // `expandPastedTextRefs` (`src/history.ts:81-100`) splices the payload
        // verbatim, and the evidence that it is verbatim is that the newlines
        // count is unchanged after the round trip.
        let mut pasted = PastedContents::new();
        pasted.insert(
            "1".into(),
            json!({"id": 1, "type": "text", "content": "one\ntwo\nthree"}),
        );
        let expanded = expand_pasted_text("before [Pasted text #1] after", &pasted);
        assert_eq!(expanded, "before one\ntwo\nthree after");
        assert_eq!(pasted_line_count(&expanded), 2);

        // And a reference-looking string INSIDE the payload is not rescanned,
        // which is what makes the splice-by-original-offset rule observable.
        let mut nested = PastedContents::new();
        nested.insert(
            "1".into(),
            json!({"id": 1, "type": "text", "content": "a\n[Pasted text #2]\nb"}),
        );
        nested.insert(
            "2".into(),
            json!({"id": 2, "type": "text", "content": "NO"}),
        );
        assert_eq!(
            expand_pasted_text("[Pasted text #1]", &nested),
            "a\n[Pasted text #2]\nb"
        );
    }

    #[test]
    fn finishing_preserves_newlines_and_numeric_ordered_first_recollapse() {
        let empty = PastedContents::new();
        for (input, expected) in [
            ("x\n", "x"),
            ("x\n\n", "x\n\n"),
            ("x\r\n", "x\r"),
            ("\n", ""),
            (" x ", " x "),
        ] {
            assert_eq!(finish_content(input.into(), &empty), expected);
        }
        let pasted = json!({
            "10":{"type":"text","content":"abc"},
            "2":{"type":"text","content":"abc"},
            "3":{"type":"image","content":"image bytes"},
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            finish_content("abc abc abc image bytes".into(), &pasted),
            "[Pasted text #2] [Pasted text #10] abc image bytes"
        );
        assert_eq!(pasted_line_count("a\r\nb\rc\nd"), 3);
        assert_eq!(pasted_reference(8, "a\nb\n"), "[Pasted text #8 +2 lines]");
    }

    #[test]
    fn actual_editor_process_roundtrips_and_cleans_temporary_file() {
        let directory = scratch_dir();
        let audit = directory.path().join("audit with spaces.json");
        let mut terminal = RecordingTerminal::default();
        // `edit_prompt_in` with an explicit root: this test is about the editor
        // round trip and the generated NAME, which must not depend on whether
        // the host's `%TEMP%` is writable for this process. The production
        // wrapper's choice of root is covered by the precedence matrix, and its
        // refusal when that root is unusable by the test below.
        let result = edit_prompt_in(
            Some(&fixture_editor("edit", &audit)),
            "snowman \u{2603}\nsecond line",
            &PastedContents::new(),
            &mut terminal,
            directory.path().to_path_buf(),
        )
        .unwrap();
        assert_eq!(
            result.content.as_deref(),
            Some("edited: snowman \u{2603}\nsecond line")
        );
        assert_eq!(result.error, None);
        let audit: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(audit).unwrap()).unwrap();
        assert_eq!(audit["original"], "snowman \u{2603}\nsecond line");
        let path = Path::new(audit["path"].as_str().unwrap());
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        // `generateTempFilePath()`'s defaults (`src/utils/tempfile.ts:19-31`):
        // `claude-prompt-<randomUUID()>.md` in `os.tmpdir()`. The extension and
        // prefix are observable — the path is handed to the user's editor
        // command, so filetype detection keys off the `.md`.
        assert!(name.starts_with("claude-prompt-"), "{name}");
        assert!(name.ends_with(".md"), "{name}");
        let uuid = name
            .trim_start_matches("claude-prompt-")
            .trim_end_matches(".md");
        assert_eq!(uuid.len(), 36, "{name}");
        assert_eq!(uuid.matches('-').count(), 4, "{name}");
        assert!(uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
        assert!(!path.exists());
        assert_eq!(
            terminal.effects,
            [
                TerminalEffect::Clear,
                TerminalEffect::Capture(false),
                TerminalEffect::Raw(false),
                TerminalEffect::Alternate(true),
                TerminalEffect::Alternate(false),
                TerminalEffect::Raw(true),
                TerminalEffect::Capture(true),
            ]
        );
    }

    #[test]
    fn editor_failures_and_deleted_files_restore_terminal_and_preserve_input() {
        let directory = scratch_dir();
        for mode in ["fail", "delete"] {
            let audit = directory.path().join(format!("{mode}.json"));
            let mut terminal = RecordingTerminal::default();
            let result = edit_prompt_in(
                Some(&fixture_editor(mode, &audit)),
                "original",
                &PastedContents::new(),
                &mut terminal,
                directory.path().to_path_buf(),
            )
            .unwrap();
            assert_eq!(result.content, None);
            if mode == "fail" {
                assert_eq!(
                    result.error.as_deref(),
                    Some(if cfg!(windows) {
                        "Python exited with code 7"
                    } else {
                        "Python3 exited with code 7"
                    })
                );
            } else {
                assert_eq!(result.error, None);
            }
            assert_eq!(
                terminal.effects.last(),
                Some(&TerminalEffect::Capture(true))
            );
            let audit: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(audit).unwrap()).unwrap();
            assert!(!Path::new(audit["path"].as_str().unwrap()).exists());
        }
    }

    #[test]
    fn empty_and_multiple_newline_editor_results_are_not_discarded() {
        let directory = scratch_dir();
        for (mode, expected) in [("empty", ""), ("double-newline", "edited\n\n")] {
            let result = edit_prompt_in(
                Some(&fixture_editor(
                    mode,
                    &directory.path().join(format!("{mode}.json")),
                )),
                "old prompt",
                &PastedContents::new(),
                &mut RecordingTerminal::default(),
                directory.path().to_path_buf(),
            )
            .unwrap();
            assert_eq!(result.content.as_deref(), Some(expected));
        }
    }

    #[test]
    fn no_editor_is_noop_and_gui_handoff_does_not_enter_alternate_screen() {
        let mut terminal = RecordingTerminal::default();
        assert_eq!(
            edit_prompt(None, "untouched", &PastedContents::new(), &mut terminal).unwrap(),
            EditorResult::default()
        );
        assert!(terminal.effects.is_empty());
        let directory = scratch_dir();
        let mut editor = fixture_editor("unchanged", &directory.path().join("gui.json"));
        // Exercise the GUI handoff branch with the harmless fixture process.
        editor.alternate_screen = false;
        let result = edit_prompt_in(
            Some(&editor),
            "unchanged",
            &PastedContents::new(),
            &mut terminal,
            directory.path().to_path_buf(),
        )
        .unwrap();
        assert_eq!(result.content.as_deref(), Some("unchanged"));
        assert_eq!(
            terminal.effects,
            [
                TerminalEffect::Clear,
                TerminalEffect::Capture(false),
                TerminalEffect::Raw(false),
                TerminalEffect::Raw(true),
                TerminalEffect::Capture(true),
            ]
        );
    }

    #[test]
    fn failed_terminal_transition_rolls_back_and_does_not_launch_editor() {
        let directory = scratch_dir();
        let audit = directory.path().join("never-launched.json");
        let mut terminal = RecordingTerminal {
            fail_once: Some(TerminalEffect::Alternate(true)),
            ..RecordingTerminal::default()
        };
        assert!(
            edit_prompt_in(
                Some(&fixture_editor("edit", &audit)),
                "keep",
                &PastedContents::new(),
                &mut terminal,
                directory.path().to_path_buf(),
            )
            .is_err()
        );
        assert!(!audit.exists());
        assert_eq!(
            &terminal.effects[4..],
            [
                TerminalEffect::Alternate(false),
                TerminalEffect::Raw(true),
                TerminalEffect::Capture(true),
            ]
        );
    }

    #[test]
    fn external_operation_reclaims_terminal_before_returning_a_spawn_error() {
        let mut terminal = RecordingTerminal::default();
        let result = with_terminal_handoff(&mut terminal, true, || {
            Err::<(), _>(io::Error::new(
                io::ErrorKind::NotFound,
                "fixture spawn error",
            ))
        })
        .unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(
            terminal.effects,
            [
                TerminalEffect::Clear,
                TerminalEffect::Capture(false),
                TerminalEffect::Raw(false),
                TerminalEffect::Alternate(true),
                TerminalEffect::Alternate(false),
                TerminalEffect::Raw(true),
                TerminalEffect::Capture(true),
            ]
        );
    }

    #[test]
    fn failed_handoff_never_enters_external_operation() {
        for transition in [
            TerminalEffect::Clear,
            TerminalEffect::Capture(false),
            TerminalEffect::Raw(false),
            TerminalEffect::Alternate(true),
        ] {
            let mut terminal = RecordingTerminal {
                fail_once: Some(transition),
                ..RecordingTerminal::default()
            };
            let mut ran = false;
            let result = with_terminal_handoff(&mut terminal, true, || ran = true);
            assert!(result.is_err(), "{transition:?}");
            assert!(!ran, "{transition:?}");
            if transition != TerminalEffect::Clear {
                assert_eq!(
                    terminal.effects.last(),
                    Some(&TerminalEffect::Capture(true))
                );
            }
        }
    }

    #[test]
    fn handoff_restores_on_unwind_and_retries_failed_restore() {
        let mut terminal = RecordingTerminal::default();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<()> = with_terminal_handoff(&mut terminal, true, || {
                panic!("fixture panic");
            });
        }));
        assert!(panic.is_err());
        assert_eq!(
            terminal.effects.last(),
            Some(&TerminalEffect::Capture(true))
        );
        terminal.fail_once = Some(TerminalEffect::Raw(true));
        {
            let mut handoff = Handoff::enter(&mut terminal, false).unwrap();
            assert!(handoff.restore().is_err());
        }
        assert_eq!(terminal.effects.last(), Some(&TerminalEffect::Raw(true)));
    }

    #[test]
    fn hash_pasted_text_matches_legacy_sha256_first_16() {
        // `hashPastedText` (`src/utils/pasteStore.ts:21`) is
        // `createHash('sha256').update(s).digest('hex').slice(0, 16)`.
        // Every value below was printed by running the real legacy function
        // under bun (`.tmp-vim-probe/paste-oracle.ts`):
        //   "" → e3b0c44298fc1c14
        //   "hello" → 2cf24dba5fb0a30e
        //   "a\nb" → 7e18f737311b2dc3
        //   "héllo" → 3c48591d8d098a45
        assert_eq!(hash_pasted_text(""), "e3b0c44298fc1c14");
        assert_eq!(hash_pasted_text("hello"), "2cf24dba5fb0a30e");
        assert_eq!(hash_pasted_text("a\nb"), "7e18f737311b2dc3");
        assert_eq!(hash_pasted_text("héllo"), "3c48591d8d098a45");
        assert_eq!(hash_pasted_text("hello").len(), 16);
    }

    #[test]
    fn persisted_pastes_externalize_over_the_utf16_inline_cap() {
        // `addToPromptHistory` (`src/history.ts:358-396`) keeps content inline
        // at or below 1024 UTF-16 units and swaps `content` for `contentHash`
        // above it, writing `paste-cache/{hash}.txt`. The 1024-unit cap is
        // `content.content.length` — UTF-16, so 513 emoji (1026 units, 2052
        // bytes) externalize while 512 emoji (1024 units) stay inline.
        let directory = scratch_dir();
        let config_dir = directory.path().to_path_buf();

        let inline_at_cap = "é".repeat(1024); // 1024 units, 2048 bytes
        let over_cap = "é".repeat(1025);
        let emoji_at_cap = "😀".repeat(512); // 1024 units, 2048 bytes
        let emoji_over_cap = "😀".repeat(513); // 1026 units, 2052 bytes
        let mut pasted = PastedContents::new();
        for (id, content) in [
            ("1", inline_at_cap.clone()),
            ("2", over_cap.clone()),
            ("3", emoji_at_cap.clone()),
            ("4", emoji_over_cap.clone()),
        ] {
            pasted.insert(
                id.to_string(),
                json!({"id": id.parse::<u64>().unwrap(), "type": "text", "content": content}),
            );
        }
        let persisted = persisted_pastes(&pasted, Some(&config_dir));
        assert_eq!(persisted.len(), 4);
        // At the cap: inline, no hash, no cache file.
        assert_eq!(
            persisted["1"]["content"].as_str(),
            Some(inline_at_cap.as_str())
        );
        assert!(persisted["1"].get("contentHash").is_none());
        assert_eq!(
            persisted["3"]["content"].as_str(),
            Some(emoji_at_cap.as_str())
        );
        assert!(persisted["3"].get("contentHash").is_none());
        // Over: hash reference, and the backing file holds the bytes.
        for id in ["2", "4"] {
            let hash = persisted[id]["contentHash"]
                .as_str()
                .expect("over-cap needs a hash");
            assert_eq!(hash.len(), 16);
            assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(persisted[id].get("content").is_none());
            let backed =
                std::fs::read_to_string(config_dir.join("paste-cache").join(format!("{hash}.txt")))
                    .unwrap();
            assert_eq!(
                backed,
                if id == "2" {
                    over_cap.as_str()
                } else {
                    emoji_over_cap.as_str()
                }
            );
        }
        assert_ne!(persisted["2"]["contentHash"], persisted["4"]["contentHash"]);
        // The in-memory store is untouched.
        assert_eq!(pasted["2"]["content"].as_str(), Some(over_cap.as_str()));
        // A missing config dir (in-memory history) keeps everything inline.
        let in_memory = persisted_pastes(&pasted, None);
        assert_eq!(in_memory["2"]["content"].as_str(), Some(over_cap.as_str()));
        assert_eq!(
            in_memory["4"]["content"].as_str(),
            Some(emoji_over_cap.as_str())
        );
    }

    #[test]
    fn maybe_truncate_boundary_matches_legacy_threshold() {
        // (L5) boundary probe below.
        // `maybeTruncateMessageForInput` (`inputPaste.ts:20-54`): truncated
        // only ABOVE 10000 UTF-16 units. Probe `paste-oracle.ts` prints
        // "len 10000 truncated?" → true via placeholderContent === '' being
        // false (the placeholder is empty) — the no-truncation arm holds.
        let (at, empty) = maybe_truncate_message_for_input(&"a".repeat(10_000), 1);
        assert_eq!(at.len(), 10_000);
        assert!(empty.is_empty());
        let (over, body) = maybe_truncate_message_for_input(&"a".repeat(10_001), 1);
        assert_eq!(body.len(), 9_001);
        assert!(over.len() == 1034 && over.contains("[...Truncated text #1 +0 lines...]aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(over.starts_with(&"a".repeat(500)));
        let expected_tail = "a".repeat(500);
        assert!(over.ends_with(&format!(
            "[...Truncated text #1 +0 lines...]{expected_tail}"
        )));
        // ASCII is byte-identical to legacy; split the body check for exact ref text.
        assert!(over.contains("[...Truncated text #1 +0 lines...]"));

        // UTF-16 gate: 5000 emoji = 10000 units → verbatim; +1 unit → truncated.
        let emoji_at = "😀".repeat(5_000);
        let (verbatim, empty) = maybe_truncate_message_for_input(&emoji_at, 1);
        assert_eq!(verbatim, emoji_at);
        assert!(empty.is_empty());
        let emoji_over = format!("{emoji_at}😀");
        let (_, body) = maybe_truncate_message_for_input(&emoji_over, 1);
        assert_eq!(js_utf16_length(&body), 10_002 - 1_000);
    }

    #[test]
    fn maybe_truncate_straddled_pair_matches_legacy_placement() {
        // Probe `paste-oracle-2.ts`: `'a'×499 + '😀'×6 + 'b'×9501` is 10012
        // UTF-16 units, cuts at 500. Legacy's start preview ends with a lone
        // high surrogate (`\ud83d`), the placeholder starts with the matching
        // low surrogate (`\ude00`). Rust cannot hold a lone surrogate, so the
        // port emits U+FFFD at exactly those two positions — and nowhere else.
        let input = format!("{}{}{}", "a".repeat(499), "😀".repeat(6), "b".repeat(9_501));
        assert_eq!(js_utf16_length(&input), 10_012);
        let (truncated, body) = maybe_truncate_message_for_input(&input, 7);
        // truncatedText: 500-unit head (a×499 + U+FFFD) + 34-unit ref + 500 b's.
        let expected_head = format!("{}\u{fffd}", "a".repeat(499));
        assert!(
            truncated.starts_with(&expected_head),
            "head = a×499 + replacement"
        );
        assert!(truncated.contains("[...Truncated text #7 +0 lines...]"));
        assert_eq!(js_utf16_length(&truncated), 1_034);
        // placeholderContent: U+FFFD + 😀×5 + b×9001 = 9012 units (the middle
        // ends 500 units before the input does, so it holds 9001 of the 9501 b's).
        assert!(
            body.starts_with("\u{fffd}😀😀😀😀😀"),
            "body starts with one replacement"
        );
        assert_eq!(js_utf16_length(&body), 9_012);
        assert!(body.ends_with(&"b".repeat(9_001)));
        // The truncated body carries no line breaks, so the legacy +0 lines ref.
        assert_eq!(pasted_line_count(&body), 0);
    }

    #[test]
    fn maybe_truncate_input_allocates_max_plus_one() {
        // `maybeTruncateInput` (`inputPaste.ts:61-92`): max(existing)+1, else 1;
        // probe `paste-oracle.ts` prints empty → 1, {1,2} → 3, {5} → 6,
        // {2,10} → 11, and a short input returns the store verbatim.
        let long = "a".repeat(10_001);
        let store_snapshot = |pasted: &PastedContents, label: &str, want: u64| {
            let (new_input, new_contents) = maybe_truncate_input(&long, pasted);
            assert!(
                new_input.contains(&format!("[...Truncated text #{want} +0 lines...]")),
                "{label}"
            );
            assert_eq!(new_contents.len(), pasted.len() + 1, "{label}");
            assert_eq!(
                new_contents[&want.to_string()]["content"]
                    .as_str()
                    .unwrap()
                    .len(),
                9_001,
                "{label}"
            );
        };
        store_snapshot(&PastedContents::new(), "empty store", 1);
        let mut store = PastedContents::new();
        store.insert(
            "1".to_string(),
            json!({"id": 1, "type": "text", "content": "a"}),
        );
        store.insert(
            "2".to_string(),
            json!({"id": 2, "type": "text", "content": "b"}),
        );
        store_snapshot(&store, "store {1,2}", 3);
        let mut sparse = PastedContents::new();
        sparse.insert(
            "5".to_string(),
            json!({"id": 5, "type": "text", "content": "a"}),
        );
        store_snapshot(&sparse, "store {5} sparse", 6);
        let mut gappy = PastedContents::new();
        gappy.insert(
            "2".to_string(),
            json!({"id": 2, "type": "text", "content": "a"}),
        );
        gappy.insert(
            "10".to_string(),
            json!({"id": 10, "type": "text", "content": "b"}),
        );
        store_snapshot(&gappy, "store {2,10} non-contiguous", 11);

        // Short input keeps the store verbatim (clone, not rebuild).
        let mut kept = PastedContents::new();
        kept.insert(
            "3".to_string(),
            json!({"id": 3, "type": "text", "content": "a"}),
        );
        let (input, contents) = maybe_truncate_input("short", &kept);
        assert_eq!(input, "short");
        assert_eq!(contents, kept);
    }

    #[test]
    fn history_hashes_resolve_only_inside_the_owned_paste_cache() {
        let directory = scratch_dir();
        std::fs::create_dir(directory.path().join("paste-cache")).unwrap();
        std::fs::write(
            directory.path().join("paste-cache/0123456789abcdef.txt"),
            "restored",
        )
        .unwrap();
        let mut pasted = json!({
            "1":{"id":1,"type":"text","contentHash":"0123456789abcdef"},
            "2":{"id":2,"type":"text","contentHash":"../../secret"},
            "3":{"id":3,"type":"text","content":"inline"},
            "4":{"id":4,"type":"text","contentHash":"ffffffffffffffff"},
        })
        .as_object()
        .unwrap()
        .clone();
        hydrate_history_pastes(&mut pasted, directory.path());
        assert_eq!(pasted.len(), 2);
        assert_eq!(
            expand_pasted_text("[Pasted text #1] [Pasted text #3]", &pasted),
            "restored inline"
        );
    }

    // -----------------------------------------------------------------------
    // Temp file: location, name, and the create-failure message
    // -----------------------------------------------------------------------

    #[test]
    fn prompt_temp_path_is_legacy_generate_temp_file_path_with_its_defaults() {
        // `generateTempFilePath(prefix = 'claude-prompt', extension = '.md')`
        // (`src/utils/tempfile.ts:19-31`) → `join(tmpdir(), prefix-uuid.ext)`.
        // The name is not cosmetic: the path is handed to the user's editor, so
        // syntax highlighting / filetype detection key off the `.md`, and
        // `src/bootstrap/state.ts:1573` matches the literal `claude-prompt-`.
        let root = Path::new("/fixture/tmp");
        let first = prompt_temp_path(root);
        let second = prompt_temp_path(root);
        assert_eq!(first.parent(), Some(root));
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        let uuid = name
            .strip_prefix("claude-prompt-")
            .and_then(|rest| rest.strip_suffix(".md"))
            .unwrap_or_else(|| panic!("not legacy's name: {name}"));
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid.matches('-').count(), 4);
        assert_eq!(&uuid[14..15], "4", "v4 UUID: {uuid}");
        assert!(uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
        // `randomUUID()` per call: two prompts must not collide on one file.
        assert_ne!(first, second);
    }

    #[test]
    fn a_temp_create_failure_reports_legacys_exact_caller_visible_message() {
        // Legacy has NO try/catch around the write
        // (`src/utils/promptEditor.ts:141-188` — only a `finally` that unlinks),
        // so the throw reaches `PromptInput.tsx:1338-1347`, which renders
        // `External editor failed: ${errorMessage(err)}`; `errorMessage`
        // (`src/utils/errors.ts:119-121`) is `e.message`. This exact string was
        // measured by running the REAL `generateTempFilePath` plus the flush
        // branch of `writeFileSync_DEPRECATED` under bun 1.4 with `TEMP`
        // pointing at a nonexistent directory:
        //   External editor failed: ENOENT: no such file or directory, open '<path>'
        // The `<path>` below is a nonexistent directory under the checkout, so
        // the expectations do not depend on `%TEMP%` being writable.
        // `CARGO_MANIFEST_DIR` is cheaper and more deterministic than a tempdir
        // here: the directory must NOT exist, and this form succeeds even on a
        // host where `%TEMP%` itself is unwritable.
        let missing = crate::test_support::root().join("r83-prompt-editor-absent-directory");
        assert!(!missing.exists(), "premise: the root must not exist");
        let mut terminal = RecordingTerminal::default();
        let result = edit_prompt_in(
            Some(&Editor::new("true".into())),
            "keep me",
            &PastedContents::new(),
            &mut terminal,
            missing.clone(),
        )
        .unwrap();
        assert_eq!(result.content, None);
        let error = result.error.expect("a create failure must be reported");
        let prefix = "External editor failed: ENOENT: no such file or directory, open '";
        assert!(error.starts_with(prefix), "{error}");
        assert!(error.ends_with('\''), "{error}");
        let path = error[prefix.len()..error.len() - 1].to_string();
        assert_eq!(Path::new(&path).parent(), Some(missing.as_path()));
        assert!(
            Path::new(&path)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("claude-prompt-")
        );
        // The terminal was never handed over: legacy throws before
        // `editFileInEditor`, which is the only thing that touches Ink.
        assert!(terminal.effects.is_empty(), "{:?}", terminal.effects);
    }

    #[test]
    fn temp_dir_precedence_is_os_tmpdir_not_std_env_temp_dir() {
        // Every row was measured in-process with `node -e` / `bun -e` on this
        // box (Windows 11, Node 24.19.0, Bun 1.4.0). The right-hand column is
        // what `std::env::temp_dir()` returns for the same environment, measured
        // with a compiled Rust probe — the two disagree, which is why the port
        // cannot delegate to `std::env::temp_dir()`.
        //
        // `(name, value)` pairs; `None` means unset. An EMPTY value is a
        // distinct input, because JS `process.env.X` is falsy for `""`.
        type Case = (
            &'static str,
            &'static [(&'static str, &'static str)],
            &'static str,
        );
        let windows: &[Case] = &[
            ("TEMP only", &[("TEMP", "/A")], "/A"),
            ("TMP only", &[("TMP", "/B")], "/B"),
            // The divergence that matters: Rust prefers TMP, Node prefers TEMP.
            (
                "TEMP and TMP disagree",
                &[("TEMP", "/A"), ("TMP", "/B")],
                "/A",
            ),
            (
                "empty TEMP falls through",
                &[("TEMP", ""), ("TMP", "/B")],
                "/B",
            ),
            // `TMPDIR` is a POSIX variable; libuv's Windows path ignores it.
            (
                "TMPDIR ignored on Windows",
                &[("TMPDIR", "/D")],
                "C:\\Windows\\temp",
            ),
            ("neither set", &[], "C:\\Windows\\temp"),
            (
                "USERPROFILE alone does not matter",
                &[("USERPROFILE", "/users/x")],
                "C:\\Windows\\temp",
            ),
        ];
        for (label, pairs, expected) in windows {
            let resolved = select_temp_dir(
                |name| {
                    pairs
                        .iter()
                        .find(|(key, _)| *key == name)
                        .map(|(_, value)| std::ffi::OsString::from(value))
                },
                true,
            );
            assert_eq!(resolved, PathBuf::from(expected), "{label}");
        }

        // POSIX: libuv reads TMPDIR, TMP, TEMP, TEMPDIR, then /tmp.
        let posix: &[Case] = &[
            (
                "TMPDIR first",
                &[("TMPDIR", "/d"), ("TMP", "/b"), ("TEMP", "/a")],
                "/d",
            ),
            ("TMP before TEMP", &[("TMP", "/b"), ("TEMP", "/a")], "/b"),
            ("TEMPDIR last", &[("TEMPDIR", "/e")], "/e"),
            (
                "empty TMPDIR falls through",
                &[("TMPDIR", ""), ("TMP", "/b")],
                "/b",
            ),
            ("nothing set", &[], "/tmp"),
        ];
        for (label, pairs, expected) in posix {
            let resolved = select_temp_dir(
                |name| {
                    pairs
                        .iter()
                        .find(|(key, _)| *key == name)
                        .map(|(_, value)| std::ffi::OsString::from(value))
                },
                false,
            );
            assert_eq!(resolved, PathBuf::from(expected), "{label}");
        }
    }

    #[test]
    fn the_live_temp_root_is_absolute_and_separator_clean() {
        // Shape pin for the real environment (the matrix above pins the rule).
        // `path.join` in legacy collapses a trailing separator, and
        // `prompt_temp_path` must not produce a doubled one either.
        let directory = legacy_temp_dir();
        assert!(directory.is_absolute(), "{directory:?}");
        let text = directory.to_string_lossy();
        assert!(!text.ends_with('/') && !text.ends_with('\\'), "{text}");
        let joined = prompt_temp_path(&directory);
        let name = joined.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("claude-prompt-") && name.ends_with(".md"),
            "{name}"
        );
        assert_eq!(joined.parent(), Some(directory.as_path()));
    }

    #[test]
    fn the_production_wrapper_writes_into_the_live_temp_root_and_cleans_up() {
        // The matrix above pins the RULE and `edit_prompt_in` pins the mechanics;
        // this closes the remaining gap — that `edit_prompt` (the function the
        // TUI actually calls) wires the two together, i.e. the file really lands
        // in `legacy_temp_dir()` and not somewhere else. The editor is the
        // hermetic fixture, and the audit file records the path it was handed.
        let scratch = scratch_dir();
        let audit = scratch.path().join("live-root.json");
        let mut terminal = RecordingTerminal::default();
        let result = edit_prompt(
            Some(&fixture_editor("edit", &audit)),
            "live",
            &PastedContents::new(),
            &mut terminal,
        )
        .unwrap();
        // Either the round trip succeeded (the root is writable for this
        // process) or it reported legacy's refusal — both are correct
        // behaviours, and which one depends on the host, not on the code.
        // Each arm cross-checks the environment, so the test cannot silently
        // pass in the wrong branch: a "success" out of a missing root is a red,
        // and so is a "failure" out of a root that exists.
        let root = legacy_temp_dir();
        let root_exists = std::fs::metadata(&root).is_ok();
        match (result.content.as_deref(), result.error.as_deref()) {
            (Some(content), None) => {
                assert!(root_exists, "succeeded with a missing root {root:?}");
                assert_eq!(content, "edited: live");
                let audited: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&audit).unwrap()).unwrap();
                let path = Path::new(audited["path"].as_str().unwrap());
                assert_eq!(path.parent(), Some(root.as_path()));
                // The generated file is removed by `TempPath`'s drop.
                assert!(!path.exists());
            }
            (None, Some(error)) => {
                assert!(!root_exists, "refused although {root:?} exists: {error}");
                // Nothing was handed to the editor, so there is no audit file,
                // and the message is the caller-visible one.
                assert!(!audit.exists(), "{error}");
                assert!(error.starts_with("External editor failed: "), "{error}");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[test]
    fn a_create_failure_message_is_node_shaped_for_every_reachable_errno() {
        // Node spells errno errors `CODE: strerror, open '<path>'`. These are the
        // exact phrases `node -e` printed on this box while failing real writes:
        // ENOENT (missing parent), EPERM (read-only target), EISDIR (a directory
        // as the target), EACCES (`util.getSystemErrorMessage(-4092)`).
        let path = Path::new("C:/some/dir/claude-prompt-x.md");
        for (kind, raw, expected) in [
            (
                io::ErrorKind::NotFound,
                None,
                "ENOENT: no such file or directory, open 'C:/some/dir/claude-prompt-x.md'",
            ),
            (
                io::ErrorKind::PermissionDenied,
                None,
                "EACCES: permission denied, open 'C:/some/dir/claude-prompt-x.md'",
            ),
            (
                io::ErrorKind::AlreadyExists,
                None,
                "EEXIST: file already exists, open 'C:/some/dir/claude-prompt-x.md'",
            ),
            (
                io::ErrorKind::InvalidInput,
                None,
                "EINVAL: invalid argument, open 'C:/some/dir/claude-prompt-x.md'",
            ),
            // Windows codes that arrive as `Other` (ERROR_ACCESS_DENIED 5,
            // ERROR_SHARING_VIOLATION 32, ERROR_DISK_FULL 112, ERROR_BAD_PATHNAME 123,
            // ERROR_DIR_NOT_EMPTY 145, ERROR_FILENAME_EXCED_RANGE 206).
            (
                io::ErrorKind::Other,
                Some(5),
                "EACCES: permission denied, open 'C:/some/dir/claude-prompt-x.md'",
            ),
            (
                io::ErrorKind::Other,
                Some(32),
                "EBUSY: resource busy or locked, open 'C:/some/dir/claude-prompt-x.md'",
            ),
            (
                io::ErrorKind::Other,
                Some(112),
                "ENOSPC: no space left on device, open 'C:/some/dir/claude-prompt-x.md'",
            ),
            (
                io::ErrorKind::Other,
                Some(123),
                "EINVAL: invalid argument, open 'C:/some/dir/claude-prompt-x.md'",
            ),
            (
                io::ErrorKind::Other,
                Some(145),
                "ENOTEMPTY: directory not empty, open 'C:/some/dir/claude-prompt-x.md'",
            ),
            (
                io::ErrorKind::Other,
                Some(206),
                "ENAMETOOLONG: name too long, open 'C:/some/dir/claude-prompt-x.md'",
            ),
        ] {
            // Build from the Windows code when one is under test; otherwise use
            // the `ErrorKind` so the platform mapping is exercised directly.
            let error = match raw {
                Some(code) => io::Error::from_raw_os_error(code),
                None => io::Error::new(kind, "fixture"),
            };
            assert_eq!(node_open_error(&error, path), expected);
        }
    }

    // -----------------------------------------------------------------------
    // r99 lane TTYPARITY — paste expansion vs the legacy helpers
    // -----------------------------------------------------------------------

    /// The whole-path comparison against legacy's OWN paste helpers. The golden
    /// (`tests/golden/tty_paste_oracle.json`) is written by
    /// `tests/tty_prompt_editor_probe.ts`, which imports the real
    /// `expandPastedTextRefs` / `getPastedTextRefNumLines` / `formatPastedTextRef`
    /// (`src/history.ts:47-97`) — the functions legacy's editor
    /// (`src/utils/promptEditor.ts:107-140`) and submit path
    /// (`handlePromptSubmit.ts:216`) call — under bun. The corpus is
    /// `tests/fixtures/tty_paste_corpus.json`, read by BOTH sides so they cannot
    /// drift.
    ///
    /// This exercises what a differential port must reproduce: the reverse-order
    /// splice rule (text inserted for one paste is never re-scanned),
    /// CR/CRLF/LF line counting with the "line breaks, not lines" convention, and
    /// the zero-id and missing-paste fallbacks.
    #[test]
    fn paste_expansion_and_refs_match_the_legacy_helpers() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let corpus: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("fixtures/tty_paste_corpus.json"))
                .expect("the paste corpus fixture must be present"),
        )
        .expect("the paste corpus fixture must be valid JSON");
        let golden: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("golden/tty_paste_oracle.json"))
                .expect("the paste oracle must be present"),
        )
        .expect("the paste oracle must be valid JSON");

        let mut mismatches: Vec<String> = Vec::new();
        for (name, case) in corpus.as_object().expect("corpus is an object") {
            let input = case["input"].as_str().expect("input is a string");
            let mut pasted = PastedContents::new();
            for (id, value) in case["pasted"].as_object().expect("pasted is an object") {
                pasted.insert(
                    id.clone(),
                    serde_json::json!({ "type": "text", "content": value["content"] }),
                );
            }
            let expected = &golden[name];

            let actual_expanded = expand_pasted_text(input, &pasted);
            let expected_expanded = expected["expanded"].as_str().expect("expanded string");
            if actual_expanded != expected_expanded {
                mismatches.push(format!(
                    "{name}: expanded\n  port:   {actual_expanded:?}\n  golden: {expected_expanded:?}"
                ));
            }

            for (id, value) in case["pasted"].as_object().expect("pasted is an object") {
                let content = value["content"].as_str().expect("content is a string");
                let actual_lines = pasted_line_count(content);
                let actual_ref = pasted_reference(id.parse().expect("numeric id"), content);
                let expected_lines =
                    expected["refs"][id]["lines"].as_u64().expect("lines") as usize;
                let expected_ref = expected["refs"][id]["ref"].as_str().expect("ref");
                if actual_lines != expected_lines {
                    mismatches.push(format!(
                        "{name}: paste #{id} lines: port {actual_lines} != golden {expected_lines}"
                    ));
                }
                if actual_ref != expected_ref {
                    mismatches.push(format!(
                        "{name}: paste #{id} ref: port {actual_ref:?} != golden {expected_ref:?}"
                    ));
                }
            }
        }
        assert!(
            mismatches.is_empty(),
            "{} paste comparison(s) diverged:\n\n{}",
            mismatches.len(),
            mismatches.join("\n\n")
        );
    }

    // -----------------------------------------------------------------------
    // r43 lane T2 — wrap and caret boundaries on the paste, image, IME and
    // Ctrl-E paths. Every row here is produced by the shared wrapper in
    // `tty::wrap` (through `tty::cursor::MeasuredText`), so a break pinned
    // below is the same break the transcript's `markdown::wrap_styled` makes.
    // -----------------------------------------------------------------------

    #[test]
    fn reference_spans_address_chips_in_chars_not_bytes() {
        // A chip is ASCII, but the text around it need not be, and the caret
        // is a char offset. `é` is one char and two UTF-8 bytes, so a byte
        // span would start the first chip one column early.
        let text = "é [Pasted text #2 +3 lines] [Image #4] [...Truncated text #5 +0 lines...]";
        let spans = reference_spans(text);
        assert_eq!(spans.len(), 3);
        let characters: Vec<char> = text.chars().collect();
        let slice =
            |span: &ReferenceSpan| -> String { characters[span.start..span.end].iter().collect() };
        assert_eq!(slice(&spans[0]), "[Pasted text #2 +3 lines]");
        assert_eq!(slice(&spans[1]), "[Image #4]");
        assert_eq!(slice(&spans[2]), "[...Truncated text #5 +0 lines...]");
        assert_eq!(spans[0].start, 2);
        assert_eq!(
            spans.iter().map(|span| span.id).collect::<Vec<_>>(),
            [2, 4, 5]
        );
        assert_eq!(referenced_ids(text), ["2", "4", "5"]);
        // `referenced_ids` keeps legacy's "id 0 is not a reference" rule; the
        // span view still reports where the chip is, which is what a caret
        // boundary needs.
        assert_eq!(reference_spans("[Pasted text #0]")[0].id, 0);
        assert!(referenced_ids("[Pasted text #0]").is_empty());
    }

    #[test]
    fn an_expanded_paste_wraps_and_parks_the_caret_at_the_end() {
        // `expandPastedTextRefs` splices the payload's real newlines, so the
        // reference becomes the rows the user sees. With a narrow body the
        // pasted prose wraps inside its own line, and Up/Down cross those
        // wrapped rows with the desired column kept.
        let mut pasted = PastedContents::new();
        pasted.insert(
            "1".into(),
            json!({"id": 1, "type": "text", "content": "one\ntwo\nthree"}),
        );
        let expanded = expand_pasted_text("before [Pasted text #1] after", &pasted);
        assert_eq!(expanded, "before one\ntwo\nthree after");

        let mut input = crate::tty::MultiLineInput::from_text(&expanded);
        input.set_columns(8);
        let layout = input.visual_layout(17); // 17 - 9 prompt columns = 8
        let rows: Vec<&str> = layout.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(rows, ["before ", "one", "two", "three ", "after"]);
        assert_eq!((layout.caret_row, layout.caret_column), (4, 5));

        assert!(input.move_up());
        let layout = input.visual_layout(17);
        assert_eq!((layout.caret_row, layout.caret_column), (3, 5));
        assert!(input.move_up());
        let layout = input.visual_layout(17);
        assert_eq!((layout.caret_row, layout.caret_column), (2, 3));
    }

    #[test]
    fn an_image_reference_is_ascii_cells_and_can_still_split_on_its_space() {
        // The chip is ASCII, so its cells are its chars. It is NOT atomic:
        // word wrap splits it at the space after `[Image`, exactly as legacy's
        // `wrapAnsi` does, and the caret after the chip then lives on the
        // second row at the chip's remaining width.
        let mut input = crate::tty::MultiLineInput::from_text("see [Image #12] now");
        input.set_columns(11);
        let layout = input.visual_layout(21); // 21 - 10 = 11
        let rows: Vec<&str> = layout.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(rows, ["see [Image ", "#12] now"]);
        assert_eq!((layout.caret_row, layout.caret_column), (1, 8));

        // A caret placed right after the chip: 4 chars of `see ` + the 11-char
        // chip = char 15, which is four cells into the second row.
        let measured =
            super::super::cursor::MeasuredText::without_normalization("see [Image #12] now", 11);
        assert_eq!(measured.position(15), (1, 4));
        assert_eq!(measured.line_width(0), 11);

        // Wide enough for the whole chip: one row, caret column 15.
        let measured =
            super::super::cursor::MeasuredText::without_normalization("see [Image #12]", 20);
        assert_eq!(measured.line_count(), 1);
        assert_eq!(measured.position(15), (0, 15));
    }

    #[test]
    fn a_composed_wide_run_wraps_by_cells_because_ime_has_no_event() {
        // crossterm 0.29 has no IME event variant: a composed run arrives as
        // `Char` events, so the buffer only ever sees the finished cluster.
        // The remaining boundary is measurement, and it is the shared cell
        // model (2 columns per CJK glyph).
        let mut input = crate::tty::MultiLineInput::from_text("日本語のテキスト");
        input.set_columns(4);
        let layout = input.visual_layout(14); // 14 - 10 = 4
        let rows: Vec<&str> = layout.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(rows, ["日本", "語の", "テキ", "スト"]);
        assert_eq!((layout.caret_row, layout.caret_column), (3, 4));
    }

    #[test]
    fn an_editor_result_with_crlf_keeps_legacys_trailing_cr_and_its_rows() {
        // Ctrl-E round trip on Windows: a file saved by a CRLF editor reaches
        // `set_text` verbatim. Legacy strips only the LF of a final CRLF
        // (`slice(0,-1)`), and this port shares that bug. The shared wrapper
        // then treats the CR as a row break, so the CR itself is never a cell:
        // it costs one extra blank row and the caret sits on it.
        let pasted = PastedContents::new();
        assert_eq!(finish_content("one\ntwo\r\n".into(), &pasted), "one\ntwo\r");

        let mut input = crate::tty::MultiLineInput::from_text("one\ntwo\r");
        input.set_columns(20);
        let layout = input.visual_layout(29); // 29 - 9 = 20
        let rows: Vec<&str> = layout.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(rows, ["one", "two", ""]);
        assert_eq!((layout.caret_row, layout.caret_column), (2, 0));
        assert!(layout.rows.iter().all(|row| !row.text.contains('\r')));

        // A plain LF result has no blank row: the strip removes the only
        // newline, which is the common editor behaviour.
        assert_eq!(finish_content("one\ntwo\n".into(), &pasted), "one\ntwo");
        let input = crate::tty::MultiLineInput::from_text("one\ntwo");
        let layout = input.visual_layout(29);
        assert_eq!(layout.rows.len(), 2);
        assert_eq!((layout.caret_row, layout.caret_column), (1, 3));
    }
}
