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
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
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
const MANIFEST_FILE: &str = "manifest.json";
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
        match fs::read_to_string(&manifest) {
            Ok(bytes) => {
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
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not read {}", manifest.display()));
            }
        }
        Ok(history)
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
        self.save_manifest_state(&restored, &tracked_files, snapshot_sequence)?;
        self.snapshots = restored;
        self.tracked_files = tracked_files;
        self.snapshot_sequence = snapshot_sequence;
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
        let Some(previous_session_id) = log.previous_session_id.as_deref() else {
            report.snapshots_restored = log.snapshots.len();
            self.restore_from_log(&log.snapshots)?;
            return Ok(report);
        };
        crate::session::validate_session_id(previous_session_id)?;
        let source_dir = legacy_config_dir
            .join("file-history")
            .join(previous_session_id);
        if source_dir == self.backup_dir() || log.snapshots.is_empty() {
            report.snapshots_restored = log.snapshots.len();
            self.restore_from_log(&log.snapshots)?;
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
        self.restore_from_log(&migrated)?;
        Ok(report)
    }

    /// Record the current bytes of every tracked file for `message_id`.
    ///
    /// Existing backups are reused when size, permissions and bytes are
    /// unchanged.  A missing file is recorded as a null backup and is later
    /// removed if it exists when the snapshot is restored.
    pub fn snapshot(&mut self, message_id: impl Into<String>) -> Result<()> {
        let message_id = message_id.into();
        let previous = self.snapshots.last();
        let mut backups = BTreeMap::new();
        for tracking_path in self.tracked_files.clone() {
            let path = self.expand_path(&tracking_path);
            let previous_backup =
                previous.and_then(|snapshot| snapshot.tracked_file_backups.get(&tracking_path));
            let next_version = previous_backup.map_or(1, |backup| backup.version.saturating_add(1));
            let backup = match fs::metadata(&path) {
                Ok(_)
                    if previous_backup
                        .and_then(|backup| backup.backup_file_name.as_deref())
                        .is_some_and(|name| !self.origin_changed(&path, name)) =>
                {
                    previous_backup.cloned().expect("checked above")
                }
                Ok(_) => self.create_backup(&path, next_version)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => FileHistoryBackup {
                    backup_file_name: None,
                    version: next_version,
                    backup_time: now_millis(),
                },
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("could not stat tracked file {}", path.display())
                    });
                }
            };
            backups.insert(tracking_path, backup);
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
        self.save_manifest_state(&snapshots, &self.tracked_files, snapshot_sequence)?;
        self.snapshots = snapshots;
        self.snapshot_sequence = snapshot_sequence;
        // Persist first, then delete: a concurrent reader of the manifest never
        // sees a snapshot whose backup file was removed ahead of it.
        self.prune_unreferenced_backups(&evicted_backups);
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
        let Some(snapshot) = self.snapshots.last() else {
            bail!("cannot track file edit before the first file-history snapshot")
        };
        if snapshot.tracked_file_backups.contains_key(&tracking_path) {
            return Ok(());
        }
        let backup = self.create_backup(file_path, 1)?;
        let mut snapshots = self.snapshots.clone();
        snapshots
            .last_mut()
            .expect("snapshot still exists")
            .tracked_file_backups
            .insert(tracking_path.clone(), backup);
        let mut tracked_files = self.tracked_files.clone();
        tracked_files.insert(tracking_path);
        self.save_manifest_state(&snapshots, &tracked_files, self.snapshot_sequence)?;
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

    /// Restore the latest snapshot carrying `message_id`.
    pub fn rewind(&mut self, message_id: &str) -> Result<RestoreReport> {
        let index = self
            .snapshots
            .iter()
            .rposition(|snapshot| snapshot.message_id == message_id)
            .with_context(|| format!("file-history snapshot for {message_id} was not found"))?;
        let target = self.snapshots[index].clone();
        let mut report = RestoreReport::default();
        for tracking_path in self.tracked_files.clone() {
            let path = self.expand_path(&tracking_path);
            let backup_name = target
                .tracked_file_backups
                .get(&tracking_path)
                .map(|backup| backup.backup_file_name.clone())
                .or_else(|| self.first_version(&tracking_path));
            let Some(backup_name) = backup_name else {
                continue;
            };
            match backup_name {
                None => match fs::remove_file(&path) {
                    Ok(()) => report.files_changed.push(path),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("could not remove {}", path.display()));
                    }
                },
                Some(name) => {
                    let backup_path = self.backup_path(&name);
                    let backup_metadata = fs::metadata(&backup_path).with_context(|| {
                        format!("file-history backup not found: {}", backup_path.display())
                    })?;
                    if self.origin_changed(&path, &name) {
                        restore_file_atomically(&backup_path, &path, &backup_metadata)?;
                        report.files_changed.push(path);
                    }
                }
            }
        }
        Ok(report)
    }

    /// Return whether restoring `message_id` would modify any tracked file.
    pub fn has_changes(&self, message_id: &str) -> Result<bool> {
        let index = self
            .snapshots
            .iter()
            .rposition(|snapshot| snapshot.message_id == message_id);
        let Some(index) = index else { return Ok(false) };
        let target = &self.snapshots[index];
        for tracking_path in &self.tracked_files {
            let path = self.expand_path(tracking_path);
            let backup_name = target
                .tracked_file_backups
                .get(tracking_path)
                .map(|backup| backup.backup_file_name.clone())
                .or_else(|| self.first_version(tracking_path));
            match backup_name {
                Some(None) => {
                    if path.exists() {
                        return Ok(true);
                    }
                }
                Some(Some(name)) if self.origin_changed(&path, &name) => return Ok(true),
                None | Some(Some(_)) => {}
            }
        }
        Ok(false)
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
        for tracking_path in &self.tracked_files {
            let path = self.expand_path(tracking_path);
            let backup_name = target
                .tracked_file_backups
                .get(tracking_path)
                .map(|backup| backup.backup_file_name.clone())
                .or_else(|| self.first_version(tracking_path));
            let current = fs::read_to_string(&path).ok();
            let previous = match backup_name {
                Some(Some(name)) => Some(
                    fs::read_to_string(self.backup_path(&name))
                        .with_context(|| format!("could not read backup {name}"))?,
                ),
                Some(None) | None => None,
            };
            if current == previous {
                continue;
            }
            report.files_changed.push(path);
            let (insertions, deletions) = line_delta(
                current.as_deref().unwrap_or(""),
                previous.as_deref().unwrap_or(""),
            );
            report.insertions += insertions;
            report.deletions += deletions;
        }
        Ok(Some(report))
    }

    /// Copy all backups referenced by this history to another session. Hard
    /// links are preferred and a regular copy is used when the filesystems do
    /// not support them.
    pub fn copy_to_session(&self, target: &mut FileHistory) -> Result<()> {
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
        target.save_manifest_state(&snapshots, &self.tracked_files, self.snapshot_sequence)?;
        target.snapshots = snapshots;
        target.tracked_files.clone_from(&self.tracked_files);
        target.snapshot_sequence = self.snapshot_sequence;
        Ok(())
    }

    fn create_backup(&self, path: &Path, version: u32) -> Result<FileHistoryBackup> {
        match fs::metadata(path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(FileHistoryBackup {
                    backup_file_name: None,
                    version,
                    backup_time: now_millis(),
                });
            }
            Err(error) => {
                return Err(error).with_context(|| format!("could not stat {}", path.display()));
            }
        }
        let (backup_file_name, _) = install_backup(
            path,
            &self.backup_dir(),
            &backup_file_name(path, version),
            false,
        )
        .with_context(|| format!("could not back up {}", path.display()))?;
        Ok(FileHistoryBackup {
            backup_file_name: Some(backup_file_name),
            version,
            backup_time: now_millis(),
        })
    }

    fn origin_changed(&self, path: &Path, backup_name: &str) -> bool {
        // Legacy `checkOriginFileChanged` (`src/utils/fileHistory.ts:600-634`):
        // a stat error other than ENOENT is "changed"; one side missing is
        // "changed", both missing is "not changed"; mode or size differences
        // short-circuit; a strictly older mtime is "not changed" without
        // reading bytes. Read failures are "changed", like the legacy catch.
        let original = match fs::metadata(path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return true,
        };
        let backup_path = self.backup_path(backup_name);
        let backup = match fs::metadata(&backup_path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return true,
        };
        let (original, backup) = match (original.as_ref(), backup.as_ref()) {
            (Some(original), Some(backup)) => (original, backup),
            (None, None) => return false,
            _ => return true,
        };
        if original.len() != backup.len() || permissions_bits(original) != permissions_bits(backup)
        {
            return true;
        }
        if original.modified().ok() < backup.modified().ok() {
            return false;
        }
        fs::read(path).ok() != fs::read(&backup_path).ok()
    }

    fn first_version(&self, tracking_path: &str) -> Option<Option<String>> {
        self.snapshots
            .iter()
            .find_map(|snapshot| snapshot.tracked_file_backups.get(tracking_path))
            .filter(|backup| backup.version == 1)
            .map(|backup| backup.backup_file_name.clone())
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

    fn save_manifest_state(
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
        let bytes = serde_json::to_vec_pretty(&manifest)?;
        let manifest_path = self.manifest_path();
        let parent = manifest_path.parent().with_context(|| {
            format!(
                "file history manifest {} has no parent directory",
                manifest_path.display()
            )
        })?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        {
            temporary.write_all(&bytes)?;
        }
        if let Ok(metadata) = fs::metadata(&manifest_path) {
            temporary
                .as_file()
                .set_permissions(metadata.permissions())?;
        }
        temporary.as_file().sync_all().ok();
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

    /// Delete the backup files of snapshots just evicted from the manifest.
    ///
    /// Eviction only drains the oldest snapshots from memory; without this the
    /// backup directory grows without bound. `evicted` is exactly the set of
    /// file names owned by the drain, and a name is removed only when no
    /// retained snapshot still references it. The referenced set is computed
    /// from [`Self::snapshots`] *after* the drain and after
    /// [`Self::save_manifest_state`] has committed, so:
    ///
    /// * a file still named by any retained snapshot — including the snapshot
    ///   a rewind is about to restore — is never removed;
    /// * files outside the evicted set (including `manifest.json`) are never
    ///   touched;
    /// * a removal failure cannot leave the manifest pointing at a missing
    ///   file, because that file was not referenced by the manifest to begin
    ///   with.
    ///
    /// A failed removal is logged and leaves an orphan file on disk; it must
    /// not turn a successful snapshot into an error or touch the manifest.
    fn prune_unreferenced_backups(&self, evicted: &[String]) {
        let referenced: BTreeSet<&str> = self
            .snapshots
            .iter()
            .flat_map(|snapshot| snapshot.tracked_file_backups.values())
            .filter_map(|backup| backup.backup_file_name.as_deref())
            .collect();
        let mut seen = BTreeSet::new();
        for name in evicted {
            if name.as_str() == MANIFEST_FILE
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

/// Whether a backup preserves the source bytes and permissions.
fn backup_matches(source: &Path, destination: &Path) -> bool {
    let Ok(source_metadata) = fs::metadata(source) else {
        return false;
    };
    let Ok(destination_metadata) = fs::metadata(destination) else {
        return false;
    };
    if !source_metadata.is_file()
        || !destination_metadata.is_file()
        || source_metadata.len() != destination_metadata.len()
        || permissions_bits(&source_metadata) != permissions_bits(&destination_metadata)
    {
        return false;
    }
    match (fs::read(source), fs::read(destination)) {
        (Ok(source), Ok(destination)) => source == destination,
        _ => false,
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
            let metadata = fs::metadata(source)?;
            let mut hasher = Sha256::new();
            hasher.update(preferred_name.as_bytes());
            hasher.update(permissions_bits(&metadata).to_le_bytes());
            hasher.update(fs::read(source)?);
            name = format!("import-{:x}", hasher.finalize());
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
    copy_backup_file(source, &destination)?;
    Ok((name, BackupTransfer::Copied))
}

/// Copy one immutable checkpoint backup and commit it atomically.
///
/// Writing through a sibling temp and fsyncing before `persist` keeps a
/// checkpoint directory from ever naming a partially copied backup. The
/// manifest is committed only after this returns, so a power loss cannot leave
/// a durable snapshot pointing at bytes that never reached the disk.
fn copy_backup_file(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::metadata(source)
        .with_context(|| format!("could not stat file-history backup {}", source.display()))?;
    let parent = destination.parent().with_context(|| {
        format!(
            "file-history backup destination {} has no parent directory",
            destination.display()
        )
    })?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).with_context(|| {
        format!(
            "could not create a temporary backup beside {}",
            destination.display()
        )
    })?;
    {
        let mut source_file = fs::File::open(source)
            .with_context(|| format!("could not open file-history backup {}", source.display()))?;
        std::io::copy(&mut source_file, &mut temporary).with_context(|| {
            format!(
                "could not copy file-history backup {} to a temporary file",
                source.display()
            )
        })?;
    }
    temporary
        .as_file()
        .set_permissions(metadata.permissions())
        .with_context(|| {
            format!(
                "could not carry the permissions of {} onto its backup",
                source.display()
            )
        })?;
    temporary.as_file().sync_all().with_context(|| {
        format!(
            "could not flush file-history backup destination {}",
            destination.display()
        )
    })?;
    if let Err(error) = temporary.persist_noclobber(destination) {
        if !backup_matches(error.file.path(), destination) {
            return Err(error.error).with_context(|| {
                format!(
                    "could not commit file-history backup {}",
                    destination.display()
                )
            });
        }
    }
    Ok(())
}

/// Replace one restored worktree file only after its backup bytes and
/// permissions have reached a sibling temporary file. A failed commit leaves
/// the current file untouched.
fn restore_file_atomically(
    backup_path: &Path,
    destination: &Path,
    backup_metadata: &fs::Metadata,
) -> Result<()> {
    let parent = destination.parent().with_context(|| {
        format!(
            "file-history destination {} has no parent directory",
            destination.display()
        )
    })?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).with_context(|| {
        format!(
            "could not create a temporary file beside {}",
            destination.display()
        )
    })?;
    {
        let mut source = fs::File::open(backup_path).with_context(|| {
            format!(
                "could not open file-history backup {}",
                backup_path.display()
            )
        })?;
        std::io::copy(&mut source, &mut temporary).with_context(|| {
            format!(
                "could not copy {} into a temporary restore file",
                backup_path.display()
            )
        })?;
    }
    temporary
        .as_file()
        .set_permissions(backup_metadata.permissions())?;
    temporary.as_file().sync_all().ok();
    temporary
        .persist(destination)
        .map_err(|error| error.error)
        .with_context(|| {
            format!(
                "could not restore {} from {}",
                destination.display(),
                backup_path.display()
            )
        })?;
    Ok(())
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
                let Ok(metadata) = fs::metadata(&resolved) else {
                    continue;
                };
                if !metadata.is_file() || metadata.len() > MAX_SCRIPT_BYTES {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&resolved) else {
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
    u32::from(metadata.permissions().readonly())
}

/// Count changed lines without pulling a diff dependency into the CLI. This
/// mirrors the legacy `diffLines` counters for ordinary line-oriented files.
fn line_delta(current: &str, previous: &str) -> (usize, usize) {
    let current_lines: Vec<&str> = current.lines().collect();
    let previous_lines: Vec<&str> = previous.lines().collect();
    let mut prefix = 0;
    while prefix < current_lines.len()
        && prefix < previous_lines.len()
        && current_lines[prefix] == previous_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < current_lines.len().saturating_sub(prefix)
        && suffix < previous_lines.len().saturating_sub(prefix)
        && current_lines[current_lines.len() - 1 - suffix]
            == previous_lines[previous_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    (
        current_lines.len().saturating_sub(prefix + suffix),
        previous_lines.len().saturating_sub(prefix + suffix),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{
        FileHistory, FileHistoryBackup, FileHistorySnapshot, LegacyFileHistoryLog, copy_backup_file,
    };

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
}
