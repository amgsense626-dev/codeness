//! The plan-file store: `src/utils/plans.ts`.
//!
//! Legacy keeps plan files outside the conversation, in a plans directory, so a
//! plan survives `/clear`, compaction, a resume and a fork. `PlanModeState`
//! (`rust/plan_mode_state.rs`) carries the live mode and a slug; this module
//! owns the *store* half: where the directory is, what a plan
//! file is called, how a resumed transcript names its old slug, and how a fork
//! keeps the two sessions from clobbering one file.
//!
//! # Slug spelling, measured
//!
//! Legacy's `getPlanSlug()` (`plans.ts:32-49`) generates a `word-word-word`
//! slug with `generateWordSlug()` and retries up to ten times when the file
//! already exists. This port binds the slug to the session identity instead
//! (`main.rs` installs the session id, or `api::process_session_id()` when
//! persistence is off). That is not an oversight: two fixtures pin it —
//! `tests/attach_lane_r81.rs::plan_mode_reminder_reports_an_existing_plan_file`
//! seeds `config/plans/lane-r81-plan.md` and expects `--session-id
//! lane-r81-plan` to name exactly that file, and
//! `tests/planmode_lane_r82.rs::the_plan_file_path_does_not_depend_on_session_persistence`
//! expects a `digits-digits-digits` file name on both persistence shapes. The
//! word-slug retry is therefore kept as [`unique_plan_slug`] for callers that
//! generate a *fresh* slug (the fork path), while resume restores whatever slug
//! the transcript recorded.
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::plan_mode_state::PlanModeState;
use crate::session_jsonl::{EntryKind, TranscriptBlock, TranscriptEntry};
use crate::words::{Rng, generate_word_slug};

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PlanModeState {
    /// `getPlanFilePath`: `<plansDirectory>/<slug>.md`, or `None` when no slug
    /// has been assigned to this session yet.
    pub fn plan_file_path(&self) -> Option<PathBuf> {
        self.plan_slug()
            .map(|slug| plan_file_path(self.plans_directory(), slug, None))
    }

    /// `getPlan`: the current plan file contents, if it exists.
    pub fn read_plan(&self) -> Option<String> {
        let path = self.plan_file_path()?;
        read_plan_file(&path)
    }

    /// Write the plan to the session's plan file, creating the directory.
    pub fn write_plan(&self, content: &str) -> anyhow::Result<PathBuf> {
        let path = self
            .plan_file_path()
            .ok_or_else(|| anyhow::anyhow!("no plan file is assigned to this session"))?;
        write_plan_file(&path, content)?;
        Ok(path)
    }
}

/// `MAX_SLUG_RETRIES` (`plans.ts:25`).
pub const MAX_SLUG_RETRIES: usize = 10;

/// `EXIT_PLAN_MODE_V2_TOOL_NAME` (`src/tools/ExitPlanModeTool/constants.ts`),
/// the tool name whose `input.plan` is one of the three recovery sources.
pub const EXIT_PLAN_MODE_TOOL_NAME: &str = "ExitPlanMode";

/// Bound model-authored plan files before allocating their contents. Plans are
/// displayed in the TUI and submitted back through the tool layer, so a
/// malformed or unexpectedly large file must fail closed like any other read
/// error.
const MAX_PLAN_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// `getPlansDirectory()` (`plans.ts:79-111`): the directory plan files live in.
///
/// * unset/empty setting -> `<config home>/plans`;
/// * a `plansDirectory` setting is resolved against `cwd` and must stay inside
///   it, otherwise the legacy path-traversal guard logs and falls back to the
///   config-home directory;
/// * the directory is created best-effort, as `mkdirSync(..., {recursive:true})`
///   is in legacy.
///
/// `setting.is_some_and(|s| !s.is_empty())` mirrors JS truthiness: an empty
/// string is falsy and does NOT arm the setting.
pub fn plans_directory(config_home: &Path, cwd: &Path, setting: Option<&str>) -> PathBuf {
    let default = config_home.join("plans");
    let Some(setting) = setting.filter(|value| !value.is_empty()) else {
        let _ = fs::create_dir_all(&default);
        return default;
    };
    let candidate = Path::new(setting);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    // `path.resolve` collapses `.`/`..` lexically BEFORE the traversal check;
    // `Path::starts_with` alone would accept `<cwd>/../outside` because its
    // component prefix still matches. Normalize first, then compare
    // component-wise (`resolved.startsWith(cwd + sep) || resolved === cwd`).
    let resolved = normalize_lexically(&resolved);
    let canonical_cwd = canonicalize_nearest_existing(cwd);
    let canonical_resolved = canonicalize_nearest_existing(&resolved);
    if !path_is_within(&canonical_resolved, &canonical_cwd) {
        let _ = fs::create_dir_all(&default);
        return default;
    }
    let _ = fs::create_dir_all(&resolved);
    resolved
}

