use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
#[cfg(not(windows))]
use fs4::{FileExt, TryLockError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{ContentBlock, Message, RichMessage};
use crate::commit_attribution::AttributionSnapshotMessage;
use crate::provider_types::ApiFormat;
use crate::session_jsonl::{self, EntryKind, LegacySessionFile, LegacyTranscript, TranscriptEntry};
use crate::tools::tool_result_budget::ToolResultReplacementRecord;

const SESSION_VERSION: u32 = 2;
const SESSION_MIRROR_VERSION: u32 = 1;
/// Native sessions can contain large tool and media results, but a malformed
/// session must not make resume/list allocate an unbounded document.
pub const MAX_NATIVE_SESSION_BYTES: u64 = 256 * 1024 * 1024;
/// The list projection is much smaller than a full transcript; this also caps
/// the sidecar before serde builds its entries.
const MAX_SESSION_INDEX_BYTES: u64 = 64 * 1024 * 1024;
/// Session lock payloads are tiny JSON sidecars. Bound corrupt or replaced
/// lock files before parsing or comparing their ownership bytes.
const MAX_SESSION_LOCK_BYTES: u64 = 64 * 1024;

/// Legacy config-home override. `src/utils/envUtils.ts` reads the same variable
/// and falls back to `~/.codeness` in this build.
pub const LEGACY_CONFIG_DIR_ENV: &str = "CLAUDE_CONFIG_DIR";
/// Legacy config home used when `CLAUDE_CONFIG_DIR` is unset.
pub const LEGACY_HOME_DIR_NAME: &str = ".codeness";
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

/// Config home: `CLAUDE_CONFIG_DIR` or `~/.codeness`.
///
/// Port of `getClaudeConfigHomeDir()` (`src/utils/envUtils.ts:7-14`):
/// `(process.env.CLAUDE_CONFIG_DIR ?? join(homedir(), '.codeness')).normalize('NFC')`.
/// The empty-string branch is the one deliberate deviation: legacy's `??`
/// keeps `""` as a config home (an empty path, which `join("", ...)` treats as
/// relative), while this port treats an empty value as unset and falls back
/// to `~/.codeness`. An empty `CLAUDE_CONFIG_DIR` is a hostile no-op that would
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
    /// SHA-256 of every mirror byte at the last successful write. Incremental
    /// saves require this digest; older sessions rebuild the mirror once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_mirror_sha256: Option<String>,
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
        use std::fmt::Write as _;
        let _ = write!(
            base,
            "\n\nIf you need specific details from before compaction (like exact code snippets, error messages, or content you generated), read the full transcript at: {path}"
        );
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
    /// Raw bytes observed when this value was last loaded or saved by a
    /// `SessionStore`. Keeping the revision on the value prevents a later
    /// `load` of the same id from making an older held value appear current.
    #[serde(skip)]
    store_revision: SessionStoreRevision,
}

/// Each cloned value keeps an independent revision slot while sharing the
/// immutable observed bytes. Saving one clone advances only that value's slot.
#[derive(Default)]
struct SessionStoreRevision(std::sync::Mutex<Option<(String, Arc<[u8]>)>>);

impl std::fmt::Debug for SessionStoreRevision {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SessionStoreRevision")
    }
}

impl Clone for SessionStoreRevision {
    fn clone(&self) -> Self {
        Self(std::sync::Mutex::new(
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        ))
    }
}

impl SessionStoreRevision {
    fn get(&self, id: &str) -> Option<Arc<[u8]>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .filter(|(stored_id, _)| stored_id == id)
            .map(|(_, bytes)| Arc::clone(bytes))
    }

    fn set(&self, id: &str, bytes: Vec<u8>) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((id.to_owned(), bytes.into()));
    }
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
            store_revision: SessionStoreRevision::default(),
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
            store_revision: SessionStoreRevision::default(),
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
        if request.iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
        }) {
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
        summary_message
            .content
            .extend(crate::instruction_context::compaction_attachments(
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
                summary_message
                    .content
                    .extend(crate::instruction_context::compaction_attachments(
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
                summary_message
                    .content
                    .extend(crate::instruction_context::compaction_attachments(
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
    // Resolve the configured global home, defaulting to `~/.codeness`.
    // `MemoryDetectionEnv::config_dir` uses the same root for session-memory
    // classification; no former-brand directory is consulted.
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
        // fork's config home is `.codeness` — a restored-tree artifact, kept as a field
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
    if rich.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
    }) {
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
    let native = rich.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
    });
    if native
        && (requested_provider != ApiFormat::OpenaiResponses
            || saved_provider != Some(ApiFormat::OpenaiResponses))
    {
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

/// Persisted verbatim alongside the withheld assistant reply. Older native
/// sessions tagged only the reminder, so this string is also a replay marker.
pub(crate) const VERIFICATION_REMINDER: &str = "You edited files this turn but have not verified the edits since the last change (no test run, build, or LSP diagnostics check followed them). Before reporting completion, verify: run the relevant tests/build for the touched code, or check diagnostics. If verification is impossible here, say so explicitly in your final answer.";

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
            if message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
            {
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
fn filter_assistant_messages_for_resume(
    history: &[RichMessage],
    joined_prompts: &[usize],
) -> Vec<RichMessage> {
    let mut filtered: Vec<RichMessage> = Vec::with_capacity(history.len());
    let mut joins = joined_prompts.iter().copied().peekable();
    for (index, message) in history.iter().enumerate() {
        if message.role == "assistant"
            && !message.content.is_empty()
            && message.content.iter().all(is_thinking_block)
            && !crate::query_helpers::is_anthropic_recovery_pair(message, history.get(index + 1))
        {
            continue;
        }
        if is_blank_assistant(message) && !is_verification_exchange(history, index) {
            continue;
        }
        let mut message = message.clone();
        if joins.next_if_eq(&index).is_some()
            && let Some(previous) = filtered.last_mut()
        {
            merge_user_content(previous, &mut message);
        } else {
            filtered.push(message);
        }
    }
    filtered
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

fn is_blank_assistant(message: &RichMessage) -> bool {
    message.role == "assistant"
        && (message.content.is_empty()
            || message
                .content
                .iter()
                .all(|block| matches!(block, ContentBlock::Text(text) if text.trim().is_empty())))
}

/// Join two prompts only when the discarded blanks are also the entire gap in
/// rich history. A tool round in that gap belongs before the second prompt.
/// Return the corresponding rich row indices so both filters make one decision.
fn filter_whitespace_only_text_messages(
    messages: &[Message],
    history: &[RichMessage],
) -> (Vec<Message>, Vec<usize>) {
    let mut filtered: Vec<Message> = Vec::with_capacity(messages.len());
    let mut joined_prompts = Vec::new();
    let offsets =
        std::cell::LazyCell::new(|| history_alignment_allow_trailing_internal(messages, history));
    let mut last_visible = None;
    for (index, message) in messages.iter().enumerate() {
        if message.role == "assistant" && message.content.trim().is_empty() {
            // Remove an empty transcript row only when its projected rich row
            // is the same inert blank. A reasoning-only Responses row can
            // project to whitespace while still carrying native replay state.
            let blank_rich_row = offsets.as_ref().and_then(|boundaries| {
                let end = *boundaries.get(index + 1)?;
                let row = end.checked_sub(1)?;
                history.get(row).filter(|message| {
                    is_blank_assistant(message) && !is_verification_exchange(history, row)
                })
            });
            if blank_rich_row.is_some() {
                continue;
            }
        }
        if let Some(before) = last_visible.replace(index)
            && before + 1 < index
            && message.role == "user"
            && message.content != crate::bridge_init::INTERRUPT_MESSAGE
            && let Some(previous) = filtered.last_mut()
            && previous.role == "user"
            && let Some(boundaries) = offsets.as_ref()
        {
            let left = boundaries[before + 1] - 1;
            let right = boundaries[index + 1] - 1;
            if [left, right].into_iter().all(|row| {
                history[row].is_meta != Some(true)
                    && matches!(history[row].content.as_slice(), [ContentBlock::Text(_)])
            }) && history[left + 1..right].iter().all(is_blank_assistant)
            {
                joined_prompts.push(right);
                previous.content.push('\n');
                previous.content.push_str(&message.content);
                continue;
            }
        }
        filtered.push(message.clone());
    }
    (filtered, joined_prompts)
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
            if rich_text(last) == crate::bridge_init::INTERRUPT_MESSAGE {
                return TurnInterruptionState::InterruptedTurn;
            }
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
    let (mut messages, joined_prompts) = filter_whitespace_only_text_messages(messages, &history);
    history = filter_assistant_messages_for_resume(&history, &joined_prompts);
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

/// Apply the current turn's preferences to the provider copy. Earlier turns
/// can carry CLI-generated guidance even when this turn no longer adds it.
pub(crate) fn provider_history_for_request(
    history: &[RichMessage],
    skill_available: bool,
    skip_verification: bool,
) -> Vec<RichMessage> {
    let mut request = Vec::with_capacity(history.len());
    for (index, message) in history.iter().enumerate() {
        let reminder = meta_user_text(message);
        if skip_verification
            && (reminder == Some(VERIFICATION_REMINDER) || is_verification_exchange(history, index))
        {
            continue;
        }
        if !skill_available
            && reminder.is_some_and(|text| text.starts_with(SKILL_LISTING_REMINDER_PREFIX))
        {
            continue;
        }
        // A local-command display prefix must never discard mixed user turns
        // containing a tool result, image or instruction beside the text.
        if message
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::Text(_)))
            && is_local_command_display(message)
        {
            continue;
        }
        request.push(message.clone());
    }
    request
}

fn meta_user_text(message: &RichMessage) -> Option<&str> {
    match message.content.as_slice() {
        [ContentBlock::Text(text)] if message.role == "user" && message.is_meta == Some(true) => {
            Some(text)
        }
        _ => None,
    }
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

/// A withheld answer and the CLI's verification request belong to the same
/// tool round. Both rows are replayed, but neither owns the final text answer.
fn is_verification_exchange(rich: &[RichMessage], index: usize) -> bool {
    let reply = &rich[index];
    let explicitly_meta = reply.is_meta == Some(true);
    if reply.role != "assistant"
        || rich.get(index + 1).and_then(meta_user_text) != Some(VERIFICATION_REMINDER)
        || (reply.content.is_empty() && !explicitly_meta)
        || !reply.content.iter().all(|block| {
            matches!(
                block,
                ContentBlock::Text(_) | ContentBlock::ResponsesReasoning(_)
            ) || is_thinking_block(block)
        })
    {
        return false;
    }
    if let Some(marked) = reply.is_meta {
        return marked;
    }
    // Only recover an unmarked legacy reply inside a tool round.
    rich[..index]
        .iter()
        .rev()
        .find(|row| row.is_meta != Some(true))
        .is_some_and(|row| {
            row.role == "user"
                && row
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolResult(_)))
        })
}

fn history_alignment_inner(
    messages: &[Message],
    rich: &[RichMessage],
    allow_trailing_internal: bool,
) -> Option<Vec<usize>> {
    // Native sessions omit tool-call descriptions while legacy JSONL includes
    // them. A resumed import can contain both projections, in that order only
    // from a legacy prefix to a native suffix.
    if let Some(offsets) = align_projected_turns(messages, rich, allow_trailing_internal, 0) {
        return Some(offsets);
    }
    // Some older JSONL writers projected plain assistant replies marked isMeta.
    // Try the complete legacy projection before inferring a mixed boundary.
    if let Some(offsets) =
        align_projected_turns(messages, rich, allow_trailing_internal, rich.len())
    {
        return Some(offsets);
    }
    let mixed = |visible_meta: bool| {
        let mut projected = messages
            .iter()
            .filter(|message| message.role == "assistant" && !message.content.is_empty())
            .count();
        let mut descriptions = Vec::new();
        for (index, entry) in rich.iter().enumerate() {
            if entry.role != "assistant" {
                continue;
            }
            // A withheld verification draft is an internal assistant event,
            // even when it is empty or marked meta. Count it as a projection
            // boundary so a legacy prefix followed by a native tool round does
            // not make the following call description look like a visible
            // answer. The exact reminder and role checks live in the helper.
            if is_verification_exchange(rich, index) {
                descriptions.push(index);
                continue;
            }
            if !visible_meta && entry.is_meta == Some(true) {
                continue;
            }
            if !entry
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text(text) if !text.is_empty()))
            {
                continue;
            }
            if entry
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse(_)))
            {
                descriptions.push(index);
            } else {
                projected = projected.checked_sub(1)?;
            }
        }
        // Ordinary assistant answers consume one text row each. The remainder
        // uniquely fixes the number of projected descriptions, even if all
        // descriptions and answers have identical text. Never switch projection
        // inside a tool sequence: require a completed answer and a new prompt.
        let &last = descriptions.get(projected.checked_sub(1)?)?;
        let end = if let Some(&first_hidden) = descriptions.get(projected) {
            let mut between = rich[last + 1..first_hidden].iter().filter(|entry| {
                !is_local_command_display(entry)
                    && (entry.is_meta != Some(true) || (visible_meta && entry.role == "assistant"))
            });
            between.find(|entry| {
                entry.role == "assistant"
                    && entry
                        .content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::Text(text) if !text.is_empty()))
            })?;
            between.find(|entry| {
                entry.role == "user" && matches!(entry.content.first(), Some(ContentBlock::Text(_)))
            })?;
            first_hidden
        } else {
            rich.len()
        };
        align_projected_turns(messages, rich, allow_trailing_internal, end)
    };
    mixed(false).or_else(|| mixed(true))
}

