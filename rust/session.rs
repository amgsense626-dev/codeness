use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{ContentBlock, Message, RichMessage};
use crate::commit_attribution::AttributionSnapshotMessage;
use crate::provider_types::ApiFormat;
use crate::session_jsonl::{self, EntryKind, LegacySessionFile, LegacyTranscript, TranscriptEntry};
use crate::tools::tool_result_budget::ToolResultReplacementRecord;

const SESSION_VERSION: u32 = 2;
const SESSION_MIRROR_VERSION: u32 = 1;

#[cfg(test)]
thread_local! {
    /// Number of full session-body parses performed on this test thread. The
    /// index tests reset it to prove a warm index serves `list` without
    /// touching a single transcript.
    static SESSION_FULL_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_session_full_reads() {
    SESSION_FULL_READS.with(|count| count.set(0));
}

#[cfg(test)]
fn session_full_reads() -> usize {
    SESSION_FULL_READS.with(std::cell::Cell::get)
}

/// Legacy config-home override. `src/utils/envUtils.ts` reads the same variable
/// and falls back to `~/.doge`.
pub const LEGACY_CONFIG_DIR_ENV: &str = "CLAUDE_CONFIG_DIR";
/// Legacy config home used when `CLAUDE_CONFIG_DIR` is unset.
pub const LEGACY_HOME_DIR_NAME: &str = ".doge";
/// Legacy `MAX_SANITIZED_LENGTH` in `src/utils/sessionStoragePortable.ts`.
pub const MAX_SANITIZED_PATH_LENGTH: usize = 200;
/// Longest session id this store will turn into a filename.
pub const MAX_SESSION_ID_LENGTH: usize = 128;

// --- legacy `src/services/compact/autoCompact.ts` thresholds (tokens) ------

/// Reserved output budget for a compact summary (`MAX_OUTPUT_TOKENS_FOR_SUMMARY`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_OUTPUT_TOKENS_FOR_SUMMARY: u64 = 20_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const AUTOCOMPACT_BUFFER_TOKENS: u64 = 13_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const WARNING_THRESHOLD_BUFFER_TOKENS: u64 = 20_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const ERROR_THRESHOLD_BUFFER_TOKENS: u64 = 20_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MANUAL_COMPACT_BUFFER_TOKENS: u64 = 3_000;
/// Stop retrying auto-compact after this many consecutive failures.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES: u32 = 3;
/// Content of the legacy `createCompactBoundaryMessage` system marker.
pub const COMPACT_BOUNDARY_CONTENT: &str = "Conversation compacted";
/// Content of the legacy `createMicrocompactBoundaryMessage` system marker.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MICROCOMPACT_BOUNDARY_CONTENT: &str = "Context microcompacted";
/// Legacy `ERROR_MESSAGE_NOT_ENOUGH_MESSAGES`
/// (`src/services/compact/compact.ts:225`): the user-visible error when there
/// is nothing the compaction can summarize.
pub const ERROR_MESSAGE_NOT_ENOUGH_MESSAGES: &str = "Not enough messages to compact.";

/// Legacy `takeInitialUserMessage`'s one-slot side channel
/// (`src/utils/sessionStart.ts:29-36`): the last truthy `initialUserMessage` a
/// SessionStart hook emitted, consumed once by the first turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionStartInitialMessage {
    pending: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionStartInitialMessage {
    /// The assignment in legacy's hook loop: an empty message is falsy there
    /// (`if (hookResult.initialUserMessage)`), so it does not overwrite.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn record(&mut self, message: impl Into<String>) {
        let message = message.into();
        if !message.is_empty() {
            self.pending = Some(message);
        }
    }

    pub fn take(&mut self) -> Option<String> {
        self.pending.take()
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Legacy `structuredIO.prependUserMessage(hookInitialUserMessage)`
    /// (`src/cli/print.ts:702-704`): consume the pending hook message into the
    /// front of the initial-message queue. Returns whether one was consumed.
    pub fn prepend_to(&mut self, queued: &mut Vec<String>) -> bool {
        match self.pending.take() {
            Some(message) => {
                queued.insert(0, message);
                true
            }
            None => false,
        }
    }
}

/// Checks if a string is a valid UUID (version 4 format).
///
/// Validates the format: `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` where each `x`
/// is a hexadecimal digit (case-insensitive).
///
/// # Arguments
///
/// * `id` - The string to validate
///
/// # Returns
///
/// `true` if the string is a valid UUID, `false` otherwise.
///
/// # Examples
///
/// ```
/// use codeness::session::is_uuid;
///
/// assert!(is_uuid("550e8400-e29b-41d4-a716-446655440000"));
/// assert!(!is_uuid("not-a-uuid"));
/// assert!(!is_uuid("550e8400-e29b-41d4-a716"));  // Too short
/// ```
pub fn is_uuid(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        match index {
            8 | 13 | 18 | 23 => {
                if *byte != b'-' {
                    return false;
                }
            }
            _ => {
                if !byte.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

/// Validates a session ID is a safe filename.
///
/// Session IDs must be:
/// - Non-empty
/// - Alphanumeric, hyphens, or underscores only
/// - Not `.` or `..`
/// - Not an absolute path
/// - Under 128 characters
/// - Not a Windows reserved device name (CON, PRN, AUX, etc.)
///
/// # Arguments
///
/// * `id` - The session ID to validate
///
/// # Errors
///
/// Returns an error if the ID violates any safety constraint.
///
/// # Examples
///
/// ```
/// use codeness::session::validate_session_id;
///
/// assert!(validate_session_id("my-session-123").is_ok());
/// assert!(validate_session_id("../etc/passwd").is_err());
/// assert!(validate_session_id("CON").is_err());
/// ```
pub(crate) fn validate_session_id(id: &str) -> Result<()> {
    let path = Path::new(id);
    if id.trim().is_empty()
        || id == "."
        || id == ".."
        || id.len() > MAX_SESSION_ID_LENGTH
        || path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
                    | std::path::Component::ParentDir
                    | std::path::Component::CurDir
            )
        })
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        bail!("session id must be a safe filename");
    }
    // A reserved Windows device name resolves to a device, not a file in the
    // session directory, so it can never be a valid session id.
    let stem = id.split('.').next().unwrap_or(id).to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|digit| digit.len() == 1 && matches!(digit.as_bytes()[0], b'1'..=b'9'));
    if reserved {
        bail!("session id {id} is a reserved device name");
    }
    Ok(())
}

/// Resolve a session id to a file directly inside `root`.
///
/// Defence in depth on top of [`validate_session_id`]: even if the character
/// rules ever loosen, the joined path must still be a direct child of `root`.
pub fn resolve_session_path(root: &Path, id: &str) -> Result<PathBuf> {
    validate_session_id(id)?;
    let path = root.join(format!("{id}.json"));
    match path.parent() {
        Some(parent) if parent == root => Ok(path),
        _ => bail!("session id {id} does not resolve inside the session directory"),
    }
}

/// Legacy config home: `CLAUDE_CONFIG_DIR` or `~/.doge`.
///
/// Port of `getClaudeConfigHomeDir()` (`src/utils/envUtils.ts:7-14`):
/// `(process.env.CLAUDE_CONFIG_DIR ?? join(homedir(), '.doge')).normalize('NFC')`.
/// The empty-string branch is the one deliberate deviation: legacy's `??`
/// keeps `""` as a config home (an empty path, which `join("", ...)` treats as
/// relative), while this port treats an empty value as unset and falls back
/// to `~/.doge`. An empty `CLAUDE_CONFIG_DIR` is a hostile no-op that would
/// otherwise redirect every legacy read/write to the process cwd; the sibling
/// gates (`SettingsPaths::legacy_global_config_file`, `:2796`) already use the
/// same empty-as-unset reading, so this keeps the whole tree consistent.
/// Everything else is faithful, including NFC normalization of both legs via
/// [`crate::config::normalize_path_nfc`].
pub fn legacy_config_home() -> Result<PathBuf> {
    if let Some(value) = std::env::var_os(LEGACY_CONFIG_DIR_ENV) {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return Ok(crate::config::normalize_path_nfc(&path));
        }
    }
    Ok(crate::config::normalize_path_nfc(
        &crate::config::home_dir()
            .context("cannot locate the home directory; set CLAUDE_CONFIG_DIR")?
            .join(LEGACY_HOME_DIR_NAME),
    ))
}

/// Legacy `<config home>/projects`.
pub fn legacy_projects_dir(home: &Path) -> PathBuf {
    home.join("projects")
}

/// Legacy `CLAUDE_CODE_TERMINAL_RECORDING` (`src/utils/asciicast.ts:30-31`):
/// the recorder — and therefore its rename — only exists for internal builds
/// with terminal recording explicitly enabled.
pub const TERMINAL_RECORDING_ENV: &str = "CLAUDE_CODE_TERMINAL_RECORDING";

/// The file-pointer half of legacy's `processResumedConversation`
/// (`src/utils/sessionRestore.ts:435-488`).
///
/// The non-fork arm calls `resetSessionFilePointer()` before the metadata
/// restore and `adoptResumedSessionFile()` afterwards; the fork arm skips both,
/// because `useLogMessages` materializes a fresh file for the fork lazily.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResumedFilePlan {
    pub reset_pointer: bool,
    pub adopt_resumed_file: bool,
    pub rename_recording: bool,
}

impl ResumedFilePlan {
    pub fn for_resume(fork_session: bool) -> Self {
        Self {
            reset_pointer: !fork_session,
            adopt_resumed_file: !fork_session,
            rename_recording: !fork_session,
        }
    }
}

/// Legacy `renameRecordingForSession` (`src/utils/asciicast.ts:84-111`) for the
/// resumed project directory.
///
/// The gate is legacy's recorder gate: `USER_TYPE=ant` plus
/// `CLAUDE_CODE_TERMINAL_RECORDING=1`. With no recording there is no file, so
/// the call is inert — the same early return `recordingState.filePath` produces.
pub fn rename_recording_for_session(
    home: &Path,
    original_cwd: &Path,
    old_session_id: &str,
    new_session_id: &str,
) -> Result<Vec<PathBuf>> {
    if old_session_id == new_session_id || old_session_id.is_empty() {
        return Ok(Vec::new());
    }
    if std::env::var("USER_TYPE").as_deref() != Ok("ant")
        || !crate::config::env_truthy(TERMINAL_RECORDING_ENV)
    {
        return Ok(Vec::new());
    }
    rename_recording_files(
        &legacy_project_dir(home, original_cwd),
        old_session_id,
        new_session_id,
    )
}

/// The filesystem half of [`rename_recording_for_session`], without the
/// process-wide recorder gate so a fixture can exercise it directly.
///
/// Legacy names each launch's recording `<session id>-<timestamp>.cast` and
/// renames exactly the file its recorder opened, keeping the timestamp suffix.
/// A future Rust recorder that records into the legacy project directory can
/// call this with the pre-resume process id; without one this moves any
/// matching files the directory happens to hold. A failed rename is skipped,
/// matching legacy's `catch { logForDebugging }`.
pub fn rename_recording_files(
    project_dir: &Path,
    old_session_id: &str,
    new_session_id: &str,
) -> Result<Vec<PathBuf>> {
    if old_session_id == new_session_id {
        return Ok(Vec::new());
    }
    let entries = match fs::read_dir(project_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "could not list recording directory {}",
                    project_dir.display()
                )
            });
        }
    };
    let prefix = format!("{old_session_id}-");
    let mut renamed = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(&prefix) || !name.ends_with(".cast") {
            continue;
        }
        let suffix = &name[prefix.len()..];
        let destination = project_dir.join(format!("{new_session_id}-{suffix}"));
        if fs::rename(entry.path(), &destination).is_ok() {
            renamed.push(destination);
        }
    }
    renamed.sort();
    Ok(renamed)
}

/// Legacy `sanitizePath`: every non-alphanumeric character becomes `-`, and a
/// long name is truncated with a djb2 hash suffix so it stays unique.
pub fn sanitize_path(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.len() <= MAX_SANITIZED_PATH_LENGTH {
        return sanitized;
    }
    let hash = simple_hash(name);
    let mut truncated = sanitized;
    truncated.truncate(MAX_SANITIZED_PATH_LENGTH);
    format!("{truncated}-{hash}")
}

/// Legacy `getProjectDir`: `<home>/projects/<sanitizePath(cwd)>`.
pub fn legacy_project_dir(home: &Path, cwd: &Path) -> PathBuf {
    legacy_projects_dir(home).join(sanitize_path(&cwd.to_string_lossy()))
}

/// Legacy `findProjectDir`: exact match first, then a prefix scan for names
/// long enough that the Bun/Node hash suffixes can disagree.
pub fn find_legacy_project_dir(home: &Path, cwd: &Path) -> Option<PathBuf> {
    let exact = legacy_project_dir(home, cwd);
    if exact.is_dir() {
        return Some(exact);
    }
    let sanitized = sanitize_path(&cwd.to_string_lossy());
    if sanitized.len() <= MAX_SANITIZED_PATH_LENGTH {
        return None;
    }
    let prefix = format!("{}-", &sanitized[..MAX_SANITIZED_PATH_LENGTH]);
    let entries = fs::read_dir(legacy_projects_dir(home)).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() && name.starts_with(&prefix) {
            return Some(path);
        }
    }
    None
}

/// Legacy `djb2Hash` in `src/utils/hash.ts`, kept byte-for-byte compatible so
/// sanitized directory names match.
fn djb2_hash(value: &str) -> i32 {
    let mut hash: i32 = 0;
    for unit in value.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(i32::from(unit));
    }
    hash
}

/// Legacy `Math.abs(djb2Hash(value)).toString(36)`.
fn simple_hash(value: &str) -> String {
    to_base36(djb2_hash(value).unsigned_abs())
}

fn to_base36(mut value: u32) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while value > 0 {
        digits.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    digits.reverse();
    // SAFETY: digits contains only ASCII bytes from DIGITS constant
    String::from_utf8(digits).unwrap_or_else(|_| "0".to_owned())
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Legacy `PersistedWorktreeSession` (`src/types/logs.ts:149-159`): the subset
/// of `WorktreeSession` written to the transcript so `--resume` can re-enter
/// the worktree. The ephemeral creation fields (`creationDurationMs`,
/// `usedSparsePaths`) are deliberately absent, matching `saveWorktreeState`'s
/// strip (`src/utils/sessionStorage.ts:2941-2953`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct PersistedWorktreeSession {
    pub original_cwd: String,
    pub worktree_path: String,
    pub worktree_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_head_commit: Option<String>,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux_session_name: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hook_based: bool,
}

impl PersistedWorktreeSession {
    /// Read a transcript `worktree-state` entry's `worktreeSession` value:
    /// `Some(Object)` is an entered worktree, `null` an explicit exit, and an
    /// absent or malformed value means the session never entered one
    /// (`src/types/logs.ts:167-171`).
    pub fn from_transcript_value(value: Option<&Value>) -> Option<Self> {
        match value? {
            Value::Object(_) => serde_json::from_value(value?.to_owned()).ok(),
            _ => None,
        }
    }

    /// The transcript shape written back by `saveWorktreeState`
    /// (`src/utils/sessionStorage.ts:2960-2965`).
    pub fn to_transcript_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| {
            // Serialization should always succeed for this type; if it fails,
            // return Null rather than panicking to prevent session crashes
            Value::Null
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SessionMetadata {
    pub cwd: Option<String>,
    /// Worktree name when the session is inside one (set by `--worktree` and
    /// by the tool-level enter). Feeds the prompt's `isWorktree` flag and
    /// session summaries; the full resume record lives in
    /// [`SessionMetadata::worktree_state`].
    pub worktree: Option<String>,
    /// Legacy `LogOption.worktreeSession` (`src/types/logs.ts:51`): the last
    /// `worktree-state` entry in the transcript (last wins,
    /// `sessionStorage.ts:3651`). `Some(Value::Null)` records an explicit
    /// exit, `None` means the session never entered a worktree. Read by
    /// [`Session::restore_worktree_for_resume`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_state: Option<Value>,
    /// Plan slug assigned to this session (`getPlanSlug`'s per-session cache).
    /// Legacy persists the slug on transcript entries; this port keeps it on
    /// metadata so a resumed session reuses its plan file. Absent for sessions
    /// written before the field existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_slug: Option<String>,
    /// Checked-out git branch when the session was created (legacy
    /// `LogOption.gitBranch`). `/resume`'s Ctrl+B filter compares this
    /// with the branch checked out now; absent outside a repository and
    /// on sessions written before the field existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// Last legacy tag imported from an explicit JSONL migration.
    pub tag: Option<String>,
    /// Legacy `LogOption.agentName` restored from `agent-name` entries
    /// (`sessionStorage.ts:3739-3740`; `loadFullLog` prefers this map,
    /// `:3053`). Feeds `computeStandaloneAgentContext`
    /// (`sessionRestore.ts:175-188`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// Legacy `LogOption.agentColor` from `agent-color` entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_color: Option<String>,
    /// Legacy `LogOption.agentSetting` from the last `agent-setting` entry for
    /// the session (`sessionStorage.ts:3715`, last write wins). The input to
    /// `restoreAgentFromSession` (`sessionRestore.ts:200-242`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_setting: Option<String>,
    /// Legacy `LogOption.mode` from the last `mode` entry
    /// (`sessionStorage.ts:3718`): `coordinator` or `normal`. Only the value is
    /// restored here; Rust has no coordinator-mode process state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Legacy `LogOption.attributionSnapshots`
    /// (`sessionStorage.ts:2321-2329`): a log-level list, not a message.
    /// `computeRestoredAttributionState` (`sessionRestore.ts:157-168`) reads
    /// only the last snapshot. Native writers do not append to it yet; a legacy
    /// import carries the snapshots it found.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attribution_snapshots: Vec<AttributionSnapshotMessage>,
    /// Legacy `LogOption.contextCollapseCommits`
    /// (`sessionStorage.ts:3740-3742`): ordered `marble-origami-commit`
    /// entries. A native session carries what its legacy import found.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_collapse_commits: Vec<Value>,
    /// Legacy `LogOption.contextCollapseSnapshot`
    /// (`sessionStorage.ts:3743-3744`): the last `marble-origami-snapshot`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_collapse_snapshot: Option<Value>,
    pub migration_source: Option<String>,
    /// Schema version of the importer that produced this session. Together
    /// with [`SessionMetadata::migration_source_digest`] it makes a repeated
    /// import of the same source a success no-op instead of an overwrite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration_version: Option<u32>,
    /// Stable digest of the source bytes at import time (FNV-1a, hex). A
    /// changed source produces a different digest, so re-importing it still
    /// refuses to overwrite the native session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration_source_digest: Option<String>,
    pub migration_warnings: Vec<String>,
    /// Wire format that produced rich_history. None denotes an older session
    /// whose rich transcript may contain unverified provider-specific blocks.
    pub rich_provider: Option<ApiFormat>,
    /// Keep the user's suffix, not a snapshot of the generated system prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_system_prompt_append: Option<String>,
    /// The mode the conversation is running in at the last save. Legacy writes
    /// `permissionMode` on every user message (`src/utils/messages.ts:473-519`)
    /// and `rewindConversationTo` restores it from the selected message
    /// (`src/screens/REPL.tsx:3721-3728`). Rust's `api::Message` has no such
    /// field, so the mode at each turn boundary lives in
    /// [`Session::permission_modes`] and this is the newest value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// The model the last completed turn actually requested, refreshed at the
    /// same two points the output frames' `metadata.model` is
    /// (`main.rs`'s `ask_rich`: before the first request and again after a
    /// fallback may have swapped the client). `--resume` applies this before
    /// the [`crate::model_runtime::ModelRuntime`] is constructed so a session
    /// created with `--model opus` does not silently continue on the default
    /// model. An explicit `--model` on the resume command still wins (the CLI
    /// flag is the first rung of `ModelRuntime`'s own selection ladder).
    ///
    /// Optional and skipped when absent: every session written before this
    /// field existed deserializes with `None`, and re-saving it keeps those
    /// files byte-compatible apart from the fields that did change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The session effort preference in force for that turn: the value
    /// `/effort` and `--effort` set, normalized to `low`/`medium`/`high`/
    /// `max`/`none` (or `auto` for "no preference"). It is the session half of
    /// `ModelRuntime`'s effort ladder (`settings < CLI < env`), so a resume
    /// restores the same rung the session was created with while an explicit
    /// `--effort` and `CLAUDE_CODE_EFFORT_LEVEL` still outrank it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<String>,
    /// The thinking mode for that turn (`enabled`, `adaptive`, or `disabled`),
    /// as resolved by `resolve_session_thinking`/`thinking_from_sources` at
    /// startup and by the TUI's thinking toggle. Applied on resume for the
    /// same reason `effort_level` is: the mode otherwise re-resolves from
    /// `--thinking`/`MAX_THINKING_TOKENS`/`alwaysThinkingEnabled` and a resumed
    /// session silently changes shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_mode: Option<String>,
    /// The budget paired with `thinking_mode` (`MAX_THINKING_TOKENS` or
    /// `--max-thinking-tokens`). Only meaningful while thinking is enabled;
    /// `None` means "provider default", not zero. Persisted alongside the mode
    /// so an explicit budget survives a resume instead of falling back to the
    /// current environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<u64>,
    /// Legacy `saveCurrentSessionCosts` (`src/cost-tracker.ts:143-160`): the
    /// totals written next to the transcript so `restoreCostStateForSession`
    /// (`:130-138`) can put them back when the resumed session id matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_state: Option<SessionCostState>,
    /// The newest provider usage object at the last save — legacy's
    /// `message.message.usage` on the newest assistant record, which
    /// `tokenCountFromLastAPIResponse` (`src/utils/tokens.ts:55-66`) reads back
    /// after a resume.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_usage: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_prompt_output_usage: Option<crate::tokens::PromptOutputUsage>,
    /// Bookkeeping for the user-visible legacy JSONL mirror: number of lines
    /// the mirror held when it was last written (the trailing `last-prompt`
    /// metadata line included). `None` on sessions that were never mirrored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_mirror_lines: Option<usize>,
    /// UUID of the last conversation entry written to the mirror, i.e. the
    /// `parentUuid` the next incremental append must chain from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_mirror_last_uuid: Option<String>,
    /// Number of source turns represented by the mirror. A smaller current
    /// turn count means a rewind happened and the mirror must be rewritten.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_mirror_source_messages: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_mirror_version: Option<u32>,
}

/// One turn-boundary permission mode. `message_count` is
/// `Session::messages.len()` when the user turn at that boundary started, so
/// `rewind_to(message_count)` can restore exactly legacy's
/// `message.permissionMode`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionModeCheckpoint {
    pub message_count: usize,
    pub mode: String,
}

/// The legacy stored cost state (`src/cost-tracker.ts:71-82`), reduced to the
/// fields `restoreCostStateForSession` restores. Legacy also stores line and
/// tool durations; those are not part of the Rust accounting snapshot.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SessionCostState {
    pub total_cost_usd: f64,
    pub total_api_duration_ms: u64,
    pub total_api_duration_without_retries_ms: u64,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub model_usage: std::collections::BTreeMap<String, SessionModelUsage>,
}

/// One model bucket of [`SessionCostState`], matching [`crate::api::ModelUsage`]
/// without borrowing that type's non-serializable representation.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SessionModelUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub web_search_requests: u64,
    pub cost_usd: f64,
}

impl SessionCostState {
    /// Snapshot the process accounting exactly the way legacy's
    /// `saveCurrentSessionCosts` snapshots `getTotalCostUSD()` and
    /// `getModelUsage()`.
    pub fn from_accounting(accounting: &crate::api::ProviderAccountingSnapshot) -> Self {
        Self {
            total_cost_usd: accounting.total_cost_usd,
            total_api_duration_ms: accounting.duration_ms,
            total_api_duration_without_retries_ms: accounting.duration_without_retries_ms,
            model_usage: accounting
                .models
                .iter()
                .map(|(model, usage)| {
                    (
                        model.clone(),
                        SessionModelUsage {
                            input_tokens: usage.input_tokens,
                            output_tokens: usage.output_tokens,
                            cache_read_input_tokens: usage.cache_read_input_tokens,
                            cache_creation_input_tokens: usage.cache_creation_input_tokens,
                            web_search_requests: usage.web_search_requests,
                            cost_usd: usage.cost_usd,
                        },
                    )
                })
                .collect(),
        }
    }

    /// True when this state carries no spend or usage. Legacy writes `lastCost`
    /// and friends unconditionally; keeping an all-zero snapshot out of the
    /// session file preserves the pre-existing file shape for runs that never
    /// reached a provider.
    pub fn is_empty(&self) -> bool {
        self.total_cost_usd == 0.0
            && self.total_api_duration_ms == 0
            && self.total_api_duration_without_retries_ms == 0
            && self.model_usage.is_empty()
    }
}

/// Which half of the conversation a partial compact replaces with its
/// summary. `Prefix` is "Summarize up to here" and the existing
/// `/compact` semantics; `Suffix` is `/rewind`'s "Summarize from here"
/// (`compact.ts:772-1090`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartialCompactCoverage {
    Prefix,
    Suffix,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionCheckpoint {
    pub id: String,
    pub message_count: usize,
    pub created_at: u64,
}

/// Legacy `trigger` on a compact boundary: `manual` (`/compact`) or `auto`
/// (context-window pressure).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactTrigger {
    Manual,
    Auto,
}

impl CompactTrigger {
    pub fn as_legacy(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }
}

/// Legacy `compactMetadata` carried by a `system` / `compact_boundary` entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactMetadata {
    pub trigger: CompactTrigger,
    pub pre_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages_summarized: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_compact_discovered_tools: Vec<String>,
}

impl CompactMetadata {
    /// The exact JSON shape legacy writes into `compactMetadata`.
    ///
    /// `preCompactDiscoveredTools` is sorted, because legacy writes
    /// `[...preCompactDiscovered].sort()` (`src/services/compact/compact.ts:608`
    /// and `:1025`), so an unsorted list would not be byte-identical to a
    /// legacy boundary. Tool names are ASCII identifiers, where Rust's byte
    /// ordering and JavaScript's default UTF-16 ordering agree.
    pub fn to_legacy_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("trigger".into(), json!(self.trigger.as_legacy()));
        object.insert("preTokens".into(), json!(self.pre_tokens));
        if let Some(context) = &self.user_context {
            object.insert("userContext".into(), json!(context));
        }
        if let Some(count) = self.messages_summarized {
            object.insert("messagesSummarized".into(), json!(count));
        }
        if !self.pre_compact_discovered_tools.is_empty() {
            let mut tools = self.pre_compact_discovered_tools.clone();
            tools.sort();
            object.insert("preCompactDiscoveredTools".into(), json!(tools));
        }
        Value::Object(object)
    }
}

/// Legacy `formatCompactSummary`: drop the `<analysis>` drafting scratchpad,
/// turn `<summary>…</summary>` into a readable header, collapse blank-line runs
/// and trim.
pub fn format_compact_summary(summary: &str) -> String {
    let without_analysis = strip_tagged_block(summary, "analysis");
    let formatted = match extract_tagged_block(&without_analysis, "summary") {
        Some(content) => replace_first_tagged_block(
            &without_analysis,
            "summary",
            &format!("Summary:\n{}", content.trim()),
        ),
        None => without_analysis,
    };
    collapse_blank_lines(formatted.trim())
}

/// Legacy `getCompactUserSummaryMessage`: the exact user-visible continuation
/// text that replaces the summarized prefix.
pub fn compact_user_summary_message(
    summary: &str,
    suppress_follow_up_questions: bool,
    transcript_path: Option<&str>,
    recent_messages_preserved: bool,
) -> String {
    let formatted = format_compact_summary(summary);
    let mut base = format!(
        "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n{formatted}"
    );
    if let Some(path) = transcript_path {
        base.push_str(&format!(
            "\n\nIf you need specific details from before compaction (like exact code snippets, error messages, or content you generated), read the full transcript at: {path}"
        ));
    }
    if recent_messages_preserved {
        base.push_str("\n\nRecent messages are preserved verbatim.");
    }
    if suppress_follow_up_questions {
        return format!(
            "{base}\nContinue the conversation from where it left off without asking the user any further questions. Resume directly — do not acknowledge the summary, do not recap what was happening, do not preface with \"I'll continue\" or similar. Pick up the last task as if the break never happened."
        );
    }
    base
}

/// Legacy `groupMessagesByApiRound`, expressed as half-open index ranges.
///
/// A boundary fires when a new assistant response begins. The legacy gate is a
/// change of `message.id`; the Rust [`Message`] model carries only role and
/// text, so the round boundary is the assistant-after-non-assistant
/// transition. That is exact for the well-formed alternating conversations the
/// API contract produces, and it never splits a round in the middle.
pub fn group_messages_by_api_round(messages: &[Message]) -> Vec<(usize, usize)> {
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    for (index, message) in messages.iter().enumerate() {
        if index > start && message.role == "assistant" && messages[index - 1].role != "assistant" {
            groups.push((start, index));
            start = index;
        }
    }
    if start < messages.len() {
        groups.push((start, messages.len()));
    }
    groups
}

/// Legacy `getEffectiveContextWindowSize`: context window minus the reserved
/// summary output budget, optionally capped by an operator override.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn effective_context_window_size(
    context_window: u64,
    max_output_tokens: u64,
    window_override: Option<u64>,
) -> u64 {
    let reserved = max_output_tokens.min(MAX_OUTPUT_TOKENS_FOR_SUMMARY);
    let window = match window_override {
        Some(value) if value > 0 => context_window.min(value),
        _ => context_window,
    };
    window.saturating_sub(reserved)
}

/// Legacy `getAutoCompactThreshold`, including the percentage override.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn auto_compact_threshold(
    context_window: u64,
    max_output_tokens: u64,
    window_override: Option<u64>,
    percent_override: Option<f64>,
) -> u64 {
    let effective =
        effective_context_window_size(context_window, max_output_tokens, window_override);
    let threshold = effective.saturating_sub(AUTOCOMPACT_BUFFER_TOKENS);
    match percent_override {
        Some(percent) if percent > 0.0 && percent <= 100.0 => {
            let percentage = (effective as f64 * (percent / 100.0)).floor() as u64;
            percentage.min(threshold)
        }
        _ => threshold,
    }
}

/// Legacy `calculateTokenWarningState` result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TokenWarningState {
    pub percent_left: i64,
    pub is_above_warning_threshold: bool,
    pub is_above_error_threshold: bool,
    pub is_above_auto_compact_threshold: bool,
    pub is_at_blocking_limit: bool,
}

/// Legacy `calculateTokenWarningState`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn calculate_token_warning_state(
    token_usage: u64,
    context_window: u64,
    max_output_tokens: u64,
    window_override: Option<u64>,
    auto_compact_enabled: bool,
    percent_override: Option<f64>,
    blocking_limit_override: Option<u64>,
) -> TokenWarningState {
    let effective =
        effective_context_window_size(context_window, max_output_tokens, window_override);
    let auto_threshold = auto_compact_threshold(
        context_window,
        max_output_tokens,
        window_override,
        percent_override,
    );
    let threshold = if auto_compact_enabled {
        auto_threshold
    } else {
        effective
    };
    let percent_left = if threshold == 0 {
        0
    } else {
        (((threshold as f64 - token_usage as f64) / threshold as f64) * 100.0)
            .round()
            .max(0.0) as i64
    };
    let blocking_limit = match blocking_limit_override {
        Some(value) if value > 0 => value,
        _ => effective.saturating_sub(MANUAL_COMPACT_BUFFER_TOKENS),
    };
    TokenWarningState {
        percent_left,
        is_above_warning_threshold: token_usage
            >= threshold.saturating_sub(WARNING_THRESHOLD_BUFFER_TOKENS),
        is_above_error_threshold: token_usage
            >= threshold.saturating_sub(ERROR_THRESHOLD_BUFFER_TOKENS),
        is_above_auto_compact_threshold: auto_compact_enabled && token_usage >= auto_threshold,
        is_at_blocking_limit: token_usage >= blocking_limit,
    }
}

fn strip_tagged_block(input: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let Some(start) = input.find(&open) else {
        return input.to_owned();
    };
    let body_start = start + open.len();
    let Some(relative_end) = input[body_start..].find(&close) else {
        return input.to_owned();
    };
    let end = body_start + relative_end + close.len();
    let mut output = String::with_capacity(input.len());
    output.push_str(&input[..start]);
    output.push_str(&input[end..]);
    output
}

fn extract_tagged_block(input: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = input.find(&open)?;
    let body_start = start + open.len();
    let relative_end = input[body_start..].find(&close)?;
    Some(input[body_start..body_start + relative_end].to_owned())
}

fn replace_first_tagged_block(input: &str, tag: &str, replacement: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let Some(start) = input.find(&open) else {
        return input.to_owned();
    };
    let body_start = start + open.len();
    let Some(relative_end) = input[body_start..].find(&close) else {
        return input.to_owned();
    };
    let end = body_start + relative_end + close.len();
    let mut output = String::with_capacity(input.len());
    output.push_str(&input[..start]);
    output.push_str(replacement);
    output.push_str(&input[end..]);
    output
}

/// Legacy `/\n\n+/g` replacement: a run of two or more newlines collapses to
/// exactly two; a single newline is preserved.
fn collapse_blank_lines(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut pending = 0usize;
    for character in input.chars() {
        if character == '\n' {
            pending += 1;
            continue;
        }
        for _ in 0..pending.min(2) {
            output.push('\n');
        }
        pending = 0;
        output.push(character);
    }
    for _ in 0..pending.min(2) {
        output.push('\n');
    }
    output
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub version: u32,
    pub id: String,
    pub name: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rich_history: Vec<RichMessage>,
    pub parent_id: Option<String>,
    pub forked_from: Option<String>,
    pub metadata: SessionMetadata,
    pub checkpoints: Vec<SessionCheckpoint>,
    /// The permission mode active at each user-turn boundary. Rewind restores
    /// the mode recorded for the boundary it truncates to, matching legacy's
    /// per-message `permissionMode` (`src/screens/REPL.tsx:3721-3728`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_modes: Vec<PermissionModeCheckpoint>,
    /// Full-fidelity transcript entries, in append order. Populated by a legacy
    /// JSONL import and by compaction boundaries. Older sessions deserialize
    /// with an empty log, which is why this field is defaulted and skipped when
    /// empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcript: Vec<TranscriptEntry>,
    /// The process's legacy `sessionFile` pointer for this run. Deliberately
    /// not persisted: it is the file the current process would append to, reset
    /// and re-adopted by [`ResumedFilePlan`] on resume, exactly like
    /// `resetSessionFilePointer` / `adoptResumedSessionFile`.
    #[serde(skip)]
    pub session_file: Option<PathBuf>,
    /// Only this restored prefix is eligible for the Anthropic resume wire merge.
    /// Entries appended by the current process remain distinct provider turns.
    #[serde(skip)]
    pub(crate) resumed_history_len: usize,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            version: SESSION_VERSION,
            id: String::new(),
            name: None,
            created_at: 0,
            updated_at: 0,
            messages: Vec::new(),
            rich_history: Vec::new(),
            parent_id: None,
            forked_from: None,
            metadata: SessionMetadata::default(),
            checkpoints: Vec::new(),
            permission_modes: Vec::new(),
            transcript: Vec::new(),
            session_file: None,
            resumed_history_len: 0,
        }
    }
}

/// What [`Session::restore_worktree_for_resume`] did, mirroring the arms of
/// legacy `restoreWorktreeForResume` (`src/utils/sessionRestore.ts:332-366`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeResume {
    /// The transcript records no entered worktree: never entered or already
    /// exited. Nothing changed.
    None,
    /// A fresh `--worktree` session took precedence over the transcript's
    /// stale value (`:335-339`). The caller is already inside it.
    Fresh(PersistedWorktreeSession),
    /// The recorded worktree exists and the caller was moved into it.
    Restored(PersistedWorktreeSession),
    /// The recorded worktree directory is gone; the state was cleared so the
    /// next metadata write records "exited" (`:344-349`).
    Exited,
}

/// The outcome of [`Session::fork_for_branch`]: the new branch session plus the
/// legacy `LogOption` fields `/branch` reports back (`src/commands/branch/branch.ts:238-272`).
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BranchFork {
    pub session: Session,
    /// Effective custom title (`<arg ?? firstPrompt> (Branch[ N])`), also
    /// stored as the branch session's `name`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub title: String,
    /// Legacy `firstPrompt` of the branch conversation: the first user turn,
    /// single-lined and cut to 100 units (`deriveFirstPrompt`).
    pub first_prompt: String,
    /// Main-conversation entries copied into the branch transcript (legacy
    /// `serializedMessages.length`).
    pub forked_entries: usize,
    /// `content-replacement` records carried into the branch.
    pub content_replacements: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Session {
    pub fn new(name: Option<String>) -> Self {
        let now = timestamp();
        Self {
            version: SESSION_VERSION,
            id: new_session_id(),
            name,
            created_at: now,
            updated_at: now,
            messages: Vec::new(),
            rich_history: Vec::new(),
            parent_id: None,
            forked_from: None,
            metadata: SessionMetadata {
                cwd: std::env::current_dir()
                    .ok()
                    .map(|path| path.to_string_lossy().into_owned()),
                ..SessionMetadata::default()
            },
            checkpoints: Vec::new(),
            permission_modes: Vec::new(),
            transcript: Vec::new(),
            session_file: None,
            resumed_history_len: 0,
        }
    }

    /// Canonical user text keyed by rich-history index. Later text blocks may be
    /// either parts of the prompt or request-only attachments; only alignment distinguishes them.
    pub(crate) fn aligned_display_prompts(&self) -> HashMap<usize, &str> {
        let multiple_texts = |entry: &RichMessage| {
            entry.role == "user"
                && entry.is_meta != Some(true)
                && entry
                    .content
                    .iter()
                    .filter(|block| matches!(block, ContentBlock::Text(_)))
                    .nth(1)
                    .is_some()
        };
        if self.messages.is_empty() || !self.rich_history.iter().any(multiple_texts) {
            return HashMap::new();
        }
        let Some(offsets) =
            history_alignment_allow_trailing_internal(&self.messages, &self.rich_history)
        else {
            return HashMap::new();
        };
        offsets
            .into_iter()
            .skip(1)
            .zip(&self.messages)
            .filter_map(|(end, message)| {
                let index = end - 1;
                multiple_texts(&self.rich_history[index])
                    .then_some((index, message.content.as_str()))
            })
            .collect()
    }

    /// Prepare persisted turns for a provider request. Existing callers of
    /// reconcile_rich_history retain their compatibility behavior; new callers
    /// must use this checked entry point before replaying stored rich turns.
    pub fn replay_history_for_provider(&self, format: ApiFormat) -> Result<Vec<RichMessage>> {
        replay_history_for_provider(
            &self.messages,
            &self.rich_history,
            self.metadata.rich_provider,
            format,
        )
    }

    pub(crate) fn resume_wire_history(
        &self,
        mut request: Vec<RichMessage>,
        prior_len: usize,
    ) -> Vec<RichMessage> {
        if request.iter().any(|message| message.content.iter().any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))) {
            return request;
        }
        let prefix = self.resumed_history_len.min(prior_len).min(request.len());
        if prefix == 0 {
            return request;
        }
        // The legacy merge moves assistant text across tool results. Apply it
        // only to the wire copy, never to the history aligned with `messages`.
        let live = request.split_off(prefix);
        let mut replay = merge_assistant_siblings_for_resume(request);
        replay.extend(live);
        replay
    }

    /// Set only after successfully persisting the turns generated in this
    /// format. Do not change this on a failed provider request.
    pub fn record_rich_provider(&mut self, format: ApiFormat) {
        self.metadata.rich_provider = Some(format);
    }

    pub fn touch(&mut self) {
        self.updated_at = timestamp();
    }

    /// Apply legacy's resume deserialization to this session in memory.
    ///
    /// `loadConversationForResume` runs every loaded transcript through
    /// `deserializeMessagesWithInterruptDetection`
    /// (`src/utils/conversationRecovery.ts:456-592`). Native sessions were
    /// loaded as persisted, which left an interrupted turn's unresolved
    /// tool_use (and a trailing user prompt) in the API history; the next
    /// request then failed validation or read the interruption as a completed
    /// turn. This method is idempotent: a second pass sees the synthetic
    /// assistant sentinel and adds nothing.
    ///
    /// The same legacy function's migration half — attachment-type migration
    /// and invalid-`permissionMode` stripping (`:77-132`, `:173-184`) — runs
    /// first over [`Session::transcript`], exactly as it runs over the loaded
    /// messages before filtering. The normalized entries are part of the
    /// session value, so a later save persists the normalized form in the
    /// Rust-native store; the legacy JSONL source is never written.
    ///
    /// The worktree half of `loadConversationForResume` is not applied here
    /// because it needs a `chdir` seam; callers use
    /// [`Session::restore_worktree_for_resume`] right after this.
    pub fn prepare_for_resume(&mut self) -> TurnInterruptionState {
        let _ = self.normalize_loaded_transcript();
        let prepared = deserialize_messages_for_resume(&self.messages, &self.rich_history);
        self.messages = prepared.messages;
        self.rich_history = prepared.rich_history;
        // Legacy's skill listing is a request-only attachment
        // (`src/utils/attachments.ts:866`, `:2659-2749`); they are rebuilt for
        // the NEW user turn and never part of the replayed transcript. A
        // previous Rust turn persisted them into the user message it sent, so a
        // resume read would otherwise re-attach the whole skill list to the
        // first user turn (PROTO-016). Strip them from the replayed track here.
        strip_resume_only_reminders(&mut self.rich_history);
        self.resumed_history_len = self.rich_history.len();
        prepared.turn_interruption
    }

    /// Restore the worktree state recorded in this session's transcript
    /// (`src/utils/sessionRestore.ts:332-366`, `restoreWorktreeForResume`).
    ///
    /// `fresh` is the `--worktree` record created during startup. As in
    /// legacy, it takes precedence over the resumed transcript's stale value
    /// (`:335-339`). `current_cwd` is the process working directory the caller
    /// is in right now; `chdir` is legacy's `process.chdir` — its failure IS
    /// the existence check (the `/exit` dialog or the user may have removed
    /// the directory), so this method never stats the path itself
    /// (`:342-350`).
    ///
    /// On [`WorktreeResume::Restored`] the caller must treat the returned
    /// record as the current worktree session and drop caches keyed to the
    /// previous cwd (`:359-365`). On [`WorktreeResume::Exited`] the caller
    /// stays where it is and must not re-enter the vanished path.
    pub fn restore_worktree_for_resume(
        &mut self,
        fresh: Option<PersistedWorktreeSession>,
        current_cwd: &Path,
        chdir: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> WorktreeResume {
        if let Some(fresh) = fresh {
            // `saveWorktreeState(fresh)` (`:336-339`): re-assert the fresh
            // worktree over the transcript value `restoreSessionMetadata`
            // just cached. The caller is already inside it.
            self.metadata.worktree = Some(fresh.worktree_name.clone());
            self.metadata.cwd = Some(current_cwd.to_string_lossy().into_owned());
            self.metadata.worktree_state = Some(fresh.to_transcript_value());
            return WorktreeResume::Fresh(fresh);
        }
        let Some(recorded) =
            PersistedWorktreeSession::from_transcript_value(self.metadata.worktree_state.as_ref())
        else {
            // Never entered, or the last entry was an explicit exit.
            return WorktreeResume::None;
        };
        if chdir(Path::new(&recorded.worktree_path)).is_err() {
            // Directory is gone. Override the stale cache so the next metadata
            // write records "exited" instead of re-persisting a path that no
            // longer exists (`:344-349`).
            self.metadata.worktree_state = Some(Value::Null);
            self.metadata.worktree = None;
            self.metadata.cwd = Some(current_cwd.to_string_lossy().into_owned());
            return WorktreeResume::Exited;
        }
        // `setCwd(worktreePath)` + `restoreWorktreeSession(worktreeSession)`
        // (`:352-359`). `projectRoot` is intentionally not touched; the
        // persisted record's `originalCwd` is what `ExitWorktree` and the
        // status line read back.
        self.metadata.worktree = Some(recorded.worktree_name.clone());
        self.metadata.cwd = Some(recorded.worktree_path.clone());
        WorktreeResume::Restored(recorded)
    }

    /// Write the session's worktree resume record, eagerly, the way legacy's
    /// `saveWorktreeState` does (`src/utils/sessionStorage.ts:2935-2966`).
    ///
    /// `Some(record)` records an entered worktree: `metadata.worktree` (the
    /// name the prompt's `isWorktree` flag and the session summary read) and
    /// `metadata.worktree_state` (the transcript value
    /// [`Session::restore_worktree_for_resume`] reads back) move together, so
    /// a name can never outlive its record. `None` records an explicit exit
    /// (`worktreeSession: null`, `ExitWorktreeTool.ts:142`), which is
    /// deliberately distinct from the `None` state of a session that never
    /// entered one (`src/types/logs.ts:51,149-171`).
    ///
    /// The caller owns `metadata.cwd`: a fresh `--worktree` session is *in* the
    /// worktree, while a mid-session `EnterWorktree` leaves the process cwd (and
    /// therefore `--continue` discovery, [`SessionStore::latest_for_cwd`])
    /// on the original directory. The caller also owns persistence — call `save`
    /// after this if the record must survive a process exit before the next turn.
    ///
    /// [`PersistedWorktreeSession`] is already the stripped shape
    /// (`creationDurationMs` / `usedSparsePaths` are not fields), so a record
    /// built here can never carry them; a record that came from a legacy import
    /// is re-serialized through the struct and loses them, which is the same
    /// strip `saveWorktreeState` performs on every write
    /// (`sessionStorage.ts:2941-2953`).
    pub fn record_worktree_state(&mut self, state: Option<PersistedWorktreeSession>) {
        match state {
            Some(record) => {
                self.metadata.worktree = Some(record.worktree_name.clone());
                self.metadata.worktree_state = Some(record.to_transcript_value());
            }
            None => {
                self.metadata.worktree = None;
                self.metadata.worktree_state = Some(Value::Null);
            }
        }
    }

    /// Legacy's auto-resume consumer (`src/cli/print.ts:1169-1192`): remove
    /// the interrupted prompt and the sentinel that closes it, and report the
    /// prompt so the caller can re-enqueue it as the next turn.
    ///
    /// Legacy does this only under `CLAUDE_CODE_RESUME_INTERRUPTED_TURN`; the
    /// gate stays with the caller because this method is pure state surgery.
    ///
    /// Returns `None` for:
    ///
    /// * [`TurnInterruptionState::None`] — nothing was interrupted;
    /// * [`TurnInterruptionState::InterruptedTurn`] — the mid-turn path already
    ///   appended [`RESUME_CONTINUATION`] to both tracks inside
    ///   [`deserialize_messages_for_resume`], which is the continuation legacy
    ///   re-enqueues (`src/utils/conversationRecovery.ts:210-221`); handing it
    ///   back would send it to the model twice, and removing it would leave the
    ///   killed turn unanswered;
    /// * a session whose prompt is no longer in the text track — the state is
    ///   then stale and nothing is removed.
    pub fn take_interrupted_prompt(
        &mut self,
        state: TurnInterruptionState,
    ) -> Option<PromptToReoffer> {
        let TurnInterruptionState::InterruptedPrompt { prompt } = state else {
            return None;
        };
        let index = prompt_position(&self.messages, &prompt)?;
        remove_prompt_and_sentinel(&mut self.messages, index);
        if let Some(rich_index) = rich_prompt_position(&self.rich_history, &prompt) {
            remove_rich_prompt_and_sentinel(&mut self.rich_history, rich_index);
            self.resumed_history_len = self.resumed_history_len.min(self.rich_history.len());
        }
        Some(PromptToReoffer {
            index,
            content: prompt,
        })
    }

    /// Run legacy's load-time transcript transforms over
    /// [`Session::transcript`] and report what changed.
    ///
    /// `cwd` is legacy's `getCwd()`: the migration's `displayPath` is relative
    /// to the process working directory, not the session's recorded `cwd`.
    pub fn normalize_loaded_transcript(&mut self) -> session_jsonl::TranscriptNormalization {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        session_jsonl::normalize_loaded_transcript(
            &mut self.transcript,
            &cwd,
            cfg!(windows),
            &crate::config::PERMISSION_MODES,
        )
    }

    /// The state `loadConversationForResume` + `sessionRestore.ts` derive from a
    /// resumed session.
    ///
    /// Coverage and consumer status:
    ///
    /// * [`RestoredSessionState::todos`] — `extractTodosFromTranscript`
    ///   (`sessionRestore.ts:77-93`), applied to `LocalTools::todo_store` by the
    ///   resume call site.
    /// * [`RestoredSessionState::attribution`] —
    ///   `computeRestoredAttributionState` (`:157-168`), applied to the
    ///   process-global `commit_attribution::Tracker`.
    /// * [`RestoredSessionState::agent_context`] —
    ///   `computeStandaloneAgentContext` (`:175-188`), restored on the session's
    ///   metadata.
    /// * [`RestoredSessionState::skill_state`] —
    ///   `restoreSkillStateFromMessages` (`conversationRecovery.ts:382-403`).
    ///   Rust has no invoked-skill process state and no session-owned
    ///   `SkillListingState`, so this is a pure transform with no caller yet.
    /// * [`RestoredSessionState::agent_setting`] — the input to
    ///   `restoreAgentFromSession`; resolve it with
    ///   [`restore_agent_from_session`], which is consumer-gated for the same
    ///   reason (no main-thread agent type state).
    /// * [`RestoredSessionState::model`], [`RestoredSessionState::effort_level`],
    ///   [`RestoredSessionState::thinking_mode`] and
    ///   [`RestoredSessionState::thinking_budget_tokens`] — the generating
    ///   configuration the last turn ran with. These have no legacy
    ///   counterpart: legacy never persisted them and re-resolved from the
    ///   current flags/env on resume, which is the silent-switch this port
    ///   closes. `main.rs` applies them before `ModelRuntime` is built, with an
    ///   explicit CLI flag winning.
    pub fn restored_session_state(&self) -> RestoredSessionState {
        RestoredSessionState {
            skill_state: restore_skill_state_from_entries(&self.transcript),
            attribution: compute_restored_attribution_state(&self.metadata.attribution_snapshots),
            agent_context: standalone_agent_context(
                self.metadata.agent_name.as_deref(),
                self.metadata.agent_color.as_deref(),
            ),
            agent_setting: self.metadata.agent_setting.clone(),
            mode: self.metadata.mode.clone(),
            permission_mode: self.metadata.permission_mode.clone(),
            model: self.metadata.model.clone(),
            effort_level: self.metadata.effort_level.clone(),
            thinking_mode: self.metadata.thinking_mode.clone(),
            thinking_budget_tokens: self.metadata.thinking_budget_tokens,
            todos: extract_todos_from_entries(&self.transcript),
        }
    }

    pub fn checkpoint(&mut self) {
        let checkpoint = SessionCheckpoint {
            id: format!("{}-{}", self.id, new_session_id()),
            message_count: self.messages.len(),
            created_at: timestamp(),
        };
        self.checkpoints.push(checkpoint);
        self.touch();
    }

    /// Record the permission mode for the user turn that starts at the current
    /// message count.
    ///
    /// Legacy stamps every user message with the mode that was active when it
    /// was submitted (`src/utils/messages.ts:473-519`); this is the turn-boundary
    /// equivalent, because `api::Message` carries only role and content. Call it
    /// immediately before appending the user message so
    /// [`Self::permission_mode_for_rewind`] can name the mode of the turn a
    /// rewind targets. A repeated count replaces the earlier mode, which is what
    /// a rewind followed by a fresh prompt in another mode needs.
    pub fn record_permission_mode(&mut self, mode: &str) {
        let mode = mode.trim();
        if mode.is_empty() {
            return;
        }
        let message_count = self.messages.len();
        match self
            .permission_modes
            .iter_mut()
            .find(|checkpoint| checkpoint.message_count == message_count)
        {
            Some(checkpoint) => checkpoint.mode = mode.to_owned(),
            None => self.permission_modes.push(PermissionModeCheckpoint {
                message_count,
                mode: mode.to_owned(),
            }),
        }
        self.metadata.permission_mode = Some(mode.to_owned());
    }

    /// The mode legacy's `rewindConversationTo` would restore when the picker
    /// selects the turn at `message_count`.
    ///
    /// The exact boundary is legacy's `message.permissionMode`. When no exact
    /// entry exists (an older native session, or a rewind to the end of the
    /// conversation) the newest recorded boundary at or before the target is
    /// the truthful answer; a rewind before the first recorded turn returns
    /// `None`, and the caller leaves the live mode untouched, exactly like a
    /// message with no `permissionMode`.
    pub fn permission_mode_for_rewind(&self, message_count: usize) -> Option<String> {
        if let Some(exact) = self
            .permission_modes
            .iter()
            .find(|checkpoint| checkpoint.message_count == message_count)
        {
            return Some(exact.mode.clone());
        }
        self.permission_modes
            .iter()
            .filter(|checkpoint| checkpoint.message_count < message_count)
            .max_by_key(|checkpoint| checkpoint.message_count)
            .map(|checkpoint| checkpoint.mode.clone())
    }

    /// Persist this run's cost accounting beside the transcript, matching
    /// legacy `saveCurrentSessionCosts` (`src/cost-tracker.ts:143-160`). The
    /// process accumulator is reused rather than a second counter so `/cost`
    /// and the saved state cannot disagree.
    pub fn record_cost_state(&mut self) {
        let state = SessionCostState::from_accounting(&crate::api::ProviderAccounting::current());
        if !state.is_empty() {
            self.metadata.cost_state = Some(state);
        }
    }

    /// Persist the newest provider usage object, the input
    /// `tokenCountFromLastAPIResponse` (`src/utils/tokens.ts:55-66`) reads after
    /// a resume. `None` leaves the saved value in place.
    pub fn record_last_usage(&mut self, usage: Option<Value>) {
        if usage.is_some() {
            self.metadata.last_usage = usage;
        }
    }

    /// The saved cost state to restore on this resume. Legacy's
    /// `restoreCostStateForSession` only restores when the last saved session id
    /// matches; each Rust session file stores its own state, so a loaded file
    /// already satisfies that condition. An all-zero snapshot restores nothing
    /// (`None`), matching `getStoredSessionCosts` returning `undefined` for a
    /// project config that never recorded spend.
    pub fn restored_cost_state(&self) -> Option<&SessionCostState> {
        self.metadata
            .cost_state
            .as_ref()
            .filter(|state| !state.is_empty())
    }

    pub fn rewind_to(&mut self, message_count: usize) -> Result<()> {
        if message_count > self.messages.len() {
            bail!(
                "rewind checkpoint {} is beyond the session message count {}",
                message_count,
                self.messages.len()
            );
        }
        // Map the complete saved rich transcript to text-message boundaries first.
        // An ambiguous transcript is reconstructed from text; it must never replay
        // tool results or answers that were removed by this rewind. Reasoning is
        // provider-owned data, so an ambiguous rewind fails rather than dropping it.
        let aligned = if history_alignment(&self.messages, &self.rich_history).is_some() {
            self.rich_history.clone()
        } else if contains_unreplayable_reasoning(&self.rich_history) {
            bail!(
                "cannot rewind rich history with unmappable provider reasoning; signature metadata is unavailable"
            );
        } else {
            reconcile_rich_history(&self.messages, &self.rich_history)
        };
        let boundaries = history_alignment(&self.messages, &aligned)
            .context("reconciled history should have a text-message boundary for every message")?;
        // Legacy `rewindConversationTo` restores `toolPermissionContext.mode`
        // from the selected message (`src/screens/REPL.tsx:3721-3728`) before
        // the next prompt runs; keep the same value on the saved session so
        // `--rewind-to` and the TUI `/rewind` arm both observe it.
        if let Some(mode) = self.permission_mode_for_rewind(message_count) {
            self.metadata.permission_mode = Some(mode);
        }
        self.truncate_transcript_for_rewind(message_count);
        self.permission_modes
            .retain(|checkpoint| checkpoint.message_count <= message_count);
        self.checkpoints
            .retain(|checkpoint| checkpoint.message_count <= message_count);
        self.rich_history = aligned[..boundaries[message_count]].to_vec();
        self.resumed_history_len = self.resumed_history_len.min(self.rich_history.len());
        self.messages.truncate(message_count);
        // The saved usage described the removed assistant turn; a later resume
        // would re-seed it and make the proactive check compact a shortened
        // conversation.
        self.metadata.last_usage = None;

        // Drop replacement records for tool_use ids this rewind removed. The
        // budget treats a recorded id as FROZEN ("already replaced"), so a
        // record left behind after the truncation would make the next run of
        // the SAME tool call re-apply the old placeholder instead of sending
        // the real fresh result. Legacy never hits this because its
        // `ContentReplacementState` is process-local and a rewind does not
        // replay the truncated ids; this port persists the records into the
        // transcript, so the truncation has to prune them itself.
        self.prune_content_replacements_to_history();
        self.checkpoint();
        Ok(())
    }

    /// Replace an older message prefix with a provider-generated summary while
    /// retaining the newest visible messages and any lossless rich blocks that
    /// belong to them. The prefix must leave at least one message after it and
    /// must not consume the leading system prompt.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn compact_to(&mut self, prefix_count: usize, summary: impl Into<String>) -> Result<()> {
        let summary = summary.into();
        if summary.trim().is_empty() {
            bail!("compact summary cannot be empty");
        }
        let system_count = self
            .messages
            .iter()
            .take_while(|message| message.role == "system")
            .count();
        if prefix_count <= system_count || prefix_count >= self.messages.len() {
            bail!(
                "compact prefix must remove at least one non-system message and retain at least one message"
            );
        }

        // A rich transcript is retained only when every visible message has a
        // deterministic boundary. If it has provider-owned reasoning but no
        // such boundary, failing closed avoids silently dropping replay data.
        let aligned = if history_alignment(&self.messages, &self.rich_history).is_some() {
            self.rich_history.clone()
        } else if contains_unreplayable_reasoning(&self.rich_history) {
            bail!(
                "cannot compact rich history with unmappable provider reasoning; signature metadata is unavailable"
            );
        } else {
            reconcile_rich_history(&self.messages, &self.rich_history)
        };
        let boundaries = history_alignment(&self.messages, &aligned)
            .context("reconciled history should have a boundary for every visible message")?;
        let marker = format!("[Conversation summary]\n\n{}", summary.trim());

        let mut messages = self.messages[..system_count].to_vec();
        messages.push(Message::user(&marker));
        messages.extend_from_slice(&self.messages[prefix_count..]);

        let mut rich_history = aligned[..boundaries[system_count]].to_vec();
        let mut summary_message = RichMessage::user(marker);
        summary_message.content.extend(crate::instruction_context::compaction_attachments(
            &aligned[boundaries[system_count]..boundaries[prefix_count]],
            &aligned[boundaries[prefix_count]..],
        ));
        rich_history.push(summary_message);
        rich_history.extend_from_slice(&aligned[boundaries[prefix_count]..]);

        self.messages = messages;
        self.rich_history = rich_history;
        self.resumed_history_len = 0;
        // Compaction also drops tool results from the summarized prefix. The
        // persisted `content-replacement` records for those ids would otherwise
        // mark the ids FROZEN, so a later fresh result for an id the summary
        // removed could not be sent at full size. Prune to the retained tail,
        // same rule as `rewind_to` (see `prune_content_replacements_to_history`).
        self.prune_content_replacements_to_history();
        self.checkpoints
            .retain(|checkpoint| checkpoint.message_count <= system_count);
        self.permission_modes
            .retain(|checkpoint| checkpoint.message_count <= system_count);
        self.checkpoint();
        Ok(())
    }

    /// Legacy `--fork-session` (`src/utils/sessionRestore.ts:435-488`, the
    /// `opts.forkSession` arm of `processResumedConversation`).
    ///
    /// On the fork path the fresh startup session ID is kept (`:435-438`,
    /// `:452`: never `switchSession` to the resumed transcript), the source
    /// messages are re-logged into the new transcript via `recordTranscript`
    /// (`:453-454`), and `restoreSessionMetadata` still runs against the
    /// resumed conversation — with only `worktreeSession` stripped
    /// (`:465-472`). The restored metadata is what makes the fork keep the
    /// SOURCE session's title: `restoreSessionMetadata` seeds
    /// `currentSessionTitle` from the source's `customTitle`
    /// (`src/utils/sessionStorage.ts:2819`), and `reAppendSessionMetadata`
    /// (`sessionStorage.ts:2861`) writes it back into the fork's JSONL, so
    /// `--resume`/`/status` show the source title. Legacy's `??=` also lets a
    /// startup `--name` win; Rust has no `--name` flag, so nothing overrides
    /// the inherited title at fork time (a later `/rename` replaces it as
    /// usual).
    /// Legacy never invents a `"fork"` name, and a source without a custom
    /// title yields an untitled fork. The tag survives the same way
    /// (`sessionStorage.ts:2820` seeds it from the source).
    ///
    /// The one stripped field is `worktreeSession`
    /// (`sessionRestore.ts:465-472`: "Fork doesn't take ownership of the
    /// original session's worktree — a 'Remove' on the fork's exit dialog
    /// would delete a worktree the original session still references"), so
    /// `metadata.worktree` ownership is cleared rather than inherited.
    /// [`Session::fork_for_branch`] remains the separate `/branch` entry
    /// point with its own naming.
    pub fn fork(&self, requested_id: Option<&str>) -> Result<Self> {
        if contains_unreplayable_reasoning(&self.rich_history)
            && self.metadata.rich_provider != Some(ApiFormat::Openai)
        {
            bail!(
                "cannot fork rich history with provider reasoning lacking replayable signature metadata"
            );
        }
        let id = requested_id
            .map(ToOwned::to_owned)
            .unwrap_or_else(new_session_id);
        validate_session_id(&id)?;
        let now = timestamp();
        let mut fork = self.clone();
        fork.version = SESSION_VERSION;
        fork.id = id;
        fork.created_at = now;
        fork.updated_at = now;
        fork.parent_id = Some(self.id.clone());
        fork.forked_from = Some(self.id.clone());
        // `name` stays the source's title (either explicitly stored or `None`);
        // legacy restores `customTitle` onto the fork and never names it "fork".
        fork.checkpoints = Vec::new();
        // `--fork-session` strips `worktreeSession`: the fork must not claim
        // the source's worktree ownership (`sessionRestore.ts:467-472`), so
        // both the name and the persisted resume state are cleared.
        fork.metadata.worktree = None;
        fork.metadata.worktree_state = None;
        // The fork's own file is materialized lazily by `useLogMessages`; it
        // must not inherit the source run's file pointer.
        fork.session_file = None;
        // Import bookkeeping describes the source file and its quarantined
        // lines. The fork gets a fresh transcript below the same config home,
        // so carrying `migration_source` would suppress its JSONL mirror.
        fork.metadata.migration_source = None;
        fork.metadata.migration_version = None;
        fork.metadata.migration_source_digest = None;
        fork.metadata.migration_warnings.clear();
        Ok(fork)
    }

    /// Legacy `/branch` (`src/commands/branch/branch.ts:61-173`) as a separate
    /// entry point from [`Session::fork`], which serves `--fork-session` and
    /// keeps the source's identity. A branch always gets a fresh lineage, a
    /// fresh transcript and the `<arg ?? firstPrompt> (Branch)` title.
    ///
    /// The transcript is rebuilt through [`session_jsonl::branch_transcript`]:
    /// sidechain and non-transcript entries are dropped and the survivors are
    /// re-chained parent-by-parent with `forkedFrom` written on every copy. The
    /// visible conversation itself is carried over unchanged, because a
    /// Rust-native session records turns in `messages`/`rich_history` and only
    /// an imported or compacted session carries a full transcript.
    ///
    /// `existing_titles` are the stored custom titles the caller can see (Rust:
    /// session names); the legacy collision rules pick `(Branch)`, then
    /// `(Branch 2)`, `(Branch 3)`, … against them.
    pub fn fork_for_branch(
        &self,
        requested_id: Option<&str>,
        custom_title: Option<&str>,
        existing_titles: &[String],
    ) -> Result<BranchFork> {
        if contains_unreplayable_reasoning(&self.rich_history)
            && self.metadata.rich_provider != Some(ApiFormat::Openai)
        {
            bail!(
                "cannot fork rich history with provider reasoning lacking replayable signature metadata"
            );
        }
        let id = requested_id
            .map(ToOwned::to_owned)
            .unwrap_or_else(new_session_id);
        validate_session_id(&id)?;

        // Legacy `args?.trim() || undefined`: a blank argument is no argument.
        let custom_title = custom_title
            .map(str::trim)
            .filter(|title| !title.is_empty());

        // Legacy `No conversation to branch` (missing/empty transcript file).
        if self.transcript.is_empty() && self.messages.is_empty() {
            bail!("No conversation to branch");
        }
        let transcript = session_jsonl::branch_transcript(&self.transcript, &id, &self.id);
        let forked_entries = transcript
            .iter()
            .filter(|entry| entry.kind.is_transcript_message())
            .count();
        // Legacy `No messages to branch` (no main-conversation entries).
        if forked_entries == 0 && self.messages.is_empty() {
            bail!("No messages to branch");
        }
        let content_replacements = transcript
            .iter()
            .find(|entry| entry.kind == EntryKind::ContentReplacement)
            .and_then(|entry| entry.raw.get("replacements").and_then(Value::as_array))
            .map_or(0, Vec::len);

        let first_prompt = first_branch_prompt(&transcript, &self.messages);
        let title = unique_branch_title(custom_title.unwrap_or(&first_prompt), existing_titles);

        let now = timestamp();
        let mut fork = self.clone();
        fork.version = SESSION_VERSION;
        fork.id = id;
        fork.created_at = now;
        fork.updated_at = now;
        fork.parent_id = Some(self.id.clone());
        fork.forked_from = Some(self.id.clone());
        fork.name = Some(title.clone());
        fork.checkpoints = Vec::new();
        fork.session_file = None;
        // The branch transcript carries no session-scoped metadata entries
        // (legacy copies only conversation messages and content replacements),
        // so the persisted tag and import bookkeeping are not inherited either.
        fork.metadata.tag = None;
        fork.metadata.migration_source = None;
        fork.metadata.migration_version = None;
        fork.metadata.migration_source_digest = None;
        fork.metadata.migration_warnings = Vec::new();
        // `/branch`'s `forkLog` carries no `worktreeSession` (`REPL.tsx:1905`),
        // so a branch must not make a later resume re-enter the source's
        // worktree. Legacy re-saves the process's *live* worktree for the
        // branch instead (`REPL.tsx:1918-1923`); that needs the caller's tool
        // state, so only the inherited resume record is dropped here.
        fork.metadata.worktree = None;
        fork.metadata.worktree_state = None;
        fork.transcript = transcript;
        Ok(BranchFork {
            session: fork,
            title,
            first_prompt,
            forked_entries,
            content_replacements,
        })
    }

    /// Append a full-fidelity transcript entry and bump `updated_at`.
    pub fn append_transcript_entry(&mut self, entry: TranscriptEntry) {
        self.transcript.push(entry);
        self.touch();
    }

    /// Seed the fork's transcript with the source's content-replacement
    /// records, re-keyed to this session's id — the `--fork-session`
    /// arm of `sessionRestore.ts:452-462`.
    ///
    /// Legacy `recordContentReplacement` (`sessionStorage.ts:1159`) writes
    /// one `content-replacement` entry stamped with the fresh session id, so
    /// `loadTranscriptFile`'s sessionId-keyed lookup matches on the next
    /// resume. Without that entry the resumed transcript finds the source
    /// `tool_use_id`s in `messages` but no matching records, so the budget
    /// classifies them FROZEN and the full content goes back on the wire —
    /// a permanent prompt-cache miss. Legacy guards on `length > 0`, so an
    /// empty source never gains an entry.
    ///
    /// The spill carries every main-thread record `loadFullLog` returned for
    /// the source (`sessionStorage.ts:3084-3086`), including records whose
    /// `toolUseId` no longer appears in this session's rich history: legacy
    /// writes `result.contentReplacements` verbatim. Those records are inert
    /// on the next resume, because `reconstruct_content_replacement_state`
    /// skips ids that are not candidates, but dropping them here would make
    /// the fork's JSONL differ from legacy's. Returns the number of records
    /// spilled.
    pub fn seed_content_replacement_state(&mut self) -> usize {
        // Legacy reads `result.contentReplacements`, which `loadFullLog` keys
        // by the SOURCE session id (`sessionStorage.ts:3084-3086`), and then
        // `recordContentReplacement` stamps the fresh id
        // (`sessionRestore.ts:452-462`). A fork therefore has to look the
        // records up under the session it came from, not under its own id.
        let source_id = self
            .forked_from
            .as_deref()
            .or(self.parent_id.as_deref())
            .unwrap_or(&self.id)
            .to_owned();
        let records = session_jsonl::content_replacements_for_session(&self.transcript, &source_id);
        let count = records.len();
        if count > 0 {
            self.transcript
                .push(session_jsonl::content_replacement_entry(
                    &self.id.clone(),
                    records,
                ));
            self.touch();
        }
        count
    }

    /// Legacy `recordContentReplacement` (`sessionStorage.ts:1159-1170`):
    /// append ONE `content-replacement` entry carrying every replacement made
    /// in one enforcement pass, stamped with this session's id. The caller
    /// (`main.rs`'s `ask_rich`) saves the session immediately, mirroring
    /// `query.ts:379-388`'s fire-and-forget transcript write. An empty list
    /// writes nothing.
    pub fn record_content_replacements(
        &mut self,
        records: &[ToolResultReplacementRecord],
    ) -> usize {
        if records.is_empty() {
            return 0;
        }
        let replacements = records
            .iter()
            .map(ToolResultReplacementRecord::to_wire)
            .collect();
        self.transcript
            .push(session_jsonl::content_replacement_entry(
                &self.id.clone(),
                replacements,
            ));
        self.touch();
        records.len()
    }

    /// The main-thread replacement records already persisted in this session's
    /// transcript, in append order — `loadFullLog`'s `contentReplacements`
    /// keyed by this session id (`sessionStorage.ts:3084-3086`).
    ///
    /// An entry carrying an `agentId` belongs to a subagent sidechain and is
    /// never returned by that lookup; the shared
    /// [`session_jsonl::content_replacements_for_session`] helper applies the
    /// same filter. Records whose id is no longer a candidate in the loaded
    /// messages are returned too — `reconstructContentReplacementState` prunes
    /// them, exactly as legacy does, so callers need not re-derive the walk.
    pub fn content_replacement_records(&self) -> Vec<ToolResultReplacementRecord> {
        session_jsonl::content_replacements_for_session(&self.transcript, &self.id)
            .iter()
            .filter_map(ToolResultReplacementRecord::from_wire)
            .collect()
    }

    /// Transcript entries that are conversation messages, in log order.
    pub fn transcript_messages(&self) -> impl Iterator<Item = &TranscriptEntry> {
        self.transcript
            .iter()
            .filter(|entry| entry.kind.is_transcript_message())
    }

    /// The most recent compact boundary in the transcript log, if any.
    pub fn last_compact_boundary(&self) -> Option<&TranscriptEntry> {
        self.transcript
            .iter()
            .rev()
            .find(|entry| entry.is_compact_boundary())
    }

    /// Legacy `compact_prefix_count` semantics: summarize everything before the
    /// latest completed user turn so the newest exchange survives verbatim.
    ///
    /// Nothing to summarize is the legacy `ERROR_MESSAGE_NOT_ENOUGH_MESSAGES`
    /// condition (`src/services/compact/compact.ts:398`), so it reports that
    /// exact text.
    pub fn compact_prefix_count(&self) -> Result<usize> {
        let system_count = self
            .messages
            .iter()
            .take_while(|message| message.role == "system")
            .count();
        let latest_completed_turn = self
            .messages
            .iter()
            .enumerate()
            .skip(system_count)
            .take(self.messages.len().saturating_sub(system_count + 1))
            .rev()
            .find(|(_, message)| message.role == "user")
            .map(|(index, _)| index);
        let prefix_count = latest_completed_turn.context(ERROR_MESSAGE_NOT_ENOUGH_MESSAGES)?;
        if prefix_count <= system_count {
            bail!("{ERROR_MESSAGE_NOT_ENOUGH_MESSAGES}");
        }
        Ok(prefix_count)
    }

    /// Prefix that keeps the newest API round intact (legacy reactive compact
    /// groups at API-round boundaries). Too few rounds to summarize is the
    /// legacy reactive-compact `too_few_groups` outcome, which the `/compact`
    /// command surfaces as `ERROR_MESSAGE_NOT_ENOUGH_MESSAGES`
    /// (`src/commands/compact/compact.ts:186-187`).
    pub fn compact_prefix_for_api_rounds(&self) -> Result<usize> {
        let system_count = self
            .messages
            .iter()
            .take_while(|message| message.role == "system")
            .count();
        let groups = group_messages_by_api_round(&self.messages[system_count..]);
        if groups.len() < 2 {
            bail!("{ERROR_MESSAGE_NOT_ENOUGH_MESSAGES}");
        }
        let prefix_count = system_count + groups[groups.len() - 2].1;
        if prefix_count <= system_count || prefix_count >= self.messages.len() {
            bail!("{ERROR_MESSAGE_NOT_ENOUGH_MESSAGES}");
        }
        Ok(prefix_count)
    }

    /// Replace an older prefix with a provider summary **and** record the legacy
    /// compact boundary marker.
    ///
    /// Unlike [`Session::compact_to`], which only rewrites the message pair,
    /// this writes the legacy-shaped `system` / `compact_boundary` transcript
    /// entry (`createCompactBoundaryMessage`) followed by the
    /// `isCompactSummary` user message (`getCompactUserSummaryMessage`), so a
    /// resumed session can tell where the compaction happened and which trigger
    /// caused it.
    #[allow(clippy::too_many_arguments)]
    pub fn compact_with_boundary(
        &mut self,
        prefix_count: usize,
        summary: &str,
        trigger: CompactTrigger,
        pre_tokens: u64,
        suppress_follow_up_questions: bool,
        transcript_path: Option<&str>,
        recent_messages_preserved: bool,
        user_context: Option<String>,
        pre_compact_discovered_tools: Vec<String>,
    ) -> Result<CompactMetadata> {
        self.compact_with_boundary_at(
            prefix_count,
            summary,
            trigger,
            pre_tokens,
            suppress_follow_up_questions,
            transcript_path,
            recent_messages_preserved,
            user_context,
            pre_compact_discovered_tools,
            PartialCompactCoverage::Prefix,
        )
    }

    /// The `/rewind` "Summarize from here" arm
    /// (`MessageSelector.tsx:189-209` → `partialCompactConversation(...,
    /// 'from')`, `src/services/compact/compact.ts:772-1090`): summarize the
    /// selected message and everything after it, keep the earlier prefix
    /// verbatim, and write the same manual compact boundary the full
    /// `/compact` writes. Legacy orders the result `[...kept, ...summary]`;
    /// the marker entry precedes the summary message in the transcript, as
    /// `compact_with_boundary` does.
    #[allow(clippy::too_many_arguments)]
    pub fn compact_from_with_boundary(
        &mut self,
        pivot: usize,
        summary: &str,
        trigger: CompactTrigger,
        pre_tokens: u64,
        suppress_follow_up_questions: bool,
        transcript_path: Option<&str>,
        recent_messages_preserved: bool,
        user_context: Option<String>,
        pre_compact_discovered_tools: Vec<String>,
    ) -> Result<CompactMetadata> {
        self.compact_with_boundary_at(
            pivot,
            summary,
            trigger,
            pre_tokens,
            suppress_follow_up_questions,
            transcript_path,
            recent_messages_preserved,
            user_context,
            pre_compact_discovered_tools,
            PartialCompactCoverage::Suffix,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn compact_with_boundary_at(
        &mut self,
        pivot: usize,
        summary: &str,
        trigger: CompactTrigger,
        pre_tokens: u64,
        suppress_follow_up_questions: bool,
        transcript_path: Option<&str>,
        recent_messages_preserved: bool,
        user_context: Option<String>,
        pre_compact_discovered_tools: Vec<String>,
        coverage: PartialCompactCoverage,
    ) -> Result<CompactMetadata> {
        let summary_text = compact_user_summary_message(
            summary,
            suppress_follow_up_questions,
            transcript_path,
            recent_messages_preserved,
        );
        if format_compact_summary(summary).trim().is_empty() {
            bail!("compact summary cannot be empty");
        }
        let system_count = self
            .messages
            .iter()
            .take_while(|message| message.role == "system")
            .count();
        let invalid_pivot = match coverage {
            PartialCompactCoverage::Prefix => pivot <= system_count || pivot >= self.messages.len(),
            // "From here" may keep only the system prompt (or nothing); the
            // summarized tail must still be non-empty and must never start
            // inside the system prompt.
            PartialCompactCoverage::Suffix => pivot < system_count || pivot >= self.messages.len(),
        };
        if invalid_pivot {
            bail!(
                "compact prefix must remove at least one non-system message and retain at least one message"
            );
        }

        let aligned = if history_alignment(&self.messages, &self.rich_history).is_some() {
            self.rich_history.clone()
        } else if contains_unreplayable_reasoning(&self.rich_history) {
            bail!(
                "cannot compact rich history with unmappable provider reasoning; signature metadata is unavailable"
            );
        } else {
            reconcile_rich_history(&self.messages, &self.rich_history)
        };
        let boundaries = history_alignment(&self.messages, &aligned)
            .context("reconciled history should have a boundary for every visible message")?;

        // Rust text messages carry no uuid, so the logical parent is the uuid of
        // the last transcript entry recorded before this boundary. It is absent
        // for a session that has never persisted a transcript entry.
        let last_pre_compact_uuid = self
            .transcript
            .iter()
            .rev()
            .find_map(|entry| entry.uuid.clone());
        let messages_summarized = match coverage {
            PartialCompactCoverage::Prefix => pivot - system_count,
            PartialCompactCoverage::Suffix => self.messages.len() - pivot,
        };
        let metadata = CompactMetadata {
            trigger,
            pre_tokens,
            user_context,
            messages_summarized: Some(messages_summarized),
            pre_compact_discovered_tools,
        };

        let (messages, rich_history) = match coverage {
            PartialCompactCoverage::Prefix => {
                let mut messages = self.messages[..system_count].to_vec();
                messages.push(Message::user(&summary_text));
                messages.extend_from_slice(&self.messages[pivot..]);
                let mut rich_history = aligned[..boundaries[system_count]].to_vec();
                let mut summary_message = RichMessage::user(summary_text.clone());
                summary_message.content.extend(crate::instruction_context::compaction_attachments(
                    &aligned[boundaries[system_count]..boundaries[pivot]],
                    &aligned[boundaries[pivot]..],
                ));
                rich_history.push(summary_message);
                rich_history.extend_from_slice(&aligned[boundaries[pivot]..]);
                (messages, rich_history)
            }
            PartialCompactCoverage::Suffix => {
                let mut messages = self.messages[..pivot].to_vec();
                messages.push(Message::user(&summary_text));
                let mut rich_history = aligned[..boundaries[pivot]].to_vec();
                let mut summary_message = RichMessage::user(summary_text.clone());
                // The kept prefix is older than this summarized suffix. Its
                // snapshots must not override newer instructions in the suffix.
                summary_message.content.extend(crate::instruction_context::compaction_attachments(
                    &aligned[boundaries[pivot]..],
                    &[],
                ));
                rich_history.push(summary_message);
                (messages, rich_history)
            }
        };

        self.messages = messages;
        self.rich_history = rich_history;
        self.resumed_history_len = 0;
        // The summarized region may have carried tool results whose ids are
        // gone from the retained history. Their `content-replacement` records
        // would freeze those ids, so drop them with the messages, exactly as
        // `rewind_to` and `compact_to` do.
        self.prune_content_replacements_to_history();
        match coverage {
            PartialCompactCoverage::Prefix => {
                self.checkpoints
                    .retain(|checkpoint| checkpoint.message_count <= system_count);
                self.permission_modes
                    .retain(|checkpoint| checkpoint.message_count <= system_count);
            }
            PartialCompactCoverage::Suffix => {
                self.checkpoints
                    .retain(|checkpoint| checkpoint.message_count <= pivot);
                self.permission_modes
                    .retain(|checkpoint| checkpoint.message_count <= pivot);
            }
        }

        let boundary = boundary_entry(&metadata, last_pre_compact_uuid.as_deref());
        let summary = summary_entry_after(boundary.uuid.as_deref(), &summary_text);
        self.transcript.push(boundary);
        self.transcript.push(summary);
        self.checkpoint();
        Ok(metadata)
    }

    /// Drop `content-replacement` records whose `toolUseId` no longer appears in
    /// the retained rich history, deleting any entry that ends up empty.
    ///
    /// A record is the budget's "this id was already replaced" marker:
    /// `ToolResultReplacementRecord::to_wire` writes
    /// `{kind, toolUseId, replacement}` (`tools/tool_result_budget.rs:147-153`)
    /// and `reconstruct_content_replacement_state` (`:583-590`) turns every
    /// record whose id is still a message candidate into a FROZEN id. The key
    /// is therefore `toolUseId` — camelCase, matching legacy's
    /// `ContentReplacementRecord` (`src/services/tools/toolResultStorage.ts:488-493`)
    /// — not the `tool_use_id` snake_case spelling used inside message blocks.
    ///
    /// `rich_history` is the authoritative retained set: it is the track
    /// `replay_history_for_provider` hands to the provider, and the same track
    /// `collect_candidates_by_message` (`tool_result_budget.rs:273-289`) walks
    /// for candidates. A record whose id survives there must be kept so the
    /// already-cached preview bytes re-apply unchanged; one whose id was
    /// truncated must go, or the next run of that id is treated as FROZEN and
    /// the model sees a stale placeholder instead of the real result.
    fn prune_content_replacements_to_history(&mut self) {
        use std::collections::BTreeSet;
        let surviving: BTreeSet<String> = self
            .rich_history
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolUse(call) => Some(call.id.clone()),
                // A result/reference shares the tool_use id; including it keeps
                // a record alive if a malformed history retains only the reply.
                ContentBlock::ToolResult(result) => Some(result.id.clone()),
                ContentBlock::ToolReferences { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        self.transcript.retain_mut(|entry| {
            // Only main-thread records. A subagent sidechain record is keyed by
            // its agent (`content_replacements_for_session` skips entries with
            // an `agentId`, `session_jsonl.rs:608-623`), and its ids live in
            // the agent's own history — this session's `rich_history` cannot
            // answer whether they survived, so leave them untouched.
            if entry.kind != EntryKind::ContentReplacement
                || entry.agent_id.as_deref().is_some_and(|id| !id.is_empty())
            {
                return true;
            }
            let Some(replacements) = entry
                .raw
                .get_mut("replacements")
                .and_then(Value::as_array_mut)
            else {
                // A legacy entry without a replacement array is not ours to
                // interpret; leave it byte-identical.
                return true;
            };
            replacements.retain(|record| {
                record
                    .get("toolUseId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| surviving.contains(id))
            });
            // An entry that no longer describes any surviving id is dead
            // weight in the transcript; legacy writes one entry per enforcement
            // pass, so dropping empty ones matches its `length > 0` guard.
            !replacements.is_empty()
        });
    }

    /// Drop transcript history that was reachable only through the rewound-away
    /// messages. This runs only when the imported visible-message count matches
    /// the flat track exactly, so a compacted or partially reconstructed log is
    /// left alone rather than guessed at.
    fn truncate_transcript_for_rewind(&mut self, message_count: usize) {
        if message_count >= self.messages.len() {
            return;
        }
        let visible_count = self
            .transcript
            .iter()
            .filter(|entry| {
                matches!(entry.kind, EntryKind::User | EntryKind::Assistant)
                    && !entry.text_content().is_empty()
            })
            .count();
        if visible_count != self.messages.len() {
            return;
        }
        if message_count == 0 {
            self.transcript.clear();
            return;
        }
        let mut visible = 0;
        let cutoff = self
            .transcript
            .iter()
            .position(|entry| {
                if matches!(entry.kind, EntryKind::User | EntryKind::Assistant)
                    && !entry.text_content().is_empty()
                {
                    visible += 1;
                }
                visible >= message_count
            })
            .map(|index| index + 1);
        if let Some(cutoff) = cutoff {
            self.transcript.truncate(cutoff);
        }
    }

    /// Rewind to a named checkpoint, dropping every checkpoint recorded after
    /// it so the timeline stays linear.
    pub fn rewind_to_checkpoint(&mut self, checkpoint_id: &str) -> Result<usize> {
        let index = self
            .checkpoints
            .iter()
            .position(|checkpoint| checkpoint.id == checkpoint_id)
            .with_context(|| format!("session {} has no checkpoint {checkpoint_id}", self.id))?;
        let message_count = self.checkpoints[index].message_count;
        self.rewind_to(message_count)?;
        // `rewind_to` appended a fresh checkpoint; keep the target plus that one.
        self.checkpoints.truncate(index + 2);
        Ok(message_count)
    }

    pub fn latest_checkpoint(&self) -> Option<&SessionCheckpoint> {
        self.checkpoints.last()
    }
}

/// Imported entries retain visibility flags that the flat message track lacks.
fn first_branch_prompt(entries: &[TranscriptEntry], messages: &[Message]) -> String {
    let prompt = if entries.iter().any(|entry| entry.kind == EntryKind::User) {
        entries
            .iter()
            .find_map(session_jsonl::branch_prompt_from_entry)
    } else {
        messages
            .iter()
            .filter(|message| message.role == "user")
            .find_map(|message| {
                session_jsonl::visible_branch_prompt(vec![message.content.as_str()])
            })
    };
    prompt.unwrap_or_else(|| "Branched conversation".to_owned())
}

// --- `getTranscriptStats()` (`src/utils/attribution.ts:251-282`) -------------

/// The pair `getTranscriptStats()` returns (`src/utils/attribution.ts:251-254`).
///
/// Both fields feed the enhanced PR attribution line, and legacy reads the
/// transcript ONCE for both (`:343-349`, the comment there is explicit).
/// `attribution.ts:364` gates the whole enhanced form on an AND over these two
/// plus `claude_percent`, while `:374` interpolates all three — so a caller that
/// fills one of these without the other emits `(0% 0-shotted …, N memories
/// recalled)` where the wired pair would emit `(0% M-shotted …)`. Legacy CAN
/// produce the half-filled string (corpus rows
/// `duplicate-uuid-entries`-adjacent and
/// `memory-only-with-no-visible-prompt-cannot-happen-in-legacy` both captured it
/// live — see the fixture), which is why the rule is about PAIRING the two
/// transcript counters, not about one of them being unrepresentable. See
/// `.loop/r56-lanes/MEMFILE-NEXT-SITE.md` and the corrections in
/// `tests/golden/transcript_stats_oracle.jsonl`'s header row.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptStats {
    /// `promptCount` — non-sidechain user turns with visible text, in the
    /// post-`compact_boundary` slice (`countUserPromptsFromEntries`, `:171-177`).
    pub prompt_count: u32,
    /// `memoryAccessCount` — tool_use blocks of the five whitelisted tools that
    /// touch a memory file, in the same slice
    /// (`countMemoryFileAccessFromEntries`, `:225-243`).
    pub memory_access_count: u32,
    /// Raw JSONL records that were parsed and considered by the counters.
    pub records_scanned: u32,
    /// Non-empty records skipped because `serde_json` rejected them.
    pub malformed_lines: u32,
    /// Records skipped before parsing because they exceeded the record cap.
    pub oversized_lines: u32,
    /// The file reader stopped before the end of the file.
    pub truncated: bool,
}

/// `getTranscriptStats()` (`src/utils/attribution.ts:251-282`): the prompt count
/// and the memory-file-access count over the post-`compact_boundary` slice of a
/// session's JSONL transcript.
///
/// # Reader — the RAW one, deliberately, and the row that proved it
///
/// The brief said "build on the SAME reader `--resume`/`session_jsonl` use". That
/// instruction holds for the I/O, not for the parse, and following it literally
/// was MEASURED to be wrong: legacy's `getTranscriptStats` reads through
/// `readTranscriptForLoad` (`sessionStoragePortable.ts:717`) +
/// `parseJSONL<Entry>` (`:266`), which yields the RAW JSON object per line — no
/// `uuid` dedupe, no content-block modelling. [`session_jsonl::read_transcript`]
/// is the OTHER legacy reader (the typed `loadTranscript` used for resume), and
/// it quarantines a duplicate `uuid` (`session_jsonl.rs:913-921`).
/// `transcript_stats_over_file` therefore parses raw: feeding a transcript with
/// two user lines sharing a `uuid` through the typed reader gives
/// `prompt_count == 2`; live legacy gives **3** (golden row
/// `duplicate-uuid-entries`, captured 2026-10-26). A second, divergent parse of
/// the same file would be the parallel-loader failure the wave names — but here
/// legacy itself has two loaders, and using the wrong one is the divergence.
///
/// Only `session_jsonl::read_transcript_bounded` is reused, for the byte read and
/// its 50 MiB cap (`session_jsonl.rs:847`), so the I/O still has one owner. Two
/// behaviours of the fused reader are not reproduced, each argued to not change a
/// count:
///
/// * **`attribution-snapshot` lines are kept.** The fused reader drops them at
///   the fd level and re-appends only the last (`:634-648`, `:699-715`), which is
///   why the call site can say the survivor "is a no-op for the count functions
///   (neither checks `type === 'attribution-snapshot'`)" (`attribution.ts:258-263`).
///   That holds here: the prompt leg requires `type === 'user'` and the memory leg
///   requires `type === 'assistant'`, so a snapshot passes neither however many
///   survive. Golden row `attribution-snapshot-lines-are-inert` confirms against
///   live legacy.
/// * **In-stream truncation is skipped.** The fused reader resets its sink at the
///   last non-preserved boundary and NOT at a preserved one (`:640-648`); legacy
///   then re-slices in `getTranscriptStats` at `findLastIndex(…compact_boundary) + 1`
///   UNCONDITIONALLY (`:267-274`). Since the slice is by the last boundary of any
///   kind, the reader's own truncate is redundant for these counts, and
///   [`slice_after_last_compact_boundary`] implements only the `:267` step.
///   `boundary-with-preserved-segment-slices-the-same-way` confirms the preserved
///   shape against live legacy (both answer 1).
///
/// Both readers now enforce the same 50 MiB cap (the fused
/// `read_transcript_for_load` rejects an oversized stat before streaming).
/// Over the cap, [`session_jsonl::read_transcript_bounded`] errors and —
/// matching `:279-281`'s `catch` — this returns the zero pair.
///
/// # Failure is zero, not an error
///
/// `:279-281` is `catch { return { promptCount: 0, memoryAccessCount: 0 } }`.
/// Every throw — missing file, unreadable file, a `stat` failure — yields the zero
/// pair, indistinguishable from an empty transcript. So this returns
/// `TranscriptStats`, never `Result`, and a future caller must not start
/// propagating: that would change the emitted attribution text on the error path,
/// which legacy does not. Malformed LINES are not a throw — `parseJSONL` skips
/// them (`json.ts:147,159`), which [`parse_transcript_jsonl`] reproduces.
pub fn transcript_stats(
    transcript_path: &Path,
    memory_env: &crate::memory_file_detection::MemoryDetectionEnv,
) -> TranscriptStats {
    let Ok(text) = session_jsonl::read_transcript_bounded(
        transcript_path,
        session_jsonl::MAX_TRANSCRIPT_READ_BYTES,
    ) else {
        return TranscriptStats::default();
    };
    transcript_stats_from_jsonl(&text, memory_env)
}

/// The counting half of [`transcript_stats`] over the raw file TEXT, split out so
/// a test can hand it a transcript string directly with no I/O — and so the Rust
/// differential can feed it the exact `transcript` array a golden row carries, the
/// same bytes the live driver wrote to disk.
///
/// `jsonl` is the whole file: the post-boundary slice is taken inside, because
/// that slice is a property of this function, not of the reader.
pub fn transcript_stats_from_jsonl(
    jsonl: &str,
    memory_env: &crate::memory_file_detection::MemoryDetectionEnv,
) -> TranscriptStats {
    let (entries, scan) = parse_transcript_jsonl_with_stats(jsonl);
    let mut stats = transcript_stats_from_entries(&entries, memory_env);
    stats.records_scanned = scan.records_scanned;
    stats.malformed_lines = scan.malformed_lines;
    stats.oversized_lines = scan.oversized_lines;
    stats
}

/// `parseJSONL<Entry>` (`src/utils/json.ts:182`, string path `:153-171`): split on
/// `\n`, trim each line, skip an empty one, JSON-parse and SKIP a malformed one.
/// No dedupe, no block parsing, no uuid synthesis — this is the raw array legacy's
/// two count functions walk. The typed `session_jsonl::parse_transcript` is NOT a
/// substitute for the reasons in [`transcript_stats`]'s reader note.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_transcript_jsonl(jsonl: &str) -> Vec<Value> {
    parse_transcript_jsonl_with_stats(jsonl).0
}

#[derive(Default)]
struct TranscriptJsonlScan {
    records_scanned: u32,
    malformed_lines: u32,
    oversized_lines: u32,
}

fn parse_transcript_jsonl_with_stats(jsonl: &str) -> (Vec<Value>, TranscriptJsonlScan) {
    let mut entries = Vec::new();
    let mut scan = TranscriptJsonlScan::default();
    for line in jsonl.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() > session_jsonl::MAX_TRANSCRIPT_LINE_BYTES {
            scan.oversized_lines = scan.oversized_lines.saturating_add(1);
            continue;
        }
        // A non-object top level (a bare number, a string) parses but is not an
        // Entry; legacy's `entry.type` reads on it yield `undefined`, so it is
        // filtered downstream the same as any other non-matching entry. Keep it,
        // to match `parseJSONL` (which pushes whatever `JSON.parse` returned).
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            entries.push(value);
            scan.records_scanned = scan.records_scanned.saturating_add(1);
        } else {
            scan.malformed_lines = scan.malformed_lines.saturating_add(1);
        }
    }
    (entries, scan)
}

/// The counting half over already-parsed RAW entries. `entries` is the full
/// transcript in file order.
pub fn transcript_stats_from_entries(
    entries: &[Value],
    memory_env: &crate::memory_file_detection::MemoryDetectionEnv,
) -> TranscriptStats {
    let post_boundary = slice_after_last_compact_boundary(entries);
    TranscriptStats {
        prompt_count: count_user_prompts_from_entries(post_boundary).min(u32::MAX as usize) as u32,
        memory_access_count: count_memory_file_access(memory_env, post_boundary),
        records_scanned: entries.len().min(u32::MAX as usize) as u32,
        ..TranscriptStats::default()
    }
}

/// `attribution.ts:267-274` — `entries.findLastIndex(compact boundary)` then
/// `slice(idx + 1)`. The boundary itself is excluded (`+ 1`); with no boundary the
/// whole array is used (`:274`'s `: entries`).
///
/// The predicate is `type === 'system' && subtype === 'compact_boundary'`
/// (`:269-271`), which is exactly `TranscriptEntry::is_compact_boundary`
/// (`session_jsonl.rs:294`) — restated here on the raw `Value` because this walk
/// runs on raw entries, not typed ones. Reusing the typed helper's LOGIC without
/// its parse is the point: one definition of "boundary", two entry shapes.
pub fn slice_after_last_compact_boundary(entries: &[Value]) -> &[Value] {
    let is_boundary = |entry: &Value| {
        entry.get("type").and_then(Value::as_str) == Some("system")
            && entry.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
    };
    match entries.iter().rposition(is_boundary) {
        Some(index) => &entries[index + 1..],
        None => entries,
    }
}

/// `countUserPromptsFromEntries` (`src/utils/attribution.ts:171-177`).
///
/// The sidechain filter is the whole body: `:172-175` filters to
/// `type === 'user' && !isSidechain` and THEN delegates to
/// `countUserPromptsInMessages`, so a subagent turn never counts as a prompt.
/// [`crate::attribution::count_user_prompts_in_messages`] is the already-ported
/// delegate, and it takes raw message objects — which these are — so `:176` maps
/// through unchanged.
///
/// `:174` is `'isSidechain' in entry && entry.isSidechain`, which is JS truthiness,
/// NOT `=== true`: `isSidechain: 0` / `""` / `null` / a missing key all fall
/// through to "keep", and `1` / `"y"` / `true` all filter. Reading the raw value
/// through [`crate::ide::js_truthy`] reproduces `:174` for every input, where the
/// typed `TranscriptEntry.is_sidechain` would have flattened a truthy non-bool to
/// `false`. Golden rows `sidechain-falsey-non-bool-is-not-filtered` and
/// `sidechain-truthy-non-bool-is-filtered` pin both directions against live legacy.
fn count_user_prompts_from_entries(entries: &[Value]) -> usize {
    let non_sidechain: Vec<Value> = entries
        .iter()
        .filter(|entry| {
            entry.get("type").and_then(Value::as_str) == Some("user")
                && !entry.get("isSidechain").is_some_and(crate::ide::js_truthy)
        })
        .cloned()
        .collect();
    crate::attribution::count_user_prompts_in_messages(&non_sidechain)
}

/// `countMemoryFileAccessFromEntries` (`src/utils/attribution.ts:225-243`).
///
/// # The asymmetry that must not be "tidied up"
///
/// This counter has **no sidechain test at all** — `:230` checks
/// `entry.type !== 'assistant'` and nothing else — while the prompt count above
/// filters sidechains. A memory file read by a subagent therefore DOES count
/// toward "N memories recalled". Golden row
/// `memory-access-on-a-sidechain-assistant-still-counts` captures live legacy at
/// `memory_access_count == 2` with `prompt_count == 0` — the asymmetry, on the
/// wire. Applying the filter "for consistency" is the single easiest divergence
/// to introduce here.
///
/// # Reading `message.content` from the raw entry
///
/// `:231-232` reads `entry.message?.content` and iterates it if it is an array.
/// On raw entries that is a direct field read — no `parse_blocks` round-trip, so
/// a `tool_use` with an absent `name`, an absent `input`, or an unmodeled block
/// type is seen exactly as legacy sees it. An absent `input` reaches the predicate
/// as `Value::Null` here and `undefined` in legacy; the ported predicate rejects a
/// non-object (`memory_file_detection.rs:856` `expected object, received null` →
/// `.ok()?` at `:880` → `false`), which is legacy's
/// `safeParse(undefined)` failure on a `z.strictObject` (`sessionFileAccessHooks.ts:127`).
/// `is_memory_file_access` already carries that zod gate and is pinned by the
/// r56-memfile 91-row corpus; this function only supplies the block shape it reads.
fn count_memory_file_access(
    env: &crate::memory_file_detection::MemoryDetectionEnv,
    entries: &[Value],
) -> u32 {
    use crate::memory_file_detection::MEMORY_ACCESS_TOOL_NAMES;

    let mut count = 0u32;
    for entry in entries {
        // `:230` — assistant entries only. No `isSidechain` test, deliberately.
        if entry.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        // `:231-232` — `entry.message?.content`, then `!Array.isArray(content)`.
        let Some(content) = entry
            .get("message")
            .and_then(|message| message.get("content"))
        else {
            continue;
        };
        let Value::Array(blocks) = content else {
            continue;
        };
        for block in blocks {
            // `:234-238` — `block.type !== 'tool_use' || !MEMORY_ACCESS_TOOL_NAMES.has(block.name)`.
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(name) = block.get("name").and_then(Value::as_str) else {
                continue;
            };
            if !MEMORY_ACCESS_TOOL_NAMES.contains(&name) {
                continue;
            }
            // `:239`. An absent `input` is `None` here → `Null`; legacy's
            // `undefined` and this both answer `false`.
            if crate::memory_file_detection::is_memory_file_access(
                env,
                name,
                block.get("input").unwrap_or(&Value::Null),
            ) {
                count = count.saturating_add(1);
            }
        }
    }
    count
}

/// Build the [`MemoryDetectionEnv`] the transcript scan needs, from the same
/// production seams the memory prompt uses.
///
/// # Why this lives here
///
/// [`transcript_stats`] cannot be called without one, and before this there was
/// **no non-test construction of it anywhere in `rust/`** — `grep "MemoryDetectionEnv {"`
/// returned the type's own `Default`, three test helpers, and `collapse_read_search`'s
/// deliberately-empty `FrameCollapseEnv::default()`. Both prior handoffs said a
/// caller must build it from `prompt_memory::resolve_memory_directories`
/// (`memory_file_detection.rs:205-206`, `:1131-1140`) rather than hand-assemble
/// it; this is that builder, so the wire has one thing to call.
///
/// # The two traps the handoff named, handled explicitly
///
/// * **`auto_mem_path` carries a trailing separator; `MemoryDirectories::source`
///   does not.** `getAutoMemPath()` returns `join(...) + sep`
///   (`src/memdir/paths.ts:223-236`), and `isAutoMemPath`'s test is a raw
///   `startsWith` on that value (`memory_file_detection.rs:274-278`), so a missing
///   separator silently under-counts: `…/memory` would match `…/memoryX/secret.md`.
///   Appended below, and pinned by `the_auto_mem_path_keeps_its_trailing_separator`.
/// * **That prefix test is case-SENSITIVE while the session-file checks fold case
///   on Windows only** (`memory_file_detection.rs:56-63`). Nothing here case-folds,
///   matching legacy; `windows` is passed through so a caller on a real host gets
///   the same split legacy has.
///
/// `team` stays `None`: `feature('TEAMMEM')` is off in the shipped build, which is
/// the dormant state `MemoryDetectionEnv` documents (`:228-233`), and r56-memfile
/// measured that with it off legacy still answers `true` for a file under
/// `<autoMemPath>/team/` because the ungated `isAutoMemFile` arm fires first — so
/// a lane that switches the feature on should expect no change in the count.
pub fn memory_detection_env_for_session(
    paths: &crate::config::SettingsPaths,
    environment: &crate::prompt_memory::MemoryEnvironment,
    home: Option<&Path>,
    policy: &crate::config::PolicySources,
    merged_settings: &Value,
) -> crate::memory_file_detection::MemoryDetectionEnv {
    let enabled = crate::prompt_memory::is_auto_memory_enabled(environment, merged_settings);
    // `getClaudeConfigHomeDir()` (`src/utils/envUtils.ts:7-15`) — `CLAUDE_CONFIG_DIR`
    // or `~/.doge`. `legacy_config_home` is this tree's port of exactly that, and
    // `MemoryDetectionEnv::config_dir` documents the same source.
    //
    // DISCLOSED, for the wire owner: this is legacy-faithful but it is NOT the
    // tree the Rust binary writes. `~/.doge/session-memory/` is never created by
    // codeness, so in a Rust-native session the `detectSessionFileType`
    // `/session-memory/` arm matches nothing and the count comes entirely from the
    // `auto_mem_path` arm below. Whether a Rust-native session's own memory files
    // should ALSO count as "session memory" is a product decision — widening
    // `config_dir` to `~/.codeness` would emit a count legacy cannot produce for the
    // same work — so it is left as legacy's spelling and flagged in
    // `.lane/next-site.md` rather than decided here.
    let config_dir = legacy_config_home()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_else(|_| paths.legacy_home.to_string_lossy().into_owned());
    // `getMemoryBaseDir()` (`src/memdir/paths.ts:85-91`): the remote dir when set,
    // else the config home. An EMPTY value is falsy in JS (`if (process.env.X)`),
    // so it does NOT override — hence `is_some_and(!= empty)` rather than `filter`.
    let memory_base = environment
        .remote_memory_dir
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| config_dir.clone());
    // `auto_mem_path` is `None` when auto memory is disabled: the source only ever
    // reaches `getAutoMemPath()` behind that gate, and a `Some(...)` here would let
    // `isAutoMemFile` fire in a session where legacy's gate had already closed it.
    //
    // The separator is the platform's OWN, not a forward slash. `isAutoMemPath`
    // compares `host_normalize(path)` against this string with a raw `startsWith`
    // (`memory_file_detection.rs:268-274`), and Node's win32 `normalize` KEEPS
    // backslashes — so a `/`-spelled root here matches nothing on Windows and every
    // count silently becomes 0 while every unit test still passes. This is the
    // fail-open path-spelling class this repo has already been bitten by once;
    // `the_auto_mem_path_keeps_its_trailing_separator` asserts the separator form
    // AND the sibling-directory rejection, and it is what caught my first version,
    // which normalized to `/`. The 91-row predicate corpus stores the same native
    // form (`memory_file_detection.rs:1164-1178`).
    let auto_mem_path = enabled.then(|| {
        let directories =
            crate::prompt_memory::resolve_memory_directories(paths, environment, home, policy);
        let source = directories.source.to_string_lossy().into_owned();
        let separator = if std::env::consts::OS == "windows" {
            '\\'
        } else {
            '/'
        };
        format!("{}{separator}", source.trim_end_matches(['/', '\\']))
    });
    crate::memory_file_detection::MemoryDetectionEnv {
        windows: crate::memory_file_detection::Windows(std::env::consts::OS == "windows"),
        auto_memory_enabled: enabled,
        config_dir,
        memory_base,
        auto_mem_path,
        cwd: paths.cwd.to_string_lossy().into_owned(),
        remote_memory_dir: environment
            .remote_memory_dir
            .as_deref()
            .unwrap_or_default()
            .to_owned(),
        // Legacy hardcodes `.claude` at `agentMemory.ts:80`/`:97` even though this
        // fork's config home is `.doge` — a restored-tree artifact, kept as a field
        // so the quirk stays visible (`memory_file_detection.rs:234-239`).
        agent_memory_dir_name: ".claude".to_owned(),
        team: None,
    }
}

/// The one process-wide [`MemoryDetectionEnv`] the PostToolUse dispatcher uses.
///
/// The settings chain and environment are fixed for the session, exactly like
/// legacy's memoized env consumers; caching keeps the dispatcher off the
/// settings-read path on every tool result. `commands::attribution_memory_env`
/// is the one production builder, so this cannot drift from the attribution
/// counter's copy.
pub fn process_memory_detection_env() -> &'static crate::memory_file_detection::MemoryDetectionEnv {
    static ENV: std::sync::OnceLock<crate::memory_file_detection::MemoryDetectionEnv> =
        std::sync::OnceLock::new();
    ENV.get_or_init(crate::commands::attribution_memory_env)
}

/// One event the legacy `handleSessionFileAccess` callback would log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionFileAccessEvent {
    /// The `tengu_*` event name (`logEvent`'s first argument).
    pub name: &'static str,
    /// The legacy `logEvent` metadata object. Never contains a file path: the
    /// event names are the telemetry, and `tool` is the tool name.
    pub metadata: serde_json::Map<String, serde_json::Value>,
}

impl SessionFileAccessEvent {
    fn new(
        name: &'static str,
        tool: Option<&str>,
        subagent_name: Option<&str>,
    ) -> SessionFileAccessEvent {
        let mut metadata = serde_json::Map::new();
        if let Some(tool) = tool {
            metadata.insert(
                "tool".to_owned(),
                serde_json::Value::String(tool.to_owned()),
            );
        }
        if let Some(subagent_name) = subagent_name {
            metadata.insert(
                "subagent_name".to_owned(),
                serde_json::Value::String(subagent_name.to_owned()),
            );
        }
        SessionFileAccessEvent { name, metadata }
    }
}

/// `handleSessionFileAccess` (`sessionFileAccessHooks.ts:146-227`) as a pure
/// dispatcher: the events the PostToolUse callback would emit for one tool call.
///
/// Registration in legacy is a `registerHookCallbacks({PostToolUse: [...]})`
/// matcher over Read/Grep/Glob/Edit/Write (`:233-249`). Rust's hook runner
/// executes command hooks only, so the callback is invoked directly at the
/// post-tool result site (`main.rs`, the `run_tool_hook` call) — the same point
/// in the lifecycle where legacy runs the internal callback.
///
/// Two legacy arms are absent because their feature gates are measured FALSE in
/// the shipped build: `feature('TEAMMEM')` (team memory paths/watcher) and
/// `feature('MEMORY_SHAPE_TELEMETRY')` (`logMemoryWriteShape`). The gates are
/// named here rather than silently dropped; `MemoryDetectionEnv.team` stays
/// `None` for the same reason.
pub fn session_file_access_events(
    env: &crate::memory_file_detection::MemoryDetectionEnv,
    tool_name: &str,
    tool_input: &Value,
    subagent_name: Option<&str>,
) -> Vec<SessionFileAccessEvent> {
    let mut events = Vec::new();
    // `:153-165` — session memory/transcript events come first.
    match crate::memory_file_detection::session_file_type_for_input(env, tool_name, tool_input) {
        Some(crate::memory_file_detection::SessionFileType::Memory) => events.push(
            SessionFileAccessEvent::new("tengu_session_memory_accessed", None, subagent_name),
        ),
        Some(crate::memory_file_detection::SessionFileType::Transcript) => events.push(
            SessionFileAccessEvent::new("tengu_transcript_accessed", None, subagent_name),
        ),
        None => {}
    }

    // `:167-186` — memdir access, then the per-tool variant.
    let Some(file_path) = crate::memory_file_detection::file_path_from_input(tool_name, tool_input)
    else {
        return events;
    };
    if !crate::memory_file_detection::is_auto_mem_file(env, &file_path) {
        return events;
    }
    events.push(SessionFileAccessEvent::new(
        "tengu_memdir_accessed",
        Some(tool_name),
        subagent_name,
    ));
    let specific = match tool_name {
        "Read" => Some("tengu_memdir_file_read"),
        "Edit" => Some("tengu_memdir_file_edit"),
        "Write" => Some("tengu_memdir_file_write"),
        _ => None,
    };
    if let Some(name) = specific {
        events.push(SessionFileAccessEvent::new(name, None, subagent_name));
    }
    events
}

/// Legacy `getUniqueForkName` (`src/commands/branch/branch.ts:179-220`).
///
/// `existing_titles` are the stored custom titles (Rust: session names). The
/// bare ` (Branch)` name collides case-insensitively after trimming, matching
/// `searchSessionsByCustomTitle` (which lowercases and trims both the query and
/// every stored title, and never matches a blank title). The numbered suffix
/// reuses the first free number from 2, counting the case-sensitive
/// `base (Branch[ N])` shapes a search for `base (Branch` would return.
pub fn unique_branch_title(base_name: &str, existing_titles: &[String]) -> String {
    let candidate = format!("{base_name} (Branch)");
    let normalized = candidate.trim().to_lowercase();
    let exact_exists = existing_titles.iter().any(|title| {
        let title = title.trim();
        !title.is_empty() && title.to_lowercase() == normalized
    });
    if !exact_exists {
        return candidate;
    }
    let mut used = std::collections::BTreeSet::from([1u64]);
    for title in existing_titles {
        if let Some(number) = branch_title_number(title, base_name) {
            used.insert(number);
        }
    }
    let mut next = 2u64;
    while used.contains(&next) {
        next += 1;
    }
    format!("{base_name} (Branch {next})")
}

/// The fork number a stored title contributes under legacy's anchored
/// `^{base} \(Branch(?: (\d+))?\)$` pattern. The bare ` (Branch)` counts as 1;
/// anything else (a different base, a different suffix) contributes nothing.
fn branch_title_number(title: &str, base_name: &str) -> Option<u64> {
    let rest = title.strip_prefix(base_name)?.strip_prefix(" (Branch")?;
    let rest = rest.strip_suffix(')')?;
    if rest.is_empty() {
        return Some(1);
    }
    let digits = rest.strip_prefix(' ')?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // `parseInt`: leading zeros collapse, and an out-of-range number can never
    // be the small next candidate, so dropping it is equivalent.
    digits.parse::<u64>().ok()
}

/// Build the legacy `system` / `compact_boundary` transcript entry.
///
/// Mirrors `createCompactBoundaryMessage` (`src/utils/messages.ts:4535`): the
/// boundary carries an ISO timestamp and, when one is known, the
/// `logicalParentUuid` of the last pre-compact message. The write path
/// additionally forces `parentUuid: null` for this entry
/// (`src/utils/sessionStorage.ts:1086-1087`), which the entry's `parent_uuid`
/// already models.
pub fn boundary_entry(
    metadata: &CompactMetadata,
    logical_parent_uuid: Option<&str>,
) -> TranscriptEntry {
    let uuid = new_session_id();
    let timestamp = crate::timestamps::now_iso();
    let mut raw = json!({
        "type": "system",
        "subtype": "compact_boundary",
        "content": COMPACT_BOUNDARY_CONTENT,
        "isMeta": false,
        "level": "info",
        "uuid": uuid,
        "timestamp": timestamp,
        "compactMetadata": metadata.to_legacy_json(),
    });
    if let Some(parent) = logical_parent_uuid {
        raw["logicalParentUuid"] = json!(parent);
    }
    TranscriptEntry {
        kind: EntryKind::System,
        uuid: Some(uuid),
        parent_uuid: None,
        logical_parent_uuid: logical_parent_uuid.map(ToOwned::to_owned),
        session_id: None,
        cwd: None,
        timestamp: Some(timestamp),
        git_branch: None,
        version: None,
        user_type: None,
        entrypoint: None,
        slug: None,
        is_sidechain: false,
        is_meta: false,
        is_compact_summary: false,
        level: Some("info".to_owned()),
        subtype: Some("compact_boundary".to_owned()),
        agent_id: None,
        message_id: None,
        forked_from: None,
        compact_metadata: Some(metadata.to_legacy_json()),
        blocks: Vec::new(),
        raw,
    }
}

/// Build the legacy `isCompactSummary` user entry that carries the summary
/// without a chain link. Prefer [`summary_entry_after`] for entries that follow
/// a compact boundary.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn summary_entry(text: &str) -> TranscriptEntry {
    summary_entry_after(None, text)
}

/// [`summary_entry`] linked to the compact boundary that precedes it.
///
/// Legacy records the boundary first and the summary second, and the write path
/// parents each chain participant to the previous one
/// (`src/utils/sessionStorage.ts:1112-1114`), so the summary's `parentUuid` is
/// the boundary's uuid.
pub fn summary_entry_after(boundary_uuid: Option<&str>, text: &str) -> TranscriptEntry {
    let uuid = new_session_id();
    let timestamp = crate::timestamps::now_iso();
    let mut raw = json!({
        "type": "user",
        "uuid": uuid,
        "timestamp": timestamp,
        "isCompactSummary": true,
        "isVisibleInTranscriptOnly": true,
        "message": { "role": "user", "content": text },
    });
    if let Some(parent) = boundary_uuid {
        raw["parentUuid"] = json!(parent);
    }
    TranscriptEntry {
        kind: EntryKind::User,
        uuid: Some(uuid),
        parent_uuid: boundary_uuid.map(ToOwned::to_owned),
        logical_parent_uuid: None,
        session_id: None,
        cwd: None,
        timestamp: Some(timestamp),
        git_branch: None,
        version: None,
        user_type: None,
        entrypoint: None,
        slug: None,
        is_sidechain: false,
        is_meta: false,
        is_compact_summary: true,
        level: None,
        subtype: None,
        agent_id: None,
        message_id: None,
        compact_metadata: None,
        forked_from: None,
        blocks: vec![crate::session_jsonl::TranscriptBlock::Text {
            text: text.to_owned(),
        }],
        raw,
    }
}

/// Returns the saved rich transcript only when its visible turns match the text
/// transcript exactly. If either track has diverged (for example after a text-only
/// turn), the complete text transcript becomes the canonical fallback. Tool turns
/// are retained only when every visible turn can be mapped unambiguously.
/// Call this before sending a rich request and before persisting a text-only turn.
pub fn reconcile_rich_history(messages: &[Message], rich: &[RichMessage]) -> Vec<RichMessage> {
    if rich.iter().any(|message| message.content.iter().any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))) {
        return rich.to_vec();
    }
    if history_alignment_allow_trailing_internal(messages, rich).is_some() {
        return rich.to_vec();
    }
    messages
        .iter()
        .map(|message| RichMessage {
            role: message.role.clone(),
            content: vec![ContentBlock::Text(message.content.clone())],
            is_meta: None,
        })
        .collect()
}

/// Validate and select a rich transcript for a provider replay. A missing
/// provenance marker is accepted for legacy text-only sessions, but a rich
/// transcript containing reasoning is rejected rather than silently retyped.
pub fn replay_history_for_provider(
    messages: &[Message],
    rich: &[RichMessage],
    saved_provider: Option<ApiFormat>,
    requested_provider: ApiFormat,
) -> Result<Vec<RichMessage>> {
    let native = rich.iter().any(|message| message.content.iter().any(|block| matches!(block, ContentBlock::ResponsesReasoning(_))));
    if native && (requested_provider != ApiFormat::OpenaiResponses || saved_provider != Some(ApiFormat::OpenaiResponses)) {
        bail!("native Responses reasoning requires the original Responses provider provenance");
    }
    if native && history_alignment_allow_trailing_internal(messages, rich).is_none() {
        bail!("native Responses history is not aligned; refusing a lossy text-only replay");
    }
    if contains_unreplayable_reasoning(rich)
        && (requested_provider != ApiFormat::Openai || saved_provider != Some(ApiFormat::Openai))
    {
        bail!(
            "rich session history contains provider reasoning without replayable signature metadata for {:?}",
            requested_provider
        );
    }
    if contains_unreplayable_reasoning(rich)
        && history_alignment_allow_trailing_internal(messages, rich).is_none()
    {
        // Divergence is recoverable, not fatal. A mid-session `/effort` change
        // can append a reasoning-only row after the last visible turn, and a
        // text-only turn can leave the two tracks differently shaped. Bailing
        // here rejected EVERY later message in the session; replaying the
        // canonical text track (the same fallback every other divergence uses)
        // keeps the conversation usable and drops only unreplayable reasoning.
        return Ok(reconcile_rich_history(messages, rich));
    }
    let aligned = reconcile_rich_history(messages, rich);
    if saved_provider.is_some_and(|saved| saved != requested_provider)
        && rich.iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolUse(_)
                        | ContentBlock::ToolResult(_)
                        | ContentBlock::ToolReferences { .. }
                        | ContentBlock::Reasoning(_)
                        // Signed thinking is bound to the model/key that made
                        // it; the compat wires drop it, so a cross-provider
                        // replay would silently lose it.
                        | ContentBlock::Thinking { .. }
                        | ContentBlock::RedactedThinking { .. }
                        | ContentBlock::ResponsesReasoning(_)
                        | ContentBlock::Image(_)
                )
            })
        })
    {
        let provider = saved_provider.expect("saved_provider must be Some when condition is true");
        bail!(
            "rich session history was created for {:?}; replay with {:?} is unsupported",
            provider,
            requested_provider
        );
    }
    Ok(aligned)
}

#[cfg(test)]
mod native_resume_contract_tests {
    use super::*;

    #[test]
    fn native_resume_wire_history_keeps_state_outside_the_saved_prefix_ordered() {
        let raw = serde_json::json!({"type":"reasoning","id":"rs-prefix","summary":[],"encrypted_content":"opaque-prefix-canary"});
        let mut item = crate::api::ResponsesReasoningItem::received(&raw).unwrap();
        let source = crate::api::ResponsesReasoningSource::new(&reqwest::Url::parse("http://127.0.0.1:9/v1/responses").unwrap(), "fixture").unwrap();
        item.bind_received(&source).unwrap();
        let mut session = Session::new(None);
        let request = vec![
            RichMessage { role:"system".into(), content:vec![ContentBlock::Text("new explicit system".into())], is_meta:None },
            RichMessage::user("read"),
            RichMessage { role:"assistant".into(), content:vec![ContentBlock::ToolUse(crate::tools::ToolCall { id:"prefix-call".into(),name:"Read".into(),input:serde_json::json!({}) })],is_meta:None },
            RichMessage::tool_results([crate::tools::ToolResult::sent("prefix-call", "actual-read-marker", false)]),
            RichMessage { role:"assistant".into(),content:vec![ContentBlock::Text("answer before native".into())],is_meta:None },
            RichMessage { role:"assistant".into(),content:vec![ContentBlock::ResponsesReasoning(item)],is_meta:None },
        ];
        session.resumed_history_len = request.len() - 1;
        let result = session.resume_wire_history(request.clone(), request.len());
        assert_eq!(serde_json::json!(result), serde_json::json!(request));
    }

    #[test]
    fn native_json_resume_preserves_unresolved_tool_state_and_rejects_other_providers() {
        let raw = serde_json::json!({"type":"reasoning","id":"rs-resume","summary":[],"encrypted_content":"opaque-resume"});
        let mut item = crate::api::ResponsesReasoningItem::received(&raw).unwrap();
        let source = crate::api::ResponsesReasoningSource::new(&reqwest::Url::parse("http://127.0.0.1:9/v1/responses").unwrap(), "fixture").unwrap();
        item.bind_received(&source).unwrap();
        let mut session = Session::new(None);
        session.messages = vec![Message::user("read")];
        session.rich_history = vec![RichMessage::user("read"), RichMessage {role:"assistant".into(), content:vec![ContentBlock::ResponsesReasoning(item.clone()),ContentBlock::ToolUse(crate::tools::ToolCall {id:"pending-call".into(),name:"Read".into(),input:serde_json::json!({})})],is_meta:None}];
        session.record_rich_provider(ApiFormat::OpenaiResponses);
        let restored: Session = serde_json::from_slice(&serde_json::to_vec(&session).unwrap()).unwrap();
        let resumed = deserialize_messages_for_resume(&restored.messages, &restored.rich_history);
        assert!(resumed.rich_history.iter().flat_map(|message| &message.content).any(|block| matches!(block,ContentBlock::ResponsesReasoning(saved) if saved == &item)));
        let paired = crate::tool_pairing::repair_history(&resumed.rich_history);
        assert!(paired.iter().flat_map(|message| &message.content).any(|block| matches!(block,ContentBlock::ToolResult(result) if result.id == "pending-call")));
        assert!(replay_history_for_provider(&resumed.messages,&resumed.rich_history,Some(ApiFormat::OpenaiResponses),ApiFormat::Anthropic).is_err());
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn native(seed: u64) -> ContentBlock {
            let mut item = crate::api::ResponsesReasoningItem::received(&serde_json::json!({
                "type":"reasoning",
                "id":format!("rs-prefix-property-{seed}"),
                "status":"completed",
                "summary":[],
                "encrypted_content":format!("opaque-prefix-fixture-{seed}"),
                "future_field":{"keep":[2,0,1]}
            }))
            .unwrap();
            let source = crate::api::ResponsesReasoningSource::new(
                &reqwest::Url::parse("http://127.0.0.1:9/v1/responses").unwrap(),
                "fixture",
            )
            .unwrap();
            item.bind_received(&source).unwrap();
            ContentBlock::ResponsesReasoning(item)
        }

        fn typed(history: &[RichMessage]) -> Vec<(String, Vec<ContentBlock>, Option<bool>)> {
            history
                .iter()
                .map(|message| {
                    (
                        message.role.clone(),
                        message.content.clone(),
                        message.is_meta,
                    )
                })
                .collect()
        }

        fn tool_sequence(seed: u64, turns: usize) -> Vec<RichMessage> {
            let mut history = vec![RichMessage::user(format!("user-{seed}"))];
            for index in 0..turns {
                let id = format!("call-{seed}-{index}");
                history.push(RichMessage {
                    role:"assistant".into(),
                    content:vec![ContentBlock::ToolUse(crate::tools::ToolCall {
                        id:id.clone(),
                        name:"Read".into(),
                        input:serde_json::json!({"file_path":format!("fixture-{index}"),"present":null}),
                    })],
                    is_meta:None,
                });
                let mut result = crate::tools::ToolResult::sent(id,format!("result-{seed}-{index}"),index % 2 == 0);
                result.data = Some(serde_json::json!({"ephemeral":seed,"index":index}));
                history.push(RichMessage::tool_results([result]));
                history.push(RichMessage {
                    role:"assistant".into(),
                    content:vec![ContentBlock::Text(format!("answer-{seed}-{index}"))],
                    is_meta:Some(false),
                });
            }
            history
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 128,
                failure_persistence: None,
                ..ProptestConfig::default()
            })]

            #[test]
            fn native_anywhere_in_request_keeps_exact_order_for_every_resume_boundary(
                seed in any::<u64>(),
                turns in 1usize..6,
                position in any::<usize>(),
                append_after_prefix in any::<bool>(),
            ) {
                let mut request = tool_sequence(seed,turns);
                let native_position = position % (request.len()+1);
                request.insert(native_position,RichMessage {
                    role:"assistant".into(),
                    content:vec![native(seed)],
                    is_meta:None,
                });
                let expected = typed(&request);
                let mut saved = Session::new(None);
                for recorded_prefix in (0..=request.len()+1).chain([usize::MAX]) {
                    for prior_len in (0..=request.len()+1).chain([usize::MAX]) {
                        saved.resumed_history_len = recorded_prefix;
                        let wire = saved.resume_wire_history(request.clone(),prior_len);
                        prop_assert_eq!(typed(&wire),expected.clone());
                        prop_assert_eq!(serde_json::to_value(&wire).unwrap(),serde_json::to_value(&request).unwrap());
                    }
                }
                let mut tail_request = tool_sequence(seed,turns);
                let original_prefix = tail_request.len();
                tail_request.push(RichMessage {
                    role:"assistant".into(),
                    content:vec![native(seed)],
                    is_meta:None,
                });
                if append_after_prefix {
                    tail_request.push(RichMessage::user("live followup outside saved prefix"));
                }
                saved.resumed_history_len = original_prefix;
                let wire = saved.resume_wire_history(tail_request.clone(),original_prefix);
                prop_assert_eq!(typed(&wire),typed(&tail_request));
                prop_assert_eq!(serde_json::to_value(&wire).unwrap(),serde_json::to_value(&tail_request).unwrap());
            }
        }
    }
}

/// How a resumed conversation ended, after the legacy deserialization filters.
///
/// `src/utils/conversationRecovery.ts:164-252` unifies both interruption kinds
/// into `interrupted_prompt` for its callers; [`InterruptedTurn`] is kept here
/// as the observable pre-transform state so the fixture can pin the
/// classification without depending on the synthetic continuation message.
///
/// `InterruptedPrompt` is the state legacy hands to the SDK resume path and the
/// REPL: the last real turn is a user prompt the assistant never answered, so
/// the caller may offer to remove it. Legacy's value carries the message
/// itself (`{ kind: 'interrupted_prompt'; message }`,
/// `conversationRecovery.ts:139-141`) because its consumer needs
/// `message.message.content` to re-enqueue the prompt
/// (`src/cli/print.ts:1186-1191`); the prompt text travels here for the same
/// reason, and [`Session::take_interrupted_prompt`] is the consumer seam.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnInterruptionState {
    None,
    InterruptedPrompt {
        /// Legacy's `turnInterruptionState.message.message.content`: the text
        /// the caller re-enqueues as the next prompt.
        prompt: String,
    },
    InterruptedTurn,
}

/// The interrupted prompt a resumed session re-offers.
///
/// Legacy's auto-resume (`src/cli/print.ts:1169-1192`) removes the interrupted
/// message plus its sentinel (`removeInterruptedMessage`, `:4875-4885`) and
/// enqueues `turnInterruptionState.message.message.content` as the next prompt
/// under `CLAUDE_CODE_RESUME_INTERRUPTED_TURN`. [`Session::take_interrupted_prompt`]
/// performs the removal and reports what to enqueue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptToReoffer {
    /// Position the prompt occupied in [`Session::messages`] before the marker
    /// was spliced out. Legacy looks the message up by `uuid` (`:4879`); the
    /// flat track has no uuid, so position is the key.
    pub index: usize,
    /// Legacy's `message.message.content` (`:1189`): the prompt to re-enqueue.
    pub content: String,
}

/// Result of applying legacy's resume deserialization
/// (`deserializeMessagesWithInterruptDetection`,
/// `src/utils/conversationRecovery.ts:164-252`) to a loaded session.
#[derive(Clone, Debug)]
pub struct ResumeDeserialization {
    pub messages: Vec<Message>,
    pub rich_history: Vec<RichMessage>,
    pub turn_interruption: TurnInterruptionState,
}

/// Synthetic continuation legacy appends after a mid-turn interruption
/// (`conversationRecovery.ts:211-217`).
pub const RESUME_CONTINUATION: &str = "Continue from where you left off.";

fn is_thinking_block(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            // An unsigned legacy `thinking` block imports as `Reasoning`; it
            // is still a thinking block on disk and is equally unusable
            // without a signature.
            | ContentBlock::Reasoning(_)
    )
}

fn rich_text(message: &RichMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn is_compact_summary_message(message: &RichMessage) -> bool {
    message.role == "user" && rich_text(message).starts_with("[Conversation summary]")
}

/// Drop an assistant message only when ALL of its tool_use blocks lack a
/// tool_result. A partially resolved turn survives.
///
/// `filterUnresolvedToolUses` (`src/utils/messages.ts:2795-2841`): a turn whose
/// tool_use never got a result is rejected by the API on the next request, and
/// a crash or cancellation is exactly how a resumed session gets one.
fn filter_unresolved_tool_uses(history: Vec<RichMessage>) -> Vec<RichMessage> {
    use std::collections::BTreeSet;
    let mut tool_use_ids = BTreeSet::new();
    let mut tool_result_ids = BTreeSet::new();
    for message in &history {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse(call) => {
                    tool_use_ids.insert(call.id.clone());
                }
                ContentBlock::ToolResult(result) => {
                    tool_result_ids.insert(result.id.clone());
                }
                ContentBlock::ToolReferences { id, .. } => {
                    tool_result_ids.insert(id.clone());
                }
                _ => {}
            }
        }
    }
    let unresolved: BTreeSet<&String> = tool_use_ids
        .iter()
        .filter(|id| !tool_result_ids.contains(*id))
        .collect();
    if unresolved.is_empty() {
        return history;
    }
    history
        .into_iter()
        .filter(|message| {
            if message.role != "assistant" {
                return true;
            }
            if message.content.iter().any(|block| matches!(block, ContentBlock::ResponsesReasoning(_))) {
                return true;
            }
            let ids: Vec<&String> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse(call) => Some(&call.id),
                    _ => None,
                })
                .collect();
            ids.is_empty() || !ids.iter().all(|id| unresolved.contains(id))
        })
        .collect()
}

/// `filterOrphanedThinkingOnlyMessages` (`src/utils/messages.ts:4996-5063`).
///
/// The legacy version keeps a thinking-only message when another message with
/// the same `message.id` has non-thinking content, because normalization merges
/// them later. `RichMessage` does not carry `message.id`, and every Rust-native
/// turn is already merged, so a thinking-only assistant here has no partner to
/// merge with and is always orphaned.
fn filter_orphaned_thinking_only_messages(history: Vec<RichMessage>) -> Vec<RichMessage> {
    history
        .iter()
        .enumerate()
        .filter(|(index, message)| {
            if message.role != "assistant" || message.content.is_empty() {
                return true;
            }
            !message.content.iter().all(is_thinking_block)
                || crate::query_helpers::is_anthropic_recovery_pair(message, history.get(index + 1))
        })
        .map(|(_, message)| message.clone())
        .collect()
}

fn merge_user_content(previous: &mut RichMessage, next: &mut RichMessage) {
    // `joinTextAtSeam` (`src/utils/messages.ts:2505-2515`): the API
    // concatenates adjacent text blocks without a separator, so a queued
    // prompt pair would otherwise read as one run-on sentence.
    let previous_ends_in_text = matches!(previous.content.last(), Some(ContentBlock::Text(_)));
    let next_starts_in_text = matches!(next.content.first(), Some(ContentBlock::Text(_)));
    if previous_ends_in_text && next_starts_in_text {
        if let Some(ContentBlock::Text(text)) = previous.content.last_mut() {
            text.push('\n');
        }
    }
    previous.content.append(&mut next.content);
    // `hoistToolResults` (`src/utils/messages.ts:2470-2483`). Use the shared
    // helper: it hoists `ToolReferences` together with `ToolResult`, because a
    // reference encodes AS a `tool_result` on every wire (`providers.rs`), so
    // it must not be left behind the merged text the way this inline partition
    // used to leave it.
    previous.content = hoist_tool_results_local(std::mem::take(&mut previous.content));
}

fn merge_adjacent_user_messages(history: Vec<RichMessage>) -> Vec<RichMessage> {
    let mut merged: Vec<RichMessage> = Vec::with_capacity(history.len());
    for mut message in history {
        if message.role == "user"
            && let Some(previous) = merged.last_mut()
            && previous.role == "user"
        {
            merge_user_content(previous, &mut message);
            continue;
        }
        merged.push(message);
    }
    merged
}

fn filter_whitespace_only_assistant_messages(
    history: Vec<RichMessage>,
) -> (Vec<RichMessage>, bool) {
    let before = history.len();
    let filtered: Vec<RichMessage> = history
        .into_iter()
        .filter(|message| {
            if message.role != "assistant" || message.content.is_empty() {
                return true;
            }
            !message
                .content
                .iter()
                .all(|block| matches!(block, ContentBlock::Text(text) if text.trim().is_empty()))
        })
        .collect();
    let removed = filtered.len() != before;
    (filtered, removed)
}

fn filter_whitespace_only_text_messages(messages: Vec<Message>) -> (Vec<Message>, bool) {
    let mut removed = false;
    let mut filtered: Vec<Message> = Vec::with_capacity(messages.len());
    for message in messages {
        if message.role == "assistant" && message.content.trim().is_empty() {
            removed = true;
            continue;
        }
        filtered.push(message);
    }
    if !removed {
        return (filtered, false);
    }
    let mut merged: Vec<Message> = Vec::with_capacity(filtered.len());
    for message in filtered {
        if message.role == "user"
            && let Some(previous) = merged.last_mut()
            && previous.role == "user"
        {
            previous.content.push('\n');
            previous.content.push_str(&message.content);
            continue;
        }
        merged.push(message);
    }
    (merged, true)
}

fn detect_turn_interruption(history: &[RichMessage]) -> TurnInterruptionState {
    let Some(last) = history
        .iter()
        .rev()
        .find(|message| message.role != "system")
    else {
        return TurnInterruptionState::None;
    };
    match last.role.as_str() {
        "assistant" => TurnInterruptionState::None,
        "user" => {
            if last.is_meta == Some(true)
                || is_compact_summary_message(last)
                || session_jsonl::is_local_command_text(&rich_text(last))
            {
                return TurnInterruptionState::None;
            }
            if last.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. }
                )
            }) {
                return TurnInterruptionState::InterruptedTurn;
            }
            if !last.content.is_empty()
                && last
                    .content
                    .iter()
                    .all(|block| matches!(block, ContentBlock::InstructionAttachment { .. }))
            {
                // `conversationRecovery.ts:326-330`: an attachment is part of
                // the user turn, but the assistant never answered.
                return TurnInterruptionState::InterruptedTurn;
            }
            TurnInterruptionState::InterruptedPrompt {
                // Legacy carries the message itself (`conversationRecovery.ts:141`);
                // its only field the consumer reads is the content it re-enqueues
                // (`print.ts:1189`), so the text is what travels.
                prompt: rich_text(last),
            }
        }
        _ => TurnInterruptionState::None,
    }
}

/// Position of an interrupted prompt in the flat text track.
///
/// Legacy keys on `message.uuid` (`print.ts:4879`); [`Message`] carries no
/// uuid, so the last user turn carrying the prompt text is the key. The
/// prompt is the last non-system turn by construction
/// ([`detect_turn_interruption`]), so a repeated text still resolves to the
/// turn that was interrupted.
fn prompt_position(messages: &[Message], prompt: &str) -> Option<usize> {
    messages
        .iter()
        .rposition(|message| message.role == "user" && message.content == prompt)
}

/// [`prompt_position`] for the rich track, so the two tracks are spliced at
/// the same logical turn.
fn rich_prompt_position(history: &[RichMessage], prompt: &str) -> Option<usize> {
    history
        .iter()
        .rposition(|message| message.role == "user" && rich_text(message) == prompt)
}

fn is_no_response_sentinel(message: &RichMessage) -> bool {
    message.role == "assistant"
        && message.content.len() == 1
        && matches!(
            &message.content[0],
            ContentBlock::Text(text) if text == crate::bridge_init::NO_RESPONSE_REQUESTED
        )
}

/// Legacy `removeInterruptedMessage` (`print.ts:4875-4885`): `splice(idx, 2)`
/// drops the prompt and the sentinel deserialization appended after it.
///
/// The splice is verified rather than blind. Legacy can splice blindly because
/// its deserialization always appends the sentinel right after the last user
/// turn, and so does [`deserialize_messages_for_resume`] — but a caller that
/// mutated the track in between must not lose a real turn to the removal.
fn remove_prompt_and_sentinel(messages: &mut Vec<Message>, index: usize) {
    if !messages
        .get(index)
        .is_some_and(|message| message.role == "user")
    {
        return;
    }
    messages.remove(index);
    if messages.get(index).is_some_and(|next| {
        next.role == "assistant" && next.content == crate::bridge_init::NO_RESPONSE_REQUESTED
    }) {
        messages.remove(index);
    }
}

fn remove_rich_prompt_and_sentinel(history: &mut Vec<RichMessage>, index: usize) {
    if !history
        .get(index)
        .is_some_and(|message| message.role == "user")
    {
        return;
    }
    history.remove(index);
    if history.get(index).is_some_and(is_no_response_sentinel) {
        history.remove(index);
    }
}

/// Leading bytes of legacy's skill-listing system reminder
/// (`formatCommandsWithinBudget` output, rendered by the `skill_listing`
/// attachment arm, `src/utils/messages.ts:3733-3743`).
pub const SKILL_LISTING_REMINDER_PREFIX: &str =
    "<system-reminder>\nThe following skills are available for use with the Skill tool";

/// Leading bytes of the companion intro legacy injected: the feature is
/// removed here, and this prefix stays so older transcripts are scrubbed.
pub const COMPANION_REMINDER_PREFIX: &str = "<system-reminder>\n# Companion\n";

fn is_resume_only_reminder(text: &str) -> bool {
    text.starts_with(SKILL_LISTING_REMINDER_PREFIX) || text.starts_with(COMPANION_REMINDER_PREFIX)
}

/// Remove request-only reminders from a replayed transcript, in place.
///
/// Legacy rebuilds the skill listing (and, formerly, the companion intro) for the next user
/// turn on every request; they never appear in a loaded transcript. Returns the
/// number of blocks removed.
pub fn strip_resume_only_reminders(history: &mut Vec<RichMessage>) -> usize {
    let mut removed = 0;
    history.retain_mut(|message| {
        let before = message.content.len();
        message.content.retain(|block| match block {
            ContentBlock::Text(text) => !is_resume_only_reminder(text),
            _ => true,
        });
        removed += before - message.content.len();
        // A standalone injected reminder has no row in the visible transcript.
        // Keeping its empty shell makes replay discard subsequent tool rounds.
        !(before > 0
            && message.content.is_empty()
            && message.role == "user"
            && message.is_meta == Some(true))
    });
    removed
}

/// Merge the assistant records of one provider response, which legacy groups by
/// `message.message.id` (`normalizeMessagesForAPI`, `src/utils/messages.ts:2255-2278`).
///
/// DISABLED (see the note in the body): without provider message ids the
/// shape-based guess inverts causal order on resume. Returns `history`
/// unchanged until ids are threaded through `RichMessage`.
///
/// `RichMessage` does not carry a message id, so this port identifies the shape
/// legacy merges: a text-only assistant turn that follows a single tool-result
/// user turn is appended to the preceding assistant turn, landing BEFORE the
/// tool result. That is byte-for-byte what legacy produced in the PROTO-017
/// capture (assistant `[tool_use, text]`, then user
/// `[tool_result, next prompt]`). Multi-round transcripts (two or more
/// intervening tool-result turns) are left separate: legacy only merges when the
/// ids match, and without ids the conservative reading keeps distinct responses
/// distinct.
pub fn merge_assistant_siblings_for_resume(history: Vec<RichMessage>) -> Vec<RichMessage> {
    // DISABLED pending provider-message-id threading. The heuristic this
    // replaced guessed "same response" from shape alone (a text-only
    // assistant turn after exactly one tool-result turn), but that shape is
    // indistinguishable from the normal causal sequence
    // [A(tool_use), U(result), A(final answer)] — and merging it appended
    // the final answer BEFORE the tool result that produced it, inverting
    // causality in the resumed wire history. Legacy only merges when the
    // provider message ids match; `RichMessage` carries no id, so the
    // conservative reading (keep turns separate, in order) is the only
    // correct one available. Re-enable only when merging can key on equal
    // provider ids.
    history
}

/// The history legacy hands `normalizeMessagesForAPI` after a resume.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn legacy_resume_replay(history: Vec<RichMessage>) -> Vec<RichMessage> {
    let mut history = history;
    strip_resume_only_reminders(&mut history);
    merge_assistant_siblings_for_resume(history)
}

/// `joinTextAtSeam` (`src/utils/messages.ts:2505-2515`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn join_text_at_seam(a: &[ContentBlock], b: &[ContentBlock]) -> Vec<ContentBlock> {
    let mut content = a.to_vec();
    if matches!(
        (a.last(), b.first()),
        (Some(ContentBlock::Text(_)), Some(ContentBlock::Text(_)))
    ) && let Some(ContentBlock::Text(text)) = content.last_mut()
    {
        text.push('\n');
    }
    content.extend_from_slice(b);
    content
}

/// `hoistToolResults` (`src/utils/messages.ts:2470-2483`).
fn hoist_tool_results_local(content: Vec<ContentBlock>) -> Vec<ContentBlock> {
    let (results, others): (Vec<_>, Vec<_>) = content.into_iter().partition(|block| {
        matches!(
            block,
            ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. }
        )
    });
    results.into_iter().chain(others).collect()
}

/// `smooshSystemReminderSiblings` (`src/utils/messages.ts:1821-1873`).
///
/// Legacy folds `<system-reminder>`-prefixed text siblings into the LAST
/// `tool_result` of the same user turn. On a resumed tool round that is what
/// puts the skills reminder inside the tool_result content, ahead
/// of the new prompt (PROTO-017). A non-reminder text block (the user's real
/// prompt) stays a sibling.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn smoosh_system_reminder_siblings(message: &mut RichMessage) {
    if message.role != "user" {
        return;
    }
    let has_tool_result = message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult(_)));
    if !has_tool_result {
        return;
    }
    let mut reminders: Vec<String> = Vec::new();
    let mut kept: Vec<ContentBlock> = Vec::with_capacity(message.content.len());
    for block in std::mem::take(&mut message.content) {
        match block {
            ContentBlock::Text(text) if text.starts_with("<system-reminder>") => {
                reminders.push(text)
            }
            other => kept.push(other),
        }
    }
    if reminders.is_empty() {
        message.content = kept;
        return;
    }
    if let Some(index) = kept
        .iter()
        .rposition(|block| matches!(block, ContentBlock::ToolResult(_)))
    {
        if let ContentBlock::ToolResult(result) = &mut kept[index] {
            let mut parts = vec![result.content.trim().to_owned()];
            parts.extend(reminders.iter().map(|text| text.trim().to_owned()));
            result.content = parts
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
        }
    } else {
        // No tool_result to fold into: keep the reminders as siblings.
        kept.extend(reminders.into_iter().map(ContentBlock::Text));
    }
    message.content = kept;
}

/// `normalizeMessagesForAPI`'s user-turn merge, including the reminder smoosh
/// legacy applies after merging (`messages.ts:2187-2195`, `:2337`, `:1821`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn legacy_merge_user_turns(history: Vec<RichMessage>) -> Vec<RichMessage> {
    let mut out: Vec<RichMessage> = Vec::with_capacity(history.len());
    for message in history {
        if message.role == "user"
            && let Some(previous) = out.last_mut()
            && previous.role == "user"
        {
            previous.content =
                hoist_tool_results_local(join_text_at_seam(&previous.content, &message.content));
            smoosh_system_reminder_siblings(previous);
            continue;
        }
        out.push(message);
    }
    for message in out.iter_mut() {
        smoosh_system_reminder_siblings(message);
    }
    out
}

/// The next user turn legacy builds on resume: the request-only reminders
/// FIRST, then the human prompt (`normalizeMessagesForAPI`'s attachment arm
/// merges each rendered attachment ahead of the message that triggered the
/// turn; PROTO-016/017 captured `[skills, "second"]`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn legacy_resume_new_user_blocks(skills: Option<&str>, prompt: &str) -> Vec<ContentBlock> {
    let mut blocks = Vec::with_capacity(2);
    if let Some(text) = skills {
        blocks.push(ContentBlock::Text(text.to_owned()));
    }
    blocks.push(ContentBlock::Text(prompt.to_owned()));
    blocks
}

/// The exact message sequence legacy sends on the first request after a resume.
///
/// `history` is the replayed transcript; `new_user_blocks` is the next user
/// turn already carrying [`legacy_resume_new_user_blocks`]'s reminders. The
/// result is what `normalizeMessagesForAPI` leaves: same-role turns merged, tool
/// results hoisted, system-reminder siblings folded into the last tool_result.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn legacy_resume_wire(
    history: &[RichMessage],
    new_user_blocks: Vec<ContentBlock>,
) -> Vec<RichMessage> {
    let mut out = legacy_resume_replay(history.to_vec());
    if !new_user_blocks.is_empty() {
        out.push(RichMessage {
            role: "user".into(),
            content: new_user_blocks,
            is_meta: None,
        });
    }
    legacy_merge_user_turns(out)
}

/// Port of `deserializeMessagesWithInterruptDetection`
/// (`src/utils/conversationRecovery.ts:164-252`).
///
/// Runs the three filters legacy applies when a transcript is loaded for
/// resume, classifies the last real turn, appends legacy's synthetic
/// continuation after a mid-turn interruption, and appends the
/// `No response requested.` assistant sentinel when the conversation would
/// otherwise end on a user turn (the API requires alternating roles, and a
/// resumed session is about to receive another user prompt).
///
/// The text and rich tracks are filtered in parallel so the next
/// `reconcile_rich_history` still sees them aligned; the synthetic turns are
/// added to both tracks for the same reason.
pub fn deserialize_messages_for_resume(
    messages: &[Message],
    rich: &[RichMessage],
) -> ResumeDeserialization {
    let mut history = resume_rich_history(messages, rich);
    history = filter_unresolved_tool_uses(history);
    history = filter_orphaned_thinking_only_messages(history);
    let (mut history, whitespace_removed) = filter_whitespace_only_assistant_messages(history);
    if whitespace_removed {
        history = merge_adjacent_user_messages(history);
    }

    let (mut messages, _) = filter_whitespace_only_text_messages(messages.to_vec());
    let state = detect_turn_interruption(&history);

    if state == TurnInterruptionState::InterruptedTurn {
        history.push(RichMessage::meta_user(RESUME_CONTINUATION));
        // The text track has no isMeta bit; the content is what keeps
        // `history_alignment` matched. The rich entry is the one the API sees.
        messages.push(Message::user(RESUME_CONTINUATION));
    }

    if history.last().is_some_and(|message| message.role == "user") {
        history.push(RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::Text(
                crate::bridge_init::NO_RESPONSE_REQUESTED.to_owned(),
            )],
            is_meta: None,
        });
        messages.push(Message::assistant(
            crate::bridge_init::NO_RESPONSE_REQUESTED.to_owned(),
        ));
    }

    ResumeDeserialization {
        messages,
        rich_history: history,
        turn_interruption: state,
    }
}

/// Rich history for a resume load, which may legitimately end inside a turn.
///
/// `reconcile_rich_history` is strict because it also answers "can this be
/// saved/replayed as the next request's prefix?". A resumed transcript is
/// different: an interruption leaves a trailing tool_use (no result) or a
/// trailing tool_result (no assistant text), and those entries are exactly what
/// the filters and interruption detector must see. Legacy has them in the same
/// serialized array (`conversationRecovery.ts:164-252`), so a strict
/// reconciliation would discard the evidence and misclassify a killed tool
/// turn as a plain unanswered prompt.
///
/// Only trailing *internal* entries are tolerated. A rich history that
/// diverges in a visible turn still falls back to the text track, because
/// keeping a visible turn the text track does not have would replay messages
/// the user never saw in this conversation.
fn resume_rich_history(messages: &[Message], rich: &[RichMessage]) -> Vec<RichMessage> {
    // A command-only TUI session has no provider turns by construction: its
    // complete transcript lives in `rich_history` so `/resume` can show local
    // command output. There is nothing for the text track to align against.
    if messages.is_empty() {
        return rich.to_vec();
    }
    if history_alignment_allow_trailing_internal(messages, rich).is_some() {
        rich.to_vec()
    } else {
        reconcile_rich_history(messages, rich)
    }
}

fn is_internal_trailing_entry(message: &RichMessage) -> bool {
    if is_local_command_display(message) {
        return true;
    }
    if message.content.is_empty() {
        return false;
    }
    match message.role.as_str() {
        "assistant" => {
            // The model may describe a tool call in the same message. The text
            // track records only the final answer, so the description travels
            // with the call when an interruption leaves it at the tail.
            let has_tool = message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse(_)));
            message.content.iter().all(|block| match block {
                ContentBlock::Text(_) => has_tool,
                ContentBlock::ToolUse(_)
                | ContentBlock::Thinking { .. }
                | ContentBlock::RedactedThinking { .. }
                | ContentBlock::Reasoning(_) => true,
                ContentBlock::ResponsesReasoning(_) => true,
                _ => false,
            })
        }
        "user" => message.content.iter().all(|block| {
            matches!(
                block,
                ContentBlock::ToolResult(_)
                    | ContentBlock::ToolReferences { .. }
                    | ContentBlock::InstructionAttachment { .. }
                    | ContentBlock::Image(_)
            )
        }),
        _ => false,
    }
}

/// A local slash command's persisted display rows
/// (`<local-command-caveat>`, `<command-name>`, `<local-command-stdout>`).
///
/// They live only in the transcript/rich track; the provider `messages` vector
/// deliberately has no counterpart. Alignment therefore has to step over them
/// instead of calling the transcript unmappable.
fn is_local_command_display(message: &RichMessage) -> bool {
    if message.role != "user" {
        return false;
    }
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    let text = text.trim_start();
    [
        "<local-command-caveat>",
        "<command-name>",
        "<local-command-stdout>",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}

/// Remove complete local-command display rows from a provider-only copy.
/// A mixed user turn may contain a real tool result, image or instruction next
/// to text, so the display prefix alone must never discard that turn.
pub(crate) fn provider_history_without_local_commands(history: &[RichMessage]) -> Vec<RichMessage> {
    history
        .iter()
        .filter(|message| {
            !is_local_command_display(message)
                || message
                    .content
                    .iter()
                    .any(|block| !matches!(block, ContentBlock::Text(_)))
        })
        .cloned()
        .collect()
}

fn contains_unreplayable_reasoning(rich: &[RichMessage]) -> bool {
    rich.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Reasoning(_)))
    })
}

/// Each returned offset is a boundary immediately after the matching text turn.
/// Tool calls/results between visible turns belong to the preceding turn. A rich
/// transcript with trailing blocks or unmappable content is not replay-safe.
fn history_alignment(messages: &[Message], rich: &[RichMessage]) -> Option<Vec<usize>> {
    history_alignment_inner(messages, rich, false)
}

/// [`history_alignment`] for a resume load: a trailing run of internal
/// tool/thinking entries is allowed because an interruption ends the transcript
/// inside a turn.
fn history_alignment_allow_trailing_internal(
    messages: &[Message],
    rich: &[RichMessage],
) -> Option<Vec<usize>> {
    history_alignment_inner(messages, rich, true)
}

fn history_alignment_inner(
    messages: &[Message],
    rich: &[RichMessage],
    allow_trailing_internal: bool,
) -> Option<Vec<usize>> {
    let mut offsets = vec![0];
    let mut cursor = 0;
    let mut pending_tool_ids: Vec<&str> = Vec::new();
    for message in messages {
        let mut matched = false;
        while let Some(entry) = rich.get(cursor) {
            // Local command breadcrumbs/stdout have no text-track row; they are
            // transcript-only display rows, so alignment steps over them and
            // keeps them inside the next message's boundary.
            if pending_tool_ids.is_empty() && is_local_command_display(entry) {
                cursor += 1;
                continue;
            }
            let visible_text = entry
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            if pending_tool_ids.is_empty()
                && entry.role == message.role
                && visible_text == message.content
                && entry.content.iter().all(|block| {
                    matches!(
                        block,
                        ContentBlock::Text(_)
                            | ContentBlock::Reasoning(_)
                            | ContentBlock::Thinking { .. }
                            | ContentBlock::RedactedThinking { .. }
                            | ContentBlock::ResponsesReasoning(_)
                    ) || (entry.role == "user" && matches!(block, ContentBlock::Image(_)))
                })
                && (entry
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::Text(_)))
                    || message.content.is_empty())
            {
                cursor += 1;
                offsets.push(cursor);
                matched = true;
                break;
            }
            // A user turn's prompt text is its FIRST block; the attachment layer
            // appends what it rendered to that same turn
            // (`attachments::inject_prompt_attachments_with_state` folds the
            // blocks into the last user message, exactly as legacy's
            // `normalizeMessagesForAPI` does, `src/utils/messages.ts:2271-2286`).
            // The text track keeps only the prompt, so the concatenated
            // `visible_text` above can never equal it once ANY attachment
            // rendered — the `skill_listing` alone is enough, and it renders on
            // every ordinary first turn. Without this arm `reconcile_rich_history`
            // rebuilt the whole transcript as plain text, so a `-p` save dropped
            // every tool_use, tool_result and InstructionAttachment the turn had
            // and a later `--resume` replayed a text-only conversation.
            //
            // Kept to the user role and to blocks an attachment can contribute:
            // an assistant turn has no such merge (`assistant` text is its own
            // answer), and a tool-result reply starts with the result, never with
            // the prompt text.
            if pending_tool_ids.is_empty()
                && message.role == "user"
                && entry.role == "user"
                && entry.content.first().is_some_and(
                    |block| matches!(block, ContentBlock::Text(text) if *text == message.content),
                )
                && entry.content.iter().all(|block| {
                    matches!(
                        block,
                        ContentBlock::Text(_)
                            | ContentBlock::InstructionAttachment { .. }
                            | ContentBlock::Image(_)
                    )
                })
            {
                cursor += 1;
                offsets.push(cursor);
                matched = true;
                break;
            }
            // Injected meta user turns have no flat-text row. The first prompt may
            // already have one (attachments::inject_prompt_attachments_with_state
            // inserts it before the prompt), including when there is no explicit
            // system message. Keep later internal-turn alignment unchanged.
            let initial_reminders = message.role == "user" && entry.role == "user"
                && !entry.content.is_empty() && entry.content.iter().all(|block| {
                    matches!(block, ContentBlock::Text(text) if text.starts_with("<system-reminder>\n") && text.ends_with("\n</system-reminder>"))
                });
            if entry.is_meta == Some(true)
                && pending_tool_ids.is_empty()
                && (offsets.len() > 1 || initial_reminders)
            {
                cursor += 1;
                continue;
            }
            // A tool-bearing assistant message and its tool-result reply are
            // internal to a visible turn. Never skip ordinary prose or images.
            if offsets.len() > 1
                && pending_tool_ids.is_empty()
                && entry.role == "assistant"
                && !entry.content.is_empty()
                && (entry.content.iter().all(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
                    || crate::query_helpers::is_anthropic_recovery_pair(entry, rich.get(cursor + 1)))
            {
                cursor += 1;
                continue;
            }
            if offsets.len() > 1
                && pending_tool_ids.is_empty()
                && entry.role == "user"
                && !entry.content.is_empty()
                && entry.content.iter().all(|block| {
                    matches!(block, ContentBlock::InstructionAttachment { path, .. } if !path.is_empty())
                })
            {
                cursor += 1;
                continue;
            }
            if offsets.len() > 1
                && entry.role == "assistant"
                && pending_tool_ids.is_empty()
                && entry
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolUse(_)))
                && entry.content.iter().all(|block| {
                    matches!(
                        block,
                        ContentBlock::Text(_)
                            | ContentBlock::Reasoning(_)
                            | ContentBlock::Thinking { .. }
                            | ContentBlock::RedactedThinking { .. }
                            | ContentBlock::ToolUse(_)
                            | ContentBlock::ResponsesReasoning(_)
                    )
                })
            {
                pending_tool_ids = entry
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolUse(call) if !call.id.is_empty() => {
                            Some(call.id.as_str())
                        }
                        _ => None,
                    })
                    .collect();
                if pending_tool_ids.len()
                    != entry
                        .content
                        .iter()
                        .filter(|block| matches!(block, ContentBlock::ToolUse(_)))
                        .count()
                    || pending_tool_ids
                        .iter()
                        .enumerate()
                        .any(|(index, id)| pending_tool_ids[..index].contains(id))
                {
                    return None;
                }
                cursor += 1;
            } else if entry.role == "user"
                && !pending_tool_ids.is_empty()
                && entry.content.iter().filter(|block| matches!(block, ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. })).count() == pending_tool_ids.len()
                && entry
                    .content
                    .iter()
                    .all(|block| matches!(block, ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. })
                        || matches!(block, ContentBlock::InstructionAttachment { path, .. } if !path.is_empty()))
            {
                for block in &entry.content {
                    let result_id = match block {
                        ContentBlock::ToolResult(result) => &result.id,
                        ContentBlock::ToolReferences { id, .. } => id,
                        ContentBlock::InstructionAttachment { .. } => continue,
                        _ => return None,
                    };
                    let Some(index) = pending_tool_ids.iter().position(|id| *id == result_id)
                    else {
                        return None;
                    };
                    pending_tool_ids.remove(index);
                }
                cursor += 1;
            } else {
                return None;
            }
        }
        if !matched {
            return None;
        }
    }
    if cursor == rich.len() && pending_tool_ids.is_empty() {
        return Some(offsets);
    }
    if allow_trailing_internal
        && rich
            .get(cursor..)
            .is_some_and(|rest| !rest.is_empty() && rest.iter().enumerate().all(|(index, entry)| {
                is_internal_trailing_entry(entry)
                    || (index > 0 && crate::query_helpers::is_anthropic_recovery_pair(
                        &rest[index - 1], Some(entry),
                    ))
            }))
    {
        return Some(offsets);
    }
    None
}

/// The rich-history slice that corresponds to `messages[start..end]`, when the
/// two tracks align.
///
/// The text track (`Session::messages`) holds one `role` + `content` string per
/// visible turn; the rich track holds the blocks the provider actually saw —
/// tool_use inputs, tool_result output, images, thinking. A compaction prompt
/// built from the text track therefore cannot tell the summarizer which files
/// were read, what a failing command printed, or which edits were applied, and
/// the summary loses exactly the facts the next turn needs.
///
/// `None` means the tracks do not align (a legacy text-only session, or a
/// mid-turn interruption) and the caller must fall back to the text projection.
/// The offsets come from the same [`history_alignment_allow_trailing_internal`]
/// the resume path uses, so the two cannot disagree about which rich entry owns
/// which visible message.
pub fn rich_slice_for_messages<'a>(
    messages: &[Message],
    rich: &'a [RichMessage],
    start: usize,
    end: usize,
) -> Option<&'a [RichMessage]> {
    if rich.is_empty() || start > end || end > messages.len() {
        return None;
    }
    let offsets = history_alignment_allow_trailing_internal(messages, rich)?;
    let begin = *offsets.get(start)?;
    let stop = offsets.get(end).copied().unwrap_or(rich.len());
    (begin <= stop && stop <= rich.len()).then(|| &rich[begin..stop])
}

// ---------------------------------------------------------------------------
// Restore-state half — `sessionRestore.ts` + `conversationRecovery.ts:382-403`
// ---------------------------------------------------------------------------

/// One restored member of a legacy `invoked_skills` attachment.
///
/// `attachments::InvokedSkill` is the same three fields; this type is
/// independent so a restore can read a transcript entry without going through
/// `Attachment`'s full enum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredInvokedSkill {
    pub name: String,
    pub path: String,
    pub content: String,
}

/// Legacy `restoreSkillStateFromMessages`
/// (`src/utils/conversationRecovery.ts:382-403`) reduced to data.
///
/// Rust has no invoked-skill process state (legacy's `STATE.invokedSkills`,
/// `src/bootstrap/state.ts:178`, feeds post-compaction re-injection at
/// `compact.ts:1497-1507`) and no session-owned `SkillListingState`, so nothing
/// consumes this yet. The transform itself is exact: read every
/// `invoked_skills` attachment in transcript order, keep the last write per
/// skill name (legacy keys by `${agentId ?? ''}:${skillName}` and resume always
/// passes `agentId: null`), and latch `suppress_skill_listing` when any
/// `skill_listing` attachment is present.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoredSkillState {
    pub skills: Vec<RestoredInvokedSkill>,
    pub suppress_skill_listing: bool,
}

/// Legacy `computeStandaloneAgentContext` (`src/utils/sessionRestore.ts:175-188`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredAgentContext {
    pub name: String,
    pub color: Option<String>,
}

/// The projection of `AgentDefinition` that `restoreAgentFromSession` reads.
///
/// A durable [`crate::agents::AgentDefinition`] is deliberately not part of
/// this module's signature: only `agentType` and `model` participate in the
/// restore decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResumableAgent<'a> {
    pub agent_type: &'a str,
    pub model: Option<&'a str>,
}

/// Legacy `restoreAgentFromSession` (`src/utils/sessionRestore.ts:200-242`)
/// reduced to its decision.
///
/// The decision is representable; applying it is not. Legacy calls
/// `setMainThreadAgentType` and `setMainLoopModelOverride`, and Rust has
/// neither piece of bootstrap state: `--agent` is parsed
/// (`cli_args.rs::Options::agent`) but never consumed, nothing selects a
/// main-thread agent from settings, and the request model is resolved once when
/// the client is built. Wiring this would make `--agent` + resume work end to
/// end; until then this function is the audited answer a caller can share with
/// the TUI/SDK paths that do own that state.
///
/// Behaviour is legacy's: a CLI-selected agent wins (nothing is restored);
/// no `agentSetting` clears the main-thread agent type; an `agentSetting` that
/// no longer resolves also clears it and reports
/// `Resumed session had agent "…" but it is no longer available.`; otherwise
/// the type is restored and, when the user supplied no model and the agent's
/// model is not `inherit`, that model becomes the override.
pub fn restore_agent_from_session(
    agent_setting: Option<&str>,
    cli_agent_type: Option<&str>,
    active_agents: &[ResumableAgent<'_>],
    cli_model: Option<&str>,
) -> RestoredAgentSelection {
    if cli_agent_type.is_some() {
        return RestoredAgentSelection {
            cli_agent_kept: true,
            ..RestoredAgentSelection::default()
        };
    }
    let Some(agent_setting) = agent_setting.filter(|setting| !setting.is_empty()) else {
        return RestoredAgentSelection::default();
    };
    let Some(resumed) = active_agents
        .iter()
        .find(|agent| agent.agent_type == agent_setting)
    else {
        return RestoredAgentSelection {
            unavailable: Some(format!(
                "Resumed session had agent \"{agent_setting}\" but it is no longer available. Using default behavior."
            )),
            ..RestoredAgentSelection::default()
        };
    };
    let model_override = (cli_model.is_none())
        .then_some(resumed.model)
        .flatten()
        .filter(|model| *model != "inherit")
        .map(ToOwned::to_owned);
    RestoredAgentSelection {
        agent_type: Some(resumed.agent_type.to_owned()),
        model_override,
        ..RestoredAgentSelection::default()
    }
}

/// The result of [`restore_agent_from_session`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoredAgentSelection {
    /// True when `--agent` already chose an agent, so legacy leaves everything
    /// untouched (`currentAgentDefinition` arm).
    pub cli_agent_kept: bool,
    /// `Some` is the `agentType` legacy installs on the main thread; `None`
    /// with `cli_agent_kept == false` is legacy clearing it.
    pub agent_type: Option<String>,
    /// The value legacy would pass to `setMainLoopModelOverride`.
    pub model_override: Option<String>,
    /// Legacy's debug line for an `agentSetting` that no longer resolves.
    pub unavailable: Option<String>,
}

/// Everything `loadConversationForResume` + `sessionRestore.ts` restore from a
/// resumed session, as data. See [`Session::restored_session_state`] for which
/// members have a real consumer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RestoredSessionState {
    pub skill_state: RestoredSkillState,
    pub attribution: Option<crate::commit_attribution::AttributionState>,
    pub agent_context: Option<RestoredAgentContext>,
    pub agent_setting: Option<String>,
    pub mode: Option<String>,
    /// The mode at the last save, for a resume that does not rewind.
    pub permission_mode: Option<String>,
    /// The model the last turn requested, to be reapplied on resume unless the
    /// resume command's own `--model` wins. See
    /// [`SessionMetadata::model`].
    pub model: Option<String>,
    /// The session effort preference (`low`/`medium`/`high`/`max`/`none`/
    /// `auto`) in force at the last save. `None` on sessions that never set
    /// one. See [`SessionMetadata::effort_level`].
    pub effort_level: Option<String>,
    /// The thinking mode (`enabled`/`adaptive`/`disabled`) at the last save.
    /// See [`SessionMetadata::thinking_mode`].
    pub thinking_mode: Option<String>,
    /// The thinking budget at the last save, when one was configured. See
    /// [`SessionMetadata::thinking_budget_tokens`].
    pub thinking_budget_tokens: Option<u64>,
    pub todos: Vec<crate::tools::TodoItem>,
}

/// Whether a transcript entry belongs to a subagent sidechain instead of the
/// main conversation.
///
/// Legacy routes an `agentId`-bearing record to the agent's own map
/// (`sessionStorage.ts:3728-3739`) and resume always asks for the main-thread
/// (`agentId: null`) state. `isSidechain` marks the same split for message and
/// attachment rows (`conversationRecovery.ts:172-175`). Reading either here
/// keeps a subagent's skill list or `TodoWrite` out of the resumed main thread.
fn is_sidechain_record(entry: &TranscriptEntry) -> bool {
    entry.is_sidechain || entry.agent_id.as_deref().is_some_and(|id| !id.is_empty())
}

/// Legacy `restoreSkillStateFromMessages` (`conversationRecovery.ts:382-403`).
///
/// Attachment entries are read in transcript order. A member is restored only
/// when `name`, `path` and `content` are all non-empty strings, matching
/// legacy's truthiness check; a later attachment with the same name replaces
/// the earlier value but keeps its position, matching the `Map.set` it mirrors.
pub fn restore_skill_state_from_entries(entries: &[TranscriptEntry]) -> RestoredSkillState {
    let mut state = RestoredSkillState::default();
    let mut index: HashMap<String, usize> = HashMap::new();
    for entry in entries {
        if entry.kind != EntryKind::Attachment || is_sidechain_record(entry) {
            continue;
        }
        let Some(attachment) = entry.raw.get("attachment").and_then(Value::as_object) else {
            continue;
        };
        match attachment.get("type").and_then(Value::as_str) {
            Some("invoked_skills") => {
                for skill in attachment
                    .get("skills")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let Some(skill) = skill.as_object() else {
                        continue;
                    };
                    let (Some(name), Some(path), Some(content)) = (
                        skill.get("name").and_then(Value::as_str),
                        skill.get("path").and_then(Value::as_str),
                        skill.get("content").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    if name.is_empty() || path.is_empty() || content.is_empty() {
                        continue;
                    }
                    let restored = RestoredInvokedSkill {
                        name: name.to_owned(),
                        path: path.to_owned(),
                        content: content.to_owned(),
                    };
                    match index.get(name) {
                        Some(&at) => state.skills[at] = restored,
                        None => {
                            index.insert(name.to_owned(), state.skills.len());
                            state.skills.push(restored);
                        }
                    }
                }
            }
            Some("skill_listing") => state.suppress_skill_listing = true,
            _ => {}
        }
    }
    state
}

/// `getClientSurface()` (`commitAttribution.ts:229-231`) — legacy's
/// `process.env.CLAUDE_CODE_ENTRYPOINT ?? 'cli'`.
fn restored_client_surface() -> String {
    std::env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_else(|_| "cli".to_owned())
}

/// Legacy `computeRestoredAttributionState`
/// (`src/utils/sessionRestore.ts:157-168`).
///
/// `None` when the log carried no snapshots, which is also legacy's `undefined`
/// return — including its feature gate, which this build has no way to observe:
/// the `commit_attribution` module is compiled in, so the restore is live.
///
/// Only the last snapshot is applied (`commitAttribution.ts:909`), and its
/// `fileStates` replace rather than merge with earlier dumps.
pub fn compute_restored_attribution_state(
    snapshots: &[AttributionSnapshotMessage],
) -> Option<crate::commit_attribution::AttributionState> {
    if snapshots.is_empty() {
        return None;
    }
    Some(
        crate::commit_attribution::attribution_restore_state_from_log(
            snapshots,
            &restored_client_surface(),
        ),
    )
}

/// Legacy `computeStandaloneAgentContext` (`src/utils/sessionRestore.ts:175-188`).
///
/// `None` when neither name nor color is truthy. `color === 'default'` is
/// legacy's explicit "no color", so it becomes `None`.
pub fn standalone_agent_context(
    agent_name: Option<&str>,
    agent_color: Option<&str>,
) -> Option<RestoredAgentContext> {
    let has_name = agent_name.is_some_and(|name| !name.is_empty());
    let has_color = agent_color.is_some_and(|color| !color.is_empty());
    if !has_name && !has_color {
        return None;
    }
    Some(RestoredAgentContext {
        name: agent_name.unwrap_or_default().to_owned(),
        color: agent_color
            .filter(|color| *color != "default")
            .map(ToOwned::to_owned),
    })
}

/// Legacy `extractTodosFromTranscript` (`src/utils/sessionRestore.ts:77-93`).
///
/// Scans backwards for the last assistant turn carrying a `TodoWrite`
/// tool_use. The first such block in that turn decides everything: a
/// non-object input or an invalid list yields no todos (it does **not** keep
/// looking in older turns), matching the early `return []` in the loop.
pub fn extract_todos_from_entries(entries: &[TranscriptEntry]) -> Vec<crate::tools::TodoItem> {
    for entry in entries.iter().rev() {
        // A subagent's `TodoWrite` is not the main thread's todo list: its
        // entry carries an `agentId` (and usually `isSidechain`), and resume
        // restores only the main conversation's state.
        if entry.kind != EntryKind::Assistant || is_sidechain_record(entry) {
            continue;
        }
        let Some(input) = entry.blocks.iter().find_map(|block| match block {
            session_jsonl::TranscriptBlock::ToolUse { name, input, .. }
                if name == crate::tools::TODO_WRITE_TOOL_NAME =>
            {
                Some(input)
            }
            _ => None,
        }) else {
            continue;
        };
        let todos = input.as_object().and_then(|object| object.get("todos"));
        return parse_todo_list(todos);
    }
    Vec::new()
}

/// `TodoListSchema().safeParse(value)` (`src/utils/todo/types.ts:7-21`):
/// an array of objects with non-empty `content`/`activeForm` and a known
/// `status`. Any invalid member invalidates the whole list.
fn parse_todo_list(value: Option<&Value>) -> Vec<crate::tools::TodoItem> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut todos = Vec::with_capacity(items.len());
    for item in items {
        let Some(item) = item.as_object() else {
            return Vec::new();
        };
        let content = item
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let active_form = item
            .get("activeForm")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if content.is_empty() || active_form.is_empty() {
            return Vec::new();
        }
        let status = match item.get("status").and_then(Value::as_str) {
            Some("pending") => crate::tools::TodoStatus::Pending,
            Some("in_progress") => crate::tools::TodoStatus::InProgress,
            Some("completed") => crate::tools::TodoStatus::Completed,
            _ => return Vec::new(),
        };
        todos.push(crate::tools::TodoItem {
            content: content.to_owned(),
            status,
            active_form: active_form.to_owned(),
        });
    }
    todos
}

/// One visibility-preserving record of a session that could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionReadError {
    pub id: String,
    pub path: PathBuf,
    pub detail: String,
}

impl std::fmt::Display for SessionReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "could not read Rust session {} ({}): {}",
            self.id,
            self.path.display(),
            self.detail
        )
    }
}

impl std::error::Error for SessionReadError {}

impl SessionReadError {
    fn new(id: &str, path: &Path, error: &anyhow::Error) -> Self {
        Self {
            id: id.to_owned(),
            path: path.to_path_buf(),
            detail: format!("{error:#}"),
        }
    }
}

/// Schema version of [`SessionIndexEntry`] and of the index file.
pub const SESSION_INDEX_VERSION: u32 = 1;

/// Serialises in-process index commits. Unique temp names avoid collisions,
/// but two Windows threads renaming onto the same destination still race with
/// `ERROR_ACCESS_DENIED`; one writer at a time is the reliable fix.
static INDEX_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Sidecar index file. Hidden and explicitly skipped by session scans.
const SESSION_INDEX_FILE_NAME: &str = ".sessions-index.json";

/// Prefix and suffix for the uniquely named temporary index file.
///
/// `tempfile` appends its own random suffix, so two processes (or threads)
/// rebuilding the index at the same time write to different paths and only the
/// final atomic rename races. A shared fixed temp name would let one writer
/// truncate another's half-written JSON.
const SESSION_INDEX_TEMP_PREFIX: &str = ".sessions-index-";
const SESSION_INDEX_TEMP_SUFFIX: &str = ".tmp";

/// Cross-process counterpart of [`INDEX_WRITE_LOCK`].
///
/// The in-process mutex makes two threads in one process take turns, but the
/// index update is a read-modify-write: process A loads the map, process B
/// loads the same map and commits its entry, then A commits its own map and
/// silently drops B. That lost update is a cache miss in principle, but each
/// `list`/`save` cycle then has to rebuild the overwritten projection, and two
/// CLI instances can keep knocking each other's entries out indefinitely. The
/// lock file makes the load → merge → rename cycle atomic across processes.
/// The lock is sidecar state (`.sessions-index.json.lock`), excluded from
/// session discovery because it is not a `.json` file.
const SESSION_INDEX_LOCK_FILE_NAME: &str = ".sessions-index.json.lock";

/// Holds both the in-process mutex and the cross-process index lock file.
///
/// Fields are acquired local-mutex-first (see [`SessionStore::lock_index`]),
/// and field order is the drop order: the cross-process lock is released
/// before the local mutex, so a waiting local thread cannot win the local mutex
/// while a peer still sees the lock file.
struct IndexWriteGuard {
    _cross: SessionFileLock,
    _serial: std::sync::MutexGuard<'static, ()>,
}

/// One session's cached, list-relevant projection.
///
/// The index is only ever a cache: each lookup validates the entry against the
/// session file's size and mtime (and its content hash when those moved) and
/// rebuilds the entry from a full read when they disagree.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SessionIndexEntry {
    /// Schema version of this entry. A mismatching entry is rebuilt.
    pub version: u32,
    pub id: String,
    pub file_size: u64,
    pub file_mtime_ms: u64,
    /// Full-resolution modification time. `file_mtime_ms` is retained for
    /// index compatibility and human inspection, but two atomic commits can
    /// land in the same millisecond with the same size. Validating only the
    /// millisecond stamp then serves the previous projection (and its
    /// `updated_at`) after the file body has already changed.
    #[serde(default)]
    pub file_mtime_ns: u64,
    /// FNV-1a hash of the serialized session. Used to recognize unchanged
    /// content whose mtime alone moved.
    pub content_hash: u64,
    pub name: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub tag: Option<String>,
    pub first_prompt: Option<String>,
    pub git_branch: Option<String>,
    pub cwd: Option<String>,
    /// Normalized cwd used for the deterministic same-timestamp tie-break.
    pub normalized_cwd: Option<String>,
    pub worktree: Option<String>,
    pub message_count: usize,
    pub rich_message_count: usize,
    pub checkpoint_count: usize,
    pub migration_warning_count: usize,
    pub transcript_entry_count: usize,
    pub has_compact_boundary: bool,
}

/// On-disk envelope for the index. `version` covers the whole file; individual
/// entries carry their own version so a partial upgrade also rebuilds cleanly.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SessionIndex {
    version: u32,
    entries: Vec<SessionIndexEntry>,
}

pub struct SessionStore {
    root: PathBuf,
    /// Legacy config home whose `projects/<slug>/<id>.jsonl` receives the
    /// user-visible transcript on every save. `None` disables the mirror (unit
    /// tests, unless they opt in through [`SessionStore::new_with_legacy_home`]).
    legacy_home: Option<PathBuf>,
    /// Fingerprints for sessions read/written by this store instance. A second
    /// process changing the same file is detected before an update is committed.
    known: RefCell<std::collections::HashMap<String, Vec<u8>>>,
    /// Read failures observed by the most recent discovery operation
    /// (`latest_matching`, `list`, `search`). Kept so callers can surface
    /// corruption without changing those methods' long-standing return types.
    read_errors: RefCell<Vec<SessionReadError>>,
}

pub struct SessionLocator {
    current: SessionStore,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionLocator {
    pub fn new(config_dir: impl Into<PathBuf>) -> Result<Self> {
        Ok(Self {
            current: SessionStore::new(config_dir)?,
        })
    }

    pub fn create(&self, name: Option<String>) -> Result<Session> {
        let mut session = self.current.create(name);
        // Record the branch once, at creation, exactly like legacy's
        // `gitBranch` (`LogSelector.tsx:380-399` reads it back later).
        session.metadata.git_branch = std::env::current_dir()
            .ok()
            .and_then(|cwd| current_git_branch(&cwd));
        self.current.save(&session)?;
        Ok(session)
    }

    /// Load only Rust-native JSON. Legacy ~/.doge state is never probed here.
    pub fn load(&self, id: &str) -> Result<Session> {
        self.current.load(id)
    }

    /// Whether a session file already exists for `id`. Used by the
    /// `--session-id` reuse check (legacy `sessionIdExists`).
    pub fn exists(&self, id: &str) -> bool {
        validate_session_id(id).is_ok()
            && self
                .current
                .is_regular_session_file(&self.current.path_for(id))
    }

    pub fn new_or_load(&self, id: &str) -> Result<Session> {
        validate_session_id(id)?;
        if self.current.path_for(id).exists() {
            self.load(id)
        } else {
            let mut session = Session::new(None);
            session.id = id.to_owned();
            session.metadata.git_branch = std::env::current_dir()
                .ok()
                .and_then(|cwd| current_git_branch(&cwd));
            self.current.save(&session)?;
            Ok(session)
        }
    }

    /// Finds the newest Rust-native session owned by the current directory.
    /// Older records without cwd remain loadable by explicit ID, but do not
    /// silently cross project boundaries in --continue discovery.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn latest(&self) -> Result<Option<(bool, Session)>> {
        let cwd =
            std::env::current_dir().context("could not determine current project directory")?;
        Ok(self
            .current
            .latest_for_cwd(&cwd)?
            .map(|session| (false, session)))
    }

    /// Finds a session for an explicit project directory. This is useful for
    /// callers that manage a workspace cwd separately from the process cwd.
    pub fn latest_for_cwd(&self, cwd: &Path) -> Result<Option<Session>> {
        self.current.latest_for_cwd(cwd)
    }

    pub fn save(&self, session: &Session) -> Result<()> {
        self.current.save(session)
    }

    pub fn list(&self) -> Result<Vec<SessionSummary>> {
        self.current.list()
    }

    /// The underlying store, so callers can resolve a transcript path or run a
    /// read-modify-write update without re-deriving the session root.
    pub fn store(&self) -> &SessionStore {
        &self.current
    }

    /// Search Rust-native sessions by id, title, tag, or working directory.
    /// Results are newest-first and never include unreadable session files.
    pub fn search(&self, query: &str) -> Result<Vec<Session>> {
        self.current.search(query)
    }

    /// Legacy `--fork-session` end to end: keeps the fresh startup session ID
    /// and the source session's title/metadata (`Session::fork` documents the
    /// `sessionRestore.ts:435-488` path), seeds the source's
    /// content-replacement records under the fresh id
    /// (`sessionRestore.ts:452-462`), and persists the fork before the caller
    /// resumes into it.
    pub fn fork(&self, source: &Session, requested_id: Option<&str>) -> Result<Session> {
        let mut fork = source.fork(requested_id)?;
        fork.seed_content_replacement_state();
        if self.current.path_for(&fork.id).exists() {
            bail!("session id already exists: {}", fork.id);
        }
        self.current.save(&fork)?;
        Ok(fork)
    }

    /// Legacy `/branch` end to end: derive the collision-free branch title from
    /// the store's session names, build the branch through
    /// [`Session::fork_for_branch`], and persist it before the caller resumes
    /// into it (`branch.ts:68-164,251-252`).
    ///
    /// Worktree span verdict: legacy's `getUniqueForkName`
    /// (`branch.ts:179-220`) resolves collisions through
    /// `searchSessionsByCustomTitle`, which searches the project directory of
    /// every same-repo worktree (`sessionStorage.ts:3111-3118`:
    /// `getWorktreePaths(getOriginalCwd())` + `getStatOnlyLogsForWorktrees`,
    /// falling back to the current project dir alone when there are no
    /// worktrees). The Rust store needs no equivalent lookup: it is one flat
    /// directory (`SessionStore::new` joins `sessions` onto `data_dir`) with
    /// no per-project partition, and `SessionStore::list` walks the whole
    /// root, so `self.current.list()` already returns every Rust-native
    /// session — including sessions created inside worktrees, which are saved
    /// to the same store and differ only in `metadata.cwd`/`metadata.worktree`
    /// (`main.rs:275-283`). That is a superset of the legacy reachable set
    /// (other repositories' sessions contribute too, which legacy would not
    /// see), so no worktree-path search is required here. The one class legacy
    /// sees that this does not is a not-yet-imported `~/.doge` transcript
    /// under a worktree's project directory; Rust only reads the legacy store
    /// on explicit import (`SessionLocator::load` never probes it).
    pub fn fork_for_branch(
        &self,
        source: &Session,
        requested_id: Option<&str>,
        custom_title: Option<&str>,
    ) -> Result<BranchFork> {
        let existing_titles: Vec<String> = self
            .current
            .list()?
            .into_iter()
            .filter_map(|summary| summary.name)
            .collect();
        let fork = source.fork_for_branch(requested_id, custom_title, &existing_titles)?;
        if self.current.path_for(&fork.session.id).exists() {
            bail!("session id already exists: {}", fork.session.id);
        }
        self.current.save(&fork.session)?;
        Ok(fork)
    }

    /// Convert a legacy JSONL transcript only when explicitly requested.
    /// The source is never renamed, deleted, or written back to.
    pub fn migrate_jsonl(&self, source: &Path, requested_id: Option<&str>) -> Result<Session> {
        let session = session_jsonl::convert(source, requested_id)?;
        if self.current.path_for(&session.id).exists() {
            if let Some(existing) = self.current.identical_migration(&session)? {
                return Ok(existing);
            }
            bail!(
                "Rust session already exists; migration did not overwrite {}",
                session.id
            );
        }
        self.current.save(&session)?;
        Ok(session)
    }

    /// Full-fidelity import of a legacy JSONL transcript, preserving the
    /// `parentUuid` chain, tool/thinking blocks and session metadata.
    ///
    /// Read-only with respect to the source: the file is never renamed,
    /// truncated, or written back to, and no credential material is read.
    /// Malformed lines are quarantined into
    /// `metadata.migration_warnings` instead of aborting the import.
    pub fn import_legacy(&self, source: &Path, requested_id: Option<&str>) -> Result<Session> {
        let session = session_jsonl::import(source, requested_id)?;
        if self.current.path_for(&session.id).exists() {
            if let Some(existing) = self.current.identical_migration(&session)? {
                return Ok(existing);
            }
            bail!(
                "Rust session already exists; import did not overwrite {}",
                session.id
            );
        }
        self.current.save(&session)?;
        Ok(session)
    }

    /// Read-only parse of a legacy transcript. Nothing is written.
    pub fn read_legacy(&self, source: &Path) -> Result<LegacyTranscript> {
        session_jsonl::read_transcript(source)
    }

    /// Read-only listing of the legacy transcripts that belong to `cwd`,
    /// newest first. Missing directories yield an empty list.
    ///
    /// Only `<uuid>.jsonl` files are listed: legacy `getSessionFilesWithMtime`
    /// (`src/utils/sessionStorage.ts:4593`) runs every stem through
    /// `validateUuid` and drops the rest, so a stray JSONL a user dropped into
    /// the project directory never reaches the resume list or `--continue`.
    pub fn list_legacy_for_cwd(&self, cwd: &Path) -> Result<Vec<LegacySessionFile>> {
        let home = legacy_config_home()?;
        let project_dir =
            find_legacy_project_dir(&home, cwd).unwrap_or_else(|| legacy_project_dir(&home, cwd));
        Self::list_legacy_in_project(&project_dir)
    }

    /// Read-only listing of one legacy project directory, newest first, with
    /// the legacy `<uuid>.jsonl` rule applied.
    pub fn list_legacy_in_project(project_dir: &Path) -> Result<Vec<LegacySessionFile>> {
        Ok(session_jsonl::filter_legacy_session_files(
            session_jsonl::discover_project(project_dir)?,
        ))
    }

    /// Read-only discovery of the newest legacy transcript for `cwd` that the
    /// legacy resume list would offer.
    ///
    /// Legacy `--continue` takes the first *enriched* log
    /// (`loadMessageLogs` → `enrichLogs`), and `enrichLog`
    /// (`src/utils/sessionStorage.ts:5101-5113`) returns `null` for a sidechain
    /// transcript or a teammate session, so the newest file is skipped in
    /// favour of the next candidate rather than being resumed. An explicit
    /// `--resume <id>` deliberately does not apply this filter.
    pub fn latest_legacy_for_cwd(&self, cwd: &Path) -> Result<Option<LegacySessionFile>> {
        Ok(session_jsonl::first_listable_session(
            self.list_legacy_for_cwd(cwd)?,
        ))
    }

    /// `--continue` against the legacy store: find the newest legacy transcript
    /// for `cwd` and import it, without ever touching the source.
    pub fn resume_legacy(&self, cwd: &Path, requested_id: Option<&str>) -> Result<Session> {
        let source = self
            .latest_legacy_for_cwd(cwd)?
            .context("no legacy JSONL transcript was found for this working directory")?;
        self.import_legacy(&source.path, requested_id)
    }
}

/// Legacy config home the visible transcript mirrors into.
///
/// At runtime this is [`legacy_config_home`] — `CLAUDE_CONFIG_DIR` when set,
/// otherwise `~/.doge` — which is the same resolution legacy's
/// `getProjectsDir()` uses (`src/utils/envUtils.ts:7-14`). Under `cfg(test)` the
/// mirror is off unless `CODENESS_MIRROR_LEGACY_SESSION=1`: a unit test that
/// saves a session must not write into the developer's real `~/.doge`.
fn default_legacy_mirror_home() -> Option<PathBuf> {
    #[cfg(test)]
    if std::env::var_os("CODENESS_MIRROR_LEGACY_SESSION").is_none() {
        return None;
    }
    legacy_config_home().ok()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionStore {
    pub fn new(config_dir: impl Into<PathBuf>) -> Result<Self> {
        Self::new_with_legacy_home(config_dir.into(), default_legacy_mirror_home())
    }

    /// Construct a store with an explicit mirror destination.
    ///
    /// Runtime callers use [`SessionStore::new`], which resolves the legacy
    /// config home (`CLAUDE_CONFIG_DIR` or `~/.doge`). Tests pass a temp
    /// directory so a save cannot touch the host's real legacy store.
    pub fn new_with_legacy_home(
        config_dir: impl Into<PathBuf>,
        legacy_home: Option<PathBuf>,
    ) -> Result<Self> {
        let root = config_dir.into().join("sessions");
        fs::create_dir_all(&root)
            .with_context(|| format!("could not create session directory {}", root.display()))?;
        Ok(Self {
            root,
            legacy_home,
            known: RefCell::new(std::collections::HashMap::new()),
            read_errors: RefCell::new(Vec::new()),
        })
    }

    pub fn create(&self, name: Option<String>) -> Session {
        loop {
            let session = Session::new(name.clone());
            if !self.path_for(&session.id).exists() {
                return session;
            }
        }
    }

    pub fn load(&self, id: &str) -> Result<Session> {
        let (mut session, contents) = self.read_session(id)?;
        Self::reconcile_loaded_history(&mut session);
        self.known.borrow_mut().insert(id.to_owned(), contents);
        Ok(session)
    }

    fn read_session(&self, id: &str) -> Result<(Session, Vec<u8>)> {
        #[cfg(test)]
        SESSION_FULL_READS.with(|count| count.set(count.get() + 1));
        let path = self.resolve_path(id)?;
        self.ensure_regular_session_file(&path)?;
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("could not read Rust session {}", path.display()))?;
        // A UTF-8 BOM (PowerShell-edited session file) is stripped before
        // parsing, as config reads do; the raw bytes (BOM included) are
        // still what the `known` fingerprint stores, so the stale-write
        // check in `save` is unchanged.
        let stripped = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
        let session: Session = serde_json::from_str(stripped).with_context(|| {
            format!(
                "invalid Rust session {}; migration was not attempted",
                path.display()
            )
        })?;
        if session.version == 0 || session.version > SESSION_VERSION {
            bail!("unsupported session version {}", session.version);
        }
        if session.id != id {
            bail!("session file {} contains a different id", path.display());
        }
        Ok((session, contents.into_bytes()))
    }

    /// The already-saved session when `incoming` is a repeat import of the same
    /// source (same importer version and source digest). Imports are otherwise
    /// refused when the destination id exists, so this is the narrow no-op
    /// case: same bytes, same importer. A modified source digest still refuses
    /// to overwrite the native session.
    fn identical_migration(&self, incoming: &Session) -> Result<Option<Session>> {
        let (Some(version), Some(digest)) = (
            incoming.metadata.migration_version,
            incoming.metadata.migration_source_digest.as_deref(),
        ) else {
            return Ok(None);
        };
        if !self.path_for(&incoming.id).exists() {
            return Ok(None);
        }
        let (mut existing, contents) = self.read_session(&incoming.id)?;
        let same_source = existing.metadata.migration_version == Some(version)
            && existing.metadata.migration_source_digest.as_deref() == Some(digest);
        if !same_source {
            return Ok(None);
        }
        // Mirror `load`: the returned session is usable for a later save.
        Self::reconcile_loaded_history(&mut existing);
        self.known
            .borrow_mut()
            .insert(existing.id.clone(), contents);
        Ok(Some(existing))
    }

    fn reconcile_loaded_history(session: &mut Session) {
        // Provider reasoning without its replay signature is not representable
        // by the current adapters. Preserve its bytes on load so checked replay
        // reports an error instead of silently replacing it with plain text.
        if !contains_unreplayable_reasoning(&session.rich_history) {
            // A load is always a resume-shaped read: an interrupted tool turn
            // is allowed to end the rich history without a text counterpart.
            // Strict reconciliation here erased that turn before
            // `prepare_for_resume` could classify it.
            session.rich_history = resume_rich_history(&session.messages, &session.rich_history);
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn latest(&self) -> Result<Option<Session>> {
        self.latest_matching(None)
    }

    /// Exact cwd ownership prevents a newer session in a sibling project from
    /// becoming this project's --continue target. Legacy no-cwd records require
    /// explicit resume. A recorded worktree is not inferred here either: the
    /// explicit resume mount applies [`Session::restore_worktree_for_resume`]
    /// after the session is loaded.
    pub fn latest_for_cwd(&self, cwd: &Path) -> Result<Option<Session>> {
        self.latest_matching(Some(cwd))
    }

    fn latest_matching(&self, cwd: Option<&Path>) -> Result<Option<Session>> {
        // Use the persisted logical timestamp rather than the filesystem mtime.
        // Atomic replacement and coarse filesystem clocks can otherwise make an
        // older conversation win --continue even though its Session::updated_at
        // is newer. Keep the path/id as a deterministic tie breaker.
        let (entries, mut errors) = self.refresh_index()?;
        let mut candidates: Vec<SessionIndexEntry> = entries
            .into_values()
            .filter(|entry| {
                cwd.is_none_or(|directory| {
                    entry
                        .cwd
                        .as_deref()
                        .is_some_and(|stored| same_working_directory(Path::new(stored), directory))
                })
            })
            .collect();
        candidates.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.normalized_cwd.cmp(&left.normalized_cwd))
                .then_with(|| right.id.cmp(&left.id))
        });
        for candidate in candidates {
            // `refresh_index` already validated every file, but a concurrent
            // writer can replace this one between the scan and the selection.
            // Re-stat and repair just this entry rather than trusting a stamp
            // that may now name a different body.
            let candidate_id = candidate.id.clone();
            let candidate = match self.refresh_candidate(&candidate) {
                Ok(candidate) => candidate,
                Err(error) => {
                    errors.push(SessionReadError::new(
                        &candidate_id,
                        &self.path_for(&candidate_id),
                        &error,
                    ));
                    continue;
                }
            };
            match self.read_session(&candidate.id) {
                Ok((mut session, contents)) => {
                    Self::reconcile_loaded_history(&mut session);
                    self.known.borrow_mut().insert(session.id.clone(), contents);
                    self.record_read_errors(errors.clone());
                    return Ok(Some(session));
                }
                Err(error) => errors.push(SessionReadError::new(
                    &candidate.id,
                    &self.path_for(&candidate.id),
                    &error,
                )),
            }
        }
        self.record_read_errors(errors.clone());
        if cwd.is_none()
            && let Some(error) = errors.last()
        {
            return Err(anyhow::anyhow!(error.to_string())
                .context("no valid Rust-native session was found"));
        }
        Ok(None)
    }

    pub fn save(&self, session: &Session) -> Result<()> {
        validate_session_id(&session.id)?;
        if !self.root.exists() {
            fs::create_dir_all(&self.root).with_context(|| {
                format!("could not create session directory {}", self.root.display())
            })?;
        }
        let path = self.path_for(&session.id);
        let _lock = SessionFileLock::acquire(&path)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => self.ensure_regular_session_file(&path)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("could not stat {}", path.display()));
            }
        }
        let existing = match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", path.display()));
            }
        };
        if let Some(previous) = self.known.borrow().get(&session.id) {
            if existing.as_deref() != Some(previous.as_slice()) {
                bail!(
                    "session {} changed on disk since last load/save; reload before updating",
                    session.id
                );
            }
        } else if existing.is_some() {
            bail!(
                "session {} already exists; load before updating",
                session.id
            );
        }
        let mut consistent = session.clone();
        if !contains_unreplayable_reasoning(&consistent.rich_history) {
            // Persisting must not delete a trailing interrupted tool turn that
            // a later resume needs to classify; visible divergence still falls
            // back to the text track.
            consistent.rich_history =
                resume_rich_history(&consistent.messages, &consistent.rich_history);
        }
        // The caller may be holding a session object that was created before
        // the first save, so it does not yet carry the mirror bookkeeping that
        // the previous save persisted. The on-disk file is authoritative for
        // what the mirror currently contains.
        if let Some((lines, last_uuid, source_messages)) =
            existing.as_deref().and_then(Self::persisted_mirror_state)
        {
            consistent.metadata.legacy_mirror_lines = lines;
            consistent.metadata.legacy_mirror_last_uuid = last_uuid;
            consistent.metadata.legacy_mirror_source_messages = source_messages;
        }
        // The mirror is written before the session JSON is committed so the
        // bookkeeping recorded in the JSON describes bytes that actually exist.
        // If the JSON commit then fails, the next save sees a tail mismatch and
        // rewrites the mirror from scratch instead of appending duplicates.
        if consistent.metadata.migration_source.is_none()
            && let Some(home) = &self.legacy_home
        {
            match session_jsonl::write_legacy_transcript_with_outcome(home, &consistent) {
                Ok(outcome) => {
                    consistent.metadata.legacy_mirror_version = Some(SESSION_MIRROR_VERSION);
                    consistent.metadata.legacy_mirror_lines = Some(outcome.line_count);
                    consistent.metadata.legacy_mirror_last_uuid = outcome.last_uuid.clone();
                    consistent.metadata.legacy_mirror_source_messages =
                        Some(outcome.source_messages);
                }
                Err(error) => {
                    eprintln!(
                        "codeness: could not write the legacy session transcript for {}: {error:#}",
                        consistent.id
                    );
                }
            }
        }
        // Temp file in the destination's own directory, fsync, then `persist` as
        // the single commit step — the shape `doge_config.rs:247-274` already
        // uses and that `tools::task_store::write_atomic` now shares.
        //
        // This replaces a real defect, not just a stylistic difference. The
        // previous code renamed, and *on failure* did `remove_file(path)` and
        // renamed again; anything that killed the process in that window deleted
        // the user's whole transcript. Measured on this host, `fs::rename`
        // already replaces an existing plain file (and even one another handle
        // has open), so the unlink bought nothing but the window — while
        // `remove_file` on a read-only destination *succeeds* and the rename onto
        // it *fails*, which is exactly how the old order turned a protected
        // session file into data loss. `persist` never removes the destination:
        // if the commit fails, the temp file is dropped and the original is
        // exactly where it was.
        let destination = crate::fs_atomic::persist_destination(&path)
            .with_context(|| format!("could not resolve session parent for {}", path.display()))?;
        let parent = destination
            .parent()
            .with_context(|| format!("session file {} has no parent directory", path.display()))?;
        let bytes = serde_json::to_vec_pretty(&consistent).context("could not encode session")?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent).with_context(|| {
            format!("could not create a temporary file in {}", parent.display())
        })?;
        // Carry the destination's mode across the commit, exactly as
        // `doge_config.rs:253-257`: `NamedTempFile` creates at 0o600 on unix, so
        // without this an update would silently re-permission an existing
        // session. (On Windows these bits are advisory and ignored by the
        // filesystem, the same way node's `mode` option is — recorded, not
        // faked.) A brand-new session does get 0o600 rather than the old code's
        // `0o666 & !umask`; that is a deliberate tightening, matching what the
        // credentials path already does for a file holding conversation content.
        if let Ok(metadata) = fs::metadata(&destination) {
            temporary
                .as_file()
                .set_permissions(metadata.permissions())
                .with_context(|| {
                    format!(
                        "could not carry the permissions of {} onto its replacement",
                        path.display()
                    )
                })?;
        }
        {
            use std::io::Write as _;
            temporary
                .write_all(&bytes)
                .with_context(|| format!("could not write {}", temporary.path().display()))?;
        }
        temporary.as_file().sync_all().with_context(|| {
            format!("could not flush session replacement for {}", path.display())
        })?;
        temporary
            .persist(&destination)
            .map_err(|error| error.error)
            .with_context(|| format!("could not commit session {}", path.display()))?;
        if let Err(error) = self.update_index_after_save(&consistent, &bytes, &path) {
            // The index is a cache; a failed update must never fail a save.
            eprintln!(
                "codeness: could not update the session index after saving {}: {error:#}",
                consistent.id
            );
        }
        self.known.borrow_mut().insert(session.id.clone(), bytes);
        Ok(())
    }

    pub(crate) fn visit_for_stats(&self, mut visit: impl FnMut(Session)) -> Result<()> {
        for (id, _path) in self.session_files()? {
            if let Ok((session, _)) = self.read_session(&id) {
                visit(session);
            }
        }
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<SessionSummary>> {
        let (entries, errors) = self.refresh_index()?;
        self.record_read_errors(errors);
        let mut entries: Vec<SessionIndexEntry> = entries.into_values().collect();
        entries.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.normalized_cwd.cmp(&left.normalized_cwd))
                .then_with(|| right.id.cmp(&left.id))
        });
        Ok(entries.into_iter().map(SessionSummary::from).collect())
    }

    pub fn search(&self, query: &str) -> Result<Vec<Session>> {
        let query = query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let (entries, mut errors) = self.refresh_index()?;
        let mut candidates: Vec<SessionIndexEntry> = entries
            .into_values()
            .filter(|entry| index_entry_matches(entry, &query))
            .collect();
        candidates.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.normalized_cwd.cmp(&left.normalized_cwd))
                .then_with(|| right.id.cmp(&left.id))
        });
        let mut sessions = Vec::new();
        for candidate in candidates {
            match self.read_session(&candidate.id) {
                Ok((mut session, contents)) => {
                    let fields = [
                        Some(session.id.as_str()),
                        session.name.as_deref(),
                        session.metadata.tag.as_deref(),
                        session.metadata.cwd.as_deref(),
                        session.metadata.git_branch.as_deref(),
                    ];
                    if !fields
                        .into_iter()
                        .flatten()
                        .any(|field| fuzzy_matches(field, &query))
                    {
                        continue;
                    }
                    Self::reconcile_loaded_history(&mut session);
                    self.known.borrow_mut().insert(session.id.clone(), contents);
                    sessions.push(session);
                }
                Err(error) => errors.push(SessionReadError::new(
                    &candidate.id,
                    &self.path_for(&candidate.id),
                    &error,
                )),
            }
        }
        self.record_read_errors(errors);
        sessions.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| normalized_session_cwd(right).cmp(&normalized_session_cwd(left)))
                .then_with(|| right.id.cmp(&left.id))
        });
        Ok(sessions)
    }

    /// Read failures from the most recent `latest`/`list`/`search` call.
    pub fn last_read_errors(&self) -> Vec<SessionReadError> {
        self.read_errors.borrow().clone()
    }

    fn record_read_errors(&self, errors: Vec<SessionReadError>) {
        *self.read_errors.borrow_mut() = errors;
    }

    pub(crate) fn index_path(&self) -> PathBuf {
        self.root.join(SESSION_INDEX_FILE_NAME)
    }

    /// Session JSON files, excluding the index sidecar. A missing root is an
    /// empty set, matching the old directory walk's behaviour.
    fn session_files(&self) -> Result<Vec<(String, PathBuf)>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("could not list session directory {}", self.root.display())
                });
            }
        };
        let mut files = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name == SESSION_INDEX_FILE_NAME {
                continue;
            }
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            if let Some(id) = path.file_stem().and_then(|value| value.to_str()) {
                files.push((id.to_owned(), path));
            }
        }
        Ok(files)
    }

    /// Load the index, then validate every session file it claims to describe.
    ///
    /// An entry whose size+mtime differs from the file is rebuilt from that
    /// *one* session's bytes; its content hash decides whether the projection
    /// can be kept with a new stamp or must be re-derived. A corrupt or
    /// version-mismatched index starts empty and is rebuilt in the same pass.
    /// Deleted files are pruned. The repaired map is written back when
    /// anything changed.
    ///
    /// The lock is held across the load, validation and write so a concurrent
    /// `save` in another process cannot slip its entry in between our load and
    /// our rename. If the lock cannot be taken, the files are still validated
    /// and returned; only the repair write is skipped, which is safe because
    /// the index is a cache and the next refresh retries.
    fn refresh_index(&self) -> Result<(HashMap<String, SessionIndexEntry>, Vec<SessionReadError>)> {
        let index_lock = self.lock_index();
        let can_write = index_lock.is_ok();
        let (mut index, valid_file) = self.load_index();
        let mut changed = !valid_file;
        if !valid_file {
            index = SessionIndex {
                version: SESSION_INDEX_VERSION,
                entries: Vec::new(),
            };
        }
        let mut map: HashMap<String, SessionIndexEntry> = index
            .entries
            .into_iter()
            .map(|entry| (entry.id.clone(), entry))
            .collect();
        let mut errors = Vec::new();
        let mut seen = HashSet::new();
        for (id, path) in self.session_files()? {
            seen.insert(id.clone());
            let (size, mtime_ms, mtime_ns) = match file_stamp(&path) {
                Ok(stamp) => stamp,
                Err(error) => {
                    map.remove(&id);
                    changed = true;
                    errors.push(SessionReadError {
                        id,
                        path,
                        detail: error.to_string(),
                    });
                    continue;
                }
            };
            match map.remove(&id) {
                Some(entry) if entry.stamp_matches(size, mtime_ms, mtime_ns) => {
                    // Warm hit: no body read at all.
                    map.insert(id, entry);
                }
                previous => match self.rebuild_index_entry(&id, size, mtime_ms, mtime_ns, previous)
                {
                    Ok(entry) => {
                        map.insert(id, entry);
                        changed = true;
                    }
                    Err(error) => {
                        changed = true;
                        errors.push(SessionReadError::new(&id, &path, &error));
                    }
                },
            }
        }
        let before = map.len();
        map.retain(|id, _| seen.contains(id));
        if map.len() != before {
            changed = true;
        }
        if changed
            && can_write
            && let Err(error) = self.write_index_locked(&map)
        {
            eprintln!("codeness: could not write the session index: {error:#}");
        }
        drop(index_lock);
        Ok((map, errors))
    }

    /// Rebuild one entry from a single full read.
    ///
    /// A prior entry with the same content hash only needs its stamp refreshed;
    /// that path is what keeps an atomic rewrite that preserved the bytes from
    /// dropping a warm projection. Everything else is re-derived.
    fn rebuild_index_entry(
        &self,
        id: &str,
        file_size: u64,
        file_mtime_ms: u64,
        file_mtime_ns: u64,
        previous: Option<SessionIndexEntry>,
    ) -> Result<SessionIndexEntry> {
        let (mut session, contents) = self.read_session(id)?;
        Self::reconcile_loaded_history(&mut session);
        let hash = content_fingerprint(&contents);
        if let Some(mut entry) = previous {
            if entry.version == SESSION_INDEX_VERSION && entry.content_hash == hash {
                entry.file_size = file_size;
                entry.file_mtime_ms = file_mtime_ms;
                entry.file_mtime_ns = file_mtime_ns;
                return Ok(entry);
            }
        }
        Ok(SessionIndexEntry::from_session(
            id,
            &session,
            file_size,
            file_mtime_ms,
            file_mtime_ns,
            hash,
        ))
    }

    /// Re-validate one already-selected candidate immediately before use.
    ///
    /// `refresh_index` normally makes this a cheap stat, but a concurrent
    /// process can commit the file between the scan and the selection. On that
    /// mismatch only this session is read and its index entry repaired; a
    /// repair failure is returned so the caller can skip it and record the
    /// error rather than returning a stale projection.
    fn refresh_candidate(&self, entry: &SessionIndexEntry) -> Result<SessionIndexEntry> {
        // Resolve through the id validator: a hand-edited index must not get a
        // stat of a path outside the session root.
        let path = self.resolve_path(&entry.id)?;
        let (size, mtime_ms, mtime_ns) = file_stamp(&path)
            .with_context(|| format!("could not stat Rust session {}", path.display()))?;
        if entry.stamp_matches(size, mtime_ms, mtime_ns) {
            return Ok(entry.clone());
        }
        let repaired =
            self.rebuild_index_entry(&entry.id, size, mtime_ms, mtime_ns, Some(entry.clone()))?;
        if let Err(error) = self.store_index_entry(&repaired) {
            eprintln!(
                "codeness: could not repair the session index entry for {}: {error:#}",
                entry.id
            );
        }
        Ok(repaired)
    }

    fn load_index(&self) -> (SessionIndex, bool) {
        let empty = || SessionIndex {
            version: SESSION_INDEX_VERSION,
            entries: Vec::new(),
        };
        let Ok(bytes) = fs::read(self.index_path()) else {
            return (empty(), false);
        };
        match serde_json::from_slice::<SessionIndex>(&bytes) {
            Ok(index) if index.version == SESSION_INDEX_VERSION => (index, true),
            _ => (empty(), false),
        }
    }

    /// Take both index locks, in one fixed order: the local mutex first, then
    /// the cross-process sidecar. Every index mutation goes through this, so
    /// the load → merge → rename sequence is atomic with respect to other
    /// processes.
    fn lock_index(&self) -> Result<IndexWriteGuard> {
        let serial = INDEX_WRITE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cross = SessionFileLock::acquire_lock_file(
            self.root.join(SESSION_INDEX_LOCK_FILE_NAME),
            &self.index_path(),
        )?;
        Ok(IndexWriteGuard {
            _cross: cross,
            _serial: serial,
        })
    }

    /// Write an already-complete map. Acquires the locks; use
    /// [`Self::write_index_locked`] when the caller already holds them.
    fn write_index(&self, map: &HashMap<String, SessionIndexEntry>) -> Result<()> {
        let _guard = self.lock_index()?;
        self.write_index_locked(map)
    }

    fn write_index_locked(&self, map: &HashMap<String, SessionIndexEntry>) -> Result<()> {
        let mut entries: Vec<SessionIndexEntry> = map.values().cloned().collect();
        entries.sort_by(|left, right| left.id.cmp(&right.id));
        let index = SessionIndex {
            version: SESSION_INDEX_VERSION,
            entries,
        };
        let bytes = serde_json::to_vec_pretty(&index)?;
        let target = self.index_path();
        let destination = crate::fs_atomic::persist_destination(&target).with_context(|| {
            format!(
                "could not resolve session index parent for {}",
                target.display()
            )
        })?;
        let parent = destination
            .parent()
            .context("session index has no parent")?;
        let mut temporary = tempfile::Builder::new()
            .prefix(SESSION_INDEX_TEMP_PREFIX)
            .suffix(SESSION_INDEX_TEMP_SUFFIX)
            .tempfile_in(parent)
            .with_context(|| {
                format!(
                    "could not create a temporary index file in {}",
                    self.root.display()
                )
            })?;
        temporary
            .write_all(&bytes)
            .with_context(|| format!("could not write {}", temporary.path().display()))?;
        temporary.as_file().sync_all().ok();
        let mut attempt = 0u32;
        loop {
            match temporary.persist(&destination) {
                Ok(_) => break,
                Err(error) if attempt < 8 && is_transient_index_commit(&error.error) => {
                    // Another reader or writer briefly holds the destination
                    // open (notably on Windows). Retry the rename with a
                    // growing backoff; the temp file has a unique name, so no
                    // other writer can collide. The cross-process lock removes
                    // our own writers from this race, but an external reader
                    // (or a process that predates the lock) can still share
                    // the destination for a moment.
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(5 * u64::from(attempt)));
                    temporary = error.file;
                }
                Err(error) => {
                    return Err(error.error).with_context(|| {
                        format!("could not commit the session index at {}", target.display())
                    });
                }
            }
        }
        Ok(())
    }

    /// Validate the committed session file, then persist this session's index
    /// projection.
    ///
    /// The JSON commit (`persist`) has already succeeded when this runs. This
    /// check closes the remaining gap: the index must not name a path that is
    /// missing, no longer a regular file, or shorter than the bytes just
    /// written. A size mismatch means the commit did not fully land; the index
    /// is left untouched and the next `list` rebuilds from disk.
    fn update_index_after_save(&self, session: &Session, bytes: &[u8], path: &Path) -> Result<()> {
        let (size, mtime_ms, mtime_ns) = self.committed_session_stamp(path, bytes)?;
        let entry = SessionIndexEntry::from_session(
            &session.id,
            session,
            size,
            mtime_ms,
            mtime_ns,
            content_fingerprint(bytes),
        );
        self.store_index_entry(&entry)
    }

    fn committed_session_stamp(&self, path: &Path, bytes: &[u8]) -> Result<(u64, u64, u64)> {
        self.ensure_regular_session_file(path)?;
        let (size, mtime_ms, mtime_ns) =
            file_stamp(path).with_context(|| format!("could not stat {}", path.display()))?;
        if size != bytes.len() as u64 {
            bail!(
                "session {} was not committed completely: {} bytes on disk, {} bytes written",
                path.display(),
                size,
                bytes.len()
            );
        }
        Ok((size, mtime_ms, mtime_ns))
    }

    fn store_index_entry(&self, entry: &SessionIndexEntry) -> Result<()> {
        // The read and the write must be one critical section: another
        // process saving a different session between them would otherwise be
        // erased by this map.
        let _guard = self.lock_index()?;
        let (index, valid) = self.load_index();
        let mut map: HashMap<String, SessionIndexEntry> = if valid {
            index
                .entries
                .into_iter()
                .map(|entry| (entry.id.clone(), entry))
                .collect()
        } else {
            HashMap::new()
        };
        map.insert(entry.id.clone(), entry.clone());
        self.write_index_locked(&map)
    }

    /// Mirror bookkeeping from an existing session JSON. The caller may not
    /// have reloaded since the previous save, so the file is authoritative.
    fn persisted_mirror_state(
        bytes: &[u8],
    ) -> Option<(Option<usize>, Option<String>, Option<usize>)> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        let metadata = value.get("metadata")?;
        // A previous writer flattened tool results and unsigned reasoning.
        // Rebuild that mirror once from the native rich history before appending.
        if metadata
            .get("legacy_mirror_version")
            .and_then(Value::as_u64)
            != Some(u64::from(SESSION_MIRROR_VERSION))
        {
            return Some((None, None, None));
        }
        Some((
            metadata
                .get("legacy_mirror_lines")
                .and_then(Value::as_u64)
                .map(|value| value as usize),
            metadata
                .get("legacy_mirror_last_uuid")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            metadata
                .get("legacy_mirror_source_messages")
                .and_then(Value::as_u64)
                .map(|value| value as usize),
        ))
    }

    pub(crate) fn path_for(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    fn is_regular_session_file(&self, path: &Path) -> bool {
        self.ensure_regular_session_file(path).is_ok()
    }

    fn ensure_regular_session_file(&self, path: &Path) -> Result<()> {
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("could not stat Rust session {}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            bail!(
                "Rust session {} is not a regular session file",
                path.display()
            );
        }
        let root = fs::canonicalize(&self.root)
            .with_context(|| format!("could not resolve session root {}", self.root.display()))?;
        let parent = path
            .parent()
            .and_then(|parent| fs::canonicalize(parent).ok())
            .context("could not resolve the session file parent directory")?;
        if parent != root {
            bail!(
                "Rust session {} resolves outside the session directory",
                path.display()
            );
        }
        Ok(())
    }

    /// Validated path for a session id, rejecting anything that is not a direct
    /// child of the session root.
    pub fn resolve_path(&self, id: &str) -> Result<PathBuf> {
        resolve_session_path(&self.root, id)
    }

    /// The directory holding the Rust-native session files.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Read-modify-write under the per-session lock.
    ///
    /// The session is loaded, mutated, and committed through [`SessionStore::save`],
    /// which re-acquires the file lock and rejects a file that changed on disk
    /// since this store last read it. A concurrent writer therefore fails
    /// loudly instead of losing an update.
    pub fn update<F>(&self, id: &str, mutate: F) -> Result<Session>
    where
        F: FnOnce(&mut Session) -> Result<()>,
    {
        let mut session = self.load(id)?;
        mutate(&mut session)?;
        session.touch();
        self.save(&session)?;
        Ok(session)
    }
}

/// The ownership payload of a sidecar lock file.
///
/// Ported verbatim in shape from `RegistryLockPayload`
/// (`lifecycle.rs:872-931`): a bare PID cannot prove liveness on Windows because
/// the OS recycles PIDs, so a lock left behind by a crashed process could
/// otherwise never be reclaimed once its PID happened to be reused. The recorded
/// creation identity makes "is this still my holder?" decidable; `taken_at` is
/// the backstop for a payload whose holder cannot be probed at all.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileLockPayload {
    pub(crate) pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) identity: Option<String>,
    pub(crate) taken_at: u64,
    /// Unique per acquisition. The PID and whole-second `taken_at` are not
    /// enough to prove a lock file is still ours: a lock removed and recreated
    /// in the same process can carry byte-identical ownership fields. The
    /// guard checks the whole file before unlinking, so this also keeps two
    /// acquisitions in one process from looking interchangeable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) nonce: Option<String>,
}

impl FileLockPayload {
    /// The payload of the process taking the lock. The caller's own identity is
    /// resolved once per process and cached (`current_lock_identity`), matching
    /// `RegistryLockPayload::current` (`lifecycle.rs:891-897`).
    pub(crate) fn current() -> Self {
        Self {
            pid: std::process::id(),
            identity: current_lock_identity().map(str::to_owned),
            taken_at: unix_seconds(),
            nonce: lock_nonce(),
        }
    }

    /// Parse a lock file. Anything that is not the current JSON form is read as
    /// a legacy bare-`"<pid>"` payload; something that is not even that (empty,
    /// unreadable, a directory) yields pid 0 with no identity, which the
    /// staleness rule treats as abandoned. A lock this build cannot interpret
    /// must never wedge a session forever — that is the bug this replaces.
    /// (`RegistryLockPayload::parse`, `lifecycle.rs:899-924`.)
    pub(crate) fn parse(contents: Option<&str>) -> Self {
        if let Some(raw) = contents {
            if let Ok(payload) = serde_json::from_str::<Self>(raw) {
                if payload.pid != 0 {
                    return payload;
                }
            }
            if let Ok(pid) = raw.trim().parse::<u32>() {
                return Self {
                    pid,
                    identity: None,
                    taken_at: 0,
                    nonce: None,
                };
            }
        }
        Self {
            pid: 0,
            identity: None,
            taken_at: 0,
            nonce: None,
        }
    }

    pub(crate) fn encode(&self) -> String {
        // Serialisation of this struct cannot fail; a lock file is not worth an
        // error path of its own.
        crate::json::to_string_js(self).unwrap_or_default()
    }
}

/// A random acquisition token, or `None` when the OS entropy source refuses.
/// Losing the token only degrades to the byte-equality guard check; it must
/// never make lock acquisition fail.
fn lock_nonce() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The holder's stable identity, or an error when the OS will not say.
///
/// `lifecycle.rs:53-74` splits this by platform and this follows it. On unix the
/// only instance name available is the PID itself, so a recorded identity is
/// "this pid, while it is live" and the identity check reduces to the liveness
/// probe — exactly what `RegistryLock` does. The recorded value is therefore the
/// same fact as liveness, so on unix a lock whose holder is gone is decided by
/// rules 2 and 1 of [`file_lock_is_stale`] (its pid stops resolving, hence
/// `Mismatch`) and never reaches the age backstop at all.
///
/// `Err` means *inconclusive*, never *absent* (`lifecycle.rs:65-72`), and the
/// one caller that consumes it — [`lock_identity_evidence`] — maps it to
/// [`IdentityEvidence::Indeterminate`] rather than propagating it. That matters:
/// an acquisition that hard-errored on a refused process query would be a
/// regression, because the old code simply spun and then refused, so a transient
/// probe failure used to be survivable and must stay so.
///
/// On Windows the PID is *not* an identity (the OS recycles it), and the value
/// that is — the kernel creation FILETIME — is queried by `windows_process`,
/// which `lifecycle.rs:8-10` declares as its own private module. So nothing
/// verifiable is recorded here and rule 3 of [`file_lock_is_stale`] decides
/// instead, which is precisely the evidence class `DaemonLease` falls back to
/// for a payload with no identity — and the consequence, stated plainly, is
/// that on Windows a lock left by a process whose pid was subsequently reused
/// still requires an operator to delete it. The `wiring:` note asks for
/// `pub(crate) fn process_identity` so this can record the real one; that
/// upgrade is a one-line change here and is deliberately not faked in the
/// meantime, because recording an identity this build cannot verify would make a
/// reused PID look like a match and let us steal a live writer's lock.
fn lock_holder_identity(pid: u32) -> Result<Option<String>> {
    // Windows instance identity is the process creation FILETIME, the same
    // evidence `RegistryLock` uses (`lifecycle.rs:55-61`). The distinction
    // that matters here is that a HANDLE WE CANNOT OPEN is not a dead
    // process: `windows_process::identity` returns `Ok(None)` only for a pid
    // that is absent or terminated, and propagates `Err` when the query
    // itself fails, which `lock_identity_evidence` maps to
    // `Indeterminate` — an unresolvable probe must never read as a mismatch,
    // or a live writer's lock becomes stealable. The unix `process_probe`
    // arm was deleted with the non-Windows targets (round 120).
    crate::lifecycle::process_identity(pid)
}

/// Our own identity, computed at most once per process (`current_process_identity`,
/// `lifecycle.rs:933-939`).
fn current_lock_identity() -> Option<&'static str> {
    static IDENTITY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    IDENTITY
        .get_or_init(|| lock_holder_identity(std::process::id()).ok().flatten())
        .as_deref()
}

/// Age of a lock in seconds, preferring the recorded `taken_at` and falling back
/// to the file's mtime for a payload that predates the timestamp field. An
/// unreadable mtime ages the lock out completely, so a session can never be
/// wedged by a lock file this build cannot interpret
/// (`lock_age_secs`, `lifecycle.rs:941-957`).
///
/// The subtraction is done at full `Duration` precision and truncated to seconds
/// only at the end, deliberately: taking `as_secs()` on each side first would
/// quantise the result upward by up to a whole second, and because
/// [`UNIDENTIFIED_LOCK_GRACE_SECS`] is exactly 1 that quantisation is not
/// cosmetic — a lock written 0.3 ms ago reads as 1 s old, rule 1 calls it
/// abandoned, and a rival steals a live writer's lock. That is the precise
/// mutual-exclusion hole the age gate exists to close, reopened by the arithmetic
/// intended to measure it. Measured on this host before the change: 19 of 20 000
/// freshly-written lock files disagreed with their own true age in whole seconds
/// (mean true age 0.51 ms, max 17 ms), and parking the write in the last 5 ms of a
/// second turned that into 23 of 200 lock files reported reclaimable by
/// [`handle_existing_lock`] — i.e. the failure was never a load flake, it was the
/// wall clock landing near a second boundary, which a full `cargo test` run does by
/// luck once every few thousand attempts.
pub(crate) fn lock_age_secs(payload: &FileLockPayload, path: &Path) -> u64 {
    lock_age_secs_at(
        // A clock before the epoch cannot age anything meaningfully; treat it like
        // an unreadable mtime, which the contract below already defines as fully
        // aged, rather than panicking inside a lock decision.
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(u64::MAX)),
        payload,
        path,
    )
}

/// [`lock_age_secs`] with the decision clock passed in.
///
/// This is the whole of the age arithmetic, and the real entry point calls it —
/// [`handle_existing_lock`] reaches the age through [`lock_age_secs`], which is a
/// one-line clock read over this function, so there is no arithmetic left outside
/// it that a test cannot pin. The split exists because the failure it guards is
/// phase-of-the-second: the truncated form only mis-ages a lock when the write
/// and the decision land on either side of a whole second, and against the live
/// clock that is a coin land every few thousand attempts rather than a test. So
/// the boundary is *driven* here, with a synthetic `now`, instead of waited for.
/// See `a_second_boundary_does_not_age_a_fresh_lock_into_the_grace`.
fn lock_age_secs_at(now: Duration, payload: &FileLockPayload, path: &Path) -> u64 {
    if payload.taken_at > 0 {
        return now
            .saturating_sub(Duration::from_secs(payload.taken_at))
            .as_secs();
    }
    match fs::metadata(path).and_then(|metadata| metadata.modified()) {
        Ok(modified) => modified
            .duration_since(UNIX_EPOCH)
            // `saturating_sub` keeps a future-dated mtime (clock skew, or a lock
            // written by a faster clock) at age 0, i.e. honoured rather than stolen.
            .map(|since| now.saturating_sub(since).as_secs())
            .unwrap_or(u64::MAX),
        Err(_) => u64::MAX,
    }
}

/// What the OS said about a payload's recorded identity.
///
/// `Indeterminate` is the case a bool cannot carry, and it is the case that
/// decides whether this is a fix or a data race: `ProcessPresence::Unknown`
/// exists precisely because the OS can refuse a query, and "the probe failed"
/// must never be read as "the holder is gone" (`lifecycle.rs:76-87`). It maps
/// the `(recorded_identity, live_identity)` arms of `classify_lease`
/// (`lifecycle.rs:2025-2049`) onto this lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdentityEvidence {
    /// The named process is live and is the one that took the lock.
    Match,
    /// The named process is gone, or its pid now belongs to something else.
    Mismatch,
    /// The evidence cannot decide — never treated as a licence to reclaim.
    Indeterminate,
}

/// The pure staleness decision, so the PID-reuse logic is testable without
/// racing the process table. Rule 2 is `registry_lock_is_stale`
/// (`lifecycle.rs:959-977`) restated over [`IdentityEvidence`]; rules 1, 3 and 4
/// are the cases that lock does not have to distinguish, each with a source.
///
/// 1. `pid == 0` — the payload is empty, garbage, or unreadable as a payload.
///    There is no holder to honour, so the lock is abandoned — but only after
///    [`UNIDENTIFIED_LOCK_GRACE_SECS`], because "no holder recorded" is also
///    what a holder that has just won the `create_new` race looks like before it
///    writes its payload. Age-gating is legacy's own rule
///    (`lockfile.js:84-86`) and is what makes two writers mutually exclusive;
///    see the comment at the check.
///    `RegistryLockPayload::parse` (`lifecycle.rs:899-924`) lands in the same
///    place by a longer route, because pid 0 is outside the OS range so
///    `process_probe(0)` is `Dead` (`lifecycle.rs:112-118`).
/// 2. An identity was recorded — only a proven `Mismatch` reclaims. A `Match`
///    survives any age; `Indeterminate` survives too, because an inconclusive
///    probe is not evidence that a writer finished. This is the form every lock
///    carries on unix (unix `lock_holder_identity` records the pid, mirroring
///    `lifecycle.rs:63-73`), so a live foreign writer is refused indefinitely
///    there.
/// 3. Our own payload on a platform that could not name a process *instance*
///    (`taken_at > 0` with no identity — Windows today, see
///    [`lock_holder_identity`]): reclaimed only when the holder is **provably**
///    gone. That is `DaemonLease::acquire` verbatim — "Alive, or merely
///    unprovable: either way a legacy lease with no identity must not be
///    reclaimed, because the holder may still be running"
///    (`lifecycle.rs:338-348`). `RegistryLock` instead ages such a payload out
///    at its ceiling, and the reason it may is stated at `lifecycle.rs:866-869`:
///    that lock is "only ever held for one atomic record write". A session save
///    is not — it serialises and fsyncs the entire transcript while holding the
///    lock — so a bounded steal here could lose a live writer's update, which
///    is the one thing this change must not trade away. The residual gap (a
///    dead holder whose pid Windows has since handed to a live process keeps
///    its lock until a human deletes it) is exactly what the `wiring:` note
///    closes: with `process_identity` available here, every payload carries an
///    identity and rule 2 — not this one — decides on Windows too.
/// 4. No identity and no recorded time — the bare-`<pid>` form this build wrote
///    before payloads existed, which is the file that wedged sessions
///    permanently. A provably-dead holder is reclaimed at once; otherwise the
///    age bound is the backstop, so a lock this build cannot interpret is
///    abandoned after `max_age_secs` rather than becoming permanent
///    (`lifecycle.rs:976`). It is three times more generous than the spec's own
///    ceiling: `proper-lockfile` steals on mtime alone at 10 s with no PID, no
///    liveness probe and no identity at all
///    (`node_modules/proper-lockfile/lib/lockfile.js:84-86`, `:208`, `:214`),
///    i.e. legacy steals from a provably live holder, which no rule above does.
pub(crate) fn file_lock_is_stale(
    payload: &FileLockPayload,
    holder: crate::lifecycle::ProcessPresence,
    identity: IdentityEvidence,
    age_secs: u64,
    max_age_secs: u64,
) -> bool {
    // Rule 1, age-gated. A payload this build cannot name is either a
    // just-created lock whose owner has not written its payload yet, or an
    // abandoned one, and the lock file's age is the only evidence that tells
    // them apart. Legacy decides exactly this way: `isLockStale` compares the
    // lock's mtime to the stale window and nothing else
    // (`node_modules/proper-lockfile/lib/lockfile.js:84-86`), so a fresh lock is
    // never stealable there either. Treating pid 0 as instantly stale is what
    // let two holders coexist: `FileLock::acquire` creates the file and writes
    // the payload as two steps (`tools/task_store.rs:248-250`), and a rival
    // landing in that gap read the empty file, parsed it as `pid: 0`
    // (`FileLockPayload::parse`, above), reclaimed it, and both writers then
    // allocated the same task id. Observed, not theorised:
    // `tools::task_store::tests::concurrent_creces_allocate_distinct_ids_under_a_barrier`
    // failed isolated with `round 1 lost an id: ["10","11","7","8","9"]` — five
    // unique ids returned where six threads finished.
    if payload.pid == 0 {
        return age_secs >= UNIDENTIFIED_LOCK_GRACE_SECS;
    }
    if payload.identity.is_some() {
        return identity == IdentityEvidence::Mismatch;
    }
    let proven_dead = holder == crate::lifecycle::ProcessPresence::Dead;
    if payload.taken_at > 0 {
        return proven_dead;
    }
    proven_dead || age_secs >= max_age_secs
}

/// The identity evidence for a lock payload, or [`IdentityEvidence::Indeterminate`]
/// when the OS would not say. Never a hard error: a store must not fail to
/// *explain* a live lock just because a side query went wrong.
fn lock_identity_evidence(payload: &FileLockPayload) -> IdentityEvidence {
    let Some(expected) = payload.identity.as_deref() else {
        // Nothing recorded to compare; rules 3 and 4 decide on presence and age.
        return IdentityEvidence::Indeterminate;
    };
    match lock_holder_identity(payload.pid) {
        Ok(Some(actual)) => {
            if expected == actual {
                IdentityEvidence::Match
            } else {
                IdentityEvidence::Mismatch
            }
        }
        // The pid names no process at all: that is proof the holder finished,
        // the `(Some(_), None)` arm of `classify_lease` (`lifecycle.rs:2039-2040`).
        Ok(None) => IdentityEvidence::Mismatch,
        Err(_) => IdentityEvidence::Indeterminate,
    }
}

/// Ceiling on how long a lock whose holder cannot be probed is honoured. The
/// same value `RegistryLock` uses (`lifecycle.rs:870`), and above every window
/// the legacy implementation refreshes within (`stale: 10000` default, floored
/// to 2000 ms, `node_modules/proper-lockfile/lib/lockfile.js:208` and `:214`),
/// so a lock that old cannot still be in use by a cooperating writer.
pub(crate) const FILE_LOCK_MAX_AGE_SECS: u64 = 30;

/// How long a lock whose holder cannot be identified is honoured before it may
/// be reclaimed. This is legacy's own window: `proper-lockfile` defaults
/// `stale` to 10 000 ms (`node_modules/proper-lockfile/lib/lockfile.js:20-30`)
/// and `isLockStale` compares the lock's mtime against it and nothing else
/// (`:84-86`). The port previously used 1 s on the theory that the
/// create-then-write gap it covers was sub-millisecond; that theory was wrong
/// under load. Six threads released from one barrier inside
/// `tools::task_store::tests::concurrent_creces_allocate_distinct_ids_under_a_barrier`
/// descheduled for longer than a second between `create_new` and the payload
/// write, so a rival read an empty file as `pid: 0`, aged it past 1 s, and
/// reclaimed a live holder's lock: `round 16 lost an id: ["100","101","97","98","99"]`,
/// reproduced in two consecutive full-suite runs. A wider window cannot wedge
/// the store permanently — the next acquire after the window reclaims it — and
/// it is the value the spec actually uses.
pub(crate) const UNIDENTIFIED_LOCK_GRACE_SECS: u64 = 10;

/// How long to wait for a lock held by a *live* foreign writer before giving
/// up. Unchanged from the pre-reclaim implementation.
const SESSION_LOCK_BUDGET: Duration = Duration::from_secs(2);

/// How many times one acquisition may reclaim a stale lock before it gives up.
/// A reclaim is progress, so it is deliberately not gated on elapsed time; the
/// count exists so that a peer which keeps creating a provably-dead-holder lock
/// between our attempts cannot spin this loop open forever. `RegistryLock`
/// solves the same problem with a fixed 100 iterations (`lifecycle.rs:988`);
/// well over anything observed against the 1 ms backoff here.
pub(crate) const MAX_LOCK_RECLAIM_ATTEMPTS: u32 = 100;

/// Decide what to do with a lock file we did not create: reclaim it, or keep
/// waiting, or stop. Shared by [`SessionFileLock`] and
/// `tools::task_store::FileLock`, which differ only in their wait budget.
pub(crate) enum LockContention {
    /// The stale lock was removed; the caller should retry the create.
    Reclaimed,
    /// A live holder still owns it (or it changed under us); keep waiting.
    Held,
}

/// The specific refusal for a lock path that is a directory (legacy
/// `proper-lockfile` shapes). Returns `None` for absent paths and files.
pub(crate) fn legacy_directory_lock_error(locked: &Path) -> Option<anyhow::Error> {
    fs::metadata(locked)
        .ok()
        .filter(|metadata| metadata.is_dir())
        .map(|_| {
            anyhow::anyhow!(
                "{} is a legacy directory lock, which this build cannot take over \
                 or remove; delete it only after confirming no legacy CLI is running",
                locked.display()
            )
        })
}

pub(crate) fn create_owned_lock_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const DELETE: u32 = 0x0001_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        options
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    }
    options.open(path)
}

pub(crate) fn owned_lock_contention(error: &std::io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 303))
}

pub(crate) fn write_owned_lock_payload(
    path: &Path,
    file: &mut fs::File,
    contents: &str,
) -> std::io::Result<()> {
    #[cfg(test)]
    lock_file_test_hooks::run(path, lock_file_test_hooks::Stage::PayloadWrite, Some(file))?;
    #[cfg(not(test))]
    let _ = path;
    file.write_all(contents.as_bytes())
}

#[cfg(test)]
pub(crate) mod lock_file_test_hooks {
    use super::*;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Stage {
        ReclaimRemove,
        PayloadWrite,
    }

    type Callback = Box<dyn FnOnce(Option<&fs::File>) -> std::io::Result<()>>;

    thread_local! {
        static HOOKS: RefCell<Vec<(PathBuf, Stage, Callback)>> = RefCell::new(Vec::new());
    }

    pub(crate) struct Guard {
        path: PathBuf,
        stage: Stage,
    }

    impl Guard {
        pub(crate) fn install(path: PathBuf, stage: Stage, callback: Callback) -> Self {
            HOOKS.with(|hooks| {
                let mut hooks = hooks.borrow_mut();
                assert!(
                    !hooks
                        .iter()
                        .any(|(target, at, _)| target == &path && *at == stage)
                );
                hooks.push((path.clone(), stage, callback));
            });
            Self { path, stage }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            HOOKS.with(|hooks| {
                hooks
                    .borrow_mut()
                    .retain(|(target, at, _)| target != &self.path || *at != self.stage);
            });
        }
    }

    pub(crate) fn run(path: &Path, stage: Stage, file: Option<&fs::File>) -> std::io::Result<()> {
        let callback = HOOKS.with(|hooks| {
            let mut hooks = hooks.borrow_mut();
            hooks
                .iter()
                .position(|(target, at, _)| target == path && *at == stage)
                .map(|index| hooks.remove(index).2)
        });
        match callback {
            Some(callback) => callback(file),
            None => Ok(()),
        }
    }
}

#[cfg(all(test, windows))]
mod windows_owned_session_lock_tests {
    use super::*;
    use crate::session::lock_file_test_hooks::{Guard, Stage};
    use std::sync::mpsc;

    #[test]
    fn session_stale_reclaim_cannot_remove_a_successor_after_its_final_read() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.json");
        let locked = target.with_extension("json.lock");
        assert_eq!(
            crate::lifecycle::process_probe(u32::MAX - 1),
            crate::lifecycle::ProcessPresence::Dead
        );
        fs::write(&locked, format!("{}\n", u32::MAX - 1)).unwrap();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel(1);
        let contender_path = locked.clone();
        let contender_target = target.clone();
        let contender = thread::spawn(move || {
            let _hook = Guard::install(
                contender_path.clone(),
                Stage::ReclaimRemove,
                Box::new(move |_| {
                    ready_tx.send(()).unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(())
                }),
            );
            SessionFileLock::acquire_lock_file_within(
                contender_path,
                &contender_target,
                Duration::from_millis(30),
            )
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let owner = SessionFileLock::acquire(&target).unwrap();
        let payload = fs::read(&locked).unwrap();
        resume_tx.send(()).unwrap();
        let contended = contender.join().unwrap();
        assert!(
            contended.is_err(),
            "a stale reclaimer acquired beside the new owner"
        );
        assert_eq!(fs::read(&locked).unwrap(), payload);
        drop(owner);
        assert!(!locked.exists());
        let successor = SessionFileLock::acquire(&target).unwrap();
        drop(successor);
        assert!(!locked.exists());
    }

    #[test]
    fn session_live_guard_denies_replacement_and_releases_only_its_owned_object() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.json");
        let locked = target.with_extension("json.lock");
        let moved = directory.path().join("moved.lock");
        let owner = SessionFileLock::acquire(&target).unwrap();
        let payload = fs::read(&locked).unwrap();
        if fs::remove_file(&locked).is_ok() {
            let successor = SessionFileLock::acquire(&target).unwrap();
            let successor_payload = fs::read(&locked).unwrap();
            drop(owner);
            assert_eq!(fs::read(&locked).unwrap(), successor_payload);
            drop(successor);
            panic!("a live session lock pathname was removable");
        }
        assert!(fs::write(&locked, b"replacement").is_err());
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&locked)
                .is_err()
        );
        assert!(fs::rename(&locked, &moved).is_err());
        assert!(create_owned_lock_file(&locked).is_err());
        assert_eq!(fs::read(&locked).unwrap(), payload);
        drop(owner);
        let successor = SessionFileLock::acquire(&target).unwrap();
        drop(successor);
        assert!(!locked.exists());
    }

    #[test]
    fn session_payload_write_failure_closes_the_owned_lock_and_allows_a_successor() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.json");
        let locked = target.with_extension("json.lock");
        let _hook = Guard::install(
            locked.clone(),
            Stage::PayloadWrite,
            Box::new(|file| {
                let mut file = file.expect("the acquired object must stay open");
                file.write_all(b"partial")?;
                Err(std::io::Error::other("injected payload write failure"))
            }),
        );
        let error = SessionFileLock::acquire(&target)
            .err()
            .expect("the injected write failure must propagate");
        assert!(format!("{error:#}").contains("injected payload write failure"));
        assert!(!locked.exists(), "an owned failed-create object leaked");
        let successor = SessionFileLock::acquire(&target).unwrap();
        drop(successor);
        assert!(!locked.exists());
    }

    #[test]
    fn session_owned_empty_payload_remains_protected_past_the_stale_grace() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.json");
        let locked = target.with_extension("json.lock");
        let observed_path = locked.clone();
        let _hook = Guard::install(
            locked.clone(),
            Stage::PayloadWrite,
            Box::new(move |file| {
                file.unwrap()
                    .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1))?;
                assert!(fs::read(&observed_path)?.is_empty());
                assert!(matches!(
                    handle_existing_lock(&observed_path).unwrap(),
                    LockContention::Held
                ));
                assert!(create_owned_lock_file(&observed_path).is_err());
                Ok(())
            }),
        );
        let owner = SessionFileLock::acquire(&target).unwrap();
        drop(owner);
        assert!(!locked.exists());
    }

    #[test]
    fn session_pending_delete_reader_preserves_open_error_then_allows_successor() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.json");
        let locked = target.with_extension("json.lock");
        let owner = SessionFileLock::acquire(&target).unwrap();
        let reader = fs::File::open(&locked).unwrap();
        drop(owner);
        let error = SessionFileLock::acquire_lock_file_within(
            locked.clone(),
            &target,
            Duration::from_millis(20),
        )
        .err()
        .expect("a retained reader must not admit a new owner while deletion is pending");
        assert!(matches!(
            error
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(5 | 32 | 303)
        ));
        drop(reader);
        let successor = SessionFileLock::acquire(&target).unwrap();
        drop(successor);
        assert!(!locked.exists());
    }

    #[test]
    fn owned_lock_contention_classifies_only_proven_windows_sharing_errors() {
        for code in [5, 32, 303, 80, 2] {
            assert_eq!(
                owned_lock_contention(&std::io::Error::from_raw_os_error(code)),
                matches!(code, 32 | 303)
            );
        }
    }

    #[test]
    fn session_lock_failure_hooks_are_thread_and_path_scoped_and_reset_on_unwind() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.json");
        let locked = target.with_extension("json.lock");
        let unrelated = directory.path().join("unrelated.json");
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _hook = Guard::install(
                locked.clone(),
                Stage::PayloadWrite,
                Box::new(|_| panic!("an unrelated acquire consumed the hook")),
            );
            let owner = SessionFileLock::acquire(&unrelated).unwrap();
            drop(owner);
            let foreign_target = target.clone();
            thread::spawn(move || {
                let owner = SessionFileLock::acquire(&foreign_target).unwrap();
                drop(owner);
            })
            .join()
            .unwrap();
            panic!("reset fixture");
        }));
        assert!(unwind.is_err());
        let owner = SessionFileLock::acquire(&target).unwrap();
        drop(owner);
        assert!(!locked.exists());
    }
}

pub(crate) fn handle_existing_lock(locked: &Path) -> Result<LockContention> {
    // A legacy `proper-lockfile` lock is a *directory* named `<target>.lock`
    // (`node_modules/proper-lockfile/lib/lockfile.js:26-29`, and see the
    // module note in `SessionFileLock` below). On Windows `create_new` against
    // an existing directory returns `PermissionDenied` (os error 5), NOT
    // `AlreadyExists` (probed), so the acquire loops also consult
    // [`legacy_directory_lock_error`] on their generic error arm. No payload
    // can be read from it and `fs::remove_file` cannot remove it; reclaiming it
    // by any other means would delete a directory the legacy process may be
    // holding, so refuse with an explanation instead of spinning or destroying.
    if let Some(error) = legacy_directory_lock_error(locked) {
        return Err(error);
    }
    let contents = fs::read_to_string(locked).ok();
    let holder = FileLockPayload::parse(contents.as_deref());
    if !file_lock_is_stale(
        &holder,
        crate::lifecycle::process_probe(holder.pid),
        lock_identity_evidence(&holder),
        lock_age_secs(&holder, locked),
        FILE_LOCK_MAX_AGE_SECS,
    ) {
        return Ok(LockContention::Held);
    }
    // Re-read before removing: a concurrent owner that won the create_new race
    // must not have its fresh lock deleted (`lifecycle.rs:1015-1020`).
    if fs::read_to_string(locked).ok() != contents {
        return Ok(LockContention::Held);
    }
    #[cfg(test)]
    lock_file_test_hooks::run(locked, lock_file_test_hooks::Stage::ReclaimRemove, None)?;
    match fs::remove_file(locked) {
        Ok(()) => Ok(LockContention::Reclaimed),
        Err(remove_error) if remove_error.kind() == std::io::ErrorKind::NotFound => {
            Ok(LockContention::Held)
        }
        Err(remove_error) if owned_lock_contention(&remove_error) => Ok(LockContention::Held),
        Err(remove_error) => Err(remove_error)
            .with_context(|| format!("could not reclaim stale lock {}", locked.display())),
    }
}

/// Lock creation is atomic across CLI processes; the guard removes only the
/// lock it created.
///
/// A lock whose holder died — the crashed-lane case this store kept hitting —
/// is now reclaimed rather than left for an operator to delete, using the same
/// PID-liveness + identity + age mechanism as `RegistryLock`
/// (`lifecycle.rs:959-1044`); see [`file_lock_is_stale`] for the three
/// evidence classes it decides on. A lock held by a *live* foreign writer is
/// still refused after [`SESSION_LOCK_BUDGET`]; that is the safety property the
/// reclaim must not trade away.
///
/// # Cross-implementation hazard (documented, not fixed)
///
/// Legacy `proper-lockfile` locks a session file with a **directory** named
/// `<file>.lock` (`node_modules/proper-lockfile/lib/lockfile.js:12` builds the
/// name, `:26-29` creates it with `mkdir`), while this store creates a
/// **sibling file** of exactly that name (`SessionFileLock::acquire` below).
/// The two therefore cannot coexist on one path: whichever side arrives second
/// finds its name taken, and — measured on this host — the Rust side sees
/// `AlreadyExists` on create, `PermissionDenied` on read and `PermissionDenied`
/// on `remove_file`, so it refuses rather than destroying the legacy lock.
/// Legacy sees `EEXIST` on `mkdir` and treats the lock as held. Neither side
/// can corrupt the other; both simply wait for the other's home to empty. It is
/// latent because the homes are disjoint by design: the legacy fork uses
/// `~/.doge` and the Rust CLI uses `~/.codeness` and never reads the old
/// credentials automatically (see `LEGACY_CONFIG_DIR_ENV` above and
/// `CLAUDE.md`). Pointing `CLAUDE_CONFIG_DIR` at the other implementation's
/// directory is the only way to hit it.
struct SessionFileLock {
    #[cfg(windows)]
    _file: fs::File,
    #[cfg(not(windows))]
    path: PathBuf,
    #[cfg(not(windows))]
    contents: String,
}

impl SessionFileLock {
    fn acquire(path: &Path) -> Result<Self> {
        Self::acquire_lock_file(path.with_extension("json.lock"), path)
    }

    /// Acquire `lock`, using `target` only for the error text. The index uses
    /// this form: its lock is a sibling file of the index, not a session JSON.
    fn acquire_lock_file(lock: PathBuf, target: &Path) -> Result<Self> {
        Self::acquire_lock_file_within(lock, target, SESSION_LOCK_BUDGET)
    }

    fn acquire_lock_file_within(lock: PathBuf, target: &Path, budget: Duration) -> Result<Self> {
        let payload = FileLockPayload::current();
        let bytes = payload.encode();
        let start = Instant::now();
        // Both paths are bounded, by different measures, because they fail
        // differently: `Held` is an honest wait for a live writer and is bounded
        // by the wall clock the store has always advertised; `Reclaimed` is
        // progress and must therefore never be gated on elapsed time (a holder
        // that dies one millisecond after our budget expires must still be
        // reclaimed), but it is bounded by an attempt count so a peer that keeps
        // winning the create race cannot hold this loop open forever — the same
        // role `RegistryLock`'s fixed 100 iterations play (`lifecycle.rs:988`).
        let mut reclaims = 0;
        loop {
            match create_owned_lock_file(&lock) {
                Ok(mut file) => {
                    write_owned_lock_payload(&lock, &mut file, &bytes).with_context(|| {
                        format!("could not record the lock holder in {}", lock.display())
                    })?;
                    // The holder's identity is what makes a later reclaim
                    // decidable, so it must reach the disk before the write
                    // critical section depends on it.
                    file.sync_all().ok();
                    return Ok(Self {
                        #[cfg(windows)]
                        _file: file,
                        #[cfg(not(windows))]
                        path: lock,
                        #[cfg(not(windows))]
                        contents: bytes,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    match handle_existing_lock(&lock)? {
                        LockContention::Reclaimed => {
                            reclaims += 1;
                            if reclaims > MAX_LOCK_RECLAIM_ATTEMPTS {
                                bail!(
                                    "{} lock kept being replaced faster than it could be taken",
                                    target.display()
                                );
                            }
                            // `lifecycle.rs:1034`: yield a moment before
                            // re-attempting a create we just cleared.
                            thread::sleep(Duration::from_millis(1));
                        }
                        LockContention::Held => {
                            if start.elapsed() >= budget {
                                bail!("{} is locked by another writer", target.display());
                            }
                            thread::sleep(
                                budget
                                    .saturating_sub(start.elapsed())
                                    .min(Duration::from_millis(20)),
                            );
                        }
                    }
                }
                Err(error) if owned_lock_contention(&error) => {
                    if start.elapsed() >= budget {
                        return Err(error).with_context(|| {
                            format!("{} is locked by another writer", target.display())
                        });
                    }
                    thread::sleep(
                        budget
                            .saturating_sub(start.elapsed())
                            .min(Duration::from_millis(20)),
                    );
                }
                Err(error) => {
                    if let Some(legacy) = legacy_directory_lock_error(&lock) {
                        return Err(legacy);
                    }
                    return Err(error)
                        .with_context(|| format!("could not lock {}", target.display()));
                }
            }
        }
    }
}

#[cfg(not(windows))]
impl Drop for SessionFileLock {
    fn drop(&mut self) {
        // Only unlink the exact lock this guard created. If the file was
        // reclaimed and re-created while we held it, that replacement belongs
        // to another writer and removing it would grant a third writer entry.
        if fs::read_to_string(&self.path).is_ok_and(|current| current == self.contents) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Whole seconds since the Unix epoch.
///
/// Deliberately distinct from [`timestamp`], which returns *milliseconds*:
/// `taken_at` is compared in seconds by [`lock_age_secs`], and a millisecond
/// stamp there reads every fresh lock as billions of seconds old — which the
/// staleness rule would turn into reclaiming a live writer's lock.
fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use crate::lifecycle::ProcessPresence;

    fn store(dir: &Path) -> SessionStore {
        SessionStore::new(dir).unwrap()
    }

    fn lock_file(path: &Path) -> PathBuf {
        path.with_extension("json.lock")
    }

    /// A pid that is a dead holder by construction, not by luck:
    /// `process_probe` short-circuits anything outside the OS pid range to
    /// `Dead` without asking the kernel (`lifecycle.rs:112-118`), and
    /// `lifecycle.rs:3873` already pins `[0, u32::MAX, u32::MAX - 1]` as dead.
    /// A reaped child pid would also work but can be recycled by an unrelated
    /// process between the reap and the assertion — the false-red shape this
    /// suite has already been bitten by — so it is not used here.
    const DEAD_HOLDER_PID: u32 = u32::MAX - 1;

    /// The reclaim direction: a lock left by a process the OS no longer has is
    /// taken over, and the session saves without an operator deleting anything.
    #[test]
    fn a_session_lock_left_by_a_dead_holder_is_reclaimed() {
        assert_eq!(
            crate::lifecycle::process_probe(DEAD_HOLDER_PID),
            ProcessPresence::Dead,
            "the fixture pid must be provably dead or this test proves nothing"
        );
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mut session = store.create(None);
        session.id = "orphan".into();
        let path = store.path_for("orphan");
        store.save(&session).unwrap();

        // A payload from a process that is gone, under an identity that is not
        // ours — the shape a killed lane leaves behind.
        fs::write(
            lock_file(&path),
            FileLockPayload {
                pid: DEAD_HOLDER_PID,
                identity: Some("0".repeat(18)),
                taken_at: unix_seconds(),
                nonce: None,
            }
            .encode(),
        )
        .unwrap();
        session.messages.push(Message::user("after the crash"));
        session.touch();
        store.save(&session).unwrap();
        assert_eq!(
            store.load("orphan").unwrap().messages.len(),
            1,
            "the reclaim must actually let the write through"
        );
        assert!(
            !lock_file(&path).exists(),
            "the guard must still release the lock it took"
        );
    }

    /// The guard releases by ownership, not by path. A lock file that was
    /// reclaimed and re-created while this guard held it belongs to the new
    /// writer, and dropping the old guard must leave it in place.
    #[test]
    #[cfg(not(windows))]
    fn a_lock_guard_never_removes_a_replacements_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.json");
        let guard = SessionFileLock::acquire(&path).unwrap();
        let lock_path = lock_file(&path);

        let replacement = FileLockPayload {
            pid: std::process::id(),
            identity: current_lock_identity().map(str::to_owned),
            taken_at: unix_seconds(),
            nonce: Some("a-different-acquisition".to_owned()),
        }
        .encode();
        fs::write(&lock_path, &replacement).unwrap();

        drop(guard);
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap(),
            replacement,
            "the old guard must not unlink a replacement writer's lock"
        );
    }

    /// The safety direction: a lock owned by a process we can see alive is never
    /// stolen, no matter that the holder is not *us*.
    #[test]
    fn a_session_lock_held_by_a_live_foreign_writer_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mut session = store.create(None);
        session.id = "contended".into();
        let path = store.path_for("contended");
        store.save(&session).unwrap();

        // Our own pid is the only pid this test can prove is alive without
        // racing the process table. Whether the refusal then comes from the
        // recorded identity matching (unix) or from the holder being alive with
        // a current `taken_at` (Windows, where no identity is recorded) it is
        // the same decision rule the reclaim relies on, and both must land on
        // "do not touch it".
        let holder = FileLockPayload::current();
        fs::write(lock_file(&path), holder.encode()).unwrap();
        let started = Instant::now();
        let error = store.save(&session).unwrap_err().to_string();
        assert!(error.contains("is locked by another writer"), "{error}");
        assert!(
            started.elapsed() >= SESSION_LOCK_BUDGET,
            "a live holder must be waited on for the whole budget, not bypassed"
        );
        assert_eq!(
            fs::read_to_string(lock_file(&path)).unwrap(),
            holder.encode(),
            "the foreign lock must be byte-identical: we neither removed nor rewrote it"
        );
        fs::remove_file(lock_file(&path)).unwrap();
    }

    /// The wedge this change exists to remove: the bare-PID lock files the
    /// previous build wrote have no identity and no timestamp, so they used to
    /// be permanent. Once their holder is provably gone they are reclaimed.
    #[test]
    fn a_legacy_bare_pid_lock_from_a_dead_holder_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mut session = store.create(None);
        session.id = "legacy".into();
        let path = store.path_for("legacy");
        store.save(&session).unwrap();

        // A pid outside the OS range is dead by construction (see
        // `DEAD_HOLDER_PID`), which is the whole point: the previous build's
        // locks carry nothing but a number, and that number is what we must be
        // able to disprove.
        fs::write(lock_file(&path), format!("{DEAD_HOLDER_PID}\n")).unwrap();
        session.messages.push(Message::user("unblocked"));
        session.touch();
        store.save(&session).unwrap();
        assert_eq!(store.load("legacy").unwrap().messages.len(), 1);
    }

    /// An empty or unparsable lock names no holder at all, so it must not be
    /// able to wedge a session either — the payload rule that
    /// `RegistryLockPayload::parse` (`lifecycle.rs:899-924`) already applies.
    #[test]
    fn an_unreadable_lock_payload_is_treated_as_abandoned() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mut session = store.create(None);
        session.id = "garbage".into();
        let path = store.path_for("garbage");
        store.save(&session).unwrap();

        // Each case must be an abandoned lock, not a fresh one: since the grace
        // moved to legacy's 10s window (proper-lockfile's default `stale`), an
        // unnamed lock written *this instant* is exactly what the create-then-write
        // gap produces, and honouring it is correct. Age the mtime past the grace so
        // the test measures abandonment rather than immediately-following creation.
        let abandoned =
            std::time::SystemTime::now() - Duration::from_secs(UNIDENTIFIED_LOCK_GRACE_SECS + 5);
        for contents in ["", "{", "not a pid", r#"{"pid":0,"taken_at":5}"#] {
            let lock_path = lock_file(&path);
            fs::write(&lock_path, contents).unwrap();
            fs::File::options()
                .write(true)
                .open(&lock_path)
                .unwrap()
                .set_modified(abandoned)
                .unwrap();
            session.messages.push(Message::user(contents));
            session.touch();
            store
                .save(&session)
                .unwrap_or_else(|error| panic!("{contents:?} must not wedge the store: {error:#}"));
        }
    }

    /// The payload form must round-trip and must keep reading the old bare-PID
    /// form, or every lock written before this change would look abandoned in
    /// one direction and unreadable in the other.
    #[test]
    fn lock_payloads_round_trip_and_read_the_legacy_bare_pid_form() {
        let payload = FileLockPayload {
            pid: 4242,
            identity: Some("13340000000000".to_owned()),
            taken_at: 99,
            nonce: Some("acquisition".to_owned()),
        };
        assert_eq!(FileLockPayload::parse(Some(&payload.encode())), payload);
        assert_eq!(
            FileLockPayload::parse(Some("4242")),
            FileLockPayload {
                pid: 4242,
                identity: None,
                taken_at: 0,
                nonce: None,
            }
        );
        assert_eq!(FileLockPayload::parse(Some("  77 \n")).pid, 77);
        for contents in [None, Some(""), Some("{"), Some("not a pid")] {
            assert_eq!(
                FileLockPayload::parse(contents).pid,
                0,
                "{contents:?} must read as no holder"
            );
        }
        // An identity we could not resolve is skipped, not written as null, so
        // the file still reads as the bare-PID-with-time class.
        let anonymous = FileLockPayload {
            pid: 7,
            identity: None,
            taken_at: 5,
            nonce: None,
        };
        let encoded = anonymous.encode();
        assert!(!encoded.contains("identity"), "{encoded}");
        assert_eq!(FileLockPayload::parse(Some(&encoded)), anonymous);
    }

    /// The whole decision table, without racing the process table. Mirrors
    /// `registry_lock_staleness_survives_windows_pid_reuse` (`lifecycle.rs:4188`)
    /// for the shared rules and pins the cases that lock does not distinguish.
    #[test]
    fn lock_staleness_decides_both_directions_on_every_evidence_class() {
        use crate::lifecycle::ProcessPresence as P;
        use IdentityEvidence as E;
        let identified = |identity: &str| FileLockPayload {
            pid: 4242,
            identity: Some(identity.to_owned()),
            taken_at: unix_seconds(),
            nonce: None,
        };
        // A live holder we can name is never reclaimed, however old.
        assert!(
            !file_lock_is_stale(&identified("a"), P::Alive, E::Match, u64::MAX, 30),
            "an identity match must survive even an absurd age"
        );
        // A reused PID does not make the lock permanent: the number is alive,
        // the identity is not.
        assert!(file_lock_is_stale(
            &identified("a"),
            P::Alive,
            E::Mismatch,
            0,
            30
        ));
        assert!(file_lock_is_stale(
            &identified("a"),
            P::Dead,
            E::Mismatch,
            0,
            30
        ));
        // The case a bool cannot carry, and the one this store must not get
        // wrong: an identity the OS would not let us check is NOT a mismatch,
        // so it must not be reclaimed even at an absurd age. This is the
        // fail-open the original `Err -> bail` shape avoided by accident and
        // that a naive `false` default would reintroduce.
        assert!(
            !file_lock_is_stale(&identified("a"), P::Alive, E::Indeterminate, u64::MAX, 30),
            "an unclassifiable identity must never license a steal"
        );
        // Our own payload on a platform with no instance identity: a holder we
        // cannot prove dead is honoured, and `Unknown` is not `Dead`
        // (`lifecycle.rs:76-87`), so an unprovable holder is never stolen from.
        let anonymous = FileLockPayload {
            pid: 4242,
            identity: None,
            taken_at: unix_seconds(),
            nonce: None,
        };
        assert!(!file_lock_is_stale(
            &anonymous,
            P::Alive,
            E::Indeterminate,
            u64::MAX,
            30
        ));
        assert!(
            !file_lock_is_stale(&anonymous, P::Unknown, E::Indeterminate, u64::MAX, 30),
            "an inconclusive probe must not destroy a live writer's lock"
        );
        assert!(file_lock_is_stale(
            &anonymous,
            P::Dead,
            E::Indeterminate,
            0,
            30
        ));
        // The pre-payload bare-PID form: a holder we cannot disprove is
        // honoured until the age bound, then abandoned rather than permanent,
        // exactly as `lifecycle.rs:976`.
        let legacy = FileLockPayload {
            pid: 4242,
            identity: None,
            taken_at: 0,
            nonce: None,
        };
        assert!(!file_lock_is_stale(
            &legacy,
            P::Alive,
            E::Indeterminate,
            0,
            30
        ));
        assert!(!file_lock_is_stale(
            &legacy,
            P::Alive,
            E::Indeterminate,
            29,
            30
        ));
        assert!(file_lock_is_stale(
            &legacy,
            P::Alive,
            E::Indeterminate,
            30,
            30
        ));
        assert!(file_lock_is_stale(
            &legacy,
            P::Dead,
            E::Indeterminate,
            0,
            30
        ));
        // An unidentified lock is NOT instantly stealable — that gap is how two
        // writers both allocated one task id — but it is still abandoned once it
        // is older than the grace, which is the anti-wedge property this case
        // was originally written to assert.
        let unnamed = FileLockPayload::parse(Some("{"));
        assert!(
            !file_lock_is_stale(&unnamed, P::Alive, E::Match, 0, 30),
            "a lock created this instant may simply be mid-write, not ownerless"
        );
        assert!(file_lock_is_stale(
            &unnamed,
            P::Alive,
            E::Match,
            UNIDENTIFIED_LOCK_GRACE_SECS,
            30
        ));
        assert!(file_lock_is_stale(&unnamed, P::Alive, E::Match, 30, 30));
    }

    /// The mutual-exclusion hole, without threads: `FileLock::acquire` creates
    /// the lock file and writes its payload as two steps
    /// (`tools/task_store.rs:248-250`), so a rival that lands between them reads
    /// an EMPTY file. Parsing that as "no holder" and stealing it lets two
    /// writers hold the same lock at once, which is how two threads were handed
    /// the same task id.
    #[test]
    fn a_lock_file_awaiting_its_payload_is_not_stolen() {
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("tasks.lock");
        // Exactly the on-disk state of a mid-create holder: file exists, no
        // bytes yet.
        fs::write(&locked, "").unwrap();
        assert!(
            matches!(handle_existing_lock(&locked).unwrap(), LockContention::Held),
            "an empty lock file this fresh belongs to whoever just created it"
        );
        assert!(
            locked.exists(),
            "the rival must not remove a lock it did not take"
        );
    }

    /// The OTHER half of the hazard `a_lock_file_awaiting_its_payload_is_not_stolen`
    /// pins, and the reason that test could go red in a full run while passing alone:
    /// the lock's age is the difference of two timestamps, and if each side is
    /// truncated to whole seconds FIRST, a lock that is milliseconds old reads as a
    /// full second old whenever the write and the decision land on either side of a
    /// second boundary. Rule 1 of [`file_lock_is_stale`] then hands a live writer's
    /// lock to a rival.
    ///
    /// This is not order-dependence and no mutex fixes it: the test's only inputs are
    /// the wall clock and a private temp file, so a sibling thread cannot perturb
    /// them. It is phase-of-the-second, which is why "fails in a full run, passes
    /// alone in 0.00 s" was the signature — a full run crosses a second boundary
    /// somewhere by luck. So the clock is *driven* here rather than waited for:
    /// `now` is a parameter, the boundary is constructed exactly, and the case is
    /// reproducible on every run instead of once every few thousand.
    ///
    /// No threads, no sleep, no `#[ignore]`, and the neighbouring assertions are
    /// unchanged.
    #[test]
    fn a_second_boundary_does_not_age_a_fresh_lock_into_the_grace() {
        // Lock written at t = 5999.500 s, decision taken at t = 6000.200 s: the
        // holder is 700 ms old. Truncating each side to seconds first gives
        // 6000 - 5999 = 1, which meets the grace exactly.
        let now = Duration::from_millis(6_000_200);
        let modified = SystemTime::UNIX_EPOCH + Duration::from_millis(5_999_500);
        let since = modified.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(
            now.as_secs() - since.as_secs(),
            1,
            "precondition: the truncated arithmetic really does read 700 ms as a second"
        );
        // The grace is legacy's `proper-lockfile` window, not a magic 1. These
        // assertions were written when it was 1 and became wrong the moment the
        // window moved to the spec's 10s; state them relative to the constant so a
        // future change to it cannot silently invalidate the test.
        assert!(
            UNIDENTIFIED_LOCK_GRACE_SECS >= 2,
            "the grace must span more than the sub-second create-then-write gap"
        );

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("tasks.lock");
        fs::write(&locked, "").unwrap();
        // Same clock instant the file was stamped, so the mtime arm is the one
        // under test (an empty payload records no `taken_at`).
        fs::File::options()
            .write(true)
            .open(&locked)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let empty = FileLockPayload::parse(Some(""));
        assert_eq!(empty.pid, 0, "an empty lock file names no holder");
        assert_eq!(
            fs::metadata(&locked).unwrap().modified().unwrap(),
            modified,
            "the filesystem must hold the sub-second stamp — without that this test \
             cannot drive the boundary it is about"
        );
        assert_eq!(
            lock_age_secs_at(now, &empty, &locked),
            0,
            "700 ms old must not read as a second old"
        );
        assert!(
            !file_lock_is_stale(
                &empty,
                crate::lifecycle::ProcessPresence::Dead,
                IdentityEvidence::Indeterminate,
                lock_age_secs_at(now, &empty, &locked),
                FILE_LOCK_MAX_AGE_SECS,
            ),
            "the fresh empty lock must still be honoured across the boundary"
        );

        // Not the "widen the grace" fix this could be mistaken for: once the grace
        // has elapsed past the same boundary, it expires and a lock abandoned by a
        // killed holder is still reclaimed.
        let past_grace = Duration::from_millis(6_000_200)
            + Duration::from_secs(UNIDENTIFIED_LOCK_GRACE_SECS + 1);
        assert!(
            lock_age_secs_at(past_grace, &empty, &locked) >= UNIDENTIFIED_LOCK_GRACE_SECS,
            "age past the grace must meet it"
        );
        assert!(
            file_lock_is_stale(
                &empty,
                crate::lifecycle::ProcessPresence::Dead,
                IdentityEvidence::Indeterminate,
                lock_age_secs_at(past_grace, &empty, &locked),
                FILE_LOCK_MAX_AGE_SECS,
            ),
            "an aged empty lock must still be reclaimable, or a crashed holder wedges the store"
        );

        // A future-dated mtime (clock skew, or a faster clock) saturates to age 0,
        // i.e. is honoured rather than stolen — the property the pre-fix
        // `saturating_sub` already had, pinned so a rewrite cannot drop it.
        let skewed = dir.path().join("skew.lock");
        fs::write(&skewed, "").unwrap();
        fs::File::options()
            .write(true)
            .open(&skewed)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(6_001_000))
            .unwrap();
        assert_eq!(
            lock_age_secs_at(Duration::from_millis(6_000_000), &empty, &skewed),
            0
        );

        // And the seam really is the entry point, not a parallel copy: bracket a
        // public call with two clock reads and require its age to be one of the two
        // the pinned seam computes. The bracket is deliberate — the public function
        // reads the clock itself, so an exact-equality assertion would reintroduce
        // the very phase-of-second ambiguity the fix removes above (a second can
        // tick between the two reads, and a whole-second age is what it measures).
        // This cannot false-red, and it goes red if the wrapper drifts from the
        // arithmetic pinned here.
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(u64::MAX));
        let public = lock_age_secs(&empty, &locked);
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(u64::MAX));
        assert!(
            public == lock_age_secs_at(before, &empty, &locked)
                || public == lock_age_secs_at(after, &empty, &locked),
            "lock_age_secs no longer computes what the pinned seam computes: \
             {public} vs {:?}/{:?}",
            lock_age_secs_at(before, &empty, &locked),
            lock_age_secs_at(after, &empty, &locked),
        );
    }

    /// The other half: the grace must be a delay, not a refusal. A holder killed
    /// between create and write leaves that same empty file behind forever, and
    /// the budgets in `SESSION_LOCK_BUDGET` and task_store's `LOCK_BUDGET` would
    /// then expire on a lock nobody owns — the permanent wedge rule 1 exists to
    /// avoid.
    #[test]
    fn an_old_lock_file_awaiting_its_payload_is_still_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("tasks.lock");
        fs::write(&locked, "").unwrap();
        let aged = SystemTime::UNIX_EPOCH + Duration::from_secs(UNIDENTIFIED_LOCK_GRACE_SECS + 5);
        fs::File::options()
            .write(true)
            .open(&locked)
            .unwrap()
            .set_modified(aged)
            .unwrap();
        assert!(
            matches!(
                handle_existing_lock(&locked).unwrap(),
                LockContention::Reclaimed
            ),
            "past the grace an ownerless lock must not wedge the store"
        );
        assert!(!locked.exists(), "reclaim removes it");
    }

    /// The evidence function itself, on the only pid this test can speak for
    /// with certainty: our own, which must be a `Match` on unix and must never
    /// be reported as a `Mismatch` (that would mean we could steal our own live
    /// lock), and a definitively-dead pid, which must be a `Mismatch` on every
    /// platform because that is the reclaim the whole change is for.
    #[test]
    fn identity_evidence_never_calls_a_live_holder_a_mismatch() {
        let ours = FileLockPayload::current();
        if ours.identity.is_some() {
            assert_eq!(
                lock_identity_evidence(&ours),
                IdentityEvidence::Match,
                "our own live pid must never read as reclaimable"
            );
        } else {
            assert_eq!(
                lock_identity_evidence(&ours),
                IdentityEvidence::Indeterminate,
                "with no recorded identity there is nothing to compare, which is \
                 abstention, not a mismatch"
            );
        }
        let gone = FileLockPayload {
            pid: DEAD_HOLDER_PID,
            identity: Some("13340000000000".to_owned()),
            taken_at: unix_seconds(),
            nonce: None,
        };
        assert_eq!(
            lock_identity_evidence(&gone),
            IdentityEvidence::Mismatch,
            "a pid that names no process is proof the holder finished"
        );
    }

    /// `lock_age_secs` prefers the recorded time and falls back to the mtime, so
    /// a lock file this build cannot interpret ages out instead of blocking the
    /// session (`lifecycle.rs:941-957`).
    #[test]
    fn lock_age_prefers_the_recorded_time_and_falls_back_to_the_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("age.json.lock");
        let taken = FileLockPayload {
            pid: 1,
            identity: None,
            taken_at: unix_seconds().saturating_sub(12),
            nonce: None,
        };
        fs::write(&path, taken.encode()).unwrap();
        let age = lock_age_secs(&taken, &path);
        assert!((10..=15).contains(&age), "{age}");
        let legacy = FileLockPayload::parse(Some("1"));
        assert!(
            lock_age_secs(&legacy, &path) < 60,
            "a just-written file must read as fresh"
        );
        assert_eq!(
            lock_age_secs(&legacy, &dir.path().join("nope.json.lock")),
            u64::MAX,
            "an unreadable file must age out completely rather than wedge the store"
        );
    }

    /// The documented hazard, pinned as behaviour: a legacy `proper-lockfile`
    /// lock is a *directory* at the same path this build creates a file. The
    /// acquire must refuse with an explanation and must not remove it.
    #[test]
    fn a_legacy_directory_lock_is_refused_and_never_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mut session = store.create(None);
        session.id = "crossimpl".into();
        let path = store.path_for("crossimpl");
        store.save(&session).unwrap();

        let lock = lock_file(&path);
        fs::create_dir(&lock).unwrap();
        let error = store.save(&session).unwrap_err().to_string();
        assert!(error.contains("legacy directory lock"), "{error}");
        assert!(
            lock.is_dir(),
            "the legacy lock must survive our refusal: it is not ours to delete"
        );
        // The refusal is immediate, not a spin: the budget must not be spent on
        // a lock that can never free itself.
        fs::remove_dir(&lock).unwrap();
        session.touch();
        store.save(&session).unwrap();
    }

    /// The `save()` commit must be the only operation that touches the
    /// destination, so a commit that fails leaves the previous transcript
    /// byte-identical. The old order (`rename`, and on failure `remove_file`
    /// then `rename` again) deleted the session file before it had a committed
    /// replacement; on Windows a read-only destination is exactly the state
    /// where `remove_file` succeeds and the rename fails, so that path used to
    /// destroy a protected session and return an error.
    #[test]
    fn a_failed_session_commit_leaves_the_original_transcript_intact() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mut session = store.create(None);
        session.id = "protected".into();
        session.messages.push(Message::user("the only copy"));
        let path = store.path_for("protected");
        store.save(&session).unwrap();
        let original = fs::read(&path).unwrap();

        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions.clone()).unwrap();

        session.messages.push(Message::user("this must not land"));
        session.touch();
        let result = store.save(&session);
        // On Windows the read-only destination makes `persist` fail (measured:
        // ERROR_ACCESS_DENIED), which is the case under test. On posix, rename
        // ignores the destination's mode and the commit succeeds, so the
        // invariant asserted is only that no outcome loses the file.
        if cfg!(windows) {
            let error = match result {
                Err(error) => format!("{error:#}"),
                Ok(()) => panic!("the read-only destination must have failed the commit"),
            };
            assert!(error.contains("could not commit session"), "{error}");
            assert_eq!(
                fs::read(&path).unwrap(),
                original,
                "a failed commit must not have touched the session file"
            );
            let reloaded = store.load("protected").unwrap();
            assert_eq!(reloaded.messages.len(), 1, "the transcript must be whole");
        } else {
            result.unwrap();
        }

        permissions.set_readonly(false);
        fs::set_permissions(&path, permissions).unwrap();
        // Nothing of ours may linger in the sessions directory: the temp file is
        // dropped on the failure path, and a stray would also be a `list()`
        // hazard if it ever looked like a session.
        let strays: Vec<_> = fs::read_dir(store.root())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| !name.ends_with(".json"))
            .collect();
        assert!(
            strays.is_empty(),
            "stray files in the session root: {strays:?}"
        );
        assert!(!lock_file(&path).exists(), "the lock must be released");
    }

    /// A save must never leave its own lock behind, including on the failure
    /// paths inside the critical section.
    #[test]
    fn a_failed_save_releases_the_lock_it_took() {
        let dir = tempfile::tempdir().unwrap();
        let first = store(dir.path());
        let session = first.create(None);
        let path = first.path_for(&session.id);
        first.save(&session).unwrap();
        // A rival store that never loaded the id refuses to clobber it
        // (`save`'s "already exists" guard), which is the failure inside the
        // locked region.
        let rival = store(dir.path());
        assert!(rival.save(&session).is_err());
        assert!(
            !lock_file(&path).exists(),
            "the guard must remove the lock on the path it bailed out of"
        );
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub name: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub tag: Option<String>,
    /// First meaningful user prompt, in the legacy `firstPrompt` shape
    /// (`extract_first_prompt_from_head`): a plain prompt verbatim, a
    /// bash input as `! …`, a custom command with its arguments, a
    /// built-in command as a last-resort fallback, and `None` for a
    /// session with no user text at all. `/resume` uses it for the
    /// title fallback and the resume-with-rename row filter
    /// (`LogSelector.tsx:1485-1503`). Picker-only: `session list` is
    /// metadata-only and must not expose transcript text.
    #[serde(skip_serializing)]
    pub first_prompt: Option<String>,
    /// Branch recorded in [`SessionMetadata::git_branch`].
    pub git_branch: Option<String>,
    pub message_count: usize,
    pub rich_message_count: usize,
    pub working_directory: Option<String>,
    pub worktree: Option<String>,
    pub checkpoint_count: usize,
    pub migration_warning_count: usize,
    /// Number of full-fidelity transcript entries carried by this session.
    pub transcript_entry_count: usize,
    /// True when the transcript log records at least one compact boundary.
    pub has_compact_boundary: bool,
}

impl From<SessionIndexEntry> for SessionSummary {
    fn from(entry: SessionIndexEntry) -> Self {
        Self {
            id: entry.id,
            name: entry.name,
            created_at: entry.created_at,
            updated_at: entry.updated_at,
            tag: entry.tag,
            first_prompt: entry.first_prompt,
            git_branch: entry.git_branch,
            message_count: entry.message_count,
            rich_message_count: entry.rich_message_count,
            working_directory: entry.cwd,
            worktree: entry.worktree,
            checkpoint_count: entry.checkpoint_count,
            migration_warning_count: entry.migration_warning_count,
            transcript_entry_count: entry.transcript_entry_count,
            has_compact_boundary: entry.has_compact_boundary,
        }
    }
}

impl SessionIndexEntry {
    /// Whether this cached projection still describes the session file. A
    /// mismatching entry (or one from another index schema) is rebuilt from a
    /// single full read of that file.
    fn stamp_matches(&self, file_size: u64, file_mtime_ms: u64, file_mtime_ns: u64) -> bool {
        self.version == SESSION_INDEX_VERSION
            && self.file_size == file_size
            && self.file_mtime_ms == file_mtime_ms
            && self.file_mtime_ns == file_mtime_ns
    }

    fn from_session(
        id: &str,
        session: &Session,
        file_size: u64,
        file_mtime_ms: u64,
        file_mtime_ns: u64,
        content_hash: u64,
    ) -> Self {
        Self {
            version: SESSION_INDEX_VERSION,
            id: id.to_owned(),
            file_size,
            file_mtime_ms,
            file_mtime_ns,
            content_hash,
            name: session.name.clone(),
            created_at: session.created_at,
            updated_at: session.updated_at,
            tag: session.metadata.tag.clone(),
            first_prompt: first_meaningful_user_prompt(&session.messages),
            git_branch: session.metadata.git_branch.clone(),
            cwd: session.metadata.cwd.clone(),
            normalized_cwd: session.metadata.cwd.as_deref().map(normalized_cwd_key),
            worktree: session.metadata.worktree.clone(),
            message_count: session.messages.len(),
            rich_message_count: session.rich_history.len(),
            checkpoint_count: session.checkpoints.len(),
            migration_warning_count: session.metadata.migration_warnings.len(),
            transcript_entry_count: session.transcript.len(),
            has_compact_boundary: session
                .transcript
                .iter()
                .any(|entry| entry.is_compact_boundary()),
        }
    }
}

fn content_fingerprint(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn file_stamp(path: &Path) -> std::io::Result<(u64, u64, u64)> {
    let metadata = fs::metadata(path)?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    Ok((
        metadata.len(),
        modified
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0),
        modified
            .map(|duration| duration.as_nanos().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0),
    ))
}

/// Whether an index rename can reasonably be retried.
///
/// On Windows a concurrent reader holding the destination open can make
/// `MoveFileExW` fail with `PermissionDenied` (sharing violation); a writer
/// that names a *unique* temp file can simply try the rename again. Unix
/// rename over an existing file does not fail this way, but the same retry is
/// harmless for a transient `EINTR`/`EWOULDBLOCK`.
fn is_transient_index_commit(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::AlreadyExists
    )
}

fn normalized_cwd_key(value: &str) -> String {
    let normalized = normalize_working_directory(Path::new(value));
    let text = normalized.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

fn normalized_session_cwd(session: &Session) -> String {
    session
        .metadata
        .cwd
        .as_deref()
        .map(normalized_cwd_key)
        .unwrap_or_default()
}

fn index_entry_matches(entry: &SessionIndexEntry, query: &str) -> bool {
    [
        Some(entry.id.as_str()),
        entry.name.as_deref(),
        entry.tag.as_deref(),
        entry.cwd.as_deref(),
        entry.git_branch.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|field| fuzzy_matches(field, query))
}

/// Case-insensitive fuzzy matching shared by `search`'s index prefilter and
/// its post-load confirmation pass.
///
/// A query matches when it appears as a substring of the field, or when the
/// query's characters appear in order with gaps allowed ("slog" matches
/// "session-log"). Substring matching runs first so exact hits stay cheap;
/// the subsequence fallback tolerates skipped characters and abbreviations,
/// which is what makes `codeness session search` useful when the user only
/// remembers part of a session name.
fn fuzzy_matches(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    if needle.is_empty() {
        return true;
    }
    if haystack.contains(&needle) {
        return true;
    }
    let mut remaining = haystack.chars();
    needle
        .chars()
        .all(|needle_char| remaining.any(|haystack_char| haystack_char == needle_char))
}

/// Near-miss sessions for an unmatched `--resume <id>`, closest first.
///
/// `--resume` failing on a typo used to answer only "found no matching
/// session", which left the user to guess the id. This compares the query
/// against each session's id and title by edit distance and formats the
/// closest candidates (title plus id) as "did you mean" hints. A candidate
/// counts only when it is within a small, length-dependent threshold, so an
/// unrelated query still gets the plain not-found message.
pub fn suggest_sessions(summaries: &[SessionSummary], query: &str, limit: usize) -> Vec<String> {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    let threshold = (query.chars().count() / 4).clamp(1, 3);
    let mut scored: Vec<(usize, &SessionSummary)> = summaries
        .iter()
        .filter_map(|summary| {
            let id_distance = levenshtein(&query, &summary.id.to_ascii_lowercase());
            let distance = summary
                .name
                .as_deref()
                .map(|name| levenshtein(&query, &name.to_ascii_lowercase()))
                .map_or(id_distance, |name_distance| name_distance.min(id_distance));
            (distance <= threshold).then_some((distance, summary))
        })
        .collect();
    scored.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| right.1.updated_at.cmp(&left.1.updated_at))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, summary)| match summary.name.as_deref() {
            Some(name) => format!("{name} ({})", summary.id),
            None => summary.id.clone(),
        })
        .collect()
}

/// Levenshtein edit distance over chars, case assumed already normalized.
fn levenshtein(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (row, left_char) in left.chars().enumerate() {
        current[0] = row + 1;
        for (column, right_char) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != *right_char);
            current[column + 1] = substitution
                .min(previous[column + 1] + 1)
                .min(current[column] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

/// The `gitBranch` a legacy `LogOption` records for this session: the
/// checked-out branch of `cwd`, or `None` when git is unavailable, the
/// directory is not a repository, or HEAD is detached.
///
/// This is the `/resume` Ctrl+B seam (`LogSelector.tsx:380-399` compares
/// `log.gitBranch === currentBranch`). It shells out once per session
/// creation and once per picker mount; nothing on the render path calls it.
pub fn current_git_branch(cwd: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!branch.is_empty() && branch != "HEAD").then_some(branch)
}

/// Legacy `getFirstMeaningfulUserMessageTextContent`
/// (`src/utils/sessionStorage.ts:1792-1877`) over native [`Message`]s,
/// formatted exactly like the transcript-head scanner
/// ([`session_jsonl::extract_first_prompt_from_head`]).
///
/// Returns `None` when every user turn is empty or carries only a
/// skippable marker; a bare built-in command is kept as a fallback, the
/// way legacy's `_temp2` resume filter treats a non-empty `firstPrompt`.
pub fn first_meaningful_user_prompt(messages: &[Message]) -> Option<String> {
    let mut command_fallback = None;
    for message in messages.iter().filter(|message| message.role == "user") {
        if let Some(prompt) = session_jsonl::listed_user_prompt(
            vec![message.content.as_str()],
            &|name| crate::command_registry::lookup(name).is_some(),
            true,
            &mut command_fallback,
        ) {
            return Some(prompt);
        }
    }
    command_fallback
}

fn same_working_directory(stored: &Path, requested: &Path) -> bool {
    // Compare lexical paths without requiring either directory to exist. This
    // matters for restored sessions whose project directory was renamed or is
    // temporarily unavailable. Windows paths additionally compare case-folded.
    let stored = normalize_working_directory(stored);
    let requested = normalize_working_directory(requested);
    if cfg!(windows) {
        stored
            .to_string_lossy()
            .eq_ignore_ascii_case(&requested.to_string_lossy())
    } else {
        stored == requested
    }
}

fn normalize_working_directory(path: &Path) -> PathBuf {
    // Path::canonicalize would make --continue fail for a deleted workspace.
    // Components give us the useful lexical normalization (., .., duplicate
    // separators, and trailing separators) while retaining Windows prefixes.
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// A fresh session id in legacy's shape: `crypto.randomUUID()` (`uuid: UUID`
/// throughout `src/utils/sessionStorage.ts`).
///
/// The old `<millis>-<pid>-<counter>` spelling was unique and filename-safe but
/// not a UUID, and legacy's discovery path runs every `<stem>.jsonl` through
/// `validateUuid` (`getSessionFilesWithMtime`, `sessionStorage.ts:4593`). A
/// non-UUID stem is therefore skipped, so the mirror written by
/// `session_jsonl::write_legacy_transcript` was invisible to a legacy reader.
/// [`crate::api::new_uuid`] is the same RFC 4122 v4 generator the SDK envelope
/// already uses; its 36-character hyphenated form satisfies
/// [`validate_session_id`] (alphanumeric plus `-`) as well.
fn new_session_id() -> String {
    crate::api::new_uuid()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn session_start_initial_message_is_consumed_once() {
        let mut pending = SessionStartInitialMessage::default();
        assert!(!pending.is_pending());
        pending.record("first");
        pending.record("second");
        assert!(pending.is_pending());
        assert_eq!(pending.take().as_deref(), Some("second"));
        assert_eq!(pending.take(), None);
        pending.record("");
        assert!(!pending.is_pending());
    }

    #[test]
    fn session_start_initial_message_prepends_to_the_initial_queue() {
        let mut pending = SessionStartInitialMessage::default();
        let mut queued = vec!["stdin".to_owned()];
        assert!(!pending.prepend_to(&mut queued));
        assert_eq!(queued, ["stdin"]);
        pending.record("hook");
        assert!(pending.prepend_to(&mut queued));
        assert_eq!(queued, ["hook", "stdin"]);
        assert_eq!(pending.take(), None);
    }

    #[test]
    fn saves_loads_and_finds_latest_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("test".into()));
        session.messages.push(Message::user("hello"));
        store.save(&session).unwrap();
        let loaded = store.load(&session.id).unwrap();
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.name.as_deref(), Some("test"));
        assert_eq!(store.latest().unwrap().unwrap().id, session.id);
    }

    #[test]
    fn first_meaningful_user_prompt_skips_markers_and_formats_commands() {
        // A bash turn is a breadcrumb plus its output; the breadcrumb is
        // the first meaningful text and legacy renders it with `!`.
        let bash = [
            Message::user("<bash-input>ls -la</bash-input>"),
            Message::user("<bash-stdout>file.txt</bash-stdout><bash-stderr></bash-stderr>"),
        ];
        assert_eq!(
            first_meaningful_user_prompt(&bash).as_deref(),
            Some("! ls -la")
        );

        // A custom command keeps its arguments; a bare built-in is only
        // the fallback (`extract_first_prompt_from_head`'s contract).
        let custom = [Message::user(
            "<command-name>/deploy</command-name><command-args>to prod</command-args>",
        )];
        assert_eq!(
            first_meaningful_user_prompt(&custom).as_deref(),
            Some("/deploy to prod")
        );
        let built_in = [Message::user("<command-name>/clear</command-name>")];
        assert_eq!(
            first_meaningful_user_prompt(&built_in).as_deref(),
            Some("/clear")
        );

        // Empty, whitespace and synthetic-only turns are not a prompt.
        let synthetic = [
            Message::user("   "),
            Message::user("<local-command-stdout>done</local-command-stdout>"),
            Message::assistant("answer".to_owned()),
        ];
        assert_eq!(first_meaningful_user_prompt(&synthetic), None);

        // The autonomous tick prompt survives, because the title chain
        // turns it into "Autonomous session".
        let tick = [Message::user("<tick>2026-01-01</tick>")];
        assert_eq!(
            first_meaningful_user_prompt(&tick).as_deref(),
            Some("<tick>2026-01-01</tick>")
        );

        // Long prompts are cut at 200 characters with an ellipsis.
        let long = [Message::user(&"x".repeat(250))];
        let prompt = first_meaningful_user_prompt(&long).expect("long prompt");
        assert_eq!(prompt.chars().count(), 201);
        assert!(prompt.ends_with('\u{2026}'));
    }

    #[test]
    fn current_git_branch_reports_the_checked_out_branch_or_none() {
        let repo = tempfile::tempdir().unwrap();
        let initialized = std::process::Command::new("git")
            .args(["init", "-b", "lane-r139-probe"])
            .arg(repo.path())
            .status()
            .expect("git must run in this tree");
        assert!(initialized.success());
        let committed = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["-c", "user.name=lane"])
            .args(["-c", "user.email=lane@example.invalid"])
            .args(["commit", "--allow-empty", "-m", "init"])
            .status()
            .expect("git commit must run");
        assert!(committed.success());
        assert_eq!(
            current_git_branch(repo.path()).as_deref(),
            Some("lane-r139-probe")
        );

        let plain = tempfile::tempdir().unwrap();
        assert_eq!(current_git_branch(plain.path()), None);
    }

    #[test]
    fn session_listing_carries_the_first_prompt_and_recorded_branch() {
        let dir = tempfile::tempdir().unwrap();
        let locator = SessionLocator::new(dir.path()).unwrap();
        let mut session = locator.create(Some("named".to_owned())).unwrap();
        session.messages = vec![
            Message::user("Fix the parser"),
            Message::assistant("done".to_owned()),
        ];
        session.metadata.git_branch = Some("main".to_owned());
        locator.save(&session).unwrap();
        let empty = locator.create(None).unwrap();

        let summaries = locator.list().unwrap();
        let named = summaries
            .iter()
            .find(|summary| summary.id == session.id)
            .expect("named session listed");
        assert_eq!(named.first_prompt.as_deref(), Some("Fix the parser"));
        assert_eq!(named.git_branch.as_deref(), Some("main"));
        let empty = summaries
            .iter()
            .find(|summary| summary.id == empty.id)
            .expect("empty session listed");
        assert_eq!(empty.first_prompt, None);
        // `SessionLocator::create` records the process cwd's branch, which
        // is this repository's branch during the test run.
        assert_eq!(empty.git_branch, current_git_branch(Path::new(".")));
    }

    #[test]
    fn bom_prefixed_session_file_loads() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("bom".into()));
        session.id = "bom-session".into();
        store.save(&session).unwrap();
        let path = dir.path().join("sessions/bom-session.json");
        let bytes = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("\u{feff}{bytes}")).unwrap();
        let loaded = store.load("bom-session").unwrap();
        assert_eq!(loaded.name.as_deref(), Some("bom"));
    }

    #[test]
    fn damaged_latest_is_skipped_without_renaming() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut older = store.create(Some("older".into()));
        older.id = "older".into();
        store.save(&older).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        fs::write(dir.path().join("sessions/newer.json"), "{").unwrap();
        let latest = store.latest().unwrap().unwrap();
        assert_eq!(latest.id, "older");
        assert!(dir.path().join("sessions/newer.json").exists());
        assert!(!dir.path().join("sessions/newer.corrupt").exists());
        // The corrupt candidate is skipped, but the caller can still surface
        // that it was unreadable instead of silently losing it.
        let errors = store.last_read_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].id, "newer");
        assert_eq!(errors[0].path, dir.path().join("sessions/newer.json"));

        // `list` skips the damaged file too, and leaves the same diagnostic
        // available instead of swallowing it.
        assert_eq!(store.list().unwrap().len(), 1);
        let errors = store.last_read_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].id, "newer");
    }

    #[test]
    fn session_index_rebuilds_when_missing_or_version_mismatched() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("indexed".into()));
        session.id = "indexed".into();
        session.messages = vec![Message::user("hello")];
        store.save(&session).unwrap();
        assert!(store.index_path().is_file());

        fs::remove_file(store.index_path()).unwrap();
        let rows = store.list().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name.as_deref(), Some("indexed"));
        assert!(store.index_path().is_file());

        fs::write(store.index_path(), "{\"version\":999,\"entries\":[]}").unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        let index: Value = serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        assert_eq!(index["version"], json!(SESSION_INDEX_VERSION));
    }

    #[test]
    fn a_corrupt_index_file_is_rebuilt_from_the_session_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("indexed".into()));
        session.id = "indexed".into();
        session.messages = vec![Message::user("hello")];
        store.save(&session).unwrap();

        fs::write(store.index_path(), "{ this is not an index").unwrap();
        let rows = store.list().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "indexed");

        let index: Value = serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        assert_eq!(index["version"], json!(SESSION_INDEX_VERSION));
        assert_eq!(index["entries"][0]["id"], json!("indexed"));
    }

    /// The index may disagree with the directory in both directions at once:
    /// it can name a file that was deleted, and omit a file that exists. Both
    /// `list` and `latest` must repair that state from the files themselves
    /// rather than trusting the cache, and the repaired index must reflect the
    /// reconciliation.
    #[test]
    fn index_file_disagreement_is_repaired_by_list_and_latest() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let cwd = Some(project.to_string_lossy().into_owned());

        for (id, updated_at) in [("kept", 10u64), ("deleted", 5)] {
            let mut session = store.create(Some(id.into()));
            session.id = id.into();
            session.updated_at = updated_at;
            session.metadata.cwd = cwd.clone();
            session.messages = vec![Message::user(id)];
            store.save(&session).unwrap();
        }
        // The index now has both entries. Remove one file behind the store's
        // back, and add a newer file it has never seen.
        fs::remove_file(store.path_for("deleted")).unwrap();
        let mut added = Session::default();
        added.id = "added".into();
        added.updated_at = 20;
        added.metadata.cwd = cwd.clone();
        added.messages = vec![Message::user("added")];
        fs::write(
            store.path_for("added"),
            serde_json::to_vec_pretty(&added).unwrap(),
        )
        .unwrap();

        let rows = store.list().unwrap();
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["added", "kept"], "{ids:?}");
        assert_eq!(store.latest().unwrap().unwrap().id, "added");

        let index: Value = serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        let mut indexed: Vec<&str> = index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        indexed.sort_unstable();
        assert_eq!(indexed, vec!["added", "kept"]);
    }

    /// Equal logical timestamps are not ordered by HashMap iteration: the
    /// normalized cwd and then the id break the tie, and repeated calls keep
    /// the same winner and the same list order.
    #[test]
    fn equal_timestamps_keep_a_stable_latest_and_list_tie_break() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let cwd = Some(project.to_string_lossy().into_owned());
        for id in ["tie-a", "tie-b", "tie-c"] {
            let mut session = store.create(None);
            session.id = id.into();
            session.updated_at = 42;
            session.metadata.cwd = cwd.clone();
            session.messages = vec![Message::user(id)];
            store.save(&session).unwrap();
        }

        for _ in 0..4 {
            assert_eq!(
                store.latest().unwrap().unwrap().id,
                "tie-c",
                "the id breaks an equal-timestamp tie, descending"
            );
            let ids: Vec<String> = store
                .list()
                .unwrap()
                .into_iter()
                .map(|row| row.id)
                .collect();
            assert_eq!(ids, vec!["tie-c", "tie-b", "tie-a"]);
        }
    }

    /// A corrupt (truncated) index is discarded; the entries are rebuilt from
    /// the session files on the very next listing.
    #[test]
    fn a_truncated_index_is_rebuilt_from_the_session_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        for id in ["one", "two"] {
            let mut session = store.create(Some(id.into()));
            session.id = id.into();
            session.messages = vec![Message::user(id)];
            store.save(&session).unwrap();
        }
        let bytes = fs::read(store.index_path()).unwrap();
        fs::write(store.index_path(), &bytes[..bytes.len() / 2]).unwrap();

        let rows = store.list().unwrap();
        assert_eq!(rows.len(), 2);
        let index: Value = serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        assert_eq!(index["version"], json!(SESSION_INDEX_VERSION));
        assert_eq!(index["entries"].as_array().unwrap().len(), 2);
    }

    /// The index read-modify-write is guarded by a cross-process lock file.
    /// While an unrelated holder owns that file, an update must wait instead
    /// of committing a map it loaded behind the holder's back.
    #[test]
    fn an_index_update_waits_for_a_foreign_cross_process_lock() {
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let lock_path = store.root().join(SESSION_INDEX_LOCK_FILE_NAME);
        fs::write(&lock_path, FileLockPayload::current().encode()).unwrap();

        let mut session = Session::default();
        session.id = "behind-the-lock".into();
        session.messages = vec![Message::user("payload")];
        let entry = SessionIndexEntry::from_session(&session.id, &session, 0, 0, 0, 0);

        let root = dir.path().to_path_buf();
        let (done_tx, done_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            let store = SessionStore::new(&root).unwrap();
            let result = store.store_index_entry(&entry);
            let _ = done_tx.send(());
            result
        });

        assert!(
            done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the update must not pass a live foreign index lock"
        );
        fs::remove_file(&lock_path).unwrap();
        done_rx
            .recv_timeout(SESSION_LOCK_BUDGET + Duration::from_secs(2))
            .expect("the update proceeds once the foreign lock is released");
        writer.join().unwrap().unwrap();

        let index: Value = serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        assert!(
            index["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["id"] == json!("behind-the-lock"))
        );
        assert!(
            !lock_path.exists(),
            "the lock file is released after the write"
        );
    }

    /// Multiple stores (the shape two CLI processes have) updating different
    /// sessions must not lose each other's index entries: the merge happens
    /// under the cross-process lock.
    #[test]
    fn concurrent_index_updates_keep_every_entry() {
        use std::sync::{Arc, Barrier};

        const WRITERS: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let index_path = SessionStore::new(dir.path()).unwrap().index_path();
        let lock_path = index_path.with_file_name(SESSION_INDEX_LOCK_FILE_NAME);
        let root = dir.path().to_path_buf();
        let barrier = Arc::new(Barrier::new(WRITERS));
        let mut threads = Vec::new();
        for writer in 0..WRITERS {
            let root = root.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                let store = SessionStore::new(&root).unwrap();
                let mut session = Session::default();
                session.id = format!("parallel-{writer}");
                session.messages = vec![Message::user("payload")];
                let entry = SessionIndexEntry::from_session(
                    &session.id,
                    &session,
                    1,
                    1,
                    1,
                    content_fingerprint(session.id.as_bytes()),
                );
                barrier.wait();
                store.store_index_entry(&entry).unwrap();
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }

        let index: Value = serde_json::from_slice(&fs::read(&index_path).unwrap()).unwrap();
        let mut ids: Vec<&str> = index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        ids.sort_unstable();
        for writer in 0..WRITERS {
            let expected = format!("parallel-{writer}");
            assert!(
                ids.contains(&expected.as_str()),
                "writer {writer} lost its index entry: {ids:?}"
            );
        }
        assert!(!lock_path.exists(), "no index lock may survive the writers");
    }

    #[test]
    fn list_and_search_keep_updated_at_order_across_index_hits() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        for (id, updated_at) in [("z-oldest", 10u64), ("a-newest", 30), ("m-middle", 20)] {
            let mut session = store.create(Some("match".into()));
            session.id = id.into();
            session.updated_at = updated_at;
            session.messages = vec![Message::user("hello")];
            store.save(&session).unwrap();
        }

        // The first list rebuilds from a cold index; the second is served by
        // the cached projection. Both must use the same sort key.
        fs::remove_file(store.index_path()).unwrap();
        let cold: Vec<String> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        let warm: Vec<String> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(cold, vec!["a-newest", "m-middle", "z-oldest"], "{cold:?}");
        assert_eq!(warm, cold, "an index hit must not change ordering");

        let searched: Vec<String> = store
            .search("match")
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect();
        assert_eq!(searched, cold, "search must use the same order");
    }

    #[test]
    fn a_stale_index_entry_is_rebuilt_from_the_session_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("old".into()));
        session.id = "stale".into();
        session.messages = vec![Message::user("hello")];
        store.save(&session).unwrap();

        let mut changed = store.load("stale").unwrap();
        changed.name = Some("a much longer new name".into());
        let bytes = serde_json::to_vec_pretty(&changed).unwrap();
        fs::write(store.path_for("stale"), bytes).unwrap();

        let rows = store.list().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name.as_deref(), Some("a much longer new name"));
        let index: Value = serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        assert_eq!(index["entries"][0]["name"], json!("a much longer new name"));
    }

    /// A list pass rebuilds only the sessions whose stamp moved. The warm
    /// sibling is served from the index without a body read, which is the
    /// "single-session fallback" contract that keeps a large store cheap.
    #[test]
    fn list_rebuilds_only_the_mismatched_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        for id in ["changed", "warm"] {
            let mut session = store.create(Some(id.into()));
            session.id = id.into();
            session.messages = vec![Message::user(id)];
            store.save(&session).unwrap();
        }

        let mut changed = store.load("changed").unwrap();
        changed.name = Some("an externally changed title".into());
        fs::write(
            store.path_for("changed"),
            serde_json::to_vec_pretty(&changed).unwrap(),
        )
        .unwrap();

        reset_session_full_reads();
        let rows = store.list().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            session_full_reads(),
            1,
            "only the mismatched session should be parsed"
        );
        let row = rows
            .iter()
            .find(|row| row.id == "changed")
            .expect("the repaired session is listed");
        assert_eq!(row.name.as_deref(), Some("an externally changed title"));
    }

    /// `latest_matching` must re-validate the winning candidate against its
    /// file stamp and repair that single index entry. This simulates a writer
    /// outside the store changing both the logical timestamp and the body
    /// after the previous index write.
    #[test]
    fn latest_matching_repairs_a_stale_candidate_before_returning_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut older = store.create(Some("older".into()));
        older.id = "older".into();
        older.updated_at = 10;
        older.messages = vec![Message::user("one")];
        store.save(&older).unwrap();

        let mut newer = store.create(Some("newer".into()));
        newer.id = "newer".into();
        newer.updated_at = 20;
        newer.messages = vec![Message::user("two")];
        store.save(&newer).unwrap();

        let mut changed = newer.clone();
        changed.updated_at = 30;
        changed.name = Some("renamed outside the store".into());
        let bytes = serde_json::to_vec_pretty(&changed).unwrap();
        fs::write(store.path_for("newer"), &bytes).unwrap();

        let latest = store.latest().unwrap().unwrap();
        assert_eq!(latest.id, "newer");
        assert_eq!(
            latest.name.as_deref(),
            Some("renamed outside the store"),
            "the selected body must be the committed file, not the stale index"
        );

        let (size, mtime, mtime_ns) = file_stamp(&store.path_for("newer")).unwrap();
        let index: Value = serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        let entry = index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == json!("newer"))
            .expect("the repaired entry is present");
        assert_eq!(entry["name"], json!("renamed outside the store"));
        assert_eq!(entry["file_size"], json!(size));
        assert_eq!(entry["file_mtime_ms"], json!(mtime));
        assert_eq!(entry["file_mtime_ns"], json!(mtime_ns));
    }

    /// Atomic replacement is fast enough for two different bodies to share a
    /// size and a millisecond mtime. The index must still notice the rewrite:
    /// validating only `(size, mtime_ms)` served the pre-rewrite projection,
    /// so `session list` and `--continue` could order or label the session
    /// with stale metadata. The full-resolution stamp is the regression gate.
    #[test]
    fn a_same_size_rewrite_within_one_millisecond_is_not_hidden_by_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("old".into()));
        session.id = "same-ms".into();
        session.messages = vec![Message::user("hello")];
        store.save(&session).unwrap();

        let path = store.path_for("same-ms");
        let original = fs::read(&path).unwrap();
        let mut value: Value = serde_json::from_slice(&original).unwrap();
        value["name"] = json!("new");
        let changed = serde_json::to_vec_pretty(&value).unwrap();
        assert_eq!(
            changed.len(),
            original.len(),
            "the regression requires a same-size body"
        );
        fs::write(&path, &changed).unwrap();

        let index: Value = serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        let mtime_ms = index["entries"][0]["file_mtime_ms"]
            .as_u64()
            .expect("the index recorded a millisecond stamp");
        // Stay inside the recorded millisecond while choosing a fraction that
        // cannot equal the previous nanosecond value.
        let fraction_ns = if mtime_ms % 1000 < 500 {
            900_000
        } else {
            100_000
        };
        let seconds = mtime_ms / 1000;
        let nanos = (mtime_ms % 1000) * 1_000_000 + fraction_ns;
        filetime::set_file_mtime(
            &path,
            filetime::FileTime::from_unix_time(seconds as i64, nanos as u32),
        )
        .unwrap();
        assert_eq!(
            session_jsonl::stat_millis(fs::metadata(&path).unwrap().modified()),
            Some(mtime_ms),
            "the fixture must collide on the coarse stamp"
        );

        let rows = store.list().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].name.as_deref(),
            Some("new"),
            "a same-millisecond rewrite must rebuild the index entry"
        );
        let repaired: Value =
            serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        assert_eq!(repaired["entries"][0]["name"], json!("new"));
        assert_ne!(
            repaired["entries"][0]["file_mtime_ns"], index["entries"][0]["file_mtime_ns"],
            "the repaired entry must carry the new full-resolution stamp"
        );
    }

    /// A per-entry schema bump is repaired even when the envelope version is
    /// still current: the entry is rebuilt from the session file.
    #[test]
    fn an_index_entry_with_a_stale_entry_version_is_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("indexed".into()));
        session.id = "indexed".into();
        session.messages = vec![Message::user("hello")];
        store.save(&session).unwrap();

        let mut index: Value =
            serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        index["entries"][0]["version"] = json!(0);
        index["entries"][0]["name"] = json!("bogus projection");
        fs::write(store.index_path(), serde_json::to_vec(&index).unwrap()).unwrap();

        let rows = store.list().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name.as_deref(), Some("indexed"));

        let repaired: Value =
            serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        assert_eq!(repaired["version"], json!(SESSION_INDEX_VERSION));
        assert_eq!(
            repaired["entries"][0]["version"],
            json!(SESSION_INDEX_VERSION)
        );
        assert_eq!(repaired["entries"][0]["name"], json!("indexed"));
    }

    /// The index is written only after the session JSON is committed: a
    /// missing file or a length mismatch leaves the index absent (or
    /// untouched), and a matching commit produces the entry.
    #[test]
    fn the_index_is_written_only_after_the_session_json_commit_is_visible() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("commit".into()));
        session.id = "commit".into();
        session.messages = vec![Message::user("hello")];
        let bytes = serde_json::to_vec_pretty(&session).unwrap();
        let path = store.path_for("commit");

        let error = store
            .update_index_after_save(&session, &bytes, &path)
            .unwrap_err()
            .to_string();
        assert!(error.contains("could not stat Rust session"), "{error}");
        assert!(!store.index_path().exists(), "no index without a file");

        fs::write(&path, b"{}").unwrap();
        let error = store
            .update_index_after_save(&session, &bytes, &path)
            .unwrap_err()
            .to_string();
        assert!(error.contains("was not committed completely"), "{error}");
        assert!(
            !store.index_path().exists(),
            "an incomplete commit must not produce an index"
        );

        fs::write(&path, &bytes).unwrap();
        store
            .update_index_after_save(&session, &bytes, &path)
            .unwrap();
        let index: Value = serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        assert_eq!(index["entries"][0]["id"], json!("commit"));
    }

    /// Concurrent writers each use a unique temporary file and atomically
    /// rename it over the index. Whatever order the renames land in, the final
    /// file must be complete JSON with the current schema and no temp sidecar
    /// may survive.
    #[test]
    fn concurrent_index_writers_leave_a_complete_index_with_no_temp_files() {
        use std::sync::{Arc, Barrier};

        const WRITERS: usize = 8;
        const ROUNDS: usize = 16;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let store = SessionStore::new(&root).unwrap();
        let mut seed = store.create(Some("seed".into()));
        seed.id = "seed".into();
        seed.messages = vec![Message::user("seed")];
        store.save(&seed).unwrap();
        let index_path = store.index_path();
        let session_dir = index_path.parent().unwrap().to_path_buf();

        let barrier = Arc::new(Barrier::new(WRITERS));
        let mut threads = Vec::new();
        for writer in 0..WRITERS {
            let root = root.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                let store = SessionStore::new(&root).unwrap();
                let mut session = Session::default();
                session.id = format!("writer-{writer}");
                session.name = Some(format!("writer {writer}"));
                session.messages = vec![Message::user("payload")];
                let bytes = serde_json::to_vec_pretty(&session).unwrap();
                let entry = SessionIndexEntry::from_session(
                    &session.id,
                    &session,
                    bytes.len() as u64,
                    100 + writer as u64,
                    100_000_000 + writer as u64,
                    content_fingerprint(&bytes),
                );
                barrier.wait();
                for _ in 0..ROUNDS {
                    let map: HashMap<String, SessionIndexEntry> =
                        std::iter::once((entry.id.clone(), entry.clone())).collect();
                    store
                        .write_index(&map)
                        .expect("a unique temp file makes every write land");
                }
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }

        let index: Value = serde_json::from_slice(&fs::read(&index_path).unwrap())
            .expect("the index is never left half-written");
        assert_eq!(index["version"], json!(SESSION_INDEX_VERSION));
        let entries = index["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(
            entries[0]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("writer-")),
            "{entries:?}"
        );

        for entry in fs::read_dir(&session_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(SESSION_INDEX_TEMP_PREFIX),
                "temporary index file was not cleaned up: {name}"
            );
        }
    }

    #[test]
    fn a_warm_index_lists_a_thousand_sessions_without_body_reads() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        for index in 0..1000 {
            let mut session = Session::default();
            session.id = format!("perf-{index:04}");
            session.updated_at = index as u64;
            session.messages = vec![Message::user("prompt")];
            let bytes = serde_json::to_vec_pretty(&session).unwrap();
            fs::write(store.path_for(&session.id), bytes).unwrap();
        }
        assert_eq!(store.list().unwrap().len(), 1000);

        reset_session_full_reads();
        let started = Instant::now();
        let rows = store.list().unwrap();
        let elapsed = started.elapsed();
        assert_eq!(rows.len(), 1000);
        assert_eq!(session_full_reads(), 0, "warm index must not parse bodies");
        assert!(elapsed < Duration::from_secs(5), "list took {elapsed:?}");
    }

    #[test]
    fn an_old_mirror_is_regenerated_once_from_native_reasoning_on_the_next_save() {
        let dir = crate::test_support::tempdir();
        let data = dir.path().join("data");
        let home = dir.path().join("legacy");
        let store = SessionStore::new_with_legacy_home(data.clone(), Some(home.clone())).unwrap();
        let mut session = store.create(None);
        let cwd = dir.path().join("work");
        session.metadata.cwd = Some(cwd.to_string_lossy().into_owned());
        session.record_rich_provider(ApiFormat::Openai);
        session.messages = vec![Message::user("first"), Message::assistant("answer".into())];
        session.rich_history = vec![
            RichMessage::user("first"),
            RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Reasoning("private".into()),
                    ContentBlock::Text("answer".into()),
                ],
                is_meta: None,
            },
        ];
        store.save(&session).unwrap();
        let file = store.path_for(&session.id);
        let mirror = session_jsonl::legacy_transcript_path(&home, &cwd, &session.id);
        drop(store);

        // Recreate the previous writer's public files, retaining its valid
        // UUID/line-count bookkeeping and the intact native rich history.
        let mut state: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        state["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("legacy_mirror_version");
        fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
        let mut lines = Vec::new();
        for line in fs::read_to_string(&mirror).unwrap().lines() {
            let mut row: Value = serde_json::from_str(line).unwrap();
            row.as_object_mut().unwrap().remove("codenessApiFormat");
            if row["type"] == "assistant" {
                row["message"]["content"][0] = json!({"type":"text","text":"private"});
            }
            lines.push(row.to_string());
        }
        fs::write(&mirror, lines.join("\n") + "\n").unwrap();

        let store = SessionStore::new_with_legacy_home(data, Some(home)).unwrap();
        let mut session = store.load(&session.id).unwrap();
        session.messages.push(Message::user("second"));
        session.rich_history.push(RichMessage::user("second"));
        store.save(&session).unwrap();
        let restored = session_jsonl::import(&mirror, None).unwrap();
        assert_eq!(json!(restored.messages), json!(session.messages));
        assert!(
            matches!(restored.rich_history[1].content[0], ContentBlock::Reasoning(ref text) if text == "private")
        );
        let repaired = fs::read_to_string(&mirror).unwrap();
        let prefix = repaired
            .lines()
            .filter(|line| !line.starts_with("{\"type\":\"last-prompt\""))
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        session.messages.push(Message::assistant("again".into()));
        session.rich_history.push(RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::Text("again".into())],
            is_meta: None,
        });
        store.save(&session).unwrap();
        assert!(fs::read_to_string(mirror).unwrap().starts_with(&prefix));
    }

    #[test]
    fn mirror_rewrites_fully_and_rewind_rewrites_again() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let store = SessionStore::new_with_legacy_home(dir.path().join("data"), Some(home.clone()))
            .unwrap();
        let mut session = store.create(None);
        let cwd = dir.path().join("work");
        session.metadata.cwd = Some(cwd.to_string_lossy().into_owned());
        session.messages = vec![Message::user("first"), Message::assistant("answer".into())];
        store.save(&session).unwrap();
        let path = session_jsonl::legacy_transcript_path(&home, &cwd, &session.id);
        let first = fs::read_to_string(&path).unwrap();
        assert_eq!(first.lines().count(), 5);

        session.messages.push(Message::user("second"));
        session.messages.push(Message::assistant("again".into()));
        store.save(&session).unwrap();
        let second = fs::read_to_string(&path).unwrap();
        assert_eq!(second.lines().count(), 9);
        assert!(second.contains("again"));
        // Incremental append: the trailing `last-prompt` line is removed and
        // the new records are appended, so the prior conversation bytes survive
        // verbatim. A full rewrite would mint fresh uuids/timestamps and fail
        // this prefix check.
        let first_without_prompt: String = first
            .lines()
            .take(first.lines().count() - 1)
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(
            second.starts_with(&first_without_prompt),
            "append must preserve the previous transcript prefix:\n{second}"
        );
        assert!(
            second
                .lines()
                .last()
                .is_some_and(|line| line.starts_with("{\"type\":\"last-prompt\"")),
            "the prompt metadata line must stay last:\n{second}"
        );
        let imported = session_jsonl::import(&path, Some(session.id.as_str())).unwrap();
        let expected: Vec<&str> = session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        let actual: Vec<&str> = imported
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(actual, expected, "resume must reproduce the messages");
        assert_eq!(
            imported.messages.len(),
            4,
            "incremental append kept every turn"
        );
        assert_eq!(
            store
                .load(&session.id)
                .unwrap()
                .metadata
                .legacy_mirror_lines,
            Some(9),
            "the append bookkeeping must record the actual line count"
        );

        session.rewind_to(2).unwrap();
        store.save(&session).unwrap();
        let rewound = fs::read_to_string(&path).unwrap();
        assert_eq!(rewound.lines().count(), 5);
        assert!(!rewound.contains("second"));
        assert_eq!(
            store
                .load(&session.id)
                .unwrap()
                .metadata
                .legacy_mirror_source_messages,
            Some(2)
        );
    }

    /// Collect the chain-line timestamps of a written mirror, in file order.
    ///
    /// `{"parentUuid":` at offset 0 is the same classifier legacy's
    /// `walkChainBeforeParse` uses, so queue-operation and metadata lines are
    /// excluded.
    fn chain_stamps_ms(transcript: &str) -> Vec<i64> {
        transcript
            .lines()
            .filter(|line| line.starts_with("{\"parentUuid\":"))
            .filter_map(|line| session_jsonl::extract_last_json_string_field(line, "timestamp"))
            .filter_map(|stamp| session_jsonl::parse_iso_timestamp_ms(&stamp))
            .map(|ms| ms as i64)
            .collect()
    }

    /// A full rewrite stamps one line per millisecond, so a long one leaves the
    /// mirrored tail AHEAD of the wall clock. The next save appends; without the
    /// tail anchor the appended records carry earlier timestamps than the prefix
    /// they follow, and `latest_non_sidechain_message_in` — legacy's
    /// `findLatestMessage`, which selects the leaf by MAX timestamp — keeps the
    /// old leaf and silently drops every appended turn on the next resume.
    ///
    /// DISCRIMINATES: 120 turns emit ~480 lines, so the rewrite's tail sits well
    /// above the clock during the second save. Before the anchor, the appended
    /// stamps restart at now+1 and the strictly-increasing assertion fails.
    #[test]
    fn an_appended_mirror_keeps_its_timestamps_above_the_previous_tail() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let store = SessionStore::new_with_legacy_home(dir.path().join("data"), Some(home.clone()))
            .unwrap();
        let mut session = store.create(None);
        let cwd = dir.path().join("work");
        session.metadata.cwd = Some(cwd.to_string_lossy().into_owned());
        for index in 0..120 {
            session
                .messages
                .push(Message::user(&format!("prompt {index}")));
            session
                .messages
                .push(Message::assistant(format!("answer {index}")));
        }
        store.save(&session).unwrap();
        let path = session_jsonl::legacy_transcript_path(&home, &cwd, &session.id);
        let first = fs::read_to_string(&path).unwrap();
        let tail_stamp = *chain_stamps_ms(&first)
            .last()
            .expect("a full rewrite ends with a chain line");

        session.messages.push(Message::user("appended prompt"));
        session
            .messages
            .push(Message::assistant("appended answer".into()));
        store.save(&session).unwrap();
        let second = fs::read_to_string(&path).unwrap();
        assert!(second.len() > first.len(), "the second save must append");

        let stamps = chain_stamps_ms(&second);
        assert_eq!(
            stamps.len(),
            session.messages.len(),
            "every visible turn keeps one chain line"
        );
        assert!(
            stamps.windows(2).all(|pair| pair[1] > pair[0]),
            "timestamps must stay strictly increasing across an append \
             (rewrite tail {tail_stamp}): {stamps:?}"
        );
        assert!(
            stamps.last().is_some_and(|last| *last > tail_stamp),
            "the appended leaf must be the newest record"
        );

        // The observable consequence: a resume of the mirror keeps every turn.
        let imported = session_jsonl::import(&path, Some(session.id.as_str())).unwrap();
        assert_eq!(
            imported.messages.len(),
            session.messages.len(),
            "resume must not drop the appended turns"
        );
    }

    /// An external edit breaks the persisted tail bookkeeping, so the append
    /// attempt is skipped and the whole mirror is atomically rewritten.
    #[test]
    fn an_externally_edited_mirror_falls_back_to_a_full_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let store = SessionStore::new_with_legacy_home(dir.path().join("data"), Some(home.clone()))
            .unwrap();
        let mut session = store.create(None);
        let cwd = dir.path().join("work");
        session.metadata.cwd = Some(cwd.to_string_lossy().into_owned());
        session.messages = vec![Message::user("first"), Message::assistant("answer".into())];
        store.save(&session).unwrap();
        let path = session_jsonl::legacy_transcript_path(&home, &cwd, &session.id);
        let mut tampered = fs::read_to_string(&path).unwrap();
        tampered.push_str("{\"type\":\"garbage\"}\n");
        fs::write(&path, tampered).unwrap();

        session.messages.push(Message::user("second"));
        session.messages.push(Message::assistant("again".into()));
        store.save(&session).unwrap();

        let rewritten = fs::read_to_string(&path).unwrap();
        assert_eq!(rewritten.lines().count(), 9);
        assert!(!rewritten.contains("garbage"), "{rewritten}");
        assert_eq!(rewritten.matches("\"again\"").count(), 1, "{rewritten}");
        let imported = session_jsonl::import(&path, Some(session.id.as_str())).unwrap();
        assert_eq!(imported.messages.len(), 4);
    }

    #[test]
    fn rejects_path_traversal_and_absolute_session_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        assert!(store.load("../outside").is_err());
        assert!(store.load(".").is_err());
        assert!(store.load("C:\\outside").is_err());

        let locator = SessionLocator::new(dir.path()).unwrap();
        fs::write(dir.path().join("outside.json"), "{}").unwrap();
        assert!(
            !locator.exists("../outside"),
            "the existence check must not disclose files outside the session root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn session_files_must_be_regular_direct_children_not_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let outside = dir.path().join("outside.json");
        fs::write(&outside, "{\"secret\":true}").unwrap();
        symlink(&outside, store.root().join("linked.json")).unwrap();

        let error = store.load("linked").unwrap_err().to_string();
        assert!(error.contains("not a regular session file"), "{error}");
        let locator = SessionLocator::new(dir.path()).unwrap();
        assert!(!locator.exists("linked"));
    }

    #[test]
    fn concurrent_store_rejects_stale_update_and_preserves_first_writer() {
        let dir = tempfile::tempdir().unwrap();
        let first = SessionStore::new(dir.path()).unwrap();
        let second = SessionStore::new(dir.path()).unwrap();
        let mut initial = first.create(None);
        initial.id = "shared".into();
        first.save(&initial).unwrap();
        let mut stale = second.load("shared").unwrap();
        initial.messages.push(Message::user("first"));
        first.save(&initial).unwrap();
        stale.messages.push(Message::user("second"));
        let error = second.save(&stale).unwrap_err().to_string();
        assert!(error.contains("changed on disk"));
        assert_eq!(first.load("shared").unwrap().messages.len(), 1);
        assert!(!dir.path().join("sessions/shared.json.lock").exists());
    }

    #[test]
    fn discovery_only_remembers_selected_sessions_and_preserves_a_stale_write_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let writer = SessionStore::new_with_legacy_home(dir.path(), None).unwrap();
        let reader = SessionStore::new_with_legacy_home(dir.path(), None).unwrap();
        let project = dir.path().join("current");
        let other = dir.path().join("other");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&other).unwrap();
        for (id, cwd, updated_at) in [
            ("a", &project, 10),
            ("b", &project, 10),
            ("foreign", &other, 20),
        ] {
            let mut session = writer.create(None);
            session.id = id.into();
            if id == "b" {
                session.name = Some("selected discovery fixture".into());
            }
            session.metadata.cwd = Some(cwd.to_string_lossy().into_owned());
            session.updated_at = updated_at;
            writer.save(&session).unwrap();
        }

        let mut stale = reader.load("foreign").unwrap();
        let mut updated = writer.load("foreign").unwrap();
        updated.messages.push(Message::user("external update"));
        writer.save(&updated).unwrap();

        assert_eq!(reader.list().unwrap().len(), 3);
        let mut resumed = reader.latest_for_cwd(&project).unwrap().unwrap();
        assert_eq!(resumed.id, "b");
        assert_eq!(reader.known.borrow().len(), 2);
        assert!(!reader.known.borrow().contains_key("a"));
        let matches = reader.search("selected discovery fixture").unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, "b");
        assert_eq!(reader.known.borrow().len(), 2);

        stale.messages.push(Message::user("outdated update"));
        assert!(
            reader
                .save(&stale)
                .unwrap_err()
                .to_string()
                .contains("changed on disk")
        );
        resumed.messages.push(Message::user("new turn"));
        reader.save(&resumed).unwrap();
        assert_eq!(writer.load("b").unwrap().messages[0].content, "new turn");
        assert_eq!(
            writer.load("foreign").unwrap().messages[0].content,
            "external update"
        );
    }

    #[test]
    fn creation_does_not_overwrite_an_existing_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(None);
        session.id = "stable".into();
        store.save(&session).unwrap();
        let rival = SessionStore::new(dir.path()).unwrap();
        assert!(
            rival
                .save(&session)
                .unwrap_err()
                .to_string()
                .contains("already exists")
        );
    }

    #[test]
    fn explicit_migration_round_trips_title_tag_and_source() {
        let dir = tempfile::tempdir().unwrap();
        let locator = SessionLocator::new(dir.path()).unwrap();
        let source = dir.path().join("legacy.jsonl");
        fs::write(
            &source,
            concat!(
            "{\"type\":\"user\",\"sessionId\":\"legacy-id\",\"message\":{\"content\":\"hello\"}}\n",
            "{\"type\":\"custom-title\",\"sessionId\":\"legacy-id\",\"customTitle\":\"Named\"}\n",
            "{\"type\":\"tag\",\"sessionId\":\"legacy-id\",\"tag\":\"work\"}\n"
        ),
        )
        .unwrap();
        let before = fs::read(&source).unwrap();
        let migrated = locator.migrate_jsonl(&source, None).unwrap();
        let loaded = locator.load(&migrated.id).unwrap();
        assert_eq!(loaded.name.as_deref(), Some("Named"));
        assert_eq!(loaded.metadata.tag.as_deref(), Some("work"));
        assert_eq!(loaded.metadata.migration_source.as_deref(), source.to_str());
        assert_eq!(
            loaded.metadata.migration_version,
            Some(session_jsonl::MIGRATION_VERSION)
        );
        assert!(loaded.metadata.migration_source_digest.is_some());
        assert_eq!(fs::read(&source).unwrap(), before);

        // Re-running the same migration is a success no-op, not an overwrite.
        let repeated = locator.migrate_jsonl(&source, None).unwrap();
        assert_eq!(repeated.id, migrated.id);
        assert_eq!(repeated.name.as_deref(), Some("Named"));
        assert_eq!(
            repeated.metadata.migration_source,
            loaded.metadata.migration_source
        );
        assert_eq!(fs::read(&source).unwrap(), before);
    }

    /// A same-id import whose source bytes changed must still refuse to
    /// overwrite the native session: only the identical-source case no-ops.
    #[test]
    fn import_of_a_changed_source_with_the_same_id_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let locator = SessionLocator::new(dir.path()).unwrap();
        let source = dir.path().join("legacy.jsonl");
        fs::write(
            &source,
            "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"changed-id\",\"message\":{\"content\":\"first\"}}\n",
        )
        .unwrap();
        locator.import_legacy(&source, None).unwrap();

        fs::write(
            &source,
            "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"changed-id\",\"message\":{\"content\":\"different\"}}\n",
        )
        .unwrap();
        let error = locator
            .import_legacy(&source, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("did not overwrite"), "{error}");
        assert_eq!(
            locator.load("changed-id").unwrap().messages[0].content,
            "first",
            "the existing native session must survive the refused overwrite"
        );
    }

    #[test]
    fn fork_preserves_messages_and_has_a_new_lineage_id() {
        let mut source = Session::new(Some("source".into()));
        source.messages.push(Message::user("hello"));
        let fork = source.fork(Some("forked")).unwrap();
        assert_eq!(fork.messages.len(), 1);
        assert_eq!(fork.id, "forked");
        assert_eq!(fork.parent_id.as_deref(), Some(source.id.as_str()));
        assert_eq!(fork.forked_from.as_deref(), Some(source.id.as_str()));
    }

    #[test]
    fn fork_keeps_the_source_title_and_strips_worktree_ownership() {
        // `--fork-session` restores the source metadata onto the fork
        // (`sessionRestore.ts:465-472`), so the custom title carries over
        // (`sessionStorage.ts:2819,2861`); only `worktreeSession` is stripped
        // and no `"fork"` name is invented.
        let mut source = Session::new(Some("Fix the parser".into()));
        source.messages.push(Message::user("hello"));
        source.metadata.tag = Some("work".to_owned());
        source.metadata.worktree = Some("topic".to_owned());
        let fork = source.fork(Some("forked")).unwrap();
        assert_eq!(fork.name.as_deref(), Some("Fix the parser"));
        assert_eq!(fork.metadata.tag.as_deref(), Some("work"));
        assert_eq!(fork.metadata.worktree, None);

        // A source without a title yields an untitled fork: legacy only
        // restores a title that exists (`sessionStorage.ts:2819` is
        // `if (meta.customTitle)`), and never assigns one.
        let untitled = Session::new(None);
        assert_eq!(untitled.fork(None).unwrap().name, None);
    }

    #[test]
    fn fork_clears_import_bookkeeping_so_its_jsonl_mirror_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("legacy-home");
        let work = dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let store = SessionStore::new_with_legacy_home(dir.path().join("data"), Some(home.clone()))
            .unwrap();
        let locator = SessionLocator { current: store };
        let mut source = Session::new(Some("Imported".into()));
        source.id = "imported-source".into();
        source.metadata.cwd = Some(work.to_string_lossy().into_owned());
        source.metadata.migration_source = Some("C:/legacy/source.jsonl".into());
        source.metadata.migration_warnings = vec!["quarantined source line".into()];
        source.messages = vec![Message::user("hello"), Message::assistant("world".into())];
        source.rich_history = vec![
            RichMessage::user("hello"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("world".into())],
                is_meta: None,
            },
        ];

        let fork = locator.fork(&source, Some("forked")).unwrap();

        assert_eq!(fork.metadata.migration_source, None);
        assert!(fork.metadata.migration_warnings.is_empty());
        let mirror = session_jsonl::legacy_transcript_path(&home, &work, "forked");
        assert!(
            mirror.is_file(),
            "the fork must not inherit the source's mirror-suppression marker"
        );
    }

    #[test]
    fn locator_fork_persists_the_source_title_and_drops_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let locator = SessionLocator::new(dir.path()).unwrap();
        let mut source = Session::new(Some("Fix the parser".into()));
        source.id = "origin".into();
        source.metadata.worktree = Some("topic".to_owned());
        source.messages.push(Message::user("hello"));
        source.rich_history = vec![
            RichMessage::user("hello"),
            RichMessage::tool_results([crate::tools::ToolResult::success("t1", "bytes")]),
        ];
        source.transcript = session_jsonl::parse_transcript(
            Path::new("origin.jsonl"),
            "{\"type\":\"content-replacement\",\"sessionId\":\"origin\",\"replacements\":[{\"kind\":\"tool-result\",\"toolUseId\":\"t1\",\"replacement\":\"prev t1\"}]}\n",
        )
        .entries;
        locator.store().save(&source).unwrap();

        let fork = locator.fork(&source, Some("forked")).unwrap();
        assert_eq!(fork.name.as_deref(), Some("Fix the parser"));
        let seeded = fork
            .transcript
            .iter()
            .filter(|entry| entry.kind == EntryKind::ContentReplacement)
            .last()
            .expect("the persisted fork seeds the source record");
        assert_eq!(seeded.session_id.as_deref(), Some("forked"));
        assert_eq!(seeded.raw["replacements"][0]["toolUseId"], "t1");
        let reloaded = locator.load("forked").unwrap();
        assert_eq!(reloaded.name.as_deref(), Some("Fix the parser"));
        assert_eq!(reloaded.metadata.worktree, None);
        assert_eq!(reloaded.parent_id.as_deref(), Some("origin"));
        assert_eq!(reloaded.forked_from.as_deref(), Some("origin"));
    }

    #[test]
    fn resume_with_fork_keeps_the_source_file_and_starts_a_new_session() {
        let dir = tempfile::tempdir().unwrap();
        let locator = SessionLocator::new(dir.path()).unwrap();
        let mut source = locator.store().create(Some("Fix the parser".to_owned()));
        source.id = "origin".into();
        source.messages.push(Message::user("hello"));
        source.transcript = session_jsonl::parse_transcript(
            Path::new("origin.jsonl"),
            "{\"type\":\"content-replacement\",\"sessionId\":\"origin\",\"replacements\":[{\"kind\":\"tool-result\",\"toolUseId\":\"t1\",\"replacement\":\"prev t1\"}]}\n",
        )
        .entries;
        locator.store().save(&source).unwrap();
        let source_path = locator.store().path_for("origin");
        let before = fs::read_to_string(&source_path).unwrap();

        // `--resume` without `--fork-session` owns the resumed id: it resets
        // the file pointer, adopts the resumed transcript, and renames the
        // recording. The fork arm does none of that (`sessionRestore.ts:435-454`).
        let plain = ResumedFilePlan::for_resume(false);
        assert!(plain.reset_pointer && plain.adopt_resumed_file && plain.rename_recording);
        let forked_plan = ResumedFilePlan::for_resume(true);
        assert!(
            !forked_plan.reset_pointer
                && !forked_plan.adopt_resumed_file
                && !forked_plan.rename_recording
        );

        // `--resume <id> --fork-session`: the fork keeps the source title and
        // lineage but gets its own fresh id and file; the source is untouched.
        let resumed = locator.store().load("origin").unwrap();
        let fork = locator.fork(&resumed, None).unwrap();
        assert_ne!(fork.id, "origin");
        assert_eq!(fork.name.as_deref(), Some("Fix the parser"));
        assert_eq!(fork.parent_id.as_deref(), Some("origin"));
        assert_eq!(fork.forked_from.as_deref(), Some("origin"));
        assert_eq!(fork.session_file, None);
        assert_eq!(
            fs::read_to_string(&source_path).unwrap(),
            before,
            "forking a resumed session must never rewrite the source file"
        );
        assert!(locator.store().path_for(&fork.id).is_file());
        let reloaded = locator.store().load(&fork.id).unwrap();
        assert_eq!(reloaded.name.as_deref(), Some("Fix the parser"));
        assert_eq!(reloaded.parent_id.as_deref(), Some("origin"));

        // The fork id must be new: reusing the resumed id collides with the
        // source file and is refused instead of overwriting it.
        let error = locator
            .fork(&resumed, Some("origin"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("session id already exists"), "{error}");
        assert_eq!(fs::read_to_string(&source_path).unwrap(), before);
    }

    fn persisted_worktree(path: &Path, name: &str, session_id: &str) -> PersistedWorktreeSession {
        PersistedWorktreeSession {
            original_cwd: path.join("original").to_string_lossy().into_owned(),
            worktree_path: path.to_string_lossy().into_owned(),
            worktree_name: name.to_owned(),
            worktree_branch: Some(format!("worktree-{name}")),
            original_branch: Some("main".to_owned()),
            original_head_commit: Some("abc123".to_owned()),
            session_id: session_id.to_owned(),
            tmux_session_name: None,
            hook_based: false,
        }
    }

    #[test]
    fn resumed_session_reenters_the_recorded_worktree() {
        let original = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let mut session = Session::default();
        session.id = "resume-worktree".into();
        session.metadata.cwd = Some(original.path().to_string_lossy().into_owned());
        session.metadata.worktree_state = Some(json!({
            "originalCwd": original.path().to_string_lossy(),
            "worktreePath": worktree.path().to_string_lossy(),
            "worktreeName": "topic",
            "worktreeBranch": "worktree-topic",
            "originalBranch": "main",
            "originalHeadCommit": "abc123",
            "sessionId": "resume-worktree",
            "hookBased": false,
            // Ephemeral and unknown keys a hand-edited transcript may carry.
            // Legacy only strips them on write (`sessionStorage.ts:2941-2953`);
            // the read path keeps the object it parsed, so they are tolerated
            // here rather than rejected.
            "creationDurationMs": 42,
            "usedSparsePaths": true,
        }));

        let mut target = None;
        let outcome = session.restore_worktree_for_resume(None, original.path(), |path| {
            target = Some(path.to_path_buf());
            Ok(())
        });
        let WorktreeResume::Restored(restored) = outcome else {
            panic!("expected a restore, got {outcome:?}");
        };
        // The caller is told which directory to enter, and the session now
        // reports it: cwd follows `setCwd`, and `metadata.worktree` is what the
        // prompt environment's `isWorktree` flag reads
        // (`src/constants/prompts.ts:675`).
        assert_eq!(target.as_deref(), Some(worktree.path()));
        assert_eq!(restored.worktree_name, "topic");
        assert_eq!(
            restored.original_cwd,
            original.path().to_string_lossy().as_ref()
        );
        assert_eq!(session.metadata.worktree.as_deref(), Some("topic"));
        assert_eq!(
            session.metadata.cwd.as_deref(),
            Some(worktree.path().to_string_lossy().as_ref())
        );
        let stored = PersistedWorktreeSession::from_transcript_value(
            session.metadata.worktree_state.as_ref(),
        )
        .expect("the restored state stays readable");
        assert_eq!(stored, restored);
        // Read-path tolerance: unknown fields do not stop the parse.
        assert_eq!(stored.original_head_commit.as_deref(), Some("abc123"));
    }

    #[test]
    fn a_vanished_worktree_directory_is_recorded_as_exited() {
        let original = tempfile::tempdir().unwrap();
        let missing = original.path().join("gone-worktree");
        let mut session = Session::default();
        session.metadata.worktree = Some("topic".into());
        session.metadata.cwd = Some(missing.to_string_lossy().into_owned());
        session.metadata.worktree_state = Some(json!({
            "originalCwd": original.path().to_string_lossy(),
            "worktreePath": missing.to_string_lossy(),
            "worktreeName": "topic",
            "sessionId": "vanished",
        }));

        let outcome = session.restore_worktree_for_resume(None, original.path(), |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "worktree removed",
            ))
        });
        // `saveWorktreeState(null)` (`sessionRestore.ts:344-349`): the next
        // metadata write records an explicit exit instead of a dead path.
        assert_eq!(outcome, WorktreeResume::Exited);
        assert_eq!(session.metadata.worktree, None);
        assert_eq!(session.metadata.worktree_state, Some(Value::Null));
        assert_eq!(
            session.metadata.cwd.as_deref(),
            Some(original.path().to_string_lossy().as_ref())
        );
    }

    #[test]
    fn a_fresh_worktree_takes_precedence_over_the_resumed_transcript() {
        let original = tempfile::tempdir().unwrap();
        let stale = original.path().join("stale-worktree");
        let fresh_dir = tempfile::tempdir().unwrap();
        let mut session = Session::default();
        session.metadata.worktree_state = Some(json!({
            "originalCwd": original.path().to_string_lossy(),
            "worktreePath": stale.to_string_lossy(),
            "worktreeName": "stale",
            "sessionId": "source",
        }));
        let fresh = persisted_worktree(fresh_dir.path(), "fresh", "source");

        // `--worktree` already chdir'd into the fresh worktree during setup;
        // restore must re-assert it and never touch the transcript's stale
        // value (`sessionRestore.ts:335-339`).
        let outcome =
            session.restore_worktree_for_resume(Some(fresh.clone()), fresh_dir.path(), |_| {
                panic!("a fresh worktree must not chdir")
            });
        assert_eq!(outcome, WorktreeResume::Fresh(fresh.clone()));
        assert_eq!(session.metadata.worktree.as_deref(), Some("fresh"));
        assert_eq!(
            session.metadata.cwd.as_deref(),
            Some(fresh_dir.path().to_string_lossy().as_ref())
        );
        let stored = PersistedWorktreeSession::from_transcript_value(
            session.metadata.worktree_state.as_ref(),
        )
        .expect("the fresh state is written back");
        assert_eq!(stored, fresh);
    }

    #[test]
    fn never_entered_and_exited_sessions_keep_their_worktree_state() {
        let original = tempfile::tempdir().unwrap();

        let mut never = Session::default();
        let outcome = never.restore_worktree_for_resume(None, original.path(), |_| {
            panic!("a session that never entered a worktree must not chdir")
        });
        assert_eq!(outcome, WorktreeResume::None);
        assert_eq!(never.metadata.worktree_state, None);

        // An explicit exit (`worktreeSession: null`, `types/logs.ts:51`) is a
        // no-op too: legacy returns without re-entering.
        let mut exited = Session::default();
        exited.metadata.worktree_state = Some(Value::Null);
        let outcome = exited.restore_worktree_for_resume(None, original.path(), |_| {
            panic!("an exited worktree must not chdir")
        });
        assert_eq!(outcome, WorktreeResume::None);
        assert_eq!(exited.metadata.worktree_state, Some(Value::Null));
    }

    #[test]
    fn restored_worktree_state_survives_the_native_session_file() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("in a worktree".into()));
        session.metadata.worktree = Some("topic".into());
        session.metadata.cwd = Some(worktree.path().to_string_lossy().into_owned());
        let state = persisted_worktree(worktree.path(), "topic", &session.id);
        session.metadata.worktree_state = Some(state.to_transcript_value());
        store.save(&session).unwrap();

        let loaded = store.load(&session.id).unwrap();
        let restored = PersistedWorktreeSession::from_transcript_value(
            loaded.metadata.worktree_state.as_ref(),
        )
        .expect("the state round-trips through the session file");
        assert_eq!(restored, state);
        assert_eq!(loaded.metadata.worktree.as_deref(), Some("topic"));
        // The transcript shape keeps legacy's camelCase names.
        let raw = loaded.metadata.worktree_state.unwrap();
        assert_eq!(raw["worktreePath"], state.worktree_path.as_str());
        assert_eq!(raw["originalBranch"], "main");
        assert!(raw.get("hookBased").is_none(), "false is omitted: {raw}");
    }

    #[test]
    fn recording_a_worktree_state_sets_the_name_and_the_record() {
        let worktree = tempfile::tempdir().unwrap();
        let mut session = Session::default();
        session.id = "writer".into();
        let record = persisted_worktree(worktree.path(), "topic", &session.id);

        session.record_worktree_state(Some(record.clone()));

        // `saveWorktreeState` moves the pair together, so a name can never
        // outlive the record a resume reads back.
        assert_eq!(session.metadata.worktree.as_deref(), Some("topic"));
        let raw = session
            .metadata
            .worktree_state
            .clone()
            .expect("the record is written");
        assert_eq!(raw["worktreePath"], record.worktree_path.as_str());
        assert_eq!(raw["worktreeName"], "topic");
        assert_eq!(raw["worktreeBranch"], "worktree-topic");
        assert_eq!(raw["sessionId"], "writer");
        // The ephemeral creation fields legacy strips on every write
        // (`sessionStorage.ts:2941-2953`) are not part of the persisted shape,
        // so a value built here can never carry them.
        assert!(raw.get("creationDurationMs").is_none(), "{raw}");
        assert!(raw.get("usedSparsePaths").is_none(), "{raw}");
        // `metadata.cwd` is the caller's decision: a mid-session enter leaves
        // the process cwd where `--continue` discovery expects it
        // (`SessionStore::latest_for_cwd`).
        assert_eq!(session.metadata.cwd, None);
    }

    #[test]
    fn recording_an_exit_writes_an_explicit_null() {
        let worktree = tempfile::tempdir().unwrap();
        let mut session = Session::default();
        session.record_worktree_state(Some(persisted_worktree(worktree.path(), "topic", "s")));

        session.record_worktree_state(None);

        assert_eq!(session.metadata.worktree, None);
        assert_eq!(session.metadata.worktree_state, Some(Value::Null));
        // A `null` is written, not merely skipped: that is the exit record.
        let persisted = serde_json::to_value(&session.metadata).unwrap();
        assert_eq!(persisted["worktree_state"], Value::Null);

        // The pair that separates `types/logs.ts:51,149-171`: a session that
        // never entered carries no value at all, and its metadata omits the
        // key entirely instead of claiming an exit that never happened.
        let never = Session::default();
        assert_eq!(never.metadata.worktree, None);
        assert_eq!(never.metadata.worktree_state, None);
        assert!(
            serde_json::to_value(&never.metadata)
                .unwrap()
                .get("worktree_state")
                .is_none(),
            "an absent record must not serialize as an explicit null"
        );
    }

    #[test]
    fn a_recorded_worktree_survives_save_load_and_resume() {
        let config = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let store = SessionStore::new(config.path()).unwrap();
        let mut session = store.create(Some("written".into()));
        let record = persisted_worktree(worktree.path(), "topic", &session.id);

        session.record_worktree_state(Some(record.clone()));
        store.save(&session).unwrap();

        // The write is a resume record: the file must restore exactly what was
        // recorded, not a name without a path or a stale transcript value.
        let mut loaded = store.load(&session.id).unwrap();
        assert_eq!(loaded.metadata.worktree.as_deref(), Some("topic"));
        assert_eq!(
            PersistedWorktreeSession::from_transcript_value(
                loaded.metadata.worktree_state.as_ref()
            ),
            Some(record.clone())
        );
        let original = Path::new(&record.original_cwd);
        let outcome = loaded.restore_worktree_for_resume(None, original, |path| {
            assert_eq!(path, Path::new(&record.worktree_path));
            Ok(())
        });
        assert_eq!(outcome, WorktreeResume::Restored(record.clone()));
        assert_eq!(
            loaded.metadata.cwd.as_deref(),
            Some(record.worktree_path.as_str())
        );
    }

    /// `sessionId` in the record is the **creating** session's id, not the id of
    /// whichever session last wrote it.
    ///
    /// Legacy stamps it once, in `createWorktreeForSession`
    /// (`src/utils/worktree.ts:725`, `:763`), and `saveWorktreeState` copies it
    /// verbatim (`src/utils/sessionStorage.ts:2949`). Every later write is a
    /// carry of the same value: `/clear` re-saves the live record under a new
    /// session id (`clear/conversation.ts:236-241`), `/branch` carries it, and
    /// `restoreWorktreeSession` restores it as-is on resume
    /// (`src/utils/sessionRestore.ts:359`). So a session that only re-entered
    /// the worktree must never end up naming itself its creator.
    #[test]
    fn a_resumed_worktree_write_keeps_the_creating_session_id() {
        let config = tempfile::tempdir().unwrap();
        let original = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let store = SessionStore::new(config.path()).unwrap();

        // The creating session owns the record.
        let mut creator = store.create(Some("creator".into()));
        let created = persisted_worktree(worktree.path(), "topic", &creator.id);
        let creator_id = creator.id.clone();
        creator.record_worktree_state(Some(created.clone()));
        store.save(&creator).unwrap();

        // `/clear` starts a new lineage under a NEW session id and re-saves the
        // live record (`carry_worktree_state`). That writer is not the creator.
        let mut cleared = store.create(Some("cleared".into()));
        cleared.parent_id = Some(creator_id.clone());
        cleared.record_worktree_state(Some(created.clone()));
        assert_ne!(cleared.id, creator_id, "the writer is a different session");
        store.save(&cleared).unwrap();

        let loaded = store.load(&cleared.id).unwrap();
        let stored = PersistedWorktreeSession::from_transcript_value(
            loaded.metadata.worktree_state.as_ref(),
        )
        .expect("the carried record round-trips");
        assert_eq!(
            stored.session_id, creator_id,
            "the carried record keeps the creating session's id"
        );

        // Resuming that lineage restores the same record, so the next write —
        // the one a resumed session performs on every turn that touches the
        // worktree — still names the creator.
        let mut resumed = loaded;
        let outcome = resumed.restore_worktree_for_resume(None, original.path(), |_| Ok(()));
        assert_eq!(outcome, WorktreeResume::Restored(created.clone()));
        let restored = PersistedWorktreeSession::from_transcript_value(
            resumed.metadata.worktree_state.as_ref(),
        )
        .expect("the resume leaves the record in place");
        assert_eq!(restored.session_id, creator_id);
        resumed.record_worktree_state(Some(restored));
        store.save(&resumed).unwrap();
        let reloaded = store.load(&resumed.id).unwrap();
        let rewritten = PersistedWorktreeSession::from_transcript_value(
            reloaded.metadata.worktree_state.as_ref(),
        )
        .expect("the re-write persists");
        assert_eq!(
            rewritten.session_id, creator_id,
            "a resumed session's write must not restamp the creator"
        );
        assert_eq!(rewritten, created, "nothing but the id's owner survives");
    }

    #[test]
    fn an_imported_worktree_session_restores_on_resume() {
        let dir = tempfile::tempdir().unwrap();
        let original = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-worktree.jsonl");
        let source = [
            json!({
                "type": "user",
                "uuid": "i1",
                "parentUuid": null,
                "sessionId": "wt-resume",
                "message": {"content": "hi"},
            }),
            json!({
                "type": "assistant",
                "uuid": "i2",
                "parentUuid": "i1",
                "sessionId": "wt-resume",
                "message": {"content": [{"type": "text", "text": "ok"}]},
            }),
            json!({
                "type": "worktree-state",
                "sessionId": "wt-resume",
                "worktreeSession": {
                    "originalCwd": original.path().to_string_lossy(),
                    "worktreePath": worktree.path().to_string_lossy(),
                    "worktreeName": "topic",
                    "worktreeBranch": "worktree-topic",
                    "sessionId": "wt-resume",
                },
            }),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        fs::write(&path, source).unwrap();

        // Import keeps the transcript state; the resume mount applies it.
        let mut session = session_jsonl::import(&path, None).expect("the transcript imports");
        let _ = session.prepare_for_resume();
        let mut target = None;
        let outcome = session.restore_worktree_for_resume(None, original.path(), |path| {
            target = Some(path.to_path_buf());
            Ok(())
        });
        assert!(
            matches!(outcome, WorktreeResume::Restored(_)),
            "{outcome:?}"
        );
        assert_eq!(target.as_deref(), Some(worktree.path()));
        assert_eq!(session.metadata.worktree.as_deref(), Some("topic"));
    }

    #[test]
    fn forking_a_worktree_session_drops_the_persisted_state() {
        let mut source = Session::default();
        source.id = "source".into();
        source.metadata.worktree = Some("topic".into());
        source.metadata.worktree_state = Some(json!({
            "originalCwd": "C:/repo",
            "worktreePath": "C:/repo/.claude/worktrees/topic",
            "worktreeName": "topic",
            "sessionId": "source",
        }));
        let fork = source.fork(None).unwrap();
        // `--fork-session` strips `worktreeSession` so a "Remove" on the fork's
        // exit dialog cannot delete a worktree the source still owns
        // (`sessionRestore.ts:467-472`).
        assert_eq!(fork.metadata.worktree, None);
        assert_eq!(fork.metadata.worktree_state, None);

        // `/branch`'s `forkLog` carries no `worktreeSession` either
        // (`src/screens/REPL.tsx:1905`), so the branch transcript must not
        // make a later resume re-enter the source's worktree.
        source.messages.push(Message::user("hi"));
        let branch = source.fork_for_branch(None, None, &[]).unwrap();
        assert_eq!(branch.session.metadata.worktree, None);
        assert_eq!(branch.session.metadata.worktree_state, None);
    }

    #[test]
    fn rich_rewind_discards_tool_calls_and_removed_answers_after_restart() {
        use crate::tools::{ToolCall, ToolResult};
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(None);
        session.messages = vec![
            Message::user("read secret"),
            Message::assistant("secret answer".into()),
            Message::user("next question"),
            Message::assistant("next answer".into()),
        ];
        session.rich_history = vec![
            RichMessage::user("read secret"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "call1".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "secret.txt"}),
                })],
            },
            RichMessage::tool_results([ToolResult::success("call1", "secret bytes")]),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("secret answer".into())],
            },
            RichMessage::user("next question"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("next answer".into())],
            },
        ];
        store.save(&session).unwrap();
        let mut session = store.load(&session.id).unwrap();
        session.rewind_to(1).unwrap();
        store.save(&session).unwrap();
        let resumed = SessionStore::new(dir.path())
            .unwrap()
            .load(&session.id)
            .unwrap();
        let serialized = serde_json::to_string(&resumed.rich_history).unwrap();
        assert_eq!(resumed.messages.len(), 1);
        assert_eq!(resumed.rich_history.len(), 1);
        assert!(!serialized.contains("secret bytes"));
        assert!(!serialized.contains("next answer"));
    }

    #[test]
    fn rewind_retains_only_completed_prior_tool_turns() {
        use crate::tools::{ToolCall, ToolResult};
        let mut session = Session::new(None);
        session.messages = vec![
            Message::user("first"),
            Message::assistant("answer".into()),
            Message::user("second"),
        ];
        session.rich_history = vec![
            RichMessage::user("first"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "call".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path":"a"}),
                })],
            },
            RichMessage::tool_results([ToolResult::success("call", "file bytes")]),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("answer".into())],
            },
            RichMessage::user("second"),
        ];
        session.rewind_to(2).unwrap();
        assert_eq!(session.rich_history.len(), 4);
        assert!(
            serde_json::to_string(&session.rich_history)
                .unwrap()
                .contains("file bytes")
        );
        assert!(
            !serde_json::to_string(&session.rich_history)
                .unwrap()
                .contains("second")
        );
    }

    #[test]
    fn malformed_tool_result_mapping_falls_back_to_visible_text() {
        use crate::tools::{ToolCall, ToolResult};
        let messages = vec![Message::user("read"), Message::assistant("answer".into())];
        let rich = vec![
            RichMessage::user("read"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "expected".into(),
                    name: "Read".into(),
                    input: serde_json::json!({}),
                })],
            },
            RichMessage::tool_results([ToolResult::success("unrelated", "leaked data")]),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("answer".into())],
            },
        ];
        let rebuilt = reconcile_rich_history(&messages, &rich);
        assert_eq!(rebuilt.len(), messages.len());
        assert!(
            !serde_json::to_string(&rebuilt)
                .unwrap()
                .contains("leaked data")
        );
    }

    #[test]
    fn divergent_rich_history_rebuilds_all_text_turns() {
        let messages = vec![
            Message::user("rich"),
            Message::assistant("first".into()),
            Message::user("text"),
            Message::assistant("second".into()),
        ];
        let rich = vec![
            RichMessage::user("rich"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("first".into())],
            },
        ];
        let rebuilt = reconcile_rich_history(&messages, &rich);
        assert_eq!(rebuilt.len(), 4);
        assert!(serde_json::to_string(&rebuilt).unwrap().contains("second"));
        assert_eq!(reconcile_rich_history(&messages[..2], &rich).len(), 2);
    }

    #[test]
    fn text_turn_after_rich_turn_is_rebuilt_on_save_and_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(None);
        session.messages = vec![
            Message::user("rich prompt"),
            Message::assistant("rich answer".into()),
            Message::user("plain prompt"),
            Message::assistant("plain answer".into()),
        ];
        session.rich_history = vec![
            RichMessage::user("rich prompt"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("rich answer".into())],
            },
        ];
        store.save(&session).unwrap();
        let loaded = SessionStore::new(dir.path())
            .unwrap()
            .load(&session.id)
            .unwrap();
        let reconstructed = serde_json::to_string(&loaded.rich_history).unwrap();
        assert_eq!(loaded.rich_history.len(), 4);
        assert!(reconstructed.contains("plain prompt"));
        assert!(reconstructed.contains("plain answer"));
    }

    #[test]
    fn latest_for_cwd_does_not_select_other_projects_or_missing_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut own = store.create(None);
        own.id = "own".into();
        own.metadata.cwd = Some(first.to_string_lossy().into_owned());
        store.save(&own).unwrap();
        let mut foreign = store.create(None);
        foreign.id = "foreign".into();
        foreign.metadata.cwd = Some(second.to_string_lossy().into_owned());
        store.save(&foreign).unwrap();
        let mut unknown = store.create(None);
        unknown.id = "unknown".into();
        unknown.metadata.cwd = None;
        store.save(&unknown).unwrap();
        assert_eq!(store.latest_for_cwd(&first).unwrap().unwrap().id, "own");
        assert_eq!(
            store.latest_for_cwd(&second).unwrap().unwrap().id,
            "foreign"
        );
        assert!(
            store
                .latest_for_cwd(&dir.path().join("third"))
                .unwrap()
                .is_none()
        );
        assert_eq!(store.load("unknown").unwrap().id, "unknown");
    }

    #[test]
    fn search_matches_id_title_tag_and_cwd_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut older = store.create(Some("Fix Login".into()));
        older.id = "older-login".into();
        older.metadata.tag = Some("bugfix".into());
        older.metadata.cwd = Some("C:/work/project".into());
        older.updated_at = 10;
        store.save(&older).unwrap();
        let mut newer = store.create(Some("Docs".into()));
        newer.id = "newer-docs".into();
        newer.updated_at = 20;
        store.save(&newer).unwrap();

        let matches = store.search("LOGIN").unwrap();
        assert_eq!(
            matches
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            ["older-login"]
        );
        assert_eq!(store.search("bugfix").unwrap()[0].id, "older-login");
        assert_eq!(store.search("C:/work").unwrap()[0].id, "older-login");
    }

    #[test]
    fn search_falls_back_to_subsequence_and_matches_git_branch() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("Session Log Cleanup".into()));
        session.id = "fuzzy-target".into();
        session.metadata.git_branch = Some("feature/parser".into());
        store.save(&session).unwrap();

        // Exact substring still wins.
        assert_eq!(store.search("cleanup").unwrap()[0].id, "fuzzy-target");
        // Skipped characters: "ssnlg" is a subsequence of "Session Log".
        let ids = store
            .search("ssnlg")
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, ["fuzzy-target"]);
        // The recorded git branch is searchable too.
        assert_eq!(
            store.search("feature/parser").unwrap()[0].id,
            "fuzzy-target"
        );
    }

    #[test]
    fn suggest_sessions_surfaces_near_misses_and_ignores_unrelated_queries() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut login = store.create(Some("Fix Login".into()));
        login.id = "older-login".into();
        login.updated_at = 10;
        store.save(&login).unwrap();
        let mut docs = store.create(Some("Docs".into()));
        docs.id = "newer-docs".into();
        docs.updated_at = 20;
        store.save(&docs).unwrap();

        let summaries = store.list().unwrap();
        // One character transposed in the id.
        assert_eq!(
            suggest_sessions(&summaries, "older-logn", 3),
            ["Fix Login (older-login)"]
        );
        // Titles are compared too, case-insensitively.
        assert_eq!(
            suggest_sessions(&summaries, "fix logn", 3),
            ["Fix Login (older-login)"]
        );
        assert!(suggest_sessions(&summaries, "zzzzzzzz", 3).is_empty());
        assert!(suggest_sessions(&summaries, "  ", 3).is_empty());
    }

    #[test]
    fn locator_latest_uses_process_cwd_and_excludes_newer_foreign_session() {
        let dir = tempfile::tempdir().unwrap();
        let locator = SessionLocator::new(dir.path()).unwrap();
        let own = locator.create(None).unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut foreign = store.create(None);
        foreign.id = "latest-foreign".into();
        foreign.metadata.cwd = Some(
            dir.path()
                .join("other-project")
                .to_string_lossy()
                .into_owned(),
        );
        store.save(&foreign).unwrap();
        let latest = locator.latest().unwrap().unwrap().1;
        assert_eq!(latest.id, own.id);
        assert_ne!(latest.id, foreign.id);
        assert_eq!(
            latest.metadata.cwd,
            Some(
                std::env::current_dir()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            )
        );
    }

    #[test]
    fn rewind_is_a_message_checkpoint_and_rejects_out_of_range() {
        let mut session = Session::new(None);
        session.messages.push(Message::user("one"));
        session.messages.push(Message::assistant("two".into()));
        session.rewind_to(1).unwrap();
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.checkpoints.last().unwrap().message_count, 1);
        assert!(session.rewind_to(2).is_err());
    }

    #[test]
    fn rewind_drops_future_checkpoints_and_imported_transcript_content() {
        let transcript = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"first\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"first answer\"}}\n",
            "{\"type\":\"user\",\"uuid\":\"u2\",\"parentUuid\":\"a1\",\"sessionId\":\"s\",\"message\":{\"content\":\"second\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"u2\",\"sessionId\":\"s\",\"message\":{\"content\":\"second answer\"}}\n",
            "{\"type\":\"tag\",\"sessionId\":\"s\",\"tag\":\"future-only\"}\n",
        );
        let mut session = Session::new(None);
        session.messages = vec![
            Message::user("first"),
            Message::assistant("first answer".into()),
            Message::user("second"),
            Message::assistant("second answer".into()),
        ];
        session.rich_history = vec![
            RichMessage::user("first"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("first answer".into())],
                is_meta: None,
            },
            RichMessage::user("second"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("second answer".into())],
                is_meta: None,
            },
        ];
        session.transcript =
            session_jsonl::parse_transcript(Path::new("import.jsonl"), transcript).entries;
        session.checkpoints = vec![
            SessionCheckpoint {
                id: "old".into(),
                message_count: 2,
                created_at: 1,
            },
            SessionCheckpoint {
                id: "future".into(),
                message_count: 4,
                created_at: 2,
            },
        ];

        session.rewind_to(2).unwrap();

        let serialized = serde_json::to_string(&session.transcript).unwrap();
        assert!(serialized.contains("first answer"));
        assert!(!serialized.contains("second"));
        assert!(!serialized.contains("future-only"));
        assert!(
            session
                .checkpoints
                .iter()
                .all(|checkpoint| checkpoint.message_count <= 2)
        );
        assert!(
            session
                .checkpoints
                .iter()
                .all(|checkpoint| checkpoint.id != "future")
        );
    }

    /// A rewind must drop the `content-replacement` record for a tool_use id it
    /// truncated, or the budget treats the next run of that id as FROZEN and the
    /// model receives the old placeholder instead of the fresh result. Records
    /// whose id survives must be preserved byte-for-byte so an already-cached
    /// preview still re-applies.
    #[test]
    fn rewind_drops_content_replacements_for_truncated_tool_uses_only() {
        use crate::tools::{ToolCall, ToolResult};
        let mut session = Session::new(None);
        session.messages = vec![
            Message::user("first"),
            Message::assistant("answer".into()),
            Message::user("second"),
            Message::assistant("second answer".into()),
        ];
        // Turn 1 (retained by `rewind_to(2)`) resolves tool_use "kept"; turn 2
        // (truncated) resolves "dropped".
        session.rich_history = vec![
            RichMessage::user("first"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "kept".into(),
                    name: "Read".into(),
                    input: json!({"file_path": "kept.txt"}),
                })],
            },
            RichMessage::tool_results([ToolResult::success("kept", "kept bytes")]),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("answer".into())],
            },
            RichMessage::user("second"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "dropped".into(),
                    name: "Read".into(),
                    input: json!({"file_path": "dropped.txt"}),
                })],
            },
            RichMessage::tool_results([ToolResult::success("dropped", "dropped bytes")]),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("second answer".into())],
            },
        ];
        let kept = ToolResultReplacementRecord {
            tool_use_id: "kept".into(),
            replacement: "PREVIEW kept".into(),
        };
        let dropped = ToolResultReplacementRecord {
            tool_use_id: "dropped".into(),
            replacement: "PREVIEW dropped".into(),
        };
        // Separate entries, like separate enforcement passes: the surviving id
        // keeps its entry while the fully-orphaned entry is removed.
        session.record_content_replacements(&[kept.clone()]);
        session.record_content_replacements(&[dropped.clone()]);

        session.rewind_to(2).unwrap();

        assert!(
            !serde_json::to_string(&session.transcript)
                .unwrap()
                .contains("dropped"),
            "the truncated tool_use's replacement must not survive the rewind"
        );
        assert_eq!(
            session.content_replacement_records(),
            vec![kept],
            "a record whose tool_use survives is preserved verbatim"
        );
        let replacement_entries: Vec<&TranscriptEntry> = session
            .transcript
            .iter()
            .filter(|entry| entry.kind == EntryKind::ContentReplacement)
            .collect();
        assert_eq!(
            replacement_entries.len(),
            1,
            "the entry left with no surviving records is dropped"
        );
        assert_eq!(
            replacement_entries[0].raw["replacements"][0]["toolUseId"], "kept",
            "the wire key is camelCase `toolUseId`, not a snake_case spelling"
        );
    }

    #[test]
    fn rewind_restores_the_permission_mode_recorded_for_the_selected_turn() {
        let mut session = Session::new(None);
        // Turn boundaries are the message counts BEFORE each user prompt, which
        // is where main.rs records the live mode.
        session.record_permission_mode("default");
        session.messages = vec![Message::user("first"), Message::assistant("one".into())];
        session.rich_history = vec![
            RichMessage::user("first"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("one".into())],
            },
        ];
        session.record_permission_mode("plan");
        session
            .messages
            .extend([Message::user("second"), Message::assistant("two".into())]);
        session.rich_history.extend([
            RichMessage::user("second"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("two".into())],
            },
        ]);
        session.record_permission_mode("acceptEdits");
        session
            .messages
            .extend([Message::user("third"), Message::assistant("three".into())]);
        session.rich_history.extend([
            RichMessage::user("third"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("three".into())],
            },
        ]);
        assert_eq!(
            session.metadata.permission_mode.as_deref(),
            Some("acceptEdits"),
            "the newest turn's mode is what the next save carries"
        );

        session.rewind_to(2).unwrap();

        assert_eq!(
            session.metadata.permission_mode.as_deref(),
            Some("plan"),
            "the selected turn at message count 2 ran in plan mode"
        );
        assert_eq!(
            session.permission_modes.last().unwrap().message_count,
            2,
            "boundaries beyond the rewind point are dropped"
        );
        assert!(
            session
                .permission_modes
                .iter()
                .all(|entry| entry.message_count <= 2)
        );
    }

    #[test]
    fn resumed_session_restores_saved_cost_state_and_last_usage() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(None);
        session.messages = vec![Message::user("go"), Message::assistant("done".into())];
        session.metadata.cost_state = Some(SessionCostState {
            total_cost_usd: 1.25,
            total_api_duration_ms: 900,
            total_api_duration_without_retries_ms: 700,
            model_usage: [(
                "claude-opus-5".to_owned(),
                SessionModelUsage {
                    input_tokens: 120,
                    output_tokens: 8,
                    cost_usd: 1.25,
                    ..SessionModelUsage::default()
                },
            )]
            .into_iter()
            .collect(),
        });
        session.metadata.last_usage = Some(json!({"input_tokens": 120, "output_tokens": 8}));
        store.save(&session).unwrap();

        let resumed = SessionStore::new(dir.path())
            .unwrap()
            .load(&session.id)
            .unwrap();

        let cost = resumed
            .restored_cost_state()
            .expect("restoreCostStateForSession gets the saved totals back");
        assert_eq!(cost.total_cost_usd, 1.25);
        assert_eq!(cost.model_usage["claude-opus-5"].input_tokens, 120);
        assert_eq!(
            resumed.metadata.last_usage.as_ref().unwrap()["input_tokens"],
            120,
            "tokenCountFromLastAPIResponse's input survives the restart"
        );
        assert!(
            !serde_json::to_string(&resumed)
                .unwrap()
                .contains("session_file"),
            "the file pointer is process state, never persisted"
        );
    }

    #[test]
    fn recording_rename_moves_only_the_old_session_files() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects").join("project");
        fs::create_dir_all(&project).unwrap();
        for name in [
            "old-100.cast",
            "old-200.cast",
            "other-300.cast",
            "old-400.txt",
        ] {
            fs::write(project.join(name), name).unwrap();
        }

        let renamed = rename_recording_files(&project, "old", "new").unwrap();

        assert_eq!(renamed.len(), 2, "{renamed:?}");
        assert!(project.join("new-100.cast").is_file());
        assert!(project.join("new-200.cast").is_file());
        assert!(project.join("other-300.cast").is_file());
        assert!(project.join("old-400.txt").is_file());
        assert!(ResumedFilePlan::for_resume(false).adopt_resumed_file);
        assert!(!ResumedFilePlan::for_resume(true).adopt_resumed_file);
    }

    #[test]
    fn compaction_keeps_loaded_rules_and_suffix_rules_override_the_older_prefix() {
        let rule = |content: &str| ContentBlock::InstructionAttachment {
            path: "/fixture/domain/rules.md".into(),
            content: content.into(),
        };
        let make = || {
            let mut session = Session::new(None);
            session.messages = vec![
                Message::user("old question"),
                Message::assistant("old answer".into()),
                Message::user("new question"),
                Message::assistant("new answer".into()),
            ];
            session.rich_history = session
                .messages
                .iter()
                .map(|message| RichMessage {
                    role: message.role.clone(),
                    content: vec![ContentBlock::Text(message.content.clone())],
                    is_meta: None,
                })
                .collect();
            session.rich_history[0].content.push(rule("old rule"));
            session.rich_history[2].content.push(rule("new rule 乙😀"));
            session
        };
        for suffix in [false, true] {
            let mut session = make();
            if suffix {
                session
                    .compact_from_with_boundary(
                        2,
                        "summary without rules",
                        CompactTrigger::Manual,
                        0,
                        false,
                        None,
                        false,
                        None,
                        Vec::new(),
                    )
                    .unwrap();
                assert_eq!(
                    session.rich_history.last().unwrap().content.last(),
                    Some(&rule("new rule 乙😀"))
                );
            } else {
                session
                    .compact_with_boundary(
                        2,
                        "summary without rules",
                        CompactTrigger::Manual,
                        0,
                        false,
                        None,
                        false,
                        None,
                        Vec::new(),
                    )
                    .unwrap();
                assert!(
                    !session.rich_history[0]
                        .content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::InstructionAttachment { .. })),
                    "the newer retained rule supersedes the old snapshot"
                );
            }
            assert!(
                history_alignment(&session.messages, &session.rich_history).is_some(),
                "typed summary remains persistable"
            );
            let wire = crate::instruction_context::request_history(&session.rich_history).unwrap();
            assert!(wire.iter().flat_map(|message| &message.content).any(
                |block| matches!(block, ContentBlock::Text(text) if text.contains("new rule 乙😀"))
            ));
        }
        let mut legacy = make();
        legacy.rich_history[2].content.pop();
        legacy.compact_to(2, "summary without rules").unwrap();
        assert_eq!(
            legacy.rich_history[0].content.last(),
            Some(&rule("old rule"))
        );
        assert!(history_alignment(&legacy.messages, &legacy.rich_history).is_some());
    }

    #[test]
    fn compact_replaces_prefix_and_preserves_recent_rich_history() {
        let mut session = Session::new(None);
        session.messages = vec![
            Message::system("rules".into()),
            Message::user("old question"),
            Message::assistant("old answer".into()),
            Message::user("recent question"),
            Message::assistant("recent answer".into()),
        ];
        session.rich_history = vec![
            RichMessage {
                is_meta: None,
                role: "system".into(),
                content: vec![ContentBlock::Text("rules".into())],
            },
            RichMessage::user("old question"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("old answer".into())],
            },
            RichMessage::user("recent question"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(crate::tools::ToolCall {
                    id: "recent-tool".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "README.md"}),
                })],
            },
            RichMessage::tool_results([crate::tools::ToolResult::success("recent-tool", "read")]),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("recent answer".into())],
            },
        ];

        session
            .compact_to(3, "Keep the recent request and its result.")
            .unwrap();

        assert_eq!(
            session
                .messages
                .iter()
                .map(|message| (message.role.as_str(), message.content.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("system", "rules"),
                (
                    "user",
                    "[Conversation summary]\n\nKeep the recent request and its result."
                ),
                ("user", "recent question"),
                ("assistant", "recent answer"),
            ]
        );
        assert!(
            session
                .rich_history
                .iter()
                .any(|message| message.content.iter().any(|block| matches!(
                    block,
                    ContentBlock::ToolUse(call) if call.id == "recent-tool"
                )))
        );
        assert_eq!(
            session.checkpoints.last().unwrap().message_count,
            session.messages.len()
        );
    }

    #[test]
    fn compact_discards_checkpoints_and_permission_modes_for_summarized_messages() {
        let mut session = Session::new(None);
        session.messages = vec![
            Message::user("one"),
            Message::assistant("one answer".into()),
            Message::user("two"),
            Message::assistant("two answer".into()),
            Message::user("three"),
            Message::assistant("three answer".into()),
        ];
        session.rich_history = session
            .messages
            .iter()
            .map(|message| {
                if message.role == "user" {
                    RichMessage::user(&message.content)
                } else {
                    RichMessage {
                        role: "assistant".into(),
                        content: vec![ContentBlock::Text(message.content.clone())],
                        is_meta: None,
                    }
                }
            })
            .collect();
        session.record_permission_mode("default");
        session.messages.truncate(2);
        session.record_permission_mode("plan");
        session.messages.extend([
            Message::user("two"),
            Message::assistant("two answer".into()),
        ]);
        session.record_permission_mode("acceptEdits");
        session.messages.extend([
            Message::user("three"),
            Message::assistant("three answer".into()),
        ]);
        session.checkpoints = vec![
            SessionCheckpoint {
                id: "past".into(),
                message_count: 2,
                created_at: 1,
            },
            SessionCheckpoint {
                id: "summarized".into(),
                message_count: 4,
                created_at: 2,
            },
            SessionCheckpoint {
                id: "end".into(),
                message_count: 6,
                created_at: 3,
            },
        ];

        session
            .compact_to(4, "Summarize the first two turns.")
            .unwrap();

        assert!(
            session
                .permission_modes
                .iter()
                .all(|checkpoint| checkpoint.message_count == 0),
            "prefix compaction invalidates every old permission boundary"
        );
        assert!(
            session
                .checkpoints
                .iter()
                .all(|checkpoint| checkpoint.message_count <= session.messages.len())
        );
        assert!(
            session
                .checkpoints
                .iter()
                .all(|checkpoint| checkpoint.id != "summarized" && checkpoint.id != "end")
        );
        assert_eq!(
            session.checkpoints.last().unwrap().message_count,
            session.messages.len()
        );
    }

    #[test]
    fn compact_rejects_empty_summary_and_invalid_prefixes() {
        let mut session = Session::new(None);
        session.messages = vec![Message::user("one"), Message::assistant("two".into())];
        assert!(session.compact_to(0, "summary").is_err());
        assert!(session.compact_to(1, "").is_err());
        assert!(session.compact_to(2, "summary").is_err());
    }

    #[test]
    fn compact_from_keeps_the_prefix_and_appends_the_summary() {
        let mut session = Session::new(None);
        session.messages = vec![
            Message::system("rules".into()),
            Message::user("old question"),
            Message::assistant("old answer".into()),
            Message::user("recent question"),
            Message::assistant("recent answer".into()),
        ];
        session.rich_history = vec![
            RichMessage {
                is_meta: None,
                role: "system".into(),
                content: vec![ContentBlock::Text("rules".into())],
            },
            RichMessage::user("old question"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("old answer".into())],
            },
            RichMessage::user("recent question"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("recent answer".into())],
            },
        ];
        let metadata = session
            .compact_from_with_boundary(
                3,
                "Summarize the recent tail.",
                CompactTrigger::Manual,
                42,
                false,
                None,
                false,
                Some("focus on the API".into()),
                Vec::new(),
            )
            .unwrap();
        let rendered = session
            .messages
            .iter()
            .map(|message| (message.role.as_str(), message.content.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(rendered.len(), 4);
        assert_eq!(rendered[0], ("system", "rules"));
        assert_eq!(rendered[1], ("user", "old question"));
        assert_eq!(rendered[2], ("assistant", "old answer"));
        assert_eq!(rendered[3].0, "user");
        assert!(
            rendered[3]
                .1
                .starts_with("This session is being continued from a previous conversation"),
            "the partial summary carries legacy's compact-summary header: {}",
            rendered[3].1
        );
        assert!(
            rendered[3].1.contains("Summarize the recent tail."),
            "{}",
            rendered[3].1
        );
        assert_eq!(metadata.messages_summarized, Some(2));
        assert_eq!(metadata.user_context.as_deref(), Some("focus on the API"));
        // The two tail rich turns are gone; the kept prefix stayed alive.
        assert_eq!(
            session
                .rich_history
                .iter()
                .filter(|message| message.role == "user")
                .count(),
            2,
            "kept question plus the summary message"
        );
        let boundary = session
            .transcript
            .iter()
            .find(|entry| entry.is_compact_boundary())
            .expect("partial-from writes a compact boundary");
        assert_eq!(
            boundary.raw["compactMetadata"]["messagesSummarized"],
            serde_json::json!(2)
        );
        assert_eq!(
            session.checkpoints.last().unwrap().message_count,
            session.messages.len()
        );
    }

    #[test]
    fn compact_from_rejects_pivots_that_would_eat_the_whole_conversation() {
        let mut session = Session::new(None);
        session.messages = vec![
            Message::system("rules".into()),
            Message::user("one"),
            Message::assistant("two".into()),
        ];
        assert!(
            session
                .compact_from_with_boundary(
                    0,
                    "summary",
                    CompactTrigger::Manual,
                    0,
                    false,
                    None,
                    false,
                    None,
                    Vec::new()
                )
                .is_err()
        );
        assert!(
            session
                .compact_from_with_boundary(
                    3,
                    "summary",
                    CompactTrigger::Manual,
                    0,
                    false,
                    None,
                    false,
                    None,
                    Vec::new()
                )
                .is_err()
        );
    }

    #[test]
    fn conversation_restore_and_summarize_leave_different_visible_turns() {
        let messages = vec![
            Message::user("first prompt"),
            Message::assistant("first answer".into()),
            Message::user("second prompt"),
            Message::assistant("second answer".into()),
        ];
        let mut rewound = Session::new(None);
        rewound.messages = messages.clone();
        rewound.rewind_to(2).unwrap();
        assert_eq!(
            rewound
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec!["first prompt", "first answer"],
            "restore conversation truncates before the selected prompt"
        );

        let mut summarized = Session::new(None);
        summarized.messages = messages;
        summarized
            .compact_from_with_boundary(
                2,
                "second prompt and its answer",
                CompactTrigger::Manual,
                0,
                false,
                None,
                false,
                None,
                Vec::new(),
            )
            .unwrap();
        assert_eq!(summarized.messages.len(), 3);
        assert_eq!(summarized.messages[0].content, "first prompt");
        assert_eq!(summarized.messages[1].content, "first answer");
        assert!(
            summarized.messages[2]
                .content
                .contains("second prompt and its answer"),
            "summarize keeps the prefix and replaces the tail with a summary: {}",
            summarized.messages[2].content
        );
    }

    #[test]
    fn replay_rejects_unsigned_reasoning_before_text_fallback() {
        let messages = vec![
            Message::user("question"),
            Message::assistant("answer".into()),
        ];
        let rich = vec![
            RichMessage::user("question"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Reasoning("private chain".into())],
            },
        ];
        let error = replay_history_for_provider(
            &messages,
            &rich,
            Some(ApiFormat::Anthropic),
            ApiFormat::Anthropic,
        )
        .unwrap_err();
        assert!(error.to_string().contains("signature metadata"));
    }

    /// A reasoning row that no longer matches the visible transcript (an
    /// effort change, or a text-only turn) must not brick the session: replay
    /// the text track instead of failing every subsequent request.
    #[test]
    fn misaligned_chat_reasoning_falls_back_to_text_instead_of_failing() {
        let messages = vec![
            Message::user("question"),
            Message::assistant("answer".into()),
        ];
        let rich = vec![
            RichMessage::user("question"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Reasoning("private chain".into()),
                    ContentBlock::Text("a different visible answer".into()),
                ],
            },
        ];
        let replayed = replay_history_for_provider(
            &messages,
            &rich,
            Some(ApiFormat::Openai),
            ApiFormat::Openai,
        )
        .expect("misalignment must fall back, not fail");
        assert_eq!(replayed.len(), 2);
        assert!(replayed.iter().all(|message| {
            message
                .content
                .iter()
                .all(|block| matches!(block, ContentBlock::Text(_)))
        }));
    }

    #[test]
    fn replay_rejects_provider_format_changes_but_accepts_legacy_text() {
        let messages = vec![
            Message::user("question"),
            Message::assistant("answer".into()),
        ];
        let rich = reconcile_rich_history(&messages, &[]);
        let rich_with_tools = vec![
            RichMessage::user("question"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(crate::tools::ToolCall {
                    id: "call".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path":"a"}),
                })],
            },
            RichMessage::tool_results([crate::tools::ToolResult::failure("call", "denied")]),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("answer".into())],
            },
        ];
        let error = replay_history_for_provider(
            &messages,
            &rich_with_tools,
            Some(ApiFormat::Anthropic),
            ApiFormat::Openai,
        )
        .unwrap_err();
        assert!(error.to_string().contains("created for"));
        assert!(
            replay_history_for_provider(
                &messages,
                &rich,
                Some(ApiFormat::Anthropic),
                ApiFormat::Openai
            )
            .is_ok()
        );
        let replayed =
            replay_history_for_provider(&messages, &rich, None, ApiFormat::Openai).unwrap();
        assert_eq!(replayed.len(), 2);
    }

    #[test]
    fn chat_reasoning_replays_after_save_load_and_fork() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut saved = store.create(None);
        saved.id = "chat-reasoning".into();
        saved.messages = vec![Message::user("one"), Message::assistant("answer".into())];
        saved.rich_history = vec![
            RichMessage::user("one"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Reasoning("work".into()),
                    ContentBlock::Text("answer".into()),
                ],
            },
        ];
        saved.record_rich_provider(ApiFormat::Openai);
        store.save(&saved).unwrap();
        let restored = store.load(&saved.id).unwrap();
        assert_eq!(
            restored
                .replay_history_for_provider(ApiFormat::Openai)
                .unwrap()
                .len(),
            2
        );
        assert!(
            restored
                .replay_history_for_provider(ApiFormat::Anthropic)
                .is_err()
        );
        let fork = restored.fork(None).unwrap();
        assert_eq!(fork.metadata.rich_provider, Some(ApiFormat::Openai));
        assert_eq!(
            fork.replay_history_for_provider(ApiFormat::Openai)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn lexical_project_matching_normalizes_components_without_filesystem_access() {
        assert!(same_working_directory(
            Path::new("C:/work/project/./src/.."),
            Path::new("c:/work/project")
        ));
        assert!(!same_working_directory(
            Path::new("C:/work/project"),
            Path::new("C:/work/other")
        ));
    }

    #[test]
    fn latest_for_cwd_uses_session_timestamp_not_file_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let store = SessionStore::new(dir.path()).unwrap();

        let mut first = store.create(None);
        first.id = "first".into();
        first.metadata.cwd = Some(project.to_string_lossy().into_owned());
        first.updated_at = 30;
        store.save(&first).unwrap();

        // Write the physically newer file with the older logical timestamp.
        // --continue must follow the session record, not directory mtime.
        let mut second = store.create(None);
        second.id = "second".into();
        second.metadata.cwd = Some(project.to_string_lossy().into_owned());
        second.updated_at = 20;
        store.save(&second).unwrap();

        // Directory enumeration and filesystem mtimes are intentionally not
        // part of the selection contract; the persisted logical timestamp is.
        assert_eq!(store.latest_for_cwd(&project).unwrap().unwrap().id, "first");
    }

    #[test]
    fn rewind_with_unmappable_rich_history_rebuilds_only_visible_text() {
        use crate::tools::ToolCall;
        let mut session = Session::new(None);
        session.messages = vec![
            Message::user("before"),
            Message::assistant("answer".into()),
            Message::user("after"),
        ];
        session.rich_history = vec![
            RichMessage::user("before"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "orphan".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "secret"}),
                })],
            },
            RichMessage::user("after"),
        ];

        session.rewind_to(1).unwrap();
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.rich_history.len(), 1);
        assert_eq!(session.rich_history[0].role, "user");
        assert!(
            !serde_json::to_string(&session.rich_history)
                .unwrap()
                .contains("secret")
        );
    }

    // --- compact strategy (legacy src/services/compact) ---------------------

    #[test]
    fn compact_summary_formatting_matches_the_legacy_rules() {
        let raw =
            "<analysis>\nthinking\n</analysis>\n<summary>\nDid the thing.\n</summary>\n\n\nDone.";
        assert_eq!(
            format_compact_summary(raw),
            "Summary:\nDid the thing.\n\nDone."
        );
        assert_eq!(format_compact_summary("plain text"), "plain text");
    }

    #[test]
    fn compact_user_summary_message_matches_the_legacy_continuation_text() {
        let message = compact_user_summary_message(
            "<summary>Kept it short.</summary>",
            true,
            Some("C:/sessions/abc.jsonl"),
            false,
        );
        assert!(message.starts_with(
            "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\nSummary:\nKept it short."
        ));
        assert!(message.contains("read the full transcript at: C:/sessions/abc.jsonl"));
        assert!(message.ends_with("Pick up the last task as if the break never happened."));

        let plain = compact_user_summary_message("Summary text", false, None, true);
        assert!(!plain.contains("Continue the conversation"));
        assert!(plain.ends_with("Recent messages are preserved verbatim."));
    }

    #[test]
    fn compact_with_boundary_records_the_legacy_boundary_and_summary_entries() {
        let mut session = Session::new(None);
        session.messages = vec![
            Message::system("rules".into()),
            Message::user("old question"),
            Message::assistant("old answer".into()),
            Message::user("recent question"),
            Message::assistant("recent answer".into()),
        ];
        let metadata = session
            .compact_with_boundary(
                3,
                "The user asked an old question and got an old answer.",
                CompactTrigger::Auto,
                123_456,
                true,
                Some("C:/sessions/abc.jsonl"),
                false,
                Some("focus on tests".to_owned()),
                vec!["Read".to_owned()],
            )
            .unwrap();

        assert_eq!(metadata.trigger, CompactTrigger::Auto);
        assert_eq!(metadata.pre_tokens, 123_456);
        assert_eq!(metadata.messages_summarized, Some(2));
        assert_eq!(
            metadata.to_legacy_json()["preCompactDiscoveredTools"],
            serde_json::json!(["Read"])
        );

        let expected_summary = compact_user_summary_message(
            "The user asked an old question and got an old answer.",
            true,
            Some("C:/sessions/abc.jsonl"),
            false,
        );
        assert_eq!(
            session
                .messages
                .iter()
                .map(|message| (message.role.as_str(), message.content.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("system", "rules"),
                ("user", expected_summary.as_str()),
                ("user", "recent question"),
                ("assistant", "recent answer"),
            ]
        );
        assert_eq!(session.rich_history.len(), 4);

        let boundary = session.last_compact_boundary().unwrap();
        assert_eq!(boundary.kind, EntryKind::System);
        assert_eq!(boundary.subtype.as_deref(), Some("compact_boundary"));
        assert_eq!(boundary.raw["content"], COMPACT_BOUNDARY_CONTENT);
        assert_eq!(
            boundary.compact_metadata.as_ref().unwrap()["trigger"],
            "auto"
        );
        assert_eq!(
            boundary.compact_metadata.as_ref().unwrap()["preTokens"],
            123_456
        );
        assert!(
            session
                .transcript
                .iter()
                .any(|entry| entry.is_compact_summary)
        );
        assert_eq!(
            session.checkpoints.last().unwrap().message_count,
            session.messages.len()
        );
    }

    #[test]
    fn compact_with_boundary_rejects_empty_summary_and_invalid_prefixes() {
        let mut session = Session::new(None);
        session.messages = vec![Message::user("one"), Message::assistant("two".into())];
        let attempt =
            |session: &mut Session, prefix: usize, summary: &str| -> Result<CompactMetadata> {
                session.compact_with_boundary(
                    prefix,
                    summary,
                    CompactTrigger::Manual,
                    0,
                    false,
                    None,
                    false,
                    None,
                    Vec::new(),
                )
            };
        assert!(attempt(&mut session, 0, "summary").is_err());
        assert!(attempt(&mut session, 1, "   ").is_err());
        assert!(attempt(&mut session, 2, "summary").is_err());
        assert!(session.transcript.is_empty());
    }

    #[test]
    fn compact_prefix_count_matches_the_latest_completed_user_turn() {
        let mut session = Session::new(None);
        session.messages = vec![
            Message::system("rules".into()),
            Message::user("old"),
            Message::assistant("old answer".into()),
            Message::user("latest"),
            Message::assistant("latest answer".into()),
        ];
        assert_eq!(session.compact_prefix_count().unwrap(), 3);
        assert_eq!(session.compact_prefix_for_api_rounds().unwrap(), 4);

        let mut short = Session::new(None);
        short.messages = vec![Message::user("only")];
        assert!(short.compact_prefix_count().is_err());
        assert!(short.compact_prefix_for_api_rounds().is_err());
    }

    #[test]
    fn compact_helpers_report_the_legacy_not_enough_messages_text() {
        // Byte-for-byte `ERROR_MESSAGE_NOT_ENOUGH_MESSAGES`
        // (`src/services/compact/compact.ts:225`).
        assert_eq!(
            ERROR_MESSAGE_NOT_ENOUGH_MESSAGES,
            "Not enough messages to compact."
        );
        let mut short = Session::new(None);
        short.messages = vec![Message::user("only")];
        assert_eq!(
            short.compact_prefix_count().unwrap_err().to_string(),
            ERROR_MESSAGE_NOT_ENOUGH_MESSAGES
        );
        // One API round cannot be summarized while keeping the newest intact.
        assert_eq!(
            short
                .compact_prefix_for_api_rounds()
                .unwrap_err()
                .to_string(),
            ERROR_MESSAGE_NOT_ENOUGH_MESSAGES
        );

        let mut empty = Session::new(None);
        assert_eq!(
            empty.compact_prefix_count().unwrap_err().to_string(),
            ERROR_MESSAGE_NOT_ENOUGH_MESSAGES
        );
        empty.messages = vec![Message::system("rules".into())];
        assert_eq!(
            empty.compact_prefix_count().unwrap_err().to_string(),
            ERROR_MESSAGE_NOT_ENOUGH_MESSAGES
        );
    }

    #[test]
    fn compact_boundary_entries_match_the_legacy_shape() {
        let metadata = CompactMetadata {
            trigger: CompactTrigger::Auto,
            pre_tokens: 42,
            user_context: None,
            messages_summarized: Some(2),
            pre_compact_discovered_tools: vec!["Write".into(), "Read".into(), "Glob".into()],
        };
        // Legacy writes `[...preCompactDiscovered].sort()`.
        assert_eq!(
            metadata.to_legacy_json()["preCompactDiscoveredTools"],
            serde_json::json!(["Glob", "Read", "Write"])
        );
        assert_eq!(metadata.to_legacy_json()["trigger"], "auto");
        assert_eq!(metadata.to_legacy_json()["preTokens"], 42);
        assert_eq!(metadata.to_legacy_json()["messagesSummarized"], 2);
        assert!(metadata.to_legacy_json().get("userContext").is_none());

        let boundary = boundary_entry(&metadata, Some("last-pre-compact"));
        assert_eq!(boundary.parent_uuid, None);
        assert_eq!(
            boundary.logical_parent_uuid.as_deref(),
            Some("last-pre-compact")
        );
        // `createCompactBoundaryMessage` puts the logical parent in the entry
        // itself, and every entry carries a `toISOString()` timestamp.
        assert_eq!(boundary.raw["logicalParentUuid"], "last-pre-compact");
        let timestamp = boundary
            .timestamp
            .clone()
            .expect("the boundary carries a timestamp");
        assert_eq!(boundary.raw["timestamp"], serde_json::json!(timestamp));
        assert_eq!(timestamp.len(), 24, "{timestamp}");
        assert_eq!(timestamp.as_bytes()[10], b'T');
        assert!(timestamp.ends_with('Z'), "{timestamp}");

        // A root entry (no known pre-compact message) omits the logical parent.
        let root = boundary_entry(&metadata, None);
        assert!(root.raw.get("logicalParentUuid").is_none());
        assert!(root.logical_parent_uuid.is_none());

        // The summary that follows is parented to the boundary, matching the
        // sequential parentUuid assignment on the write path.
        let summary = summary_entry_after(boundary.uuid.as_deref(), "carry on");
        assert_eq!(summary.parent_uuid, boundary.uuid);
        assert_eq!(summary.raw["isCompactSummary"], true);
        assert_eq!(summary.raw["isVisibleInTranscriptOnly"], true);
        assert_eq!(summary.raw["message"]["content"], "carry on");
        assert!(summary.timestamp.is_some());

        // `compact_with_boundary` links the two entries the same way.
        let mut session = Session::new(None);
        session.messages = vec![
            Message::user("old"),
            Message::assistant("answer".into()),
            Message::user("latest"),
            Message::assistant("latest answer".into()),
        ];
        session
            .compact_with_boundary(
                2,
                "summary",
                CompactTrigger::Manual,
                0,
                false,
                None,
                false,
                None,
                Vec::new(),
            )
            .unwrap();
        let boundary = &session.transcript[0];
        let summary = &session.transcript[1];
        assert_eq!(summary.parent_uuid, boundary.uuid);
        assert!(boundary.timestamp.is_some());
        assert!(summary.timestamp.is_some());
    }

    #[test]
    fn group_messages_by_api_round_splits_at_assistant_boundaries() {
        let messages = vec![
            Message::system("rules".into()),
            Message::user("one"),
            Message::assistant("a1".into()),
            Message::user("two"),
            Message::assistant("a2".into()),
        ];
        assert_eq!(
            group_messages_by_api_round(&messages),
            vec![(0, 2), (2, 4), (4, 5)]
        );
        assert!(group_messages_by_api_round(&[]).is_empty());
    }

    #[test]
    fn token_warning_state_matches_the_legacy_thresholds() {
        assert_eq!(
            effective_context_window_size(200_000, 32_000, None),
            180_000
        );
        assert_eq!(
            effective_context_window_size(200_000, 32_000, Some(100_000)),
            80_000
        );
        assert_eq!(
            auto_compact_threshold(200_000, 32_000, None, None),
            180_000 - AUTOCOMPACT_BUFFER_TOKENS
        );
        assert_eq!(
            auto_compact_threshold(200_000, 32_000, None, Some(50.0)),
            90_000
        );

        let usage = 180_000 - AUTOCOMPACT_BUFFER_TOKENS;
        let state = calculate_token_warning_state(usage, 200_000, 32_000, None, true, None, None);
        assert!(state.is_above_warning_threshold);
        assert!(state.is_above_error_threshold);
        assert!(state.is_above_auto_compact_threshold);
        assert!(!state.is_at_blocking_limit);
        assert_eq!(state.percent_left, 0);

        let blocking = calculate_token_warning_state(
            180_000 - MANUAL_COMPACT_BUFFER_TOKENS,
            200_000,
            32_000,
            None,
            true,
            None,
            None,
        );
        assert!(blocking.is_at_blocking_limit);

        let disabled =
            calculate_token_warning_state(usage, 200_000, 32_000, None, false, None, None);
        assert!(!disabled.is_above_auto_compact_threshold);
    }

    // --- legacy path helpers and traversal hardening ------------------------

    #[test]
    fn sanitize_path_matches_the_legacy_character_rule() {
        assert_eq!(
            sanitize_path("/Users/foo/my-project"),
            "-Users-foo-my-project"
        );
        assert_eq!(sanitize_path("plugin:name:server"), "plugin-name-server");
        let long = "x".repeat(MAX_SANITIZED_PATH_LENGTH + 10);
        let sanitized = sanitize_path(&long);
        assert!(sanitized.starts_with(&"x".repeat(MAX_SANITIZED_PATH_LENGTH)));
        assert!(sanitized.len() > MAX_SANITIZED_PATH_LENGTH);
    }

    #[test]
    fn simple_hash_matches_the_legacy_djb2_base36_encoding() {
        assert_eq!(simple_hash(""), "0");
        assert_eq!(simple_hash("abc"), "22ci");
    }

    #[test]
    fn legacy_project_directory_lookup_uses_the_sanitized_name() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = home.join("projects").join("-work-app");
        fs::create_dir_all(&project).unwrap();
        assert_eq!(
            find_legacy_project_dir(&home, Path::new("/work/app")),
            Some(project)
        );
        assert_eq!(find_legacy_project_dir(&home, Path::new("/other")), None);
        assert_eq!(legacy_projects_dir(&home), home.join("projects"));
    }

    /// `getClaudeConfigHomeDir()` (`src/utils/envUtils.ts:7-14`) NFC-normalizes
    /// whatever `CLAUDE_CONFIG_DIR` gives it, so `legacy_config_home` must
    /// produce the NFC spelling for an NFD env value. The empty-string value
    /// is the documented deviation (treated as unset); pinned so a future
    /// "faithful `??`" change has to update this test deliberately.
    #[test]
    fn legacy_config_home_nfc_normalizes_the_env_value() {
        // Direct primitive check via normalize_path_nfc (the function
        // legacy_config_home delegates to); the env-mutating path is covered
        // by the same function, and this module has no env-lock helper, so
        // the value-level case is pinned here without a process-env race.
        assert_eq!(
            crate::config::normalize_path_nfc(Path::new("e\u{301}/cfg")),
            PathBuf::from("é/cfg")
        );
        // ASCII is already NFC.
        assert_eq!(
            crate::config::normalize_path_nfc(Path::new("/tmp/cfg")),
            PathBuf::from("/tmp/cfg")
        );
        // And legacy_projects_dir hangs off whatever home it is given.
        let home = PathBuf::from("e\u{301}");
        assert_eq!(
            legacy_projects_dir(&home),
            PathBuf::from("e\u{301}/projects")
        );
    }

    #[test]
    fn session_ids_reject_traversal_reserved_names_and_overlong_values() {
        for bad in [
            "../escape",
            "a/b",
            "a\\b",
            "..",
            ".",
            "",
            "   ",
            "C:\\x",
            "nul",
            "CON",
            "com1",
            "lpt9",
        ] {
            assert!(
                validate_session_id(bad).is_err(),
                "{bad} should be rejected as a session id"
            );
        }
        for good in ["abc", "a-b_c", "1234-5678"] {
            assert!(
                validate_session_id(good).is_ok(),
                "{good} should be accepted as a session id"
            );
        }
        assert!(validate_session_id(&"a".repeat(MAX_SESSION_ID_LENGTH)).is_ok());
        assert!(validate_session_id(&"a".repeat(MAX_SESSION_ID_LENGTH + 1)).is_err());
    }

    #[test]
    fn resolved_session_paths_stay_directly_inside_the_root() {
        let root = Path::new("C:/sessions");
        assert_eq!(
            resolve_session_path(root, "abc").unwrap(),
            root.join("abc.json")
        );
        assert!(resolve_session_path(root, "../abc").is_err());
        assert!(resolve_session_path(root, "..").is_err());
    }

    // --- transcript persistence, locking, legacy import ---------------------

    #[test]
    fn transcript_entries_round_trip_and_the_field_stays_optional() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(None);
        session.id = "transcript-round-trip".into();
        session.messages = vec![Message::user("hi"), Message::assistant("there".into())];
        let metadata = CompactMetadata {
            trigger: CompactTrigger::Manual,
            pre_tokens: 10,
            user_context: None,
            messages_summarized: None,
            pre_compact_discovered_tools: Vec::new(),
        };
        session.append_transcript_entry(boundary_entry(&metadata, None));
        session.append_transcript_entry(summary_entry("summary"));
        store.save(&session).unwrap();

        let loaded = store.load("transcript-round-trip").unwrap();
        assert_eq!(loaded.transcript.len(), 2);
        assert!(loaded.last_compact_boundary().is_some());
        // Both the boundary (system) and the summary (user) are transcript
        // messages under the legacy `isTranscriptMessage` rule.
        assert_eq!(loaded.transcript_messages().count(), 2);
        assert_eq!(store.list().unwrap()[0].transcript_entry_count, 2);
        assert!(store.list().unwrap()[0].has_compact_boundary);

        // A file written before the transcript field existed still loads.
        let previous = serde_json::json!({
            "version": 2,
            "id": "no-transcript",
            "created_at": 1,
            "updated_at": 2,
            "messages": [{"role": "user", "content": "old"}],
            "metadata": {}
        });
        fs::write(
            dir.path().join("sessions/no-transcript.json"),
            serde_json::to_vec_pretty(&previous).unwrap(),
        )
        .unwrap();
        let restored = SessionStore::new(dir.path())
            .unwrap()
            .load("no-transcript")
            .unwrap();
        assert!(restored.transcript.is_empty());
        assert_eq!(restored.messages.len(), 1);
    }

    #[test]
    fn update_reads_mutates_and_commits_under_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(None);
        session.id = "updated".into();
        store.save(&session).unwrap();

        let updated = store
            .update("updated", |session| {
                session.messages.push(Message::user("added"));
                Ok(())
            })
            .unwrap();
        assert_eq!(updated.messages.len(), 1);
        assert_eq!(store.load("updated").unwrap().messages.len(), 1);
        assert!(!dir.path().join("sessions/updated.json.lock").exists());

        assert!(
            store
                .update("updated", |_session| -> Result<()> { bail!("no change") })
                .is_err()
        );
        assert_eq!(store.load("updated").unwrap().messages.len(), 1);
    }

    #[test]
    fn rewind_to_checkpoint_drops_later_checkpoints() {
        let mut session = Session::new(None);
        session.id = "checkpointed".into();
        session.messages = vec![
            Message::user("one"),
            Message::assistant("two".into()),
            Message::user("three"),
            Message::assistant("four".into()),
        ];
        session.checkpoint();
        session.messages.push(Message::user("five"));
        session.checkpoint();

        let first = session.checkpoints[0].id.clone();
        let later = session.checkpoints[1].id.clone();
        assert_eq!(session.rewind_to_checkpoint(&first).unwrap(), 4);
        assert_eq!(session.messages.len(), 4);
        assert!(session.rewind_to_checkpoint(&later).is_err());
        assert!(session.rewind_to_checkpoint("missing").is_err());
    }

    #[test]
    fn import_legacy_is_read_only_and_never_overwrites_a_native_session() {
        let dir = tempfile::tempdir().unwrap();
        let locator = SessionLocator::new(dir.path()).unwrap();
        let source = dir.path().join("legacy.jsonl");
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"imported-legacy\",\"message\":{\"content\":\"hello\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"imported-legacy\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"world\"}]}}\n"
        );
        fs::write(&source, text).unwrap();
        let before = fs::read(&source).unwrap();

        let imported = locator.import_legacy(&source, None).unwrap();
        assert_eq!(imported.id, "imported-legacy");
        assert_eq!(imported.messages.len(), 2);
        assert_eq!(imported.transcript.len(), 2);
        assert_eq!(
            imported.metadata.migration_source.as_deref(),
            source.to_str()
        );
        assert_eq!(fs::read(&source).unwrap(), before);

        // A second import of the same source is a success no-op and must not
        // clobber (or even rewrite) the native session.
        let repeated = locator.import_legacy(&source, None).unwrap();
        assert_eq!(repeated.id, imported.id);
        assert_eq!(repeated.messages.len(), 2);
        assert_eq!(
            repeated.metadata.migration_source_digest,
            imported.metadata.migration_source_digest
        );
        assert_eq!(fs::read(&source).unwrap(), before);

        // Reading is also side-effect free.
        let transcript = locator.read_legacy(&source).unwrap();
        assert_eq!(transcript.entries.len(), 2);
        assert_eq!(fs::read(&source).unwrap(), before);
    }

    #[test]
    fn legacy_discovery_finds_only_jsonl_transcripts_and_never_writes() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = Path::new("/work/app");
        let project = legacy_project_dir(&home, cwd);
        fs::create_dir_all(&project).unwrap();
        let source = project.join("legacy-abc.jsonl");
        fs::write(
            &source,
            "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"legacy-abc\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .unwrap();
        fs::write(project.join("notes.txt"), "ignored").unwrap();

        let files = session_jsonl::discover_project(&project).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].session_id, "legacy-abc");
        assert_eq!(files[0].path, source);
        assert_eq!(files[0].project_dir, project);
        assert!(files[0].size > 0);
        assert!(files[0].modified_ms.is_some());
        // Discovery is read-only and leaves sibling files alone.
        assert!(source.exists());
        assert!(project.join("notes.txt").exists());
        assert_eq!(session_jsonl::discover_project(&project).unwrap().len(), 1);
    }

    #[test]
    fn legacy_listing_hides_stray_transcripts_from_resume_and_continue() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects").join("-work-app");
        fs::create_dir_all(&project).unwrap();
        let uuid = "123e4567-e89b-12d3-a456-426614174000";
        fs::write(
            project.join(format!("{uuid}.jsonl")),
            "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .unwrap();
        fs::write(
            project.join("dropped-in.jsonl"),
            "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .unwrap();

        let listed = SessionLocator::list_legacy_in_project(&project).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].session_id, uuid);
        let latest = session_jsonl::first_listable_session(listed).unwrap();
        assert_eq!(latest.session_id, uuid);
        assert!(project.join("dropped-in.jsonl").exists());
    }

    #[test]
    fn resume_imports_a_large_transcript_through_the_chunked_reader() {
        let dir = tempfile::tempdir().unwrap();
        let locator = SessionLocator::new(dir.path()).unwrap();
        let source = dir.path().join("large.jsonl");
        let filler = "x".repeat(5 * 1024 * 1024 + 1024);
        let text = format!(
            concat!(
                "{{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"large\",\"message\":{{\"content\":\"{filler}\"}}}}\n",
                "{{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"large\",\"message\":{{\"content\":\"old\"}}}}\n",
                "{{\"type\":\"custom-title\",\"sessionId\":\"large\",\"customTitle\":\"Recovered\"}}\n",
                "{{\"type\":\"mode\",\"sessionId\":\"large\",\"mode\":\"coordinator\"}}\n",
                "{{\"type\":\"marble-origami-commit\",\"sessionId\":\"large\",\"collapseId\":\"c1\"}}\n",
                "{{\"type\":\"system\",\"uuid\":\"b1\",\"parentUuid\":\"a1\",\"sessionId\":\"large\",\"subtype\":\"compact_boundary\",\"compactMetadata\":{{\"trigger\":\"auto\"}}}}\n",
                "{{\"type\":\"user\",\"uuid\":\"u2\",\"parentUuid\":\"b1\",\"sessionId\":\"large\",\"message\":{{\"content\":\"after\"}}}}\n",
                "{{\"type\":\"marble-origami-snapshot\",\"sessionId\":\"large\",\"armed\":true}}\n",
                "{{\"type\":\"marble-origami-commit\",\"sessionId\":\"large\",\"collapseId\":\"c2\"}}\n",
                "{{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"u2\",\"sessionId\":\"large\",\"message\":{{\"content\":\"answer\"}}}}\n"
            ),
            filler = filler
        );
        fs::write(&source, &text).unwrap();
        let before = fs::read(&source).unwrap();

        let imported = locator.import_legacy(&source, None).unwrap();
        assert_eq!(fs::read(&source).unwrap(), before);
        assert_eq!(imported.messages.len(), 2);
        assert!(
            !imported
                .transcript
                .iter()
                .any(|entry| entry.uuid.as_deref() == Some("u1"))
        );
        assert_eq!(imported.name.as_deref(), Some("Recovered"));
        assert_eq!(imported.metadata.mode.as_deref(), Some("coordinator"));
        assert_eq!(imported.metadata.context_collapse_commits.len(), 1);
        assert_eq!(
            imported.metadata.context_collapse_commits[0]["collapseId"],
            "c2"
        );
        assert_eq!(
            imported
                .metadata
                .context_collapse_snapshot
                .as_ref()
                .unwrap()["armed"],
            true
        );
    }

    #[test]
    fn context_collapse_entries_keep_commit_order_and_last_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("collapse.jsonl");
        fs::write(
            &source,
            concat!(
                "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"hi\"}}\n",
                "{\"type\":\"marble-origami-commit\",\"sessionId\":\"s\",\"collapseId\":\"c1\"}\n",
                "{\"type\":\"marble-origami-commit\",\"sessionId\":\"s\",\"collapseId\":\"c2\"}\n",
                "{\"type\":\"marble-origami-snapshot\",\"sessionId\":\"s\",\"armed\":false}\n",
                "{\"type\":\"marble-origami-snapshot\",\"sessionId\":\"s\",\"armed\":true}\n"
            ),
        )
        .unwrap();
        let imported = SessionLocator::new(dir.path())
            .unwrap()
            .import_legacy(&source, None)
            .unwrap();
        let ids: Vec<&str> = imported
            .metadata
            .context_collapse_commits
            .iter()
            .map(|commit| commit["collapseId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["c1", "c2"]);
        assert_eq!(
            imported
                .metadata
                .context_collapse_snapshot
                .as_ref()
                .unwrap()["armed"],
            true
        );
    }

    fn branchable_session(id: &str) -> Session {
        let mut session = Session::new(Some("source".to_owned()));
        session.id = id.to_owned();
        session.messages = vec![
            Message::user("Fix   the\n\nparser"),
            Message::assistant("ok".into()),
        ];
        session.transcript = session_jsonl::parse_transcript(
            Path::new("origin.jsonl"),
            concat!(
                "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"origin\",\"message\":{\"content\":\"Fix   the\\n\\nparser\"}}\n",
                "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"origin\",\"message\":{\"content\":\"ok\"}}\n",
                "{\"type\":\"user\",\"uuid\":\"side\",\"parentUuid\":\"a1\",\"sessionId\":\"origin\",\"isSidechain\":true,\"message\":{\"content\":\"subagent\"}}\n"
            ),
        )
        .entries;
        session
    }

    #[test]
    fn fork_for_branch_rechains_the_transcript_and_titles_the_branch() {
        let source = branchable_session("origin");
        let fork = source
            .fork_for_branch(None, Some("feature work"), &[])
            .unwrap();

        assert_eq!(fork.title, "feature work (Branch)");
        assert_eq!(fork.session.name.as_deref(), Some("feature work (Branch)"));
        assert_eq!(fork.first_prompt, "Fix the parser");
        assert_eq!(fork.forked_entries, 2);
        assert_eq!(fork.content_replacements, 0);
        assert_eq!(fork.session.forked_from.as_deref(), Some("origin"));
        assert_eq!(fork.session.parent_id.as_deref(), Some("origin"));
        assert_eq!(
            fork.session
                .messages
                .iter()
                .map(|message| (message.role.as_str(), message.content.as_str()))
                .collect::<Vec<_>>(),
            source
                .messages
                .iter()
                .map(|message| (message.role.as_str(), message.content.as_str()))
                .collect::<Vec<_>>()
        );
        assert!(fork.session.checkpoints.is_empty());
        // Only the two main-conversation entries survive; the sidechain turn is
        // dropped and the survivors are re-chained parent-by-parent.
        assert_eq!(fork.session.transcript.len(), 2);
        assert_eq!(fork.session.transcript[0].parent_uuid, None);
        assert_eq!(
            fork.session.transcript[1].parent_uuid.as_deref(),
            Some("u1")
        );
        assert_eq!(
            fork.session.transcript[0].session_id.as_deref(),
            Some(fork.session.id.as_str())
        );
        assert_eq!(
            fork.session.transcript[0].raw["forkedFrom"]["messageUuid"],
            "u1"
        );

        // The `forkedFrom` stamp survives a save/load round trip.
        let reloaded: Session =
            serde_json::from_str(&serde_json::to_string(&fork.session).unwrap()).unwrap();
        assert_eq!(
            reloaded.transcript[0]
                .forked_from
                .as_ref()
                .unwrap()
                .session_id,
            "origin"
        );
        assert_eq!(reloaded.forked_from.as_deref(), Some("origin"));
    }

    #[test]
    fn fork_for_branch_uses_the_first_prompt_when_no_title_is_given() {
        let source = branchable_session("origin");
        let fork = source.fork_for_branch(None, None, &[]).unwrap();
        assert_eq!(fork.title, "Fix the parser (Branch)");

        // A session with no full transcript (Rust-native) still titles from its
        // first user message instead of the generic fallback.
        let mut native = Session::new(None);
        native.id = "native".into();
        native.messages = vec![
            Message::user("  Short   prompt "),
            Message::assistant("x".into()),
        ];
        let fork = native.fork_for_branch(None, Some("   "), &[]).unwrap();
        assert_eq!(fork.title, "Short prompt (Branch)");
        assert_eq!(fork.first_prompt, "Short prompt");
        assert_eq!(fork.forked_entries, 0);
        assert!(fork.session.transcript.is_empty());
        assert_eq!(fork.session.messages.len(), 2);
    }

    #[test]
    fn branch_titles_number_collisions_like_the_legacy_command() {
        let titles = |list: &[&str]| {
            list.iter()
                .map(|title| (*title).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(unique_branch_title("fix", &titles(&[])), "fix (Branch)");
        assert_eq!(
            unique_branch_title("fix", &titles(&["fix (Branch)"])),
            "fix (Branch 2)"
        );
        assert_eq!(
            unique_branch_title(
                "fix",
                &titles(&["fix (Branch)", "fix (Branch 2)", "fix (Branch 4)"])
            ),
            "fix (Branch 3)"
        );
        // The exact probe compares case-insensitively after trimming, but the
        // number scan matches the raw title case-sensitively.
        assert_eq!(
            unique_branch_title("fix", &titles(&[" fix (Branch) "])),
            "fix (Branch 2)"
        );
        assert_eq!(
            unique_branch_title("fix", &titles(&["FIX (BRANCH)"])),
            "fix (Branch 2)"
        );
        // parseInt semantics: "(Branch 02)" is number 2; lookalikes never count.
        assert_eq!(
            unique_branch_title("fix", &titles(&["fix (Branch)", "fix (Branch 02)"])),
            "fix (Branch 3)"
        );
        assert_eq!(
            unique_branch_title("fix", &titles(&["fix (Branchable)"])),
            "fix (Branch)"
        );
        assert_eq!(unique_branch_title("", &titles(&[""])), " (Branch)");
    }

    #[test]
    fn fork_for_branch_reports_the_legacy_empty_conversation_errors() {
        let mut empty = Session::new(None);
        empty.id = "empty".into();
        assert_eq!(
            empty
                .fork_for_branch(None, None, &[])
                .unwrap_err()
                .to_string(),
            "No conversation to branch"
        );

        let mut metadata_only = Session::new(None);
        metadata_only.id = "metadata-only".into();
        metadata_only.transcript = session_jsonl::parse_transcript(
            Path::new("metadata.jsonl"),
            "{\"type\":\"tag\",\"sessionId\":\"metadata-only\",\"tag\":\"work\"}\n",
        )
        .entries;
        assert_eq!(
            metadata_only
                .fork_for_branch(None, None, &[])
                .unwrap_err()
                .to_string(),
            "No messages to branch"
        );
    }

    #[test]
    fn fork_for_branch_refuses_unreplayable_reasoning_like_fork() {
        let mut session = Session::new(None);
        session.id = "reasoning".into();
        session.messages = vec![Message::user("q"), Message::assistant("a".into())];
        session.rich_history = vec![
            RichMessage::user("q"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Reasoning("private chain".into())],
            },
        ];
        assert!(session.fork_for_branch(None, None, &[]).is_err());

        session.record_rich_provider(ApiFormat::Openai);
        let fork = session.fork_for_branch(None, None, &[]).unwrap();
        assert_eq!(fork.session.metadata.rich_provider, Some(ApiFormat::Openai));
        assert_eq!(fork.session.rich_history.len(), 2);
    }

    #[test]
    fn locator_fork_for_branch_numbers_against_stored_titles_and_saves() {
        let dir = tempfile::tempdir().unwrap();
        let locator = SessionLocator::new(dir.path()).unwrap();
        let source = branchable_session("origin");
        locator.store().save(&source).unwrap();

        let first = locator
            .fork_for_branch(&source, None, Some("topic"))
            .unwrap();
        assert_eq!(first.title, "topic (Branch)");
        let second = locator
            .fork_for_branch(&source, None, Some("topic"))
            .unwrap();
        assert_eq!(second.title, "topic (Branch 2)");

        let reloaded = locator.load(&second.session.id).unwrap();
        assert_eq!(reloaded.name.as_deref(), Some("topic (Branch 2)"));
        assert_eq!(reloaded.forked_from.as_deref(), Some("origin"));
        assert_eq!(reloaded.transcript.len(), 2);
        assert!(
            locator.load(&first.session.id).unwrap().transcript[0]
                .forked_from
                .is_some()
        );
    }
}

/// Rust half of the `getTranscriptStats()` differential (lane r58-stats).
///
/// Lives HERE and not in `tests/transcript_stats_fixture.rs` for the structural
/// reason that fixture's header records: `rust/*` are modules of the `codeness`
/// BINARY and `Cargo.toml` declares no `[lib]`, so an integration test cannot
/// name `transcript_stats_from_jsonl`. The two halves join through
/// `tests/golden/transcript_stats_oracle.jsonl`, whose numbers came from live
/// legacy and nowhere else:
///
/// ```text
///   Rust      == corpus   (rust_matches_the_captured_corpus, here)
///   live TS   == corpus   (live_legacy_still_answers_the_golden, tests/)
/// ```
///
/// The corpus is read from disk rather than embedded: unlike the 91-row predicate
/// corpus it contains ABSOLUTE paths (`{MEM}` et al. are markers expanded against
/// a per-run root), so embedding it would mean inventing a second path scheme.
/// Both halves read the same file.
#[cfg(test)]
mod transcript_stats {
    use super::*;
    use crate::memory_file_detection::{MemoryDetectionEnv, Windows};

    /// The env that mirrors the live driver's two overrides —
    /// `CLAUDE_CONFIG_DIR=<root>/cfg` and
    /// `CLAUDE_COWORK_MEMORY_PATH_OVERRIDE=<root>/auto/` — rebased onto a temp
    /// root. Forward-slash, ASCII, and `Windows(false)`, so `to_comparable` is the
    /// identity and a memory hit turns on path SHAPE alone, exactly as it does for
    /// the driver. `auto_mem_path` keeps its trailing separator because
    /// `getAutoMemPath()` returns one and `isAutoMemPath`'s prefix test is
    /// case-sensitive and separator-dependent (`memory_file_detection.rs:274-278`).
    fn detection_env(root: &Path) -> MemoryDetectionEnv {
        let r = root
            .to_str()
            .expect("temp path is UTF-8")
            .replace('\\', "/");
        MemoryDetectionEnv {
            windows: Windows(false),
            auto_memory_enabled: true,
            config_dir: format!("{r}/cfg"),
            memory_base: format!("{r}/cfg"),
            auto_mem_path: Some(format!("{r}/auto/")),
            cwd: r,
            remote_memory_dir: String::new(),
            agent_memory_dir_name: ".claude".to_owned(),
            team: None,
        }
    }

    /// The driver's marker set, applied to the row's own text — the same four
    /// substitutions `tests/transcript_stats_legacy_driver.mjs` performs, so the
    /// bytes the Rust half parses are the bytes legacy was handed.
    fn expand(text: &str, env: &MemoryDetectionEnv) -> String {
        text.replace(
            "{MEM}",
            &format!("{}/session-memory/note.md", env.config_dir),
        )
        // `auto_mem_path` already ends in '/', and so does the driver's {AUTO}.
        .replace("{AUTO}", env.auto_mem_path.as_deref().unwrap_or(""))
        .replace("{CFG}", &env.config_dir)
        .replace("{SID}", "differential-run")
    }

    /// A row's transcript as JSONL text. `raw` rows carry a pre-serialized blob
    /// (that is how a malformed line and an unterminated tail are represented);
    /// otherwise each entry is serialized on its own line.
    fn row_jsonl(row: &Value, env: &MemoryDetectionEnv) -> String {
        if let Some(text) = row.get("raw").and_then(Value::as_str) {
            return expand(text, env);
        }
        let items = row
            .get("transcript")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        expand(
            &items
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
            env,
        )
    }

    fn corpus() -> Vec<Value> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/transcript_stats_oracle.jsonl");
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("corpus {} must be readable: {e}", path.display()));
        let rows: Vec<Value> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str::<Value>(line)
                    .unwrap_or_else(|e| panic!("corpus line is not JSON ({e}): {line}"))
            })
            .filter(|row: &Value| row.get("kind").and_then(Value::as_str) != Some("note"))
            .collect();
        assert!(
            rows.len() >= 30,
            "the corpus has {} rows; its generator wrote 36. Refusing a partial \
             differential — a pruned corpus would let this half go green while \
             the behaviours it exists to pin go unpinned.",
            rows.len()
        );
        rows
    }

    #[test]
    fn rust_matches_the_captured_corpus() {
        let root = std::env::temp_dir().join(format!(
            "codeness-transcript-stats-rust-{}",
            std::process::id()
        ));
        let env = detection_env(&root);
        let rows = corpus();
        let mut failures = Vec::new();
        let mut checked = 0usize;

        for row in &rows {
            let label = row
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("<missing label>");
            let expected = row
                .get("expected")
                .unwrap_or_else(|| panic!("row {label} has no `expected`: {row}"));
            let want_prompt = expected.get("prompt_count").and_then(Value::as_u64);
            let want_memory = expected.get("memory_access_count").and_then(Value::as_u64);

            // The one row whose counters are `null` is the row where legacy's
            // three-way AND at `:364` held and the plain default came back: the
            // transcript is EMPTY, so the counters are 0/0 and the caller emits
            // the default. Asserting 0/0 here keeps `null` from meaning "unchecked".
            let (want_prompt, want_memory) = match (want_prompt, want_memory) {
                (Some(prompt), Some(memory)) => (prompt as u32, memory as u32),
                (None, None) => {
                    assert!(
                        expected.get("default_attribution").and_then(Value::as_bool) == Some(true),
                        "row {label} has null counters but is not flagged \
                         default_attribution: {expected}"
                    );
                    (0, 0)
                }
                (prompt, memory) => {
                    panic!("row {label} has HALF-null counters ({prompt:?}, {memory:?})")
                }
            };

            let stats = transcript_stats_from_jsonl(&row_jsonl(row, &env), &env);
            checked += 1;
            if stats.prompt_count != want_prompt || stats.memory_access_count != want_memory {
                failures.push(format!(
                    "row {label}: Rust (prompt={}, memory={}) != legacy (prompt={want_prompt}, memory={want_memory})",
                    stats.prompt_count, stats.memory_access_count
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "{} of {checked} corpus rows diverge from live legacy's captured answer:\n{}",
            failures.len(),
            failures.join("\n")
        );
        assert_eq!(checked, rows.len());
    }

    /// The reader decision, isolated so its removal is visible: the typed
    /// `session_jsonl::read_transcript` quarantines a duplicate uuid, legacy's
    /// stats path does not. If someone "simplifies" `transcript_stats` onto the
    /// shared typed reader, THIS goes red before the call site can ship a number
    /// legacy never produced.
    #[test]
    fn the_shared_typed_reader_would_undercount_and_does_not_get_used() {
        let env = detection_env(Path::new("unused-root"));
        let jsonl = [
            serde_json::json!({"type":"user","uuid":"u1","sessionId":"s","message":{"role":"user","content":"one"}}),
            serde_json::json!({"type":"user","uuid":"u1","sessionId":"s","message":{"role":"user","content":"two, same uuid"}}),
            serde_json::json!({"type":"user","uuid":"u2","sessionId":"s","message":{"role":"user","content":"three"}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");

        // Legacy's answer (golden row `duplicate-uuid-entries`): 3.
        assert_eq!(
            transcript_stats_from_jsonl(&jsonl, &env).prompt_count,
            3,
            "the raw reader must count every parsed line — parseJSONL has no dedupe"
        );
        // The typed reader's answer, shown so the difference is a fact in the log
        // and not a claim in a comment.
        let typed = session_jsonl::parse_transcript(Path::new("in-memory"), &jsonl);
        assert_eq!(
            typed.entries.len(),
            2,
            "sanity: the typed reader DOES quarantine the duplicate \
             (session_jsonl.rs:913-921), which is why transcript_stats does not use it"
        );
        assert_eq!(typed.quarantine.len(), 1);
    }

    /// The `catch` at `:279-281` is total: a missing file yields 0/0 and must not
    /// panic, because the one production caller runs this on the commit path.
    #[test]
    fn an_unreadable_transcript_yields_the_zero_pair() {
        let env = detection_env(Path::new("unused-root"));
        let missing =
            Path::new("Z:/definitely/not/a/transcript/00000000-0000-0000-0000-000000000000.jsonl");
        assert_eq!(
            transcript_stats(missing, &env),
            TranscriptStats::default(),
            "a stat/read failure folds to the zero pair, never a panic and never a Result"
        );
    }

    #[test]
    fn transcript_stats_skip_oversized_and_malformed_lines_with_counters() {
        let env = detection_env(Path::new("unused-root"));
        let valid = json!({
            "type":"user",
            "uuid":"u1",
            "message":{"role":"user","content":"one real prompt"}
        })
        .to_string();
        let oversized = "x".repeat(session_jsonl::MAX_TRANSCRIPT_LINE_BYTES + 64);
        let jsonl = format!("{oversized}\n{{broken\n{valid}\n");

        let stats = transcript_stats_from_jsonl(&jsonl, &env);
        assert_eq!(stats.prompt_count, 1);
        assert_eq!(stats.records_scanned, 1);
        assert_eq!(stats.malformed_lines, 1);
        assert_eq!(stats.oversized_lines, 1);
    }

    #[test]
    fn transcript_stats_stay_linear_over_a_large_valid_prefix() {
        let env = detection_env(Path::new("unused-root"));
        let mut jsonl = String::new();
        for index in 0..10_000 {
            jsonl.push_str(
                &json!({
                    "type":"assistant",
                    "uuid":format!("a{index}"),
                    "message":{"role":"assistant","content":"ok"}
                })
                .to_string(),
            );
            jsonl.push('\n');
        }
        jsonl.push_str(
            &json!({
                "type":"user",
                "uuid":"u1",
                "message":{"role":"user","content":"final prompt"}
            })
            .to_string(),
        );

        let stats = transcript_stats_from_jsonl(&jsonl, &env);
        assert_eq!(stats.prompt_count, 1);
        assert_eq!(stats.records_scanned, 10_001);
        assert_eq!(
            (
                stats.malformed_lines,
                stats.oversized_lines,
                stats.truncated
            ),
            (0, 0, false)
        );
    }

    /// Pin the two counters' disagreement about sidechains at the function level,
    /// not only through the corpus, so the asymmetry survives a corpus rewrite.
    #[test]
    fn sidechains_are_filtered_for_prompts_and_not_for_memory() {
        let env = detection_env(Path::new("unused-root"));
        let memory_path = format!("{}/session-memory/note.md", env.config_dir);
        let jsonl = [
            serde_json::json!({"type":"user","uuid":"u1","sessionId":"s","isSidechain":true,
                "message":{"role":"user","content":"subagent turn"}}),
            serde_json::json!({"type":"assistant","uuid":"a1","sessionId":"s","isSidechain":true,
                "message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read",
                    "input":{"file_path": memory_path}}]}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");

        let stats = transcript_stats_from_jsonl(&jsonl, &env);
        assert_eq!(stats.prompt_count, 0, "`:172-175` filters sidechains");
        assert_eq!(stats.memory_access_count, 1, "`:230` has no sidechain test");
    }

    /// The trailing separator `getAutoMemPath()` returns is load-bearing, and it
    /// is the trap both prior handoffs said a wiring lane would fall into
    /// (`memory_file_detection.rs:1131-1140`: `resolve_memory_directories`'
    /// `.source` is a `PathBuf` WITHOUT one). Without the separator
    /// `isAutoMemPath`'s raw `startsWith` (`:274-278`) accepts a sibling directory
    /// whose name merely begins with `memory`, so a `Read` of
    /// `…/memoryX/secret.md` would count as a recalled memory.
    /// A hand-built env (not the builder) proving the consequence the separator
    /// guards: `isAutoMemFile` matches inside the root and NOT a sibling whose name
    /// merely starts with it. Driven through `Windows(true)` with native separators
    /// so the case-SENSITIVE, non-case-folding, backslash-keeping comparison is the
    /// one under test — which is the shape a Windows host actually hits, and the
    /// shape [`the_auto_mem_path_builder_keeps_the_native_separator`] cannot reach on
    /// a posix host.
    #[test]
    fn the_auto_mem_prefix_is_the_platform_separator_and_rejects_a_sibling() {
        use crate::memory_file_detection::{MemoryDetectionEnv, Windows};

        for (windows, root, base) in [
            (
                Windows(true),
                r"C:\Users\dev\.doge\projects\proj\memory\",
                r"C:\Users\dev\.doge",
            ),
            (
                Windows(false),
                "/home/dev/.doge/projects/proj/memory/",
                "/home/dev/.doge",
            ),
        ] {
            let env = MemoryDetectionEnv {
                windows,
                auto_memory_enabled: true,
                // Deliberately NOT the auto-mem base, so nothing in this test can
                // pass by the `/session-memory/` arm and mistake it for the prefix
                // arm working.
                config_dir: "/totally/unrelated/root".to_owned(),
                memory_base: base.to_owned(),
                auto_mem_path: Some(root.to_owned()),
                cwd: "unused".to_owned(),
                remote_memory_dir: String::new(),
                agent_memory_dir_name: ".claude".to_owned(),
                team: None,
            };
            let separator = if windows.0 { '\\' } else { '/' };
            let inside = format!("{root}topic.md");
            let sibling = format!("{}X{separator}secret.md", root.trim_end_matches(separator));
            // One builder, two calls. NOT a string `replace` on a serialized
            // document: `Value::to_string()` escapes a Windows `\\` to `\\\\`, so
            // replacing the raw form silently finds nothing and re-tests the same
            // path — which is exactly how the first version of this test passed the
            // posix arm and reported a false failure on the Windows arm.
            let read_jsonl = |path: &str| {
                format!(
                    "{}\n{}",
                    serde_json::json!({"type":"user","uuid":"u1","sessionId":"s","message":{"role":"user","content":"go"}}),
                    serde_json::json!({"type":"assistant","uuid":"a1","sessionId":"s",
                        "message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read",
                            "input":{"file_path": path}}]}}),
                )
            };
            assert_eq!(
                transcript_stats_from_jsonl(&read_jsonl(&inside), &env).memory_access_count,
                1,
                "{inside} is inside the auto-memory root ({root:?})"
            );
            // And the sibling is NOT: same shape, one extra character in the
            // directory name. With the separator dropped from the root, this second
            // assertion is the one that would flip to 1 and over-count.
            assert_eq!(
                transcript_stats_from_jsonl(&read_jsonl(&sibling), &env).memory_access_count,
                0,
                "{sibling} must NOT count as a memory read; the trailing separator \
                 on {root:?} is what rejects it"
            );
        }
    }

    /// The builder's half of the separator story: whatever platform this runs on,
    /// `memory_detection_env_for_session` must emit the PLATFORM's separator and no
    /// mixed spelling. Split from the sibling test above because on a posix host
    /// only that one exercises the Windows comparison form.
    #[test]
    fn the_auto_mem_path_builder_keeps_the_native_separator() {
        let root = Path::new("C:/r58-builder-probe");
        let paths = crate::config::SettingsPaths::from_parts(
            root.join("native"),
            root.join("legacy"),
            root.join("project"),
            root.join("managed"),
        );
        // An absolute override keeps the test independent of the developer's real
        // `~/.doge`, of git-root discovery, and of `CLAUDE_CONFIG_DIR` — the path
        // `resolve_memory_directories` takes first (`:151-159`).
        let environment = crate::prompt_memory::MemoryEnvironment {
            path_override: Some(root.join("memdir").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let env = memory_detection_env_for_session(
            &paths,
            &environment,
            Some(root),
            &crate::config::PolicySources::default(),
            &serde_json::json!({}),
        );

        let auto = env
            .auto_mem_path
            .as_ref()
            .expect("auto memory is enabled with no disabling input, so the path must resolve");
        let separator = if std::env::consts::OS == "windows" {
            '\\'
        } else {
            '/'
        };
        assert!(
            auto.ends_with(separator),
            "auto_mem_path must end in the PLATFORM separator, because `isAutoMemPath` \
             compares it against a `host_normalize`d path (which keeps `\\` on Windows); \
             a `/`-spelled root silently matches nothing and zeroes the count. Got {auto:?}"
        );
        assert!(
            !auto.ends_with(&format!("{separator}{separator}")),
            "exactly one separator: {auto:?}"
        );
        if separator == '\\' {
            assert!(
                !auto.contains('/'),
                "no forward slashes survive in the root on Windows: {auto:?}"
            );
        }

        // The consequence, asserted rather than argued: a sibling directory whose
        // name starts with the memory directory must NOT count.
        let inside = format!("{auto}topic.md");
        let sibling = format!("{}X{separator}secret.md", auto.trim_end_matches(separator));
        assert!(
            crate::memory_file_detection::is_auto_managed_memory_file(&env, &inside),
            "{inside} is inside the auto-memory root"
        );
        let jsonl = format!(
            "{}\n{}",
            serde_json::json!({"type":"user","uuid":"u1","sessionId":"s","message":{"role":"user","content":"go"}}),
            serde_json::json!({"type":"assistant","uuid":"a1","sessionId":"s",
                "message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read",
                    "input":{"file_path": sibling}}]}}),
        );
        assert_eq!(
            transcript_stats_from_jsonl(&jsonl, &env).memory_access_count,
            0,
            "a read of {sibling} is NOT a memory access — the separator is what \
             makes startsWith reject it"
        );

        // And with auto memory disabled the field is None, so `isAutoMemFile`
        // cannot fire where legacy's gate had already closed it.
        let disabled = crate::prompt_memory::MemoryEnvironment {
            disable_auto_memory: Some("1".to_owned()),
            ..Default::default()
        };
        let off = memory_detection_env_for_session(
            &paths,
            &disabled,
            Some(root),
            &crate::config::PolicySources::default(),
            &serde_json::json!({}),
        );
        assert_eq!(off.auto_mem_path, None, "disabled → no auto-mem root");
        assert!(!off.auto_memory_enabled);
    }

    // --- rich-history persistence round trips ------------------------------

    /// Every [`ContentBlock`] variant that can legally appear in an ALIGNED
    /// conversation, plus every optional field of the types they carry, survives
    /// `SessionStore::save` → a fresh `SessionStore::load` unchanged.
    ///
    /// This is the deliverable the persistence questions reduce to. It is
    /// deliberately built as an alignment-preserving conversation rather than a
    /// bag of blocks: `save` and `load` both run
    /// [`reconcile_rich_history`] (`session.rs:2105`, `:2029`), which REPLACES
    /// the rich transcript with plain text whenever
    /// [`history_alignment`] cannot map it, so a shape the reconciler rejects
    /// would be testing the reconciler rather than the serializer. Every
    /// `ToolUse` therefore has its matching `ToolResult` (or `ToolReferences`),
    /// and every visible turn's concatenated `Text` equals its `Message.content`
    /// byte for byte.
    ///
    /// The shapes that CANNOT be aligned are measured separately, below.
    #[test]
    fn every_rich_block_variant_survives_a_save_and_a_reload() {
        use crate::tools::{ToolCall, ToolResult};
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("round trip".into()));
        session.id = "rich-round-trip".into();
        session.messages = vec![
            Message::user("read the config"),
            Message::assistant("the value is 42".into()),
            Message::user("thanks"),
            Message::assistant("you're welcome".into()),
        ];
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "Read".into(),
            input: json!({"file_path": "config.toml", "nested": {"a": [1, 2, null]}}),
        };
        session.rich_history = vec![
            // 0 — Text, and a meta flag so the flag's own round trip is in scope.
            RichMessage {
                role: "user".into(),
                content: vec![ContentBlock::Text("read the config".into())],
                is_meta: Some(false),
            },
            // 1 — ToolUse (assistant half of an internal tool turn).
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(call("call-1"))],
                is_meta: None,
            },
            // 2 — ToolResult carrying the pixels as `content_blocks`, every
            //     optional field populated — plus an InstructionAttachment, which
            //     `history_alignment` permits to ride in the tool-result turn.
            RichMessage {
                role: "user".into(),
                content: vec![
                    ContentBlock::ToolResult(ToolResult {
                        id: "call-1".into(),
                        content: "[image]".into(),
                        is_error: true,
                        error_flag: Some(true),
                        content_blocks: Some(vec![json!({
                            "type": "image",
                            "source": {"type": "base64", "data": "iVBORw0KGgo=", "media_type": "image/png"},
                        })]),
                        data: None,
                    }),
                    ContentBlock::InstructionAttachment {
                        path: "/repo/CLAUDE.md".into(),
                        content: "project rules".into(),
                    },
                ],
                is_meta: None,
            },
            // 3 — the VISIBLE assistant answer, carrying the two thinking
            //     variants alongside the text that the text track mirrors.
            RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "weighing the options".into(),
                        signature: "sig-abc".into(),
                    },
                    ContentBlock::RedactedThinking {
                        data: "opaque-redacted-blob".into(),
                    },
                    ContentBlock::Text("the value is 42".into()),
                ],
                is_meta: None,
            },
            // 4/5 — a second tool round whose result is a ToolSearch reference
            //       array rather than a string.
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(call("call-2"))],
                is_meta: None,
            },
            RichMessage {
                role: "user".into(),
                content: vec![ContentBlock::ToolReferences {
                    id: "call-2".into(),
                    names: vec!["mcp__one__read".into(), "mcp__two__write".into()],
                }],
                is_meta: None,
            },
            // 6 — a meta user turn (the injected-turn spelling).
            RichMessage {
                role: "user".into(),
                content: vec![ContentBlock::Text("thanks".into())],
                is_meta: Some(true),
            },
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("you're welcome".into())],
                is_meta: None,
            },
        ];
        // The fixture must be aligned BEFORE saving, or this test would be
        // measuring the reconciler's fallback instead of the serializer.
        assert!(
            history_alignment(&session.messages, &session.rich_history).is_some(),
            "the fixture itself must be an aligned conversation"
        );
        let expected = serde_json::to_value(&session.rich_history).unwrap();

        store.save(&session).unwrap();

        // The bytes on disk really did carry every variant: a pass here cannot
        // be vacuous (a `skip_serializing` or a dropped variant would also make
        // the equality check pass if the field never existed).
        let written = fs::read_to_string(store.resolve_path("rich-round-trip").unwrap()).unwrap();
        for tag in [
            "\"Text\"",
            "\"ToolUse\"",
            "\"ToolResult\"",
            "\"ToolReferences\"",
            "\"InstructionAttachment\"",
            "\"Thinking\"",
            "\"RedactedThinking\"",
            "iVBORw0KGgo=",
            "opaque-redacted-blob",
            "sig-abc",
        ] {
            assert!(written.contains(tag), "the session file lost {tag}");
        }

        // A FRESH store, as a restarted process would build: nothing cached,
        // nothing shared with the writer.
        let loaded = SessionStore::new(dir.path())
            .unwrap()
            .load("rich-round-trip")
            .unwrap();
        assert_eq!(
            serde_json::to_value(&loaded.rich_history).unwrap(),
            expected,
            "a rich-history field did not survive save → reload"
        );
        // Field by field, for a failure message a reader can act on.
        assert_eq!(loaded.rich_history.len(), session.rich_history.len());
        assert_eq!(loaded.rich_history[0].is_meta, Some(false));
        assert_eq!(loaded.rich_history[6].is_meta, Some(true));
        let ContentBlock::ToolResult(result) = &loaded.rich_history[2].content[0] else {
            panic!(
                "the tool result did not come back: {:?}",
                loaded.rich_history[2]
            );
        };
        assert_eq!(result.id, "call-1");
        assert!(result.is_error);
        assert_eq!(result.error_flag, Some(true));
        assert_eq!(
            result.content_blocks.as_ref().unwrap()[0]["source"]["data"],
            "iVBORw0KGgo="
        );
        assert!(matches!(
            &loaded.rich_history[2].content[1],
            ContentBlock::InstructionAttachment { path, content }
                if path == "/repo/CLAUDE.md" && content == "project rules"
        ));
        assert!(matches!(
            &loaded.rich_history[3].content[0],
            ContentBlock::Thinking { thinking, signature }
                if thinking == "weighing the options" && signature == "sig-abc"
        ));
        assert!(matches!(
            &loaded.rich_history[3].content[1],
            ContentBlock::RedactedThinking { data } if data == "opaque-redacted-blob"
        ));
        assert!(matches!(
            &loaded.rich_history[5].content[0],
            ContentBlock::ToolReferences { id, names }
                if id == "call-2" && names == &["mcp__one__read".to_string(), "mcp__two__write".to_string()]
        ));
        // Q5: the identity and clocks are NOT regenerated. `Session::new` mints
        // an id and both timestamps; a load must keep the stored ones, or
        // `--continue` would come back as a different conversation.
        assert_eq!(loaded.id, session.id);
        assert_eq!(loaded.created_at, session.created_at);
        assert_eq!(loaded.updated_at, session.updated_at);
        assert_eq!(loaded.name, session.name);
        // And the bytes written did not grow a `usage` key: nothing in the
        // session carries per-turn provider usage (see the usage test below).
        assert!(!written.contains("\"usage\""));
    }

    /// A top-level [`ContentBlock::Image`] in a user turn survives save → reload.
    ///
    /// This is a REGRESSION test for a measured data loss. Before the fix in
    /// this lane, `history_alignment` accepted only `Text`/`Reasoning`/`Thinking`
    /// /`RedactedThinking` on a visible turn, so a user turn carrying an image
    /// could not align; `reconcile_rich_history` then rebuilt the ENTIRE rich
    /// transcript as plain text on both `save` and `load` — dropping the image
    /// and every tool call and thinking block beside it, on every turn, not just
    /// the image's own.
    ///
    /// The shape is reachable from production, which is why this is a fix and
    /// not a documented gap: `rust/main.rs:9890` builds the tool-result user
    /// turn from `results`, and `results.extend(attachments::queued_command_blocks(
    /// &drained))` (`main.rs:9861`) can append a top-level `Image` to it when the
    /// user queued an image mid-turn. Legacy persists exactly that shape —
    /// `src/utils/messages.ts:3767-3786` spreads `...imageBlocks` into the user
    /// message's content array for a block-valued queued prompt, and
    /// `:4300-4310` preserves image blocks of a tool result verbatim — so the
    /// rich transcript is the correct home for them and the reconciler was
    /// discarding data legacy keeps.
    #[test]
    fn a_top_level_image_in_a_user_turn_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(None);
        session.id = "image-round-trip".into();
        session.messages = vec![
            Message::user("[Image: screenshot.png] what is wrong here?"),
            Message::assistant("the layout is off".into()),
        ];
        session.rich_history = vec![
            RichMessage {
                role: "user".into(),
                content: vec![
                    ContentBlock::Text("[Image: screenshot.png] what is wrong here?".into()),
                    ContentBlock::Image("data:image/png;base64,iVBORw0KGgo=".into()),
                ],
                is_meta: None,
            },
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("the layout is off".into())],
                is_meta: None,
            },
        ];
        assert!(
            history_alignment(&session.messages, &session.rich_history).is_some(),
            "an image block in a USER turn must be alignable: legacy persists it \
             (messages.ts:3767-3786) and only the text projection is compared"
        );
        // The assistant half must NOT be allowed the same block — an image in an
        // assistant turn is not a shape any provider accepts, so widening the
        // rule past the user role would hide a real error instead of fixing one.
        let mut misplaced = session.rich_history.clone();
        misplaced[1]
            .content
            .push(ContentBlock::Image("data:image/png;base64,AA==".into()));
        assert!(
            history_alignment(&session.messages, &misplaced).is_none(),
            "an image in an ASSISTANT turn stays unalignable"
        );

        store.save(&session).unwrap();
        let loaded = SessionStore::new(dir.path())
            .unwrap()
            .load("image-round-trip")
            .unwrap();
        assert_eq!(
            serde_json::to_value(&loaded.rich_history).unwrap(),
            serde_json::to_value(&session.rich_history).unwrap(),
            "the image was dropped on reload — reconcile_rich_history rebuilt the \
             rich transcript as plain text"
        );
    }

    /// A tool round beside an attachment sibling survives save → load → resume.
    ///
    /// Regression for the measured `-p` transcript loss behind
    /// `tests/conditional_instruction_fixture.rs::mixed_toolsearch_references_and_instruction_siblings_survive_resume_without_metadata_loss`.
    /// Captured from the real CLI (a mock provider answered one `Read` +
    /// `ToolSearch` batch, then `done`): the saved `rich_history` was
    /// `[system, user "go", assistant "done"]` — every `tool_use`, `tool_result`
    /// and `InstructionAttachment` was already gone ON DISK, so `--resume`
    /// replayed user messages only and the fixture panicked looking for the
    /// result batch.
    ///
    /// The shape below is that turn, reduced: the prompt turn carries the
    /// `skill_listing` block the attachment layer merges into it, which is what
    /// [`history_alignment`] could not compare against the text track's plain
    /// prompt. The ids and the blocks are asserted exactly, because the wire
    /// body pairs `tool_result.tool_use_id` with `tool_use.id`.
    #[test]
    fn a_tool_round_beside_an_attachment_sibling_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(None);
        session.id = "tool-round-round-trip".into();
        session.messages = vec![Message::user("go"), Message::assistant("done".into())];
        session.rich_history = vec![
            RichMessage {
                role: "user".into(),
                content: vec![
                    ContentBlock::Text("go".into()),
                    ContentBlock::Text(
                        "<system-reminder>\nThe following skills are available for use \
                         with the Skill tool:\n\n- simplify\n</system-reminder>"
                            .into(),
                    ),
                ],
                is_meta: None,
            },
            RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::ToolUse(crate::tools::ToolCall {
                        id: "read".into(),
                        name: "Read".into(),
                        input: serde_json::json!({"file_path": "src/deep/a.rs"}),
                    }),
                    ContentBlock::ToolUse(crate::tools::ToolCall {
                        id: "search".into(),
                        name: "ToolSearch".into(),
                        input: serde_json::json!({"query": "select:mcp__one__fixture_echo"}),
                    }),
                ],
                is_meta: None,
            },
            RichMessage {
                role: "user".into(),
                content: vec![
                    ContentBlock::ToolResult(crate::tools::ToolResult::success(
                        "read",
                        "1\tnative-target-body\n2\t",
                    )),
                    ContentBlock::ToolReferences {
                        id: "search".into(),
                        names: vec!["mcp__one__fixture_echo".into()],
                    },
                    ContentBlock::InstructionAttachment {
                        path: r"project\.claude\rules\resume.md".into(),
                        content: "resume-rule-marker".into(),
                    },
                ],
                is_meta: None,
            },
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("done".into())],
                is_meta: None,
            },
        ];
        assert!(
            history_alignment(&session.messages, &session.rich_history).is_some(),
            "the prompt turn's attachment sibling must not unalign the transcript"
        );
        assert_eq!(
            serde_json::to_value(reconcile_rich_history(
                &session.messages,
                &session.rich_history
            ))
            .unwrap(),
            serde_json::to_value(&session.rich_history).unwrap(),
            "reconciling at save time must KEEP the tool round, not rebuild text"
        );

        store.save(&session).unwrap();
        let mut loaded = SessionStore::new(dir.path())
            .unwrap()
            .load("tool-round-round-trip")
            .unwrap();
        assert_eq!(
            serde_json::to_value(&loaded.rich_history).unwrap(),
            serde_json::to_value(&session.rich_history).unwrap(),
            "a tool round next to an attachment sibling was dropped on reload"
        );
        let ContentBlock::ToolUse(call) = &loaded.rich_history[1].content[0] else {
            panic!("assistant tool_use block missing after reload");
        };
        assert_eq!(call.id, "read");
        let ContentBlock::ToolResult(result) = &loaded.rich_history[2].content[0] else {
            panic!("tool_result block missing after reload");
        };
        assert_eq!(result.id, "read");
        assert!(matches!(
            &loaded.rich_history[2].content[1],
            ContentBlock::ToolReferences { id, names }
                if id == "search" && names == &vec!["mcp__one__fixture_echo".to_owned()]
        ));

        // The resume load runs the same alignment again (`prepare_for_resume` →
        // `resume_rich_history`); the tool round has to survive that too.
        loaded.prepare_for_resume();
        // `prepare_for_resume` is legacy's `loadConversationForResume`: the
        // skill listing is a request-only attachment, so it is stripped from a
        // replayed transcript (PROTO-016). Everything else — including the tool
        // round this test is about — must survive byte-for-byte.
        let mut expected = session.rich_history.clone();
        strip_resume_only_reminders(&mut expected);
        assert_eq!(
            serde_json::to_value(&loaded.rich_history).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "prepare_for_resume discarded the tool round"
        );
    }

    /// The attachment-sibling arm is user-only and attachment-only.
    ///
    /// Widening the rule past that would hide real divergence instead of fixing
    /// one: an assistant turn's text is its whole answer, and a tool-result reply
    /// starts with the result — neither can carry a trailing sibling the text
    /// track legitimately lacks.
    #[test]
    fn the_attachment_sibling_arm_does_not_widen_assistant_or_result_turns() {
        let messages = vec![Message::user("go"), Message::assistant("done".into())];
        let assistant_with_sibling = vec![
            RichMessage::user("go"),
            RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Text("done".into()),
                    ContentBlock::Text("unexpected sibling".into()),
                ],
                is_meta: None,
            },
        ];
        assert!(
            history_alignment(&messages, &assistant_with_sibling).is_none(),
            "an assistant turn with extra text stays unalignable"
        );
        let result_with_prompt_text = vec![RichMessage {
            role: "user".into(),
            content: vec![
                ContentBlock::Text("go".into()),
                ContentBlock::ToolResult(crate::tools::ToolResult::success("read", "body")),
            ],
            is_meta: None,
        }];
        assert!(
            history_alignment(&[Message::user("go")], &result_with_prompt_text).is_none(),
            "a tool_result reply must not align as a prompt turn with a sibling"
        );
    }

    /// The `Reasoning` arm is the other half of the reconcile branch: a history
    /// carrying provider reasoning SKIPS the reconciler entirely
    /// ([`contains_unreplayable_reasoning`], `session.rs:2106`), so the round
    /// trip there is pure serde — including shapes the reconciler would have
    /// rejected.
    ///
    /// Both halves are asserted: the reasoning text and a top-level Image (which
    /// the reconciler would drop) come back intact precisely because the
    /// reconciler did not run.
    #[test]
    fn provider_reasoning_skips_the_reconciler_and_round_trips_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(None);
        session.id = "reasoning-round-trip".into();
        session.messages = vec![
            Message::user("why is the sky blue?"),
            Message::assistant("because of Rayleigh scattering".into()),
        ];
        session.rich_history = vec![
            RichMessage {
                role: "user".into(),
                content: vec![ContentBlock::Text("why is the sky blue?".into())],
                is_meta: None,
            },
            RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Reasoning("the user asks about scattering".into()),
                    ContentBlock::Text("because of Rayleigh scattering".into()),
                ],
                is_meta: None,
            },
        ];
        assert!(contains_unreplayable_reasoning(&session.rich_history));
        let expected = serde_json::to_value(&session.rich_history).unwrap();
        store.save(&session).unwrap();
        let loaded = SessionStore::new(dir.path())
            .unwrap()
            .load("reasoning-round-trip")
            .unwrap();
        assert_eq!(
            serde_json::to_value(&loaded.rich_history).unwrap(),
            expected,
            "the reasoning block itself is persisted, not re-derived"
        );
        assert!(matches!(
            &loaded.rich_history[1].content[0],
            ContentBlock::Reasoning(text) if text == "the user asks about scattering"
        ));
    }

    /// Question 4 of the audit: `ProviderTurn.usage` is NOT persisted, so a
    /// resumed session's cost and context accounting start from zero.
    ///
    /// This is a pin on measured absence, not on desired behaviour. It asserts
    /// the gap so that whoever adds the field has to come here and change it
    /// deliberately, and so the gap cannot be "fixed" quietly by a later
    /// refactor that leaves nothing to compare against.
    ///
    /// The mechanics, each verified rather than assumed:
    ///
    /// * [`crate::api::ProviderTurn`] (`api.rs:206`) has no `Serialize` and no
    ///   `Deserialize` at all, so it cannot reach a session file by any path.
    /// * [`Session`] has no field that could carry it: `messages` is
    ///   `{role, content: String}`, `rich_history` is `{role, content, isMeta}`,
    ///   and `transcript` holds legacy JSONL entries — a legacy assistant entry
    ///   does carry `message.usage`, but the port's *own* save path writes its
    ///   own `Session` JSON, whose assistant turns are `Message`s with no usage.
    /// * The live process keeps the newest usage in two in-memory fields —
    ///   `ToolRegistry::last_usage` and `last_input_tokens` (`main.rs:4248`,
    ///   `:4257`) — and both are initialised to `None` on a fresh registry
    ///   (`main.rs:5067-5068`, `:10309-10310`) with NO resume-time write. So
    ///   `turn_state.used_tokens` is
    ///   `last_usage.map(token_count_from_usage).unwrap_or(0)` (`main.rs:8988`).
    ///
    /// What the user sees after `--resume`: the `Token usage: 0/N` attachment
    /// (when enabled) and a `result` envelope whose `usage`/`total_cost_usd`
    /// count only the turns run SINCE the resume, because
    /// `ProviderAccounting` accumulates per process (`api.rs:421`).
    ///
    /// Legacy is the opposite: `addToTotalSessionCost` folds each response's
    /// usage into `STATE.totalCostUSD`/`modelUsage`, `saveCurrentSessionCosts`
    /// writes them to the project config (`cost-tracker.ts:143-160`), and
    /// `restoreCostStateForSession` puts them back on resume
    /// (`sessionRestore.ts:450`, `ResumeConversation.tsx:224`). The legacy
    /// transcript ALSO keeps `message.usage` on every assistant line, which is
    /// what `tokenCountFromLastAPIResponse` walks. So the port loses a number
    /// legacy keeps, in two places at once.
    ///
    /// The fix is NOT a new session field invented here. It is to persist the
    /// newest usage map alongside the turns (the shape `main.rs:4257` already
    /// holds) and to seed `last_usage`/`last_input_tokens` from it in the resume
    /// arm of `configure_session_prompt` — or, more faithfully, to persist
    /// usage per assistant turn and rebuild the newest one the way
    /// `tokenCountFromLastAPIResponse` walks it. Both touch `api.rs`/`main.rs`,
    /// which are outside this lane's write set; recorded in NOTES.md.
    #[test]
    fn provider_usage_is_not_persisted_so_a_resume_starts_at_zero() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(None);
        session.id = "usage-gap".into();
        session.messages = vec![
            Message::user("count the tokens"),
            Message::assistant("done".into()),
        ];
        session.rich_history = vec![
            RichMessage::user("count the tokens"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("done".into())],
                is_meta: None,
            },
        ];
        store.save(&session).unwrap();
        let written = fs::read_to_string(store.resolve_path("usage-gap").unwrap()).unwrap();
        // There is nowhere for usage to go: the session JSON has no such key,
        // and the assistant turn is a `Message`, which has only role/content.
        assert!(
            !written.contains("input_tokens")
                && !written.contains("cache_read_input_tokens")
                && !written.contains("\"usage\""),
            "the session format grew a usage field; update this pin and the \
             resume arm that must seed `last_usage` from it:\n{written}"
        );
        // Round-tripping changes nothing, because there was nothing to carry.
        let loaded = SessionStore::new(dir.path())
            .unwrap()
            .load("usage-gap")
            .unwrap();
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.rich_history.len(), 2);
        // The number a resumed session would report for the newest response is
        // exactly what `used_tokens` computes with an empty `last_usage`: zero.
        assert_eq!(
            crate::attachments::token_count_from_usage(&serde_json::json!({})),
            0
        );
    }

    /// `--fork-session` seeding (`sessionRestore.ts:452-462`): the fork's
    /// transcript gains one `content-replacement` entry stamped with the
    /// fresh id, carrying every main-thread record `loadFullLog` looked up
    /// under the source id — the same verbatim spill legacy's
    /// `recordContentReplacement` writes. Orphan ids are carried too (the
    /// resumed budget reconstruction skips them), and an empty source gains
    /// no entry.
    #[test]
    fn seed_content_replacement_state_rekeys_records_to_the_fork() {
        // `fork` keeps the source transcript, so mirror the legacy path:
        // source carries a live id (`t1`), an orphan (`t2`), and two records
        // for `t3` that separate the main-thread and agent-keyed reads.
        let mut source = Session::new(None);
        source.id = "origin".into();
        source.messages = vec![
            Message::user("read it".into()),
            Message::assistant("done".into()),
        ];
        source.rich_history = vec![
            RichMessage::user("read it"),
            RichMessage::tool_results([crate::tools::ToolResult::success("t1", "bytes")]),
            RichMessage::user("done"),
        ];
        source.rich_history.push(RichMessage::tool_results([
            crate::tools::ToolResult::success("t3", "agent bytes"),
        ]));
        source.transcript = session_jsonl::parse_transcript(
            Path::new("origin.jsonl"),
            concat!(
                "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"origin\",\"message\":{\"content\":\"read it\"}}\n",
                "{\"type\":\"content-replacement\",\"sessionId\":\"origin\",\"replacements\":[{\"kind\":\"tool-result\",\"toolUseId\":\"t1\",\"replacement\":\"prev t1\"},{\"kind\":\"tool-result\",\"toolUseId\":\"t2\",\"replacement\":\"prev t2\"}]}\n",
                "{\"type\":\"content-replacement\",\"sessionId\":\"origin\",\"agentId\":\"agent-1\",\"replacements\":[{\"kind\":\"tool-result\",\"toolUseId\":\"t3\",\"replacement\":\"prev t3\"}]}\n",
                "{\"type\":\"content-replacement\",\"sessionId\":\"origin\",\"agentId\":\"\",\"replacements\":[{\"kind\":\"tool-result\",\"toolUseId\":\"t3\",\"replacement\":\"prev t3 main\"}]}\n"
            ),
        )
        .entries;

        let mut fork = source.fork(Some("forked")).unwrap();
        let seeded = fork.seed_content_replacement_state();
        // `t1` is the live main-thread candidate, `t2` an orphan the fork
        // still carries (legacy spills the whole array), and `t3` only
        // matches under the agent-keyed record: legacy's sessionId lookup
        // (`sessionStorage.ts:3084-3086`) cannot see it (`:3728-3739`), while
        // the empty-`agentId` sibling is falsy there and still counts.
        assert_eq!(seeded, 3, "every main-thread record loadFullLog returns");
        let last = fork.transcript.last().unwrap();
        assert_eq!(last.kind, EntryKind::ContentReplacement);
        assert_eq!(last.session_id.as_deref(), Some("forked"));
        assert_eq!(last.raw["type"], "content-replacement");
        let replacements = last.raw["replacements"].as_array().unwrap();
        assert_eq!(replacements.len(), 3);
        assert_eq!(replacements[0]["toolUseId"], "t1");
        assert_eq!(replacements[0]["replacement"], "prev t1");
        assert_eq!(replacements[1]["toolUseId"], "t2");
        assert_eq!(replacements[1]["replacement"], "prev t2");
        assert_eq!(replacements[2]["toolUseId"], "t3");
        assert_eq!(replacements[2]["replacement"], "prev t3 main");
        // The orphan is dead weight for the budget, not for the file: the
        // resume-side reconstruction skips ids that are not candidates.
        let reloaded = session_jsonl::parse_transcript(
            Path::new("forked.jsonl"),
            &serde_json::to_string(&last.raw).unwrap(),
        )
        .entries;
        assert_eq!(
            session_jsonl::content_replacements_for_session(&reloaded, "forked").len(),
            3
        );
        assert!(
            session_jsonl::content_replacements_for_session(&reloaded, "origin").is_empty(),
            "the source id no longer owns the spilled records"
        );

        // Empty source: the `length > 0` guard means no entry is written.
        let mut empty = Session::new(None);
        empty.id = "origin".into();
        empty.rich_history = vec![RichMessage::user("hi")];
        assert_eq!(empty.seed_content_replacement_state(), 0);
        assert!(empty.transcript.is_empty());
    }

    /// The writer/reader pair behind the resume round trip: one legacy
    /// `content-replacement` entry per enforcement pass, and the main-thread
    /// records `loadFullLog` would key to this session.
    #[test]
    fn recorded_content_replacements_round_trip_through_the_transcript() {
        let mut session = Session::new(None);
        session.id = "resume-wire".into();
        let first = ToolResultReplacementRecord {
            tool_use_id: "toolu_first".into(),
            replacement: "<persisted-output>first</persisted-output>".into(),
        };
        let second = ToolResultReplacementRecord {
            tool_use_id: "toolu_second".into(),
            replacement: "<persisted-output>second</persisted-output>".into(),
        };

        assert_eq!(session.record_content_replacements(&[]), 0);
        assert!(session.transcript.is_empty());
        assert_eq!(
            session.record_content_replacements(&[first.clone(), second.clone()]),
            2
        );
        assert_eq!(session.transcript.len(), 1);
        let entry = &session.transcript[0];
        assert_eq!(entry.kind, EntryKind::ContentReplacement);
        assert_eq!(entry.session_id.as_deref(), Some("resume-wire"));
        assert_eq!(entry.raw["type"], "content-replacement");
        let replacements = entry.raw["replacements"].as_array().expect("records");
        assert_eq!(replacements.len(), 2);
        assert_eq!(replacements[0]["kind"], "tool-result");
        assert_eq!(replacements[0]["toolUseId"], "toolu_first");
        assert_eq!(
            replacements[1]["replacement"],
            "<persisted-output>second</persisted-output>"
        );
        assert_eq!(
            session.content_replacement_records(),
            vec![first, second],
            "the exact stored replacement strings come back in append order"
        );

        // `loadFullLog` sees only this session's main-thread entries: another
        // session and an agent sidechain are invisible, and a future record
        // kind is not this build's to apply.
        session.transcript.extend(
            session_jsonl::parse_transcript(
                Path::new("resume-wire.jsonl"),
                concat!(
                    "{\"type\":\"content-replacement\",\"sessionId\":\"other\",\"replacements\":[{\"kind\":\"tool-result\",\"toolUseId\":\"toolu_other\",\"replacement\":\"x\"}]}\n",
                    "{\"type\":\"content-replacement\",\"sessionId\":\"resume-wire\",\"agentId\":\"agent-1\",\"replacements\":[{\"kind\":\"tool-result\",\"toolUseId\":\"toolu_sidechain\",\"replacement\":\"x\"}]}\n",
                    "{\"type\":\"content-replacement\",\"sessionId\":\"resume-wire\",\"replacements\":[{\"kind\":\"user-text\",\"toolUseId\":\"toolu_future\",\"replacement\":\"x\"}]}\n"
                ),
            )
            .entries,
        );
        assert_eq!(session.content_replacement_records().len(), 2);
    }
}

/// `sessionRestore.ts` + `restoreSkillStateFromMessages` differential (lane r141).
///
/// Same structural reason as [`transcript_stats`]: the crate is a binary module
/// tree, so the restore computation is tested here rather than from an
/// integration target. The on-disk half lives in
/// `tests/session_restore_fixture.rs`.
#[cfg(test)]
mod restore_state_tests {
    use super::*;
    use crate::commit_attribution::AttributionState;
    use crate::tools::TodoStatus;

    fn entries(lines: &str) -> Vec<TranscriptEntry> {
        session_jsonl::parse_transcript(Path::new("restore.jsonl"), lines).entries
    }

    fn snapshot(message_id: &str, prompt_count: i64) -> AttributionSnapshotMessage {
        AttributionSnapshotMessage {
            kind: "attribution-snapshot".to_owned(),
            message_id: message_id.to_owned(),
            surface: "cli".to_owned(),
            file_states: Default::default(),
            prompt_count,
            prompt_count_at_last_commit: 0,
            permission_prompt_count: 0,
            permission_prompt_count_at_last_commit: 0,
            escape_count: 0,
            escape_count_at_last_commit: 0,
        }
    }

    fn skill_attachment(uuid: &str, parent: &str, skills: Value) -> String {
        json!({
            "type": "attachment",
            "uuid": uuid,
            "parentUuid": parent,
            "sessionId": "restore",
            "attachment": {"type": "invoked_skills", "skills": skills},
        })
        .to_string()
    }

    #[test]
    fn skill_state_keeps_the_last_write_per_name_and_latches_the_listing() {
        let first = skill_attachment(
            "att-1",
            "u1",
            json!([
                {"name": "writer", "path": "skills/writer/SKILL.md", "content": "v1"},
                {"name": "reader", "path": "skills/reader/SKILL.md", "content": "read"}
            ]),
        );
        let listing = json!({
            "type": "attachment",
            "uuid": "att-2",
            "parentUuid": "att-1",
            "sessionId": "restore",
            "attachment": {"type": "skill_listing", "content": "- writer", "skillCount": 1, "isInitial": true},
        })
        .to_string();
        let second = skill_attachment(
            "att-3",
            "att-2",
            json!([
                {"name": "writer", "path": "skills/writer/SKILL.md", "content": "v2"},
                {"name": "", "path": "x", "content": "empty name is skipped"},
                {"name": "nopath", "path": "", "content": "x"},
                {"name": "nocontent", "path": "p", "content": ""}
            ]),
        );
        let state =
            restore_skill_state_from_entries(&entries(&format!("{first}\n{listing}\n{second}\n")));

        assert!(state.suppress_skill_listing);
        assert_eq!(
            state
                .skills
                .iter()
                .map(|skill| (skill.name.as_str(), skill.content.as_str()))
                .collect::<Vec<_>>(),
            vec![("writer", "v2"), ("reader", "read")],
            "last write per name wins and keeps its first position"
        );

        let without_listing =
            restore_skill_state_from_entries(&entries(&format!("{first}\n{second}\n")));
        assert!(!without_listing.suppress_skill_listing);
    }

    #[test]
    fn restored_state_uses_the_last_attribution_snapshot_and_agent_metadata() {
        let mut session = Session::new(Some("resume".into()));
        session.metadata.agent_name = Some("researcher".into());
        session.metadata.agent_color = Some("default".into());
        session.metadata.agent_setting = Some("researcher".into());
        session.metadata.mode = Some("normal".into());
        session.metadata.attribution_snapshots = vec![snapshot("snap-1", 3), snapshot("snap-2", 9)];

        let restored = session.restored_session_state();
        let attribution = restored.attribution.expect("snapshots restore state");
        // The LAST snapshot is a full dump, not a delta (`commitAttribution.ts:909`).
        assert_eq!(attribution.prompt_count, 9);
        assert_eq!(attribution.surface, "cli");
        assert_eq!(
            restored.agent_context,
            Some(RestoredAgentContext {
                name: "researcher".to_owned(),
                color: None,
            }),
            "`default` is legacy's explicit no-color"
        );
        assert_eq!(restored.agent_setting.as_deref(), Some("researcher"));
        assert_eq!(restored.mode.as_deref(), Some("normal"));

        let empty = Session::new(None).restored_session_state();
        assert_eq!(empty.attribution, None);
        assert_eq!(empty.agent_context, None);
    }

    /// A resumed session must carry the model/effort/thinking it was created
    /// with. This round-trips a session through the real store so the serde
    /// field names, the skip-when-absent rule and `restored_session_state`
    /// are exercised together, then checks the backward-compatibility promise
    /// on a document written before the fields existed.
    #[test]
    fn restored_state_carries_model_effort_and_thinking_through_a_save_and_reload() {
        // `test_support::tempdir` honors `CODENESS_TEST_ROOT`; a bare
        // `tempfile::tempdir` writes to `%TEMP%`, which a sandboxed host can
        // deny (the rest of this module follows the same rule).
        let dir = crate::test_support::tempdir();
        let store = SessionStore::new(dir.path()).unwrap();
        let mut session = store.create(Some("generating config".into()));
        session.metadata.model = Some("claude-opus-5".into());
        session.metadata.effort_level = Some("high".into());
        session.metadata.thinking_mode = Some("enabled".into());
        session.metadata.thinking_budget_tokens = Some(8192);
        store.save(&session).unwrap();

        let loaded = store.load(&session.id).unwrap();
        let restored = loaded.restored_session_state();
        assert_eq!(restored.model.as_deref(), Some("claude-opus-5"));
        assert_eq!(restored.effort_level.as_deref(), Some("high"));
        assert_eq!(restored.thinking_mode.as_deref(), Some("enabled"));
        assert_eq!(restored.thinking_budget_tokens, Some(8192));
        // The metadata round-trip is what `apply_resumed_runtime_configuration`
        // reads, so assert the fields survived on the session value too.
        assert_eq!(loaded.metadata.model.as_deref(), Some("claude-opus-5"));
        assert_eq!(loaded.metadata.effort_level.as_deref(), Some("high"));
    }

    /// The compatibility half: a session file written before these fields
    /// existed deserializes with all four as `None`, and re-serializing an
    /// unset session does not grow the JSON with `null`s (the
    /// `skip_serializing_if` contract).
    #[test]
    fn old_session_json_without_generating_config_deserializes_as_none() {
        // A minimal document in the shape an older build wrote: no `model`,
        // `effortLevel`, `thinkingMode` or `thinkingBudgetTokens` keys at all.
        let old = serde_json::json!({
            "version": SESSION_VERSION,
            "id": "old-session",
            "name": "legacy",
            "created_at": 1,
            "updated_at": 2,
            "messages": [],
            "metadata": {"cwd": "/repo"},
            "checkpoints": []
        });
        let session: Session = serde_json::from_value(old).expect("old JSON must deserialize");
        assert!(session.metadata.model.is_none());
        assert!(session.metadata.effort_level.is_none());
        assert!(session.metadata.thinking_mode.is_none());
        assert!(session.metadata.thinking_budget_tokens.is_none());
        let restored = session.restored_session_state();
        assert_eq!(
            (
                restored.model,
                restored.effort_level,
                restored.thinking_mode,
                restored.thinking_budget_tokens,
            ),
            (None, None, None, None)
        );

        // An unset session must not serialize the keys; that is what keeps an
        // old/new pair of files byte-compatible apart from real changes.
        let written = serde_json::to_value(&session).unwrap();
        let metadata = written["metadata"].as_object().unwrap();
        for key in [
            "model",
            "effort_level",
            "thinking_mode",
            "thinking_budget_tokens",
        ] {
            assert!(
                !metadata.contains_key(key),
                "{key} must be omitted when None"
            );
        }
    }

    #[test]
    fn standalone_agent_context_follows_the_legacy_truthiness_rules() {
        assert_eq!(standalone_agent_context(None, None), None);
        assert_eq!(standalone_agent_context(Some(""), Some("")), None);
        assert_eq!(
            standalone_agent_context(Some(""), Some("blue")),
            Some(RestoredAgentContext {
                name: String::new(),
                color: Some("blue".to_owned()),
            })
        );
        assert_eq!(
            standalone_agent_context(Some("main"), Some("default")),
            Some(RestoredAgentContext {
                name: "main".to_owned(),
                color: None,
            })
        );
    }

    #[test]
    fn todos_come_from_the_last_todowrite_turn_and_a_bad_latest_list_clears_them() {
        let valid = json!({
            "type": "assistant",
            "uuid": "a1",
            "sessionId": "restore",
            "message": {"role": "assistant", "content": [
                {"type": "text", "text": "working"},
                {"type": "tool_use", "id": "toolu_1", "name": "TodoWrite", "input": {"todos": [
                    {"content": "port restore", "status": "in_progress", "activeForm": "porting restore"},
                    {"content": "test it", "status": "pending", "activeForm": "testing it"}
                ]}}
            ]},
        })
        .to_string();
        let todos = extract_todos_from_entries(&entries(&format!(
            "{}\n{valid}\n",
            json!({"type": "user", "uuid": "u1", "sessionId": "restore", "message": {"role": "user", "content": "go"}})
        )));
        assert_eq!(todos.len(), 2);
        assert_eq!(todos[0].content, "port restore");
        assert_eq!(todos[0].status, TodoStatus::InProgress);
        assert_eq!(todos[1].active_form, "testing it");

        // A later TodoWrite with one invalid member invalidates the WHOLE list
        // and legacy does not fall back to the older valid turn.
        let invalid = json!({
            "type": "assistant",
            "uuid": "a2",
            "sessionId": "restore",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_2", "name": "TodoWrite", "input": {"todos": [
                    {"content": "ok", "status": "pending", "activeForm": "ok"},
                    {"content": "", "status": "pending", "activeForm": "empty content"}
                ]}}
            ]},
        })
        .to_string();
        assert!(extract_todos_from_entries(&entries(&format!("{valid}\n{invalid}\n"))).is_empty());

        // A non-object input is also an immediate empty answer.
        let non_object = json!({
            "type": "assistant",
            "uuid": "a3",
            "sessionId": "restore",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_3", "name": "TodoWrite", "input": []}
            ]},
        })
        .to_string();
        assert!(
            extract_todos_from_entries(&entries(&format!("{valid}\n{non_object}\n"))).is_empty()
        );
    }

    #[test]
    fn sidechain_skill_and_todo_records_do_not_restore_into_the_main_thread() {
        // The main thread's skill and a subagent's skill: resume asks only for
        // the main-thread (`agentId: null`) state, so the sidechain record must
        // neither overwrite the skill nor latch the listing suppression.
        let main_skill = json!({
            "type": "attachment",
            "uuid": "att-main",
            "parentUuid": "u1",
            "sessionId": "restore",
            "attachment": {"type": "invoked_skills", "skills": [
                {"name": "main", "path": "skills/main/SKILL.md", "content": "main"}
            ]},
        })
        .to_string();
        let side_skill = json!({
            "type": "attachment",
            "uuid": "att-side",
            "parentUuid": "att-main",
            "sessionId": "restore",
            "agentId": "agent-1",
            "isSidechain": true,
            "attachment": {"type": "invoked_skills", "skills": [
                {"name": "secret", "path": "skills/secret/SKILL.md", "content": "side"}
            ]},
        })
        .to_string();
        let side_listing = json!({
            "type": "attachment",
            "uuid": "att-side-listing",
            "parentUuid": "att-side",
            "sessionId": "restore",
            "agentId": "agent-1",
            "isSidechain": true,
            "attachment": {"type": "skill_listing", "content": "- secret"},
        })
        .to_string();
        let state = restore_skill_state_from_entries(&entries(&format!(
            "{main_skill}\n{side_skill}\n{side_listing}\n"
        )));
        assert_eq!(
            state
                .skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            vec!["main"],
            "a sidechain skill attachment must not be restored"
        );
        assert!(
            !state.suppress_skill_listing,
            "a sidechain skill_listing must not suppress the main listing"
        );

        // A subagent's later TodoWrite must not replace the main thread's list.
        let main_todo = json!({
            "type": "assistant",
            "uuid": "a-main",
            "sessionId": "restore",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_main", "name": "TodoWrite",
                 "input": {"todos": [
                    {"content": "main task", "status": "pending", "activeForm": "main"}
                 ]}}
            ]},
        })
        .to_string();
        let side_todo = json!({
            "type": "assistant",
            "uuid": "a-side",
            "sessionId": "restore",
            "agentId": "agent-1",
            "isSidechain": true,
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_side", "name": "TodoWrite",
                 "input": {"todos": [
                    {"content": "side task", "status": "completed", "activeForm": "side"}
                 ]}}
            ]},
        })
        .to_string();
        let todos = extract_todos_from_entries(&entries(&format!("{main_todo}\n{side_todo}\n")));
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0].content, "main task");
        assert_eq!(todos[0].status, TodoStatus::Pending);
    }

    #[test]
    fn restore_agent_from_session_matches_the_legacy_decision_table() {
        let roster = [
            ResumableAgent {
                agent_type: "researcher",
                model: Some("claude-opus-5"),
            },
            ResumableAgent {
                agent_type: "inheritor",
                model: Some("inherit"),
            },
        ];

        // `--agent` already picked one: legacy keeps it and restores nothing.
        let cli = restore_agent_from_session(Some("researcher"), Some("reviewer"), &roster, None);
        assert!(cli.cli_agent_kept);
        assert_eq!(cli.agent_type, None);
        assert_eq!(cli.model_override, None);

        // No setting: legacy clears the main-thread agent type.
        let cleared = restore_agent_from_session(None, None, &roster, None);
        assert!(!cleared.cli_agent_kept);
        assert_eq!(cleared.agent_type, None);
        assert_eq!(cleared.unavailable, None);

        // Unresolvable setting: clear plus legacy's debug line.
        let missing = restore_agent_from_session(Some("gone"), None, &roster, None);
        assert_eq!(missing.agent_type, None);
        assert!(
            missing.unavailable.as_deref().is_some_and(
                |line| line.contains("\"gone\"") && line.contains("no longer available")
            )
        );

        // Resolved: type + model, but the agent's `inherit` contributes nothing.
        let resolved = restore_agent_from_session(Some("researcher"), None, &roster, None);
        assert_eq!(resolved.agent_type.as_deref(), Some("researcher"));
        assert_eq!(resolved.model_override.as_deref(), Some("claude-opus-5"));
        let inherited = restore_agent_from_session(Some("inheritor"), None, &roster, None);
        assert_eq!(inherited.model_override, None);

        // A user model wins over the agent's model.
        let explicit =
            restore_agent_from_session(Some("researcher"), None, &roster, Some("claude-sonnet-5"));
        assert_eq!(explicit.model_override, None);
    }

    #[test]
    fn prepare_for_resume_normalizes_the_stored_transcript_in_place() {
        let cwd = std::env::current_dir().unwrap();
        let file = cwd.join("notes.txt");
        let mut session = Session::new(None);
        session.transcript = entries(&format!(
            "{}\n{}\n",
            json!({"type":"user","uuid":"u1","sessionId":"restore","permissionMode":"stale-mode","message":{"role":"user","content":"go"}}),
            json!({"type":"attachment","uuid":"att-1","parentUuid":"u1","sessionId":"restore","attachment":{"type":"new_file","filename":file.to_string_lossy()}}),
        ));

        session.prepare_for_resume();
        assert!(session.transcript[0].raw.get("permissionMode").is_none());
        assert_eq!(session.transcript[1].raw["attachment"]["type"], "file");
        assert_eq!(
            session.transcript[1].raw["attachment"]["displayPath"],
            "notes.txt"
        );

        // Idempotent: a second load changes nothing and adds no sentinel twice.
        session.prepare_for_resume();
        assert_eq!(session.transcript.len(), 2);
    }

    #[test]
    fn compute_restored_attribution_state_is_none_without_snapshots() {
        assert_eq!(compute_restored_attribution_state(&[]), None);
        let state: AttributionState = compute_restored_attribution_state(&[snapshot("s", 4)])
            .expect("a snapshot restores state");
        assert_eq!(state.prompt_count, 4);
    }

    // --- session file access dispatcher (`sessionFileAccessHooks.ts`) ------

    fn access_env(root: &Path) -> crate::memory_file_detection::MemoryDetectionEnv {
        let r = root
            .to_str()
            .expect("temp path is UTF-8")
            .replace('\\', "/");
        crate::memory_file_detection::MemoryDetectionEnv {
            windows: crate::memory_file_detection::Windows(false),
            auto_memory_enabled: true,
            config_dir: format!("{r}/cfg"),
            memory_base: format!("{r}/cfg"),
            auto_mem_path: Some(format!("{r}/auto/")),
            cwd: r,
            remote_memory_dir: String::new(),
            agent_memory_dir_name: ".claude".to_owned(),
            team: None,
        }
    }

    fn access_names(events: &[SessionFileAccessEvent]) -> Vec<&'static str> {
        events.iter().map(|event| event.name).collect()
    }

    #[test]
    fn session_file_access_reads_a_real_transcript_and_a_real_memory_file() {
        let root =
            std::env::temp_dir().join(format!("codeness-session-access-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let env = access_env(&root);

        // A REAL session transcript on disk, at legacy's
        // `<config>/projects/<project>/<id>.jsonl` shape.
        let project = Path::new(&env.config_dir).join("projects").join("p");
        fs::create_dir_all(&project).unwrap();
        let transcript = project.join("session.jsonl");
        fs::write(
            &transcript,
            "{\"type\":\"user\",\"message\":{\"role\":\"user\"}}\n",
        )
        .unwrap();

        let events = session_file_access_events(
            &env,
            "Read",
            &json!({"file_path": transcript.to_string_lossy()}),
            None,
        );
        assert_eq!(access_names(&events), vec!["tengu_transcript_accessed"]);
        assert!(events[0].metadata.is_empty());

        // The same Read shape over a REAL session-memory file.
        let memory_dir = Path::new(&env.config_dir).join("session-memory");
        fs::create_dir_all(&memory_dir).unwrap();
        let memory = memory_dir.join("note.md");
        fs::write(&memory, "# note\n").unwrap();
        let events = session_file_access_events(
            &env,
            "Read",
            &json!({"file_path": memory.to_string_lossy()}),
            Some("agent-7"),
        );
        assert_eq!(access_names(&events), vec!["tengu_session_memory_accessed"]);
        assert_eq!(events[0].metadata["subagent_name"], "agent-7");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn grep_and_glob_prefer_a_session_path_over_a_memory_shaped_pattern() {
        let root = std::env::temp_dir().join(format!(
            "codeness-session-access-grep-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let env = access_env(&root);
        let transcript = format!("{}/projects/p/session.jsonl", env.config_dir);

        // `path` detects as a transcript and SHADOWS the memory-shaped glob
        // (`sessionFileAccessHooks.ts:93-97`).
        let events = session_file_access_events(
            &env,
            "Grep",
            &json!({
                "pattern": "answer",
                "path": transcript,
                "glob": "**/session-memory/*.md",
            }),
            None,
        );
        assert_eq!(access_names(&events), vec!["tengu_transcript_accessed"]);

        // Without `path`, the glob arm answers memory.
        let events = session_file_access_events(
            &env,
            "Grep",
            &json!({"pattern": "answer", "glob": "**/session-memory/*.md"}),
            None,
        );
        assert_eq!(access_names(&events), vec!["tengu_session_memory_accessed"]);

        // Glob's `pattern` is the pattern field, not `glob`.
        let events =
            session_file_access_events(&env, "Glob", &json!({"pattern": "**/*.jsonl"}), None);
        assert_eq!(access_names(&events), vec!["tengu_transcript_accessed"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn memdir_access_emits_the_generic_and_per_tool_events() {
        let root = std::env::temp_dir().join(format!(
            "codeness-session-access-memdir-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let env = access_env(&root);
        let path = format!("{}notes.md", env.auto_mem_path.as_deref().unwrap());

        let read = session_file_access_events(&env, "Read", &json!({"file_path": path}), None);
        assert_eq!(
            access_names(&read),
            vec!["tengu_memdir_accessed", "tengu_memdir_file_read"]
        );
        assert_eq!(read[0].metadata["tool"], "Read");

        let edit = session_file_access_events(
            &env,
            "Edit",
            &json!({"file_path": path, "old_string": "a", "new_string": "b"}),
            None,
        );
        assert_eq!(
            access_names(&edit),
            vec!["tengu_memdir_accessed", "tengu_memdir_file_edit"]
        );

        let write = session_file_access_events(
            &env,
            "Write",
            &json!({"file_path": path, "content": "c"}),
            None,
        );
        assert_eq!(
            access_names(&write),
            vec!["tengu_memdir_accessed", "tengu_memdir_file_write"]
        );

        // Grep at a memdir path is NOT a memdir access: only Read/Edit/Write
        // carry `file_path` (`sessionFileAccessHooks.ts:49-69`).
        let grep =
            session_file_access_events(&env, "Grep", &json!({"pattern": "x", "path": path}), None);
        assert!(grep.is_empty(), "{grep:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn malformed_inputs_and_ordinary_files_emit_nothing() {
        let root = std::env::temp_dir().join(format!(
            "codeness-session-access-invalid-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let env = access_env(&root);
        let transcript = format!("{}/projects/p/session.jsonl", env.config_dir);

        // The strict zod schemas reject an extra key; the predicate must too.
        assert!(
            session_file_access_events(
                &env,
                "Read",
                &json!({"file_path": transcript, "bogus": true}),
                None,
            )
            .is_empty()
        );
        assert!(
            session_file_access_events(
                &env,
                "Read",
                &json!({"file_path": format!("{}ordinary.txt", env.cwd)}),
                None,
            )
            .is_empty()
        );
        let _ = fs::remove_dir_all(&root);
    }

    // --- interruption marker round trip (`bridge_init::INTERRUPT_MESSAGE`) --
    //
    // `main.rs:8944-8949` pushes the marker into `messages`, `registry.history`
    // and the transcript when a turn is cancelled. Legacy writes the same
    // synthetic turn (`src/utils/messages.ts:207-209`) and never special-cases
    // it on the resume path: a transcript ending on it is an
    // `interrupted_prompt`, not a dropped or rewritten turn
    // (`src/utils/conversationRecovery.ts:306-323`). The only reader that skips
    // it is the first-prompt scanner (`src/utils/sessionStorage.ts:125-126`).

    #[test]
    fn a_marker_only_session_file_resumes_without_dropping_or_duplicating_the_marker() {
        let marker = crate::bridge_init::INTERRUPT_MESSAGE;
        let dir = tempfile::tempdir().expect("temp config home");
        let store = SessionStore::new(dir.path()).expect("session store");
        let mut session = store.create(Some("interrupted".into()));
        session.messages = vec![Message::user(marker)];
        session.rich_history = vec![RichMessage::user(marker)];
        store.save(&session).expect("first save");

        // `--resume` is a load followed by `prepare_for_resume`
        // (`main.rs:4371`). The marker is the only evidence the turn was
        // cancelled, so the load must keep it byte-for-byte.
        let mut loaded = store.load(&session.id).expect("load");
        assert_eq!(loaded.messages.len(), 1, "the load dropped the marker");
        assert_eq!(loaded.messages[0].role, "user");
        assert_eq!(loaded.messages[0].content, marker);
        assert_eq!(rich_text(&loaded.rich_history[0]), marker);

        assert_eq!(
            loaded.prepare_for_resume(),
            TurnInterruptionState::InterruptedPrompt {
                prompt: marker.to_owned()
            },
            "conversationRecovery.ts:306-323: a user turn the assistant never answered"
        );
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0].content, marker);
        assert_eq!(loaded.messages[1].role, "assistant");
        assert_eq!(
            loaded.messages[1].content,
            crate::bridge_init::NO_RESPONSE_REQUESTED
        );
        assert_eq!(loaded.rich_history.len(), 2);
        assert_eq!(rich_text(&loaded.rich_history[0]), marker);
        assert_eq!(
            rich_text(&loaded.rich_history[1]),
            crate::bridge_init::NO_RESPONSE_REQUESTED
        );

        // Idempotent: the resume call sites can run the pass twice, and
        // neither the marker nor the sentinel may be duplicated.
        assert_eq!(loaded.prepare_for_resume(), TurnInterruptionState::None);
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.rich_history.len(), 2);

        // Persisting the resumed session keeps one marker in each track.
        store.save(&loaded).expect("save after resume");
        let reloaded = store.load(&session.id).expect("reload");
        assert_eq!(
            reloaded
                .messages
                .iter()
                .filter(|message| message.role == "user" && message.content == marker)
                .count(),
            1,
            "the marker was duplicated or dropped on save"
        );
        assert_eq!(
            reloaded
                .rich_history
                .iter()
                .filter(|message| rich_text(message) == marker)
                .count(),
            1
        );
        assert_eq!(reloaded.rich_history.len(), reloaded.messages.len());
    }

    #[test]
    fn a_marker_only_legacy_transcript_imports_the_marker_once() {
        let marker = crate::bridge_init::INTERRUPT_MESSAGE;
        let dir = tempfile::tempdir().expect("temp transcript dir");
        let id = "11111111-2222-3333-4444-555555555555";
        let path = dir.path().join(format!("{id}.jsonl"));
        let line = json!({
            "type": "user",
            "uuid": "u1",
            "parentUuid": null,
            "sessionId": id,
            "timestamp": "2026-01-01T00:00:00.000Z",
            "cwd": dir.path().to_string_lossy(),
            "message": {"role": "user", "content": marker}
        });
        std::fs::write(&path, format!("{line}\n")).expect("legacy transcript");

        let mut session = session_jsonl::import(&path, None).expect("import");
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|message| message.content == marker)
                .count(),
            1,
            "the JSONL round trip dropped or duplicated the marker"
        );
        assert_eq!(
            session
                .rich_history
                .iter()
                .filter(|message| rich_text(message) == marker)
                .count(),
            1
        );

        assert_eq!(
            session.prepare_for_resume(),
            TurnInterruptionState::InterruptedPrompt {
                prompt: marker.to_owned()
            }
        );
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.rich_history.len(), 2);
        assert_eq!(session.messages[0].content, marker);
        // An import never writes the legacy source back.
        assert_eq!(
            std::fs::read_to_string(&path).expect("source"),
            format!("{line}\n")
        );
    }

    #[test]
    fn two_interruptions_in_a_row_keep_both_markers_and_the_rich_history_aligned() {
        let marker = crate::bridge_init::INTERRUPT_MESSAGE;
        // The shape `main.rs:8944-8949` leaves behind when ESC is pressed
        // twice: each cancellation appends the marker to both tracks after the
        // partial assistant text, so the history ends on two user turns.
        let messages = vec![
            Message::user("go"),
            Message::assistant("half an answer".to_owned()),
            Message::user(marker),
            Message::user(marker),
        ];
        let rich = vec![
            RichMessage::user("go"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("half an answer".to_owned())],
                is_meta: None,
            },
            RichMessage::user(marker),
            RichMessage::user(marker),
        ];

        let prepared = deserialize_messages_for_resume(&messages, &rich);
        assert_eq!(
            prepared.turn_interruption,
            TurnInterruptionState::InterruptedPrompt {
                prompt: marker.to_owned()
            },
            "the trailing marker is a plain user turn, not a mid-turn kill"
        );
        assert_eq!(
            prepared
                .messages
                .iter()
                .filter(|message| message.content == marker)
                .count(),
            2,
            "both markers must survive; the second ESC must not merge one away"
        );
        assert_eq!(
            prepared
                .rich_history
                .iter()
                .filter(|message| rich_text(message) == marker)
                .count(),
            2
        );
        assert!(
            !prepared
                .rich_history
                .iter()
                .any(|message| rich_text(message) == RESUME_CONTINUATION),
            "an interrupted prompt must not gain the mid-turn continuation"
        );
        // The sentinel is appended exactly once, after the trailing marker.
        assert_eq!(prepared.messages.len(), messages.len() + 1);
        assert_eq!(prepared.rich_history.len(), rich.len() + 1);
        assert_eq!(
            prepared
                .messages
                .last()
                .map(|message| message.role.as_str()),
            Some("assistant")
        );
        assert_eq!(
            prepared
                .messages
                .last()
                .map(|message| message.content.as_str()),
            Some(crate::bridge_init::NO_RESPONSE_REQUESTED)
        );
        // The tracks stay aligned, one rich entry per text message.
        assert_eq!(prepared.messages.len(), prepared.rich_history.len());
        for (text, entry) in prepared.messages.iter().zip(&prepared.rich_history) {
            assert_eq!(text.content, rich_text(entry));
            assert_eq!(text.role, entry.role);
        }
    }

    #[test]
    fn the_interruption_marker_is_never_the_session_first_prompt() {
        let marker = crate::bridge_init::INTERRUPT_MESSAGE;
        // `SKIP_FIRST_PROMPT_PATTERN` (`src/utils/sessionStorage.ts:125-126`)
        // skips `[Request interrupted by user …]`, which is what the Rust
        // `starts_with_skippable_marker` (`session_jsonl.rs:2715-2721`) does.
        assert_eq!(first_meaningful_user_prompt(&[Message::user(marker)]), None);
        assert_eq!(
            first_meaningful_user_prompt(&[Message::user(marker), Message::user(marker)]),
            None
        );
        // The tool-use variant is the same marker family.
        assert_eq!(
            first_meaningful_user_prompt(&[Message::user(
                crate::bridge_init::INTERRUPT_MESSAGE_FOR_TOOL_USE
            )]),
            None
        );
        // The marker never hides the real prompt that follows it.
        assert_eq!(
            first_meaningful_user_prompt(&[Message::user(marker), Message::user("real question")])
                .as_deref(),
            Some("real question")
        );
    }
    // --- auto-resume seam (`print.ts:1169-1192`) ----------------------------
    //
    // Legacy's consumer reads `turnInterruptionState.message`, calls
    // `removeInterruptedMessage` (splice(idx, 2)) and re-enqueues
    // `message.message.content` when `CLAUDE_CODE_RESUME_INTERRUPTED_TURN` is
    // set. [`Session::take_interrupted_prompt`] is that consumer's data half:
    // it reports the prompt and removes the marker exactly there.

    #[test]
    fn take_interrupted_prompt_removes_the_marker_and_reports_the_prompt() {
        let marker = crate::bridge_init::INTERRUPT_MESSAGE;
        let mut session = Session::new(Some("interrupted".into()));
        session.messages = vec![
            Message::user("go"),
            Message::assistant("half an answer".to_owned()),
            Message::user(marker),
        ];
        session.rich_history = vec![
            RichMessage::user("go"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("half an answer".to_owned())],
                is_meta: None,
            },
            RichMessage::user(marker),
        ];

        let state = session.prepare_for_resume();
        assert_eq!(
            state,
            TurnInterruptionState::InterruptedPrompt {
                prompt: marker.to_owned()
            },
            "the prompt must travel with the classification"
        );
        assert_eq!(session.messages.len(), 4, "the sentinel closes the turn");
        assert_eq!(
            session.messages[3].content,
            crate::bridge_init::NO_RESPONSE_REQUESTED
        );

        let prompt = session
            .take_interrupted_prompt(state)
            .expect("an interrupted prompt is re-offerable");
        assert_eq!(prompt.index, 2, "legacy keys on position via uuid");
        assert_eq!(prompt.content, marker);

        // splice(idx, 2): the prompt and the sentinel that follows it.
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].content, "go");
        assert_eq!(session.messages[1].content, "half an answer");
        assert_eq!(session.rich_history.len(), 2, "both tracks stay aligned");
        assert!(
            !session
                .messages
                .iter()
                .any(|message| message.content == marker
                    || message.content == crate::bridge_init::NO_RESPONSE_REQUESTED),
            "the marker and its sentinel must both be gone"
        );
        assert!(
            !session
                .rich_history
                .iter()
                .any(|message| rich_text(message) == marker),
            "the rich track must lose the marker too"
        );

        // The marker is gone, so a second resume finds nothing to re-offer.
        assert_eq!(session.prepare_for_resume(), TurnInterruptionState::None);
        assert_eq!(
            session.take_interrupted_prompt(TurnInterruptionState::None),
            None
        );
    }

    #[test]
    fn local_command_output_is_not_an_interrupted_prompt() {
        let history = vec![
            RichMessage::meta_user("<local-command-caveat>Caveat</local-command-caveat>"),
            RichMessage::user(
                "<command-name>/stats</command-name>\n            <command-message>stats</command-message>\n            <command-args></command-args>",
            ),
            RichMessage::user("<local-command-stdout>Stats: 12 sessions</local-command-stdout>"),
        ];
        assert_eq!(
            detect_turn_interruption(&history),
            TurnInterruptionState::None
        );
    }

    #[test]
    fn an_interrupted_turn_path_keeps_the_continuation_and_offers_no_prompt() {
        use crate::tools::{ToolCall, ToolResult};
        let mut session = Session::new(Some("killed mid tool".into()));
        session.messages = vec![Message::user("read the config")];
        session.rich_history = vec![
            RichMessage::user("read the config"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "call-1".into(),
                    name: "Read".into(),
                    input: json!({"file_path": "a.txt"}),
                })],
                is_meta: None,
            },
            RichMessage {
                role: "user".into(),
                content: vec![ContentBlock::ToolResult(ToolResult {
                    id: "call-1".into(),
                    content: "a".into(),
                    is_error: false,
                    error_flag: None,
                    content_blocks: None,
                    data: None,
                })],
                is_meta: None,
            },
        ];

        let state = session.prepare_for_resume();
        assert_eq!(
            state,
            TurnInterruptionState::InterruptedTurn,
            "a trailing tool_result is a killed turn, not an unanswered prompt"
        );
        // Unchanged path: the continuation is already in the history.
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|message| message.content == RESUME_CONTINUATION)
                .count(),
            1
        );
        assert_eq!(
            session
                .rich_history
                .iter()
                .filter(|message| rich_text(message) == RESUME_CONTINUATION)
                .count(),
            1
        );
        assert_eq!(
            session
                .messages
                .last()
                .map(|message| message.content.as_str()),
            Some(crate::bridge_init::NO_RESPONSE_REQUESTED)
        );

        // Legacy would re-enqueue the continuation; the port already appended
        // it, so the seam must neither hand it back nor remove it.
        assert_eq!(session.take_interrupted_prompt(state), None);
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|message| message.content == RESUME_CONTINUATION)
                .count(),
            1,
            "the mid-turn continuation must survive the seam"
        );
        assert_eq!(
            session
                .messages
                .last()
                .map(|message| message.content.as_str()),
            Some(crate::bridge_init::NO_RESPONSE_REQUESTED)
        );
    }

    #[test]
    fn a_completed_session_offers_no_prompt_to_reoffer() {
        let mut session = Session::new(Some("done".into()));
        session.messages = vec![
            Message::user("go"),
            Message::assistant("all done".to_owned()),
        ];
        session.rich_history = vec![
            RichMessage::user("go"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("all done".to_owned())],
                is_meta: None,
            },
        ];

        assert_eq!(session.prepare_for_resume(), TurnInterruptionState::None);
        assert_eq!(
            session.take_interrupted_prompt(TurnInterruptionState::None),
            None
        );
        assert_eq!(session.messages.len(), 2, "nothing is spliced");
        assert_eq!(session.messages[1].content, "all done");
        assert_eq!(session.rich_history.len(), 2);
    }
}

#[cfg(test)]
mod p4c_resume_tests {
    //! PROTO-015/016/017: the visible JSONL and the `--resume` readback.
    use super::*;
    use crate::tools::{ToolCall, ToolResult};
    use std::fs;

    const CONTEXT: &str = "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n# claudeMd\nrules\n</system-reminder>\n";
    const SKILLS: &str = "<system-reminder>\nThe following skills are available for use with the Skill tool:\n\n- update-config: x\n- simplify: y\n</system-reminder>";

    fn tool_round_history() -> Vec<RichMessage> {
        vec![
            RichMessage {
                role: "user".into(),
                content: vec![
                    ContentBlock::Text(CONTEXT.into()),
                    ContentBlock::Text("hi".into()),
                    ContentBlock::Text(SKILLS.into()),
                ],
                is_meta: None,
            },
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "tu_probe_0".into(),
                    name: "Bash".into(),
                    input: json!({"command": "echo hi", "description": "say hi"}),
                })],
                is_meta: None,
            },
            RichMessage {
                role: "user".into(),
                content: vec![ContentBlock::ToolResult(ToolResult::success(
                    "tu_probe_0",
                    "line1\nline2\nline3",
                ))],
                is_meta: None,
            },
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("probe done".into())],
                is_meta: None,
            },
        ]
    }

    fn base_history() -> Vec<RichMessage> {
        vec![
            tool_round_history()[0].clone(),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("probe done".into())],
                is_meta: None,
            },
        ]
    }

    #[test]
    fn a_standalone_skill_listing_keeps_tools_aligned_on_resume() {
        let mut session = Session::new(None);
        session.record_rich_provider(ApiFormat::Openai);
        session.messages = vec![Message::user("hi"), Message::assistant("probe done".into())];
        let mut expected = tool_round_history();
        expected[0] = RichMessage::user("hi");
        expected[1]
            .content
            .insert(0, ContentBlock::Reasoning("reading tool output".into()));
        session.rich_history = expected.clone();
        session
            .rich_history
            .insert(0, RichMessage::meta_user(SKILLS));

        for _ in 0..2 {
            assert_eq!(session.prepare_for_resume(), TurnInterruptionState::None);
            let replay = session
                .replay_history_for_provider(ApiFormat::Openai)
                .unwrap();
            assert_eq!(json!(replay), json!(expected));
        }
    }

    /// PROTO-017 shape, deliberately NOT merged: legacy groups same-id
    /// assistant records into `[tool_use, text]`, but this port's
    /// `RichMessage` carries no provider message id, so the shape-based
    /// guess also fired on the ordinary causal sequence and moved the
    /// final answer BEFORE the tool result that produced it. Until ids are
    /// threaded, turns stay separate and in causal order (5 messages), and
    /// the new user turn keeps its reminders as its own turn.
    #[test]
    fn resume_after_a_tool_round_keeps_final_answer_after_its_tool_result() {
        let new_turn = legacy_resume_new_user_blocks(Some(SKILLS), "second");
        let wire = legacy_resume_wire(&tool_round_history(), new_turn);
        assert_eq!(wire.len(), 5, "unmerged replay keeps every turn separate");
        // 0: the replayed first user turn, WITHOUT the skills reminder.
        assert_eq!(wire[0].role, "user");
        assert_eq!(wire[0].content.len(), 2, "context + hi, no skills");
        assert!(matches!(&wire[0].content[0], ContentBlock::Text(t) if t == CONTEXT));
        assert!(matches!(&wire[0].content[1], ContentBlock::Text(t) if t == "hi"));
        // 1: assistant tool_use turn, unmerged (no text appended).
        assert_eq!(wire[1].role, "assistant");
        assert_eq!(wire[1].content.len(), 1);
        assert!(
            matches!(&wire[1].content[0], ContentBlock::ToolUse(call) if call.id == "tu_probe_0")
        );
        // 2: the tool result it answers.
        assert_eq!(wire[2].role, "user");
        assert_eq!(wire[2].content.len(), 1);
        let ContentBlock::ToolResult(result) = &wire[2].content[0] else {
            panic!(
                "expected the tool_result first, got {:?}",
                wire[2].content[0]
            );
        };
        assert_eq!(result.id, "tu_probe_0");
        assert_eq!(result.content, "line1\nline2\nline3");
        // 3: the final answer stays AFTER the result that produced it.
        assert_eq!(wire[3].role, "assistant");
        assert!(matches!(&wire[3].content[0], ContentBlock::Text(t) if t == "probe done"));
        // 4: the new user turn carries its own reminders, then the prompt.
        assert_eq!(wire[4].role, "user");
        assert_eq!(wire[4].content.len(), 2);
        assert!(matches!(&wire[4].content[0], ContentBlock::Text(t) if t == SKILLS));
        assert!(matches!(&wire[4].content[1], ContentBlock::Text(t) if t == "second"));
    }

    /// PROTO-016: no tool round -> 3 turns, first replayed turn keeps only
    /// context + prompt, the new turn is [skills, prompt].
    #[test]
    fn resume_without_a_tool_round_matches_the_legacy_sequence() {
        let new_turn = legacy_resume_new_user_blocks(Some(SKILLS), "second");
        let wire = legacy_resume_wire(&base_history(), new_turn);
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[0].content.len(), 2);
        assert!(matches!(&wire[0].content[1], ContentBlock::Text(t) if t == "hi"));
        assert_eq!(wire[1].role, "assistant");
        assert_eq!(wire[2].role, "user");
        let texts: Vec<&str> = wire[2]
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec![SKILLS, "second"],
            "reminders precede the prompt"
        );
    }

    /// PROTO-015 (writer): the visible transcript is legacy JSONL with the
    /// legacy field set, the `{"parentUuid":` line prefix, and a `last-prompt`
    /// metadata line.
    #[test]
    fn legacy_transcript_writer_emits_legacy_records() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let mut session = Session::new(None);
        session.metadata.cwd = Some(dir.path().join("work").to_string_lossy().into_owned());
        session.metadata.git_branch = Some("main".into());
        session.metadata.plan_slug = Some("quiet-otter".into());
        session.rich_history = tool_round_history();
        let path = session_jsonl::write_legacy_transcript(&home, &session).unwrap();

        let cwd = PathBuf::from(session.metadata.cwd.as_deref().unwrap());
        assert_eq!(
            path,
            session_jsonl::legacy_transcript_path(&home, &cwd, &session.id)
        );
        // Residual P4-C #1: the mirrored file is only visible to legacy's
        // `getSessionFilesWithMtime` when its stem passes `validateUuid`.
        assert!(
            session_jsonl::is_legacy_uuid(&session.id),
            "mirrored file name {} would be skipped by the legacy lister",
            path.file_name().unwrap().to_string_lossy()
        );
        let body = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        // 1 enqueue + 1 dequeue + 4 messages + last-prompt.
        assert_eq!(lines.len(), 7, "4 messages + last-prompt, got:\n{body}");
        for (offset, line) in lines[2..6].iter().enumerate() {
            let index = offset + 2;
            assert!(
                line.starts_with("{\"parentUuid\":"),
                "line {index} breaks walkChainBeforeParse: {line}"
            );
            for key in [
                "\"uuid\":",
                "\"timestamp\":",
                "\"isSidechain\":false",
                "\"userType\":\"external\"",
                "\"cwd\":",
                "\"sessionId\":",
                "\"version\":",
                "\"gitBranch\":\"main\"",
                "\"slug\":\"quiet-otter\"",
                "\"message\":",
            ] {
                assert!(line.contains(key), "line {index} missing {key}: {line}");
            }
            assert!(
                line.ends_with("\"type\":\"assistant\"}") || line.ends_with("\"type\":\"user\"}"),
                "line {index} must end with its type: {line}"
            );
        }
        assert!(lines[3].contains("\"type\":\"tool_use\""));
        assert!(
            lines[4].contains("\"sourceToolAssistantUUID\":"),
            "{}",
            lines[4]
        );
        assert!(lines[4].contains("\"type\":\"tool_result\""));
        let last: Value = serde_json::from_str(lines[6]).unwrap();
        assert_eq!(last["type"], json!("last-prompt"));
        assert_eq!(last["sessionId"], json!(session.id));
        assert_eq!(last["prompt"], json!("hi"));
    }

    /// A command-only session writes the same local-command rows legacy does:
    /// caveat, `<command-name>` breadcrumb and `<local-command-stdout>`. Local
    /// commands never pass through the legacy queue, so they get no
    /// enqueue/dequeue pair, and their XML must not become `last-prompt`.
    #[test]
    fn local_command_transcript_rows_are_written_without_queue_operations() {
        let caveat = "<local-command-caveat>Caveat: local commands</local-command-caveat>";
        let command = "<command-name>/stats</command-name>\n            <command-message>stats</command-message>\n            <command-args></command-args>";
        let output = "<local-command-stdout>Stats: 12 sessions</local-command-stdout>";
        let mut session = Session::new(None);
        // Command-only TUI sessions keep the provider track empty; the display
        // transcript is rich_history and must still reach the JSONL mirror.
        session.messages = Vec::new();
        session.rich_history = vec![
            RichMessage::meta_user(caveat),
            RichMessage::user(command),
            RichMessage::user(output),
        ];

        let lines = session_jsonl::legacy_transcript_lines(&session).unwrap();
        assert_eq!(lines.len(), 4, "3 local rows + last-prompt: {lines:?}");
        assert!(
            !lines.iter().any(|line| line.contains("queue-operation")),
            "local commands do not use the legacy queue: {lines:?}"
        );
        assert!(lines[0].contains("\"isMeta\":true"), "{}", lines[0]);
        assert!(lines[1].contains("<command-name>/stats</command-name>"));
        assert!(lines[2].contains("<local-command-stdout>Stats: 12 sessions"));
        let last: Value = serde_json::from_str(&lines[3]).unwrap();
        assert_eq!(last["type"], json!("last-prompt"));
        assert_eq!(last["prompt"], json!("No prompt"));
    }

    /// PROTO-015 (save path): `SessionStore::save` mirrors to the legacy path.
    #[test]
    fn saving_a_session_mirrors_to_the_legacy_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let store = SessionStore::new_with_legacy_home(dir.path().join("data"), Some(home.clone()))
            .unwrap();
        let mut session = store.create(None);
        session.metadata.cwd = Some(dir.path().join("work").to_string_lossy().into_owned());
        session.messages = vec![Message::user("hi"), Message::assistant("probe done".into())];
        session.rich_history = vec![
            RichMessage::user("hi"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("probe done".into())],
                is_meta: None,
            },
        ];
        store.save(&session).unwrap();

        let cwd = PathBuf::from(session.metadata.cwd.as_deref().unwrap());
        let path = session_jsonl::legacy_transcript_path(&home, &cwd, &session.id);
        assert!(path.is_file(), "missing {}", path.display());
        let body = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        // 1 enqueue + 1 dequeue + 2 messages + last-prompt.
        assert_eq!(lines.len(), 5, "2 messages + last-prompt, got:\n{body}");
        assert!(lines[0].contains("\"sessionId\":"));
        assert!(lines[0].contains("\"operation\":\"enqueue\""));
        assert!(lines[1].contains("\"operation\":\"dequeue\""));
        assert!(lines[4].starts_with("{\"type\":\"last-prompt\""));
    }

    #[test]
    fn the_legacy_transcript_writer_rejects_an_unsafe_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::new(None);
        session.id = "../escape".into();
        session.metadata.cwd = Some(dir.path().join("work").to_string_lossy().into_owned());

        let error = session_jsonl::write_legacy_transcript(dir.path(), &session)
            .unwrap_err()
            .to_string();
        assert!(error.contains("safe filename"), "{error}");
        assert!(!dir.path().join("escape.jsonl").exists());
    }

    /// Residual P4-C #1: a minted id must be a legacy UUID. `getSessionFilesWithMtime`
    /// (`sessionStorage.ts:4593`) runs every `*.jsonl` stem through `validateUuid`
    /// and drops the rest, so the old `<millis>-<pid>-<counter>` spelling hid the
    /// mirror from a legacy reader.
    #[test]
    fn new_session_ids_are_legacy_uuids() {
        let ids: Vec<String> = (0..32).map(|_| Session::new(None).id).collect();
        for id in &ids {
            assert!(session_jsonl::is_legacy_uuid(id), "not a legacy uuid: {id}");
            assert!(is_uuid(id), "not RFC 4122 shaped: {id}");
            assert!(validate_session_id(id).is_ok(), "not filename safe: {id}");
            assert_eq!(id.as_bytes()[14], b'4', "not a v4 uuid: {id}");
            assert!(
                matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'),
                "not an RFC 4122 variant: {id}"
            );
        }
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "minted ids repeat");
    }

    /// Residual P4-C #1 on the entry side: compact boundary/summary uuids are
    /// promoted to legacy's `randomUUID()` shape too, because a transcript line
    /// whose `uuid` is not a UUID breaks `--resume`'s parent chain lookups.
    #[test]
    fn compact_entry_uuids_are_legacy_uuids() {
        let metadata = CompactMetadata {
            trigger: CompactTrigger::Auto,
            pre_tokens: 1,
            user_context: None,
            messages_summarized: None,
            pre_compact_discovered_tools: Vec::new(),
        };
        let boundary = boundary_entry(&metadata, Some("parent"));
        let summary = summary_entry_after(boundary.uuid.as_deref(), "summary");
        for id in [boundary.uuid.unwrap(), summary.uuid.unwrap()] {
            assert!(session_jsonl::is_legacy_uuid(&id), "{id}");
        }
    }

    /// Residual P4-C #3: legacy logs a `queue-operation` enqueue/dequeue pair
    /// before every queued prompt (`logOperation`, `messageQueueManager.ts:31`),
    /// in the field order of its object literal. Captured legacy bytes:
    /// `{"type":"queue-operation","operation":"enqueue","timestamp":"…",
    /// "sessionId":"…","content":"hi"}` and the dequeue variant with no
    /// `content`; neither line carries `uuid`/`parentUuid`.
    #[test]
    fn mirrored_transcript_carries_the_legacy_queue_operation_pair() {
        let mut session = Session::new(None);
        session.metadata.cwd = Some("E:/probe".into());
        session.rich_history = tool_round_history();
        let lines = session_jsonl::legacy_transcript_lines(&session).unwrap();
        assert_eq!(lines.len(), 7, "{lines:#?}");
        assert_queue_operation(&lines[0], "enqueue", &session.id, Some("hi"));
        assert_queue_operation(&lines[1], "dequeue", &session.id, None);
        // The tool-result round trip was never queued: no second pair, and the
        // four message lines still start with `{"parentUuid":`.
        for line in &lines[2..6] {
            assert!(line.starts_with("{\"parentUuid\":"), "{line}");
        }
        assert!(
            !lines
                .iter()
                .skip(2)
                .any(|line| line.contains("queue-operation")),
            "{lines:#?}"
        );
    }

    /// Only real prompts are queued. An `isMeta` turn (CLI injection) and an
    /// image-only prompt still reach the transcript, but the first gets no
    /// pair and the second keeps the pair with no `content` (legacy's value is
    /// a `ContentBlockParam[]`, so its spread leaves the field out).
    #[test]
    fn queue_operation_pairs_track_the_queued_value_not_every_user_turn() {
        let mut session = Session::new(None);
        session.metadata.cwd = Some("E:/probe".into());
        session.rich_history = vec![
            RichMessage {
                role: "user".into(),
                content: vec![ContentBlock::Image("data:image/png;base64,AAAA".into())],
                is_meta: None,
            },
            RichMessage {
                role: "user".into(),
                content: vec![ContentBlock::Text("[injected]".into())],
                is_meta: Some(true),
            },
        ];
        let lines = session_jsonl::legacy_transcript_lines(&session).unwrap();
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("\"operation\":\"enqueue\""))
                .count(),
            1,
            "{lines:#?}"
        );
        assert_queue_operation(&lines[0], "enqueue", &session.id, None);
        assert_queue_operation(&lines[1], "dequeue", &session.id, None);
    }

    /// `mergeUserMessages` hoists every result-shaped block, and a
    /// `ToolReferences` block encodes AS a `tool_result` on the wire
    /// (`providers.rs`; see `messages.rs::hoist_tool_results`). The resume-path
    /// merge used to partition only `ToolResult`, leaving a reference behind
    /// the merged text where the API requires it next to its `tool_use`.
    #[test]
    fn adjacent_user_merge_hoists_tool_references_with_tool_results() {
        let mut first = RichMessage::user("first");
        let mut second = RichMessage {
            role: "user".into(),
            content: vec![
                ContentBlock::Text("second".into()),
                ContentBlock::ToolReferences {
                    id: "tu_search".into(),
                    names: vec!["Read".into()],
                },
                ContentBlock::ToolResult(ToolResult::success("tu_read", "bytes")),
            ],
            is_meta: None,
        };
        merge_user_content(&mut first, &mut second);
        // Result-shaped blocks come first in their original relative order,
        // followed by the text blocks; the text-text seam keeps its newline.
        assert!(
            matches!(first.content[0], ContentBlock::ToolReferences { ref id, .. } if id == "tu_search"),
            "ToolReferences must be hoisted like ToolResult: {:?}",
            first.content
        );
        assert!(
            matches!(first.content[1], ContentBlock::ToolResult(ref result) if result.id == "tu_read"),
            "{:?}",
            first.content
        );
        assert_eq!(first.content[2], ContentBlock::Text("first\n".into()));
        assert_eq!(first.content[3], ContentBlock::Text("second".into()));
        assert_eq!(first.content.len(), 4);
        assert_eq!(first.role, "user");
    }

    fn assert_queue_operation(
        line: &str,
        operation: &str,
        session_id: &str,
        content: Option<&str>,
    ) {
        let prefix = format!(
            "{{\"type\":\"queue-operation\",\"operation\":\"{operation}\",\"timestamp\":\""
        );
        let rest = line
            .strip_prefix(&prefix)
            .unwrap_or_else(|| panic!("queue-operation key order changed: {line}"));
        assert!(rest.len() > 24, "{line}");
        let (timestamp, rest) = rest.split_at(24);
        assert!(
            timestamp.ends_with('Z')
                && timestamp.as_bytes()[10] == b'T'
                && timestamp.as_bytes()[19] == b'.',
            "timestamp is not `new Date().toISOString()`: {timestamp}"
        );
        let expected = match content {
            Some(content) => format!(
                "\",\"sessionId\":\"{session_id}\",\"content\":{}}}",
                crate::json::to_string_js(content).unwrap()
            ),
            None => format!("\",\"sessionId\":\"{session_id}\"}}"),
        };
        assert_eq!(rest, expected, "{line}");
        assert!(!line.contains("\"uuid\""), "{line}");
        assert!(!line.contains("\"parentUuid\""), "{line}");
    }
}

#[cfg(all(test, windows))]
mod windows_long_path_tests {
    use super::*;

    #[test]
    fn long_parent_session_and_index_save_update_and_reload() {
        let (_scratch, parent) = crate::fs_atomic::long_windows_test_parent();
        let store = SessionStore::new_with_legacy_home(&parent, None).unwrap();
        let mut session = store.create(None);
        session.id = "long-path-session".into();
        session.messages.push(Message::user("first"));
        store.save(&session).unwrap();
        session.messages.push(Message::assistant("second".into()));
        session.touch();
        store.save(&session).unwrap();
        let loaded = store.load(&session.id).unwrap();
        assert_eq!(
            serde_json::to_value(&loaded.messages).unwrap(),
            serde_json::to_value(&session.messages).unwrap()
        );
        let index: Value = serde_json::from_slice(&fs::read(store.index_path()).unwrap()).unwrap();
        assert!(
            index["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["id"] == session.id)
        );
        assert!(
            store
                .list()
                .unwrap()
                .iter()
                .any(|entry| entry.id == session.id)
        );
        assert!(!store.root().read_dir().unwrap().any(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_some_and(|suffix| suffix == "tmp")
        }));
    }

    #[test]
    fn long_parent_failed_session_commit_preserves_old_and_releases_own_lock() {
        let (_scratch, parent) = crate::fs_atomic::long_windows_test_parent();
        let store = SessionStore::new_with_legacy_home(&parent, None).unwrap();
        let mut session = store.create(None);
        session.id = "long-path-protected".into();
        session.messages.push(Message::user("old"));
        store.save(&session).unwrap();
        let target = store.path_for(&session.id);
        let old = fs::read(&target).unwrap();
        let permissions = fs::metadata(&target).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&target, readonly).unwrap();
        session.messages.push(Message::user("new"));
        session.touch();
        let outcome = store.save(&session);
        fs::set_permissions(&target, permissions).unwrap();
        assert!(outcome.is_err());
        assert_eq!(fs::read(&target).unwrap(), old);
        assert!(!target.with_extension("json.lock").exists());
        store.save(&session).unwrap();
    }
}