/// Node's `path.resolve`/`path.normalize` shape: drop `.`, fold `..` into the
/// preceding component, keep the root/prefix.
fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Canonicalize the longest existing prefix, then re-attach the missing tail.
/// This catches a symlinked plans directory before `create_dir_all` follows
/// it, while still allowing a directory that does not exist yet.
fn canonicalize_nearest_existing(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    let mut tail: Vec<PathBuf> = Vec::new();
    loop {
        if let Ok(mut resolved) = fs::canonicalize(&current) {
            for component in tail.iter().rev() {
                resolved.push(component);
            }
            return normalize_lexically(&resolved);
        }
        let (Some(parent), Some(name)) = (current.parent(), current.file_name()) else {
            return normalize_lexically(path);
        };
        tail.push(PathBuf::from(name));
        current = parent.to_path_buf();
    }
}

fn path_is_within(path: &Path, root: &Path) -> bool {
    let comparable = |value: &Path| {
        crate::fs_operations::normalize_path_for_comparison(&value.to_string_lossy(), cfg!(windows))
    };
    let path = comparable(path);
    let root = comparable(root);
    if path == root {
        return true;
    }
    let separator = std::path::MAIN_SEPARATOR;
    let mut prefix = root;
    if !prefix.ends_with(separator) {
        prefix.push(separator);
    }
    path.starts_with(&prefix)
}

const MAX_PLAN_COMPONENT_LEN: usize = 96;

fn plan_component_hash(value: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn is_reserved_windows_stem(stem: &str) -> bool {
    let stem = stem.to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|digit| digit.len() == 1 && matches!(digit.as_bytes()[0], b'1'..=b'9'))
}

/// A transcript or session file is untrusted input. Plan slugs are generated
/// as `word-word-word`, so any separator, device name, or other filename
/// spelling is normalized to one safe component and suffixed with a stable
/// hash. Valid generated slugs are returned byte-for-byte.
fn safe_plan_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let truncated: String = cleaned.chars().take(MAX_PLAN_COMPONENT_LEN).collect();
    let needs_disambiguation =
        truncated != raw || truncated.is_empty() || is_reserved_windows_stem(&truncated);
    if !needs_disambiguation {
        return truncated;
    }
    let base = if truncated.is_empty() {
        "plan"
    } else {
        truncated.as_str()
    };
    format!("{base}-{:016x}", plan_component_hash(raw))
}

/// `join(getPlansDirectory(), `${planSlug}.md`)`, with the subagent suffix
/// (`plans.ts:113-129`): `{slug}-agent-{agentId}.md`.
///
/// The suffix is unreachable in this port today because agent contexts cannot
/// enter plan mode (`EnterPlanMode` rejects them), but it is the store's file
/// format and is pinned by a unit test rather than left to be re-derived.
/// Legacy decides with `if (!agentId)`, so an EMPTY id is the main
/// conversation's `{slug}.md`, never `{slug}-agent-.md`.
pub fn plan_file_name(slug: &str, agent_id: Option<&str>) -> String {
    let slug = safe_plan_component(slug);
    match agent_id.filter(|agent_id| !agent_id.is_empty()) {
        Some(agent_id) => format!("{slug}-agent-{}.md", safe_plan_component(agent_id)),
        None => format!("{slug}.md"),
    }
}

/// `getPlanFilePath()` (`plans.ts:119-129`) for an explicit directory/slug.
pub fn plan_file_path(plans_dir: &Path, slug: &str, agent_id: Option<&str>) -> PathBuf {
    plans_dir.join(plan_file_name(slug, agent_id))
}

