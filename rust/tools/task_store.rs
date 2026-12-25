//! The file-backed task list behind `TaskCreate`, `TaskGet`, `TaskList` and
//! `TaskUpdate`.
//!
//! Ported from `src/utils/tasks.ts`. Every layout detail here is that file's
//! layout, because the task list is on-disk state shared between processes:
//!
//! * directory: `<config home>/tasks/<sanitizePathComponent(taskListId)>/`
//! * one JSON file per task, named `<sanitizePathComponent(id)>.json`, written
//!   with `JSON.stringify(task, null, 2)`
//! * `.highwatermark` holds the highest id ever assigned, so a deleted or reset
//!   task's number is never reused
//! * `.lock` is the list-level lock taken while allocating an id or resetting —
//!   a *file* here, where legacy's `proper-lockfile` puts a *directory* at the
//!   same path. The two cannot share a directory; see the [`FileLock`] note for
//!   the citations, the measured failure modes, and why it is latent today
//!
//! The store is keyed by `getTaskListId()`: `CLAUDE_CODE_TASK_LIST_ID` >
//! teammate team name > `CLAUDE_CODE_TEAM_NAME` > the leader team name
//! `TeamCreate` records > the session id. [`TaskContext::resolve_task_list_id`]
//! in `team.rs` reproduces that priority.
//!
//! `TaskStop` and `TaskOutput` are *not* in this module: legacy resolves those
//! through `AppState.tasks` (in-memory process/agent state), and the Rust
//! equivalent is the [`super::background_tasks`] registry plus
//! [`super::agents::AgentRegistry`].
use super::ordered_json::{Object, from_value, string_array as ordered_string_array};
use super::todo::VERIFICATION_AGENT_TYPE;
use super::workspace::Workspace;
use crate::fs_atomic::{WriteOptions, write_atomic};
use crate::hooks::{
    HookBaseInput, HookContext, HookEvent, HookRunResult, TOOL_HOOK_EXECUTION_TIMEOUT,
    task_completed_hook_message, task_created_hook_message,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// `TASK_CREATE_TOOL_NAME` in `src/tools/TaskCreateTool/constants.ts`.
pub const TASK_CREATE_TOOL_NAME: &str = "TaskCreate";
/// `TASK_GET_TOOL_NAME`.
pub const TASK_GET_TOOL_NAME: &str = "TaskGet";
/// `TASK_LIST_TOOL_NAME`.
pub const TASK_LIST_TOOL_NAME: &str = "TaskList";
/// `TASK_UPDATE_TOOL_NAME`.
pub const TASK_UPDATE_TOOL_NAME: &str = "TaskUpdate";

/// The legacy status enum (`TASK_STATUSES`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TASK_STATUSES: [&str; 3] = ["pending", "in_progress", "completed"];
/// `DEFAULT_TASKS_MODE_TASK_LIST_ID`.
pub const DEFAULT_TASKS_MODE_TASK_LIST_ID: &str = "tasklist";

const HIGH_WATER_MARK_FILE: &str = ".highwatermark";
const LOCK_FILE: &str = ".lock";
const MAX_TASK_DOCUMENT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_HIGH_WATER_MARK_BYTES: u64 = 64 * 1024;

pub(crate) fn read_bounded_task_file(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "task document is not a regular file",
        ));
    }
    read_bounded_task_reader(file, metadata.len(), max_bytes)
}

fn read_bounded_task_reader(
    reader: impl Read,
    initial_len: u64,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    if initial_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "task document exceeds size limit",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(initial_len).unwrap_or(0));
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "task document exceeds size limit",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod task_document_bounds_tests {
    use super::read_bounded_task_reader;
    use std::io::{self, Read};

    struct CountingReader {
        bytes: Vec<u8>,
        pos: usize,
    }
    impl Read for CountingReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let end = (self.pos + out.len()).min(self.bytes.len());
            let n = end - self.pos;
            out[..n].copy_from_slice(&self.bytes[self.pos..end]);
            self.pos = end;
            Ok(n)
        }
    }

    #[test]
    fn task_reader_accepts_exact_limit_and_rejects_one_over() {
        assert_eq!(
            read_bounded_task_reader(std::io::Cursor::new(b"1234"), 4, 4).unwrap(),
            b"1234"
        );
        assert!(read_bounded_task_reader(std::io::Cursor::new(b"12345"), 5, 4).is_err());
    }

    #[test]
    fn task_reader_growth_consumes_only_cap_plus_one() {
        let mut reader = CountingReader {
            bytes: vec![b'x'; 9],
            pos: 0,
        };
        assert!(read_bounded_task_reader(&mut reader, 1, 4).is_err());
        assert_eq!(reader.pos, 5);
    }
}
/// How long to wait for another process to release a task-list lock.
///
/// Legacy's `proper-lockfile` config is 30 retries at 5-100 ms backoff, and its
/// own comment (`src/utils/tasks.ts:99-101`) says why the number is what it is:
/// "Budget sized for ~10+ concurrent swarm agents: each critical section does
/// readdir + N×readFile + writeFile (~50-100ms on slow disks), so the last
/// caller in a 10-way race needs ~900ms. retries=30 gives ~2.6s total wait."
///
/// This was 3_000, which matches that arithmetic on an idle machine and fails
/// under real contention. Measured: `concurrent_creces_allocate_distinct_ids_
/// under_a_barrier` — six threads, one barrier, twenty rounds — failed in the
/// full-suite gate with `could not lock task store: ...\.lock`, while passing
/// alone and three times consecutively. The failure is the DEADLINE, not the
/// uniqueness invariant the test exists for (its own panic message names the
/// lock path, and the id assertion never fired).
///
/// 10 s keeps legacy's backoff shape and multiplies the headroom by ~3.3, which
/// covers the case the legacy comment did not: the suite runs six such tests
/// alongside 4,600 others on a loaded box, not ten cooperative agents. The bound
/// still terminates — a real deadlock fails in 10 s rather than hanging.
const LOCK_BUDGET: Duration = Duration::from_millis(10_000);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskStatus {
    /// `createTask` always starts here (`status: 'pending'`).
    #[default]
    Pending,
    InProgress,
    Completed,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        }
    }

    /// `TaskStatusSchema()` accepts exactly these three values.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }
}

/// `sanitizePathComponent`: only alphanumerics, `-` and `_` survive, everything
/// else becomes `-`. Shared with the team inbox paths, which use the same
/// sanitizer.
pub fn sanitize_path_component(input: &str) -> String {
    input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// `sanitizeName` in `src/utils/swarm/teamHelpers.ts`: every non-alphanumeric
/// becomes `-`, then lowercase. `TeamCreate` uses this for the task list id it
/// hands to `resetTaskList`/`ensureTasksDir`.
pub fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .to_lowercase()
}

/// Milliseconds since the epoch, i.e. `Date.now()`.
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// `new Date().toISOString()` — UTC with millisecond precision and a `Z` suffix.
pub fn iso_timestamp() -> String {
    use chrono::TimeZone;
    chrono::Utc
        .timestamp_millis_opt(now_millis() as i64)
        .single()
        .map(|moment| moment.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| String::from("1970-01-01T00:00:00.000Z"))
}

/// The on-disk record (`TaskSchema`), excluding `id`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskData {
    pub subject: String,
    pub description: String,
    pub active_form: Option<String>,
    pub owner: Option<String>,
    pub status: TaskStatus,
    pub blocks: Vec<String>,
    pub blocked_by: Vec<String>,
    pub metadata: Option<Map<String, Value>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingTaskAssignment {
    pub delivery_id: String,
    pub owner: String,
    pub from: String,
    pub text: String,
    pub timestamp: String,
    pub color: Option<String>,
}

impl PendingTaskAssignment {
    fn mailbox_message(&self) -> super::team::MailboxMessage {
        super::team::MailboxMessage {
            from: self.from.clone(),
            text: self.text.clone(),
            timestamp: self.timestamp.clone(),
            color: self.color.clone(),
            summary: None,
        }
    }
}

fn read_pending_assignments(path: &Path) -> Result<Vec<PendingTaskAssignment>> {
    let bytes = match read_bounded_task_file(path, MAX_TASK_DOCUMENT_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("could not read task assignment outbox"),
    };
    serde_json::from_slice(&bytes).context("task assignment outbox is invalid")
}

fn write_pending_assignments(path: &Path, pending: &[PendingTaskAssignment]) -> Result<()> {
    if pending.is_empty() {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("could not clear task assignment outbox"),
        }
    }
    let bytes = serde_json::to_vec(pending)?;
    if bytes.len() as u64 > MAX_TASK_DOCUMENT_BYTES {
        bail!("task assignment outbox exceeds the {MAX_TASK_DOCUMENT_BYTES}-byte size limit");
    }
    write_atomic(path, &bytes, &WriteOptions::default())
        .context("could not persist task assignment outbox")
}

/// `updateTask(taskListId, taskId, updates)`'s patch object. Each field is
/// `Option`, and `None` means "do not touch" — so a value that must be removed
/// (legacy passes `owner: undefined`, which `...existing` treats as a present
/// key with an `undefined` value) is removed by writing `Value::Null` into
/// [`TaskPatch::metadata`] or by calling [`TaskStore::update`]-style helpers
/// that already know what the final shape is.
#[derive(Clone, Debug, Default)]
pub struct TaskPatch {
    pub subject: Option<String>,
    pub description: Option<String>,
    pub active_form: Option<String>,
    pub owner: Option<String>,
    /// Legacy's `owner: undefined` — `{ ...existing, owner: undefined }`
    /// removes the key, which no `Option<String>` alone can express. Set by
    /// `unassignTeammateTasks` (`src/utils/tasks.ts:845`).
    pub clear_owner: bool,
    pub status: Option<TaskStatus>,
    pub blocks: Option<Vec<String>>,
    pub blocked_by: Option<Vec<String>>,
    pub metadata: Option<Map<String, Value>>,
}

impl TaskPatch {
    /// `apply` — `{ ...existing, ...updates }`.
    pub fn apply(&self, existing: &TaskData) -> TaskData {
        let mut next = existing.clone();
        if let Some(subject) = &self.subject {
            next.subject = subject.clone();
        }
        if let Some(description) = &self.description {
            next.description = description.clone();
        }
        if let Some(active_form) = &self.active_form {
            next.active_form = Some(active_form.clone());
        }
        if self.clear_owner {
            next.owner = None;
        } else if let Some(owner) = &self.owner {
            next.owner = Some(owner.clone());
        }
        if let Some(status) = self.status {
            next.status = status;
        }
        if let Some(blocks) = &self.blocks {
            next.blocks = blocks.clone();
        }
        if let Some(blocked_by) = &self.blocked_by {
            next.blocked_by = blocked_by.clone();
        }
        if let Some(metadata) = &self.metadata {
            next.metadata = Some(metadata.clone());
        }
        next
    }

    fn is_empty(&self) -> bool {
        !(self.subject.is_some()
            || self.description.is_some()
            || self.active_form.is_some()
            || self.owner.is_some()
            || self.clear_owner
            || self.status.is_some()
            || self.blocks.is_some()
            || self.blocked_by.is_some()
            || self.metadata.is_some())
    }
}

/// The result returned from the locked TaskUpdate decision. Mailbox I/O occurs
/// after the sidecar is released and only for an actual committed owner change.
struct CommittedToolUpdate {
    before: TaskData,
    patch: TaskPatch,
    fields: Vec<&'static str>,
}

enum ToolUpdateDecision {
    Blocked(String),
    NeedsCompletionHook(TaskData),
    Committed(CommittedToolUpdate),
}

/// A file-lock guard. Legacy uses `proper-lockfile`, which creates
/// `<target>.lock/` as a directory; this creates a sibling lock *file* and
/// spins with the same bounded budget.
///
/// See [`super::super::session::handle_existing_lock`] for what happens when
/// the file is already there: a lock whose holder is provably gone is reclaimed
/// instead of failing every later call until a human deletes the file, and a
/// lock a live process still owns is honoured for the whole budget.
/// The retained Windows handle denies writes and pathname replacement, even
/// before the holder payload is written. Closing that object deletes only its
/// own lock; no guard cleanup resolves the pathname again.
///
/// # Cross-implementation hazard (documented, not fixed)
///
/// The legacy side of this lock is a **directory**
/// (`node_modules/proper-lockfile/lib/lockfile.js:12` names it `${file}.lock`,
/// `:26-29` creates it with `mkdir`), and the legacy target is the same
/// `<tasks dir>/.lock` this port writes a *file* to
/// (`src/utils/tasks.ts:505`, `:511-523`). The two cannot coexist on one path.
/// Measured on this host, the Rust side then sees `AlreadyExists` on create
/// (os error 80 `ERROR_FILE_EXISTS` — so the retry arm *is* entered, which is
/// the part worth stating precisely), `PermissionDenied` on reading it, and
/// `PermissionDenied` on `remove_file` of it; this port therefore refuses with
/// a message naming the legacy lock rather than destroying a directory a legacy
/// process may be holding. Legacy sees `EEXIST` on `mkdir` and treats the lock
/// as held. Neither implementation can corrupt the other, but neither can
/// proceed either, so a shared directory is a deadlock, not a race.
///
/// A directory populated by another implementation can still contain its lock
/// format, including under the shared default `~/.codeness` spelling or an
/// explicit `CLAUDE_CONFIG_DIR` override. Refuse incompatible lock directories
/// rather than deleting a lock another process may be holding.
struct FileLock {
    // File's own Drop is the cleanup. DELETE_ON_CLOSE also applies when writing
    // the payload fails, without a close-then-unlink successor deletion window.
    _file: fs::File,
}