fn align_projected_turns(
    messages: &[Message],
    rich: &[RichMessage],
    allow_trailing_internal: bool,
    project_assistant_before: usize,
) -> Option<Vec<usize>> {
    let mut mixed_tool_turn = false;
    let mut offsets = vec![0];
    let mut cursor = 0;
    let mut pending_tool_ids: Vec<&str> = Vec::new();
    for message in messages {
        let mut matched = false;
        let mut continued_text = String::new();
        while let Some(entry) = rich.get(cursor) {
            // Match the exchange before comparing prose: the final answer can
            // have exactly the same text as the withheld one. A legacy import
            // that projected both rows can still use the full projection pass.
            if offsets.len() > 1
                && pending_tool_ids.is_empty()
                && cursor >= project_assistant_before
                && is_verification_exchange(rich, cursor)
            {
                continued_text.clear();
                cursor += 2;
                continue;
            }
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
                && (visible_text == message.content
                    || (entry.role == "assistant"
                        && !continued_text.is_empty()
                        && message.content.strip_prefix(continued_text.as_str())
                            == Some(visible_text.as_str())))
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
                && entry.role == "user"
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
                && (entry
                    .content
                    .iter()
                    .all(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
                    || crate::query_helpers::is_anthropic_recovery_pair(
                        entry,
                        rich.get(cursor + 1),
                    ))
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
            let projects_text = !visible_text.is_empty()
                && (entry.role == "user" || cursor < project_assistant_before);
            if projects_text && (entry.role != message.role || visible_text != message.content) {
                return None;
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
                // Project marked continuation fragments into the one visible
                // answer while preserving provider order around tool receipts.
                if entry.is_meta == Some(true) && !projects_text {
                    continued_text.push_str(&visible_text);
                }
                pending_tool_ids = entry
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolUse(call)
                            if !call.id.trim().is_empty() && !call.name.trim().is_empty() =>
                        {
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
            } else if entry.role == "user" && !pending_tool_ids.is_empty() {
                for block in &entry.content {
                    let result_id = match block {
                        ContentBlock::ToolResult(result) => &result.id,
                        ContentBlock::ToolReferences { id, .. } => id,
                        ContentBlock::InstructionAttachment { path, .. } if !path.is_empty() => {
                            continue;
                        }
                        // Result blocks and references must precede the user's prose.
                        ContentBlock::Text(_) if projects_text && pending_tool_ids.is_empty() => {
                            continue;
                        }
                        _ => return None,
                    };
                    let Some(index) = pending_tool_ids.iter().position(|id| *id == result_id)
                    else {
                        return None;
                    };
                    pending_tool_ids.remove(index);
                }
                if !pending_tool_ids.is_empty() {
                    return None;
                }
                cursor += 1;
            } else {
                return None;
            }
            if projects_text {
                mixed_tool_turn = true;
                offsets.push(cursor);
                matched = true;
                break;
            }
        }
        if !matched {
            return None;
        }
    }
    // A projected call can be the last visible row. Validate its result too,
    // including global ID uniqueness, before allowing a trailing internal turn.
    if mixed_tool_turn {
        let end = cursor + usize::from(!pending_tool_ids.is_empty());
        if !crate::tool_pairing::is_tool_result_pairing_valid(rich.get(..end)?) {
            return None;
        }
    }
    if cursor == rich.len() && pending_tool_ids.is_empty() {
        return Some(offsets);
    }
    if allow_trailing_internal
        && rich.get(cursor..).is_some_and(|rest| {
            !rest.is_empty()
                && rest.iter().enumerate().all(|(index, entry)| {
                    is_internal_trailing_entry(entry)
                        || is_verification_exchange(rich, cursor + index)
                        || (index > 0 && is_verification_exchange(rich, cursor + index - 1))
                        || (index > 0
                            && crate::query_helpers::is_anthropic_recovery_pair(
                                &rest[index - 1],
                                Some(entry),
                            ))
                })
        })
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
/// Each lookup checks both the session bytes and the cached projection. Damage
/// to a cached name or cwd can otherwise hide a perfectly readable session.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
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
    /// Older entries lack this checksum and are rebuilt once on discovery.
    pub projection_checksum: Option<u64>,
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
    /// Read failures observed by the most recent discovery operation
    /// (`latest_matching`, `list`, `search`). Kept so callers can surface
    /// corruption without changing those methods' long-standing return types.
    read_errors: std::sync::Mutex<Vec<SessionReadError>>,
    #[cfg(test)]
    before_latest_read: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Clone)]
pub struct SessionLocator {
    current: std::sync::Arc<SessionStore>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionLocator {
    pub fn new(config_dir: impl Into<PathBuf>) -> Result<Self> {
        Ok(Self {
            current: std::sync::Arc::new(SessionStore::new(config_dir)?),
        })
    }

    pub fn create(&self, name: Option<String>) -> Result<Session> {
        self.save_new(self.current.create(name))
    }

    /// Create a fresh destination for a caller-supplied id. A new session has
    /// no observed revision, so save checks for conflicts under the session
    /// lock and publishes with `persist_noclobber`.
    pub fn create_with_id(&self, id: &str) -> Result<Session> {
        validate_session_id(id)?;
        let mut session = Session::new(None);
        session.id = id.to_owned();
        self.save_new(session)
    }

    fn save_new(&self, mut session: Session) -> Result<Session> {
        // Record the branch once, at creation, exactly like legacy's
        // `gitBranch` (`LogSelector.tsx:380-399` reads it back later).
        session.metadata.git_branch = std::env::current_dir()
            .ok()
            .and_then(|cwd| current_git_branch(&cwd));
        self.current.save(&session)?;
        Ok(session)
    }

    /// Load only Rust-native JSON. Former-brand state is never probed here.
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
            self.create_with_id(id)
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
    /// sees that this does not is a not-yet-imported source transcript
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
        Ok(Self::first_legacy_conversation(
            self.list_legacy_for_cwd(cwd)?,
        ))
    }

    fn first_legacy_conversation(mut files: Vec<LegacySessionFile>) -> Option<LegacySessionFile> {
        // A startup save also mirrors a single last-prompt row. Importing it
        // would fail before an older legacy conversation could be considered.
        // Only probe files small enough to be that row, and parse the entire
        // document so a real conversation ending in the same row survives.
        const MAX_PLACEHOLDER_BYTES: u64 = 256;
        files.retain(|file| {
            if file.size > MAX_PLACEHOLDER_BYTES {
                return true;
            }
            let Ok(bytes) =
                read_bounded_document(&file.path, MAX_PLACEHOLDER_BYTES, "legacy mirror")
            else {
                return true;
            };
            !serde_json::from_slice::<Value>(&bytes).is_ok_and(|row| {
                row["type"] == "last-prompt"
                    && row["sessionId"] == file.session_id.as_str()
                    && row["prompt"] == "No prompt"
            })
        });
        session_jsonl::first_listable_session(files)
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
/// otherwise `~/.codeness` — which is the resolution this build's
/// `getProjectsDir()` uses (`src/utils/envUtils.ts:7-14`). Under `cfg(test)` the
/// mirror is off unless `CODENESS_MIRROR_LEGACY_SESSION=1`: a unit test that
/// saves a session must not write into the developer's real `~/.codeness`.
fn default_legacy_mirror_home() -> Option<PathBuf> {
    legacy_config_home().ok()
}

/// A busy reader must not strand a copy of session data under a temporary
/// name. On Windows reserve DELETE access at creation, so these files can
/// only be opened by a reader that allows cleanup and rename.
fn new_session_temp(parent: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const GENERIC_READ_WRITE_DELETE: u32 = 0xc001_0000;
        const FILE_SHARE_DELETE: u32 = 4;
        tempfile::Builder::new().make_in(parent, |path| {
            fs::File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .access_mode(GENERIC_READ_WRITE_DELETE)
                .share_mode(FILE_SHARE_DELETE)
                .open(path)
        })
    }
    #[cfg(not(windows))]
    tempfile::NamedTempFile::new_in(parent)
}

/// Rewinds also require an exclusive Windows handle before staging worktree
/// changes. Every update verifies the exact revision just before publication.
fn check_session_destination(path: &Path, previous: Option<&[u8]>, rewind: bool) -> Result<()> {
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(windows)]
    if rewind {
        use std::os::windows::fs::OpenOptionsExt;
        const GENERIC_READ: u32 = 0x8000_0000;
        const DELETE: u32 = 0x0001_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("could not recheck session {}", path.display()))?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || (rewind && metadata.permissions().readonly())
        || fs::symlink_metadata(path)?.is_symlink()
    {
        bail!("could not replace protected session {}", path.display());
    }
    if let Some(previous) = previous {
        let mut buffer = [0u8; 8192];
        for chunk in previous.chunks(buffer.len()) {
            let bytes = &mut buffer[..chunk.len()];
            file.read_exact(bytes)
                .with_context(|| format!("could not recheck session {}", path.display()))?;
            if bytes != chunk {
                bail!("session changed on disk during save: {}", path.display());
            }
        }
        if file.read(&mut buffer[..1])? != 0 {
            bail!("session changed on disk during save: {}", path.display());
        }
    }
    Ok(())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionStore {
    pub fn new(config_dir: impl Into<PathBuf>) -> Result<Self> {
        Self::new_with_legacy_home(config_dir.into(), default_legacy_mirror_home())
    }

    /// Construct a store with an explicit mirror destination.
    ///
    /// Runtime callers use [`SessionStore::new`], which resolves the legacy
    /// config home (`CLAUDE_CONFIG_DIR` or `~/.codeness`). Tests pass a temp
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
            read_errors: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            before_latest_read: std::sync::Mutex::new(None),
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
        session.store_revision.set(id, contents);
        Ok(session)
    }

    fn read_session(&self, id: &str) -> Result<(Session, Vec<u8>)> {
        let path = self.resolve_path(id)?;
        self.ensure_regular_session_file(&path)?;
        let contents = read_bounded_document(&path, MAX_NATIVE_SESSION_BYTES, "Rust session")?;
        let session = Self::parse_session(id, &path, &contents)?;
        Ok((session, contents))
    }

    fn parse_session(id: &str, path: &Path, contents: &[u8]) -> Result<Session> {
        let contents = std::str::from_utf8(contents)
            .with_context(|| format!("Rust session {} is not valid UTF-8", path.display()))?;
        // A UTF-8 BOM (PowerShell-edited session file) is stripped before
        // parsing, as config reads do; the raw bytes (BOM included) are
        // still what the per-value revision stores for the stale-write check.
        let stripped = contents.strip_prefix('\u{feff}').unwrap_or(contents);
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
        Ok(session)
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
        existing.store_revision.set(&existing.id, contents);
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

    /// Find the latest conversation, skipping startup records that have no
    /// history yet. Exact cwd ownership prevents a newer session in a sibling
    /// project from becoming this project's --continue target. Legacy no-cwd
    /// records require explicit resume. The explicit resume mount applies
    /// [`Session::restore_worktree_for_resume`] after loading the session.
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
        let mut latest: Option<Session> = None;
        for candidate in candidates {
            #[cfg(test)]
            if let Some(before_read) = self
                .before_latest_read
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            {
                before_read();
            }
            match self.read_latest_candidate(&candidate) {
                Ok((mut session, contents)) => {
                    if let Some(directory) = cwd {
                        if !session.metadata.cwd.as_deref().is_some_and(|stored| {
                            same_working_directory(Path::new(stored), directory)
                        }) {
                            continue;
                        }
                        // Startup saves a placeholder before the first turn. Check
                        // the loaded body because it can change after the scan.
                        // Local commands and interrupted tools can be rich-only.
                        if session.messages.is_empty()
                            && session.rich_history.is_empty()
                            && session.transcript_messages().next().is_none()
                        {
                            continue;
                        }
                    }
                    let is_newer = latest.as_ref().is_none_or(|previous| {
                        session
                            .updated_at
                            .cmp(&previous.updated_at)
                            .then_with(|| {
                                normalized_session_cwd(&session)
                                    .cmp(&normalized_session_cwd(previous))
                            })
                            .then_with(|| session.id.cmp(&previous.id))
                            .is_gt()
                    });
                    if is_newer {
                        Self::reconcile_loaded_history(&mut session);
                        session.store_revision.set(&session.id, contents);
                        latest = Some(session);
                    }
                }
                Err(error) => errors.push(SessionReadError::new(
                    &candidate.id,
                    &self.path_for(&candidate.id),
                    &error,
                )),
            }
        }
        self.record_read_errors(errors.clone());
        if latest.is_some() {
            return Ok(latest);
        }
        if cwd.is_none()
            && let Some(error) = errors.last()
        {
            return Err(anyhow::anyhow!(error.to_string())
                .context("no valid Rust-native session was found"));
        }
        Ok(None)
    }

    pub fn save(&self, session: &Session) -> Result<()> {
        self.save_with_max_bytes(session, MAX_NATIVE_SESSION_BYTES)
    }

    fn save_with_max_bytes(&self, session: &Session, max_bytes: u64) -> Result<()> {
        let commit = self.prepare_save(session, max_bytes, false)?;
        commit()
    }

    /// Validate and stage the proposed session before changing any working file.
    /// The returned commit holds the session lock until publication or cancellation.
    pub(crate) fn prepare_rewind<'a>(
        &'a self,
        session: &'a Session,
    ) -> Result<impl FnOnce() -> Result<()> + 'a> {
        self.prepare_save(session, MAX_NATIVE_SESSION_BYTES, true)
    }

    fn prepare_save<'a>(
        &'a self,
        session: &'a Session,
        max_bytes: u64,
        rewind: bool,
    ) -> Result<impl FnOnce() -> Result<()> + 'a> {
        validate_session_id(&session.id)?;
        if !self.root.exists() {
            fs::create_dir_all(&self.root).with_context(|| {
                format!("could not create session directory {}", self.root.display())
            })?;
        }
        let path = self.path_for(&session.id);
        let lock = SessionFileLock::acquire(&path)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => self.ensure_regular_session_file(&path)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("could not stat {}", path.display()));
            }
        }
        let existing = match read_bounded_document(&path, max_bytes, "Rust session") {
            Ok(bytes) => Some(bytes),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|inner| inner.kind() == std::io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", path.display()));
            }
        };
        if let Some(previous) = session.store_revision.get(&session.id) {
            if existing.as_deref() != Some(previous.as_ref()) {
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
        if rewind && existing.is_some() {
            check_session_destination(&path, None, true)?;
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
        if let Some(saved) = existing.as_deref().and_then(Self::persisted_mirror_state) {
            consistent.metadata.legacy_mirror_lines = saved.legacy_mirror_lines;
            consistent.metadata.legacy_mirror_last_uuid = saved.legacy_mirror_last_uuid;
            consistent.metadata.legacy_mirror_source_messages = saved.legacy_mirror_source_messages;
            consistent.metadata.legacy_mirror_sha256 = saved.legacy_mirror_sha256;
        }
        // A mirrored legacy transcript is a side effect, so reject an already
        // oversized native snapshot before touching it. Mirror bookkeeping adds
        // only fixed-size counters, UUIDs and a digest; leave a small reserve so
        // the final checked encoding still fits after those fields are filled.
        if self.legacy_home.is_some() && consistent.metadata.migration_source.is_none() {
            let preflight_limit = max_bytes.saturating_sub(4096);
            count_session_bytes(&consistent, preflight_limit)?;
        }
        // Lock order: native session, mirror and (for rewind) file history.
        // A fork or rewind must stage a complete snapshot. Publishing even a
        // partial mirror early would allow resuming a failed native commit.
        let mut pending_mirror = None;
        if consistent.metadata.migration_source.is_none()
            && let Some(home) = &self.legacy_home
        {
            let allow_append = !rewind && existing.is_some();
            match session_jsonl::prepare_legacy_transcript(home, &consistent, allow_append) {
                Ok((outcome, pending)) => {
                    pending_mirror = Some(pending);
                    consistent.metadata.legacy_mirror_version = Some(SESSION_MIRROR_VERSION);
                    consistent.metadata.legacy_mirror_lines = Some(outcome.line_count);
                    consistent.metadata.legacy_mirror_last_uuid = outcome.last_uuid.clone();
                    consistent.metadata.legacy_mirror_source_messages =
                        Some(outcome.source_messages);
                    consistent.metadata.legacy_mirror_sha256 = Some(outcome.content_sha256.clone());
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
        // the single commit step — the shape `codeness_config.rs:247-274` already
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
        let bytes = serialize_session_bounded(&consistent, max_bytes)?;
        let mut temporary = new_session_temp(parent).with_context(|| {
            format!("could not create a temporary file in {}", parent.display())
        })?;
        // Carry the destination's mode across the commit, exactly as
        // `codeness_config.rs:253-257`: `NamedTempFile` creates at 0o600 on unix, so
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
        Ok(move || {
            let _lock = lock;
            if let Some(previous) = &existing {
                // External editors can change the file while the mirror is staged.
                check_session_destination(&destination, Some(previous), rewind)?;
            }
            let published = if existing.is_none() {
                temporary.persist_noclobber(&destination)
            } else {
                temporary.persist(&destination)
            };
            published
                .map_err(|error| error.error)
                .with_context(|| format!("could not commit session {}", path.display()))?;
            // All remaining maintenance is best effort. A committed native session
            // is authoritative for both the mirror and the index.
            if let Some(pending) = pending_mirror
                && let Err(error) = pending.publish()
            {
                eprintln!(
                    "codeness: could not publish the legacy session transcript for {}: {error:#}",
                    consistent.id
                );
            }
            if let Err(error) = self.update_index_after_save(&consistent, &bytes, &path) {
                // The index is a cache; a failed update must never fail a save.
                eprintln!(
                    "codeness: could not update the session index after saving {}: {error:#}",
                    consistent.id
                );
            }
            session.store_revision.set(&session.id, bytes);
            Ok(())
        })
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
                    session.store_revision.set(&session.id, contents);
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
        self.read_errors
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn record_read_errors(&self, errors: Vec<SessionReadError>) {
        *self
            .read_errors
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = errors;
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
    /// Every file's content hash decides whether the projection can be kept
    /// with a new stamp or must be re-derived. Size and mtime alone cannot
    /// detect an editor that preserves both. A corrupt or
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
        let row_count = index.entries.len();
        let mut map: HashMap<String, SessionIndexEntry> = index
            .entries
            .into_iter()
            .map(|entry| (entry.id.clone(), entry))
            .collect();
        changed |= row_count != map.len();
        let mut errors = Vec::new();
        let mut seen = HashSet::new();
        for (id, path) in self.session_files()? {
            seen.insert(id.clone());
            let (size, modified_millis, modified_nanos) = match file_stamp(&path) {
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
            let previous = map.remove(&id);
            match self.rebuild_index_entry(
                &id,
                size,
                modified_millis,
                modified_nanos,
                previous.clone(),
            ) {
                Ok(entry) => {
                    changed |= previous.as_ref() != Some(&entry);
                    map.insert(id, entry);
                }
                Err(error) => {
                    changed = true;
                    errors.push(SessionReadError::new(&id, &path, &error));
                }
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

    /// Refresh one entry, hashing unchanged bodies without deserializing them.
    ///
    /// A prior entry with the same content hash only needs its stamp refreshed;
    /// that path is what keeps an atomic rewrite that preserved the bytes from
    /// dropping a warm projection. Everything else is re-derived.
    fn rebuild_index_entry(
        &self,
        id: &str,
        file_size: u64,
        modified_millis: u64,
        modified_nanos: u64,
        previous: Option<SessionIndexEntry>,
    ) -> Result<SessionIndexEntry> {
        let path = self.resolve_path(id)?;
        self.ensure_regular_session_file(&path)?;
        let contents = read_bounded_document(&path, MAX_NATIVE_SESSION_BYTES, "Rust session")?;
        let hash = content_fingerprint(&contents);
        if let Some(mut entry) = previous
            && entry.version == SESSION_INDEX_VERSION
            && entry.content_hash == hash
            && entry.refresh_projection_checksum()
        {
            if (entry.file_size, entry.file_mtime_ms, entry.file_mtime_ns)
                != (file_size, modified_millis, modified_nanos)
            {
                entry.file_size = file_size;
                entry.file_mtime_ms = modified_millis;
                entry.file_mtime_ns = modified_nanos;
                entry.refresh_projection_checksum();
            }
            return Ok(entry);
        }
        // Reuse the fingerprinted bytes on a cache miss. Reopening the path
        // could read a different revision and retain two full documents.
        let mut session = Self::parse_session(id, &path, &contents)?;
        drop(contents);
        Self::reconcile_loaded_history(&mut session);
        Ok(SessionIndexEntry::from_session(
            id,
            &session,
            file_size,
            modified_millis,
            modified_nanos,
            hash,
        ))
    }

    /// A writer can replace a candidate after the index scan, even with the
    /// same stamp. On a cache hit the recheck also supplies the loaded body
    /// and the exact revision used for stale-write detection.
    fn read_latest_candidate(&self, entry: &SessionIndexEntry) -> Result<(Session, Vec<u8>)> {
        // Resolve through the id validator: a hand-edited index must not get a
        // stat of a path outside the session root.
        let path = self.resolve_path(&entry.id)?;
        let (size, modified_millis, modified_nanos) = file_stamp(&path)
            .with_context(|| format!("could not stat Rust session {}", path.display()))?;
        let (mut session, contents) = self.read_session(&entry.id)?;
        let hash = content_fingerprint(&contents);
        if hash == entry.content_hash
            && (size, modified_millis, modified_nanos)
                == (entry.file_size, entry.file_mtime_ms, entry.file_mtime_ns)
        {
            return Ok((session, contents));
        }

        drop(contents);
        Self::reconcile_loaded_history(&mut session);
        let repaired = SessionIndexEntry::from_session(
            &entry.id,
            &session,
            size,
            modified_millis,
            modified_nanos,
            hash,
        );
        drop(session);
        if let Err(error) = self.store_index_entry(&repaired) {
            eprintln!(
                "codeness: could not repair the session index entry for {}: {error:#}",
                entry.id
            );
        }
        // Repair can wait for the index lock. Observe any replacement that
        // happened while waiting before ranking this candidate.
        self.read_session(&entry.id)
    }

    fn load_index(&self) -> (SessionIndex, bool) {
        let empty = || SessionIndex {
            version: SESSION_INDEX_VERSION,
            entries: Vec::new(),
        };
        let Ok(bytes) = read_bounded_document(
            &self.index_path(),
            MAX_SESSION_INDEX_BYTES,
            "Rust session index",
        ) else {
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
        self.write_index_locked_with_max_bytes(map, MAX_SESSION_INDEX_BYTES)
    }

    fn write_index_locked_with_max_bytes(
        &self,
        map: &HashMap<String, SessionIndexEntry>,
        max_bytes: u64,
    ) -> Result<()> {
        let mut entries: Vec<SessionIndexEntry> = map.values().cloned().collect();
        entries.sort_by(|left, right| left.id.cmp(&right.id));
        let index = SessionIndex {
            version: SESSION_INDEX_VERSION,
            entries,
        };
        let bytes = serialize_json_bounded(&index, max_bytes, "Rust session index")?;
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
        let (size, modified_millis, modified_nanos) = self.committed_session_stamp(path, bytes)?;
        let entry = SessionIndexEntry::from_session(
            &session.id,
            session,
            size,
            modified_millis,
            modified_nanos,
            content_fingerprint(bytes),
        );
        self.store_index_entry(&entry)
    }

    fn committed_session_stamp(&self, path: &Path, bytes: &[u8]) -> Result<(u64, u64, u64)> {
        self.ensure_regular_session_file(path)?;
        let (size, modified_millis, modified_nanos) =
            file_stamp(path).with_context(|| format!("could not stat {}", path.display()))?;
        if size != bytes.len() as u64 {
            bail!(
                "session {} was not committed completely: {} bytes on disk, {} bytes written",
                path.display(),
                size,
                bytes.len()
            );
        }
        Ok((size, modified_millis, modified_nanos))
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
    fn persisted_mirror_state(bytes: &[u8]) -> Option<SessionMetadata> {
        // Skip the potentially large message histories and transcript while
        // reading the mirror counters from the last committed snapshot.
        #[derive(Deserialize)]
        struct SavedMetadata {
            metadata: SessionMetadata,
        }
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        let SavedMetadata { metadata } = serde_json::from_slice(bytes).ok()?;
        // A previous writer flattened tool results and unsigned reasoning.
        // Rebuild that mirror once from the native rich history before appending.
        if metadata.legacy_mirror_version != Some(SESSION_MIRROR_VERSION) {
            return Some(SessionMetadata::default());
        }
        Some(metadata)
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
/// A stable, persistent sidecar lock serializes Unix lock-file transitions.
/// It is intentionally never unlinked: removing it would let waiters lock
/// different inode generations and both believe they own the guard.
#[cfg(not(windows))]
const SESSION_LOCK_GUARD_WAIT: Duration = Duration::from_secs(2);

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

/// Acquire a stable Unix-only guard around `SessionFileLock` pathname
/// transitions and shared stale-reclaim operations. The persistent sibling
/// guard coordinates code paths that call this helper; older binaries and
/// other direct lock-file creators do not take it, so this is not cross-version
/// or cross-implementation synchronization.
#[cfg(not(windows))]
fn acquire_session_lock_transition_guard(locked: &Path) -> Result<fs::File> {
    acquire_session_lock_transition_guard_within(locked, SESSION_LOCK_GUARD_WAIT)
}

#[cfg(not(windows))]
fn acquire_session_lock_transition_guard_within(
    locked: &Path,
    timeout: Duration,
) -> Result<fs::File> {
    let mut guard_name = locked
        .file_name()
        .context("lock path has no file name")?
        .to_os_string();
    guard_name.push(".guard");
    let guard_path = locked.with_file_name(guard_name);
    let parent = guard_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("could not create lock guard directory {}", parent.display()))?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&guard_path)
        .with_context(|| format!("could not open lock guard {}", guard_path.display()))?;
    let start = Instant::now();
    loop {
        match FileExt::try_lock(&file) {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if start.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => {
                bail!("timed out waiting for lock guard {}", guard_path.display())
            }
            Err(error) => {
                return Err(error).context("could not lock session lock transition guard");
            }
        }
    }
}

fn read_session_lock_payload(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_SESSION_LOCK_BYTES {
        return None;
    }
    read_session_lock_payload_from_reader(file, metadata.len(), MAX_SESSION_LOCK_BYTES)
}

fn read_session_lock_payload_from_reader(
    mut reader: impl Read,
    initial_len: u64,
    max_bytes: u64,
) -> Option<String> {
    if initial_len > max_bytes {
        return None;
    }
    let mut bytes = Vec::with_capacity(usize::try_from(initial_len).unwrap_or(0));
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod session_lock_read_bounds_tests {
    use super::{
        MAX_SESSION_LOCK_BYTES, read_session_lock_payload, read_session_lock_payload_from_reader,
    };
    use std::io::{self, Cursor, Read};

    struct CountingReader {
        remaining: usize,
        bytes_read: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(buffer.len());
            buffer[..count].fill(b'x');
            self.remaining -= count;
            self.bytes_read += count;
            Ok(count)
        }
    }

    #[test]
    fn session_lock_reader_accepts_exact_limit_and_rejects_one_byte_over() {
        let directory = tempfile::tempdir().expect("session lock directory");
        let path = directory.path().join("session.json.lock");
        std::fs::write(&path, vec![b'x'; MAX_SESSION_LOCK_BYTES as usize])
            .expect("write exact-limit lock file");
        let exact = read_session_lock_payload(&path).expect("exact-limit payload is readable");
        assert_eq!(exact.len() as u64, MAX_SESSION_LOCK_BYTES);

        let file = std::fs::File::create(&path).expect("recreate over-limit lock file");
        file.set_len(MAX_SESSION_LOCK_BYTES + 1)
            .expect("expand lock file past the limit");
        assert!(read_session_lock_payload(&path).is_none());
    }

    #[test]
    fn session_lock_reader_stops_at_cap_plus_one_when_metadata_was_stale() {
        let mut reader = CountingReader {
            remaining: 1_000,
            bytes_read: 0,
        };
        assert!(read_session_lock_payload_from_reader(&mut reader, 1, 64).is_none());
        assert_eq!(reader.bytes_read, 65);
    }

    #[test]
    fn session_lock_reader_rejects_oversized_initial_metadata_without_reading() {
        let mut reader = Cursor::new(b"do not read");
        assert!(read_session_lock_payload_from_reader(&mut reader, 65, 64).is_none());
        assert_eq!(reader.position(), 0);
    }
}

pub(crate) fn write_owned_lock_payload(
    _path: &Path,
    file: &mut fs::File,
    contents: &str,
) -> std::io::Result<()> {
    file.write_all(contents.as_bytes())
}

pub(crate) fn handle_existing_lock(locked: &Path) -> Result<LockContention> {
    // Windows retained owner handles prevent unlinking a live lock. On Unix,
    // identity-payload checks followed by remove_file have an unavoidable
    // pathname race unless creation and every reclaim share a stable guard.
    #[cfg(not(windows))]
    let _transition_guard = acquire_session_lock_transition_guard(locked)?;
    handle_existing_lock_under_guard(locked)
}

/// Caller holds the stable Unix transition guard, or is on Windows where the
/// owner handle's DELETE sharing rules serialize pathname replacement.
fn handle_existing_lock_under_guard(locked: &Path) -> Result<LockContention> {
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
    let contents = read_session_lock_payload(locked);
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
    if read_session_lock_payload(locked) != contents {
        return Ok(LockContention::Held);
    }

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
/// lock it created. Unix transitions also hold a persistent `.guard` sidecar;
/// Windows uses retained handles with delete-on-close sharing restrictions.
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
/// latent when the configured homes are disjoint: the Rust CLI uses
/// `~/.codeness` by default and never reads former-brand
/// credentials automatically (see `LEGACY_CONFIG_DIR_ENV` above and
/// `CLAUDE.md`). Pointing `CLAUDE_CONFIG_DIR` at the other implementation's
/// directory is the only way to hit it.
pub(crate) struct SessionFileLock {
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

    /// Acquire `lock`, using `target` only for the error text. The index and
    /// legacy mirror use this form for locks sibling to their target files.
    pub(crate) fn acquire_lock_file(lock: PathBuf, target: &Path) -> Result<Self> {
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
            // Serialize Unix pathname transitions. In particular, keep the
            // guard over create_new + payload write, and over stale proof +
            // unlink. Windows retains its kernel-backed delete-on-close path.
            #[cfg(not(windows))]
            let _transition_guard = acquire_session_lock_transition_guard(&lock)?;
            match create_owned_lock_file(&lock) {
                Ok(mut file) => {
                    if let Err(error) = write_owned_lock_payload(&lock, &mut file, &bytes) {
                        #[cfg(not(windows))]
                        {
                            // The held transition guard ensures this is still
                            // our incomplete file, not a replacement owner.
                            let _ = fs::remove_file(&lock);
                        }
                        return Err(error).with_context(|| {
                            format!("could not record the lock holder in {}", lock.display())
                        });
                    }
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
                    #[cfg(windows)]
                    let contention = handle_existing_lock(&lock)?;
                    #[cfg(not(windows))]
                    let contention = handle_existing_lock_under_guard(&lock)?;
                    // A live owner must be able to acquire the guard in Drop
                    // while this contender sleeps for its payload to change.
                    #[cfg(not(windows))]
                    drop(_transition_guard);
                    match contention {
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
                    #[cfg(not(windows))]
                    drop(_transition_guard);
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
                    #[cfg(not(windows))]
                    drop(_transition_guard);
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
        let Ok(_transition_guard) = acquire_session_lock_transition_guard(&self.path) else {
            // Leave a reclaimable stale file rather than risk unlinking a
            // replacement owner after a guard-acquisition failure.
            return;
        };
        // Only unlink the exact lock this guard created. If the file was
        // reclaimed and re-created while we held it, that replacement belongs
        // to another writer and removing it would grant a third writer entry.
        if read_session_lock_payload(&self.path).is_some_and(|current| current == self.contents) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(all(test, not(windows)))]
mod unix_session_lock_transition_guard_tests {
    use super::{
        FileLockPayload, LockContention, acquire_session_lock_transition_guard,
        acquire_session_lock_transition_guard_within, handle_existing_lock,
    };
    use std::{
        fs,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn stale_reclaim_waits_for_guard_and_rechecks_the_replacement_owner() {
        let directory = tempfile::tempdir().expect("lock transition directory");
        let lock_path = directory.path().join("session.json.lock");
        // A bare, unowned PID is provably stale and exercises the reclaim path.
        fs::write(&lock_path, u32::MAX.to_string()).expect("write stale lock");
        let transition = acquire_session_lock_transition_guard(&lock_path)
            .expect("acquire the transition guard");

        let worker_path = lock_path.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx.send(handle_existing_lock(&worker_path)).unwrap();
        });
        started_rx.recv().expect("worker entered reclaim");
        let deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < deadline {
            assert!(
                result_rx.try_recv().is_err(),
                "reclaimer must wait while another owner holds the transition guard"
            );
            thread::sleep(Duration::from_millis(2));
        }

        // Replace the stale contents while still holding the guard. Once the
        // waiter enters, it must make its stale decision against these fresh
        // bytes and leave the new owner's lock untouched.
        let fresh = FileLockPayload::current().encode();
        fs::write(&lock_path, &fresh).expect("publish replacement owner");
        drop(transition);
        assert!(matches!(
            result_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("reclaimer completes after guard release")
                .expect("reclaimer does not fail"),
            LockContention::Held
        ));
        worker.join().expect("join reclaimer");
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), fresh);
    }

    #[test]
    fn transition_guard_times_out_without_unlinking_its_persistent_sidecar() {
        let directory = tempfile::tempdir().expect("lock transition directory");
        let lock_path = directory.path().join("session.json.lock");
        let held =
            acquire_session_lock_transition_guard(&lock_path).expect("acquire transition guard");
        let mut guard_name = lock_path.file_name().unwrap().to_os_string();
        guard_name.push(".guard");
        let guard_path = lock_path.with_file_name(guard_name);
        assert!(guard_path.is_file());
        assert!(
            acquire_session_lock_transition_guard_within(&lock_path, Duration::from_millis(20))
                .is_err()
        );
        drop(held);
        assert!(guard_path.is_file(), "guard sidecar must never be unlinked");
        drop(
            acquire_session_lock_transition_guard_within(&lock_path, Duration::from_secs(1))
                .expect("persistent sidecar can be locked again"),
        );
        assert!(guard_path.is_file());
    }

    #[test]
    fn new_session_lock_creation_releases_transition_guard_after_payload_is_recorded() {
        let directory = tempfile::tempdir().expect("session lock directory");
        let target = directory.path().join("session.json");
        let owner =
            super::SessionFileLock::acquire_lock_file(target.with_extension("json.lock"), &target)
                .expect("acquire session lock");
        let mut guard_name = target
            .with_extension("json.lock")
            .file_name()
            .unwrap()
            .to_os_string();
        guard_name.push(".guard");
        let guard_path = target
            .with_extension("json.lock")
            .with_file_name(guard_name);
        assert!(guard_path.is_file());
        drop(owner);
        assert!(guard_path.is_file(), "persistent transition guard remains");
        let lock_path = target.with_extension("json.lock");
        assert!(
            !lock_path.exists(),
            "owner drop removes only its own pathname lock"
        );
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
    /// Return whether the old checksum matched, then keep the new checksum.
    /// This detects accidental cache damage. A compiler changing the default
    /// hash algorithm simply causes a cache miss after an upgrade.
    fn refresh_projection_checksum(&mut self) -> bool {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let previous = self.projection_checksum.take();
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        self.projection_checksum = Some(hasher.finish());
        self.projection_checksum == previous
    }

    fn from_session(
        id: &str,
        session: &Session,
        file_size: u64,
        file_modified_millis: u64,
        file_modified_nanos: u64,
        content_hash: u64,
    ) -> Self {
        let mut entry = Self {
            version: SESSION_INDEX_VERSION,
            id: id.to_owned(),
            projection_checksum: None,
            file_size,
            file_mtime_ms: file_modified_millis,
            file_mtime_ns: file_modified_nanos,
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
        };
        entry.refresh_projection_checksum();
        entry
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

#[cfg(test)]
thread_local! {
    static SESSION_DOCUMENT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Read a session document with both a stat precheck and an actual-byte cap.
/// Opening first keeps the size check attached to the file handle we read, and
/// the sentinel byte catches growth after metadata was sampled.
pub(crate) fn read_bounded_document(path: &Path, max_bytes: u64, kind: &str) -> Result<Vec<u8>> {
    let file = fs::File::open(path)
        .with_context(|| format!("could not read {kind} {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("could not stat {kind} {}", path.display()))?;
    if !metadata.is_file() {
        bail!("{kind} {} is not a regular file", path.display());
    }
    if metadata.len() > max_bytes {
        bail!(
            "{kind} {} is {} bytes, above the {max_bytes}-byte read limit; it was not read",
            path.display(),
            metadata.len()
        );
    }

    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read {kind} {}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        bail!(
            "{kind} {} grew past the {max_bytes}-byte read limit; reading stopped",
            path.display()
        );
    }
    #[cfg(test)]
    if kind == "Rust session" {
        SESSION_DOCUMENT_READS.set(SESSION_DOCUMENT_READS.get() + 1);
    }
    Ok(bytes)
}

/// Count a session's encoded size without building a whole encoded buffer.
/// Used before writing a legacy mirror, whose metadata is filled by that write.
fn count_session_bytes(session: &Session, max_bytes: u64) -> Result<u64> {
    struct BoundedCounter {
        written: u64,
        limit: u64,
    }

    impl std::io::Write for BoundedCounter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            let next = self.written.saturating_add(buffer.len() as u64);
            if next > self.limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "encoded session exceeds the configured size limit",
                ));
            }
            self.written = next;
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut counter = BoundedCounter {
        written: 0,
        limit: max_bytes,
    };
    serde_json::to_writer_pretty(&mut counter, session)
        .context("encoded session exceeds the native-session size limit")?;
    Ok(counter.written)
}

/// Serialize a session without allowing the encoded document to exceed the
/// same bound enforced by every native-session reader. The bounded writer
/// refuses the first byte beyond the limit, so a caller cannot save a session
/// that its own resume path will later reject.
fn serialize_session_bounded(session: &Session, max_bytes: u64) -> Result<Vec<u8>> {
    serialize_json_bounded(session, max_bytes, "native session")
}

/// Serialize JSON while enforcing a byte cap during encoding, before any
/// destination file is opened or replaced. This keeps sidecar writers aligned
/// with the limits enforced by their corresponding readers.
fn serialize_json_bounded<T: Serialize>(value: &T, max_bytes: u64, kind: &str) -> Result<Vec<u8>> {
    struct BoundedVec {
        bytes: Vec<u8>,
        limit: usize,
    }

    impl std::io::Write for BoundedVec {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            let remaining = self.limit.saturating_sub(self.bytes.len());
            if buffer.len() > remaining {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "encoded session exceeds the configured size limit",
                ));
            }
            self.bytes.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let limit = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let mut output = BoundedVec {
        bytes: Vec::with_capacity(limit.min(64 * 1024)),
        limit,
    };
    serde_json::to_writer_pretty(&mut output, value).with_context(|| {
        format!("could not encode {kind} within the {max_bytes}-byte size limit")
    })?;
    Ok(output.bytes)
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
mod mixed_tool_history_tests {
    use super::*;

    fn mixed_history() -> Vec<RichMessage> {
        mixed_history_for("read", "search")
    }

    fn mixed_history_for(read: &str, search: &str) -> Vec<RichMessage> {
        use crate::tools::{ToolCall, ToolResult};
        let call = |id: &str, name: &str| {
            ContentBlock::ToolUse(ToolCall {
                id: id.into(),
                name: name.into(),
                input: json!({}),
            })
        };
        vec![
            RichMessage::user("start"),
            RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Text("same".into()),
                    call(read, "Read"),
                    call(search, "ToolSearch"),
                ],
                is_meta: None,
            },
            RichMessage {
                role: "user".into(),
                content: vec![
                    ContentBlock::ToolReferences {
                        id: search.into(),
                        names: vec!["Read".into(), "Edit".into()],
                    },
                    ContentBlock::ToolResult(ToolResult::success(read, "ok")),
                    ContentBlock::Text("sa".into()),
                    ContentBlock::Text("me".into()),
                ],
                is_meta: None,
            },
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("same".into())],
                is_meta: None,
            },
        ]
    }

    fn verification_round(marked: Option<bool>) -> Vec<RichMessage> {
        use crate::tools::{ToolCall, ToolResult};
        let call = |id: &str, name: &str| RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::ToolUse(ToolCall {
                id: id.into(),
                name: name.into(),
                input: json!({}),
            })],
            is_meta: None,
        };
        let reply = RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::Text("done".into())],
            is_meta: marked,
        };
        vec![
            RichMessage::user("fix"),
            call("edit", "Edit"),
            RichMessage::tool_results([ToolResult::success("edit", "changed")]),
            reply.clone(),
            RichMessage::meta_user(VERIFICATION_REMINDER),
            call("check", "Bash"),
            RichMessage::tool_results([ToolResult::success("check", "CN_CHECK_PASSED")]),
            RichMessage {
                is_meta: None,
                ..reply
            },
        ]
    }

    #[test]
    fn request_preferences_hide_stale_guidance_without_losing_the_tool_round() {
        let listing = RichMessage::meta_user(format!(
            "{SKILL_LISTING_REMINDER_PREFIX}:\n\nexample\n</system-reminder>"
        ));
        for marked in [Some(true), None] {
            let mut round = verification_round(marked);
            round.push(RichMessage::user("continue"));
            let mut history = round.clone();
            history.insert(1, listing.clone());
            assert_eq!(provider_history_for_request(&history, false, false), round);

            // Only the withheld draft and its reminder are synthetic. Keep
            // both call/result pairs and the final, identically worded reply.
            round.drain(3..5);
            assert_eq!(provider_history_for_request(&history, false, true), round);
            round.insert(1, listing.clone());
            assert_eq!(provider_history_for_request(&history, true, true), round);
            assert_eq!(provider_history_for_request(&history, true, false), history);
        }
    }

    #[test]
    fn request_preferences_preserve_quoted_guidance_and_mixed_blocks() {
        use crate::tools::ToolResult;
        let listing = format!("{SKILL_LISTING_REMINDER_PREFIX}:\n\nexample\n</system-reminder>");
        let mut mixed = RichMessage::meta_user(&listing);
        let result = ToolResult::success("read", "result");
        mixed.content.push(ContentBlock::ToolResult(result));
        let expected = vec![
            RichMessage::user(&listing),
            RichMessage::user(VERIFICATION_REMINDER),
            RichMessage::meta_user("custom instructions"),
            mixed,
        ];
        let mut history = expected.clone();
        history.push(RichMessage::meta_user(VERIFICATION_REMINDER));
        history.push(RichMessage::meta_user("<local-command-stdout>local"));
        assert_eq!(
            provider_history_for_request(&history, false, true),
            expected
        );
    }

    #[test]
    fn legacy_descriptions_can_precede_native_verification_drafts() {
        let messages = [
            Message::user("start"),
            Message::assistant("same".into()),
            Message::user("same"),
            Message::assistant("same".into()),
            Message::user("fix"),
            Message::assistant("done".into()),
        ];
        for (legacy_meta, native_description) in [(None, false), (Some(true), true)] {
            let mut rich = mixed_history();
            rich[3].is_meta = legacy_meta;
            let mut next = verification_round(Some(true));
            if native_description {
                next[1].content.insert(0, ContentBlock::Text("edit".into()));
            }
            rich.extend(next);
            assert_eq!(
                history_alignment(&messages, &rich),
                Some(vec![0, 1, 2, 3, 4, 5, 12])
            );
            assert_eq!(reconcile_rich_history(&messages, &rich), rich);
        }
    }

    fn check_blank_resume(meta: Option<bool>, extra_prompt: bool) {
        let mut messages = vec![
            Message::user("First user"),
            Message::assistant("   ".into()),
            Message::user("Second user"),
            Message::assistant("ok".into()),
            Message::user("fix"),
        ];
        let mut rich = reconcile_rich_history(&messages, &[]);
        rich[1].is_meta = meta;
        let mut tools = verification_round(Some(true));
        tools.drain(3..5);
        if extra_prompt {
            messages.push(Message::user("Human new instruction"));
            tools.insert(3, RichMessage::user("Human new instruction"));
        }
        messages.push(Message::assistant("done".into()));
        rich.extend_from_slice(&tools[1..]);
        let resumed = deserialize_messages_for_resume(&messages, &rich);
        messages.splice(..3, [Message::user("First user\nSecond user")]);
        assert_eq!(json!(resumed.messages), json!(messages));
        assert_eq!(
            rich_text(&resumed.rich_history[0]),
            "First user\nSecond user"
        );
        assert_eq!(resumed.rich_history[1], rich[3]);
        assert_eq!(&resumed.rich_history[2..], tools.as_slice());
        assert!(history_alignment(&resumed.messages, &resumed.rich_history).is_some());
        let again = deserialize_messages_for_resume(&resumed.messages, &resumed.rich_history);
        assert_eq!(json!(again.messages), json!(messages));
        assert_eq!(again.rich_history, resumed.rich_history);
    }

    #[test]
    fn resume_blank_meta() {
        check_blank_resume(Some(true), false);
    }

    #[test]
    fn resume_blank_ordinary_then_prompt() {
        check_blank_resume(None, true);
    }

    #[test]
    fn resume_blank_meta_then_prompt() {
        check_blank_resume(Some(true), true);
    }

    #[test]
    fn resume_blank_after_tool_preserves_prompt_and_both_tool_rounds() -> Result<()> {
        let prompt = "Human new instruction";
        for (blank, meta) in [("   ", None), ("", None), ("\t", Some(true))] {
            let mut session = Session::new(None);
            session.metadata.rich_provider = Some(ApiFormat::Openai);
            session.messages = vec![
                Message::user("fix"),
                Message::assistant(blank.into()),
                Message::user(prompt),
                Message::assistant("done".into()),
            ];
            session.rich_history = verification_round(meta);
            session.rich_history[3].content = vec![ContentBlock::Text(blank.into())];
            session.rich_history[4] = RichMessage::user(prompt);
            let mut expected = session.rich_history.clone();
            expected.remove(3);
            for _ in 0..2 {
                assert_eq!(session.prepare_for_resume(), TurnInterruptionState::None);
                assert_eq!(session.rich_history, expected);
                assert_eq!(
                    history_alignment(&session.messages, &session.rich_history),
                    Some(vec![0, 1, 4, 7])
                );
                assert_eq!(
                    session.replay_history_for_provider(ApiFormat::Openai)?,
                    expected
                );
                assert!(crate::tool_pairing::is_tool_result_pairing_valid(
                    &session.rich_history
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn resume_blank_after_tool_reoffers_only_the_unanswered_prompt() {
        let prompt = "Human new instruction";
        let mut session = Session::new(None);
        session.messages = vec![
            Message::user("fix"),
            Message::assistant("   ".into()),
            Message::user(prompt),
        ];
        let rich = verification_round(None);
        session.rich_history = rich[..4].to_vec();
        session.rich_history[3].content = vec![ContentBlock::Text("   ".into())];
        session.rich_history.push(RichMessage::user(prompt));
        let state = session.prepare_for_resume();
        let offer = session
            .take_interrupted_prompt(state)
            .expect("unanswered prompt");
        assert_eq!(offer.content, prompt);
        assert_eq!(offer.index, 1);
        assert_eq!(session.rich_history, rich[..3]);
        assert_eq!(json!(session.messages), json!([Message::user("fix")]));
    }

    #[test]
    fn empty_unmarked_assistant_after_settled_tools_is_removed_on_both_tracks() {
        use crate::tools::{ToolCall, ToolResult};

        let call = |id: &str, name: &str| {
            ContentBlock::ToolUse(ToolCall {
                id: id.into(),
                name: name.into(),
                input: json!({}),
            })
        };
        let messages = vec![
            Message::user("First request"),
            Message::assistant(String::new()),
            Message::user("Human new instruction"),
            Message::assistant("done".into()),
        ];
        let rich = vec![
            RichMessage::user("First request"),
            RichMessage {
                role: "assistant".into(),
                content: vec![call("call-edit", "Edit")],
                is_meta: None,
            },
            RichMessage::tool_results([ToolResult::success("call-edit", "CN_CHANGED")]),
            RichMessage {
                role: "assistant".into(),
                content: Vec::new(),
                is_meta: None,
            },
            RichMessage::user("Human new instruction"),
            RichMessage {
                role: "assistant".into(),
                content: vec![call("call-check", "Bash")],
                is_meta: None,
            },
            RichMessage::tool_results([ToolResult::success("call-check", "CN_CHECK_PASSED")]),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("done".into())],
                is_meta: None,
            },
        ];

        assert!(history_alignment_allow_trailing_internal(&messages, &rich).is_some());
        let resumed = deserialize_messages_for_resume(&messages, &rich);
        assert_eq!(
            json!(resumed.messages),
            json!([
                Message::user("First request"),
                Message::user("Human new instruction"),
                Message::assistant("done".into()),
            ])
        );
        assert_eq!(resumed.rich_history.len(), rich.len() - 1);
        assert!(
            resumed
                .rich_history
                .iter()
                .all(|message| { message.role != "assistant" || !message.content.is_empty() })
        );
        assert!(history_alignment(&resumed.messages, &resumed.rich_history).is_some());
        assert!(crate::tool_pairing::is_tool_result_pairing_valid(
            &resumed.rich_history
        ));
        let result_ids: Vec<_> = resumed
            .rich_history
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult(result) => Some(result.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(result_ids, ["call-edit", "call-check"]);

        let again = deserialize_messages_for_resume(&resumed.messages, &resumed.rich_history);
        assert_eq!(json!(again.messages), json!(resumed.messages));
        assert_eq!(again.rich_history, resumed.rich_history);
    }

    #[test]
    fn native_reasoning_with_blank_text_remains_aligned_on_resume() {
        use crate::tools::{ToolCall, ToolResult};

        let call = |id: &str, name: &str| {
            ContentBlock::ToolUse(ToolCall {
                id: id.into(),
                name: name.into(),
                input: json!({}),
            })
        };
        let messages = vec![
            Message::user("First request"),
            Message::assistant("  ".into()),
            Message::user("Human new instruction"),
            Message::assistant("done".into()),
        ];
        let item = responses_reasoning_persistence_tests::fixture_item();
        let rich = vec![
            RichMessage::user("First request"),
            RichMessage {
                role: "assistant".into(),
                content: vec![call("call-edit", "Edit")],
                is_meta: None,
            },
            RichMessage::tool_results([ToolResult::success("call-edit", "CN_CHANGED")]),
            RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Text("  ".into()),
                    ContentBlock::ResponsesReasoning(item.clone()),
                ],
                is_meta: None,
            },
            RichMessage::user("Human new instruction"),
            RichMessage {
                role: "assistant".into(),
                content: vec![call("call-check", "Bash")],
                is_meta: None,
            },
            RichMessage::tool_results([ToolResult::success("call-check", "CN_CHECK_PASSED")]),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("done".into())],
                is_meta: None,
            },
        ];
        assert!(history_alignment_allow_trailing_internal(&messages, &rich).is_some());
        let mut session = Session::new(None);
        session.metadata.rich_provider = Some(ApiFormat::OpenaiResponses);
        session.messages = messages;
        session.rich_history = rich;
        let mut result_ids = Vec::new();
        for _ in 0..2 {
            assert_eq!(session.prepare_for_resume(), TurnInterruptionState::None);
            assert!(history_alignment(&session.messages, &session.rich_history).is_some());
            assert!(crate::tool_pairing::is_tool_result_pairing_valid(
                &session.rich_history
            ));
            result_ids = session
                .rich_history
                .iter()
                .flat_map(|message| &message.content)
                .filter_map(|block| match block {
                    ContentBlock::ToolResult(result) => Some(result.id.as_str()),
                    _ => None,
                })
                .collect();
            let reasoning = session
                .rich_history
                .iter()
                .flat_map(|message| &message.content)
                .find_map(|block| match block {
                    ContentBlock::ResponsesReasoning(item) => Some(item),
                    _ => None,
                })
                .expect("native Responses reasoning should remain present");
            assert_eq!(reasoning, &item);
            assert_eq!(
                session
                    .replay_history_for_provider(ApiFormat::OpenaiResponses)
                    .expect("same Responses route should replay"),
                session.rich_history
            );
            assert!(
                session
                    .replay_history_for_provider(ApiFormat::Openai)
                    .is_err()
            );
        }
        assert_eq!(result_ids, ["call-edit", "call-check"]);
    }

    #[test]
    fn empty_verification_drafts_preserve_the_tool_round_on_resume() {
        let messages = [Message::user("fix"), Message::assistant("done".into())];
        for content in [
            vec![],
            vec![ContentBlock::Text(String::new())],
            vec![ContentBlock::Text("   ".into())],
        ] {
            let mut rich = verification_round(Some(true));
            rich[3].content = content;
            assert_eq!(reconcile_rich_history(&messages, &rich), rich);
            let resumed = deserialize_messages_for_resume(&messages, &rich);
            assert_eq!(resumed.rich_history, rich);
            assert_eq!(
                history_alignment(&resumed.messages, &resumed.rich_history),
                Some(vec![0, 1, 8])
            );
        }
    }

    #[test]
    fn verification_exchange_owns_no_answer_even_when_both_replies_are_identical() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SessionStore::new_with_legacy_home(root.path(), None)?;
        for marked in [Some(true), None] {
            let mut session = store.create(None);
            session.messages = vec![Message::user("fix"), Message::assistant("done".into())];
            session.metadata.rich_provider = Some(ApiFormat::Openai);
            let rich = verification_round(marked);
            session.rich_history = rich.clone();
            assert_eq!(
                history_alignment(&session.messages, &rich),
                Some(vec![0, 1, 8])
            );
            store.save(&session)?;
            let mut loaded = store.load(&session.id)?;
            loaded.prepare_for_resume();
            assert_eq!(loaded.replay_history_for_provider(ApiFormat::Openai)?, rich);
            assert!(
                loaded
                    .replay_history_for_provider(ApiFormat::Anthropic)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn interrupted_verification_preserves_completed_tools_once() {
        for marked in [Some(true), None] {
            let rich = verification_round(marked);
            let resumed = deserialize_messages_for_resume(&[Message::user("fix")], &rich[..7]);
            assert_eq!(
                resumed.turn_interruption,
                TurnInterruptionState::InterruptedTurn
            );
            assert_eq!(resumed.rich_history[..7], rich[..7]);
            let again = deserialize_messages_for_resume(&resumed.messages, &resumed.rich_history);
            assert_eq!(again.rich_history, resumed.rich_history);
            assert!(history_alignment(&again.messages, &again.rich_history).is_some());
        }
    }

    #[test]
    fn latest_for_cwd_preserves_an_interrupted_tool_turn() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SessionStore::new_with_legacy_home(root.path(), None)?;
        let mut session = store.create(None);
        session.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        session.messages.push(Message::user("fix"));
        session.rich_history = verification_round(None)[..3].to_vec();
        store.save(&session)?;

        let mut loaded = store.latest_for_cwd(root.path())?.expect("tool turn");
        assert_eq!(loaded.rich_history, session.rich_history);
        assert_eq!(
            loaded.prepare_for_resume(),
            TurnInterruptionState::InterruptedTurn
        );
        Ok(())
    }

    #[test]
    fn verification_alignment_requires_an_exact_meta_reminder_and_paired_tools() {
        let messages = [Message::user("fix"), Message::assistant("done".into())];
        for marked in [Some(true), None] {
            let mut rich = verification_round(marked);
            rich[3].content = vec![ContentBlock::Text("changed".into())];
            assert!(history_alignment(&messages, &rich).is_some());
            rich[4] = RichMessage::user(VERIFICATION_REMINDER);
            assert!(history_alignment(&messages, &rich).is_none());
            rich[4] = RichMessage::meta_user("a different request");
            assert!(history_alignment(&messages, &rich).is_none());
            rich[4] = RichMessage::meta_user(VERIFICATION_REMINDER);
            rich.remove(2);
            assert!(history_alignment(&messages, &rich).is_none());
        }
    }

    #[test]
    fn mixed_prose_survives_legacy_and_native_mirrors_and_two_saves() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SessionStore::new_with_legacy_home(root.path(), None)?;
        let mut source = store.create(None);
        source.rich_history = mixed_history();
        for (id, format) in [("legacy", None), ("mirror", Some(ApiFormat::Anthropic))] {
            source.metadata.rich_provider = format;
            let path = root.path().join(format!("{id}.jsonl"));
            fs::write(
                &path,
                session_jsonl::legacy_transcript_lines(&source)?.join("\n"),
            )?;
            let mut session = session_jsonl::import(&path, Some(id))?;
            let mut expected = vec![Message::user("start")];
            if format.is_none() {
                expected.push(Message::assistant("same".into()));
            }
            expected.push(Message::user("same"));
            expected.push(Message::assistant("same".into()));
            for _ in 0..2 {
                store.save(&session)?;
                session = store.load(id)?;
                session.prepare_for_resume();
                assert_eq!(json!(session.messages), json!(expected));
                assert_eq!(session.rich_history, source.rich_history);
                assert_eq!(
                    session.replay_history_for_provider(ApiFormat::Anthropic)?,
                    source.rich_history
                );
            }
        }
        Ok(())
    }

    #[test]
    fn visible_meta_answer_survives_an_import_followed_by_native_tool_calls() {
        let mut rich = mixed_history();
        rich[3].is_meta = Some(true);
        let mut messages = vec![
            Message::user("start"),
            Message::assistant("same".into()),
            Message::user("same"),
            Message::assistant("same".into()),
        ];
        rich.extend(mixed_history_for("read-2", "search-2"));
        messages.extend_from_within(..);
        assert_eq!(history_alignment(&messages, &rich), Some((0..=8).collect()));
        rich.extend(mixed_history_for("read-3", "search-3"));
        assert!(crate::tool_pairing::is_tool_result_pairing_valid(&rich));
        messages.extend([
            Message::user("start"),
            Message::user("same"),
            Message::assistant("same".into()),
        ]);
        assert_eq!(
            history_alignment(&messages, &rich),
            Some(vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12])
        );
        rich[10].content.remove(0);
        assert!(!crate::tool_pairing::is_tool_result_pairing_valid(&rich));
        assert!(history_alignment(&messages, &rich).is_none());
    }

    #[test]
    fn resumed_legacy_calls_can_precede_native_calls_with_hidden_descriptions() {
        use crate::tools::{ToolCall, ToolResult};
        let mut rich = mixed_history();
        let mut messages = vec![
            Message::user("start"),
            Message::assistant("same".into()),
            Message::user("same"),
            Message::assistant("same".into()),
        ];
        for id in ["live-1", "live-2"] {
            messages.push(Message::user("again"));
            messages.push(Message::assistant("same".into()));
            rich.push(RichMessage::user("again"));
            rich.push(RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Text("same".into()),
                    ContentBlock::ToolUse(ToolCall {
                        id: id.into(),
                        name: "Read".into(),
                        input: json!({}),
                    }),
                ],
                is_meta: None,
            });
            rich.push(RichMessage {
                role: "user".into(),
                content: vec![ContentBlock::ToolResult(ToolResult::success(id, "ok"))],
                is_meta: None,
            });
            rich.push(rich[3].clone());
        }
        assert_eq!(
            history_alignment(&messages, &rich),
            Some(vec![0, 1, 2, 3, 4, 5, 8, 9, 12])
        );
        messages[1] = Message::assistant("stale".into());
        assert!(history_alignment(&messages, &rich).is_none());
        messages[1] = Message::assistant("same".into());
        // An identical description hidden inside the same group is ambiguous.
        messages.drain(3..5);
        rich.drain(3..5);
        assert!(history_alignment(&messages, &rich).is_none());
    }

    #[test]
    fn mixed_prose_requires_exact_boundaries_and_paired_results() {
        let mut messages = vec![
            Message::user("start"),
            Message::assistant("same".into()),
            Message::user("same"),
            Message::assistant("same".into()),
        ];
        let rich = mixed_history();
        assert_eq!(
            history_alignment(&messages, &rich),
            Some(vec![0, 1, 2, 3, 4])
        );
        let mut duplicate = rich.clone();
        duplicate[2].content[0] = rich[2].content[1].clone();
        assert!(history_alignment(&messages, &duplicate).is_none());
        let mut missing = rich.clone();
        missing[2].content.remove(0);
        assert!(history_alignment(&messages, &missing).is_none());
        let mut misplaced = rich.clone();
        misplaced[2].content.swap(1, 2);
        assert!(history_alignment(&messages, &misplaced).is_none());
        messages[2].role = "assistant".into();
        assert!(history_alignment(&messages, &rich).is_none());
        messages[2] = Message::user("sa");
        assert!(history_alignment(&messages, &rich).is_none());
    }
}

#[cfg(test)]
mod session_store_revision_tests {
    use super::*;

    #[test]
    fn create_with_id_refuses_an_occupied_destination() -> Result<()> {
        let root = tempfile::tempdir()?;
        let locator = SessionLocator {
            current: Arc::new(SessionStore::new_with_legacy_home(root.path(), None)?),
        };
        let mut original = locator.create_with_id("teleport-target")?;
        original.messages.push(Message::user("keep this"));
        locator.save(&original)?;
        let path = locator.store().resolve_path(&original.id)?;
        let bytes = fs::read(&path)?;
        assert!(locator.create_with_id(&original.id).is_err());
        assert_eq!(fs::read(path)?, bytes);
        assert_eq!(locator.new_or_load(&original.id)?.messages.len(), 1);
        Ok(())
    }

    #[test]
    fn legacy_fallback_skips_the_empty_startup_mirror() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut older = Session::new(None);
        older.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        older.messages.push(Message::user("hello"));
        session_jsonl::write_legacy_transcript(root.path(), &older)?;
        let mut empty = Session::new(None);
        empty.metadata.cwd = older.metadata.cwd.clone();
        let path = session_jsonl::write_legacy_transcript(root.path(), &empty)?;
        let mut files = SessionLocator::list_legacy_in_project(path.parent().unwrap())?;
        files.sort_by_key(|file| file.session_id != empty.id);
        assert_eq!(files.len(), 2);
        let selected = SessionLocator::first_legacy_conversation(files).expect("older log");
        assert_eq!(selected.session_id, older.id);
        Ok(())
    }

    #[test]
    fn index_rebuild_reads_each_session_once_and_fingerprints_the_original_bytes() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("session store");
        let mut session = store.create(None);
        let path = store.path_for(&session.id);
        for title in ["new", "edited"] {
            session.name = Some(title.to_owned());
            let mut bytes = b"\xef\xbb\xbf".to_vec();
            serde_json::to_writer(&mut bytes, &session).expect("encode session");
            // Cross multiple read buffers without inflating the index projection.
            bytes.resize(1024 * 1024, b' ');
            fs::write(&path, &bytes).expect("write external session");

            SESSION_DOCUMENT_READS.set(0);
            let listed = store.list().expect("refresh session projection");
            assert_eq!(SESSION_DOCUMENT_READS.get(), 1, "{title}");
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].name, session.name);
            let (index, valid) = store.load_index();
            assert!(valid);
            assert_eq!(index.entries[0].content_hash, content_fingerprint(&bytes));
            let loaded = store.load(&session.id).expect("resume the same session");
            assert_eq!(loaded.name, session.name);
            assert_eq!(
                loaded.store_revision.get(&session.id).as_deref(),
                Some(bytes.as_slice())
            );
        }
    }

    #[test]
    fn native_session_load_rejects_an_oversized_file_before_reading_it() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("session store");
        let session = store.create(Some("bounded".to_owned()));
        store.save(&session).expect("save initial session");

        let path = store.path_for(&session.id);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open session for sparse expansion");
        file.set_len(MAX_NATIVE_SESSION_BYTES + 1)
            .expect("expand session past its read limit");

        let error = store
            .load(&session.id)
            .expect_err("oversized native session must be rejected");
        assert!(
            error
                .to_string()
                .contains("above the 268435456-byte read limit"),
            "unexpected size error: {error:#}"
        );
        assert_eq!(
            fs::metadata(&path)
                .expect("session remains untouched")
                .len(),
            MAX_NATIVE_SESSION_BYTES + 1
        );
    }

    #[test]
    fn wrong_cached_fields_do_not_hide_sessions_or_change_project_selection() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("store");
        let cwd = root.path().join("alpha");
        let mut session = store.create(Some("true title".to_owned()));
        session.metadata.cwd = Some(cwd.to_string_lossy().into_owned());
        session.messages.push(Message::user("hello"));
        store.save(&session).expect("save session");
        let original = fs::read(store.path_for(&session.id)).expect("session bytes");
        let path = store.index_path();
        let mut index: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        // The session bytes and their recorded content hash still agree.
        let entry = &mut index["entries"][0];
        entry["name"] = json!("stale title");
        entry["cwd"] = json!(root.path().join("beta"));
        entry["updated_at"] = json!(0);
        let damaged = serde_json::to_vec(&index).unwrap();

        fs::write(&path, &damaged).unwrap();
        let listed = store.list().unwrap();
        assert_eq!(listed[0].name, session.name);
        assert_eq!(listed[0].working_directory, session.metadata.cwd);
        assert_eq!(listed[0].updated_at, session.updated_at);
        let (repaired, valid) = store.load_index();
        assert!(valid);
        assert_eq!(repaired.entries[0].name, session.name);

        fs::write(&path, &damaged).unwrap();
        let matches = store.search("true title").unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, session.id);

        fs::write(&path, &damaged).unwrap();
        let latest = store.latest_for_cwd(&cwd).unwrap().expect("latest session");
        assert_eq!(latest.id, session.id);
        assert_eq!(fs::read(store.path_for(&session.id)).unwrap(), original);
    }

    #[test]
    fn refresh_repairs_duplicate_rows_and_upgrades_older_projections() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("store");
        let session = store.create(Some("original title".to_owned()));
        store.save(&session).expect("save session");
        let path = store.index_path();
        let mut index: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let rows = index["entries"].as_array_mut().unwrap();
        rows.push(rows[0].clone());
        fs::write(&path, serde_json::to_vec(&index).unwrap()).unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(store.load_index().0.entries.len(), 1);

        let row = &mut index["entries"][0];
        row.as_object_mut().unwrap().remove("projection_checksum");
        row["name"] = Value::Null;
        index["entries"].as_array_mut().unwrap().truncate(1);
        fs::write(&path, serde_json::to_vec(&index).unwrap()).unwrap();
        assert_eq!(store.list().unwrap()[0].name, session.name);
        assert_eq!(store.load_index().0.entries[0].name, session.name);
    }

    #[test]
    fn oversized_native_index_is_ignored_without_reading_or_rewriting_it() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("session store");
        let path = store.index_path();
        let file = fs::File::create(&path).expect("create sparse session index");
        file.set_len(MAX_SESSION_INDEX_BYTES + 1)
            .expect("expand index past its read limit");

        let (index, valid) = store.load_index();
        assert!(
            !valid,
            "oversized index must be treated as an invalid cache"
        );
        assert!(index.entries.is_empty());
        assert_eq!(
            fs::metadata(&path).expect("index remains untouched").len(),
            MAX_SESSION_INDEX_BYTES + 1
        );
    }

    #[test]
    fn oversized_index_encoding_is_refused_without_replacing_the_existing_index() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("session store");
        let original = HashMap::new();
        let _guard = store.lock_index().expect("session index lock");
        store
            .write_index_locked_with_max_bytes(&original, 1024)
            .expect("persist small baseline index");
        let path = store.index_path();
        let baseline = fs::read(&path).expect("read baseline index");

        let mut oversized = HashMap::new();
        oversized.insert(
            "oversized".to_owned(),
            SessionIndexEntry {
                id: "oversized".to_owned(),
                name: Some("x".repeat(4096)),
                ..SessionIndexEntry::default()
            },
        );
        let error = store
            .write_index_locked_with_max_bytes(&oversized, 1024)
            .expect_err("oversized index must be rejected before commit");
        assert!(format!("{error:#}").contains("size limit"), "{error:#}");
        assert_eq!(
            fs::read(&path).expect("existing index remains intact"),
            baseline
        );
    }

    #[test]
    fn save_rejects_oversized_serialized_session_without_replacing_existing_file() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("session store");
        let session = store.create(Some("bounded-save".to_owned()));
        store.save(&session).expect("save initial session");
        let mut updated = store.load(&session.id).expect("load existing revision");
        updated.name = Some("x".repeat(8 * 1024));

        let path = store.path_for(&session.id);
        let original = fs::read(&path).expect("read original session bytes");
        let error = store
            .save_with_max_bytes(&updated, 4 * 1024)
            .expect_err("oversized encoded session must be refused");
        assert!(
            error.to_string().contains("size limit"),
            "unexpected oversized save error: {error:#}"
        );
        assert_eq!(fs::read(&path).expect("existing file remains"), original);
    }

    #[test]
    fn save_refuses_an_oversized_external_replacement_before_stale_compare() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("session store");
        let session = store.create(Some("bounded-existing".to_owned()));
        store.save(&session).expect("save initial session");
        let mut loaded = store.load(&session.id).expect("load session revision");
        loaded.name = Some("updated".to_owned());

        let path = store.path_for(&session.id);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open session for sparse expansion");
        file.set_len(MAX_NATIVE_SESSION_BYTES + 1)
            .expect("grow external replacement past the session cap");
        let error = store
            .save(&loaded)
            .expect_err("oversized external replacement must not be read");
        assert!(format!("{error:#}").contains("read limit"), "{error:#}");
        assert_eq!(
            fs::metadata(&path)
                .expect("external file remains untouched")
                .len(),
            MAX_NATIVE_SESSION_BYTES + 1
        );
    }

    #[test]
    fn unchanged_size_and_mtime_still_refresh_session_projection() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("session store");
        let mut session = store.create(Some("original-A".to_owned()));
        session.updated_at = 1000;
        store.save(&session).expect("save initial session");
        assert_eq!(store.list().expect("warm projection")[0].updated_at, 1000);

        let path = store.path_for(&session.id);
        let original_stamp = file_stamp(&path).expect("initial file stamp");
        let original_modified = fs::metadata(&path)
            .expect("initial metadata")
            .modified()
            .expect("initial modification time");
        let original = fs::read_to_string(&path).expect("initial session bytes");
        let replacement = original
            .replace("original-A", "modified-B")
            .replace("\"updated_at\": 1000", "\"updated_at\": 9000");
        assert_ne!(replacement, original);
        assert_eq!(replacement.len(), original.len());
        fs::write(&path, replacement).expect("external same-size rewrite");
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open rewritten session")
            .set_times(fs::FileTimes::new().set_modified(original_modified))
            .expect("restore the exact modification time");
        assert_eq!(file_stamp(&path).expect("rewritten stamp"), original_stamp);

        let listed = store.list().expect("refresh rewritten projection");
        assert_eq!(listed[0].name.as_deref(), Some("modified-B"));
        assert_eq!(listed[0].updated_at, 9000);
        assert_eq!(
            store.search("modified-B").expect("search new name").len(),
            1
        );
        assert!(
            store
                .search("original-A")
                .expect("search old name")
                .is_empty()
        );
    }

    #[test]
    fn rereading_a_new_revision_does_not_authorize_an_older_held_session() {
        for discovery in ["load", "search", "latest"] {
            let root = tempfile::tempdir().expect("isolated session store");
            let store = SessionStore::new_with_legacy_home(root.path(), None).expect("first store");
            let other =
                SessionStore::new_with_legacy_home(root.path(), None).expect("second store");
            let session = store.create(Some("initial".to_owned()));
            store.save(&session).expect("save initial revision");
            let mut stale = store.load(&session.id).expect("hold initial revision");
            let mut remote = other
                .load(&session.id)
                .expect("second store loads revision");
            remote.name = Some("remote".to_owned());
            other.save(&remote).expect("second store commits revision");
            let committed = fs::read(store.path_for(&session.id)).expect("new committed bytes");

            match discovery {
                "load" => assert_eq!(store.load(&session.id).expect("reload").name, remote.name),
                "search" => assert_eq!(store.search("remote").expect("search").len(), 1),
                "latest" => assert_eq!(
                    store.latest().expect("latest").expect("session").name,
                    remote.name
                ),
                _ => unreachable!(),
            }
            stale.name = Some("stale overwrite".to_owned());
            let error = store
                .save(&stale)
                .expect_err("held revision must remain stale");
            assert!(
                error.to_string().contains("changed on disk"),
                "{discovery}: {error:#}"
            );
            assert_eq!(
                fs::read(store.path_for(&session.id)).expect("retained revision"),
                committed
            );

            let mut current = store
                .load(&session.id)
                .expect("explicitly reload before editing");
            current.name = Some("current".to_owned());
            store.save(&current).expect("save reloaded revision");
            current.name = Some("second save".to_owned());
            store
                .save(&current)
                .expect("same value can save repeatedly");
        }
    }

    #[test]
    fn cloned_session_revisions_advance_independently_and_new_ids_start_empty() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("session store");
        let mut session = store.create(Some("initial".to_owned()));
        store.save(&session).expect("save initial revision");
        let mut stale = session.clone();
        let original_revision = session.store_revision.get(&session.id).expect("revision");
        let cloned_revision = stale.store_revision.get(&stale.id).expect("clone revision");
        assert!(Arc::ptr_eq(&original_revision, &cloned_revision));
        session.name = Some("new revision".to_owned());
        store.save(&session).expect("save original value");
        assert!(Arc::ptr_eq(
            &original_revision,
            &stale
                .store_revision
                .get(&stale.id)
                .expect("unchanged clone revision")
        ));
        assert!(!Arc::ptr_eq(
            &original_revision,
            &session
                .store_revision
                .get(&session.id)
                .expect("advanced revision")
        ));
        stale.name = Some("old clone".to_owned());
        assert!(
            store.save(&stale).is_err(),
            "saving one value must not advance its clone"
        );

        stale.id = "forked-session-revision".to_owned();
        store
            .save(&stale)
            .expect("a forked id has no prior destination revision");
        stale.name = Some("fork updated".to_owned());
        store.save(&stale).expect("save forked revision again");
        assert_eq!(store.load(&stale.id).expect("load fork").name, stale.name);
    }

    #[test]
    fn latest_for_cwd_skips_placeholders_but_keeps_command_only_history() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SessionStore::new_with_legacy_home(root.path(), None)?;
        let mut empty = store.create(None);
        empty.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        empty.updated_at = 100;
        store.save(&empty)?;
        assert!(store.latest_for_cwd(root.path())?.is_none());
        assert_eq!(store.load(&empty.id)?.id, empty.id);

        let mut command = store.create(None);
        command.metadata.cwd = empty.metadata.cwd.clone();
        command.updated_at = 80;
        command
            .rich_history
            .push(RichMessage::user("<command-name>/help</command-name>"));
        store.save(&command)?;

        SESSION_DOCUMENT_READS.set(0);
        let latest = store.latest_for_cwd(root.path())?.expect("command session");
        assert_eq!(
            SESSION_DOCUMENT_READS.get(),
            4,
            "one scan and one load per file"
        );
        assert_eq!(latest.id, command.id);
        assert_eq!(latest.rich_history, command.rich_history);
        assert_eq!(
            latest.store_revision.get(&latest.id),
            command.store_revision.get(&command.id)
        );
        assert!(store.last_read_errors().is_empty());
        Ok(())
    }

    #[test]
    fn latest_rechecks_loaded_directory_and_orders_loaded_timestamps() {
        for changed_field in ["cwd", "updated_at", "history"] {
            let root = tempfile::tempdir().expect("isolated session store");
            let cwd = root.path().join("alpha");
            let other_cwd = root.path().join("beta");
            fs::create_dir_all(&cwd).expect("create original project");
            fs::create_dir_all(&other_cwd).expect("create other project");
            let store = SessionStore::new_with_legacy_home(root.path(), None).expect("store");
            let writer = SessionStore::new_with_legacy_home(root.path(), None).expect("writer");
            let mut candidate = store.create(Some("initial newest".to_owned()));
            candidate.metadata.cwd = Some(cwd.to_string_lossy().into_owned());
            candidate.messages.push(Message::user("newer"));
            candidate.updated_at = 100;
            store.save(&candidate).expect("save candidate");
            let mut fallback = store.create(Some("correct fallback".to_owned()));
            fallback.metadata.cwd = candidate.metadata.cwd.clone();
            fallback.messages.push(Message::user("older"));
            fallback.updated_at = 80;
            store.save(&fallback).expect("save fallback");
            let mut changed = writer
                .load(&candidate.id)
                .expect("load candidate for update");
            if changed_field == "cwd" {
                changed.metadata.cwd = Some(other_cwd.to_string_lossy().into_owned());
            } else if changed_field == "history" {
                changed.messages.clear();
                changed.rich_history.clear();
            } else {
                changed.updated_at = 70;
            }
            *store
                .before_latest_read
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(move || {
                writer
                    .save(&changed)
                    .expect("commit between selection and read");
            }));

            let actual = store
                .latest_for_cwd(&cwd)
                .expect("find latest for original directory")
                .expect("fallback remains available");
            assert_eq!(actual.id, fallback.id, "{changed_field}");
            assert_eq!(
                actual.metadata.cwd, fallback.metadata.cwd,
                "{changed_field}"
            );
            assert_eq!(actual.updated_at, fallback.updated_at, "{changed_field}");
        }
    }

    #[test]
    fn mirror_rebuilds_changed_history_before_appending() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("mirror");
        let store = SessionStore::new_with_legacy_home(root.path(), Some(home.clone()))?;
        let mut original = store.create(None);
        original.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        original.messages = vec![
            Message::user("start"),
            Message::assistant("discarded".into()),
        ];
        store.save(&original)?;

        let mut resumed = store.load(&original.id)?;
        resumed.rewind_to(1)?;
        resumed.messages.extend([
            Message::assistant("replacement".into()),
            Message::user("more"),
            Message::assistant("done".into()),
        ]);
        store.save(&resumed)?;

        let path = session_jsonl::legacy_transcript_path(&home, root.path(), &original.id);
        let imported = session_jsonl::import(&path, Some(&original.id))?;
        let native = store.load(&original.id)?;
        assert_eq!(json!(native.messages), json!(resumed.messages));
        assert_eq!(imported.rich_history, native.rich_history);
        Ok(())
    }

    #[test]
    fn mirror_preserves_the_chain_when_the_prompt_exceeds_a_tail_window() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("mirror");
        let store = SessionStore::new_with_legacy_home(root.path(), Some(home.clone()))?;
        let mut session = store.create(None);
        session.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        session.messages.push(Message::user(&"x".repeat(70 * 1024)));
        store.save(&session)?;
        let first_uuid = store.load(&session.id)?.metadata.legacy_mirror_last_uuid;
        assert!(first_uuid.is_some());

        session.messages.push(Message::assistant("answer".into()));
        store.save(&session)?;
        let path = session_jsonl::legacy_transcript_path(&home, root.path(), &session.id);
        let mirror = session_jsonl::read_transcript(&path)?;
        let turns = mirror
            .entries
            .iter()
            .filter(|entry| entry.kind.is_transcript_message())
            .collect::<Vec<_>>();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].uuid, first_uuid);
        assert_eq!(turns[1].parent_uuid, first_uuid);
        assert!(turns[1].timestamp > turns[0].timestamp);
        Ok(())
    }

    #[test]
    fn ordinary_save_detects_an_external_edit_during_staging() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("mirror");
        let store = SessionStore::new_with_legacy_home(root.path(), Some(home.clone()))?;
        let mut session = store.create(Some("before".into()));
        session.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        session.messages.push(Message::user("hello"));
        store.save(&session)?;
        let path = store.path_for(&session.id);
        let mirror = session_jsonl::legacy_transcript_path(&home, root.path(), &session.id);
        let original = fs::read_to_string(&path)?;
        let transcript = fs::read(&mirror)?;
        let external = original.replace("before", "edited");
        assert_ne!(external, original);
        assert_eq!(external.len(), original.len());

        session.messages.push(Message::assistant("answer".into()));
        let commit = store.prepare_save(&session, MAX_NATIVE_SESSION_BYTES, false)?;
        fs::write(&path, &external)?;
        let result = commit();
        assert_eq!(fs::read_to_string(&path)?, external);
        assert!(result.unwrap_err().to_string().contains("changed on disk"));
        assert_eq!(fs::read(&mirror)?, transcript);

        fs::write(&path, original)?;
        store.save(&session)?;
        assert_eq!(store.load(&session.id)?.messages.len(), 2);
        assert_ne!(fs::read(&mirror)?, transcript);
        Ok(())
    }

    #[test]
    fn prepared_rewind_rechecks_the_session_before_commit_and_leaves_the_mirror_intact() {
        let root = tempfile::tempdir().unwrap();
        let store =
            SessionStore::new_with_legacy_home(root.path(), Some(root.path().join("mirror")))
                .unwrap();
        let mut session = store.create(Some("before".to_owned()));
        session.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        session.messages = vec![Message::user("first"), Message::user("second")];
        store.save(&session).unwrap();
        let path = store.path_for(&session.id);
        let mirror = session_jsonl::legacy_transcript_path(
            &root.path().join("mirror"),
            root.path(),
            &session.id,
        );
        let previous = fs::read(&path).unwrap();
        let transcript = fs::read(&mirror).unwrap();
        session.rewind_to(1).unwrap();
        let commit = store.prepare_rewind(&session).unwrap();
        assert_eq!(fs::read(&mirror).unwrap(), transcript);
        let external = String::from_utf8(previous.clone())
            .unwrap()
            .replace("before", "edited");
        assert_ne!(external.as_bytes(), previous);
        assert_eq!(external.len(), previous.len());
        fs::write(&path, &external).unwrap();
        assert!(
            commit()
                .unwrap_err()
                .to_string()
                .contains("changed on disk")
        );
        assert_eq!(fs::read(&path).unwrap(), external.as_bytes());
        assert_eq!(fs::read(&mirror).unwrap(), transcript);
        assert!(store.prepare_rewind(&session).is_err());
        fs::write(&path, &previous).unwrap();
        store.prepare_rewind(&session).unwrap()().unwrap();
        assert_eq!(store.load(&session.id).unwrap().messages.len(), 1);
        assert_ne!(fs::read(&mirror).unwrap(), transcript);
        store.save(&session).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn rewind_rejects_early_and_late_session_locks_and_allows_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        for share in [1, 7] {
            let root = tempfile::tempdir().unwrap();
            let store = SessionStore::new_with_legacy_home(root.path(), None).unwrap();
            let mut session = store.create(None);
            session.messages = vec![Message::user("first"), Message::user("second")];
            store.save(&session).unwrap();
            let path = store.path_for(&session.id);
            let previous = fs::read(&path).unwrap();
            let lock = || {
                fs::File::options()
                    .read(true)
                    .share_mode(share)
                    .open(&path)
                    .unwrap()
            };
            session.rewind_to(1).unwrap();
            let guard = lock();
            assert!(store.prepare_rewind(&session).is_err());
            drop(guard);
            let commit = store.prepare_rewind(&session).unwrap();
            let guard = lock();
            assert!(commit().is_err());
            drop(guard);
            assert_eq!(fs::read(&path).unwrap(), previous);
            store.prepare_rewind(&session).unwrap()().unwrap();
            assert_eq!(store.load(&session.id).unwrap().messages.len(), 1);
        }
    }

    #[test]
    fn failed_save_preserves_the_observed_revision_for_retry() {
        let root = tempfile::tempdir().expect("isolated session store");
        let store = SessionStore::new_with_legacy_home(root.path(), None).expect("store");
        let mut session = store.create(Some("initial".to_owned()));
        store.save(&session).expect("save initial revision");
        let previous = session.store_revision.get(&session.id).expect("revision");
        let path = store.path_for(&session.id);
        let held = path.with_extension("held");
        fs::rename(&path, &held).expect("hold original session file");
        fs::create_dir(&path).expect("block destination with a directory");
        session.name = Some("retry succeeds".to_owned());
        assert!(store.save(&session).is_err());
        assert!(Arc::ptr_eq(
            &previous,
            &session
                .store_revision
                .get(&session.id)
                .expect("retained revision")
        ));
        fs::remove_dir(&path).expect("remove destination obstruction");
        fs::rename(&held, &path).expect("restore original destination");
        store.save(&session).expect("retry with unchanged baseline");
        assert_eq!(
            store.load(&session.id).expect("load updated session").name,
            session.name
        );
    }
}

