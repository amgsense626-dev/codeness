//! On-disk file checkpoints used by conversation rewind.
//!
//! The TypeScript client keeps file checkpoints under
//! `<config>/file-history/<session-id>/`.  Conversation checkpoints in
//! `session.rs` only retain messages, which meant that rewinding a Rust
//! session could leave edits made by the model on disk.  This module ports
//! the durable part of `src/utils/fileHistory.ts`: content and permissions
//! are copied before an edit, snapshots record the backup version (or a
//! missing-file marker), and rewind restores or removes the original path.
//!
//! The type is deliberately independent from the TUI.  A caller can keep one
//! alongside a [`crate::session::Session`], call [`FileHistory::snapshot`]
//! before each user turn and [`FileHistory::track_edit`] immediately before a
//! write.  The manifest is persisted atomically, so a process restart can
//! reopen the same history and still restore an earlier turn.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use fs4::{FileExt, TryLockError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::session_jsonl::{EntryKind, LegacyTranscript};
use crate::tools::shell_mutations::{self, ScriptSource, ShellDialect};

const MAX_SNAPSHOTS: usize = 100;
/// Bounds for the pre-shell scan: scripts can invoke further scripts, and a
/// backup trigger must not let a pathological chain stall the tool call.
const MAX_NESTED_SCRIPT_DEPTH: usize = 4;
const MAX_NESTED_SCRIPTS: usize = 16;
const MAX_SCRIPT_BYTES: u64 = 256 * 1024;
/// Bound whole-document comparisons and text reads used by history previews.
/// Large files are conservatively treated as changed instead of allocating a
/// pair of unbounded buffers during a TUI/status query.
const MAX_HISTORY_COMPARE_BYTES: u64 = 64 * 1024 * 1024;
const HISTORY_COMPARE_CHUNK_BYTES: usize = 8 * 1024;
/// Manifests should remain small even if an on-disk file is replaced with a
/// hostile document. The writer enforces the same limit as the reader so a
/// valid local history can always be reopened.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MANIFEST_FILE: &str = "manifest.json";
const MANIFEST_LOCK_FILE: &str = "manifest.json.lock";
const MANIFEST_LOCK_WAIT: Duration = Duration::from_secs(5);
/// Bumped when the manifest layout changes. Version 0 is a manifest written
/// before the field existed; its timestamps are epoch milliseconds instead of
/// the legacy ISO-8601 strings, and both are accepted on read.
const MANIFEST_VERSION: u32 = 1;

/// A backup for one tracked file. `None` means that the file did not exist at
/// this snapshot, matching the legacy null backup marker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHistoryBackup {
    #[serde(rename = "backupFileName")]
    pub backup_file_name: Option<String>,
    pub version: u32,
    #[serde(
        rename = "backupTime",
        default,
        deserialize_with = "deserialize_legacy_time",
        serialize_with = "serialize_legacy_time"
    )]
    pub backup_time: u64,
}

/// The file versions captured immediately before a user turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHistorySnapshot {
    #[serde(rename = "messageId")]
    pub message_id: String,
    #[serde(rename = "trackedFileBackups")]
    pub tracked_file_backups: BTreeMap<String, FileHistoryBackup>,
    #[serde(
        default,
        deserialize_with = "deserialize_legacy_time",
        serialize_with = "serialize_legacy_time"
    )]
    pub timestamp: u64,
}

/// One legacy `file-history-snapshot` JSONL record
/// (`FileHistorySnapshotMessage`, `src/types/logs.ts:188-193`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyFileHistorySnapshot {
    pub message_id: String,
    pub snapshot: FileHistorySnapshot,
    #[serde(default)]
    pub is_snapshot_update: bool,
}

/// The part of a legacy transcript that `fileHistoryRestoreStateFromLog` and
/// `copyFileHistoryForResume` consume: the reconstructed snapshot chain and
/// the session id the latter reads from the last message
/// (`src/utils/fileHistory.ts:931-933`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyFileHistoryLog {
    pub previous_session_id: Option<String>,
    pub snapshots: Vec<FileHistorySnapshot>,
}

/// Outcome of [`FileHistory::resume_legacy_log_from`]. The failed-snapshot count
/// mirrors `copyFileHistoryForResume`'s `failedSnapshots`
/// (`src/utils/fileHistory.ts:962,1031-1042`): a snapshot is dropped when any
/// of its backup files cannot be linked or copied.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyResumeReport {
    pub snapshots_restored: usize,
    pub snapshots_skipped: usize,
    pub backups_linked: usize,
    pub backups_copied: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct FileHistoryManifest {
    #[serde(default)]
    version: u32,
    snapshots: Vec<FileHistorySnapshot>,
    tracked_files: BTreeSet<String>,
    #[serde(default)]
    snapshot_sequence: u64,
}

/// Result of restoring a snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub files_changed: Vec<PathBuf>,
}

/// Textual rewind permits older conversations without a checkpoint. A
/// confirmed code restore must find the exact checkpoint selected in the UI.
#[derive(Clone, Copy)]
pub(crate) enum MissingSnapshot {
    Allow,
    Reject,
}

struct RestoreChange {
    path: PathBuf,
    exists: bool,
    backup: Option<PathBuf>,
}

/// Result of the pre-shell mutation trigger.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellTrackReport {
    /// Files whose pre-command bytes are now recorded in the latest snapshot.
    pub targets: Vec<PathBuf>,
    /// Script bodies (inline or file) scanned while resolving the command.
    pub scripts_scanned: usize,
    /// Candidates whose backup could not be written. A single failure is
    /// non-fatal, matching legacy's log-and-continue trigger.
    pub failed_edits: usize,
}

/// Result of computing the lightweight line diff used by rewind previews.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffStats {
    pub files_changed: Vec<PathBuf>,
    pub insertions: usize,
    pub deletions: usize,
}

/// Durable per-session file history.
#[derive(Clone, Debug)]
pub struct FileHistory {
    config_dir: PathBuf,
    session_id: String,
    cwd: PathBuf,
    snapshots: Vec<FileHistorySnapshot>,
    tracked_files: BTreeSet<String>,
    snapshot_sequence: u64,
    /// Whether [`FileHistory::open`] found an existing manifest. Legacy
    /// restores snapshot state from the transcript on every resume; the Rust
    /// manifest is the durable copy, so a legacy import is only read once, on
    /// the first open that has no manifest yet.
    loaded: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl FileHistory {
    /// Open a history, loading its manifest if one exists.
    pub fn open(
        config_dir: impl Into<PathBuf>,
        session_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
    ) -> Result<Self> {
        let config_dir = config_dir.into();
        let session_id = session_id.into();
        crate::session::validate_session_id(&session_id)?;
        let cwd = cwd.into();
        let mut history = Self {
            config_dir,
            session_id,
            cwd,
            snapshots: Vec::new(),
            tracked_files: BTreeSet::new(),
            snapshot_sequence: 0,
            loaded: false,
        };
        let manifest = history.manifest_path();
        match read_history_text_bounded_with_limit(&manifest, MAX_MANIFEST_BYTES) {
            Ok(Some(bytes)) => {
                let saved: FileHistoryManifest =
                    serde_json::from_str(&bytes).with_context(|| {
                        format!("invalid file history manifest {}", manifest.display())
                    })?;
                if saved.version > MANIFEST_VERSION {
                    bail!(
                        "file history manifest {} uses unsupported version {} (this build writes {MANIFEST_VERSION})",
                        manifest.display(),
                        saved.version
                    );
                }
                validate_snapshot_backup_names(&saved.snapshots)?;
                history.snapshots = saved.snapshots;
                history.tracked_files = saved.tracked_files;
                history.snapshot_sequence =
                    saved.snapshot_sequence.max(history.snapshots.len() as u64);
                history.loaded = true;
            }
            Ok(None) => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not read {}", manifest.display()));
            }
        }
        Ok(history)
    }

    /// Refresh this in-memory view while the session manifest lock is held.
    /// This is deliberately strict: writers never replace a damaged,
    /// unsupported or oversized manifest with an empty default.
    fn refresh_manifest_locked(&mut self) -> Result<()> {
        let manifest = self.manifest_path();
        match read_history_text_bounded_with_limit(&manifest, MAX_MANIFEST_BYTES) {
            Ok(Some(contents)) => {
                let saved: FileHistoryManifest =
                    serde_json::from_str(&contents).with_context(|| {
                        format!("invalid file history manifest {}", manifest.display())
                    })?;
                if saved.version > MANIFEST_VERSION {
                    bail!(
                        "file history manifest {} uses unsupported version {} (this build writes {MANIFEST_VERSION})",
                        manifest.display(),
                        saved.version
                    );
                }
                validate_snapshot_backup_names(&saved.snapshots)?;
                self.snapshots = saved.snapshots;
                self.tracked_files = saved.tracked_files;
                self.snapshot_sequence = saved.snapshot_sequence.max(self.snapshots.len() as u64);
                self.loaded = true;
            }
            Ok(None) => {
                self.snapshots.clear();
                self.tracked_files.clear();
                self.snapshot_sequence = 0;
                self.loaded = false;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not read {}", manifest.display()));
            }
        }
        Ok(())
    }

    /// Open a history using the same config-home convention as the legacy
    /// implementation (`CLAUDE_CONFIG_DIR`, then `~/.codeness`).
    ///
    /// Delegates to [`crate::session::legacy_config_home`] so the env-priority
    /// and NFC-normalization rules live in one place (`getClaudeConfigHomeDir`,
    /// `src/utils/envUtils.ts:7-14`). The empty-string value is treated as
    /// unset there; see its doc comment for why that deviation from legacy's
    /// `??` is safe.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn open_default(session_id: impl Into<String>, cwd: impl Into<PathBuf>) -> Result<Self> {
        let config_dir = crate::session::legacy_config_home()?;
        Self::open(config_dir, session_id, cwd)
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn snapshots(&self) -> &[FileHistorySnapshot] {
        &self.snapshots
    }

    pub fn tracked_files(&self) -> impl Iterator<Item = &str> {
        self.tracked_files.iter().map(String::as_str)
    }

    pub fn snapshot_sequence(&self) -> u64 {
        self.snapshot_sequence
    }

    /// Whether this history already had a manifest when it was opened. The
    /// legacy import path uses this to restore transcript snapshots exactly
    /// once instead of re-reading the source JSONL on every resume.
    pub fn was_loaded(&self) -> bool {
        self.loaded
    }

    /// Legacy `fileHistoryCanRestore` (`src/utils/fileHistory.ts:399-408`):
    /// a message is restorable when some snapshot carries its id.
    pub fn can_restore(&self, message_id: &str) -> bool {
        self.snapshots
            .iter()
            .any(|snapshot| snapshot.message_id == message_id)
    }

    /// Rebuild the state from a legacy `fileHistorySnapshots` array.
    ///
    /// Mirrors `fileHistoryRestoreStateFromLog`
    /// (`src/utils/fileHistory.ts:888-917`): absolute tracking paths are
    /// shortened relative to the original cwd, `trackedFiles` is rebuilt as the
    /// union of every snapshot's keys, and the sequence restarts at the number
    /// of restored snapshots. Legacy keeps this in memory; Rust persists it in
    /// the manifest so the restored history survives the next process.
    pub fn restore_from_log(&mut self, snapshots: &[FileHistorySnapshot]) -> Result<()> {
        let _guard = self.lock_manifest()?;
        if self.loaded {
            self.refresh_manifest_locked()?;
        } else if read_history_text_bounded_with_limit(&self.manifest_path(), MAX_MANIFEST_BYTES)?
            .is_some()
        {
            // A peer completed first-run import after this instance opened.
            // Keep its committed manifest rather than overwriting it with this
            // instance's stale `was_loaded == false` decision.
            self.refresh_manifest_locked()?;
            return Ok(());
        }
        self.restore_from_log_locked(snapshots)
    }

    /// Replace this manifest with a transcript projection while the persistent
    /// session guard is held.
    fn restore_from_log_locked(&mut self, snapshots: &[FileHistorySnapshot]) -> Result<()> {
        let mut restored = Vec::with_capacity(snapshots.len());
        let mut tracked_files = BTreeSet::new();
        for snapshot in snapshots {
            validate_snapshot_backup_names(std::slice::from_ref(snapshot))?;
            let mut tracked_file_backups = BTreeMap::new();
            for (path, backup) in &snapshot.tracked_file_backups {
                let tracking_path = self.shorten_path(Path::new(path));
                tracked_files.insert(tracking_path.clone());
                tracked_file_backups.insert(tracking_path, backup.clone());
            }
            restored.push(FileHistorySnapshot {
                message_id: snapshot.message_id.clone(),
                tracked_file_backups,
                timestamp: snapshot.timestamp,
            });
        }
        let snapshot_sequence = restored.len() as u64;
        self.save_manifest_state_unlocked(&restored, &tracked_files, snapshot_sequence)?;
        self.snapshots = restored;
        self.tracked_files = tracked_files;
        self.snapshot_sequence = snapshot_sequence;
        self.loaded = true;
        Ok(())
    }