fn create_task_lock_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const DELETE: u32 = 0x0001_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path)
}

fn reserve_task_for_reset(path: &Path) -> Result<(FileLock, fs::File)> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const DELETE: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    let lock = FileLock::acquire(path.with_extension("json.lock"))?;
    let file = OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.permissions().readonly()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        bail!("expected a writable regular task file");
    }
    Ok((lock, file))
}

// The destination must not be replaced, including on rollback. With flags = 0
// MoveFileExW neither replaces a destination nor falls back to copying volumes.
fn move_task_noclobber(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }

    let encode = |path: &Path| -> std::io::Result<Vec<u16>> {
        let path = crate::fs_atomic::persist_destination(path)?;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "NUL in task path",
            ));
        }
        wide.push(0);
        Ok(wide)
    };
    let from = encode(from)?;
    let to = encode(to)?;
    // SAFETY: both buffers are NUL-terminated UTF-16 and live for the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn task_lock_contention_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|cause| matches!(cause.raw_os_error(), Some(32 | 303)))
}

impl FileLock {
    fn acquire(path: PathBuf) -> Result<Self> {
        Self::acquire_within(path, LOCK_BUDGET)
    }

    /// `FileLock::acquire` with the wait bound as a parameter.
    ///
    /// Exists so the three tests that assert ON the budget (a live holder is
    /// waited out, a stale one is reclaimed after it) can use a short bound
    /// instead of sleeping the production value. Before this, widening
    /// `LOCK_BUDGET` to survive contention made each of those tests take the
    /// full budget, turning a 5.7 s module into 10 s for no extra coverage.
    fn acquire_within(path: PathBuf, budget: Duration) -> Result<Self> {
        let deadline = Instant::now() + budget;
        let payload = crate::session::FileLockPayload::current();
        let bytes = payload.encode();
        // A reclaim is progress and is not gated on elapsed time, so a holder
        // that dies after the budget has run down is still reclaimed; the count
        // only bounds a pathological create race. See `SessionFileLock::acquire`.
        let mut reclaims = 0;
        loop {
            let held_error = match create_task_lock_file(&path) {
                Ok(file) => {
                    let recorded = (|| writeln_sync(&file, &bytes))();
                    if let Err(error) = recorded {
                        // `file` remains open through this error path. Its close
                        // deletes its own object, never a successor at `path`.
                        return Err(error).with_context(|| {
                            format!("could not record the lock holder in {}", path.display())
                        });
                    }
                    return Ok(Self { _file: file });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    match crate::session::handle_existing_lock(&path) {
                        Ok(crate::session::LockContention::Reclaimed) => {
                            reclaims += 1;
                            if reclaims > crate::session::MAX_LOCK_RECLAIM_ATTEMPTS {
                                bail!(
                                    "task store lock kept being replaced faster than it could be taken: {}",
                                    path.display()
                                );
                            }
                            thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        Ok(crate::session::LockContention::Held) => None,
                        // A stale-looking empty payload can still have a live
                        // creator's retained handle. The OS refused its removal.
                        Err(error) if task_lock_contention_error(&error) => Some(error),
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => {
                    if let Some(legacy) = crate::session::legacy_directory_lock_error(&path) {
                        return Err(legacy);
                    }
                    let error = anyhow::Error::from(error);
                    if task_lock_contention_error(&error) {
                        Some(error)
                    } else {
                        // In particular, raw 5 is ambiguous (permissions or a
                        // reader retaining a pending deletion). Preserve it and
                        // fail closed instead of treating every denial as Held.
                        return Err(error)
                            .with_context(|| format!("could not lock {}", path.display()));
                    }
                }
            };

            let now = Instant::now();
            if now >= deadline {
                if let Some(error) = held_error {
                    return Err(error)
                        .with_context(|| format!("could not lock task store: {}", path.display()));
                }
                bail!("could not lock task store: {}", path.display());
            }
            // `proper-lockfile` retries at 5-100 ms with factor 2.
            let remaining = deadline.saturating_duration_since(now);
            thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }
}

fn writeln_sync(file: &fs::File, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = file;
    file.write_all(text.as_bytes())?;
    // The lock is visible the instant `create_new` succeeds, but its payload is
    // only readable after this write reaches the OS. The shared stale policy
    // gives an unidentified payload a 10 s grace; even beyond that grace the
    // retained handle prevents a contender from removing this live object.
    // Flush exposes the payload promptly; it is not the ownership barrier.
    file.flush()
}

/// The task list for one `<config home>` and one task list id.
#[derive(Clone, Debug)]
pub struct TaskStore {
    home: PathBuf,
    list_id: String,
}

enum DependencyChange {
    Missing,
    Unchanged,
    Changed,
}

struct PreparedTaskWrite {
    path: PathBuf,
    document: String,
}

impl PreparedTaskWrite {
    fn commit(self) -> Result<()> {
        write_atomic(
            &self.path,
            self.document.as_bytes(),
            &WriteOptions::default(),
        )
    }
}

impl TaskStore {
    pub fn new(home: impl Into<PathBuf>, list_id: impl Into<String>) -> Self {
        Self {
            home: home.into(),
            list_id: list_id.into(),
        }
    }

    pub fn list_id(&self) -> &str {
        &self.list_id
    }

    pub fn set_list_id(&mut self, list_id: impl Into<String>) {
        self.list_id = list_id.into();
    }

    /// The config home the task list lives under. Shared with the team store,
    /// whose mailboxes sit in the sibling `teams/` tree — legacy's
    /// `TaskUpdateTool` writes the assignment message through the same
    /// `getTeamsDir()` root it reads the task list from.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// `getTasksDir`.
    pub fn tasks_dir(&self) -> PathBuf {
        self.home
            .join("tasks")
            .join(sanitize_path_component(&self.list_id))
    }

    /// `getTaskPath`.
    pub fn task_path(&self, task_id: &str) -> PathBuf {
        self.tasks_dir()
            .join(format!("{}.json", sanitize_path_component(task_id)))
    }

    fn high_water_mark_path(&self) -> PathBuf {
        self.tasks_dir().join(HIGH_WATER_MARK_FILE)
    }

    fn list_lock_path(&self) -> PathBuf {
        self.tasks_dir().join(LOCK_FILE)
    }

    /// `ensureTasksDir` — mkdir -p, tolerating an existing directory.
    pub fn ensure_dir(&self) -> Result<()> {
        let dir = self.tasks_dir();
        fs::create_dir_all(&dir)
            .with_context(|| format!("could not create task directory {}", dir.display()))
    }

    fn read_high_water_mark(&self) -> Result<u64> {
        let path = self.high_water_mark_path();
        let content =
            match read_bounded_task_file(&path, MAX_HIGH_WATER_MARK_BYTES).and_then(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
            }) {
                Ok(content) => content,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("could not read {}", path.display()));
                }
            };
        content
            .trim()
            .parse::<u64>()
            .with_context(|| format!("invalid task high water mark in {}", path.display()))
    }

    fn write_high_water_mark(&self, value: u64) -> Result<()> {
        self.ensure_dir()?;
        write_atomic(
            &self.high_water_mark_path(),
            value.to_string().as_bytes(),
            &WriteOptions::default(),
        )
    }

    /// `findHighestTaskIdFromFiles` — the largest numeric task file name.
    fn highest_task_id_from_files(&self) -> Result<u64> {
        let entries = fs::read_dir(self.tasks_dir()).context("could not read task directory")?;
        let mut highest = 0u64;
        for entry in entries {
            let path = entry.context("could not read task directory entry")?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Ok(id) = stem.parse::<u64>() {
                highest = highest.max(id);
            }
        }
        Ok(highest)
    }

    /// `findHighestTaskId` — files and the high water mark.
    fn highest_task_id(&self) -> Result<u64> {
        Ok(self
            .highest_task_id_from_files()?
            .max(self.read_high_water_mark()?))
    }

    /// `createTask` — allocate the next numeric id under the list lock and write
    /// the file. The id is a decimal string, matching legacy.
    pub fn create(&self, data: &TaskData) -> Result<String> {
        self.ensure_dir()?;
        let _lock = FileLock::acquire(self.list_lock_path())?;
        let id = self
            .highest_task_id()?
            .checked_add(1)
            .context("task id space exhausted at u64::MAX; reset the task list")?
            .to_string();
        self.write_task(&id, data)?;
        Ok(id)
    }

    fn write_task(&self, id: &str, data: &TaskData) -> Result<()> {
        self.prepare_task_write(id, data)?.commit()
    }

    fn prepare_task_write(&self, id: &str, data: &TaskData) -> Result<PreparedTaskWrite> {
        // Key order is `createTask`'s `{ id, ...taskData }` literal, and an
        // update keeps that order because `{ ...existing, ...updates }` only
        // rewrites values for keys that already exist. `metadata`'s own keys are
        // in sorted order: the input object was already parsed into
        // `serde_json::Map`, which drops the wire order.
        let object = Object::new()
            .set("id", id.to_owned())
            .set("subject", data.subject.clone())
            .set("description", data.description.clone())
            .set_some("activeForm", data.active_form.clone())
            .set_some("owner", data.owner.clone())
            .set("status", data.status.as_str().to_owned())
            .set("blocks", ordered_string_array(&data.blocks))
            .set("blockedBy", ordered_string_array(&data.blocked_by));
        let object = match &data.metadata {
            Some(metadata) => object.set("metadata", from_value(&Value::Object(metadata.clone()))),
            None => object,
        };
        let pending_path = self.task_outbox_path(id);
        let pending = read_pending_assignments(&pending_path)?;
        let object = if pending.is_empty() {
            object
        } else {
            object.set(
                "_pendingAssignments",
                crate::tools::json_ordered::Json::Array(
                    pending
                        .iter()
                        .map(|assignment| {
                            Object::new()
                                .set("deliveryId", assignment.delivery_id.clone())
                                .set("owner", assignment.owner.clone())
                                .set("from", assignment.from.clone())
                                .set("text", assignment.text.clone())
                                .set("timestamp", assignment.timestamp.clone())
                                .set_some("color", assignment.color.clone())
                                .finish()
                        })
                        .collect(),
                ),
            )
        };
        // Check the final bytes, including JSON escaping and indentation, before
        // replacing a readable task with a document that get() would skip.
        let document = object.to_pretty_string();
        if document.len() as u64 > MAX_TASK_DOCUMENT_BYTES {
            bail!("task #{id} exceeds the {MAX_TASK_DOCUMENT_BYTES}-byte size limit");
        }
        Ok(PreparedTaskWrite {
            path: self.task_path(id),
            document,
        })
    }

    fn task_outbox_path(&self, id: &str) -> PathBuf {
        self.tasks_dir()
            .join(format!("{}.assignments.json", sanitize_path_component(id)))
    }

    /// `getTask` — `None` for a missing file or a file that fails the schema
    /// (legacy logs and returns null in both cases).
    pub fn get(&self, task_id: &str) -> Option<(String, TaskData)> {
        let path = self.task_path(task_id);
        let bytes = read_bounded_task_file(&path, MAX_TASK_DOCUMENT_BYTES).ok()?;
        let content = String::from_utf8(bytes).ok()?;
        let value: Value = serde_json::from_str(&content).ok()?;
        let object = value.as_object()?;
        let string_field = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_owned);
        let id = string_field("id")?;
        let subject = string_field("subject")?;
        let description = string_field("description")?;
        let status = TaskStatus::parse(string_field("status")?.as_str())?;
        let string_array = |key: &str| -> Option<Vec<String>> {
            object.get(key).and_then(Value::as_array).map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
        };
        let data = TaskData {
            subject,
            description,
            active_form: string_field("activeForm"),
            owner: string_field("owner"),
            status,
            blocks: string_array("blocks")?,
            blocked_by: string_array("blockedBy")?,
            metadata: object.get("metadata").and_then(Value::as_object).cloned(),
        };
        Some((id, data))
    }

    /// `updateTask` — per-task read-modify-write; false when absent.
    pub fn update(&self, task_id: &str, patch: &TaskPatch) -> Result<bool> {
        Ok(self
            .mutate_task(task_id, |existing| Ok((Some(patch.apply(existing)), ())))?
            .is_some())
    }

    /// Local state transformation under the sidecar. The closure must never
    /// run hooks, acquire the list lock, or perform external notification I/O.
    /// None as the replacement returns a decision without writing the record.
    fn mutate_task<R>(
        &self,
        task_id: &str,
        mutation: impl FnOnce(&TaskData) -> Result<(Option<TaskData>, R)>,
    ) -> Result<Option<R>> {
        if self.get(task_id).is_none() {
            return Ok(None);
        }
        let _lock = FileLock::acquire(self.task_path(task_id).with_extension("json.lock"))?;
        let Some((_, existing)) = self.get(task_id) else {
            return Ok(None);
        };

        let (next, result) = mutation(&existing)?;
        if let Some(next) = next {
            self.write_task(task_id, &next)?;
        }
        Ok(Some(result))
    }