#[cfg(test)]
mod responses_reasoning_persistence_tests {
    use super::*;
    use crate::api::{
        ResponsesReasoningItem, ResponsesReasoningSource, responses_reasoning::public_jsonl_line,
    };
    use reqwest::Url;

    fn fixture_source() -> ResponsesReasoningSource {
        ResponsesReasoningSource::new(
            &Url::parse("https://responses.example.invalid/v1").expect("fixture URL"),
            "gpt-synthetic-responses",
        )
        .expect("synthetic Responses source")
    }

    pub(super) fn fixture_item() -> ResponsesReasoningItem {
        let mut item = ResponsesReasoningItem::received(&json!({
            "type": "reasoning",
            "id": "rs_session_fixture",
            "status": "completed",
            "encrypted_content": "opaque-session-encrypted-fixture",
            "summary": [{"type": "summary_text", "text": "session summary"}],
        }))
        .expect("synthetic Responses reasoning item");
        let source = fixture_source();
        item.bind_received(&source)
            .expect("bind synthetic Responses source");
        item
    }

    #[test]
    fn native_responses_reasoning_save_load_preserves_encrypted_item_and_source() {
        let root = tempfile::tempdir().expect("isolated native session root");
        let legacy_home = root.path().join("legacy");
        let store = SessionStore::new_with_legacy_home(
            root.path().join("native"),
            Some(legacy_home.clone()),
        )
        .expect("native session store");
        let source = fixture_source();
        let item = fixture_item();
        let mut session = Session::new(Some("synthetic Responses session".to_owned()));
        session.id = "responses-save-load".to_owned();
        session.created_at = 1;
        session.updated_at = 1;
        session.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        session.metadata.rich_provider = Some(ApiFormat::OpenaiResponses);
        session.messages = vec![
            Message::user("synthetic prompt"),
            Message::assistant("synthetic answer".to_owned()),
        ];
        session.rich_history = vec![
            RichMessage::user("synthetic prompt"),
            RichMessage {
                role: "assistant".to_owned(),
                content: vec![
                    ContentBlock::ResponsesReasoning(item.clone()),
                    ContentBlock::Text("synthetic answer".to_owned()),
                ],
                is_meta: None,
            },
        ];

        store
            .save(&session)
            .expect("save synthetic Responses session");
        let loaded = store
            .load("responses-save-load")
            .expect("load synthetic Responses session");
        let loaded_item = match &loaded.rich_history[1].content[0] {
            ContentBlock::ResponsesReasoning(item) => item,
            other => panic!("expected native Responses reasoning, got {other:?}"),
        };

        assert_eq!(loaded_item, &item);
        assert_eq!(
            loaded_item
                .replay_value()
                .expect("loaded item should retain opaque replay state")["encrypted_content"],
            "opaque-session-encrypted-fixture"
        );
        loaded_item
            .check_source(&source)
            .expect("loaded item should retain its verified source");

        let replayed = loaded
            .replay_history_for_provider(ApiFormat::OpenaiResponses)
            .expect("matching OpenAI Responses replay");
        let replayed_item = match &replayed[1].content[0] {
            ContentBlock::ResponsesReasoning(item) => item,
            other => panic!("expected replayable native Responses reasoning, got {other:?}"),
        };
        assert_eq!(
            replayed_item
                .replay_value()
                .expect("matching replay should retain opaque state")["id"],
            "rs_session_fixture"
        );

        let mirror_path =
            session_jsonl::legacy_transcript_path(&legacy_home, root.path(), &session.id);
        let mirror_contents =
            fs::read_to_string(&mirror_path).expect("saved session should write legacy mirror");
        assert!(mirror_contents.contains("opaque-session-encrypted-fixture"));
        for line in mirror_contents.lines() {
            let public_line =
                public_jsonl_line(line.as_bytes()).expect("public projection for mirror line");
            let public_text = String::from_utf8(public_line).expect("projected line UTF-8");
            assert!(!public_text.contains("opaque-session-encrypted-fixture"));
            assert!(!public_text.contains("codeness_responses_reasoning"));
            assert!(!public_text.contains("endpoint_sha256"));
        }
    }