/// `getPlanSlug()`'s collision loop (`plans.ts:37-47`): draw a word slug, and
/// if that plan file exists draw again, at most [`MAX_SLUG_RETRIES`] times.
///
/// Legacy does not fail when every draw collides: the loop exits and the LAST
/// generated slug is used. That quirk is preserved.
pub fn unique_plan_slug<R: Rng>(plans_dir: &Path, rng: &mut R) -> String {
    let mut slug = String::new();
    for _ in 0..MAX_SLUG_RETRIES {
        slug = generate_word_slug(rng);
        if !plan_file_path(plans_dir, &slug, None).exists() {
            break;
        }
    }
    slug
}

/// `getPlan()` (`plans.ts:135-144`): file contents, or `None` on any read
/// failure. Legacy distinguishes ENOENT from other errors only to log; the
/// caller-visible answer is `null` either way.
pub fn read_plan_file(path: &Path) -> Option<String> {
    read_plan_file_result(path).ok()
}

fn read_plan_file_result(path: &Path) -> io::Result<String> {
    read_plan_file_result_with_limit(path, MAX_PLAN_FILE_BYTES)
}

fn read_plan_file_result_with_limit(path: &Path, max_bytes: u64) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "plan path is not a regular file",
        ));
    }
    let bytes = read_plan_bytes_from_reader(file, metadata.len(), max_bytes)?;
    String::from_utf8(bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("plan is not UTF-8: {error}"),
        )
    })
}

fn read_plan_bytes_from_reader(
    mut reader: impl Read,
    initial_len: u64,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    if initial_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "plan exceeds the configured size limit",
        ));
    }
    let capacity = usize::try_from(initial_len.min(max_bytes)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "plan exceeds the configured size limit",
        ));
    }
    Ok(bytes)
}

/// The write half of `ExitPlanMode` (`permissions.rs::write_plan`): create the
/// directory, then commit UTF-8 through the shared atomic writer. A crash or
/// failed rename leaves the previous plan intact instead of truncating it.
pub fn write_plan_file(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::fs_atomic::write_atomic(
        path,
        content.as_bytes(),
        &crate::fs_atomic::WriteOptions::default(),
    )
    .map_err(|error| std::io::Error::other(error.to_string()))
}

/// `getSlugFromLog()` (`plans.ts:149-151`): the FIRST transcript entry that
/// carries a slug. Empty strings are falsy in JS and are skipped here too.
pub fn slug_from_transcript(entries: &[TranscriptEntry]) -> Option<String> {
    entries
        .iter()
        .find_map(|entry| entry.slug.as_deref().filter(|slug| !slug.is_empty()))
        .map(str::to_owned)
}