    fn commit_tool_update(
        &self,
        task_id: &str,
        mutation: impl FnOnce(&TaskData) -> Result<(Option<TaskData>, ToolUpdateDecision)>,
        context: &TaskToolsContext,
    ) -> Result<Option<ToolUpdateDecision>> {
        if self.get(task_id).is_none() {
            return Ok(None);
        }
        let _lock = FileLock::acquire(self.task_path(task_id).with_extension("json.lock"))?;
        let Some((_, existing)) = self.get(task_id) else {
            return Ok(None);
        };
        let (next, decision) = mutation(&existing)?;
        let ToolUpdateDecision::Committed(committed) = &decision else {
            return Ok(Some(decision));
        };
        if let Some(mut next) = next {
            if committed.patch.owner.is_some() && task_swarms_enabled(context) {
                if let Some(owner) = committed
                    .patch
                    .owner
                    .as_deref()
                    .filter(|owner| !owner.is_empty())
                {
                    let assignment =
                        make_pending_assignment(&committed.before, task_id, owner, context)?;
                    let outbox_path = self.task_outbox_path(task_id);
                    let mut pending = read_pending_assignments(&outbox_path)?;
                    pending.push(assignment);
                    write_pending_assignments(&outbox_path, &pending)?;
                }
            }
            self.write_task(task_id, &next)?;
        }
        Ok(Some(decision))
    }

    /// Retire the id and remove the task under list -> task locks. Keep the
    /// list lock through graph cleanup; acquire only one task lock at a time.
    pub fn delete(&self, task_id: &str) -> Result<bool> {
        self.ensure_dir()?;
        let _list_lock = FileLock::acquire(self.list_lock_path())?;
        let removed = {
            let path = self.task_path(task_id);
            let _task_lock = FileLock::acquire(path.with_extension("json.lock"))?;
            if path.try_exists()? {
                if let Ok(numeric) = task_id.parse::<u64>()
                    && numeric > self.read_high_water_mark()?
                {
                    self.write_high_water_mark(numeric)?;
                }
                fs::remove_file(path).context("could not delete the task file")?;
                true
            } else {
                false
            }
        };
        let mut repaired = false;
        let entries = fs::read_dir(self.tasks_dir()).context("could not read task directory")?;
        for entry in entries {
            let path = entry.context("could not read task directory entry")?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if sanitize_path_component(id) != id {
                continue;
            }
            let _task_lock = FileLock::acquire(path.with_extension("json.lock"))?;
            let (_, mut current) = self.get(id).with_context(|| {
                format!(
                    "could not read {} while removing references to task #{task_id}",
                    path.display()
                )
            })?;
            let counts = (current.blocks.len(), current.blocked_by.len());
            current.blocks.retain(|candidate| candidate != task_id);
            current.blocked_by.retain(|candidate| candidate != task_id);
            if counts != (current.blocks.len(), current.blocked_by.len()) {
                self.write_task(id, &current)?;
                repaired = true;
            }
        }
        // Re-entering deletion is also the repair operation for stale graph
        // references left behind by a prior partial cleanup. Report success if
        // this call removed the node or repaired at least one surviving edge.
        Ok(removed || repaired)
    }

    /// `blockTask` — record `from blocks to` on both sides. `false` when either
    /// task is missing.
    #[allow(dead_code)]
    pub fn block(&self, from: &str, to: &str) -> Result<bool> {
        Ok(!matches!(
            self.block_detailed(from, to)?,
            DependencyChange::Missing
        ))
    }

    fn block_detailed(&self, from: &str, to: &str) -> Result<DependencyChange> {
        if self.get(from).is_none() || self.get(to).is_none() {
            return Ok(DependencyChange::Missing);
        }
        self.ensure_dir()?;
        // Take the list lock before any sidecars, as in reset_then. Ordinary
        // updates take just one sidecar, so retain both in stable path order
        // through preflight and commit to keep the checked snapshots current.
        let _list_lock = FileLock::acquire(self.list_lock_path())?;
        // A self-edge needs one lock and one document containing both changes.
        let mut endpoints = vec![from, to];
        endpoints.dedup_by_key(|id| sanitize_path_component(id).to_ascii_lowercase());
        let self_edge = endpoints.len() == 1;
        let mut sidecars = endpoints
            .iter()
            .map(|id| self.task_path(id).with_extension("json.lock"))
            .collect::<Vec<_>>();
        sidecars.sort_unstable();
        let _locks = sidecars
            .into_iter()
            .map(FileLock::acquire)
            .collect::<Result<Vec<_>>>()?;

        let mut pending = Vec::new();
        for task_id in endpoints {
            let Some((_, mut task)) = self.get(task_id) else {
                return Ok(DependencyChange::Missing);
            };
            let mut changed = false;
            if task_id == from && !task.blocks.iter().any(|id| id == to) {
                task.blocks.push(to.to_owned());
                changed = true;
            }
            if (task_id == to || self_edge) && !task.blocked_by.iter().any(|id| id == from) {
                task.blocked_by.push(from.to_owned());
                changed = true;
            }
            if changed {
                pending.push(self.prepare_task_write(task_id, &task)?);
            }
        }
        if pending.is_empty() {
            return Ok(DependencyChange::Unchanged);
        }
        // Both documents fit. A later I/O error can still require a retry,
        // which prepares only the missing side of an already partial edge.
        for write in pending {
            write.commit()?;
        }
        Ok(DependencyChange::Changed)
    }

    /// `listTasks` — every readable task file, in directory order. Legacy does
    /// not sort, so neither do we.
    pub fn list(&self) -> Vec<(String, TaskData)> {
        let Ok(entries) = fs::read_dir(self.tasks_dir()) else {
            return Vec::new();
        };
        let mut tasks = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            let Some((id, data)) = self.get(&stem) else {
                continue;
            };
            let _ = id;
            tasks.push((stem, data));
        }
        tasks
    }

    /// `resetTaskList` — park the current high water mark and delete every task
    /// file. Dot-prefixed files (the mark and the lock) are preserved.
    #[cfg(test)]
    pub fn reset(&self) -> Result<()> {
        self.reset_then(|| Ok(()))
    }

    /// Hold the list and task locks through a related commit. Keep the old
    /// files recoverable until the caller has successfully published its state.
    pub(super) fn reset_then<T>(&self, commit: impl FnOnce() -> Result<T>) -> Result<T> {
        self.ensure_dir()?;
        let _lock = FileLock::acquire(self.list_lock_path())?;
        let dir = self.tasks_dir();
        let quarantine = dir.join(".team-reset-pending");
        match fs::symlink_metadata(&quarantine) {
            Ok(_) => bail!(
                "previous task reset needs recovery at {}",
                quarantine.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "could not inspect task reset directory {}",
                        quarantine.display()
                    )
                });
            }
        }
        let entries = fs::read_dir(&dir).context("could not read task directory")?;
        let mut pending = Vec::new();
        for entry in entries {
            let entry = entry.context("could not read task directory entry")?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".json") && !name.starts_with('.') {
                let path = entry.path();
                match reserve_task_for_reset(&path) {
                    Ok(reservation) => pending.push((path, reservation)),
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|cause| cause.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        continue;
                    }
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("could not reset task file {name}"));
                    }
                }
            }
        }
        let current_highest = self.highest_task_id_from_files()?;
        if current_highest > self.read_high_water_mark()? {
            self.write_high_water_mark(current_highest)?;
        }
        if pending.is_empty() {
            return commit();
        }

        // Do not use a TempDir here: an interrupted or failed rollback must
        // leave any remaining files available for recovery.
        fs::create_dir(&quarantine).with_context(|| {
            format!(
                "could not create task reset staging directory {}",
                quarantine.display()
            )
        })?;
        let mut moved = Vec::with_capacity(pending.len());
        let result = (|| {
            for (path, _) in &pending {
                let name = path.file_name().context("task path has no file name")?;
                let staged = quarantine.join(name);
                move_task_noclobber(path, &staged)
                    .with_context(|| format!("could not reset task file {}", path.display()))?;
                moved.push((path.clone(), staged));
            }
            commit()
        })();
        let value = match result {
            Ok(value) => value,
            Err(original) => {
                let mut failures = Vec::new();
                for (path, staged) in moved.iter().rev() {
                    if let Err(error) = move_task_noclobber(staged, path) {
                        failures.push(format!("{}: {error}", path.display()));
                    }
                }
                if !failures.is_empty() {
                    return Err(original.context(format!(
                        "could not restore tasks ({}); recovery files retained at {}",
                        failures.join("; "),
                        quarantine.display(),
                    )));
                }
                return match fs::remove_dir(&quarantine) {
                    Ok(()) => Err(original),
                    Err(error) => Err(original.context(format!(
                        "tasks restored, but could not remove {}: {error}",
                        quarantine.display(),
                    ))),
                };
            }
        };
        // The publish succeeded. Cleanup failure must not make the caller
        // report that creating the team failed.
        drop(pending);
        for (_, staged) in moved {
            if let Err(error) = fs::remove_file(&staged)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!(
                    "Task reset committed; could not remove {}: {error}",
                    staged.display()
                );
            }
        }
        if let Err(error) = fs::remove_dir(&quarantine) {
            eprintln!(
                "Task reset committed; could not remove {}: {error}",
                quarantine.display()
            );
        }
        Ok(value)
    }
}

/// `ClaimTaskResult` (`src/utils/tasks.ts:488-499`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ClaimTaskResult {
    pub success: bool,
    /// `'task_not_found' | 'already_claimed' | 'already_resolved' | 'blocked' |
    /// 'agent_busy'` — present exactly when `success` is false.
    pub reason: Option<&'static str>,
    /// The task as the decision saw it (the `task` field legacy attaches to
    /// every failure but `task_not_found`, and the updated task on success).
    pub task: Option<TaskData>,
    /// `busyWithTasks` — set only for the `agent_busy` reason.
    pub busy_with_tasks: Option<Vec<String>>,
    /// `blockedByTasks` — set only for the `blocked` reason.
    pub blocked_by_tasks: Option<Vec<String>>,
}

/// `UnassignTasksResult` (`src/utils/tasks.ts:803-807`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct UnassignTasksResult {
    /// `{ id, subject }` of every task the call cleared, in list order.
    pub unassigned_tasks: Vec<UnassignedTask>,
    /// The teammate-facing message, byte-exact with legacy's template.
    pub notification_message: String,
}

/// The `Array<{ id, subject }>` element of [`UnassignTasksResult`].
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct UnassignedTask {
    pub id: String,
    pub subject: String,
}

/// `reason` of `unassignTeammateTasks` (`src/utils/tasks.ts:816`):
/// `'terminated' | 'shutdown'`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum UnassignReason {
    Terminated,
    Shutdown,
}

impl UnassignReason {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn action_verb(self) -> &'static str {
        match self {
            // tasks.ts:832-833.
            Self::Terminated => "was terminated",
            Self::Shutdown => "has shut down",
        }
    }
}