    #[test]
    fn native_responses_reasoning_replay_rejects_incompatible_provider_provenance_or_divergence() {
        let source = fixture_source();
        let mut session = Session::new(None);
        session.id = "responses-provider-guard".to_owned();
        session.metadata.rich_provider = Some(ApiFormat::OpenaiResponses);
        session.messages = vec![
            Message::user("synthetic prompt"),
            Message::assistant("synthetic answer".to_owned()),
        ];
        session.rich_history = vec![
            RichMessage::user("synthetic prompt"),
            RichMessage {
                role: "assistant".to_owned(),
                content: vec![
                    ContentBlock::ResponsesReasoning(fixture_item()),
                    ContentBlock::Text("synthetic answer".to_owned()),
                ],
                is_meta: None,
            },
        ];

        source
            .check_item_for_test(&session.rich_history[1])
            .expect("fixture source should match fixture item");
        assert!(
            session
                .replay_history_for_provider(ApiFormat::Openai)
                .is_err()
        );
        assert!(
            session
                .replay_history_for_provider(ApiFormat::Anthropic)
                .is_err()
        );

        let mut missing_provenance = session.clone();
        missing_provenance.metadata.rich_provider = None;
        assert!(
            missing_provenance
                .replay_history_for_provider(ApiFormat::OpenaiResponses)
                .is_err()
        );

        let mut diverged = session.clone();
        diverged
            .messages
            .push(Message::user("unaligned text-only turn"));
        assert!(
            diverged
                .replay_history_for_provider(ApiFormat::OpenaiResponses)
                .is_err()
        );
    }