    /// Legacy `copyFileHistoryForResume` (`src/utils/fileHistory.ts:922-1046`)
    /// followed by `fileHistoryRestoreStateFromLog`: migrate the backup files
    /// referenced by `log` into this session's directory, then adopt the
    /// snapshots whose files all migrated.
    ///
    /// The source directory is
    /// `<legacy_config_dir>/file-history/<previous-session-id>`, because legacy
    /// resolves backups against `getClaudeConfigHomeDir()`
    /// (`src/utils/fileHistory.ts:733-741`, `src/utils/envUtils.ts:7-14`:
    /// `CLAUDE_CONFIG_DIR`, then `~/.codeness`). `legacy_config_dir` is therefore
    /// the *legacy* home, which is not necessarily this history's
    /// `config_dir` (the Rust/CodeNess home).
    ///
    /// Hard links are preferred; `ENOENT` drops the whole snapshot (legacy
    /// counts a failed snapshot and does not record it), while any other link
    /// error falls back to a regular copy. Existing identical backups are
    /// reused, and conflicting names are remapped before adopting the log. No files are touched
    /// when the previous session id is missing, or when the source directory
    /// is already this history's backup directory (the legacy same-session
    /// check).
    pub fn resume_legacy_log_from(
        &mut self,
        legacy_config_dir: &Path,
        log: &LegacyFileHistoryLog,
    ) -> Result<LegacyResumeReport> {
        let mut report = LegacyResumeReport::default();
        let was_loaded_before_lock = self.loaded;
        let _guard = self.lock_manifest()?;
        self.refresh_manifest_locked()?;
        if !was_loaded_before_lock && self.loaded {
            // Another opener completed the first-run import after this object
            // was created. Do not overwrite that newer state with the stale
            // transcript projection this caller read before acquiring lock.
            report.snapshots_restored = log.snapshots.len();
            return Ok(report);
        }
        let Some(previous_session_id) = log.previous_session_id.as_deref() else {
            report.snapshots_restored = log.snapshots.len();
            self.restore_from_log_locked(&log.snapshots)?;
            return Ok(report);
        };
        crate::session::validate_session_id(previous_session_id)?;
        let source_dir = legacy_config_dir
            .join("file-history")
            .join(previous_session_id);
        if source_dir == self.backup_dir() || log.snapshots.is_empty() {
            report.snapshots_restored = log.snapshots.len();
            self.restore_from_log_locked(&log.snapshots)?;
            return Ok(report);
        }

        fs::create_dir_all(self.backup_dir())?;
        let mut migrated = Vec::new();
        for original_snapshot in &log.snapshots {
            let mut snapshot = original_snapshot.clone();
            validate_snapshot_backup_names(std::slice::from_ref(&snapshot))?;
            let mut failed = false;
            for backup in snapshot.tracked_file_backups.values_mut() {
                let Some(name) = backup.backup_file_name.as_deref() else {
                    continue;
                };
                let source = source_dir.join(name);
                match install_backup(&source, &self.backup_dir(), name, true) {
                    Ok((name, transfer)) => {
                        backup.backup_file_name = Some(name);
                        match transfer {
                            BackupTransfer::Reused => {}
                            BackupTransfer::Linked => report.backups_linked += 1,
                            BackupTransfer::Copied => report.backups_copied += 1,
                        }
                    }
                    Err(_) => failed = true,
                }
            }
            if failed {
                report.snapshots_skipped += 1;
            } else {
                migrated.push(snapshot);
            }
        }
        report.snapshots_restored = migrated.len();
        self.restore_from_log_locked(&migrated)?;
        Ok(report)
    }

    /// Record the current bytes of every tracked file for `message_id`.
    ///
    /// Existing backups are reused when size, permissions and bytes are
    /// unchanged.  A missing file is recorded as a null backup and is later
    /// removed if it exists when the snapshot is restored.
    pub fn snapshot(&mut self, message_id: impl Into<String>) -> Result<()> {
        let _guard = self.lock_manifest()?;
        self.refresh_manifest_locked()?;
        let message_id = message_id.into();
        let previous = self.snapshots.last();
        let mut pending = PendingBackups::new(self);
        let mut backups = BTreeMap::new();
        for tracking_path in &self.tracked_files {
            let path = self.expand_path(tracking_path);
            let previous_backup =
                previous.and_then(|snapshot| snapshot.tracked_file_backups.get(tracking_path));
            let backup = pending.create_backup(&path, previous_backup)?;
            backups.insert(tracking_path.clone(), backup);
        }
        let mut snapshots = self.snapshots.clone();
        snapshots.push(FileHistorySnapshot {
            message_id,
            tracked_file_backups: backups,
            timestamp: now_millis(),
        });
        let mut evicted_backups = Vec::new();
        if snapshots.len() > MAX_SNAPSHOTS {
            let drop_count = snapshots.len() - MAX_SNAPSHOTS;
            for snapshot in snapshots.drain(..drop_count) {
                evicted_backups.extend(
                    snapshot
                        .tracked_file_backups
                        .into_values()
                        .filter_map(|backup| backup.backup_file_name),
                );
            }
        }
        let snapshot_sequence = self.snapshot_sequence.saturating_add(1);
        self.save_manifest_state_unlocked(&snapshots, &self.tracked_files, snapshot_sequence)?;
        pending.commit();
        self.snapshots = snapshots;
        self.snapshot_sequence = snapshot_sequence;
        // `refresh_manifest_locked` marks a missing first-run manifest as
        // unloaded. This successful commit now owns durable state, so a later
        // resume must not mistake this instance's manifest for a peer's stale
        // first-run import and skip migration.
        self.loaded = true;
        // Persist first, then delete: a concurrent reader of the manifest never
        // sees a snapshot whose backup file was removed ahead of it.
        self.prune_unreferenced_backups_from(&evicted_backups, &self.snapshots);
        Ok(())
    }

    /// Capture the current contents of `file_path` before a write.
    ///
    /// The first snapshot must exist, just as in the legacy implementation.
    /// Repeated calls in one turn are idempotent and never overwrite the v1
    /// backup with post-edit content.
    pub fn track_edit(&mut self, file_path: impl AsRef<Path>) -> Result<()> {
        let file_path = file_path.as_ref();
        let tracking_path = self.shorten_path(file_path);
        let _guard = self.lock_manifest()?;
        self.refresh_manifest_locked()?;
        let Some(snapshot) = self.snapshots.last() else {
            bail!("cannot track file edit before the first file-history snapshot")
        };
        if snapshot.tracked_file_backups.contains_key(&tracking_path) {
            return Ok(());
        }
        let mut pending = PendingBackups::new(self);
        let backup = pending.create_backup(file_path, None)?;
        let mut snapshots = self.snapshots.clone();
        snapshots
            .last_mut()
            .expect("snapshot still exists")
            .tracked_file_backups
            .insert(tracking_path.clone(), backup);
        let mut tracked_files = self.tracked_files.clone();
        tracked_files.insert(tracking_path);
        self.save_manifest_state_unlocked(&snapshots, &tracked_files, self.snapshot_sequence)?;
        pending.commit();
        self.snapshots = snapshots;
        self.tracked_files = tracked_files;
        Ok(())
    }