/// `AgentStatus` (`src/utils/tasks.ts:706-712`). The identity fields are
/// `Option` because legacy builds them from an unvalidated cast
/// (`readTeamMembers`, `tasks.ts:724-753`): a member object missing `agentId`
/// carries `undefined` through, and this port models that instead of
/// inventing a validation legacy does not perform.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AgentStatus {
    pub agent_id: Option<String>,
    pub name: Option<String>,
    pub agent_type: Option<String>,
    /// `'idle'` when the member owns no open task, `'busy'` otherwise.
    pub status: &'static str,
    pub current_tasks: Vec<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TaskStore {
    /// `claimTask` (`src/utils/tasks.ts:541-612` + `:618-692`): try to take
    /// `task_id` for `claimant_agent_id`, under the same two lock regimes
    /// legacy picks between:
    ///
    /// * `check_agent_busy = false` — a per-task sidecar lock
    ///   (`<id>.json.lock`, the same file [`TaskStore::update`] takes), and
    ///   the claim itself goes through the no-lock variant, exactly where
    ///   legacy's comment says "already holding taskPath lock — use unsafe
    ///   variant" (`tasks.ts:596`).
    /// * `check_agent_busy = true` — the list-level `.lock` so the
    ///   is-this-agent-busy check and the claim are atomic against a TOCTOU
    ///   race (`tasks.ts:525-540`); the claim then goes through the normal
    ///   per-task update, which the port already orders inside the list lock.
    ///
    /// Every failure carries legacy's `reason`; a lock error lands in
    /// `task_not_found` because legacy's catch-all does (`tasks.ts:601-606`,
    /// `:681-686` — `logError` then that reason, whatever threw).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn claim_task(
        &self,
        task_id: &str,
        claimant_agent_id: &str,
        check_agent_busy: bool,
    ) -> ClaimTaskResult {
        // Existence before locking — `tasks.ts:549-554` wants a clean
        // task_not_found rather than a lock error.
        if self.get(task_id).is_none() {
            return claim_failed("task_not_found", None, None, None);
        }
        if check_agent_busy {
            return self.claim_task_with_busy_check(task_id, claimant_agent_id);
        }
        // The sidecar name is the one `update` takes, so a claim and a
        // concurrent TaskUpdate serialize against the same file.
        let sidecar = self.task_path(task_id).with_extension("json.lock");
        let _lock = match FileLock::acquire(sidecar) {
            Ok(lock) => lock,
            Err(_) => return claim_failed("task_not_found", None, None, None),
        };
        let Some((_, task)) = self.get(task_id) else {
            return claim_failed("task_not_found", None, None, None);
        };
        if let Some(result) = self.reject_if_unclaimable(&task, claimant_agent_id) {
            return result;
        }
        let blocked_by = self.unresolved_blocked_by(&task);
        if !blocked_by.is_empty() {
            return claim_failed("blocked", Some(task), None, Some(blocked_by));
        }
        // `updateTaskUnsafe` (`tasks.ts:354-368`): no lock, the caller holds it.
        let updated = self.update_task_unsafe(
            task_id,
            &TaskPatch {
                owner: Some(claimant_agent_id.to_owned()),
                ..Default::default()
            },
        );
        match updated {
            Ok(updated) => ClaimTaskResult {
                success: true,
                reason: None,
                task: updated,
                busy_with_tasks: None,
                blocked_by_tasks: None,
            },
            // Legacy's catch-all: a write failure inside the try reports
            // task_not_found (`tasks.ts:601-606`).
            Err(_) => claim_failed("task_not_found", None, None, None),
        }
    }

    /// `claimTaskWithBusyCheck` (`src/utils/tasks.ts:618-692`).
    fn claim_task_with_busy_check(
        &self,
        task_id: &str,
        claimant_agent_id: &str,
    ) -> ClaimTaskResult {
        // `ensureTaskListLockFile` (`tasks.ts:511-523`): the dir must exist
        // before the lock file can.
        if self.ensure_dir().is_err() {
            return claim_failed("task_not_found", None, None, None);
        }
        let _lock = match FileLock::acquire(self.list_lock_path()) {
            Ok(lock) => lock,
            Err(_) => return claim_failed("task_not_found", None, None, None),
        };
        let all = self.list();
        let Some((_, task)) = all.iter().find(|(id, _)| id == task_id) else {
            return claim_failed("task_not_found", None, None, None);
        };
        if let Some(result) = self.reject_if_unclaimable(task, claimant_agent_id) {
            return result;
        }
        // `tasks.ts:649-658` measures `blockedBy` against the SAME `allTasks`
        // snapshot the busy check below uses, not a second read: the list lock
        // serializes other claims, but `updateTask` only takes the per-task
        // lock, so a re-list could observe a status change this atomic section
        // is supposed to exclude.
        let blocked_by = Self::unresolved_blocked_by_in(&all, task);
        if !blocked_by.is_empty() {
            return claim_failed("blocked", Some(task.clone()), None, Some(blocked_by));
        }
        // `tasks.ts:660-674`: the agent's OTHER open tasks, by owner.
        let busy_with: Vec<String> = all
            .iter()
            .filter(|(id, candidate)| {
                candidate.status != TaskStatus::Completed
                    && candidate.owner.as_deref() == Some(claimant_agent_id)
                    && id.as_str() != task_id
            })
            .map(|(id, _)| id.clone())
            .collect();
        if !busy_with.is_empty() {
            return claim_failed("agent_busy", Some(task.clone()), Some(busy_with), None);
        }
        // Legacy claims through `updateTask` here — the LIST lock is held and
        // the task lock nests inside it. Same nesting here: take the sidecar,
        // then the lock-free update, so the returned task is the one this call
        // wrote rather than a later re-read.
        let sidecar = self.task_path(task_id).with_extension("json.lock");
        let _task_lock = match FileLock::acquire(sidecar) {
            Ok(lock) => lock,
            Err(_) => return claim_failed("task_not_found", None, None, None),
        };
        match self.update_task_unsafe(
            task_id,
            &TaskPatch {
                owner: Some(claimant_agent_id.to_owned()),
                ..Default::default()
            },
        ) {
            Ok(Some(updated)) => ClaimTaskResult {
                success: true,
                reason: None,
                task: Some(updated),
                busy_with_tasks: None,
                blocked_by_tasks: None,
            },
            // `Ok(None)` — the task vanished under this double lock — is where
            // legacy's `updated!` would hand back success with a null task
            // (`tasks.ts:680`), a latent lie this port refuses to reproduce:
            // the caller gets the honest failure. A write error is legacy's
            // catch-all (`:681-686`).
            Ok(None) | Err(_) => claim_failed("task_not_found", None, None, None),
        }
    }

    /// The two checks both claim paths share (`tasks.ts:574-582`, `:639-647`):
    /// owned by someone else, or already completed.
    fn reject_if_unclaimable(
        &self,
        task: &TaskData,
        claimant_agent_id: &str,
    ) -> Option<ClaimTaskResult> {
        if task
            .owner
            .as_deref()
            .is_some_and(|owner| owner != claimant_agent_id)
        {
            return Some(claim_failed(
                "already_claimed",
                Some(task.clone()),
                None,
                None,
            ));
        }
        if task.status == TaskStatus::Completed {
            return Some(claim_failed(
                "already_resolved",
                Some(task.clone()),
                None,
                None,
            ));
        }
        None
    }

    /// `task.blockedBy` ∩ unresolved (`status !== 'completed'`) — "open or
    /// in_progress tasks block" (`tasks.ts:584-594`, `:649-658`).
    fn unresolved_blocked_by(&self, task: &TaskData) -> Vec<String> {
        Self::unresolved_blocked_by_in(&self.list(), task)
    }

    /// As in TaskList, only a confirmed completion releases a dependency.
    /// Look up each referenced task once, preserving edge order and keeping
    /// missing or unreadable blockers visible during a partial graph repair.
    fn open_tool_blockers<'a>(
        &self,
        ids: impl Iterator<Item = &'a String>,
        claiming: Option<&str>,
    ) -> Vec<&'a str> {
        let mut seen = std::collections::HashSet::new();
        ids.map(String::as_str)
            .filter(|id| seen.insert(*id))
            .filter(|id| {
                // A self-edge cannot be satisfied by the old completed state
                // of a task that the same update is about to reopen.
                Some(*id) == claiming
                    || self
                        .get(id)
                        .is_none_or(|(_, task)| task.status != TaskStatus::Completed)
            })
            .collect()
    }

    /// The snapshot-taking form: `all` is the one `listTasks` read the caller
    /// already performed. Legacy's busy-check path computes both the blocker
    /// set and the agent-busy set from the same `allTasks` array
    /// (`tasks.ts:631`, `:650-666`), so nothing can change between the two
    /// answers; this function is that contract in callable form.
    fn unresolved_blocked_by_in(all: &[(String, TaskData)], task: &TaskData) -> Vec<String> {
        let unresolved: std::collections::HashSet<&str> = all
            .iter()
            .filter(|(_, candidate)| candidate.status != TaskStatus::Completed)
            .map(|(id, _)| id.as_str())
            .collect();
        task.blocked_by
            .iter()
            .filter(|id| unresolved.contains(id.as_str()))
            .cloned()
            .collect()
    }

    /// `updateTaskUnsafe` (`src/utils/tasks.ts:354-368`): merge-and-write with
    /// NO lock — the caller already holds the task's sidecar. `Ok(None)` when
    /// the task is gone (legacy returns null).
    fn update_task_unsafe(&self, task_id: &str, patch: &TaskPatch) -> Result<Option<TaskData>> {
        let Some((_, existing)) = self.get(task_id) else {
            return Ok(None);
        };
        let next = patch.apply(&existing);
        self.write_task(task_id, &next)?;
        Ok(Some(next))
    }

    /// `unassignTeammateTasks` (`src/utils/tasks.ts:818-860`): clear the owner
    /// and reset the status of every open task the teammate owns, and build
    /// legacy's notification message byte-for-byte.
    ///
    /// Legacy passes the RAW `teamName` here (no `sanitizeName` — only
    /// `getTasksDir`'s `sanitizePathComponent` applies), so this list is read
    /// with the case-preserved name; `agent_statuses` is the one that
    /// lowercases first. The two land in the same directory only when the team
    /// name is already lowercase-alphanumeric — legacy's own inconsistency,
    /// reproduced rather than fixed.
    pub fn unassign_teammate_tasks(
        &self,
        teammate_id: &str,
        teammate_name: &str,
        reason: UnassignReason,
    ) -> Result<UnassignTasksResult> {
        let unresolved: Vec<(String, TaskData)> = self
            .list()
            .into_iter()
            .filter(|(_, task)| {
                task.status != TaskStatus::Completed
                    && (task.owner.as_deref() == Some(teammate_id)
                        || task.owner.as_deref() == Some(teammate_name))
            })
            .collect();
        for (id, _) in &unresolved {
            // `updateTask(teamName, task.id, { owner: undefined, status: 'pending' })`
            self.update(
                id,
                &TaskPatch {
                    clear_owner: true,
                    status: Some(TaskStatus::Pending),
                    ..Default::default()
                },
            )?;
        }
        let mut notification_message = format!("{teammate_name} {}.", reason.action_verb());
        if !unresolved.is_empty() {
            let task_list = unresolved
                .iter()
                .map(|(id, task)| format!("#{id} \"{}\"", task.subject))
                .collect::<Vec<_>>()
                .join(", ");
            notification_message.push_str(&format!(
                " {} task(s) were unassigned: {task_list}. Use TaskList to check availability \
                 and TaskUpdate with owner to reassign them to idle teammates.",
                unresolved.len()
            ));
        }
        Ok(UnassignTasksResult {
            unassigned_tasks: unresolved
                .into_iter()
                .map(|(id, task)| UnassignedTask {
                    id,
                    subject: task.subject,
                })
                .collect(),
            notification_message,
        })
    }

    /// `getAgentStatuses` (`src/utils/tasks.ts:763-801`): every member of the
    /// team with the open tasks they own, `idle` when there are none.
    /// `None` when the team file is absent or unreadable — legacy's `null`.
    pub fn agent_statuses(&self, team_name: &str) -> Option<Vec<AgentStatus>> {
        // `readTeamMembers` (`tasks.ts:724-753`): `<teams>/<sanitizeName(team)>/
        // config.json`, and EVERY error — ENOENT, bad JSON, missing members —
        // is `null` at this layer.
        let team_file = super::team::TeamStore::new(self.home.clone()).team_file(team_name);
        let bytes =
            super::task_store::read_bounded_task_file(&team_file, MAX_TASK_DOCUMENT_BYTES).ok()?;
        let content = String::from_utf8(bytes).ok()?;
        let value: Value = serde_json::from_str(&content).ok()?;
        let members = value.get("members")?.as_array()?;

        // `tasks.ts:717-719` — the lowercase sanitizer, then the task list.
        let list = TaskStore::new(self.home.clone(), sanitize_name(team_name));
        let all = list.list();
        // Unresolved tasks grouped by owner (`tasks.ts:772-781`).
        let mut by_owner: std::collections::HashMap<&str, Vec<String>> =
            std::collections::HashMap::new();
        for (id, task) in &all {
            if task.status != TaskStatus::Completed {
                if let Some(owner) = &task.owner {
                    by_owner.entry(owner.as_str()).or_default().push(id.clone());
                }
            }
        }
        Some(
            members
                .iter()
                .map(|member| {
                    let agent_id = string_field(member, "agentId");
                    let name = string_field(member, "name");
                    let agent_type = string_field(member, "agentType");
                    // Both spellings, name (new) and agentId (legacy), deduped
                    // in first-seen order — legacy's `uniq` (`tasks.ts:786`).
                    let mut current_tasks: Vec<String> = Vec::new();
                    for key in [name.as_deref(), agent_id.as_deref()].into_iter().flatten() {
                        if let Some(owned) = by_owner.get(key) {
                            for id in owned {
                                if !current_tasks.contains(id) {
                                    current_tasks.push(id.clone());
                                }
                            }
                        }
                    }
                    AgentStatus {
                        status: if current_tasks.is_empty() {
                            "idle"
                        } else {
                            "busy"
                        },
                        current_tasks,
                        agent_id,
                        name,
                        agent_type,
                    }
                })
                .collect(),
        )
    }
}

/// The failure shape `claimTask` returns for its `reason`s (`tasks.ts:488-499`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn claim_failed(
    reason: &'static str,
    task: Option<TaskData>,
    busy_with_tasks: Option<Vec<String>>,
    blocked_by_tasks: Option<Vec<String>>,
) -> ClaimTaskResult {
    ClaimTaskResult {
        success: false,
        reason: Some(reason),
        task,
        busy_with_tasks,
        blocked_by_tasks,
    }
}

/// One member field as `readTeamMembers`' untyped cast sees it: present-string,
/// absent, or null all become `Option<String>` (legacy would carry `undefined`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn string_field(member: &Value, key: &str) -> Option<String> {
    member.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Everything `TaskCreate`/`TaskUpdate` need beyond the store: the session