    #[test]
    fn native_responses_reasoning_resume_wire_history_preserves_opaque_blocks() {
        let item = fixture_item();
        let mut session = Session::new(None);
        session.id = "responses-resume-wire".to_owned();
        session.resumed_history_len = 2;
        let request = vec![
            RichMessage::user("synthetic prompt"),
            RichMessage {
                role: "assistant".to_owned(),
                content: vec![
                    ContentBlock::ResponsesReasoning(item.clone()),
                    ContentBlock::Text("synthetic answer".to_owned()),
                ],
                is_meta: None,
            },
        ];

        let wire = session.resume_wire_history(request.clone(), 2);
        assert_eq!(wire.len(), request.len());
        assert_eq!(wire[1].role, "assistant");
        match &wire[1].content[0] {
            ContentBlock::ResponsesReasoning(wire_item) => assert_eq!(wire_item, &item),
            other => panic!("expected preserved native Responses reasoning, got {other:?}"),
        }
        assert_eq!(
            serde_json::to_value(&wire).expect("serialize wire history"),
            serde_json::to_value(&request).expect("serialize request history")
        );
    }

    trait ResponsesSourceTestExt {
        fn check_item_for_test(&self, message: &RichMessage) -> Result<()>;
    }

    impl ResponsesSourceTestExt for ResponsesReasoningSource {
        fn check_item_for_test(&self, message: &RichMessage) -> Result<()> {
            match &message.content[0] {
                ContentBlock::ResponsesReasoning(item) => item.check_source(self),
                _ => bail!("fixture message did not contain native Responses reasoning"),
            }
        }
    }
}