    /// Back up files a Bash/PowerShell command may write, before it runs.
    ///
    /// Legacy's `fileHistoryTrackEdit` (`src/utils/fileHistory.ts:86-193`) is
    /// the pre-edit trigger; this is its shell equivalent. `command` is scanned
    /// for statically visible targets (see
    /// [`crate::tools::shell_mutations`]), and script bodies named by the
    /// command are read and scanned recursively within
    /// [`MAX_NESTED_SCRIPT_DEPTH`]/[`MAX_NESTED_SCRIPTS`] bounds. Each target is
    /// handed to [`Self::track_edit`], which appends it to the current snapshot
    /// exactly like legacy's `isSnapshotUpdate` record. A command with no
    /// visible target — a read-only `ls`/`git status`, or a dynamic write —
    /// leaves the history untouched and creates no snapshot.
    ///
    /// Failure is deliberately non-fatal: a backup error counts in the report
    /// and the command still runs, the same log-and-continue contract as
    /// legacy's trigger.
    pub fn track_shell_mutation(
        &mut self,
        dialect: ShellDialect,
        command: &str,
    ) -> ShellTrackReport {
        let mut report = ShellTrackReport::default();
        if self.snapshots.is_empty() {
            return report;
        }
        let mut raw_targets = Vec::new();
        let mut visited_scripts = BTreeSet::new();
        collect_shell_mutation_targets(
            &self.cwd,
            dialect,
            command,
            0,
            &mut visited_scripts,
            &mut raw_targets,
            &mut report.scripts_scanned,
        );
        let mut seen = BTreeSet::new();
        for target in raw_targets {
            let path = if Path::new(&target).is_absolute() {
                PathBuf::from(&target)
            } else {
                self.cwd.join(&target)
            };
            let path = strip_cur_dir(&path);
            if !seen.insert(self.shorten_path(&path)) {
                continue;
            }
            if fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
                continue;
            }
            match self.track_edit(&path) {
                Ok(()) => report.targets.push(path),
                Err(_) => report.failed_edits += 1,
            }
        }
        report
    }

    /// Restore the latest snapshot carrying this message id.
    pub fn rewind(&mut self, message_id: &str) -> Result<RestoreReport> {
        self.rewind_with_commit(message_id, MissingSnapshot::Reject, || Ok(()))?
            .context("missing required file-history snapshot")
    }

    pub fn rewind_if_present(&mut self, message_id: &str) -> Result<Option<RestoreReport>> {
        self.rewind_with_commit(message_id, MissingSnapshot::Allow, || Ok(()))
    }

    /// Stage all changes while holding the history lock. Keep the worktree's
    /// preimages until the caller publishes the prepared native session.
    pub(crate) fn rewind_with_commit(
        &mut self,
        message_id: &str,
        missing: MissingSnapshot,
        commit: impl FnOnce() -> Result<()>,
    ) -> Result<Option<RestoreReport>> {
        let _guard = self.lock_manifest()?;
        self.refresh_manifest_locked()?;
        let Some(target) = self
            .snapshots
            .iter()
            .rfind(|snapshot| snapshot.message_id == message_id)
        else {
            if matches!(missing, MissingSnapshot::Reject) {
                bail!("file-history snapshot for {message_id} was not found");
            }
            commit()?;
            return Ok(None);
        };
        let changes = self.restore_plan(target)?;
        let mut actions = changes
            .iter()
            .map(PreparedRestore::stage)
            .collect::<Result<Vec<_>>>()?;
        // Publish replacements before removals. The report preserves preview order.
        actions.sort_by_key(|action| action.replacement.is_none());
        let mut applied = Vec::with_capacity(actions.len());
        let result = actions
            .into_iter()
            .try_for_each(|action| action.apply(&mut applied))
            .and_then(|()| commit());
        if let Err(error) = result {
            let mut failures = Vec::new();
            for mut change in applied.into_iter().rev() {
                if let Err(reason) = change.undo() {
                    let mut failure = format!("{}: {reason:#}", change.path.display());
                    if let Some(original) = &mut change.original {
                        original.disable_cleanup(true);
                        failure.push_str(&format!(
                            ", original retained at {}",
                            original.path().display()
                        ));
                    }
                    failures.push(failure);
                }
            }
            if !failures.is_empty() {
                return Err(error.context(format!(
                    "rewind rollback incomplete: {}",
                    failures.join(" | ")
                )));
            }
            return Err(error);
        }
        Ok(Some(RestoreReport {
            files_changed: changes.into_iter().map(|change| change.path).collect(),
        }))
    }

    /// Return whether restoring `message_id` would modify any tracked file.
    pub fn has_changes(&self, message_id: &str) -> Result<bool> {
        let index = self
            .snapshots
            .iter()
            .rposition(|snapshot| snapshot.message_id == message_id);
        let Some(index) = index else { return Ok(false) };
        Ok(self
            .restore_changes(&self.snapshots[index])
            .next()
            .transpose()?
            .is_some())
    }

    /// Compute simple line insertion/deletion counts for a target snapshot.
    pub fn diff_stats(&self, message_id: &str) -> Result<Option<DiffStats>> {
        let index = self
            .snapshots
            .iter()
            .rposition(|snapshot| snapshot.message_id == message_id);
        let Some(index) = index else { return Ok(None) };
        let target = &self.snapshots[index];
        let mut report = DiffStats::default();
        for change in self.restore_changes(target) {
            let change = change?;
            // A binary, oversized or permissions-only change still belongs in
            // the confirmation list even when no line counts are available.
            if let Some(current) = preview_text(change.exists.then_some(change.path.as_path()))?
                && let Some(previous) = preview_text(change.backup.as_deref())?
            {
                let (insertions, deletions) = line_delta(&current, &previous);
                report.insertions += insertions;
                report.deletions += deletions;
            }
            report.files_changed.push(change.path);
        }
        Ok(Some(report))
    }

    /// Copy all backups referenced by this history to another session. Hard
    /// links are preferred and a regular copy is used when the filesystems do
    /// not support them.
    pub fn copy_to_session(&self, target: &mut FileHistory) -> Result<()> {
        let _guard = target.lock_manifest()?;
        target.refresh_manifest_locked()?;
        fs::create_dir_all(target.backup_dir())?;
        let mut snapshots = self.snapshots.clone();
        for snapshot in &mut snapshots {
            for backup in snapshot.tracked_file_backups.values_mut() {
                let Some(name) = backup.backup_file_name.as_deref() else {
                    continue;
                };
                let source = self.backup_path(name);
                let (name, _) = install_backup(&source, &target.backup_dir(), name, true)?;
                backup.backup_file_name = Some(name);
            }
        }
        target.save_manifest_state_unlocked(
            &snapshots,
            &self.tracked_files,
            self.snapshot_sequence,
        )?;
        target.snapshots = snapshots;
        target.tracked_files.clone_from(&self.tracked_files);
        target.snapshot_sequence = self.snapshot_sequence;
        target.loaded = true;
        Ok(())
    }

    fn restore_plan(&self, target: &FileHistorySnapshot) -> Result<Vec<RestoreChange>> {
        // Missing destinations have no reservation handle. Reject aliases
        // before the second no-clobber publish could fail halfway through.
        #[cfg(windows)]
        {
            let mut destinations = BTreeSet::new();
            for (tracked, _) in self.restore_targets(target) {
                let path = self.expand_path(tracked);
                let destination = crate::fs_atomic::persist_destination(&path)
                    .or_else(|_| std::path::absolute(&path))?;
                if !destinations.insert(destination.to_string_lossy().to_uppercase()) {
                    bail!("duplicate file-history destination {}", path.display());
                }
            }
        }
        let mut changes = Vec::new();
        for change in self.restore_changes(target) {
            let change = change?;
            // Previews conservatively include oversized files. On explicit
            // replay, confirm equality before rejecting a protected target.
            #[cfg(windows)]
            if change.exists
                && let Some(backup) = &change.backup
                && let metadata = fs::metadata(&change.path)?
                && metadata.permissions().readonly()
                && metadata.len() > MAX_HISTORY_COMPARE_BYTES
                && history_files_match(&change.path, backup, metadata.len())
            {
                continue;
            }
            changes.push(change);
        }
        Ok(changes)
    }

    /// Preview and restore share the same membership test. A missing file is
    /// distinct from an unreadable file, a directory, or a dangling symlink.
    fn restore_changes<'a>(
        &'a self,
        target: &'a FileHistorySnapshot,
    ) -> impl Iterator<Item = Result<RestoreChange>> + 'a {
        self.restore_targets(target).filter_map(|(tracked, name)| {
            let path = self.expand_path(tracked);
            let backup = name.map(|name| self.backup_path(name));
            RestoreChange::inspect(path, backup).transpose()
        })
    }

    /// A later first edit also records the original state for earlier turns.
    /// Only an explicit null marker authorizes removal on rewind.
    fn restore_targets<'a>(
        &'a self,
        target: &'a FileHistorySnapshot,
    ) -> impl Iterator<Item = (&'a str, Option<&'a str>)> {
        self.tracked_files.iter().filter_map(move |path| {
            let backup = target.tracked_file_backups.get(path).or_else(|| {
                self.snapshots
                    .iter()
                    .find_map(|snapshot| snapshot.tracked_file_backups.get(path))
                    .filter(|backup| backup.version == 1)
            })?;
            Some((path.as_str(), backup.backup_file_name.as_deref()))
        })
    }

    fn shorten_path(&self, path: &Path) -> String {
        if path.is_absolute() {
            if let Ok(relative) = path.strip_prefix(&self.cwd) {
                return relative.to_string_lossy().into_owned();
            }
        }
        path.to_string_lossy().into_owned()
    }

    fn expand_path(&self, tracking_path: &str) -> PathBuf {
        let path = Path::new(tracking_path);
        if path.is_absolute() {
            path.to_owned()
        } else {
            self.cwd.join(path)
        }
    }

    fn backup_dir(&self) -> PathBuf {
        self.config_dir.join("file-history").join(&self.session_id)
    }

    fn backup_path(&self, name: &str) -> PathBuf {
        self.backup_dir().join(name)
    }

    fn manifest_path(&self) -> PathBuf {
        self.backup_dir().join(MANIFEST_FILE)
    }

    /// Acquire the persistent per-session manifest lock. The sidecar is never
    /// removed: unlinking it would let waiters lock different inodes.
    fn lock_manifest(&self) -> Result<fs::File> {
        fs::create_dir_all(self.backup_dir())?;
        // Canonicalize the session directory so aliases through config-home
        // symlinks still converge on the same persistent sidecar inode.
        let path = fs::canonicalize(self.backup_dir())?.join(MANIFEST_LOCK_FILE);
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("could not open file-history lock {}", path.display()))?;
        let started = Instant::now();
        loop {
            match FileExt::try_lock(&file) {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) if started.elapsed() < MANIFEST_LOCK_WAIT => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => {
                    bail!("timed out waiting for file-history lock {}", path.display())
                }
                Err(error) => return Err(error).context("could not lock file history"),
            }
        }
    }

    fn save_manifest_state_unlocked(
        &self,
        snapshots: &[FileHistorySnapshot],
        tracked_files: &BTreeSet<String>,
        snapshot_sequence: u64,
    ) -> Result<()> {
        fs::create_dir_all(self.backup_dir())?;
        let manifest = FileHistoryManifest {
            version: MANIFEST_VERSION,
            snapshots: snapshots.to_vec(),
            tracked_files: tracked_files.clone(),
            snapshot_sequence,
        };
        let bytes = serialize_manifest_bounded(&manifest)?;
        let (manifest_path, mut temporary) =
            crate::fs_atomic::temporary_sibling(&self.manifest_path())?;
        temporary.write_all(&bytes).with_context(|| {
            format!(
                "could not write file history manifest {}",
                manifest_path.display()
            )
        })?;
        if let Ok(metadata) = fs::metadata(&manifest_path) {
            temporary
                .as_file()
                .set_permissions(metadata.permissions())
                .with_context(|| {
                    format!(
                        "could not copy permissions from {}",
                        manifest_path.display()
                    )
                })?;
        }
        temporary.as_file().sync_all().with_context(|| {
            format!(
                "could not flush file history manifest {}",
                manifest_path.display()
            )
        })?;
        temporary
            .persist(&manifest_path)
            .map_err(|error| error.error)
            .with_context(|| {
                format!(
                    "could not commit file history manifest {}",
                    manifest_path.display()
                )
            })?;
        Ok(())
    }

    fn prune_unreferenced_backups_from(
        &self,
        evicted: &[String],
        committed: &[FileHistorySnapshot],
    ) {
        let referenced: BTreeSet<&str> = committed
            .iter()
            .flat_map(|snapshot| snapshot.tracked_file_backups.values())
            .filter_map(|backup| backup.backup_file_name.as_deref())
            .collect();
        let mut seen = BTreeSet::new();
        for name in evicted {
            if name == MANIFEST_FILE
                || name == MANIFEST_LOCK_FILE
                || referenced.contains(name.as_str())
                || !seen.insert(name.as_str())
            {
                continue;
            }
            let path = self.backup_path(name);
            if let Err(error) = fs::remove_file(&path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "Warning: could not prune unreferenced file-history backup {}: {error}",
                        path.display()
                    );
                }
            }
        }
    }
}

impl RestoreChange {
    fn inspect(path: PathBuf, backup: Option<PathBuf>) -> Result<Option<Self>> {
        let exists = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => true,
            Ok(_) => bail!(
                "file-history target is not a regular file: {}",
                path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(error).with_context(|| format!("could not stat {}", path.display()));
            }
        };
        if let Some(source) = &backup {
            let metadata = fs::symlink_metadata(source)
                .with_context(|| format!("file-history backup not found: {}", source.display()))?;
            if !metadata.is_file() {
                bail!(
                    "file-history backup is not a regular file: {}",
                    source.display()
                );
            }
            if exists && backup_matches(&path, source) {
                return Ok(None);
            }
        } else if !exists {
            return Ok(None);
        }
        Ok(Some(Self {
            path,
            exists,
            backup,
        }))
    }
}

/// The exclusive destination handle protects the original during staging.
/// It must be closed immediately before replacing the directory entry on Windows.
fn reserve_restore_target(path: &Path, undo: bool) -> Result<fs::File> {
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const DELETE: u32 = 0x0001_0000;
        const GENERIC_READ: u32 = 0x8000_0000;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let access = GENERIC_READ | DELETE | if undo { FILE_WRITE_ATTRIBUTES } else { 0 };
        options
            .access_mode(access)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .with_context(|| format!("could not restore {}", path.display()))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || (cfg!(windows) && !undo && metadata.permissions().readonly()) {
        bail!("could not restore protected target {}", path.display());
    }
    Ok(file)
}

struct PreparedRestore {
    path: PathBuf,
    guard: Option<fs::File>,
    original: Option<tempfile::NamedTempFile>,
    replacement: Option<StagedCopy>,
    expected: Option<PublishedFile>,
}

impl PreparedRestore {
    fn stage(change: &RestoreChange) -> Result<Self> {
        let replacement = change
            .backup
            .as_ref()
            .map(|source| stage_history_copy(source, &change.path))
            .transpose()?;
        let path = crate::fs_atomic::persist_destination(&change.path)?;
        let guard = change
            .exists
            .then(|| reserve_restore_target(&path, false))
            .transpose()?;
        let original = if let Some(file) = &guard {
            let copy = stage_open_file(file, &path, &path)?;
            if let Ok(modified) = file.metadata()?.modified() {
                copy.temporary.as_file().set_modified(modified)?;
            }
            Some(copy.temporary)
        } else {
            None
        };
        let expected = replacement
            .as_ref()
            .map(|staged| PublishedFile::from_file(staged.temporary.as_file()))
            .transpose()?;
        Ok(Self {
            path,
            guard,
            original,
            replacement,
            expected,
        })
    }

    fn apply(self, applied: &mut Vec<AppliedRestore>) -> Result<()> {
        let Self {
            path,
            guard,
            original,
            replacement,
            expected,
        } = self;
        drop(guard);
        if let Some(staged) = replacement {
            let permissions = staged.permissions.clone();
            let file = staged
                .persist(original.is_some())
                .with_context(|| format!("could not restore {}", path.display()))?;
            // Record publication even if restoring the read-only bit or syncing fails.
            applied.push(AppliedRestore {
                path,
                original,
                expected,
            });
            restore_published_permissions(&file, permissions)?;
        } else {
            fs::remove_file(&path)
                .with_context(|| format!("could not remove {}", path.display()))?;
            applied.push(AppliedRestore {
                path,
                original,
                expected,
            });
        }
        Ok(())
    }
}

/// A rollback may only replace the version published by this operation. In
/// particular, same-length external edits must survive a failed session save.
#[derive(PartialEq)]
struct PublishedFile {
    digest: [u8; 32],
    permissions: u32,
    modified: Option<SystemTime>,
}

impl PublishedFile {
    fn from_file(mut file: &fs::File) -> Result<Self> {
        use std::io::Seek;
        file.rewind()?;
        let metadata = file.metadata()?;
        let mut hasher = Sha256::new();
        hash_history_reader(&mut file, metadata.len(), metadata.len(), &mut hasher)?;
        Ok(Self {
            digest: hasher.finalize().into(),
            permissions: permissions_bits(&metadata),
            modified: metadata.modified().ok(),
        })
    }
}

struct AppliedRestore {
    path: PathBuf,
    original: Option<tempfile::NamedTempFile>,
    expected: Option<PublishedFile>,
}