/// facts legacy reads from module state.
///
/// Every field defaults to the absent/off value, which is exactly the store
/// alone: no teammates, no hooks, no mailbox, so [`create`] and [`update`]
/// behave as they did before the hooks and the assignment message were ported.
#[derive(Clone, Debug, Default)]
pub struct TaskToolsContext {
    /// `getAgentName()` when agent swarms are enabled — legacy auto-assigns this
    /// when a task moves to `in_progress` with no owner, and stamps it on the
    /// hook payload and the assignment message.
    pub agent_name: Option<String>,
    /// `getAgentId()` when agent swarms are enabled — gates the teammate
    /// "call TaskList next" hint and suppresses the main-thread nudge.
    pub agent_id: Option<String>,
    /// `tengu_hive_evidence` + the `VERIFICATION_AGENT` build feature.
    pub verification_nudge: bool,
    /// `getTeamName()` — the hook payload's `team_name`.
    pub team_name: Option<String>,
    /// `getSessionId()` — the hook payload's `session_id`. Absent falls back to
    /// the task-list id, which is what a standalone session's list id already
    /// is (`getTaskListId()` bottoms out at the session id).
    pub session_id: Option<String>,
    /// `getCwd()` — the hook payload's `cwd`. Absent keeps the process
    /// directory, which `ProcessHooks` then replaces with the session's own cwd
    /// when it has one.
    pub cwd: Option<PathBuf>,
    /// `getTeammateColor()` — the assignment message's `color`.
    pub teammate_color: Option<String>,
    /// `isAgentSwarmsEnabled()`. `None` resolves from the environment at call
    /// time; the owner-change mailbox write is gated on it exactly as legacy
    /// gates it.
    pub swarms_enabled: Option<bool>,
    /// The session's hook runner. `None` is the "no hooks configured" arm and
    /// fires nothing, so an executor that never installs one keeps the
    /// pre-hook behaviour untouched.
    pub hooks: Option<Arc<dyn TaskHookRunner>>,
}

/// The hook seam `TaskCreated`/`TaskCompleted` need.
///
/// Legacy reaches both events through the CLI's global `appState` hooks
/// (`executeTaskCreatedHooks` / `executeTaskCompletedHooks`,
/// `src/utils/hooks.ts:3745-3855`). A task list has no app state, so the host
/// injects the runner it already owns — [`crate::hooks::ProcessHooks`] is the
/// one this CLI installs.
pub trait TaskHookRunner: Send + Sync + std::fmt::Debug {
    /// Run every hook configured for `event` and return the batch aggregate.
    fn run_task_hook(&self, event: HookEvent, payload: &Value) -> Result<HookRunResult>;
}

impl TaskHookRunner for crate::hooks::ProcessHooks {
    fn run_task_hook(&self, event: HookEvent, payload: &Value) -> Result<HookRunResult> {
        // Both legacy call sites pass no abort signal and keep the tool hook
        // deadline (`src/utils/hooks.ts:3745-3855`), which is an unset
        // cancellation flag plus `TOOL_HOOK_EXECUTION_TIMEOUT`.
        let cancelled = AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: TOOL_HOOK_EXECUTION_TIMEOUT,
        };
        self.run_result(event, payload, &context)
    }
}

/// `TaskCreatedHookInput` / `TaskCompletedHookInput`
/// (`src/entrypoints/sdk/coreSchemas.ts:601-627`): the shared base plus the
/// task identity. Optional keys are omitted where legacy passes `undefined`,
/// because `JSON.stringify` drops them.
fn task_hook_input(
    event: HookEvent,
    store: &TaskStore,
    context: &TaskToolsContext,
    task_id: &str,
    task: &TaskData,
) -> Value {
    let session_id = context
        .session_id
        .clone()
        .unwrap_or_else(|| store.list_id().to_owned());
    let base = HookBaseInput::current_in(session_id, context.cwd.as_deref());
    let mut extra = Map::new();
    extra.insert("task_id".to_owned(), json!(task_id));
    extra.insert("task_subject".to_owned(), json!(task.subject));
    extra.insert("task_description".to_owned(), json!(task.description));
    if let Some(name) = &context.agent_name {
        extra.insert("teammate_name".to_owned(), json!(name));
    }
    if let Some(team) = &context.team_name {
        extra.insert("team_name".to_owned(), json!(team));
    }
    crate::hooks::hook_input(event, &base, Value::Object(extra))
}

/// Run the event's batch and render the feedback legacy would raise.
///
/// `None` means the batch let the transition through. A blocked batch yields
/// `getTaskCreatedHookMessage`/`getTaskCompletedHookMessage`
/// (`src/utils/hooks.ts:1914-1929`), the text both call sites throw.
fn task_hook_feedback(
    context: &TaskToolsContext,
    event: HookEvent,
    payload: &Value,
) -> Result<Option<String>> {
    let Some(runner) = context.hooks.as_deref() else {
        return Ok(None);
    };
    let result = runner.run_task_hook(event, payload)?;
    let Some(error) = result.blocking_error.as_ref() else {
        return Ok(None);
    };
    Ok(Some(match event {
        HookEvent::TaskCreated => task_created_hook_message(error),
        _ => task_completed_hook_message(error),
    }))
}

/// `isAgentSwarmsEnabled()` as the task tools see it: the host's resolved
/// answer when it supplies one, the environment otherwise.
fn task_swarms_enabled(context: &TaskToolsContext) -> bool {
    context
        .swarms_enabled
        .unwrap_or_else(super::swarms_enabled_from_env)
}

/// The `task_assignment` mailbox write of `TaskUpdateTool.ts:280-300`.
///
/// `text` is legacy's `JSON.stringify` of the assignment object, built from the
/// task as it was *before* this call — so a subject edited in the same request
/// is deliberately absent — and it travels in the standard
/// `{from, text, timestamp, color, read}` envelope the team store writes.
fn write_task_assignment(
    store: &TaskStore,
    task: &TaskData,
    task_id: &str,
    patch: &TaskPatch,
    context: &TaskToolsContext,
) -> Result<()> {
    let Some(owner) = patch.owner.as_deref().filter(|owner| !owner.is_empty()) else {
        // Legacy tests `updates.owner` for truthiness, so an empty owner never
        // reaches the mailbox even though it does clear the field.
        return Ok(());
    };
    let sender = context
        .agent_name
        .clone()
        .unwrap_or_else(|| "team-lead".to_owned());
    let text = json!({
        "type": "task_assignment",
        "taskId": task_id,
        "subject": task.subject,
        "description": task.description,
        "assignedBy": sender,
        "timestamp": iso_timestamp(),
    })
    .to_string();
    let mut message = super::team::MailboxMessage::new(sender, text);
    message.color = context.teammate_color.clone();
    // `writeToMailbox(owner, message, taskListId)` — the task list id *is* the
    // mailbox's team scope, and legacy passes it explicitly instead of letting
    // the mailbox resolve `getTeamName()`.
    super::team::TeamStore::new(store.home().to_path_buf()).write_to_mailbox(
        owner,
        &message,
        store.list_id(),
    )
}

fn make_pending_assignment(
    task: &TaskData,
    task_id: &str,
    owner: &str,
    context: &TaskToolsContext,
) -> Result<PendingTaskAssignment> {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).context("could not generate task assignment delivery id")?;
    let delivery_id = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let sender = context
        .agent_name
        .clone()
        .unwrap_or_else(|| "team-lead".to_owned());
    let text = json!({
        "type": "task_assignment",
        "taskId": task_id,
        "subject": task.subject,
        "description": task.description,
        "assignedBy": sender,
        "timestamp": iso_timestamp(),
    })
    .to_string();
    Ok(PendingTaskAssignment {
        delivery_id,
        owner: owner.to_owned(),
        from: sender,
        text,
        timestamp: iso_timestamp(),
        color: context.teammate_color.clone(),
    })
}

fn deliver_pending_assignments(store: &TaskStore, task_id: &str) -> Result<()> {
    let sidecar = store.task_path(task_id).with_extension("json.lock");
    let _lock = FileLock::acquire(sidecar)?;
    let outbox_path = store.task_outbox_path(task_id);
    let mut pending = read_pending_assignments(&outbox_path)?;
    while let Some(assignment) = pending.first().cloned() {
        super::team::TeamStore::new(store.home().to_path_buf()).write_task_assignment_once(
            &assignment.owner,
            &assignment.mailbox_message(),
            store.list_id(),
            &assignment.delivery_id,
        )?;
        pending.remove(0);
        write_pending_assignments(&outbox_path, &pending)?;
    }
    Ok(())
}

/// `TaskCreateTool.call` + `mapToolResultToToolResultBlockParam`.
///
/// The plain entry point: no session services, so no hooks fire. `TaskCreate`
/// always has them, which is what [`create_with_context`] is for.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create(store: &TaskStore, input: &Value) -> Result<String> {
    create_with_context(store, input, &TaskToolsContext::default())
}

/// [`create`] with the session facts `TaskCreateTool` reads from module state.
///
/// The task file is written first and the `TaskCreated` batch runs second, in
/// that order, exactly like legacy: a blocking hook deletes the task it cannot
/// keep and fails the call with the hook feedback
/// (`TaskCreateTool.ts:80-109`), retiring the id with it.
pub fn create_with_context(
    store: &TaskStore,
    input: &Value,
    context: &TaskToolsContext,
) -> Result<String> {
    let map = Workspace::validate_input(
        input,
        &["subject", "description"],
        &["activeForm", "metadata"],
    )?;
    let subject = required_str(map, "subject")?;
    let description = required_str(map, "description")?;
    let active_form = optional_str(map, "activeForm")?;
    let metadata = map
        .get("metadata")
        .map(|value| {
            value
                .as_object()
                .cloned()
                .context("metadata must be an object")
        })
        .transpose()?;
    let data = TaskData {
        subject: subject.clone(),
        description,
        active_form,
        metadata,
        ..Default::default()
    };
    let id = store.create(&data)?;
    if context.hooks.is_some() {
        let payload = task_hook_input(HookEvent::TaskCreated, store, context, &id, &data);
        if let Some(feedback) = task_hook_feedback(context, HookEvent::TaskCreated, &payload)? {
            // `deleteTask` swallows every failure and reports `false`
            // (`src/utils/tasks.ts:437-439`), so the hook feedback is what the
            // caller sees even when the cleanup could not run.
            let _ = store.delete(&id);
            bail!(feedback);
        }
    }
    Ok(format!("Task #{id} created successfully: {subject}"))
}

/// `TaskGetTool.call` + result mapping.
pub fn get(store: &TaskStore, input: &Value) -> Result<String> {
    let map = Workspace::validate_input(input, &["taskId"], &[])?;
    let task_id = required_str(map, "taskId")?;
    let Some((_, task)) = store.get(&task_id) else {
        // `task: null` renders as the plain string below, non-error.
        return Ok("Task not found".to_owned());
    };
    let mut lines = vec![
        format!("Task #{}: {}", task_id, task.subject),
        format!("Status: {}", task.status.as_str()),
        format!("Description: {}", task.description),
    ];
    let open = store.open_tool_blockers(task.blocked_by.iter(), None);
    if !open.is_empty() {
        lines.push(format!("Blocked by: {}", join_prefixed(open)));
    }
    if !task.blocks.is_empty() {
        lines.push(format!(
            "Blocks: {}",
            join_prefixed(task.blocks.iter().map(String::as_str))
        ));
    }
    Ok(lines.join("\n"))
}

/// `TaskListTool.call` + result mapping.
pub fn list(store: &TaskStore, input: &Value) -> Result<String> {
    Workspace::validate_input(input, &[], &[])?;
    let all = store.list();
    // An internal task can satisfy a dependency without having a visible row.
    let resolved: std::collections::HashSet<&str> = all
        .iter()
        .filter(|(_, data)| data.status == TaskStatus::Completed)
        .map(|(id, _)| id.as_str())
        .collect();
    let lines = all
        .iter()
        .filter(|(_, data)| {
            !data
                .metadata
                .as_ref()
                .is_some_and(|meta| meta.get("_internal").is_some_and(|v| *v == json!(true)))
        })
        .map(|(id, data)| {
            let owner = data
                .owner
                .as_ref()
                .map(|owner| format!(" ({owner})"))
                .unwrap_or_default();
            let open: Vec<&String> = data
                .blocked_by
                .iter()
                .filter(|blocker| !resolved.contains(blocker.as_str()))
                .collect();
            let blocked = if open.is_empty() {
                String::new()
            } else {
                format!(
                    " [blocked by {}]",
                    join_prefixed(open.iter().copied().map(String::as_str))
                )
            };
            format!(
                "#{id} [{}] {}{owner}{blocked}",
                data.status.as_str(),
                data.subject
            )
        })
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return Ok("No tasks found".to_owned());
    }
    Ok(lines.join("\n"))
}