/// `recoverPlanFromMessages()` (`plans.ts:279-326`), newest entry first.
///
/// Three shapes, exactly as legacy documents them:
/// 1. an `ExitPlanMode` `tool_use` whose `input.plan` is a non-empty string;
/// 2. a user entry with a non-empty `planContent` field;
/// 3. an `attachment` entry of type `plan_file_reference` with a non-empty
///    `planContent`.
pub fn recover_plan_from_transcript(entries: &[TranscriptEntry]) -> Option<String> {
    for entry in entries.iter().rev() {
        match entry.kind {
            EntryKind::Assistant => {
                for block in &entry.blocks {
                    if let TranscriptBlock::ToolUse { name, input, .. } = block
                        && name == EXIT_PLAN_MODE_TOOL_NAME
                        && let Some(plan) = input
                            .get("plan")
                            .and_then(Value::as_str)
                            .filter(|plan| !plan.is_empty())
                    {
                        return Some(plan.to_owned());
                    }
                }
            }
            EntryKind::User => {
                if let Some(plan) = entry
                    .raw
                    .get("planContent")
                    .and_then(Value::as_str)
                    .filter(|plan| !plan.is_empty())
                {
                    return Some(plan.to_owned());
                }
            }
            EntryKind::Attachment => {
                let attachment = entry.raw.get("attachment");
                let is_plan_reference = attachment
                    .and_then(|attachment| attachment.get("type"))
                    .and_then(Value::as_str)
                    == Some("plan_file_reference");
                if is_plan_reference
                    && let Some(plan) = attachment
                        .and_then(|attachment| attachment.get("planContent"))
                        .and_then(Value::as_str)
                        .filter(|plan| !plan.is_empty())
                {
                    return Some(plan.to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

/// `findFileSnapshotEntry(messages, 'plan')` (`plans.ts:332-353`): the most
/// recent `file_snapshot` system entry, and within it the `plan` row.
///
/// Legacy's guard includes `'snapshotFiles' in msg`, so an entry that is a
/// `file_snapshot` but carries no `snapshotFiles` is SKIPPED and the scan
/// continues backwards. Only a snapshot that has the array ends the scan, and
/// within it `return files.find(...)` never walks further back.
fn find_file_snapshot_plan(entries: &[TranscriptEntry]) -> Option<String> {
    for entry in entries.iter().rev() {
        if entry.kind != EntryKind::System || entry.subtype.as_deref() != Some("file_snapshot") {
            continue;
        }
        let Some(files) = entry.raw.get("snapshotFiles").and_then(Value::as_array) else {
            continue;
        };
        let plan = files
            .iter()
            .find(|file| file.get("key").and_then(Value::as_str) == Some("plan"))?;
        return plan
            .get("content")
            .and_then(Value::as_str)
            .filter(|content| !content.is_empty())
            .map(str::to_owned);
    }
    None
}

/// What a resume learned about the session's plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumedPlan {
    /// The slug the resumed session must install.
    pub slug: String,
    /// Whether the plan file is on disk after the restore attempt.
    pub file_exists: bool,
}

/// `getEnvironmentKind()` (`outputsScanner.ts:20-27`): recovery is allowed only
/// for `byoc` / `anthropic_cloud` sessions, because local files persist.
pub fn is_remote_environment(value: Option<&str>) -> bool {
    matches!(value, Some("byoc" | "anthropic_cloud"))
}

/// `copyPlanForResume()`'s READ + recovery half (`plans.ts:177-230`) for a slug
/// the caller already knows — either `getSlugFromLog`'s answer or the Rust
/// session's recorded `metadata.plan_slug`, which is this port's name for the
/// same thing.
///
/// Legacy's shape is one flow, not two: read the file, and only a read that
/// fails with ENOENT may recover (and only in a remote environment). A read
/// that fails any other way — a directory at the plan path, an unreadable
/// file — is logged and answered `false` WITHOUT recovery (`:183-187`), so a
/// path that merely *exists* is not a restored plan.
pub fn restore_plan_file(
    plans_dir: &Path,
    slug: &str,
    entries: &[TranscriptEntry],
    remote: bool,
) -> bool {
    let path = plan_file_path(plans_dir, slug, None);
    match read_plan_file_result(&path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !remote {
                return false;
            }
            let recovered =
                find_file_snapshot_plan(entries).or_else(|| recover_plan_from_transcript(entries));
            recovered
                .as_deref()
                .is_some_and(|plan| write_plan_file(&path, plan).is_ok())
        }
        Err(_) => false,
    }
}

/// `copyPlanForResume()` (`plans.ts:164-231`).
///
/// The slug restore is unconditional, matching legacy's `setPlanSlug` before
/// the read. The *recovery* write is remote-only: in a local session a missing
/// plan file stays missing (legacy `:189-191`). Recovery prefers the newest
/// file snapshot, then the three message shapes. The read/recover decision
/// itself is [`restore_plan_file`], shared with the known-slug caller so both
/// paths answer legacy's ENOENT rule identically.
pub fn plan_for_resume(
    plans_dir: &Path,
    entries: &[TranscriptEntry],
    remote: bool,
) -> Option<ResumedPlan> {
    let slug = slug_from_transcript(entries)?;
    let file_exists = restore_plan_file(plans_dir, &slug, entries, remote);
    Some(ResumedPlan { slug, file_exists })
}

/// `copyPlanForFork()` (`plans.ts:239-264`): copy the source plan to the fork's
/// own file. A missing source (or any I/O error) answers `false`, as legacy's
/// ENOENT arm does.
pub fn copy_plan_for_fork(plans_dir: &Path, source_slug: &str, new_slug: &str) -> bool {
    let source = plan_file_path(plans_dir, source_slug, None);
    let target = plan_file_path(plans_dir, new_slug, None);
    if let Some(parent) = target.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    fs::copy(source, target).is_ok()
}

/// `persistFileSnapshotIfRemote` (`plans.ts:360-397`) — the tool-layer CALL
/// half. Legacy fires it from `ExitPlanModeV2Tool.call` right after an edited
/// plan is written to disk (`ExitPlanModeV2Tool.ts:256-261`); the remote gate
/// is INSIDE the function (`getEnvironmentKind() === null` -> return,
/// `plans.ts:361-363`), so a local session never snapshots — its plan file
/// persists on its own.
///
/// The transcript WRITE belongs to the session host (`main.rs`'s
/// `persist_file_snapshot_if_remote` + `file_snapshot_entry`), which owns the
/// `Session`. This half therefore queues the plan path process-wide; the host
/// drains [`take_pending_file_snapshots`] at turn commit and appends the
/// `file_snapshot` entry, mirroring legacy's fire-and-forget
/// `void persistFileSnapshotIfRemote()` -> `recordTranscript`. Returns whether
/// a snapshot was queued; never fails, as legacy's catch-all `logError` arm.
pub fn persist_file_snapshot_if_remote(plan_path: Option<&Path>) -> bool {
    persist_file_snapshot_if_remote_in(
        plan_path,
        std::env::var("CLAUDE_CODE_ENVIRONMENT_KIND")
            .ok()
            .as_deref(),
    )
}

/// [`persist_file_snapshot_if_remote`] with the environment kind injected, so
/// tests never touch the process environment. `CLAUDE_CODE_ENVIRONMENT_KIND`
/// is the variable legacy's `getEnvironmentKind` reads
/// (`outputsScanner.ts:25-27`).
pub fn persist_file_snapshot_if_remote_in(
    plan_path: Option<&Path>,
    environment_kind: Option<&str>,
) -> bool {
    if !is_remote_environment(environment_kind) {
        return false;
    }
    let Some(plan_path) = plan_path else {
        return false;
    };
    // `const plan = getPlan(); if (plan)` (`plans.ts:368-379`): a missing OR
    // EMPTY plan file is falsy and snapshots nothing.
    if read_plan_file(plan_path).is_none_or(|plan| plan.is_empty()) {
        return false;
    }
    pending_file_snapshots()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(plan_path.to_path_buf());
    true
}

/// Drain the plan paths queued by [`persist_file_snapshot_if_remote`] since
/// the last call. The session host appends one `file_snapshot` transcript
/// entry per path (its writer re-reads the plan, as legacy's `getPlan()` read
/// happens inside the writer) and saves the session.
pub fn take_pending_file_snapshots() -> Vec<PathBuf> {
    std::mem::take(
        &mut *pending_file_snapshots()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// Process-wide because the tool layer (`plan_mode::exit`) has no `Session`
/// handle — the same shape as `tty.rs`'s `transcript_sink` global, and for the
/// same reason: the host owns the session, the tools only report to it.
fn pending_file_snapshots() -> &'static std::sync::Mutex<Vec<PathBuf>> {
    static PENDING: std::sync::OnceLock<std::sync::Mutex<Vec<PathBuf>>> =
        std::sync::OnceLock::new();
    PENDING.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

#[cfg(test)]
mod plan_file_read_bounds_tests {
    use super::{read_plan_bytes_from_reader, read_plan_file_result_with_limit};
    use std::io::{self, Cursor, Read};

    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        consumed: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.inner.read(buffer)?;
            self.consumed += count;
            Ok(count)
        }
    }

    #[test]
    fn plan_reader_accepts_exact_limit_and_rejects_one_byte_over() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("plan.md");
        std::fs::write(&path, vec![b'x'; 16]).unwrap();
        assert_eq!(
            read_plan_file_result_with_limit(&path, 16).unwrap().len(),
            16
        );
        std::fs::write(&path, vec![b'x'; 17]).unwrap();
        assert!(read_plan_file_result_with_limit(&path, 16).is_err());
        assert_eq!(std::fs::read(&path).unwrap().len(), 17);
    }

    #[test]
    fn plan_reader_stops_at_cap_plus_one_when_file_grows_after_metadata() {
        let mut reader = CountingReader {
            inner: Cursor::new(vec![b'x'; 32]),
            consumed: 0,
        };
        let error = read_plan_bytes_from_reader(&mut reader, 4, 4).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(reader.consumed, 5);
    }

    #[test]
    fn initially_oversized_plan_is_rejected_without_reading() {
        let mut reader = CountingReader {
            inner: Cursor::new(vec![b'x'; 32]),
            consumed: 0,
        };
        let error = read_plan_bytes_from_reader(&mut reader, 5, 4).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(reader.consumed, 0);
    }
}