impl AppliedRestore {
    fn undo(&mut self) -> Result<()> {
        if let Some(expected) = &self.expected {
            let file = reserve_restore_target(&self.path, true)?;
            if PublishedFile::from_file(&file)? != *expected {
                bail!("file changed during rewind, preserving concurrent edits");
            }
            #[cfg(windows)]
            {
                let mut permissions = file.metadata()?.permissions();
                if permissions.readonly() {
                    permissions.set_readonly(false);
                    file.set_permissions(permissions)?;
                }
            }
        }
        if let Some(original) = self.original.take() {
            let result = if self.expected.is_some() {
                original.persist(&self.path)
            } else {
                // A deleted file may already have been recreated by another writer.
                original.persist_noclobber(&self.path)
            };
            if let Err(error) = result {
                self.original = Some(error.file);
                return Err(error.error).context("could not restore original file");
            }
        } else {
            fs::remove_file(&self.path)?;
        }
        Ok(())
    }
}

/// Tools can preserve or backdate mtime while changing the bytes. Compare
/// both permissions and bounded contents using the opened files instead.
fn backup_matches(source: &Path, destination: &Path) -> bool {
    history_files_match(source, destination, MAX_HISTORY_COMPARE_BYTES)
}

fn history_files_match(source: &Path, destination: &Path, limit: u64) -> bool {
    let Ok(mut source_file) = fs::File::open(source) else {
        return false;
    };
    let Ok(mut destination_file) = fs::File::open(destination) else {
        return false;
    };
    let Ok(source_metadata) = source_file.metadata() else {
        return false;
    };
    let Ok(destination_metadata) = destination_file.metadata() else {
        return false;
    };
    if !source_metadata.is_file()
        || !destination_metadata.is_file()
        || source_metadata.len() > limit
        || source_metadata.len() != destination_metadata.len()
        || permissions_bits(&source_metadata) != permissions_bits(&destination_metadata)
    {
        return false;
    }
    compare_history_readers(
        &mut source_file,
        &mut destination_file,
        source_metadata.len(),
    )
}

/// Track only files created for this native manifest update. On failure,
/// clean them up under the manifest lock without touching older checkpoints.
struct PendingBackups<'a> {
    history: &'a FileHistory,
    created: Vec<String>,
}

impl<'a> PendingBackups<'a> {
    fn new(history: &'a FileHistory) -> Self {
        Self {
            history,
            created: Vec::new(),
        }
    }

    fn create_backup(
        &mut self,
        path: &Path,
        previous: Option<&FileHistoryBackup>,
    ) -> Result<FileHistoryBackup> {
        let version = previous.map_or(1, |backup| backup.version.saturating_add(1));
        let name = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => {
                if let Some(previous) = previous
                    && let Some(name) = previous.backup_file_name.as_deref()
                    && backup_matches(path, &self.history.backup_path(name))
                {
                    return Ok(previous.clone());
                }
                let (name, transfer) = install_backup(
                    path,
                    &self.history.backup_dir(),
                    &backup_file_name(path, version),
                    false,
                )
                .with_context(|| format!("could not back up {}", path.display()))?;
                if matches!(transfer, BackupTransfer::Copied) {
                    self.created.push(name.clone());
                }
                Some(name)
            }
            Ok(_) => bail!(
                "file-history source is not a regular file: {}",
                path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("could not stat {}", path.display()));
            }
        };
        Ok(FileHistoryBackup {
            backup_file_name: name,
            version,
            backup_time: now_millis(),
        })
    }

    fn commit(mut self) {
        self.created.clear();
    }
}

impl Drop for PendingBackups<'_> {
    fn drop(&mut self) {
        if !self.created.is_empty() {
            self.history
                .prune_unreferenced_backups_from(&self.created, &self.history.snapshots);
        }
    }
}

enum BackupTransfer {
    Reused,
    Linked,
    Copied,
}

/// Preserve existing checkpoint files until a new manifest commits.
fn install_backup(
    source: &Path,
    directory: &Path,
    preferred_name: &str,
    prefer_hard_link: bool,
) -> Result<(String, BackupTransfer)> {
    fs::create_dir_all(directory)?;
    let mut name = preferred_name.to_owned();
    let mut destination = directory.join(&name);
    match fs::symlink_metadata(&destination) {
        Ok(_) if !backup_matches(source, &destination) => {
            name = backup_import_name(source, preferred_name)?;
            destination = directory.join(&name);
        }
        Ok(_) => return Ok((name, BackupTransfer::Reused)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if backup_matches(source, &destination) {
        return Ok((name, BackupTransfer::Reused));
    }
    if prefer_hard_link && fs::hard_link(source, &destination).is_ok() {
        return Ok((name, BackupTransfer::Linked));
    }
    Ok((name, copy_backup_file(source, &destination)?))
}

struct StagedCopy {
    destination: PathBuf,
    temporary: tempfile::NamedTempFile,
    permissions: fs::Permissions,
}

impl StagedCopy {
    fn publish(self, replace: bool) -> std::io::Result<()> {
        let permissions = self.permissions.clone();
        let file = self.persist(replace)?;
        restore_published_permissions(&file, permissions)
    }

    fn persist(self, replace: bool) -> std::io::Result<fs::File> {
        if replace {
            self.temporary.persist(&self.destination)
        } else {
            self.temporary.persist_noclobber(&self.destination)
        }
        .map_err(|error| error.error)
    }
}

fn restore_published_permissions(
    file: &fs::File,
    permissions: fs::Permissions,
) -> std::io::Result<()> {
    // tempfile clears FILE_ATTRIBUTE_READONLY along with TEMPORARY on
    // Windows. Reapply it through the published handle, never by path.
    if cfg!(windows) && permissions.readonly() {
        file.set_permissions(permissions)?;
        file.sync_all()?;
    }
    Ok(())
}

/// Stage a snapshot or restore through one source handle. Flush contents and
/// permissions before either caller can publish the file.
fn stage_history_copy(source: &Path, destination: &Path) -> Result<StagedCopy> {
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Exclude writers during the copy, including same-length rewrites.
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    let source_file = options
        .open(source)
        .with_context(|| format!("could not open file-history source {}", source.display()))?;
    stage_open_file(&source_file, source, destination)
}

fn stage_open_file(
    source_file: &fs::File,
    source: &Path,
    destination: &Path,
) -> Result<StagedCopy> {
    let metadata = source_file.metadata()?;
    if !metadata.is_file() {
        bail!(
            "file-history source is not a regular file: {}",
            source.display()
        );
    }
    let parent = destination.parent().with_context(|| {
        format!(
            "file-history destination {} has no parent directory",
            destination.display()
        )
    })?;
    fs::create_dir_all(parent)?;
    let (destination, mut temporary) = crate::fs_atomic::temporary_sibling(destination)?;
    let copied = std::io::copy(
        &mut source_file.take(metadata.len().saturating_add(1)),
        &mut temporary,
    )
    .with_context(|| format!("could not copy file-history source {}", source.display()))?;
    let after = source_file.metadata()?;
    if copied != metadata.len()
        || metadata.len() != after.len()
        || metadata.modified().ok() != after.modified().ok()
        || permissions_bits(&metadata) != permissions_bits(&after)
    {
        bail!(
            "file-history source changed during copy: {}",
            source.display()
        );
    }
    temporary
        .as_file()
        .set_permissions(metadata.permissions())
        .with_context(|| format!("could not copy permissions from {}", source.display()))?;
    temporary.as_file().sync_all().with_context(|| {
        format!(
            "could not flush file-history destination {}",
            destination.display()
        )
    })?;
    Ok(StagedCopy {
        destination,
        temporary,
        permissions: metadata.permissions(),
    })
}

/// Publish one immutable checkpoint without replacing a concurrent writer.
fn copy_backup_file(source: &Path, destination: &Path) -> Result<BackupTransfer> {
    let staged = stage_history_copy(source, destination)?;
    match staged.publish(false) {
        Ok(()) => Ok(BackupTransfer::Copied),
        Err(error)
            if error.kind() == std::io::ErrorKind::AlreadyExists
                && backup_matches(source, destination) =>
        {
            Ok(BackupTransfer::Reused)
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "could not commit file-history backup {}",
                destination.display()
            )
        }),
    }
}

/// Walk a shell command and the script bodies it invokes, collecting static
/// write targets. Script files are read only when they are regular files below
/// [`MAX_SCRIPT_BYTES`]; a missing or unreadable script is skipped, not fatal.
fn collect_shell_mutation_targets(
    cwd: &Path,
    dialect: ShellDialect,
    command: &str,
    depth: usize,
    visited_scripts: &mut BTreeSet<PathBuf>,
    targets: &mut Vec<String>,
    scripts_scanned: &mut usize,
) {
    let scan = shell_mutations::scan(dialect, command);
    for target in scan.targets {
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    if depth >= MAX_NESTED_SCRIPT_DEPTH || *scripts_scanned >= MAX_NESTED_SCRIPTS {
        return;
    }
    for script in scan.scripts {
        let source = match script.source {
            ScriptSource::Inline(text) => text,
            ScriptSource::File(path) => {
                let resolved = if Path::new(&path).is_absolute() {
                    PathBuf::from(&path)
                } else {
                    cwd.join(&path)
                };
                let resolved = strip_cur_dir(&resolved);
                if !visited_scripts.insert(resolved.clone()) {
                    continue;
                }
                let Ok(file) = fs::File::open(&resolved) else {
                    continue;
                };
                let Ok(text) = read_shell_script_file(file) else {
                    continue;
                };
                text
            }
        };
        if *scripts_scanned >= MAX_NESTED_SCRIPTS {
            return;
        }
        *scripts_scanned += 1;
        collect_shell_mutation_targets(
            cwd,
            script.dialect,
            &source,
            depth + 1,
            visited_scripts,
            targets,
            scripts_scanned,
        );
    }
}

/// Read a script through its opened handle, bounding growth after metadata is
/// checked so a replacement or append cannot trigger an unbounded allocation.
fn read_shell_script_file(file: fs::File) -> std::io::Result<String> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "shell script is not a regular file",
        ));
    }
    read_history_text_bounded_from_reader(file, metadata.len(), MAX_SCRIPT_BYTES)
}

/// Drop `.` components so a relative target resolved against the session cwd
/// yields the same tracking key as the same file named later without `./`.
fn strip_cur_dir(path: &Path) -> PathBuf {
    let mut stripped = PathBuf::new();
    for component in path.components() {
        if matches!(component, std::path::Component::CurDir) {
            continue;
        }
        stripped.push(component.as_os_str());
    }
    stripped
}

/// Reconstruct the legacy `fileHistorySnapshots` chain from an imported
/// transcript.
///
/// Mirrors `loadTranscriptFile`'s map (`src/utils/sessionStorage.ts:3724-3725`,
/// keyed by `entry.messageId`, last occurrence wins) and
/// `buildFileHistorySnapshotChain` (`:2294-2318`): only records whose
/// `messageId` appears on the conversation chain are kept, in chain order, and
/// an `isSnapshotUpdate` record replaces the slot of the snapshot with the same
/// `snapshot.messageId`. `previous_session_id` is the last chain message's
/// `sessionId`, the value `copyFileHistoryForResume` reads
/// (`src/utils/fileHistory.ts:931-933`).
pub fn legacy_file_history_from_transcript(transcript: &LegacyTranscript) -> LegacyFileHistoryLog {
    let mut by_message_id: HashMap<String, LegacyFileHistorySnapshot> = HashMap::new();
    for entry in &transcript.entries {
        if entry.kind != EntryKind::FileHistorySnapshot {
            continue;
        }
        let Ok(record) = serde_json::from_value::<LegacyFileHistorySnapshot>(entry.raw.clone())
        else {
            continue;
        };
        by_message_id.insert(record.message_id.clone(), record);
    }

    let chain = transcript.conversation_chain();
    let mut snapshots: Vec<FileHistorySnapshot> = Vec::new();
    let mut index_by_snapshot_message: HashMap<String, usize> = HashMap::new();
    for &entry_index in &chain {
        let entry = &transcript.entries[entry_index];
        let Some(uuid) = entry.uuid.as_deref() else {
            continue;
        };
        let Some(record) = by_message_id.get(uuid) else {
            continue;
        };
        if record.is_snapshot_update
            && let Some(&existing) = index_by_snapshot_message.get(&record.snapshot.message_id)
        {
            snapshots[existing] = record.snapshot.clone();
            continue;
        }
        index_by_snapshot_message.insert(record.snapshot.message_id.clone(), snapshots.len());
        snapshots.push(record.snapshot.clone());
    }

    LegacyFileHistoryLog {
        previous_session_id: chain
            .last()
            .and_then(|&index| transcript.entries[index].session_id.clone()),
        snapshots,
    }
}