/// `TaskUpdateTool.call` + result mapping.
///
/// A missing task returns the benign `Task not found` text rather than an error,
/// exactly like legacy (an error result would cancel sibling calls in the same
/// assistant turn).
pub fn update(store: &TaskStore, input: &Value, context: &TaskToolsContext) -> Result<String> {
    let map = Workspace::validate_input(
        input,
        &["taskId"],
        &[
            "subject",
            "description",
            "activeForm",
            "status",
            "addBlocks",
            "addBlockedBy",
            "owner",
            "metadata",
        ],
    )?;
    let task_id = required_str(map, "taskId")?;
    // `status: "deleted"` is a legacy pseudo-status meaning "remove the task".
    // Dispatch before the existence check so a retry can repair graph edges
    // after the target file was removed by an earlier partially failed delete.
    if let Some(status) = map.get("status").and_then(Value::as_str) {
        if status == "deleted" {
            return match store.delete(&task_id) {
                Ok(true) => Ok(format!("Updated task #{task_id} deleted")),
                Ok(false) => Ok("Failed to delete task".to_owned()),
                Err(error) => Err(error),
            };
        }
    }
    if store.get(&task_id).is_none() {
        return Ok("Task not found".to_owned());
    }

    // Parse `status` first: legacy's auto-claim branch tests the *requested*
    // status, not whether it differs from the current one.
    let requested_status: Option<TaskStatus> = match map.get("status") {
        None => None,
        Some(status) => {
            let text = status.as_str().context("status must be a string")?;
            Some(TaskStatus::parse(text).with_context(|| {
                format!("status must be pending, in_progress, completed or deleted (got {text})")
            })?)
        }
    };

    // Validate every relationship input before the ordinary patch commits.
    // This prevents malformed input from partially applying the subject or
    // other fields; the subsequent cross-task graph writes are still separate
    // operations and are not made transactional by this validation.
    let add_blocks = map
        .get("addBlocks")
        .map(|value| string_array(value, "addBlocks"))
        .transpose()?
        .unwrap_or_default();
    let add_blocked_by = map
        .get("addBlockedBy")
        .map(|value| string_array(value, "addBlockedBy"))
        .transpose()?
        .unwrap_or_default();

    let mut approved_completion: Option<TaskData> = None;
    let mut hook_rechecks = 0u8;
    let committed = loop {
        for related_id in add_blocks.iter().chain(&add_blocked_by) {
            if store.get(related_id).is_none() {
                bail!("dependency task #{related_id} is missing or unreadable");
            }
        }
        let decision = store.mutate_task(&task_id, |current| {
            let (patch, fields) = prepare_tool_update(map, current, requested_status, context)?;
            // Check the actual assignment (including auto-owner) under the task
            // sidecar, before any write, hook or mailbox delivery. The edge
            // writes follow this patch, so include incoming edges in this call.
            let assigns = patch.owner.as_deref().is_some_and(|name| !name.is_empty());
            if assigns || patch.status == Some(TaskStatus::InProgress) {
                let blockers = current
                    .blocked_by
                    .iter()
                    .chain(&add_blocked_by)
                    .chain(add_blocks.iter().filter(|to| *to == &task_id));
                let open = store.open_tool_blockers(blockers, Some(&task_id));
                if !open.is_empty() {
                    return Ok((None, ToolUpdateDecision::Blocked(join_prefixed(open))));
                }
            }
            if requested_status == Some(TaskStatus::Completed)
                && current.status != TaskStatus::Completed
                && context.hooks.is_some()
                && approved_completion.as_ref() != Some(current)
            {
                return Ok((
                    None,
                    ToolUpdateDecision::NeedsCompletionHook(current.clone()),
                ));
            }
            let next = (!patch.is_empty()).then(|| patch.apply(current));
            Ok((
                next,
                ToolUpdateDecision::Committed(CommittedToolUpdate {
                    before: current.clone(),
                    patch,
                    fields,
                }),
            ))
        })?;
        match decision {
            None => return Ok("Task not found".to_owned()),
            Some(ToolUpdateDecision::Blocked(ids)) => {
                return Ok(format!(
                    "Task #{task_id} is blocked by {ids}. Complete the blocking tasks before claiming it."
                ));
            }
            Some(ToolUpdateDecision::Committed(committed)) => break committed,
            Some(ToolUpdateDecision::NeedsCompletionHook(snapshot)) => {
                // Hooks may execute arbitrary tools or update this same task.
                // Never hold a store lock across that I/O. Approve one exact
                // pre-update snapshot, then revalidate under the sidecar.
                if hook_rechecks >= 8 {
                    bail!(
                        "task kept changing while TaskCompleted hooks were running; retry TaskUpdate"
                    );
                }
                let payload = task_hook_input(
                    HookEvent::TaskCompleted,
                    store,
                    context,
                    &task_id,
                    &snapshot,
                );
                if let Some(feedback) =
                    task_hook_feedback(context, HookEvent::TaskCompleted, &payload)?
                {
                    return Ok(feedback);
                }
                approved_completion = Some(snapshot);
                hook_rechecks += 1;
            }
        }
    };
    let CommittedToolUpdate {
        before: existing,
        patch,
        fields: mut updated_fields,
    } = committed;

    if patch.owner.is_some() && task_swarms_enabled(context) {
        write_task_assignment(store, &existing, &task_id, &patch, context)?;
    }

    let mut confirmed = Vec::new();
    for (field, ids, outgoing) in [
        ("blocks", add_blocks, true),
        ("blockedBy", add_blocked_by, false),
    ] {
        let mut added = false;
        for related_id in ids {
            let (from, to) = if outgoing {
                (&task_id, &related_id)
            } else {
                (&related_id, &task_id)
            };
            let edge = format!("#{from} -> #{to}");
            let failure = || {
                format!(
                    "could not establish {edge}. Confirmed dependencies [{}]. Retry TaskUpdate to repair partial writes",
                    confirmed.join(", ")
                )
            };
            match store.block_detailed(from, to).with_context(failure)? {
                DependencyChange::Missing => {
                    bail!("{}. A task is missing or unreadable", failure())
                }
                DependencyChange::Unchanged => {}
                DependencyChange::Changed => added = true,
            }
            confirmed.push(edge);
        }
        if added {
            updated_fields.push(field);
        }
    }

    let mut result = format!("Updated task #{task_id} {}", updated_fields.join(", "));
    // The teammate "check the list next" hint: legacy adds it when a teammate
    // (`getAgentId()` set, swarms enabled) completes a task.
    if patch.status == Some(TaskStatus::Completed) && context.agent_id.is_some() {
        result.push_str("\n\nTask completed. Call TaskList now to find your next available task or see if your work unblocked others.");
    }
    // The verification nudge is main-thread only (`!context.agentId`).
    if patch.status == Some(TaskStatus::Completed)
        && context.verification_nudge
        && context.agent_id.is_none()
    {
        let all = store.list();
        if all.len() >= 3
            && all
                .iter()
                .all(|(_, data)| data.status == TaskStatus::Completed)
            && !all
                .iter()
                .any(|(_, data)| data.subject.to_lowercase().contains("verif"))
        {
            result.push_str(&format!(
                "\n\nNOTE: You just closed out 3+ tasks and none of them was a verification step. Before writing your final summary, spawn the verification agent (subagent_type=\"{VERIFICATION_AGENT_TYPE}\"). You cannot self-assign PARTIAL by listing caveats in your summary — only the verifier issues a verdict."
            ));
        }
    }
    Ok(result)
}

/// Build a patch from the sidecar-protected current record. This function is
/// pure: metadata merge and unowned -> teammate are decisions at commit time.
fn prepare_tool_update(
    map: &Map<String, Value>,
    existing: &TaskData,
    requested_status: Option<TaskStatus>,
    context: &TaskToolsContext,
) -> Result<(TaskPatch, Vec<&'static str>)> {
    let mut patch = TaskPatch::default();
    let mut fields = Vec::new();
    if let Some(subject) = optional_str(map, "subject")? {
        if subject != existing.subject {
            patch.subject = Some(subject);
            fields.push("subject");
        }
    }
    if let Some(description) = optional_str(map, "description")? {
        if description != existing.description {
            patch.description = Some(description);
            fields.push("description");
        }
    }
    if let Some(active_form) = optional_str(map, "activeForm")? {
        if Some(&active_form) != existing.active_form.as_ref() {
            patch.active_form = Some(active_form);
            fields.push("activeForm");
        }
    }
    let input_owner = optional_str(map, "owner")?;
    if let Some(owner) = &input_owner {
        if Some(owner) != existing.owner.as_ref() {
            patch.owner = Some(owner.clone());
            fields.push("owner");
        }
    }
    if requested_status == Some(TaskStatus::InProgress)
        && input_owner.is_none()
        && existing.owner.is_none()
        && context.agent_name.is_some()
    {
        patch.owner = context.agent_name.clone();
        fields.push("owner");
    }
    if let Some(metadata) = map.get("metadata") {
        let merge = metadata.as_object().context("metadata must be an object")?;
        let mut next = existing.metadata.clone().unwrap_or_default();
        for (key, value) in merge {
            if value.is_null() {
                next.remove(key);
            } else {
                next.insert(key.clone(), value.clone());
            }
        }
        patch.metadata = Some(next);
        fields.push("metadata");
    }
    if let Some(status) = requested_status {
        if status != existing.status {
            patch.status = Some(status);
            fields.push("status");
        }
    }
    Ok((patch, fields))
}

/// The four task-list tool definitions, byte-copied from what legacy sends:
/// `zodToJsonSchema(tool.inputSchema)` of each module's `z.strictObject`.
///
/// Two details that are easy to get wrong and are reproduced exactly:
///
/// * `TaskList` and `EnterWorktree`-style all-optional objects emit *no*
///   `required` key at all, because zod only writes `required` for keys it
///   considers present-and-mandatory.
/// * `TaskUpdate`'s `status` is `anyOf[enum, const "deleted"]`, not a flat
///   four-value enum: `TaskStatusSchema().or(z.literal('deleted'))`.
pub fn definitions(swarms_enabled: bool) -> Vec<super::ToolDefinition> {
    use super::ToolDefinition;
    // `shouldDefer: true` on all four legacy tools (`TaskCreateTool.ts:67`,
    // `TaskGetTool.ts:57`, `TaskListTool.ts:52`, `TaskUpdateTool.ts:107`).
    // Carried as `defer_loading` so `LocalTools::execute_tool_search` puts
    // them in the deferred pool.
    let create = ToolDefinition::new(
        TASK_CREATE_TOOL_NAME,
        prompt_for(TASK_CREATE_TOOL_NAME, swarms_enabled),
        json!({
            "type": "object",
            "properties": {
                "subject": {"type": "string", "description": "A brief title for the task"},
                "description": {"type": "string", "description": "What needs to be done"},
                "activeForm": {"type": "string", "description": "Present continuous form shown in spinner when in_progress (e.g., \"Running tests\")"},
                "metadata": {"type": "object", "propertyNames": {"type": "string"}, "additionalProperties": {}, "description": "Arbitrary metadata to attach to the task"}
            },
            "required": ["subject", "description"],
            "additionalProperties": false
        }),
    );
    let get = ToolDefinition::new(
        TASK_GET_TOOL_NAME,
        prompt_for(TASK_GET_TOOL_NAME, swarms_enabled),
        json!({
            "type": "object",
            "properties": {
                "taskId": {"type": "string", "description": "The ID of the task to retrieve"}
            },
            "required": ["taskId"],
            "additionalProperties": false
        }),
    );
    let update = ToolDefinition::new(
        TASK_UPDATE_TOOL_NAME,
        prompt_for(TASK_UPDATE_TOOL_NAME, swarms_enabled),
        json!({
            "type": "object",
            "properties": {
                "taskId": {"type": "string", "description": "The ID of the task to update"},
                "subject": {"type": "string", "description": "New subject for the task"},
                "description": {"type": "string", "description": "New description for the task"},
                "activeForm": {"type": "string", "description": "Present continuous form shown in spinner when in_progress (e.g., \"Running tests\")"},
                "status": {"anyOf": [{"type": "string", "enum": ["pending", "in_progress", "completed"]}, {"type": "string", "const": "deleted"}], "description": "New status for the task"},
                "addBlocks": {"type": "array", "items": {"type": "string"}, "description": "Task IDs that this task blocks"},
                "addBlockedBy": {"type": "array", "items": {"type": "string"}, "description": "Task IDs that block this task"},
                "owner": {"type": "string", "description": "New owner for the task"},
                "metadata": {"type": "object", "propertyNames": {"type": "string"}, "additionalProperties": {}, "description": "Metadata keys to merge into the task. Set a key to null to delete it."}
            },
            "required": ["taskId"],
            "additionalProperties": false
        }),
    );
    let list = ToolDefinition::new(
        TASK_LIST_TOOL_NAME,
        prompt_for(TASK_LIST_TOOL_NAME, swarms_enabled),
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
    );
    vec![
        ToolDefinition {
            defer_loading: true,
            ..create
        },
        ToolDefinition {
            defer_loading: true,
            ..get
        },
        ToolDefinition {
            defer_loading: true,
            ..update
        },
        ToolDefinition {
            defer_loading: true,
            ..list
        },
    ]
}

/// The text legacy advertises: `toolToAPISchema` sends `description: await
/// tool.prompt(...)` (`src/utils/api.ts:169-178`), never the `description()`
/// getter these tools used to send. `TaskCreate`/`TaskList` interpolate
/// teammate prose on the `isAgentSwarmsEnabled()` axis, so each has a second
/// body (`TaskCreateTool/prompt.ts:6-38`, `TaskListTool/prompt.ts:6-45`);
/// `TaskGet`/`TaskUpdate` are single template literals (`prompt.ts:3`).
pub const CREATE_PROMPT: &str = r#"Use this tool to create a structured task list for your current coding session. This helps you track progress, organize complex tasks, and demonstrate thoroughness to the user.
It also helps the user understand the progress of the task and overall progress of their requests.

## When to Use This Tool

Use this tool proactively in these scenarios:

- Complex multi-step tasks - When a task requires 3 or more distinct steps or actions
- Non-trivial and complex tasks - Tasks that require careful planning or multiple operations
- Plan mode - When using plan mode, create a task list to track the work
- User explicitly requests todo list - When the user directly asks you to use the todo list
- User provides multiple tasks - When users provide a list of things to be done (numbered or comma-separated)
- After receiving new instructions - Immediately capture user requirements as tasks
- When you start working on a task - Mark it as in_progress BEFORE beginning work
- After completing a task - Mark it as completed and add any new follow-up tasks discovered during implementation

## When NOT to Use This Tool

Skip using this tool when:
- There is only a single, straightforward task
- The task is trivial and tracking it provides no organizational benefit
- The task can be completed in less than 3 trivial steps
- The task is purely conversational or informational

NOTE that you should not use this tool if there is only one trivial task to do. In this case you are better off just doing the task directly.

## Task Fields

- **subject**: A brief, actionable title in imperative form (e.g., "Fix authentication bug in login flow")
- **description**: What needs to be done
- **activeForm** (optional): Present continuous form shown in the spinner when the task is in_progress (e.g., "Fixing authentication bug"). If omitted, the spinner shows the subject instead.

All tasks are created with status `pending`.

## Tips

- Create tasks with clear, specific subjects that describe the outcome
- After creating tasks, use TaskUpdate to set up dependencies (blocks/blockedBy) if needed
- Check TaskList first to avoid creating duplicate tasks
"#;
const CREATE_PROMPT_SWARMS: &str = r#"Use this tool to create a structured task list for your current coding session. This helps you track progress, organize complex tasks, and demonstrate thoroughness to the user.
It also helps the user understand the progress of the task and overall progress of their requests.

## When to Use This Tool

Use this tool proactively in these scenarios:

- Complex multi-step tasks - When a task requires 3 or more distinct steps or actions
- Non-trivial and complex tasks - Tasks that require careful planning or multiple operations and potentially assigned to teammates
- Plan mode - When using plan mode, create a task list to track the work
- User explicitly requests todo list - When the user directly asks you to use the todo list
- User provides multiple tasks - When users provide a list of things to be done (numbered or comma-separated)
- After receiving new instructions - Immediately capture user requirements as tasks
- When you start working on a task - Mark it as in_progress BEFORE beginning work
- After completing a task - Mark it as completed and add any new follow-up tasks discovered during implementation

## When NOT to Use This Tool

Skip using this tool when:
- There is only a single, straightforward task
- The task is trivial and tracking it provides no organizational benefit
- The task can be completed in less than 3 trivial steps
- The task is purely conversational or informational

NOTE that you should not use this tool if there is only one trivial task to do. In this case you are better off just doing the task directly.

## Task Fields

- **subject**: A brief, actionable title in imperative form (e.g., "Fix authentication bug in login flow")
- **description**: What needs to be done
- **activeForm** (optional): Present continuous form shown in the spinner when the task is in_progress (e.g., "Fixing authentication bug"). If omitted, the spinner shows the subject instead.

All tasks are created with status `pending`.

## Tips

- Create tasks with clear, specific subjects that describe the outcome
- After creating tasks, use TaskUpdate to set up dependencies (blocks/blockedBy) if needed
- Include enough detail in the description for another agent to understand and complete the task
- New tasks are created with status 'pending' and no owner - use TaskUpdate with the `owner` parameter to assign them
- Check TaskList first to avoid creating duplicate tasks
"#;
pub const GET_PROMPT: &str = r#"Use this tool to retrieve a task by its ID from the task list.

## When to Use This Tool

- When you need the full description and context before starting work on a task
- To understand task dependencies (what it blocks, what blocks it)
- After being assigned a task, to get complete requirements

## Output

Returns full task details:
- **subject**: Task title
- **description**: Detailed requirements and context
- **status**: 'pending', 'in_progress', or 'completed'
- **blocks**: Tasks waiting on this one to complete
- **blockedBy**: Tasks that must complete before this one can start

## Tips

- After fetching a task, verify its blockedBy list is empty before beginning work.
- Use TaskList to see all tasks in summary form.
"#;
pub const UPDATE_PROMPT: &str = r#"Use this tool to update a task in the task list.

## When to Use This Tool

**Mark tasks as resolved:**
- When you have completed the work described in a task
- When a task is no longer needed or has been superseded
- IMPORTANT: Always mark your assigned tasks as resolved when you finish them
- After resolving, call TaskList to find your next task

- ONLY mark a task as completed when you have FULLY accomplished it
- If you encounter errors, blockers, or cannot finish, keep the task as in_progress
- When blocked, create a new task describing what needs to be resolved
- Never mark a task as completed if:
  - Tests are failing
  - Implementation is partial
  - You encountered unresolved errors
  - You couldn't find necessary files or dependencies

**Delete tasks:**
- When a task is no longer relevant or was created in error
- Setting status to `deleted` permanently removes the task

**Update task details:**
- When requirements change or become clearer
- When establishing dependencies between tasks

## Fields You Can Update

- **status**: The task status (see Status Workflow below)
- **subject**: Change the task title (imperative form, e.g., "Run tests")
- **description**: Change the task description
- **activeForm**: Present continuous form shown in spinner when in_progress (e.g., "Running tests")
- **owner**: Change the task owner (agent name)
- **metadata**: Merge metadata keys into the task (set a key to null to delete it)
- **addBlocks**: Mark tasks that cannot start until this one completes
- **addBlockedBy**: Mark tasks that must complete before this one can start

## Status Workflow

Status progresses: `pending` → `in_progress` → `completed`

Use `deleted` to permanently remove a task.

## Staleness

Make sure to read a task's latest state using `TaskGet` before updating it.

## Examples

Mark task as in progress when starting work:
```json
{"taskId": "1", "status": "in_progress"}
```

Mark task as completed after finishing work:
```json
{"taskId": "1", "status": "completed"}
```

Delete a task:
```json
{"taskId": "1", "status": "deleted"}
```

Claim a task by setting owner:
```json
{"taskId": "1", "owner": "my-name"}
```

Set up task dependencies:
```json
{"taskId": "2", "addBlockedBy": ["1"]}
```
"#;
pub const LIST_PROMPT: &str = r#"Use this tool to list all tasks in the task list.

## When to Use This Tool

- To see what tasks are available to work on (status: 'pending', no owner, not blocked)
- To check overall progress on the project
- To find tasks that are blocked and need dependencies resolved
- After completing a task, to check for newly unblocked work or claim the next available task
- **Prefer working on tasks in ID order** (lowest ID first) when multiple tasks are available, as earlier tasks often set up context for later ones

## Output

Returns a summary of each task:
- **id**: Task identifier (use with TaskGet, TaskUpdate)
- **subject**: Brief description of the task
- **status**: 'pending', 'in_progress', or 'completed'
- **owner**: Agent ID if assigned, empty if available
- **blockedBy**: List of open task IDs that must be resolved first (tasks with blockedBy cannot be claimed until dependencies resolve)

Use TaskGet with a specific task ID to view full details including description and comments.
"#;
const LIST_PROMPT_SWARMS: &str = r#"Use this tool to list all tasks in the task list.

## When to Use This Tool

- To see what tasks are available to work on (status: 'pending', no owner, not blocked)
- To check overall progress on the project
- To find tasks that are blocked and need dependencies resolved
- Before assigning tasks to teammates, to see what's available
- After completing a task, to check for newly unblocked work or claim the next available task
- **Prefer working on tasks in ID order** (lowest ID first) when multiple tasks are available, as earlier tasks often set up context for later ones

## Output

Returns a summary of each task:
- **id**: Task identifier (use with TaskGet, TaskUpdate)
- **subject**: Brief description of the task
- **status**: 'pending', 'in_progress', or 'completed'
- **owner**: Agent ID if assigned, empty if available
- **blockedBy**: List of open task IDs that must be resolved first (tasks with blockedBy cannot be claimed until dependencies resolve)

Use TaskGet with a specific task ID to view full details including description and comments.

## Teammate Workflow

When working as a teammate:
1. After completing your current task, call TaskList to find available work
2. Look for tasks with status 'pending', no owner, and empty blockedBy
3. **Prefer tasks in ID order** (lowest ID first) when multiple tasks are available, as earlier tasks often set up context for later ones
4. Claim an available task using TaskUpdate (set `owner` to your name), or wait for leader assignment
5. If blocked, focus on unblocking tasks or notify the team lead
"#;

/// The `prompt()` `definitions` advertises for `name`, on the swarms axis.
fn prompt_for(name: &str, swarms_enabled: bool) -> &'static str {
    match (name, swarms_enabled) {
        (TASK_CREATE_TOOL_NAME, true) => CREATE_PROMPT_SWARMS,
        (TASK_CREATE_TOOL_NAME, false) => CREATE_PROMPT,
        (TASK_GET_TOOL_NAME, _) => GET_PROMPT,
        (TASK_UPDATE_TOOL_NAME, _) => UPDATE_PROMPT,
        (TASK_LIST_TOOL_NAME, true) => LIST_PROMPT_SWARMS,
        (TASK_LIST_TOOL_NAME, false) => LIST_PROMPT,
        _ => unreachable!("prompt_for is only called for the four task tools"),
    }
}

/// The keys `definitions()` exposes and `input_fields()` must agree with.
pub fn input_fields(name: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    Some(match name {
        TASK_CREATE_TOOL_NAME => (&["subject", "description"], &["activeForm", "metadata"]),
        TASK_GET_TOOL_NAME => (&["taskId"], &[]),
        TASK_LIST_TOOL_NAME => (&[], &[]),
        TASK_UPDATE_TOOL_NAME => (
            &["taskId"],
            &[
                "subject",
                "description",
                "activeForm",
                "status",
                "addBlocks",
                "addBlockedBy",
                "owner",
                "metadata",
            ],
        ),
        _ => return None,
    })
}

fn required_str(map: &Map<String, Value>, key: &str) -> Result<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .with_context(|| format!("tool requires string {key}"))
}

/// The `Map`-shaped, owned-`String` spelling of the shared optional-string
/// rule ([`Workspace::optional_str_in`], which carries the accept/reject
/// decision and the `"must be a string"` text). This exists only because the
/// callers below hold a `&Map` and store owned fields; the decision itself is
/// defined once, in `workspace.rs`.
fn optional_str(map: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    Ok(Workspace::optional_str_in(map.get(key), key)?.map(str::to_owned))
}

fn string_array(value: &Value, key: &str) -> Result<Vec<String>> {
    value
        .as_array()
        .with_context(|| format!("{key} must be an array of strings"))?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .with_context(|| format!("{key} must be an array of strings"))
        })
        .collect()
}