fn backup_file_name(path: &Path, version: u32) -> String {
    let mut hasher = Sha256::new();
    hasher.update(path.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let hash = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{hash}@v{version}")
}

fn validate_snapshot_backup_names(snapshots: &[FileHistorySnapshot]) -> Result<()> {
    for snapshot in snapshots {
        for backup in snapshot.tracked_file_backups.values() {
            if let Some(name) = backup.backup_file_name.as_deref() {
                validate_backup_file_name(name)?;
            }
        }
    }
    Ok(())
}

fn validate_backup_file_name(name: &str) -> Result<()> {
    let path = Path::new(name);
    let one_normal_component = matches!(
        path.components().collect::<Vec<_>>().as_slice(),
        [std::path::Component::Normal(_)]
    );
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', '\0'])
        || name.contains(['<', '>', ':', '"', '|', '?', '*'])
        || !one_normal_component
    {
        bail!("file-history backup name must be a safe file name");
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|digit| digit.len() == 1 && matches!(digit.as_bytes()[0], b'1'..=b'9'));
    if reserved {
        bail!("file-history backup name is a reserved device name");
    }
    Ok(())
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Legacy stores `timestamp` and `backupTime` as JavaScript `Date` values,
/// which JSON serializes as `toISOString()` (`2026-01-02T03:04:05.678Z`).
/// Writing the same spelling keeps the manifest readable by anything that
/// already understands a legacy snapshot object.
fn serialize_legacy_time<S>(millis: &u64, serializer: S) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let time = i64::try_from(*millis)
        .ok()
        .and_then(|ms| time::OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000).ok())
        .unwrap_or_else(|| time::OffsetDateTime::from_unix_timestamp(0).expect("Unix epoch valid"));
    serializer.serialize_str(
        &time
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap(),
    )
}

/// Accept both the legacy ISO-8601 string and the epoch-millisecond number
/// written by manifests from before the field carried a version.
fn deserialize_legacy_time<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_i64().map(|value| value.max(0) as u64))
            .ok_or_else(|| D::Error::custom("invalid file-history timestamp number")),
        serde_json::Value::String(text) => {
            OffsetDateTime::parse(text.trim(), &time::format_description::well_known::Rfc3339)
                .map(|value| (value.unix_timestamp_nanos().max(0) / 1_000_000) as u64)
                .map_err(|_| D::Error::custom(format!("invalid file-history timestamp: {text}")))
        }
        other => Err(D::Error::custom(format!(
            "file-history timestamp must be an ISO-8601 string or epoch milliseconds, got {other}"
        ))),
    }
}

/// Legacy compares POSIX mode bits; on Windows the only bit `Permissions`
/// carries is read-only, so that flag is the comparison's whole content (the
/// same substitution `codeness_config.rs` documents for `0o600`).
fn permissions_bits(metadata: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    u32::from(metadata.permissions().readonly())
}

/// Read a history text snapshot through one handle with a byte budget.
fn read_history_text_bounded_from_reader(
    reader: impl Read,
    initial_len: u64,
    max_bytes: u64,
) -> std::io::Result<String> {
    if initial_len > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file-history document exceeds its size limit",
        ));
    }
    let capacity = usize::try_from(initial_len).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file-history document grew past its size limit",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Absent sides count as empty text. Skip line counts for binary and oversized
/// files but surface I/O failures for paths that must be readable.
fn preview_text(path: Option<&Path>) -> Result<Option<String>> {
    let Some(path) = path else {
        return Ok(Some(String::new()));
    };
    match read_history_text_bounded_with_limit(path, MAX_HISTORY_COMPARE_BYTES) {
        Ok(Some(text)) => Ok((!text.as_bytes().contains(&0)).then_some(text)),
        Ok(None) => bail!("file-history file disappeared: {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not preview {}", path.display())),
    }
}

fn read_history_text_bounded_with_limit(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<Option<String>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file-history document is not a regular file",
        ));
    }
    read_history_text_bounded_from_reader(file, metadata.len(), max_bytes).map(Some)
}

/// Serialize a manifest without first allocating an arbitrarily large JSON
/// buffer. `serde_json` stops as soon as the writer rejects an over-limit
/// chunk, keeping the serialized document within its on-disk read budget.
fn serialize_manifest_bounded(manifest: &FileHistoryManifest) -> Result<Vec<u8>> {
    let mut writer = BoundedVecWriter {
        bytes: Vec::new(),
        max_bytes: usize::try_from(MAX_MANIFEST_BYTES).expect("manifest limit fits usize"),
    };
    serde_json::to_writer_pretty(&mut writer, manifest)?;
    Ok(writer.bytes)
}

struct BoundedVecWriter {
    bytes: Vec<u8>,
    max_bytes: usize,
}

impl Write for BoundedVecWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if buffer.len() > self.max_bytes.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "file-history manifest exceeds its size limit",
            ));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Use deterministic names within the comparison budget. An old orphan or
/// conflicting oversized file must never block a retry or be overwritten.
fn backup_import_name(source: &Path, preferred_name: &str) -> Result<String> {
    let mut file = fs::File::open(source)
        .with_context(|| format!("could not open file-history backup {}", source.display()))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!(
            "file-history backup {} is not a regular file",
            source.display()
        );
    }
    if metadata.len() > MAX_HISTORY_COMPARE_BYTES {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).context("could not name oversized file-history backup")?;
        return Ok(format!("import-{:032x}", u128::from_le_bytes(nonce)));
    }
    let mut hasher = Sha256::new();
    hasher.update(preferred_name.as_bytes());
    hasher.update(permissions_bits(&metadata).to_le_bytes());
    hash_history_reader(
        &mut file,
        metadata.len(),
        MAX_HISTORY_COMPARE_BYTES,
        &mut hasher,
    )?;
    Ok(format!("import-{:x}", hasher.finalize()))
}

/// Stream exactly the recorded length plus a growth sentinel into the hash.
/// This detects replacement, truncation, and growth after metadata was read.
fn hash_history_reader(
    reader: &mut impl Read,
    expected_len: u64,
    max_bytes: u64,
    hasher: &mut Sha256,
) -> std::io::Result<()> {
    if expected_len > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file-history backup exceeds its size limit",
        ));
    }
    let mut remaining = expected_len;
    let mut chunk = [0u8; HISTORY_COMPARE_CHUNK_BYTES];
    while remaining > 0 {
        let count =
            usize::try_from(remaining.min(chunk.len() as u64)).expect("chunk length is bounded");
        reader.read_exact(&mut chunk[..count])?;
        hasher.update(&chunk[..count]);
        remaining -= count as u64;
    }
    let mut extra = [0u8; 1];
    if reader.read(&mut extra)? != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file-history backup grew past its recorded size",
        ));
    }
    Ok(())
}

fn compare_history_readers(
    left_file: &mut impl Read,
    right_file: &mut impl Read,
    expected_len: u64,
) -> bool {
    let mut remaining = expected_len;
    let mut left_chunk = [0u8; HISTORY_COMPARE_CHUNK_BYTES];
    let mut right_chunk = [0u8; HISTORY_COMPARE_CHUNK_BYTES];
    while remaining > 0 {
        let count = usize::try_from(remaining.min(HISTORY_COMPARE_CHUNK_BYTES as u64))
            .expect("chunk length is bounded");
        if left_file.read_exact(&mut left_chunk[..count]).is_err()
            || right_file.read_exact(&mut right_chunk[..count]).is_err()
            || left_chunk[..count] != right_chunk[..count]
        {
            return false;
        }
        remaining -= count as u64;
    }

    let mut left_extra = [0u8; 1];
    let mut right_extra = [0u8; 1];
    matches!(left_file.read(&mut left_extra), Ok(0))
        && matches!(right_file.read(&mut right_extra), Ok(0))
}