fn join_prefixed<'a>(ids: impl IntoIterator<Item = &'a str>) -> String {
    ids.into_iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::{TaskData, TaskPatch, TaskStatus, TaskStore, TaskToolsContext};
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn task_create_and_update_respect_the_serialized_read_limit() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let store = TaskStore::new(home.path(), "task-write-limit");
        // Measure the on-disk overhead using another single-digit task ID.
        let first = store.create(&TaskData::default())?;
        let overhead = std::fs::metadata(store.task_path(&first))?.len();
        let mut task = TaskData {
            description: "x".repeat((super::MAX_TASK_DOCUMENT_BYTES - overhead).try_into()?),
            ..TaskData::default()
        };
        let id = store.create(&task)?;
        let size = std::fs::metadata(store.task_path(&id))?.len();
        assert_eq!(size, super::MAX_TASK_DOCUMENT_BYTES);

        let input = serde_json::json!({"taskId": id, "subject": "x"});
        let error = super::update(&store, &input, &super::TaskToolsContext::default()).unwrap_err();
        assert!(error.to_string().contains("size limit"), "{error:#}");
        assert!(store.get(&id).is_some_and(|(_, current)| current == task));

        task.subject.push('x');
        assert!(store.create(&task).is_err());
        assert_eq!(store.create(&TaskData::default())?, "3");
        Ok(())
    }

    #[test]
    fn dependency_size_limit_checks_both_ends_before_writing() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let store = TaskStore::new(home.path(), "dependency-write-limit");
        let context = super::TaskToolsContext::default();
        let small = store.create(&TaskData::default())?;
        let before_small = std::fs::read(store.task_path(&small))?;
        let full = store.create(&TaskData {
            description: "x".repeat(super::MAX_TASK_DOCUMENT_BYTES as usize - before_small.len()),
            ..TaskData::default()
        })?;
        let before_full = std::fs::read(store.task_path(&full))?;
        assert_eq!(before_full.len() as u64, super::MAX_TASK_DOCUMENT_BYTES);

        // Both tool spellings can put the full document first or second.
        for input in [
            serde_json::json!({"taskId": small, "addBlocks": [full]}),
            serde_json::json!({"taskId": full, "addBlockedBy": [small]}),
            serde_json::json!({"taskId": full, "addBlocks": [small]}),
            serde_json::json!({"taskId": small, "addBlockedBy": [full]}),
        ] {
            let error = super::update(&store, &input, &context).unwrap_err();
            assert!(
                error.root_cause().to_string().contains("size limit"),
                "{error:#}"
            );
            assert!(std::fs::read(store.task_path(&small))? == before_small);
            assert!(std::fs::read(store.task_path(&full))? == before_full);
        }

        let retry =
            serde_json::json!({"taskId": full, "description": "short", "addBlockedBy": [small]});
        assert!(super::update(&store, &retry, &context)?.contains("blockedBy"));
        assert!(!super::update(&store, &retry, &context)?.contains("blockedBy"));
        assert_eq!(store.get(&small).unwrap().1.blocks, [full.as_str()]);
        assert_eq!(store.get(&full).unwrap().1.blocked_by, [small]);
        Ok(())
    }

    #[test]
    fn dependency_and_concurrent_update_compete_for_the_same_space() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let store = TaskStore::new(home.path(), "concurrent-dependency-limit");
        let from = store.create(&TaskData::default())?;
        let to = store.create(&TaskData::default())?;
        let overhead = std::fs::metadata(store.task_path(&to))?.len();
        let fill = TaskPatch {
            description: Some("x".repeat((super::MAX_TASK_DOCUMENT_BYTES - overhead).try_into()?)),
            ..TaskPatch::default()
        };
        let start = std::sync::Barrier::new(2);
        let (edge, update) = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                start.wait();
                store.update(&to, &fill)
            });
            start.wait();
            (store.block(&from, &to), worker.join().unwrap())
        });
        // Either writer may win. The other must see the winner's committed data.
        let target = store.get(&to).unwrap().1;
        let error = match (edge, update) {
            (Ok(true), Err(error)) => {
                assert_eq!(target.blocked_by, [from]);
                assert!(target.description.is_empty());
                error
            }
            (Err(error), Ok(true)) => {
                assert!(target.blocked_by.is_empty());
                assert!(Some(target.description) == fill.description);
                error
            }
            results => panic!("expected exactly one successful writer, got {results:?}"),
        };
        assert!(error.to_string().contains("size limit"), "{error:#}");
        assert_dependency_graph_is_reciprocal(&store);
        Ok(())
    }

    #[test]
    fn self_dependency_checks_the_combined_document() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let store = TaskStore::new(home.path(), "self-dependency-limit");
        let first = store.create(&TaskData::default())?;
        let second = store.create(&TaskData::default())?;
        assert!(store.block(&first, &second)?);
        // Leave exactly enough room for blocks alone, but not blockedBy too.
        let overhead = std::fs::metadata(store.task_path(&first))?.len();
        let id = store.create(&TaskData {
            description: "x".repeat((super::MAX_TASK_DOCUMENT_BYTES - overhead).try_into()?),
            ..TaskData::default()
        })?;
        let before = std::fs::read(store.task_path(&id))?;
        let error = store.block(&id, &id).unwrap_err();
        assert!(error.to_string().contains("size limit"), "{error:#}");
        assert!(std::fs::read(store.task_path(&id))? == before);
        assert!(store.block(&first, &first)?);
        assert_eq!(store.get(&first).unwrap().1.blocked_by, [first]);
        assert_dependency_graph_is_reciprocal(&store);
        Ok(())
    }

    fn assert_dependency_graph_is_reciprocal(store: &TaskStore) {
        let tasks = store.list();
        let by_id = tasks
            .iter()
            .map(|(id, task)| (id.as_str(), task))
            .collect::<std::collections::HashMap<_, _>>();

        for (id, task) in &tasks {
            let outgoing = task.blocks.iter().collect::<HashSet<_>>();
            assert_eq!(
                outgoing.len(),
                task.blocks.len(),
                "duplicate outgoing edge for task #{id}"
            );
            let incoming = task.blocked_by.iter().collect::<HashSet<_>>();
            assert_eq!(
                incoming.len(),
                task.blocked_by.len(),
                "duplicate incoming edge for task #{id}"
            );

            for blocked_id in &task.blocks {
                let blocked = by_id.get(blocked_id.as_str()).unwrap_or_else(|| {
                    panic!("task #{id} references missing blocked task #{blocked_id}")
                });
                assert!(
                    blocked.blocked_by.iter().any(|candidate| candidate == id),
                    "task #{id} blocks #{blocked_id}, but the reverse edge is missing"
                );
            }

            for blocker_id in &task.blocked_by {
                let blocker = by_id.get(blocker_id.as_str()).unwrap_or_else(|| {
                    panic!("task #{id} references missing blocker task #{blocker_id}")
                });
                assert!(
                    blocker.blocks.iter().any(|candidate| candidate == id),
                    "task #{id} is blocked by #{blocker_id}, but the reverse edge is missing"
                );
            }
        }
    }

    #[test]
    fn dependency_graph_mutation_sequence_stays_reciprocal_across_reopens() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let list_id = "dependency-sequence";
        let initial = TaskStore::new(home.path(), list_id);
        let task = TaskData {
            subject: "Graph node".to_owned(),
            ..TaskData::default()
        };
        let ids = (0..4)
            .map(|_| initial.create(&task))
            .collect::<anyhow::Result<Vec<_>>>()?;

        let operations = [
            (0, 1),
            (0, 2),
            (1, 3),
            (2, 3),
            (0, 1), // Repeating an edge must remain idempotent.
            (3, 0),
            (1, 2),
        ];
        for (from, to) in operations {
            let store = TaskStore::new(home.path(), list_id);
            assert!(store.block(&ids[from], &ids[to])?);
            drop(store);

            let reopened = TaskStore::new(home.path(), list_id);
            assert_dependency_graph_is_reciprocal(&reopened);
        }

        let before_delete = TaskStore::new(home.path(), list_id);
        assert!(before_delete.delete(&ids[1])?);
        drop(before_delete);

        let reopened = TaskStore::new(home.path(), list_id);
        assert!(reopened.get(&ids[1]).is_none());
        assert_dependency_graph_is_reciprocal(&reopened);
        Ok(())
    }

    #[test]
    fn task_get_and_list_track_open_blockers_across_reopen() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let store = TaskStore::new(home.path(), "effective-dependencies");
        let hidden = TaskData {
            status: TaskStatus::Completed,
            metadata: Some(serde_json::from_value(json!({"_internal": true}))?),
            ..TaskData::default()
        };
        store.create(&hidden)?;
        assert_eq!(super::list(&store, &json!({}))?, "No tasks found");
        store.create(&TaskData::default())?;
        store.create(&TaskData::default())?;
        assert!(store.block("1", "3")?);
        assert!(store.block("2", "3")?);
        let query = json!({"taskId": "3"});
        let context = TaskToolsContext::default();
        for (status, visible) in [
            ("in_progress", true),
            ("completed", false),
            ("pending", true),
        ] {
            super::update(&store, &json!({"taskId": "2", "status": status}), &context)?;
            let detail = super::get(&store, &query)?;
            let list = super::list(&store, &json!({}))?;
            assert_eq!(detail.contains("Blocked by: #2"), visible, "{detail}");
            assert_eq!(list.contains("[blocked by #2]"), visible, "{list}");
            assert!(!detail.contains("#1") && !list.contains("#1"));
            assert_eq!(store.get("3").unwrap().1.blocked_by, ["1", "2"]);
        }
        Ok(())
    }

    #[test]
    fn task_update_waits_for_blocker_before_assignment_and_notifies_once() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let store = TaskStore::new(home.path(), "blocked-assignment");
        let team = super::super::team::TeamStore::new(home.path());
        let context = TaskToolsContext {
            agent_name: Some("worker".into()),
            swarms_enabled: Some(true),
            ..TaskToolsContext::default()
        };
        store.create(&TaskData::default())?;
        store.create(&TaskData::default())?;
        assert!(store.block("1", "2")?);
        let before = store.get("2").unwrap().1;
        let start = json!({"taskId": "2", "status": "in_progress"});
        for input in [
            json!({"taskId": "2", "owner": "worker"}),
            json!({"taskId": "2", "status": "in_progress", "owner": "worker", "subject": "early"}),
            start.clone(),
        ] {
            let result = super::update(&store, &input, &context)?;
            assert!(result.contains("blocked by #1"), "{result}");
            assert_eq!(store.get("2").unwrap().1, before);
            assert!(!team.inbox_path("worker", store.list_id()).exists());
        }
        let complete = json!({"taskId": "1", "status": "completed"});
        super::update(&store, &complete, &context)?;
        for _ in 0..2 {
            super::update(&store, &start, &context)?;
            let task = store.get("2").unwrap().1;
            assert_eq!(task.status, TaskStatus::InProgress);
            assert_eq!(task.owner.as_deref(), Some("worker"));
            assert_eq!(team.read_mailbox("worker", store.list_id()).len(), 1);
        }
        Ok(())
    }

    #[test]
    fn task_update_checks_incoming_edges_before_committing_any_fields() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let store = TaskStore::new(home.path(), "claim-with-edge");
        let context = TaskToolsContext::default();
        store.create(&TaskData::default())?;
        store.create(&TaskData::default())?;
        for input in [
            json!({"taskId": "2", "owner": "early", "addBlockedBy": ["1"]}),
            json!({"taskId": "2", "status": "in_progress", "addBlocks": ["2"]}),
        ] {
            let result = super::update(&store, &input, &context)?;
            assert!(result.contains("blocked by"), "{result}");
            assert_eq!(store.get("1").unwrap().1, TaskData::default());
            assert_eq!(store.get("2").unwrap().1, TaskData::default());
        }
        let outgoing = json!({"taskId": "1", "status": "in_progress", "addBlocks": ["2"]});
        super::update(&store, &outgoing, &context)?;
        assert_eq!(store.get("1").unwrap().1.status, TaskStatus::InProgress);
        let edit = json!({"taskId": "2", "description": "waiting"});
        super::update(&store, &edit, &context)?;
        let waiting = store.get("2").unwrap().1;
        assert_eq!(waiting.blocked_by, ["1"]);
        assert_eq!(waiting.description, "waiting");
        let done = json!({"taskId": "1", "status": "completed"});
        super::update(&store, &done, &context)?;
        let reopen = json!({"taskId": "1", "status": "in_progress", "addBlockedBy": ["1"]});
        assert!(super::update(&store, &reopen, &context)?.contains("blocked by #1"));
        assert_eq!(store.get("1").unwrap().1.status, TaskStatus::Completed);
        Ok(())
    }

    #[test]
    fn claim_rejects_unresolved_blockers_then_allows_pending_task() -> anyhow::Result<()> {
        for check_agent_busy in [false, true] {
            let home = tempfile::tempdir()?;
            let store = TaskStore::new(home.path(), "claim-blocked");
            let task = TaskData {
                subject: "Waiting task".to_owned(),
                ..TaskData::default()
            };
            let blocker = TaskData {
                subject: "Blocking task".to_owned(),
                ..TaskData::default()
            };
            let blocker_id = store.create(&blocker)?;
            let task_id = store.create(&task)?;
            assert!(store.block(&blocker_id, &task_id)?);

            let rejected = store.claim_task(&task_id, "worker", check_agent_busy);
            assert!(!rejected.success);
            assert_eq!(rejected.reason, Some("blocked"));
            assert_eq!(
                rejected.blocked_by_tasks.as_deref(),
                Some(std::slice::from_ref(&blocker_id))
            );
            assert_eq!(store.get(&task_id).unwrap().1.owner, None);

            store.update(
                &blocker_id,
                &TaskPatch {
                    status: Some(TaskStatus::Completed),
                    ..TaskPatch::default()
                },
            )?;
            let claimed = store.claim_task(&task_id, "worker", check_agent_busy);
            assert!(claimed.success);
            assert_eq!(claimed.reason, None);
            assert_eq!(claimed.task.unwrap().owner.as_deref(), Some("worker"));
        }
        Ok(())
    }

    #[test]
    fn reset_clears_tasks_and_preserves_high_water_mark() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let store = TaskStore::new(home.path(), "reset-test");
        let task = TaskData {
            subject: "Synthetic task".to_owned(),
            ..TaskData::default()
        };
        assert_eq!(store.create(&task)?, "1");
        assert_eq!(store.create(&task)?, "2");
        assert_eq!(store.list().len(), 2);

        store.reset()?;
        let reopened = TaskStore::new(home.path(), store.list_id());
        assert!(reopened.list().is_empty());
        assert_eq!(reopened.read_high_water_mark()?, 2);

        reopened.reset()?;
        assert_eq!(reopened.create(&task)?, "3");
        assert_eq!(reopened.list(), vec![("3".to_owned(), task)]);
        Ok(())
    }
}