/// Count changed lines without pulling a diff dependency into the CLI. This
/// mirrors the legacy `diffLines` counters for ordinary line-oriented files.
fn line_delta(current: &str, previous: &str) -> (usize, usize) {
    // A document of short lines can have millions of entries. Clone the
    // iterators, keeping only counters even at the preview byte limit.
    let current = current.lines();
    let previous = previous.lines();
    let prefix = current
        .clone()
        .zip(previous.clone())
        .take_while(|(left, right)| left == right)
        .count();
    let added = current.clone().count() - prefix;
    let removed = previous.clone().count() - prefix;
    let suffix = current
        .rev()
        .zip(previous.rev())
        .take(added.min(removed))
        .take_while(|(left, right)| left == right)
        .count();
    (added - suffix, removed - suffix)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{self, Cursor, Read, Write};

    use super::{
        BoundedVecWriter, FileHistory, FileHistoryBackup, FileHistoryManifest, FileHistorySnapshot,
        HISTORY_COMPARE_CHUNK_BYTES, LegacyFileHistoryLog, MAX_HISTORY_COMPARE_BYTES,
        MAX_MANIFEST_BYTES, backup_matches, compare_history_readers, copy_backup_file,
        hash_history_reader, read_history_text_bounded_from_reader, read_shell_script_file,
        serialize_manifest_bounded,
    };

    struct CountingReader {
        bytes: Vec<u8>,
        position: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = (self.bytes.len() - self.position).min(buffer.len());
            buffer[..count].copy_from_slice(&self.bytes[self.position..self.position + count]);
            self.position += count;
            Ok(count)
        }
    }

    #[test]
    fn bounded_history_text_reader_accepts_exact_limit_and_stops_at_limit_plus_one() {
        assert_eq!(
            read_history_text_bounded_from_reader(Cursor::new(b"four"), 4, 4).unwrap(),
            "four"
        );
        assert!(read_history_text_bounded_from_reader(Cursor::new(b"12345"), 4, 4).is_err());

        let mut growing = CountingReader {
            bytes: b"12345".to_vec(),
            position: 0,
        };
        assert!(read_history_text_bounded_from_reader(&mut growing, 1, 4).is_err());
        assert_eq!(growing.position, 5);

        let mut initially_oversized = CountingReader {
            bytes: b"12345".to_vec(),
            position: 0,
        };
        assert!(read_history_text_bounded_from_reader(&mut initially_oversized, 5, 4).is_err());
        assert_eq!(initially_oversized.position, 0);
    }

    #[test]
    fn shell_script_read_uses_the_open_file_after_path_replacement() {
        let directory = tempfile::tempdir().expect("create script directory");
        let script_path = directory.path().join("script.sh");
        let original_path = directory.path().join("opened-script.sh");
        fs::write(&script_path, b"echo original").expect("write original script");
        let file = fs::File::open(&script_path).expect("open original script");

        fs::rename(&script_path, &original_path).expect("move opened script");
        fs::write(&script_path, b"echo replacement").expect("replace script path");

        assert_eq!(
            read_shell_script_file(file).expect("read opened script"),
            "echo original"
        );
    }

    #[test]
    fn bounded_history_file_compare_checks_content_and_growth_with_fixed_buffers() {
        let mut left = CountingReader {
            bytes: vec![b'x'; HISTORY_COMPARE_CHUNK_BYTES * 2 + 3],
            position: 0,
        };
        let mut same = CountingReader {
            bytes: vec![b'x'; HISTORY_COMPARE_CHUNK_BYTES * 2 + 3],
            position: 0,
        };
        assert!(compare_history_readers(
            &mut left,
            &mut same,
            (HISTORY_COMPARE_CHUNK_BYTES * 2 + 3) as u64
        ));

        let mut left = CountingReader {
            bytes: b"same".to_vec(),
            position: 0,
        };
        let mut changed = CountingReader {
            bytes: b"diff".to_vec(),
            position: 0,
        };
        assert!(!compare_history_readers(&mut left, &mut changed, 4));

        let mut grown = CountingReader {
            bytes: b"five!".to_vec(),
            position: 0,
        };
        let mut exact = CountingReader {
            bytes: b"five".to_vec(),
            position: 0,
        };
        assert!(!compare_history_readers(&mut grown, &mut exact, 4));
        assert_eq!(grown.position, 5);
        assert!(MAX_HISTORY_COMPARE_BYTES > 0);
    }

    #[test]
    fn bounded_backup_hash_checks_limit_and_growth() {
        use sha2::{Digest, Sha256};

        let mut exact = CountingReader {
            bytes: b"content".to_vec(),
            position: 0,
        };
        let mut hasher = Sha256::new();
        hash_history_reader(&mut exact, 7, 7, &mut hasher).expect("hash exact backup");
        assert_eq!(exact.position, 7);

        let mut growing = CountingReader {
            bytes: b"content!".to_vec(),
            position: 0,
        };
        assert!(hash_history_reader(&mut growing, 7, 7, &mut Sha256::new()).is_err());
        assert_eq!(growing.position, 8);

        let mut oversized = CountingReader {
            bytes: b"content!".to_vec(),
            position: 0,
        };
        assert!(hash_history_reader(&mut oversized, 8, 7, &mut Sha256::new()).is_err());
        assert_eq!(oversized.position, 0);
    }

    #[test]
    fn oversized_backup_comparison_is_rejected_from_open_handle_metadata() {
        let directory = tempfile::tempdir().expect("create backup comparison directory");
        let left = directory.path().join("left");
        let right = directory.path().join("right");
        let oversized_len = MAX_HISTORY_COMPARE_BYTES + 1;
        for path in [&left, &right] {
            let file = fs::File::create(path).expect("create sparse backup");
            file.set_len(oversized_len).expect("grow sparse backup");
        }
        assert!(!backup_matches(&left, &right));
    }

    #[test]
    fn bounded_manifest_serializer_rejects_growth_without_unbounded_buffering() {
        let mut writer = BoundedVecWriter {
            bytes: Vec::new(),
            max_bytes: 4,
        };
        assert_eq!(writer.write(b"four").unwrap(), 4);
        assert!(writer.write(b"!").is_err());
        assert_eq!(writer.bytes, b"four");

        let manifest = FileHistoryManifest {
            version: 1,
            snapshots: Vec::new(),
            tracked_files: ["x".repeat(usize::try_from(MAX_MANIFEST_BYTES).unwrap())]
                .into_iter()
                .collect(),
            snapshot_sequence: 0,
        };
        assert!(serialize_manifest_bounded(&manifest).is_err());
    }

    #[test]
    fn open_rejects_an_oversized_manifest_from_a_single_bounded_read() {
        let directory = tempfile::tempdir().expect("create manifest directory");
        let manifest_path = directory
            .path()
            .join("file-history")
            .join("oversized-manifest")
            .join("manifest.json");
        fs::create_dir_all(manifest_path.parent().unwrap()).expect("create manifest parent");
        let file = fs::File::create(&manifest_path).expect("create sparse manifest");
        file.set_len(MAX_MANIFEST_BYTES + 1)
            .expect("grow sparse manifest");
        assert!(
            FileHistory::open(directory.path(), "oversized-manifest", directory.path()).is_err()
        );
    }

    #[test]
    fn independent_open_histories_preserve_concurrent_snapshots_and_tracked_files() {
        let directory = tempfile::tempdir().expect("create file-history directory");
        let left = FileHistory::open(directory.path(), "shared-session", directory.path())
            .expect("open first history");
        let right = FileHistory::open(directory.path(), "shared-session", directory.path())
            .expect("open second history before either writes");

        // Each object starts from the same empty in-memory state. Race two
        // threads through their independently opened instances; both commits
        // must survive the lock-held refresh.
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let left_barrier = std::sync::Arc::clone(&barrier);
        let left_worker = std::thread::spawn(move || {
            left_barrier.wait();
            let mut left = left;
            left.snapshot("left-turn").expect("write first snapshot");
            left
        });
        let right_barrier = std::sync::Arc::clone(&barrier);
        let right_worker = std::thread::spawn(move || {
            right_barrier.wait();
            let mut right = right;
            right.snapshot("right-turn").expect("write second snapshot");
            right
        });
        barrier.wait();
        let mut left = left_worker.join().expect("join first history writer");
        let mut right = right_worker.join().expect("join second history writer");
        let reopened = FileHistory::open(directory.path(), "shared-session", directory.path())
            .expect("reopen committed history");
        let mut ids = reopened
            .snapshots()
            .iter()
            .map(|snapshot| snapshot.message_id.as_str())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, ["left-turn", "right-turn"]);

        let file_a = directory.path().join("a.txt");
        let file_b = directory.path().join("b.txt");
        fs::write(&file_a, "A before edit").expect("write A");
        fs::write(&file_b, "B before edit").expect("write B");
        left.track_edit(&file_a)
            .expect("track A from first instance");
        fs::write(&file_a, "A after edit").expect("edit A");
        right
            .track_edit(&file_b)
            .expect("track B from second instance");
        fs::write(&file_b, "B after edit").expect("edit B");

        let mut reopened = FileHistory::open(directory.path(), "shared-session", directory.path())
            .expect("reopen histories with both tracked files");
        assert!(reopened.tracked_files().any(|path| path == "a.txt"));
        assert!(reopened.tracked_files().any(|path| path == "b.txt"));
        assert!(reopened.has_changes("right-turn").expect("check snapshot"));
        reopened
            .rewind("right-turn")
            .expect("rewind merged snapshot");
        assert_eq!(fs::read_to_string(&file_a).unwrap(), "A before edit");
        assert_eq!(fs::read_to_string(&file_b).unwrap(), "B before edit");
    }

    #[test]
    fn stale_first_run_legacy_import_preserves_peer_manifest() {
        let directory = tempfile::tempdir().expect("create file-history directory");
        let mut importer = FileHistory::open(directory.path(), "shared-import", directory.path())
            .expect("open first history before manifest exists");
        let mut peer = FileHistory::open(directory.path(), "shared-import", directory.path())
            .expect("open second history before manifest exists");
        let stale_log = LegacyFileHistoryLog {
            previous_session_id: None,
            snapshots: vec![FileHistorySnapshot {
                message_id: "stale-import".to_owned(),
                tracked_file_backups: Default::default(),
                timestamp: 1,
            }],
        };

        peer.snapshot("peer-committed")
            .expect("commit peer manifest");
        let report = importer
            .resume_legacy_log_from(directory.path(), &stale_log)
            .expect("skip a stale first-run import");
        assert_eq!(report.snapshots_restored, 1);

        let reopened = FileHistory::open(directory.path(), "shared-import", directory.path())
            .expect("reopen peer manifest");
        assert_eq!(
            reopened
                .snapshots()
                .iter()
                .map(|snapshot| snapshot.message_id.as_str())
                .collect::<Vec<_>>(),
            ["peer-committed"]
        );
    }

    fn block_manifest_commit(history: &FileHistory) -> Vec<u8> {
        let manifest_path = history.manifest_path();
        let manifest = fs::read(&manifest_path).expect("read baseline manifest");
        fs::remove_file(&manifest_path).expect("remove baseline manifest");
        fs::create_dir(&manifest_path).expect("block manifest replacement");
        manifest
    }

    fn allow_manifest_commit(history: &FileHistory, manifest: &[u8]) {
        let manifest_path = history.manifest_path();
        fs::remove_dir(&manifest_path).expect("unblock manifest replacement");
        fs::write(&manifest_path, manifest).expect("restore baseline manifest");
    }

    #[test]
    fn failed_snapshot_manifest_commit_leaves_memory_unchanged() {
        let directory = tempfile::tempdir().expect("create temporary file-history directory");
        let mut history = FileHistory::open(directory.path(), "snapshot-failure", directory.path())
            .expect("open file history");
        history
            .snapshot("baseline")
            .expect("save baseline snapshot");

        let snapshots_before_failure = history.snapshots().to_vec();
        let sequence_before_failure = history.snapshot_sequence();
        block_manifest_commit(&history);

        assert!(history.snapshot("failed").is_err());
        assert_eq!(history.snapshots(), snapshots_before_failure.as_slice());
        assert_eq!(history.snapshot_sequence(), sequence_before_failure);
    }

    #[test]
    fn failed_log_restore_manifest_commit_preserves_state_and_retries() {
        let directory = tempfile::tempdir().expect("create temporary file-history directory");
        let mut history =
            FileHistory::open(directory.path(), "log-restore-failure", directory.path())
                .expect("open file history");
        history
            .snapshot("baseline")
            .expect("save baseline snapshot");
        history
            .track_edit(directory.path().join("baseline.txt"))
            .expect("track missing baseline file");
        history
            .snapshot("baseline-second")
            .expect("save second baseline snapshot");
        let snapshots_before_failure = history.snapshots.clone();
        let tracked_files_before_failure = history.tracked_files.clone();
        let sequence_before_failure = history.snapshot_sequence();
        let imported = vec![FileHistorySnapshot {
            message_id: "imported".to_owned(),
            tracked_file_backups: [(
                directory
                    .path()
                    .join("imported.txt")
                    .to_string_lossy()
                    .into_owned(),
                FileHistoryBackup {
                    backup_file_name: None,
                    version: 1,
                    backup_time: 0,
                },
            )]
            .into_iter()
            .collect(),
            timestamp: 0,
        }];
        let manifest = block_manifest_commit(&history);

        assert!(history.restore_from_log(&imported).is_err());
        assert_eq!(history.snapshots, snapshots_before_failure);
        assert_eq!(history.tracked_files, tracked_files_before_failure);
        assert_eq!(history.snapshot_sequence(), sequence_before_failure);

        allow_manifest_commit(&history, &manifest);
        history
            .restore_from_log(&imported)
            .expect("retry legacy restore");
        let reopened = FileHistory::open(directory.path(), "log-restore-failure", directory.path())
            .expect("reopen imported history");
        assert_eq!(reopened.snapshots, history.snapshots);
        assert_eq!(reopened.tracked_files, history.tracked_files);
        assert_eq!(
            reopened.tracked_files().collect::<Vec<_>>(),
            ["imported.txt"]
        );
        assert_eq!(reopened.snapshot_sequence(), imported.len() as u64);
    }

    #[test]
    fn failed_track_edit_manifest_commit_preserves_state_and_retries() {
        let directory = tempfile::tempdir().expect("create temporary file-history directory");
        let mut history =
            FileHistory::open(directory.path(), "track-edit-failure", directory.path())
                .expect("open file history");
        history
            .snapshot("baseline")
            .expect("save baseline snapshot");
        let path = directory.path().join("tracked.txt");
        fs::write(&path, "before edit").expect("create tracked file");
        let snapshots_before_failure = history.snapshots.clone();
        let sequence_before_failure = history.snapshot_sequence();
        let manifest = block_manifest_commit(&history);

        assert!(history.track_edit(&path).is_err());
        assert_eq!(history.snapshots, snapshots_before_failure);
        assert!(history.tracked_files.is_empty());
        assert_eq!(history.snapshot_sequence(), sequence_before_failure);

        allow_manifest_commit(&history, &manifest);
        history.track_edit(&path).expect("retry tracking edit");
        fs::write(&path, "after edit").expect("edit tracked file");
        let mut reopened =
            FileHistory::open(directory.path(), "track-edit-failure", directory.path())
                .expect("reopen tracked history");
        assert_eq!(reopened.snapshots, history.snapshots);
        assert_eq!(reopened.tracked_files, history.tracked_files);
        reopened
            .rewind("baseline")
            .expect("restore committed backup");
        assert_eq!(
            fs::read_to_string(&path).expect("read restored file"),
            "before edit"
        );
    }

    #[test]
    fn failed_session_copy_manifest_commit_preserves_target_and_retries() {
        let directory = tempfile::tempdir().expect("create temporary file-history directory");
        let mut source = FileHistory::open(directory.path(), "copy-source", directory.path())
            .expect("open source history");
        source.snapshot("source").expect("save source snapshot");
        let source_path = directory.path().join("source.txt");
        fs::write(&source_path, "source contents").expect("write source file");
        source
            .track_edit(&source_path)
            .expect("back up source file");
        source
            .snapshot("source-second")
            .expect("save second source snapshot");
        let mut target = FileHistory::open(directory.path(), "copy-target", directory.path())
            .expect("open target history");
        target.snapshot("target").expect("save target snapshot");
        target
            .track_edit(directory.path().join("target.txt"))
            .expect("track missing target file");
        let snapshots_before_failure = target.snapshots.clone();
        let tracked_files_before_failure = target.tracked_files.clone();
        let sequence_before_failure = target.snapshot_sequence();
        let manifest = block_manifest_commit(&target);

        assert!(source.copy_to_session(&mut target).is_err());
        assert_eq!(target.snapshots, snapshots_before_failure);
        assert_eq!(target.tracked_files, tracked_files_before_failure);
        assert_eq!(target.snapshot_sequence(), sequence_before_failure);

        allow_manifest_commit(&target, &manifest);
        source
            .copy_to_session(&mut target)
            .expect("retry session copy");
        let reopened = FileHistory::open(directory.path(), "copy-target", directory.path())
            .expect("reopen copied history");
        assert_eq!(reopened.snapshots, source.snapshots);
        assert_eq!(reopened.tracked_files, source.tracked_files);
        assert_eq!(reopened.snapshot_sequence(), source.snapshot_sequence());
    }

    #[test]
    fn failed_legacy_resume_manifest_commit_preserves_state_and_retries() {
        let directory = tempfile::tempdir().expect("create temporary file-history directory");
        let mut source = FileHistory::open(directory.path(), "legacy-source", directory.path())
            .expect("open source history");
        source.snapshot("source").expect("save source snapshot");
        let source_path = directory.path().join("source.txt");
        fs::write(&source_path, "source contents").expect("write source file");
        source
            .track_edit(&source_path)
            .expect("back up source file");
        source
            .snapshot("source-second")
            .expect("save second source snapshot");
        let log = LegacyFileHistoryLog {
            previous_session_id: Some(source.session_id().to_owned()),
            snapshots: source.snapshots.clone(),
        };
        let mut target = FileHistory::open(directory.path(), "legacy-target", directory.path())
            .expect("open target history");
        target.snapshot("target").expect("save target snapshot");
        let snapshots_before_failure = target.snapshots.clone();
        let tracked_files_before_failure = target.tracked_files.clone();
        let sequence_before_failure = target.snapshot_sequence();
        let manifest = block_manifest_commit(&target);

        assert!(
            target
                .resume_legacy_log_from(directory.path(), &log)
                .is_err()
        );
        assert_eq!(target.snapshots, snapshots_before_failure);
        assert_eq!(target.tracked_files, tracked_files_before_failure);
        assert_eq!(target.snapshot_sequence(), sequence_before_failure);

        allow_manifest_commit(&target, &manifest);
        let report = target
            .resume_legacy_log_from(directory.path(), &log)
            .expect("retry legacy resume");
        assert_eq!(report.snapshots_restored, source.snapshots.len());
        assert_eq!(report.snapshots_skipped, 0);
        let reopened = FileHistory::open(directory.path(), "legacy-target", directory.path())
            .expect("reopen migrated history");
        assert_eq!(reopened.snapshots, source.snapshots);
        assert_eq!(reopened.tracked_files, source.tracked_files);
        assert_eq!(reopened.snapshot_sequence(), source.snapshot_sequence());
    }

    fn assert_conflicting_backup_migration_preserves_committed_bytes(legacy_resume: bool) {
        for target_contents in ["target", "longer target contents"] {
            let directory = tempfile::tempdir().expect("create migration directory");
            let path = directory.path().join("shared.txt");
            let mut source = FileHistory::open(directory.path(), "source", directory.path())
                .expect("open source history");
            source.snapshot("source-turn").expect("snapshot source");
            fs::write(&path, "source").expect("write source bytes");
            source.track_edit(&path).expect("track source bytes");
            let log = LegacyFileHistoryLog {
                previous_session_id: Some(source.session_id().to_owned()),
                snapshots: source.snapshots.clone(),
            };
            let mut target = FileHistory::open(directory.path(), "target", directory.path())
                .expect("open target history");
            target.snapshot("target-turn").expect("snapshot target");
            fs::write(&path, target_contents).expect("write target bytes");
            target.track_edit(&path).expect("track target bytes");
            let target_name = target.snapshots[0].tracked_file_backups["shared.txt"]
                .backup_file_name
                .clone()
                .expect("target backup name");
            assert_eq!(
                source.snapshots[0].tracked_file_backups["shared.txt"].backup_file_name,
                Some(target_name.clone())
            );
            let target_snapshots = target.snapshots.clone();
            let manifest = block_manifest_commit(&target);
            let migrate = |target: &mut FileHistory| {
                if legacy_resume {
                    target
                        .resume_legacy_log_from(directory.path(), &log)
                        .map(|_| ())
                } else {
                    source.copy_to_session(target)
                }
            };

            assert!(migrate(&mut target).is_err());
            assert_eq!(target.snapshots, target_snapshots);
            assert_eq!(
                fs::read_to_string(target.backup_path(&target_name)).expect("read target backup"),
                target_contents
            );

            allow_manifest_commit(&target, &manifest);
            let mut reopened = FileHistory::open(directory.path(), "target", directory.path())
                .expect("reopen original target");
            reopened
                .rewind("target-turn")
                .expect("restore original target");
            assert_eq!(
                fs::read_to_string(&path).expect("read original target"),
                target_contents
            );

            migrate(&mut target).expect("retry migration");
            let imported_name = target.snapshots[0].tracked_file_backups["shared.txt"]
                .backup_file_name
                .clone()
                .expect("imported backup name");
            assert_ne!(imported_name, target_name);
            assert_eq!(
                fs::read_to_string(target.backup_path(&imported_name))
                    .expect("read imported backup"),
                "source"
            );
            assert_eq!(
                fs::read_to_string(target.backup_path(&target_name))
                    .expect("read old target backup"),
                target_contents
            );
            migrate(&mut target).expect("repeat migration");
            assert_eq!(
                target.snapshots[0].tracked_file_backups["shared.txt"].backup_file_name,
                Some(imported_name)
            );
            let mut reopened = FileHistory::open(directory.path(), "target", directory.path())
                .expect("reopen migrated history");
            reopened
                .rewind("source-turn")
                .expect("restore imported bytes");
            assert_eq!(
                fs::read_to_string(&path).expect("read restored source"),
                "source"
            );
        }
    }

    #[test]
    fn conflicting_session_copy_preserves_backups_across_manifest_failure_and_retry() {
        assert_conflicting_backup_migration_preserves_committed_bytes(false);
    }

    #[test]
    fn conflicting_legacy_resume_preserves_backups_across_manifest_failure_and_retry() {
        assert_conflicting_backup_migration_preserves_committed_bytes(true);
    }

    #[test]
    fn backup_copy_preserves_a_conflicting_existing_destination() {
        let directory = tempfile::tempdir().expect("create backup-copy directory");
        let source = directory.path().join("source");
        let destination = directory.path().join("destination");
        fs::write(&source, "source").expect("write source");
        fs::write(&destination, "target").expect("write destination");

        assert!(copy_backup_file(&source, &destination).is_err());
        assert_eq!(
            fs::read_to_string(&destination).expect("read destination"),
            "target"
        );
        fs::write(&source, "target").expect("match source bytes");
        copy_backup_file(&source, &destination).expect("reuse identical destination");
    }

    #[test]
    fn same_size_edit_with_an_older_timestamp_survives_snapshot_and_rewind() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tracked.txt");
        let mut history = FileHistory::open(directory.path(), "mtime", directory.path()).unwrap();
        fs::write(&path, "old").unwrap();
        history.snapshot("first").unwrap();
        history.track_edit(&path).unwrap();
        fs::write(&path, "new").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();

        let preview = history.diff_stats("first").unwrap().unwrap();
        assert_eq!(preview.files_changed, [path.clone()]);
        assert!(history.has_changes("first").unwrap());
        history.snapshot("second").unwrap();
        assert_eq!(
            history.rewind("first").unwrap().files_changed,
            preview.files_changed
        );
        assert_eq!(fs::read(&path).unwrap(), b"old");
        history.rewind("second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn binary_and_oversized_changes_are_previewed_without_inventing_line_counts() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut history = FileHistory::open(root, "preview", root).unwrap();
        let created = root.join("a-created");
        let edited = root.join("b-edited");
        let large = root.join("c-large");
        let removed = root.join("d-removed");
        let text = root.join("e-text");
        fs::write(&edited, [0xff, 1]).unwrap();
        fs::write(&removed, b"one\0two\n").unwrap();
        history.snapshot("turn").unwrap();
        assert!(history.rewind_if_present("legacy").unwrap().is_none());
        assert!(history.rewind("legacy").is_err());
        let paths = [created, edited, large, removed, text];
        for path in &paths {
            history.track_edit(path).unwrap();
        }
        assert!(!history.has_changes("turn").unwrap());
        fs::write(&paths[0], [0xff, 0xfe]).unwrap();
        fs::write(&paths[1], [0xff, 2]).unwrap();
        fs::File::create(&paths[2])
            .unwrap()
            .set_len(MAX_HISTORY_COMPARE_BYTES + 1)
            .unwrap();
        fs::remove_file(&paths[3]).unwrap();
        fs::write(&paths[4], b"one\ntwo\n").unwrap();

        let stats = history.diff_stats("turn").unwrap().unwrap();
        assert_eq!(stats.files_changed, paths);
        assert_eq!((stats.insertions, stats.deletions), (2, 0));
        assert_eq!(
            history.rewind("turn").unwrap().files_changed,
            stats.files_changed
        );
        assert!(!paths[0].exists() && !paths[2].exists() && !paths[4].exists());
        assert_eq!(fs::read(&paths[1]).unwrap(), [0xff, 1]);
        assert_eq!(fs::read(&paths[3]).unwrap(), b"one\0two\n");
        assert!(
            history
                .diff_stats("turn")
                .unwrap()
                .unwrap()
                .files_changed
                .is_empty()
        );
    }

    #[test]
    fn read_only_backup_preserves_permissions_and_reports_metadata_only_change() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut history = FileHistory::open(root, "readonly", root).unwrap();
        let path = root.join("tracked");
        fs::write(&path, b"before").unwrap();
        let writable = fs::metadata(&path).unwrap().permissions();
        let mut readonly = writable.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly.clone()).unwrap();
        history.snapshot("turn").unwrap();
        history.track_edit(&path).unwrap();
        let name = history.snapshots()[0].tracked_file_backups["tracked"]
            .backup_file_name
            .as_deref()
            .unwrap();
        let backup = history.backup_path(name);
        assert_eq!(fs::metadata(&backup).unwrap().permissions(), readonly);
        assert!(!history.has_changes("turn").unwrap());
        assert!(history.rewind("turn").unwrap().files_changed.is_empty());

        for contents in [b"before", b"edited"] {
            fs::set_permissions(&path, writable.clone()).unwrap();
            fs::write(&path, contents).unwrap();
            let stats = history.diff_stats("turn").unwrap().unwrap();
            assert_eq!(stats.files_changed, [path.clone()]);
            let lines = usize::from(contents != b"before");
            assert_eq!((stats.insertions, stats.deletions), (lines, lines));
            assert_eq!(
                history.rewind("turn").unwrap().files_changed,
                stats.files_changed
            );
            assert_eq!(fs::read(&path).unwrap(), b"before");
            assert_eq!(fs::metadata(&path).unwrap().permissions(), readonly);
            assert!(!history.has_changes("turn").unwrap());
        }
    }

    #[cfg(windows)]
    #[test]
    fn duplicate_missing_destinations_do_not_publish_earlier_restores() {
        for alias in ["z-EDITED", "./z-edited"] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let mut history = FileHistory::open(root, "aliases", root).unwrap();
            let first = root.join("b-edited");
            let last = root.join("z-edited");
            history.snapshot("turn").unwrap();
            fs::write(&first, b"old b").unwrap();
            history.track_edit(&first).unwrap();
            fs::write(&first, b"new b").unwrap();
            fs::write(&last, b"old z").unwrap();
            history.track_edit(&last).unwrap();
            let mut snapshots = history.snapshots().to_vec();
            let backups = &mut snapshots[0].tracked_file_backups;
            backups.insert(alias.into(), backups["b-edited"].clone());
            history.restore_from_log(&snapshots).unwrap();
            fs::remove_file(&last).unwrap();
            let before = fs::read(history.manifest_path()).unwrap();
            assert!(history.rewind("turn").is_err());
            assert_eq!(fs::read(&first).unwrap(), b"new b", "{alias}");
            assert!(!last.exists(), "{alias}");
            assert_eq!(fs::read(history.manifest_path()).unwrap(), before);
        }
    }

    #[cfg(windows)]
    #[test]
    fn replay_skips_an_identical_oversized_readonly_file_but_rejects_a_changed_tail() {
        use std::io::{Seek, SeekFrom};

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut history = FileHistory::open(root, "readonly-large", root).unwrap();
        let path = root.join("large");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_HISTORY_COMPARE_BYTES + 1).unwrap();
        let writable = file.metadata().unwrap().permissions();
        let mut readonly = writable.clone();
        readonly.set_readonly(true);
        file.set_permissions(readonly.clone()).unwrap();
        drop(file);
        history.snapshot("turn").unwrap();
        history.track_edit(&path).unwrap();
        fs::set_permissions(&path, writable.clone()).unwrap();
        fs::write(&path, b"replacement").unwrap();
        assert_eq!(
            history.rewind("turn").unwrap().files_changed,
            [path.clone()]
        );
        assert_eq!(fs::metadata(&path).unwrap().permissions(), readonly);
        let mut reopened = FileHistory::open(root, "readonly-large", root).unwrap();
        assert!(reopened.rewind("turn").unwrap().files_changed.is_empty());

        fs::set_permissions(&path, writable).unwrap();
        let mut file = fs::File::options().write(true).open(&path).unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        file.write_all(b"x").unwrap();
        file.set_permissions(readonly.clone()).unwrap();
        drop(file);
        assert!(reopened.rewind("turn").is_err());
        assert_eq!(fs::metadata(&path).unwrap().permissions(), readonly);
        let mut file = fs::File::open(&path).unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        let mut tail = [0];
        file.read_exact(&mut tail).unwrap();
        assert_eq!(&tail, b"x");
    }

    #[cfg(windows)]
    #[test]
    fn locked_late_backup_or_target_keeps_every_file_for_unlock_and_retry() {
        use std::os::windows::fs::OpenOptionsExt;

        for (locked, sharing) in [("backup", 0), ("target", 1), ("target", 7), ("removal", 1)] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let mut history = FileHistory::open(root, "locked", root).unwrap();
            let created = root.join("a-created");
            let edited = root.join("b-edited");
            let last = root.join("z-last");
            fs::write(&edited, b"old b").unwrap();
            if locked != "removal" {
                fs::write(&last, b"old z").unwrap();
            }
            history.snapshot("turn").unwrap();
            for path in [&created, &edited, &last] {
                history.track_edit(path).unwrap();
            }
            fs::write(&created, b"new a").unwrap();
            fs::write(&edited, b"new b").unwrap();
            fs::write(&last, b"new z").unwrap();
            let before = fs::read(history.manifest_path()).unwrap();
            let entries = fs::read_dir(root).unwrap().count();
            let blocked = if locked == "backup" {
                let name = history.snapshots()[0].tracked_file_backups["z-last"]
                    .backup_file_name
                    .as_deref()
                    .unwrap();
                history.backup_path(name)
            } else {
                last.clone()
            };
            let guard = fs::File::options()
                .read(true)
                .share_mode(sharing)
                .open(blocked)
                .unwrap();
            let result = history.rewind_if_present("turn");
            drop(guard);
            assert!(result.is_err(), "{locked} sharing {sharing}: {result:?}");
            assert_eq!(fs::read(history.manifest_path()).unwrap(), before);
            assert_eq!(fs::read(&created).unwrap(), b"new a");
            assert_eq!(
                fs::read(&edited).unwrap(),
                b"new b",
                "{locked} sharing {sharing}"
            );
            assert_eq!(fs::read(&last).unwrap(), b"new z");
            assert_eq!(fs::read_dir(root).unwrap().count(), entries);

            let mut reopened = FileHistory::open(root, "locked", root).unwrap();
            let stats = reopened.diff_stats("turn").unwrap().unwrap();
            assert_eq!(stats.files_changed.len(), 3);
            assert_eq!(
                reopened.rewind("turn").unwrap().files_changed,
                stats.files_changed
            );
            assert!(!created.exists());
            assert_eq!(fs::read(&edited).unwrap(), b"old b");
            if locked == "removal" {
                assert!(!last.exists());
            } else {
                assert_eq!(fs::read(&last).unwrap(), b"old z");
            }
            assert!(reopened.rewind("turn").unwrap().files_changed.is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn oversized_backup_retries_after_failed_manifest_commit_and_preserves_old_conflict() {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut history = FileHistory::open(root, "large", root).unwrap();
        let path = root.join("large");
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(b"large").unwrap();
        file.set_len(MAX_HISTORY_COMPARE_BYTES + 1).unwrap();
        drop(file);
        history.snapshot("turn").unwrap();
        let manifest = history.manifest_path();
        let before = fs::read(&manifest).unwrap();
        let preferred = history.backup_path(&super::backup_file_name(&path, 1));
        let guard = fs::File::options()
            .read(true)
            .share_mode(1)
            .open(&manifest)
            .unwrap();
        assert!(history.track_edit(&path).is_err());
        assert_eq!(fs::read(&manifest).unwrap(), before);
        assert!(!preferred.exists());
        assert_eq!(history.tracked_files().count(), 0);
        drop(guard);

        // A previous build or interrupted process might have left this name.
        fs::write(&preferred, b"older backup").unwrap();
        let mut reopened = FileHistory::open(root, "large", root).unwrap();
        reopened.track_edit(&path).unwrap();
        let name = reopened.snapshots()[0].tracked_file_backups["large"]
            .backup_file_name
            .as_deref()
            .unwrap();
        let backup = reopened.backup_path(name);
        assert_ne!(backup, preferred);
        assert_eq!(fs::read(&preferred).unwrap(), b"older backup");
        assert_eq!(
            fs::metadata(&backup).unwrap().len(),
            MAX_HISTORY_COMPARE_BYTES + 1
        );
        let mut prefix = [0; 5];
        fs::File::open(backup)
            .unwrap()
            .read_exact(&mut prefix)
            .unwrap();
        assert_eq!(&prefix, b"large");
    }

    #[test]
    fn failed_final_commit_restores_created_removed_and_replaced_files_for_retry() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut history = FileHistory::open(root, "rollback", root).unwrap();
        let created = root.join("created");
        let removed = root.join("removed");
        let edited = root.join("edited");
        let original = [0xff, 0, 1];
        fs::write(&removed, b"deleted").unwrap();
        fs::write(&edited, b"old").unwrap();
        let writable = fs::metadata(&edited).unwrap().permissions();
        let mut readonly = writable.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&edited, readonly).unwrap();
        history.snapshot("turn").unwrap();
        for path in [&created, &edited, &removed] {
            history.track_edit(path).unwrap();
        }
        fs::write(&created, original).unwrap();
        fs::remove_file(&removed).unwrap();
        fs::set_permissions(&edited, writable.clone()).unwrap();
        fs::write(&edited, b"new").unwrap();
        let modified = fs::metadata(&edited).unwrap().modified().unwrap();
        let manifest = fs::read(history.manifest_path()).unwrap();
        let entries = fs::read_dir(root).unwrap().count();
        let error = history
            .rewind_with_commit("turn", super::MissingSnapshot::Reject, || {
                assert!(!created.exists());
                assert_eq!(fs::read(&edited)?, b"old");
                assert!(fs::metadata(&edited)?.permissions().readonly());
                assert_eq!(fs::read(&removed)?, b"deleted");
                anyhow::bail!("late session failure")
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "late session failure");
        assert_eq!(fs::read(&created).unwrap(), original);
        assert_eq!(fs::read(&edited).unwrap(), b"new");
        assert_eq!(fs::metadata(&edited).unwrap().modified().unwrap(), modified);
        assert_eq!(fs::metadata(&edited).unwrap().permissions(), writable);
        assert!(!removed.exists());
        assert_eq!(fs::read(history.manifest_path()).unwrap(), manifest);
        assert_eq!(fs::read_dir(root).unwrap().count(), entries);
        assert_eq!(history.rewind("turn").unwrap().files_changed.len(), 3);
        assert!(history.rewind("turn").unwrap().files_changed.is_empty());
    }

    #[test]
    fn rollback_preserves_concurrent_writes_and_reports_each_recovery_path() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut history = FileHistory::open(root, "concurrent", root).unwrap();
        let created = root.join("created");
        let edited = root.join("edited");
        let other = root.join("other");
        fs::write(&edited, b"old").unwrap();
        fs::write(&other, b"before").unwrap();
        history.snapshot("turn").unwrap();
        for path in [&created, &edited, &other] {
            history.track_edit(path).unwrap();
        }
        fs::write(&created, b"created before rewind").unwrap();
        fs::write(&edited, b"edited before rewind").unwrap();
        fs::write(&other, b"other before rewind").unwrap();
        let manifest = fs::read(history.manifest_path()).unwrap();
        let error = history
            .rewind_with_commit("turn", super::MissingSnapshot::Reject, || {
                let modified = fs::metadata(&edited)?.modified()?;
                fs::write(&created, b"recreated during rewind")?;
                fs::write(&edited, b"EXT")?;
                fs::File::options()
                    .write(true)
                    .open(&edited)?
                    .set_modified(modified)?;
                anyhow::bail!("session commit failed")
            })
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("rewind rollback incomplete"), "{message}");
        assert!(message.contains("session commit failed"));
        assert_eq!(fs::read(&edited).unwrap(), b"EXT");
        assert_eq!(fs::read(&created).unwrap(), b"recreated during rewind");
        assert_eq!(fs::read(&other).unwrap(), b"other before rewind");
        let mut saved = Vec::new();
        for entry in fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() && ![&created, &edited, &other].contains(&&path) {
                assert!(message.contains(path.file_name().unwrap().to_str().unwrap()));
                saved.push(fs::read(path).unwrap());
            }
        }
        saved.sort();
        assert_eq!(
            saved,
            [
                b"created before rewind".to_vec(),
                b"edited before rewind".to_vec()
            ]
        );
        assert_eq!(fs::read(history.manifest_path()).unwrap(), manifest);
    }

    #[test]
    fn missing_backup_stops_rewind_before_removing_new_files_and_allows_retry() {
        let directory = tempfile::tempdir().unwrap();
        let mut history = FileHistory::open(directory.path(), "missing", directory.path()).unwrap();
        let created = directory.path().join("a-created.txt");
        let edited = directory.path().join("z-edited.txt");
        fs::write(&edited, "original").unwrap();
        history.snapshot("turn").unwrap();
        history.track_edit(&created).unwrap();
        history.track_edit(&edited).unwrap();
        fs::write(&created, "new").unwrap();
        fs::write(&edited, "edited").unwrap();
        let name = history.snapshots()[0].tracked_file_backups["z-edited.txt"]
            .backup_file_name
            .as_deref()
            .unwrap();
        let backup = history.backup_path(name);
        fs::remove_file(&backup).unwrap();

        assert!(history.rewind("turn").is_err());
        assert_eq!(fs::read(&created).unwrap(), b"new");
        assert_eq!(fs::read(&edited).unwrap(), b"edited");
        assert!(history.diff_stats("turn").is_err());

        fs::write(backup, "original").unwrap();
        history.rewind("turn").unwrap();
        assert!(!created.exists());
        assert_eq!(fs::read(&edited).unwrap(), b"original");
    }

    #[cfg(windows)]
    #[test]
    fn blocked_replacements_preserve_manifest_and_worktree_for_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::path::Path;

        // Keep the original readable through refresh, but deny rename/delete
        // so the failure happens at the actual replacement step.
        let deny_replacement = |path: &Path| {
            fs::File::options()
                .read(true)
                .share_mode(1)
                .open(path)
                .unwrap()
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tracked.txt");
        let mut history = FileHistory::open(directory.path(), "locked", directory.path()).unwrap();
        fs::write(&path, "original").unwrap();
        history.snapshot("first").unwrap();
        history.track_edit(&path).unwrap();
        fs::write(&path, "changed").unwrap();
        let manifest = history.manifest_path();
        let before = fs::read(&manifest).unwrap();
        let guard = deny_replacement(&manifest);
        let error = history.snapshot("second").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("could not commit file history manifest")
        );
        assert_eq!(fs::read(&manifest).unwrap(), before);
        assert_eq!(history.snapshot_sequence(), 1);
        drop(guard);
        history.snapshot("second").unwrap();

        let guard = deny_replacement(&path);
        let error = history.rewind("first").unwrap_err();
        assert!(error.to_string().contains("could not restore"));
        assert_eq!(fs::read(&path).unwrap(), b"changed");
        drop(guard);
        let mut reopened = FileHistory::open(directory.path(), "locked", directory.path()).unwrap();
        reopened.rewind("first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"original");
        reopened.rewind("second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"changed");
    }

    #[cfg(windows)]
    #[test]
    fn long_paths_support_manifest_backup_and_worktree_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("a".repeat(140)).join("b".repeat(140));
        let worktree = root.join("worktree");
        fs::create_dir_all(&worktree).unwrap();
        let path = worktree.join("tracked.txt");
        fs::write(&path, "original").unwrap();
        let mut history = FileHistory::open(&root, "long", &worktree).unwrap();
        history.snapshot("turn").unwrap();
        history.track_edit(&path).unwrap();
        fs::write(&path, "changed").unwrap();

        let mut reopened = FileHistory::open(&root, "long", &worktree).unwrap();
        reopened.rewind("turn").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"original");
    }

    #[test]
    fn line_counts_exclude_only_non_overlapping_prefix_and_suffix() {
        assert_eq!(super::line_delta("", ""), (0, 0));
        assert_eq!(super::line_delta("x\nx\nx\n", "x\nx\n"), (1, 0));
        assert_eq!(super::line_delta("x\r\ny\n", "x\nold\ny"), (0, 1));
        assert_eq!(super::line_delta("a\nx\ny\nb", "a\nz\nb"), (2, 1));
        let empty_lines = "\n".repeat(65_536);
        assert_eq!(super::line_delta(&empty_lines, "\n"), (65_535, 0));
    }
}
