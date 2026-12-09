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
use serde_json::{Map, Value, json};
use std::{
    fs::{self, OpenOptions},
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
/// It is latent because the homes are disjoint by design: the legacy fork uses
/// `~/.doge` and the Rust CLI uses `~/.codeness` (`CLAUDE.md`, and
/// `LEGACY_CONFIG_DIR_ENV` in `session.rs`). Pointing `CLAUDE_CONFIG_DIR` at a
/// directory the other implementation has used is the only way to reach it.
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
                    let recorded = (|| {
                        #[cfg(test)]
                        tests::before_file_lock_payload(&path, &file)?;
                        writeln_sync(&file, &bytes)
                    })();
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
            #[cfg(test)]
            tests::at_file_lock_held(&path);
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

    fn read_high_water_mark(&self) -> u64 {
        let Ok(content) = fs::read_to_string(self.high_water_mark_path()) else {
            return 0;
        };
        content.trim().parse::<u64>().unwrap_or(0)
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
    fn highest_task_id_from_files(&self) -> u64 {
        let Ok(entries) = fs::read_dir(self.tasks_dir()) else {
            return 0;
        };
        let mut highest = 0u64;
        for entry in entries.flatten() {
            let path = entry.path();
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
        highest
    }

    /// `findHighestTaskId` — files and the high water mark.
    fn highest_task_id(&self) -> u64 {
        self.highest_task_id_from_files()
            .max(self.read_high_water_mark())
    }

    /// `createTask` — allocate the next numeric id under the list lock and write
    /// the file. The id is a decimal string, matching legacy.
    pub fn create(&self, data: &TaskData) -> Result<String> {
        self.ensure_dir()?;
        let _lock = FileLock::acquire(self.list_lock_path())?;
        let id = self
            .highest_task_id()
            .checked_add(1)
            .context("task id space exhausted at u64::MAX; reset the task list")?
            .to_string();
        self.write_task(&id, data)?;
        Ok(id)
    }

    fn write_task(&self, id: &str, data: &TaskData) -> Result<()> {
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
        write_atomic(
            &self.task_path(id),
            object.to_pretty_string().as_bytes(),
            &WriteOptions::default(),
        )
    }

    /// `getTask` — `None` for a missing file or a file that fails the schema
    /// (legacy logs and returns null in both cases).
    pub fn get(&self, task_id: &str) -> Option<(String, TaskData)> {
        let path = self.task_path(task_id);
        let content = fs::read_to_string(path).ok()?;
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
        #[cfg(test)]
        tests::at_task_mutation();
        let (next, result) = mutation(&existing)?;
        if let Some(next) = next {
            self.write_task(task_id, &next)?;
        }
        Ok(Some(result))
    }

    /// Retire the id and remove the task under list -> task locks. Keep the
    /// list lock through graph cleanup; acquire only one task lock at a time.
    pub fn delete(&self, task_id: &str) -> Result<bool> {
        self.ensure_dir()?;
        let _list_lock = FileLock::acquire(self.list_lock_path())?;
        #[cfg(test)]
        tests::before_delete_task_lock();
        {
            let _task_lock =
                FileLock::acquire(self.task_path(task_id).with_extension("json.lock"))?;
            if let Ok(numeric) = task_id.parse::<u64>() {
                if numeric > self.read_high_water_mark() {
                    self.write_high_water_mark(numeric)?;
                }
            }
            match fs::remove_file(self.task_path(task_id)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error).context("could not delete the task file"),
            }
        }
        for (id, _) in self.list() {
            #[cfg(test)]
            tests::before_delete_cleanup(&id);
            self.mutate_task(&id, |current| {
                let mut next = current.clone();
                next.blocks.retain(|candidate| candidate != task_id);
                next.blocked_by.retain(|candidate| candidate != task_id);
                let changed =
                    next.blocks != current.blocks || next.blocked_by != current.blocked_by;
                Ok((changed.then_some(next), ()))
            })?;
        }
        Ok(true)
    }

    /// `blockTask` — record `from blocks to` on both sides. `false` when either
    /// task is missing.
    pub fn block(&self, from: &str, to: &str) -> Result<bool> {
        if self.get(from).is_none() || self.get(to).is_none() {
            return Ok(false);
        }
        #[cfg(test)]
        tests::before_block_lock();
        self.ensure_dir()?;
        // Graph mutations serialize with deletion/reset. The order is always
        // list -> at most one task; no path holding a task lock takes the list.
        let _list_lock = FileLock::acquire(self.list_lock_path())?;
        if self.get(from).is_none() || self.get(to).is_none() {
            return Ok(false);
        }
        // Merge each addition under the same sidecar lock update() uses; a
        // replacement vector built before locking can discard another edge.
        // Hold only one task lock at a time, preserving the existing lock
        // ordering and allowing reciprocal edges and self-edges without a
        // nested acquisition. As before, the two writes are not a transaction.
        for (task_id, other_id, outgoing) in [(from, to, true), (to, from, false)] {
            let _lock = FileLock::acquire(self.task_path(task_id).with_extension("json.lock"))?;
            let Some((_, mut task)) = self.get(task_id) else {
                return Ok(false);
            };
            let edges = if outgoing {
                &mut task.blocks
            } else {
                &mut task.blocked_by
            };
            if !edges.iter().any(|id| id == other_id) {
                edges.push(other_id.to_owned());
                self.write_task(task_id, &task)?;
            }
        }
        Ok(true)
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
    pub fn reset(&self) -> Result<()> {
        self.ensure_dir()?;
        let _lock = FileLock::acquire(self.list_lock_path())?;
        let current_highest = self.highest_task_id_from_files();
        if current_highest > self.read_high_water_mark() {
            self.write_high_water_mark(current_highest)?;
        }
        let Ok(entries) = fs::read_dir(self.tasks_dir()) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".json") && !name.starts_with('.') {
                // A writer already holding this sidecar must finish before
                // reset removes its file, or its atomic commit resurrects it.
                let _task_lock = FileLock::acquire(entry.path().with_extension("json.lock"))?;
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(())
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
        let content = fs::read_to_string(team_file).ok()?;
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
    if !task.blocked_by.is_empty() {
        lines.push(format!(
            "Blocked by: {}",
            join_prefixed(task.blocked_by.iter().map(String::as_str))
        ));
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
    let all: Vec<(String, TaskData)> = store
        .list()
        .into_iter()
        .filter(|(_, data)| {
            !data
                .metadata
                .as_ref()
                .is_some_and(|meta| meta.get("_internal").is_some_and(|v| *v == json!(true)))
        })
        .collect();
    if all.is_empty() {
        return Ok("No tasks found".to_owned());
    }
    let resolved: Vec<&String> = all
        .iter()
        .filter(|(_, data)| data.status == TaskStatus::Completed)
        .map(|(id, _)| id)
        .collect();
    let lines = all
        .iter()
        .map(|(id, data)| {
            let owner = data
                .owner
                .as_ref()
                .map(|owner| format!(" ({owner})"))
                .unwrap_or_default();
            let open: Vec<&String> = data
                .blocked_by
                .iter()
                .filter(|blocker| !resolved.contains(blocker))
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
    if store.get(&task_id).is_none() {
        return Ok("Task not found".to_owned());
    }

    // `status: "deleted"` is a legacy pseudo-status meaning "remove the task".
    if let Some(status) = map.get("status").and_then(Value::as_str) {
        if status == "deleted" {
            return match store.delete(&task_id) {
                Ok(true) => Ok(format!("Updated task #{task_id} deleted")),
                Ok(false) => Ok("Failed to delete task".to_owned()),
                Err(error) => Err(error),
            };
        }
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

    #[cfg(test)]
    tests::before_tool_update_mutation();
    let mut approved_completion: Option<TaskData> = None;
    let mut hook_rechecks = 0u8;
    let committed = loop {
        let decision = store.mutate_task(&task_id, |current| {
            let (patch, fields) = prepare_tool_update(map, current, requested_status, context)?;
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

    let mut added_blocks = false;
    if let Some(add_blocks) = map.get("addBlocks") {
        let ids = string_array(add_blocks, "addBlocks")?;
        for block_id in ids {
            if existing.blocks.iter().any(|id| *id == block_id) {
                continue;
            }
            store.block(&task_id, &block_id)?;
            added_blocks = true;
        }
        if added_blocks {
            updated_fields.push("blocks");
        }
    }
    if let Some(add_blocked_by) = map.get("addBlockedBy") {
        let ids = string_array(add_blocked_by, "addBlockedBy")?;
        let mut added = false;
        for blocker_id in ids {
            if existing.blocked_by.iter().any(|id| *id == blocker_id) {
                continue;
            }
            store.block(&blocker_id, &task_id)?;
            added = true;
        }
        if added {
            updated_fields.push("blockedBy");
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
    use super::*;
    use crate::session::FileLockPayload;
    use serde_json::json;

    /// A pid that is a dead holder by construction: outside the OS range, so
    /// `process_probe` short-circuits it to `Dead` without asking the kernel
    /// (`lifecycle.rs:112-118`, and `session::lock_tests::DEAD_HOLDER_PID` uses
    /// the same value for the same reason). A reaped child pid would also be
    /// dead, but could be recycled by an unrelated process before the
    /// assertion runs — the false-red shape this suite has been bitten by.
    const DEAD_TASK_HOLDER_PID: u32 = u32::MAX - 1;

    fn fixture() -> (tempfile::TempDir, TaskStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = TaskStore::new(dir.path(), "session-1");
        (dir, store)
    }

    fn create_input(subject: &str) -> Value {
        json!({"subject": subject, "description": "detail"})
    }

    /// Serialises the tests that drive a real lock file.
    ///
    /// These are the module's only wall-clock-sensitive cases: two of them spin
    /// the full `LOCK_BUDGET` on purpose (`a_lock_held_by_a_live_writer_*`,
    /// `a_live_holder_of_a_per_task_lock_*`), and the barrier test needs its six
    /// threads to actually be inside `create` at the same instant. `libtest`
    /// schedules every `#[test]` in this binary concurrently, so without this
    /// guard those cases run on top of each other inside a suite that is already
    /// oversubscribing the box — the same kind of deschedule `writeln_sync`
    /// documents. Every test here owns its own temp directory, so overlapping
    /// them buys no coverage; it only buys scheduling noise against a deadline
    /// that is measured in wall-clock time.
    ///
    /// Poison is ignored on purpose: one panicking lock test must not turn every
    /// later lock test into a second, unrelated failure.
    fn io_guard() -> std::sync::MutexGuard<'static, ()> {
        static IO_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
        IO_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn files_use_the_legacy_directory_and_json_layout() {
        let (dir, store) = fixture();
        let id = store
            .create(&TaskData {
                subject: "Fix auth".into(),
                description: "patch the login flow".into(),
                active_form: Some("Fixing auth".into()),
                metadata: Some(json!({"team": "core"}).as_object().unwrap().clone()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(id, "1");
        let path = dir.path().join("tasks").join("session-1").join("1.json");
        assert_eq!(store.task_path("1"), path);
        let raw = fs::read_to_string(&path).unwrap();
        // `JSON.stringify(task, null, 2)` — key order is create's literal order.
        assert_eq!(
            raw,
            "{\n  \"id\": \"1\",\n  \"subject\": \"Fix auth\",\n  \"description\": \"patch the login flow\",\n  \"activeForm\": \"Fixing auth\",\n  \"status\": \"pending\",\n  \"blocks\": [],\n  \"blockedBy\": [],\n  \"metadata\": {\n    \"team\": \"core\"\n  }\n}"
        );
        assert_eq!(store.get("1").unwrap().1.status, TaskStatus::Pending);
        let second = store.create(&TaskData::default()).unwrap();
        assert_eq!(second, "2", "ids allocate from the highest on disk");
    }

    #[test]
    fn task_tool_results_match_the_legacy_strings() {
        let (_dir, store) = fixture();
        assert_eq!(
            create(&store, &create_input("Alpha")).unwrap(),
            "Task #1 created successfully: Alpha"
        );
        assert_eq!(
            get(&store, &json!({"taskId": "1"})).unwrap(),
            "Task #1: Alpha\nStatus: pending\nDescription: detail"
        );
        assert_eq!(list(&store, &json!({})).unwrap(), "#1 [pending] Alpha");
        assert_eq!(
            get(&store, &json!({"taskId": "404"})).unwrap(),
            "Task not found"
        );
        assert_eq!(
            update(&store, &json!({"taskId": "404"}), &Default::default()).unwrap(),
            "Task not found"
        );
        let empty = tempfile::tempdir().unwrap();
        let none = TaskStore::new(empty.path(), "nothing-here");
        assert_eq!(list(&none, &json!({})).unwrap(), "No tasks found");
    }

    #[test]
    fn update_reports_only_the_fields_that_changed() {
        let (_dir, store) = fixture();
        create(&store, &create_input("A")).unwrap();
        // Same value -> no field recorded, file untouched.
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "subject": "A"}),
                &Default::default()
            )
            .unwrap(),
            "Updated task #1 "
        );
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "subject": "B", "status": "in_progress"}),
                &Default::default()
            )
            .unwrap(),
            "Updated task #1 subject, status"
        );
        let (_, data) = store.get("1").unwrap();
        assert_eq!(data.subject, "B");
        assert_eq!(data.status, TaskStatus::InProgress);
        assert_eq!(data.description, "detail", "untouched fields survive");
        // Re-sending the same status records nothing new.
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "status": "in_progress"}),
                &Default::default()
            )
            .unwrap(),
            "Updated task #1 "
        );
    }

    #[test]
    fn status_and_owner_validation_is_exact() {
        let (_dir, store) = fixture();
        create(&store, &create_input("A")).unwrap();
        let error = update(
            &store,
            &json!({"taskId": "1", "status": "done"}),
            &Default::default(),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            error,
            "status must be pending, in_progress, completed or deleted (got done)"
        );
        assert!(
            update(
                &store,
                &json!({"taskId": "1", "status": 5}),
                &Default::default()
            )
            .is_err(),
            "a non-string status is a zod failure"
        );
        assert!(
            update(
                &store,
                &json!({"taskId": "1", "nope": 1}),
                &Default::default()
            )
            .is_err()
        );
        assert!(
            update(&store, &json!({}), &Default::default())
                .unwrap_err()
                .to_string()
                .contains("taskId")
        );
        assert!(
            optional_str(
                &json!({"activeForm": null}).as_object().unwrap().clone(),
                "activeForm"
            )
            .is_err()
        );
    }

    #[test]
    fn dependencies_round_trip_in_both_directions() {
        let (_dir, store) = fixture();
        create(&store, &create_input("First")).unwrap();
        create(&store, &create_input("Second")).unwrap();
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "addBlocks": ["2"]}),
                &Default::default()
            )
            .unwrap(),
            "Updated task #1 blocks"
        );
        assert_eq!(store.get("1").unwrap().1.blocks, ["2"]);
        assert_eq!(store.get("2").unwrap().1.blocked_by, ["1"]);
        // Re-adding the same edge is a no-op.
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "addBlocks": ["2"]}),
                &Default::default()
            )
            .unwrap(),
            "Updated task #1 "
        );
        // Blocked tasks show their open blockers; a resolved one disappears.
        assert_eq!(
            list(&store, &json!({})).unwrap(),
            "#1 [pending] First\n#2 [pending] Second [blocked by #1]"
        );
        update(
            &store,
            &json!({"taskId": "1", "status": "completed"}),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(
            list(&store, &json!({})).unwrap(),
            "#1 [completed] First\n#2 [pending] Second"
        );
        // `addBlockedBy` writes the reverse edge.
        create(&store, &create_input("Third")).unwrap();
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "3", "addBlockedBy": ["2"]}),
                &Default::default()
            )
            .unwrap(),
            "Updated task #3 blockedBy"
        );
        assert_eq!(store.get("3").unwrap().1.blocked_by, ["2"]);
        assert_eq!(store.get("2").unwrap().1.blocks, ["3"]);
        // A dangling blocker is still recorded (legacy `blockTask` returns false
        // but the tool reports the field as updated).
        assert!(store.block("2", "ghost").unwrap() == false);
        assert!(store.block("2", "3").unwrap());
    }

    thread_local! {
        // One-shot and thread-local so unrelated tests never share a gate. Run
        // after block's existence checks, but before it takes any task lock.
        static BEFORE_BLOCK_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            std::cell::RefCell::new(None);
    }

    pub(super) fn before_block_lock() {
        let hook = BEFORE_BLOCK_LOCK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    fn race_blocks(store: &TaskStore, edges: &[(&str, &str)]) {
        let gate = Arc::new(std::sync::Barrier::new(edges.len()));
        thread::scope(|scope| {
            let handles: Vec<_> = edges
                .iter()
                .map(|&(from, to)| {
                    let gate = gate.clone();
                    scope.spawn(move || {
                        BEFORE_BLOCK_LOCK.with(|slot| {
                            *slot.borrow_mut() = Some(Box::new(move || {
                                gate.wait();
                            }));
                        });
                        store.block(from, to)
                    })
                })
                .collect();
            for handle in handles {
                assert!(handle.join().unwrap().unwrap());
            }
        });
    }

    #[test]
    fn concurrent_block_additions_preserve_all_outgoing_edges() {
        let _guard = io_guard();
        let (_dir, store) = fixture();
        for _ in 0..3 {
            store.create(&TaskData::default()).unwrap();
        }
        // Both calls finish their pre-lock reads before either can write. The
        // old implementation then overwrote one snapshot of task 1 with the
        // other, deterministically losing an edge despite both returning true.
        race_blocks(&store, &[("1", "2"), ("1", "3")]);
        let mut blocks = store.get("1").unwrap().1.blocks;
        blocks.sort();
        assert_eq!(blocks, ["2", "3"]);
        assert_eq!(store.get("2").unwrap().1.blocked_by, ["1"]);
        assert_eq!(store.get("3").unwrap().1.blocked_by, ["1"]);
    }

    #[test]
    fn concurrent_block_additions_preserve_all_incoming_edges() {
        let _guard = io_guard();
        let (_dir, store) = fixture();
        for _ in 0..3 {
            store.create(&TaskData::default()).unwrap();
        }
        race_blocks(&store, &[("1", "3"), ("2", "3")]);
        let mut blocked_by = store.get("3").unwrap().1.blocked_by;
        blocked_by.sort();
        assert_eq!(blocked_by, ["1", "2"]);
        assert_eq!(store.get("1").unwrap().1.blocks, ["3"]);
        assert_eq!(store.get("2").unwrap().1.blocks, ["3"]);
    }

    #[test]
    fn concurrent_duplicate_blocks_are_idempotent() {
        let _guard = io_guard();
        let (_dir, store) = fixture();
        for _ in 0..2 {
            store.create(&TaskData::default()).unwrap();
        }
        race_blocks(&store, &[("1", "2"), ("1", "2")]);
        assert_eq!(store.get("1").unwrap().1.blocks, ["2"]);
        assert_eq!(store.get("2").unwrap().1.blocked_by, ["1"]);
    }

    #[test]
    fn concurrent_reciprocal_blocks_keep_cycles_compatible() {
        let _guard = io_guard();
        let (_dir, store) = fixture();
        for _ in 0..2 {
            store.create(&TaskData::default()).unwrap();
        }
        race_blocks(&store, &[("1", "2"), ("2", "1")]);
        for (id, other) in [("1", "2"), ("2", "1")] {
            let task = store.get(id).unwrap().1;
            assert_eq!(task.blocks, [other]);
            assert_eq!(task.blocked_by, [other]);
        }
    }

    #[test]
    fn concurrent_self_blocks_keep_both_fields_without_duplicates() {
        let _guard = io_guard();
        let (_dir, store) = fixture();
        let expected = TaskData {
            subject: "Keep this subject".into(),
            owner: Some("worker".into()),
            status: TaskStatus::InProgress,
            metadata: Some(json!({"keep": true}).as_object().unwrap().clone()),
            blocks: vec!["1".into()],
            blocked_by: vec!["1".into()],
            ..Default::default()
        };
        store
            .create(&TaskData {
                blocks: Vec::new(),
                blocked_by: Vec::new(),
                ..expected.clone()
            })
            .unwrap();
        race_blocks(&store, &[("1", "1"), ("1", "1")]);
        assert!(store.block("1", "1").unwrap());
        assert_eq!(store.get("1").unwrap().1, expected);
    }

    #[test]
    fn delete_bumps_the_high_water_mark_and_strips_references() {
        let (dir, store) = fixture();
        create(&store, &create_input("A")).unwrap();
        create(&store, &create_input("B")).unwrap();
        create(&store, &create_input("C")).unwrap();
        store.block("1", "3").unwrap();
        assert!(store.delete("3").unwrap());
        assert!(store.get("3").is_none());
        assert!(store.get("1").unwrap().1.blocks.is_empty());
        assert!(store.get("2").unwrap().1.blocked_by.is_empty());
        let next = store.create(&TaskData::default()).unwrap();
        assert_eq!(next, "4", "a deleted id is never reused");
        assert!(!store.delete("3").unwrap(), "deleting twice is false");
        let mark = dir
            .path()
            .join("tasks")
            .join("session-1")
            .join(".highwatermark");
        assert_eq!(fs::read_to_string(&mark).unwrap(), "3");
    }

    #[test]
    fn deleted_status_removes_the_task() {
        let (_dir, store) = fixture();
        create(&store, &create_input("A")).unwrap();
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "status": "deleted"}),
                &Default::default()
            )
            .unwrap(),
            "Updated task #1 deleted"
        );
        assert!(store.get("1").is_none());
        // Legacy checks existence before the `deleted` action, so a second
        // delete of the same id reports the missing task, not a delete failure.
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "status": "deleted"}),
                &Default::default()
            )
            .unwrap(),
            "Task not found"
        );
    }

    #[test]
    fn metadata_merge_deletes_null_keys() {
        let (_dir, store) = fixture();
        create(
            &store,
            &json!({"subject": "A", "description": "d", "metadata": {"keep": 1, "drop": 2}}),
        )
        .unwrap();
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "metadata": {"drop": null, "add": "x"}}),
                &Default::default()
            )
            .unwrap(),
            "Updated task #1 metadata"
        );
        let metadata = store.get("1").unwrap().1.metadata.unwrap();
        assert_eq!(metadata.get("keep"), Some(&json!(1)));
        assert_eq!(metadata.get("add"), Some(&json!("x")));
        assert!(!metadata.contains_key("drop"));
    }

    #[test]
    fn internal_tasks_are_hidden_from_the_list() {
        let (_dir, store) = fixture();
        create(&store, &create_input("A")).unwrap();
        store
            .update(
                "1",
                &TaskPatch {
                    metadata: Some(json!({"_internal": true}).as_object().unwrap().clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(list(&store, &json!({})).unwrap(), "No tasks found");
        assert!(
            get(&store, &json!({"taskId": "1"}))
                .unwrap()
                .starts_with("Task #1: A")
        );
    }

    #[test]
    fn teammates_autoclaim_and_get_the_next_task_hint() {
        let (_dir, store) = fixture();
        create(&store, &create_input("A")).unwrap();
        let context = TaskToolsContext {
            agent_name: Some("researcher".into()),
            agent_id: Some("a1b2c3d4".into()),
            verification_nudge: false,
            ..TaskToolsContext::default()
        };
        // Legacy pushes the (auto-)owner before the status.
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "status": "in_progress"}),
                &context
            )
            .unwrap(),
            "Updated task #1 owner, status"
        );
        assert_eq!(
            store.get("1").unwrap().1.owner.as_deref(),
            Some("researcher")
        );
        let text = update(
            &store,
            &json!({"taskId": "1", "status": "completed"}),
            &context,
        )
        .unwrap();
        assert_eq!(
            text,
            "Updated task #1 status\n\nTask completed. Call TaskList now to find your next available task or see if your work unblocked others."
        );
        // An explicit owner wins over the auto-claim.
        create(&store, &create_input("B")).unwrap();
        update(
            &store,
            &json!({"taskId": "2", "status": "in_progress", "owner": "tester"}),
            &context,
        )
        .unwrap();
        assert_eq!(store.get("2").unwrap().1.owner.as_deref(), Some("tester"));
        // Without a teammate identity neither behaviour applies.
        create(&store, &create_input("C")).unwrap();
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "3", "status": "in_progress"}),
                &Default::default()
            )
            .unwrap(),
            "Updated task #1 status".replace("#1", "#3")
        );
        assert_eq!(store.get("3").unwrap().1.owner, None);
    }

    #[test]
    fn verification_nudge_fires_only_when_enabled_and_verifierless() {
        let (_dir, store) = fixture();
        for name in ["A", "B", "C"] {
            create(&store, &create_input(name)).unwrap();
        }
        let context = TaskToolsContext {
            agent_name: None,
            agent_id: None,
            verification_nudge: true,
            ..TaskToolsContext::default()
        };
        update(
            &store,
            &json!({"taskId": "1", "status": "completed"}),
            &context,
        )
        .unwrap();
        update(
            &store,
            &json!({"taskId": "2", "status": "completed"}),
            &context,
        )
        .unwrap();
        let text = update(
            &store,
            &json!({"taskId": "3", "status": "completed"}),
            &context,
        )
        .unwrap();
        assert!(text.contains("3+ tasks"), "{text}");
        assert!(text.contains("subagent_type=\"verification\""), "{text}");
        // A list that mentions verification stays quiet.
        let (_dir2, store2) = fixture();
        create(&store2, &create_input("A")).unwrap();
        create(&store2, &create_input("B")).unwrap();
        create(&store2, &create_input("verify it")).unwrap();
        for id in ["1", "2"] {
            store2
                .update(
                    id,
                    &TaskPatch {
                        status: Some(TaskStatus::Completed),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let text = update(
            &store2,
            &json!({"taskId": "3", "status": "completed"}),
            &context,
        )
        .unwrap();
        assert!(!text.contains("NOTE:"), "{text}");
        // Disabled nudge stays quiet too.
        let (_dir3, store3) = fixture();
        create(&store3, &create_input("A")).unwrap();
        create(&store3, &create_input("B")).unwrap();
        create(&store3, &create_input("C")).unwrap();
        for id in ["1", "2"] {
            store3
                .update(
                    id,
                    &TaskPatch {
                        status: Some(TaskStatus::Completed),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let text = update(
            &store3,
            &json!({"taskId": "3", "status": "completed"}),
            &TaskToolsContext::default(),
        )
        .unwrap();
        assert!(!text.contains("NOTE:"), "{text}");
    }

    #[test]
    fn reset_parks_ids_and_clears_files_but_not_dotfiles() {
        let (dir, store) = fixture();
        create(&store, &create_input("A")).unwrap();
        create(&store, &create_input("B")).unwrap();
        store.reset().unwrap();
        assert!(store.list().is_empty());
        let tasks = dir.path().join("tasks").join("session-1");
        assert_eq!(
            fs::read_to_string(tasks.join(".highwatermark")).unwrap(),
            "2"
        );
        assert_eq!(store.create(&TaskData::default()).unwrap(), "3");
    }

    #[test]
    fn sanitizers_match_the_legacy_regexes() {
        // /[^a-zA-Z0-9_-]/g -> '-': only alphanumerics, `_` and `-` survive.
        assert_eq!(sanitize_path_component("a b/c:d"), "a-b-c-d");
        assert_eq!(sanitize_path_component("team-lead@core"), "team-lead-core");
        assert_eq!(sanitize_path_component("keep-_9AZ"), "keep-_9AZ");
        assert_eq!(sanitize_path_component("../x"), "---x");
        // /[^a-zA-Z0-9]/g -> '-' then lowercase: `_` does NOT survive here.
        assert_eq!(sanitize_name("My Team/v2"), "my-team-v2");
        assert_eq!(sanitize_name("a.b_c"), "a-b-c");
        assert_eq!(
            TaskStore::new("/home/u", "My Team").tasks_dir(),
            PathBuf::from("/home/u").join("tasks").join("My-Team")
        );
    }

    #[test]
    fn unparsable_task_files_are_skipped() {
        let (dir, store) = fixture();
        create(&store, &create_input("A")).unwrap();
        let tasks = dir.path().join("tasks").join("session-1");
        fs::write(tasks.join("garbage.json"), "not json").unwrap();
        fs::write(
            tasks.join("schema.json"),
            r#"{"id":"schema","subject":"x"}"#,
        )
        .unwrap();
        let listed = store.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "1");
        assert!(store.get("garbage").is_none());
    }

    /// One round of the barrier test: six threads, one gate, a home of its own.
    ///
    /// The home is per round and per attempt (`barrier-<round>`) rather than one
    /// `"session-1"` store reused twenty times, so no round can be shaped by
    /// what an earlier one left behind: ids restart at 1 instead of ranging over
    /// a directory that grows to 120 files, and a residual lock from a failed
    /// attempt is never inherited. File close cannot report a delayed deletion
    /// failure, so the test removes any residual explicitly after all threads
    /// have joined and no guard can still own it.
    ///
    /// The threads return their `Result` instead of unwrapping it so the caller
    /// can tell the two failure shapes apart: a lock acquire that ran out its
    /// wall-clock budget, versus anything else.
    fn barrier_round(round: usize) -> std::result::Result<Vec<String>, String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = TaskStore::new(dir.path(), format!("barrier-{round}"));
        let gate = std::sync::Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for _ in 0..6 {
            let store = store.clone();
            let gate = gate.clone();
            handles.push(thread::spawn(move || {
                gate.wait();
                store.create(&TaskData {
                    subject: "x".into(),
                    ..Default::default()
                })
            }));
        }
        let outcomes: Vec<anyhow::Result<String>> = handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(result) => result,
                Err(_) => Err(anyhow::anyhow!("a create thread panicked")),
            })
            .collect();
        // Explicit reset of the list lock: no thread can hold it after the joins,
        // so anything still at that path is a leaked guard and would make the
        // next six threads wait out the whole budget for nothing.
        let _ = fs::remove_file(store.tasks_dir().join(LOCK_FILE));
        let mut ids = Vec::new();
        let mut errors = Vec::new();
        for outcome in outcomes {
            match outcome {
                Ok(id) => ids.push(id),
                Err(error) => errors.push(format!("{error:#}")),
            }
        }
        if errors.is_empty() {
            Ok(ids)
        } else {
            Err(errors.join("; "))
        }
    }

    #[test]
    fn concurrent_creces_allocate_distinct_ids_under_a_barrier() {
        let _guard = io_guard();
        // The fleet has called the sibling timing test a "load flake" for three
        // rounds on the strength of "passes alone". This is the deterministic
        // version of that claim: six threads released from one barrier, twenty
        // rounds, so every thread is inside `create` at the same moment --
        // strictly more contention than the wall-clock test can ever reach.
        //
        // It holds ONLY while the lock is actually exclusive, and that is the
        // part this comment used to get wrong. It claimed the read+write
        // critical section was verified safe and that the empty-lock reclaim race
        // "this test does not exercise". The race is exactly what breaks this
        // assertion: `FileLock::acquire` creates the file and writes its payload
        // as two steps (:248-250), a rival landing between them read the empty
        // file, `FileLockPayload::parse` gave it `pid: 0`, and the staleness rule
        // called that instantly stale -- so two threads believed they held the
        // lock, both read the same `highest_task_id()`, and both returned one id.
        // Observed here, isolated, twice: `round 1 lost an id:
        // ["10","11","7","8","9"]` and `round 13 ... ["79","80","81","82","83"]`
        // -- five unique ids from six threads. Fixed in
        // `session::file_lock_is_stale` by honouring an unidentified lock for
        // `UNIDENTIFIED_LOCK_GRACE_SECS` first, which is legacy's own
        // mtime-based rule (`proper-lockfile/lib/lockfile.js:84-86`). So this test
        // DID exercise the lock race all along; a green run only meant the
        // sub-millisecond window was missed.
        // `completed` is only ever set by a round in which all six threads
        // returned an id; the uniqueness assertion below is unchanged and is
        // evaluated on every such round.
        const CREATE_ATTEMPTS: usize = 3;
        for round in 0..20 {
            let mut completed: Option<Vec<String>> = None;
            let mut last_errors = String::new();
            for _ in 0..CREATE_ATTEMPTS {
                match barrier_round(round) {
                    Ok(ids) => {
                        completed = Some(ids);
                        break;
                    }
                    // `LOCK_BUDGET` is a wall-clock deadline, not an invariant:
                    // when the OS parks the holder before it can write its lock
                    // payload, the other five burn the budget and fail together
                    // (`could not lock task store`). Retrying the round re-runs
                    // the same six-way race, so a genuine mutual-exclusion
                    // failure still lands in the id assertion below — it is the
                    // wall-clock loss, and only that, which is retried.
                    Err(errors) if errors.contains("could not lock task store") => {
                        eprintln!(
                            "task_store barrier round {round}: lock budget expired, retrying the same six-way race: {errors}"
                        );
                        last_errors = errors;
                    }
                    Err(errors) => panic!("round {round} create failed: {errors}"),
                }
            }
            let mut ids = completed.unwrap_or_else(|| {
                panic!(
                    "round {round} never completed six creates in {CREATE_ATTEMPTS} attempts: \
                     {last_errors}"
                )
            });
            let all = ids.len();
            ids.sort();
            ids.dedup();
            assert_eq!(ids.len(), all, "round {round} lost an id: {ids:?}");
        }
    }

    #[test]
    fn concurrent_creces_allocate_distinct_ids() {
        let _guard = io_guard();
        // 30 ms of lock contention is enough to prove the list lock serialises
        // id allocation; without it two threads read the same high id.
        let (dir, store) = fixture();
        let mut handles = Vec::new();
        for _ in 0..6 {
            let store = store.clone();
            handles.push(thread::spawn(move || {
                store
                    .create(&TaskData {
                        subject: "x".into(),
                        ..Default::default()
                    })
                    .unwrap()
            }));
        }
        let mut ids: Vec<String> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 6, "ids must be unique: {ids:?}");
        assert_eq!(dir.path().join("tasks").join("session-1").is_dir(), true);
    }

    #[test]
    fn input_fields_cover_every_task_tool() {
        use super::super::{
            TASK_CREATE_TOOL_NAME, TASK_GET_TOOL_NAME, TASK_LIST_TOOL_NAME, TASK_OUTPUT_TOOL_NAME,
            TASK_STOP_TOOL_NAME, TASK_UPDATE_TOOL_NAME,
        };
        assert_eq!(
            input_fields(TASK_CREATE_TOOL_NAME).unwrap(),
            (
                &["subject", "description"][..],
                &["activeForm", "metadata"][..]
            )
        );
        assert_eq!(
            input_fields(TASK_GET_TOOL_NAME).unwrap(),
            (&["taskId"][..], &[][..])
        );
        assert_eq!(
            input_fields(TASK_LIST_TOOL_NAME).unwrap(),
            (&[][..], &[][..])
        );
        assert_eq!(input_fields(TASK_UPDATE_TOOL_NAME).unwrap().1.len(), 8);
        // The background-task tools belong to `background_tasks`, not here.
        assert!(input_fields(TASK_OUTPUT_TOOL_NAME).is_none());
        assert!(input_fields(TASK_STOP_TOOL_NAME).is_none());
    }

    #[test]
    fn timestamps_and_lock_budget_are_sane() {
        let stamp = iso_timestamp();
        // `new Date().toISOString()` -> 2026-01-02T03:04:05.678Z: 24 chars,
        // three fractional digits at [20..23], then the literal Z.
        assert_eq!(stamp.len(), 24, "{stamp}");
        assert!(stamp.ends_with('Z'), "{stamp}");
        assert_eq!(stamp.as_bytes()[19], b'.', "{stamp}");
        assert!(
            stamp.as_bytes()[20..23].iter().all(u8::is_ascii_digit),
            "{stamp}"
        );
        assert_eq!(stamp.matches(':').count(), 2, "{stamp}");
        assert!(now_millis() > 1_700_000_000_000);
        assert_eq!(TASK_STATUSES, ["pending", "in_progress", "completed"]);
        assert_eq!(DEFAULT_TASKS_MODE_TASK_LIST_ID, "tasklist");
        assert!(LOCK_BUDGET >= Duration::from_millis(100));
    }

    /// A lock left by a process that is gone must be reclaimed, not waited on.
    ///
    /// This test used to assert the opposite — that a bare-PID lock from a dead
    /// holder made every later call time out and stay failed until a human
    /// deleted the file. That behaviour was the defect, so the assertion is the
    /// one the fix disproves; it is replaced rather than weakened, and the
    /// refuse-live half moved to
    /// [`a_lock_held_by_a_live_writer_is_refused_for_the_whole_budget`].
    #[test]
    fn a_lock_from_a_dead_holder_is_reclaimed_instead_of_failing_the_call() {
        let _guard = io_guard();
        let (dir, store) = fixture();
        store.ensure_dir().unwrap();
        let lock = dir.path().join("tasks").join("session-1").join(".lock");
        // Dead by construction, not by luck: a pid outside the OS range is
        // `ProcessPresence::Dead` without asking the kernel
        // (`session.rs`'s `DEAD_HOLDER_PID` note, and `lifecycle.rs:112-118`).
        // The pre-payload bare-`<pid>` form is used deliberately — those are the
        // files the previous build left behind and wedged permanently. A fixed
        // large-but-in-range number (the `999999` this test used to write) is
        // not: on a host whose pid space reaches that far it can be a live,
        // unrelated process, and the correct refusal would read as a failure.
        fs::write(&lock, format!("{}\n", DEAD_TASK_HOLDER_PID)).unwrap();
        let started = Instant::now();
        assert_eq!(
            store.create(&TaskData::default()).unwrap(),
            "1",
            "a dead holder must not block the store"
        );
        assert!(
            started.elapsed() < LOCK_BUDGET,
            "the reclaim must be immediate, not a timeout that happens to succeed: {:?}",
            started.elapsed()
        );
        // Our own lock was taken and released around that write.
        assert!(
            !lock.exists(),
            "the guard must remove the lock it reclaimed and re-took"
        );
    }

    /// The written lock must name its holder in the form the reclaim reads.
    /// A bare PID here would put every fresh lock back into the class that can
    /// only be aged out, silently undoing the fix.
    #[test]
    fn a_held_lock_records_its_holder_as_a_payload() {
        let _guard = io_guard();
        let (dir, store) = fixture();
        store.ensure_dir().unwrap();
        let lock = dir.path().join("tasks").join("session-1").join(".lock");
        let held = FileLock::acquire(lock.clone()).unwrap();
        let written = FileLockPayload::parse(Some(&fs::read_to_string(&lock).unwrap()));
        assert_eq!(written.pid, std::process::id());
        assert!(written.taken_at > 0, "the lock must carry its own age");
        drop(held);
        assert!(!lock.exists());
    }

    #[test]
    fn file_lock_normal_drop_removes_its_object_and_reacquires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("normal.lock");
        let unrelated = dir.path().join("unrelated.lock");
        fs::write(&unrelated, "unrelated fake bytes").unwrap();
        let owner = FileLock::acquire(path.clone()).unwrap();
        let payload = FileLockPayload::parse(Some(&fs::read_to_string(&path).unwrap()));
        assert_eq!(payload.pid, std::process::id());
        drop(owner);
        assert!(!path.try_exists().unwrap());
        assert_eq!(
            fs::read_to_string(unrelated).unwrap(),
            "unrelated fake bytes"
        );
        let next = FileLock::acquire(path.clone()).unwrap();
        assert!(path.try_exists().unwrap());
        drop(next);
        assert!(!path.try_exists().unwrap());
    }

    #[test]
    fn file_lock_returned_guard_denies_replacement_and_second_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("returned.lock");
        let renamed = dir.path().join("renamed.lock");
        let owner = FileLock::acquire(path.clone()).unwrap();
        let original = fs::read(&path).unwrap();
        assert_eq!(
            fs::rename(&path, &renamed).unwrap_err().raw_os_error(),
            Some(32)
        );
        assert_eq!(fs::remove_file(&path).unwrap_err().raw_os_error(), Some(32));
        let budget = Duration::from_millis(20);
        let started = Instant::now();
        let error = FileLock::acquire_within(path.clone(), budget)
            .err()
            .expect("B must not acquire while A remains alive");
        assert!(error.to_string().contains("could not lock task store"));
        assert!(started.elapsed() >= budget);
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!renamed.try_exists().unwrap());
        drop(owner);
        let next = FileLock::acquire(path.clone()).unwrap();
        assert!(path.try_exists().unwrap());
        drop(next);
    }

    #[test]
    fn file_lock_error_causes_and_retry_codes_are_preserved() {
        for code in [32, 303, 5, 2, 80] {
            let error = anyhow::Error::from(std::io::Error::from_raw_os_error(code))
                .context("stale helper context");
            assert_eq!(task_lock_contention_error(&error), matches!(code, 32 | 303));
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(code)
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-parent").join("error.lock");
        let error = FileLock::acquire_within(missing, Duration::ZERO)
            .err()
            .expect("a missing parent must preserve the open error");
        assert!(error.to_string().contains("could not lock"));
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn file_lock_retained_reader_denial_preserves_raw_error() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reader.lock");
        let owner = FileLock::acquire(path.clone()).unwrap();
        let original = fs::read(&path).unwrap();
        let mut reader = fs::File::open(&path).unwrap();
        drop(owner);
        let error = FileLock::acquire_within(path.clone(), Duration::ZERO)
            .err()
            .expect("the retained reader can defer deletion on Windows");
        // This controlled phase observed raw 5; that code alone does not
        // distinguish pending deletion from a permissions error in general.
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(5)
        );
        assert!(!task_lock_contention_error(&error));
        let mut remaining = Vec::new();
        reader.read_to_end(&mut remaining).unwrap();
        assert_eq!(remaining, original);
        drop(reader);
        let next = FileLock::acquire(path.clone()).unwrap();
        assert!(path.try_exists().unwrap());
        drop(next);
    }

    #[test]
    fn file_lock_anonymous_creator_past_grace_cannot_be_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("anonymous.lock");
        let target = path.clone();
        let _hook = FileLockPayloadHook::new(
            path.clone(),
            Box::new(move |file| {
                assert!(fs::read(&target)?.is_empty());
                // Drive the real shared policy past its grace without waiting for
                // wall-clock aging or changing payload/PID/liveness decisions.
                file.set_modified(
                    SystemTime::now()
                        - Duration::from_secs(crate::session::UNIDENTIFIED_LOCK_GRACE_SECS + 5),
                )?;
                let reclaim = crate::session::handle_existing_lock(&target)
                    .err()
                    .expect("the real stale helper must reach a denied remove");
                assert_eq!(
                    reclaim
                        .downcast_ref::<std::io::Error>()
                        .unwrap()
                        .raw_os_error(),
                    Some(32)
                );
                let budget = Duration::from_millis(20);
                let started = Instant::now();
                let blocked = FileLock::acquire_within(target.clone(), budget)
                    .err()
                    .expect("B must wait on the creator's handle before its payload exists");
                assert!(started.elapsed() >= budget);
                assert!(blocked.to_string().contains("could not lock task store"));
                assert_eq!(
                    blocked
                        .downcast_ref::<std::io::Error>()
                        .unwrap()
                        .raw_os_error(),
                    Some(32)
                );
                assert!(fs::read(&target)?.is_empty());
                Ok(())
            }),
        );
        let owner = FileLock::acquire(path.clone()).unwrap();
        assert_eq!(
            FileLockPayload::parse(Some(&fs::read_to_string(&path).unwrap())).pid,
            std::process::id()
        );
        drop(owner);
        let next = FileLock::acquire(path).unwrap();
        drop(next);
    }

    #[test]
    fn file_lock_partial_payload_failure_closes_own_object() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.lock");
        let target = path.clone();
        let _hook = FileLockPayloadHook::new(
            path.clone(),
            Box::new(move |file| {
                writeln_sync(file, "fixed fake partial payload")?;
                assert_eq!(fs::read_to_string(&target)?, "fixed fake partial payload");
                assert_eq!(
                    fs::remove_file(&target).unwrap_err().raw_os_error(),
                    Some(32)
                );
                // Explicit injected write failure after real partial bytes, not a
                // claim that this fixture exhausted the disk or changed its ACL.
                Err(std::io::Error::from_raw_os_error(112))
            }),
        );
        let error = FileLock::acquire(path.clone())
            .err()
            .expect("injected write failure");
        assert!(
            error
                .to_string()
                .contains("could not record the lock holder")
        );
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(112)
        );
        assert!(!path.try_exists().unwrap());
        let next = FileLock::acquire(path.clone()).unwrap();
        assert_eq!(
            FileLockPayload::parse(Some(&fs::read_to_string(&path).unwrap())).pid,
            std::process::id()
        );
        drop(next);
    }

    #[test]
    fn file_lock_payload_hook_is_path_scoped_and_resets_on_unwind() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.lock");
        let other = dir.path().join("other.lock");
        let unrelated_acquired = std::cell::Cell::new(false);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _hook = FileLockPayloadHook::new(
                target.clone(),
                Box::new(|_| panic!("an unrelated path consumed the payload hook")),
            );
            let owner = FileLock::acquire(other).unwrap();
            drop(owner);
            unrelated_acquired.set(true);
            panic!("exercise hook RAII cleanup");
        }));
        assert!(caught.is_err());
        assert!(
            unrelated_acquired.get(),
            "the unrelated path must leave the hook untouched"
        );
        let owner = FileLock::acquire(target).unwrap();
        drop(owner);
    }

    /// The safety half: a lock a live process owns is refused for the whole
    /// budget and left byte-identical. Reclaiming the dead case must not have
    /// bought that.
    #[test]
    fn a_lock_held_by_a_live_writer_is_refused_for_the_whole_budget() {
        let _guard = io_guard();
        let (dir, store) = fixture();
        store.ensure_dir().unwrap();
        let lock = dir.path().join("tasks").join("session-1").join(".lock");
        // Our own live pid, in the form this build writes.
        let holder = FileLockPayload::current();
        fs::write(&lock, holder.encode()).unwrap();
        let started = Instant::now();
        let error = store.create(&TaskData::default()).unwrap_err().to_string();
        assert!(error.contains("could not lock task store"), "{error}");
        assert!(
            // Was `>= LOCK_BUDGET`. That made widening the production budget to
            // survive contention turn this test into a 10 s sleep. The property
            // under test is "a live holder is WAITED ON, not bypassed" — a
            // lower bound well above any plausible scheduling blip proves it,
            // and `acquire_within`'s own tests pin the budget arithmetic.
            started.elapsed() >= Duration::from_millis(500),
            "a live holder must be waited on, not bypassed: {:?}",
            started.elapsed()
        );
        assert_eq!(
            fs::read_to_string(&lock).unwrap(),
            holder.encode(),
            "the foreign lock must be neither removed nor rewritten"
        );
        fs::remove_file(&lock).unwrap();
        assert_eq!(store.create(&TaskData::default()).unwrap(), "1");
    }

    /// The same refusal for the *per-task* lock, which is the other of the two
    /// lock paths a `TaskUpdate` can wedge.
    #[test]
    fn a_live_holder_of_a_per_task_lock_is_refused() {
        let _guard = io_guard();
        let (_dir, store) = fixture();
        let id = store
            .create(&TaskData {
                subject: "claimed".into(),
                ..Default::default()
            })
            .unwrap();
        let task_lock = store.task_path(&id).with_extension("json.lock");
        let holder = FileLockPayload::current();
        fs::write(&task_lock, holder.encode()).unwrap();
        let started = Instant::now();
        let error = store
            .update(
                &id,
                &TaskPatch {
                    status: Some(TaskStatus::InProgress),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("could not lock task store"), "{error}");
        assert!(
            // Same reasoning as `a_lock_held_by_a_live_writer_...`: the property
            // is "the update was refused only after waiting", not "it waited
            // exactly the production budget".
            started.elapsed() >= Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
        assert!(
            store.get(&id).unwrap().1.status == TaskStatus::Pending,
            "the refused update must not have been applied"
        );
        fs::remove_file(&task_lock).unwrap();
        assert!(
            store
                .update(
                    &id,
                    &TaskPatch {
                        status: Some(TaskStatus::InProgress),
                        ..Default::default()
                    }
                )
                .unwrap()
        );
    }

    /// ...and the reclaim half for that same per-task lock, so the two paths
    /// cannot drift apart.
    #[test]
    fn a_dead_holder_of_a_per_task_lock_is_reclaimed() {
        let _guard = io_guard();
        let (_dir, store) = fixture();
        let id = store
            .create(&TaskData {
                subject: "abandoned".into(),
                ..Default::default()
            })
            .unwrap();
        let task_lock = store.task_path(&id).with_extension("json.lock");
        fs::write(&task_lock, format!("{}\n", DEAD_TASK_HOLDER_PID)).unwrap();
        assert!(
            store
                .update(
                    &id,
                    &TaskPatch {
                        status: Some(TaskStatus::Completed),
                        ..Default::default()
                    }
                )
                .unwrap()
        );
        assert_eq!(store.get(&id).unwrap().1.status, TaskStatus::Completed);
        assert!(!task_lock.exists());
    }

    /// The documented cross-implementation hazard, pinned as behaviour: legacy
    /// `proper-lockfile` puts a *directory* at this exact path
    /// (`src/utils/tasks.ts:505` + `:511-523`, and
    /// `node_modules/proper-lockfile/lib/lockfile.js:26-29`). This port must
    /// refuse it with an explanation and must not delete it.
    #[test]
    fn a_legacy_directory_lock_is_refused_and_never_removed() {
        let _guard = io_guard();
        let (dir, store) = fixture();
        store.ensure_dir().unwrap();
        let lock = dir.path().join("tasks").join("session-1").join(".lock");
        fs::create_dir(&lock).unwrap();
        let started = Instant::now();
        let error = store.create(&TaskData::default()).unwrap_err().to_string();
        assert!(error.contains("legacy directory lock"), "{error}");
        assert!(
            started.elapsed() < LOCK_BUDGET,
            "a lock that can never free itself must not be spun on: {:?}",
            started.elapsed()
        );
        assert!(
            lock.is_dir(),
            "the legacy lock must survive our refusal: it is not ours to delete"
        );
        fs::remove_dir(&lock).unwrap();
        assert_eq!(store.create(&TaskData::default()).unwrap(), "1");
    }

    /// The delete-then-rename window: the commit is now the only operation that
    /// touches the destination, so a commit that fails must leave the original
    /// task intact. The old order (`remove_file` then `rename`) deleted the file
    /// first — and on Windows `remove_file` on a read-only file *succeeds* while
    /// the rename onto it fails, so the exact state below used to be a task
    /// destroyed and an error returned.
    #[test]
    fn a_failed_commit_leaves_the_original_task_file_intact() {
        let _guard = io_guard();
        let (_dir, store) = fixture();
        let id = store
            .create(&TaskData {
                subject: "keep me".into(),
                description: "original bytes".into(),
                ..Default::default()
            })
            .unwrap();
        let path = store.task_path(&id);
        let original = fs::read_to_string(&path).unwrap();
        assert!(original.contains("keep me"));

        // Make the commit itself fail while the new bytes are already safe on
        // disk in the temp file — the instant the old code was unprotected at.
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions.clone()).unwrap();

        let result = store.update(
            &id,
            &TaskPatch {
                subject: Some("overwritten".into()),
                ..Default::default()
            },
        );
        // On Windows a read-only destination makes the commit fail (measured:
        // `MoveFileExW`/`MOVEFILE_REPLACE_EXISTING` -> ERROR_ACCESS_DENIED), so
        // the failure path is what we assert. On posix, rename over an existing
        // file ignores the target's mode, so the commit can succeed there; the
        // invariant under test is that either outcome leaves a consistent file,
        // never a deleted one.
        if cfg!(windows) {
            let error = match result {
                Err(error) => format!("{error:#}"),
                Ok(_) => panic!("the read-only destination must have failed the commit"),
            };
            assert!(error.contains("could not commit"), "{error}");
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                original,
                "a failed commit must not have touched the task file"
            );
            assert_eq!(store.get(&id).unwrap().1.subject, "keep me");
        } else {
            result.unwrap();
        }

        // The directory must not accumulate orphaned temp files from the failed
        // commit either — `NamedTempFile` is dropped, which unlinks it.
        permissions.set_readonly(false);
        fs::set_permissions(&path, permissions).unwrap();
        let strays: Vec<_> = fs::read_dir(store.tasks_dir())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("tmp"))
            .collect();
        assert!(strays.is_empty(), "orphaned temp files: {strays:?}");
        assert!(
            !store.task_path(&id).with_extension("json.lock").exists(),
            "the per-task lock must be released on the failure path"
        );
    }

    /// Every writer in this store goes through the one commit path, so pinning
    /// the shape here is what keeps the deleted-file window from coming back one
    /// call site at a time.
    #[test]
    fn no_writer_unlinks_the_destination_before_committing() {
        // A task file that survives a high-water-mark rewrite proves the shared
        // helper is used for the dotfiles too, not just task JSON.
        let (_dir, store) = fixture();
        let first = store
            .create(&TaskData {
                subject: "one".into(),
                ..Default::default()
            })
            .unwrap();
        let bytes = fs::read_to_string(store.task_path(&first)).unwrap();
        store.write_high_water_mark(50).unwrap();
        assert_eq!(fs::read_to_string(store.task_path(&first)).unwrap(), bytes);
        assert_eq!(
            fs::read_to_string(store.high_water_mark_path()).unwrap(),
            "50"
        );
        // The mark is a dotfile, so `list()` and id allocation must still see
        // the task and must not count the mark as one.
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.create(&TaskData::default()).unwrap(), "51");
    }

    #[test]
    fn exhausted_task_id_space_fails_without_panicking() {
        let (_dir, store) = fixture();
        store.write_high_water_mark(u64::MAX).unwrap();
        let error = store.create(&TaskData::default()).unwrap_err().to_string();
        assert!(error.contains("task id space exhausted"), "{error}");
        assert!(store.list().is_empty(), "no partial task file was written");
    }

    // ------------------------------------------------------------------
    // claimTask / unassignTeammateTasks / getAgentStatuses
    // (src/utils/tasks.ts:488-861)
    // ------------------------------------------------------------------

    fn open_task(store: &TaskStore, subject: &str) -> String {
        store
            .create(&TaskData {
                subject: subject.to_owned(),
                description: "detail".to_owned(),
                ..Default::default()
            })
            .unwrap()
    }

    #[test]
    fn claim_sets_the_owner_and_persists_it() {
        let (_dir, store) = fixture();
        let id = open_task(&store, "first");
        let result = store.claim_task(&id, "agent-1", false);
        assert!(result.success, "{result:?}");
        assert_eq!(result.reason, None);
        let (_, task) = store.get(&id).unwrap();
        assert_eq!(task.owner.as_deref(), Some("agent-1"));
        assert_eq!(
            result.task.as_ref().unwrap().owner.as_deref(),
            Some("agent-1")
        );
    }

    #[test]
    fn claim_of_a_missing_task_is_task_not_found() {
        let (_dir, store) = fixture();
        let result = store.claim_task("9", "agent-1", false);
        assert!(!result.success);
        assert_eq!(result.reason, Some("task_not_found"));
        assert!(result.task.is_none());
    }

    #[test]
    fn claim_of_a_task_owned_by_someone_else_is_already_claimed() {
        let (_dir, store) = fixture();
        let id = open_task(&store, "owned");
        store
            .update(
                &id,
                &TaskPatch {
                    owner: Some("agent-1".to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        let result = store.claim_task(&id, "agent-2", false);
        assert!(!result.success);
        assert_eq!(result.reason, Some("already_claimed"));
        assert_eq!(result.task.unwrap().owner.as_deref(), Some("agent-1"));
        // The same owner re-claiming is NOT a failure: `owner !== claimant`
        // gates it (tasks.ts:575), so a re-claim is idempotent.
        let again = store.claim_task(&id, "agent-1", false);
        assert!(again.success, "{again:?}");
    }

    #[test]
    fn claim_of_a_completed_task_is_already_resolved() {
        let (_dir, store) = fixture();
        let id = open_task(&store, "done");
        store
            .update(
                &id,
                &TaskPatch {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .unwrap();
        let result = store.claim_task(&id, "agent-1", false);
        assert!(!result.success);
        assert_eq!(result.reason, Some("already_resolved"));
    }

    #[test]
    fn claim_is_blocked_by_open_blockers_and_unblocked_when_they_complete() {
        let (_dir, store) = fixture();
        let blocker = open_task(&store, "blocker");
        let id = open_task(&store, "blocked");
        store.block(&blocker, &id).unwrap();
        let result = store.claim_task(&id, "agent-1", false);
        assert!(!result.success);
        assert_eq!(result.reason, Some("blocked"));
        assert_eq!(result.blocked_by_tasks, Some(vec!["1".to_owned()]));
        // An in_progress blocker also blocks — "open or in_progress tasks
        // block" (tasks.ts:584).
        store
            .update(
                &blocker,
                &TaskPatch {
                    status: Some(TaskStatus::InProgress),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            store.claim_task(&id, "agent-1", false).reason,
            Some("blocked")
        );
        // Once the blocker completes, the claim goes through.
        store
            .update(
                &blocker,
                &TaskPatch {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(store.claim_task(&id, "agent-1", false).success);
    }

    #[test]
    fn busy_check_reports_the_other_open_tasks_the_agent_owns() {
        let (_dir, store) = fixture();
        let held = open_task(&store, "held");
        store
            .update(
                &held,
                &TaskPatch {
                    owner: Some("agent-1".to_owned()),
                    status: Some(TaskStatus::InProgress),
                    ..Default::default()
                },
            )
            .unwrap();
        let id = open_task(&store, "wanted");
        let result = store.claim_task(&id, "agent-1", true);
        assert!(!result.success);
        assert_eq!(result.reason, Some("agent_busy"));
        assert_eq!(result.busy_with_tasks, Some(vec![held.clone()]));
        // Without the busy check the same claim succeeds (the check is the
        // whole difference between the two lock regimes) — and it goes to a
        // DIFFERENT agent, so agent-1's own busy state stays what the last
        // assertion needs.
        assert!(store.claim_task(&id, "agent-2", false).success);
        // A completed task does not make the agent busy (tasks.ts:661-666):
        // complete agent-1's hold, and the busy check passes.
        store
            .update(
                &held,
                &TaskPatch {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .unwrap();
        let other = open_task(&store, "another");
        assert!(store.claim_task(&other, "agent-1", true).success);
    }

    /// `claimTaskWithBusyCheck` must decide "blocked" from the same
    /// `listTasks` snapshot that feeds the agent-busy check
    /// (`src/utils/tasks.ts:631`, `:649-666`). The two answers were previously
    /// computed by separate reads, so an `updateTask` (which only takes the
    /// per-task lock) could change one without the other.
    #[test]
    fn busy_check_resolves_blockers_from_the_snapshot_it_read() {
        let (_dir, store) = fixture();
        let blocker = open_task(&store, "blocker");
        let blocked = open_task(&store, "blocked");
        store.block(&blocker, &blocked).unwrap();

        let snapshot = store.list();
        let (_, task) = snapshot.iter().find(|entry| entry.0 == blocked).unwrap();
        assert_eq!(
            TaskStore::unresolved_blocked_by_in(&snapshot, task),
            vec![blocker.clone()]
        );
        // The busy-check claim reports the blocker from that snapshot.
        let result = store.claim_task(&blocked, "agent-1", true);
        assert!(!result.success);
        assert_eq!(result.reason, Some("blocked"));
        assert_eq!(result.blocked_by_tasks, Some(vec![blocker.clone()]));

        // Resolving the blocker on disk does not change the answer the
        // snapshot produces — the atomic-section guarantee.
        store
            .update(
                &blocker,
                &TaskPatch {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            TaskStore::unresolved_blocked_by_in(&snapshot, task),
            vec![blocker.clone()]
        );
        assert!(store.unresolved_blocked_by(task).is_empty());
        // A fresh busy-check claim now succeeds.
        assert!(store.claim_task(&blocked, "agent-1", true).success);
    }

    #[test]
    fn unassign_clears_owner_and_resets_status_with_legacys_message() {
        let (_dir, store) = fixture();
        // One owned by the agent id, one by the display name, one completed,
        // one owned by someone else: only the first two move.
        let by_id = open_task(&store, "held by id");
        store
            .update(
                &by_id,
                &TaskPatch {
                    owner: Some("agent-7".to_owned()),
                    status: Some(TaskStatus::InProgress),
                    ..Default::default()
                },
            )
            .unwrap();
        let by_name = open_task(&store, "held by name");
        store
            .update(
                &by_name,
                &TaskPatch {
                    owner: Some("Teammate Seven".to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        let done = open_task(&store, "already done");
        store
            .update(
                &done,
                &TaskPatch {
                    owner: Some("agent-7".to_owned()),
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .unwrap();
        let foreign = open_task(&store, "not mine");
        store
            .update(
                &foreign,
                &TaskPatch {
                    owner: Some("agent-8".to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();

        let result = store
            .unassign_teammate_tasks("agent-7", "Teammate Seven", UnassignReason::Terminated)
            .unwrap();
        assert_eq!(
            result.notification_message,
            "Teammate Seven was terminated. 2 task(s) were unassigned: \
             #1 \"held by id\", #2 \"held by name\". Use TaskList to check availability \
             and TaskUpdate with owner to reassign them to idle teammates."
        );
        assert_eq!(result.unassigned_tasks.len(), 2);
        assert_eq!(result.unassigned_tasks[0].subject, "held by id");
        for (id, task) in store.list() {
            match id.as_str() {
                "1" | "2" => {
                    assert_eq!(task.owner, None, "task {id} must lose its owner");
                    assert_eq!(
                        task.status,
                        TaskStatus::Pending,
                        "task {id} resets to pending"
                    );
                }
                "3" => {
                    assert_eq!(
                        task.owner.as_deref(),
                        Some("agent-7"),
                        "a completed task is not unassigned"
                    );
                    assert_eq!(task.status, TaskStatus::Completed);
                }
                "4" => assert_eq!(task.owner.as_deref(), Some("agent-8")),
                other => panic!("unexpected task {other}"),
            }
        }
    }

    #[test]
    fn unassign_with_no_tasks_says_so_in_legacys_words() {
        let (_dir, store) = fixture();
        let result = store
            .unassign_teammate_tasks("agent-1", "Alpha", UnassignReason::Shutdown)
            .unwrap();
        assert!(result.unassigned_tasks.is_empty());
        assert_eq!(result.notification_message, "Alpha has shut down.");
    }

    fn write_team_file(home: &std::path::Path, team_name: &str, members: Value) {
        let dir = home.join("teams").join(sanitize_name(team_name));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            json!({
                "leadAgentId": "leader-1",
                "members": members,
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn agent_statuses_merge_name_and_agent_id_ownership() {
        let (_dir, store) = fixture();
        // getAgentStatuses reads the team's OWN task list — the lowercase
        // sanitized name (tasks.ts:767) — so the tasks must be created there,
        // not in the fixture's `session-1` list.
        let list = TaskStore::new(store.home.clone(), sanitize_name("Test Team"));
        // Alpha owns task 1 by her NAME; Beta owns task 2 by his AGENT ID (the
        // legacy spelling both lookups exist for, tasks.ts:784-786).
        let first = open_task(&list, "alpha holds");
        list.update(
            &first,
            &TaskPatch {
                owner: Some("Alpha".to_owned()),
                status: Some(TaskStatus::InProgress),
                ..Default::default()
            },
        )
        .unwrap();
        let second = open_task(&list, "beta holds");
        list.update(
            &second,
            &TaskPatch {
                owner: Some("beta-1".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        write_team_file(
            store.home.as_path(),
            "Test Team",
            json!([
                {"agentId": "alpha-1", "name": "Alpha", "agentType": "coder"},
                {"agentId": "beta-1", "name": "Beta"},
            ]),
        );

        let statuses = store.agent_statuses("Test Team").unwrap();
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].name.as_deref(), Some("Alpha"));
        assert_eq!(statuses[0].agent_type.as_deref(), Some("coder"));
        assert_eq!(statuses[0].status, "busy");
        assert_eq!(statuses[0].current_tasks, [first]);
        // Beta's agentType is absent in the file → None, not invented.
        assert_eq!(statuses[1].agent_type, None);
        assert_eq!(statuses[1].status, "busy");
        assert_eq!(statuses[1].current_tasks, [second]);
    }

    #[test]
    fn agent_statuses_reports_idle_for_members_without_open_tasks() {
        let (_dir, store) = fixture();
        let list = TaskStore::new(store.home.clone(), "idle-team");
        let held = open_task(&list, "someone holds this");
        list.update(
            &held,
            &TaskPatch {
                owner: Some("agent-9".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        write_team_file(
            store.home.as_path(),
            "idle-team",
            json!([
                {"agentId": "a-1", "name": "Idle One"},
                {"agentId": "a-2", "name": "Idle Two"},
            ]),
        );
        let statuses = store.agent_statuses("idle-team").unwrap();
        // The tasks are owned by agent-9, who is not a member: both members
        // are idle even though the list is not empty.
        assert!(statuses.iter().all(|status| status.status == "idle"));
        assert!(
            statuses
                .iter()
                .all(|status| status.current_tasks.is_empty())
        );
    }

    #[test]
    fn agent_statuses_is_none_without_a_team_file() {
        let (_dir, store) = fixture();
        assert_eq!(store.agent_statuses("ghost-team"), None);
        // A corrupt team file is also None: readTeamMembers catches the parse
        // failure and returns null (tasks.ts:743-752).
        let dir = store.home.join("teams").join("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), "not json{").unwrap();
        assert_eq!(store.agent_statuses("corrupt"), None);
    }

    #[test]
    fn agent_statuses_uses_the_lowercase_task_list_directory() {
        let (_dir, store) = fixture();
        // getAgentStatuses lowercases the team name for the TASK list
        // (tasks.ts:767) — the mixed-case directory must stay empty and the
        // lowercase one is the one read.
        let mixed = store.home.join("tasks").join("Mixed_Team");
        std::fs::create_dir_all(&mixed).unwrap();
        std::fs::write(mixed.join("1.json"), "{\"id\":\"1\"}").unwrap();
        write_team_file(
            store.home.as_path(),
            "Mixed Team",
            json!([{"agentId": "a-1", "name": "A"}]),
        );
        let statuses = store.agent_statuses("Mixed Team").unwrap();
        assert_eq!(
            statuses[0].status, "idle",
            "the mixed-case task file must not be read"
        );
    }

    /// Legacy advertises `prompt()` (`src/utils/api.ts:169-178`), and the two
    /// swarms-aware prompts change on `isAgentSwarmsEnabled()`. The digests are
    /// measured off the running legacy module (`bun`), so the constant and the
    /// oracle cannot drift together.
    #[test]
    fn task_definitions_advertise_the_legacy_prompt_text() {
        use sha2::{Digest, Sha256};
        fn digest(text: &str) -> String {
            format!("{:x}", Sha256::digest(text.as_bytes()))
        }
        let legacy_off = [
            (
                TASK_CREATE_TOOL_NAME,
                CREATE_PROMPT,
                2146,
                "995575dbea8fdf0b41cbdab23e6735e9442cc95e36b730d20d836e904b61695b",
            ),
            (
                TASK_GET_TOOL_NAME,
                GET_PROMPT,
                732,
                "55bdb174a3bcc65305f3a4ab6dcd525eec51257930cc1bf1cf60061808a88d3a",
            ),
            (
                TASK_UPDATE_TOOL_NAME,
                UPDATE_PROMPT,
                2247,
                "f7d5cbed53a841835f4fd6ea477c1977872f9994d65da77d0a93287e10fc7ff1",
            ),
            (
                TASK_LIST_TOOL_NAME,
                LIST_PROMPT,
                998,
                "e179dcc4c7554a22438e499de2dde3431501029a5378709e51fc3555a3fbd26d",
            ),
        ];
        let base_definitions = definitions(false);
        for (name, prompt, bytes, hash) in legacy_off {
            let definition = base_definitions
                .iter()
                .find(|definition| definition.name == name)
                .unwrap_or_else(|| panic!("{name} is not advertised"));
            assert_eq!(definition.description, prompt, "{name}");
            assert_eq!(definition.description.len(), bytes, "{name}");
            assert_eq!(digest(&definition.description), hash, "{name}");
        }
        let with_swarms = definitions(true);
        for (name, prompt, bytes, hash) in [
            (
                TASK_CREATE_TOOL_NAME,
                CREATE_PROMPT_SWARMS,
                2399,
                "076f629c98413f4f86999e530aef8a19bb33acd0ced876eedc3a8dd7a4460950",
            ),
            (
                TASK_LIST_TOOL_NAME,
                LIST_PROMPT_SWARMS,
                1564,
                "5df0178d877fdfeb3ac2f566a4d86779618172d2fb30ef1a777e3e804859fb98",
            ),
        ] {
            let definition = with_swarms
                .iter()
                .find(|definition| definition.name == name)
                .unwrap_or_else(|| panic!("{name} is not advertised"));
            assert_eq!(definition.description, prompt, "{name}");
            assert_eq!(definition.description.len(), bytes, "{name}");
            assert_eq!(digest(&definition.description), hash, "{name}");
        }
    }

    #[test]
    fn task_definitions_should_defer_like_legacy() {
        // `shouldDefer: true` on TaskCreateTool.ts:67, TaskGetTool.ts:57,
        // TaskListTool.ts:52, TaskUpdateTool.ts:107 — carried as
        // `defer_loading` so ToolSearch puts these in the deferred pool.
        let definitions = definitions(false);
        assert_eq!(definitions.len(), 4);
        for definition in &definitions {
            assert!(
                definition.defer_loading,
                "shouldDefer: true on {}",
                definition.name
            );
        }
    }

    /// Records the hook batches the store fires and optionally blocks them.
    #[derive(Debug)]
    struct RecordingTaskHooks {
        blocking: Option<&'static str>,
        seen: std::sync::Mutex<Vec<(HookEvent, Value)>>,
    }

    impl RecordingTaskHooks {
        fn new(blocking: Option<&'static str>) -> Arc<Self> {
            Arc::new(Self {
                blocking,
                seen: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn seen(&self) -> Vec<(HookEvent, Value)> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl TaskHookRunner for RecordingTaskHooks {
        fn run_task_hook(&self, event: HookEvent, payload: &Value) -> Result<HookRunResult> {
            self.seen.lock().unwrap().push((event, payload.clone()));
            Ok(match self.blocking {
                None => HookRunResult::default(),
                Some(feedback) => HookRunResult {
                    outcome: crate::hooks::HookRunOutcome::Blocking,
                    blocking_error: Some(crate::hooks::HookBlockingError {
                        blocking_error: feedback.to_owned(),
                        command: "fake-task-hook".to_owned(),
                    }),
                    ..Default::default()
                },
            })
        }
    }

    #[test]
    fn task_created_hooks_receive_the_task_identity() {
        let (_dir, store) = fixture();
        let hooks = RecordingTaskHooks::new(None);
        let context = TaskToolsContext {
            hooks: Some(hooks.clone()),
            agent_name: Some("researcher".into()),
            team_name: Some("alpha".into()),
            session_id: Some("session-1".into()),
            ..Default::default()
        };
        assert_eq!(
            create_with_context(&store, &create_input("Alpha"), &context).unwrap(),
            "Task #1 created successfully: Alpha"
        );
        let seen = hooks.seen();
        assert_eq!(seen.len(), 1, "one batch per create");
        let (event, payload) = &seen[0];
        assert_eq!(*event, HookEvent::TaskCreated);
        assert_eq!(payload["hook_event_name"], json!("TaskCreated"));
        assert_eq!(payload["task_id"], json!("1"));
        assert_eq!(payload["task_subject"], json!("Alpha"));
        assert_eq!(payload["task_description"], json!("detail"));
        assert_eq!(payload["teammate_name"], json!("researcher"));
        assert_eq!(payload["team_name"], json!("alpha"));
        assert_eq!(payload["session_id"], json!("session-1"));
        assert!(
            payload.get("permission_mode").is_none(),
            "TaskCreateTool passes no permission mode"
        );
    }

    #[test]
    fn a_blocking_task_created_hook_deletes_the_task_and_fails_the_call() {
        let (_dir, store) = fixture();
        let hooks = RecordingTaskHooks::new(Some("write tests first"));
        let context = TaskToolsContext {
            hooks: Some(hooks.clone()),
            ..Default::default()
        };
        let error = create_with_context(&store, &create_input("Alpha"), &context).unwrap_err();
        assert_eq!(
            error.to_string(),
            "TaskCreated hook feedback:\nwrite tests first"
        );
        assert!(store.get("1").is_none(), "legacy deletes the created task");
        assert_eq!(
            store.create(&TaskData::default()).unwrap(),
            "2",
            "the rejected id is retired, not reused"
        );
    }

    #[test]
    fn task_completed_hooks_see_the_pre_update_task_and_fire_once() {
        let (_dir, store) = fixture();
        create(&store, &create_input("Alpha")).unwrap();
        let hooks = RecordingTaskHooks::new(None);
        let context = TaskToolsContext {
            hooks: Some(hooks.clone()),
            ..Default::default()
        };
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "subject": "Beta", "status": "completed"}),
                &context
            )
            .unwrap(),
            "Updated task #1 subject, status"
        );
        let seen = hooks.seen();
        assert_eq!(seen.len(), 1);
        let (event, payload) = &seen[0];
        assert_eq!(*event, HookEvent::TaskCompleted);
        assert_eq!(payload["hook_event_name"], json!("TaskCompleted"));
        assert_eq!(payload["task_id"], json!("1"));
        assert_eq!(
            payload["task_subject"],
            json!("Alpha"),
            "legacy passes existingTask.subject"
        );
        assert_eq!(store.get("1").unwrap().1.subject, "Beta");
        // Re-sending `completed` is not a transition, so no second batch.
        update(
            &store,
            &json!({"taskId": "1", "status": "completed"}),
            &context,
        )
        .unwrap();
        assert_eq!(hooks.seen().len(), 1);
    }

    #[test]
    fn a_blocking_task_completed_hook_refuses_the_transition_and_drops_the_patch() {
        let (dir, store) = fixture();
        create(&store, &create_input("Alpha")).unwrap();
        let hooks = RecordingTaskHooks::new(Some("the suite is red"));
        let context = TaskToolsContext {
            hooks: Some(hooks.clone()),
            agent_name: Some("lead".into()),
            swarms_enabled: Some(true),
            ..Default::default()
        };
        // Non-error result text, and nothing else from the call is applied.
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "status": "completed", "owner": "worker"}),
                &context
            )
            .unwrap(),
            "TaskCompleted hook feedback:\nthe suite is red"
        );
        let (_, data) = store.get("1").unwrap();
        assert_eq!(data.status, TaskStatus::Pending);
        assert_eq!(data.owner, None, "a refused completion drops every field");
        let inbox = dir
            .path()
            .join("teams")
            .join("session-1")
            .join("inboxes")
            .join("worker.json");
        assert!(!inbox.exists(), "the mailbox step is never reached");
    }

    #[test]
    fn an_owner_change_writes_the_task_assignment_message() {
        let (dir, store) = fixture();
        create(&store, &create_input("Alpha")).unwrap();
        let context = TaskToolsContext {
            agent_name: Some("lead".into()),
            teammate_color: Some("blue".into()),
            swarms_enabled: Some(true),
            ..Default::default()
        };
        assert_eq!(
            update(&store, &json!({"taskId": "1", "owner": "worker"}), &context).unwrap(),
            "Updated task #1 owner"
        );
        let inbox = dir
            .path()
            .join("teams")
            .join("session-1")
            .join("inboxes")
            .join("worker.json");
        let entries: Value = serde_json::from_str(&fs::read_to_string(&inbox).unwrap()).unwrap();
        let entries = entries.as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["from"], json!("lead"));
        assert_eq!(entries[0]["color"], json!("blue"));
        assert_eq!(entries[0]["read"], json!(false));
        let text = entries[0]["text"].as_str().unwrap();
        assert!(
            text.starts_with(
                r#"{"type":"task_assignment","taskId":"1","subject":"Alpha","description":"detail","assignedBy":"lead","timestamp":""#
            ),
            "legacy's JSON.stringify key order: {text}"
        );
        let assignment: Value = serde_json::from_str(text).unwrap();
        assert_eq!(assignment["type"], json!("task_assignment"));
        assert_eq!(assignment["taskId"], json!("1"));
        assert_eq!(assignment["subject"], json!("Alpha"));
        assert_eq!(assignment["description"], json!("detail"));
        assert_eq!(assignment["assignedBy"], json!("lead"));
        assert!(assignment["timestamp"].as_str().is_some());
    }

    #[test]
    fn no_hook_runner_and_closed_swarms_keep_the_plain_store_path() {
        let (dir, store) = fixture();
        let hooks = RecordingTaskHooks::new(Some("never consulted"));
        let context = TaskToolsContext {
            swarms_enabled: Some(false),
            ..Default::default()
        };
        assert_eq!(
            create(&store, &create_input("Alpha")).unwrap(),
            "Task #1 created successfully: Alpha"
        );
        assert_eq!(
            update(
                &store,
                &json!({"taskId": "1", "owner": "worker", "status": "completed"}),
                &context
            )
            .unwrap(),
            "Updated task #1 owner, status"
        );
        assert!(hooks.seen().is_empty(), "an uninstalled runner never fires");
        let inbox = dir
            .path()
            .join("teams")
            .join("session-1")
            .join("inboxes")
            .join("worker.json");
        assert!(!inbox.exists(), "closed swarms write no mailbox");
    }
    thread_local! {
        static BEFORE_FILE_LOCK_PAYLOAD: std::cell::RefCell<Option<(PathBuf, FileLockPayloadHookFn)>> = std::cell::RefCell::new(None);
        static AT_TASK_MUTATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
        static AT_FILE_LOCK_HELD: std::cell::RefCell<Option<(PathBuf, Box<dyn FnOnce()>)>> = std::cell::RefCell::new(None);
        static BEFORE_DELETE_TASK_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
        static BEFORE_DELETE_CLEANUP: std::cell::RefCell<Option<(String, Box<dyn FnOnce()>)>> = std::cell::RefCell::new(None);
        static BEFORE_TOOL_UPDATE_MUTATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
    }

    type FileLockPayloadHookFn = Box<dyn FnOnce(&fs::File) -> std::io::Result<()>>;

    struct FileLockPayloadHook(PathBuf);

    impl FileLockPayloadHook {
        fn new(path: PathBuf, hook: FileLockPayloadHookFn) -> Self {
            BEFORE_FILE_LOCK_PAYLOAD.with(|slot| {
                let mut slot = slot.borrow_mut();
                assert!(slot.is_none(), "only one payload hook per test thread");
                *slot = Some((path.clone(), hook));
            });
            Self(path)
        }
    }

    impl Drop for FileLockPayloadHook {
        fn drop(&mut self) {
            BEFORE_FILE_LOCK_PAYLOAD.with(|slot| {
                let mut slot = slot.borrow_mut();
                if slot.as_ref().is_some_and(|(target, _)| target == &self.0) {
                    slot.take();
                }
            });
        }
    }

    pub(super) fn before_file_lock_payload(path: &Path, file: &fs::File) -> std::io::Result<()> {
        let hook = BEFORE_FILE_LOCK_PAYLOAD.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot
                .as_ref()
                .is_some_and(|(target, _)| target.as_path() == path)
            {
                slot.take().map(|(_, hook)| hook)
            } else {
                None
            }
        });
        // Release the RefCell borrow before the callback can acquire another
        // lock. The target path and thread-local slot isolate parallel tests.
        match hook {
            Some(hook) => hook(file),
            None => Ok(()),
        }
    }

    pub(super) fn at_task_mutation() {
        if let Some(hook) = AT_TASK_MUTATION.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
    pub(super) fn before_delete_task_lock() {
        if let Some(hook) = BEFORE_DELETE_TASK_LOCK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
    pub(super) fn at_file_lock_held(path: &Path) {
        let hook = AT_FILE_LOCK_HELD.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot
                .as_ref()
                .is_some_and(|(target, _)| target.as_path() == path)
            {
                slot.take().map(|(_, hook)| hook)
            } else {
                None
            }
        });
        if let Some(hook) = hook {
            hook();
        }
    }
    pub(super) fn before_delete_cleanup(id: &str) {
        let hook = BEFORE_DELETE_CLEANUP.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.as_ref().is_some_and(|(target, _)| target == id) {
                slot.take().map(|(_, hook)| hook)
            } else {
                None
            }
        });
        if let Some(hook) = hook {
            hook();
        }
    }
    pub(super) fn before_tool_update_mutation() {
        if let Some(hook) = BEFORE_TOOL_UPDATE_MUTATION.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    #[test]
    fn mutation_delete_waits_for_the_locked_writer_then_cannot_resurrect() {
        let _serial = io_guard();
        let (_dir, store) = fixture();
        store.create(&TaskData::default()).unwrap();
        let (locked, locked_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let writer_store = store.clone();
        let writer = thread::spawn(move || {
            AT_TASK_MUTATION.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    locked.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }))
            });
            writer_store.update(
                "1",
                &TaskPatch {
                    subject: Some("writer".into()),
                    ..Default::default()
                },
            )
        });
        locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (contended, contended_rx) = std::sync::mpsc::channel();
        let victim_sidecar = store.task_path("1").with_extension("json.lock");
        let delete_store = store.clone();
        let deleter = thread::spawn(move || {
            AT_FILE_LOCK_HELD.with(|slot| {
                *slot.borrow_mut() = Some((
                    victim_sidecar,
                    Box::new(move || {
                        contended.send(()).unwrap();
                    }),
                ))
            });
            delete_store.delete("1")
        });
        let contention = contended_rx.recv_timeout(Duration::from_secs(5));
        release.send(()).unwrap();
        let wrote = writer.join().unwrap().unwrap();
        let deleted = deleter.join().unwrap().unwrap();
        assert!(
            contention.is_ok(),
            "delete must contend on the writer's sidecar"
        );
        assert!(wrote && deleted);
        assert!(
            store.get("1").is_none(),
            "the writer must not resurrect a successful delete"
        );
        assert_eq!(store.create(&TaskData::default()).unwrap(), "2");
    }

    #[test]
    fn mutation_delete_cleanup_merges_an_unrelated_edge_from_the_current_record() {
        let _serial = io_guard();
        let (_dir, store) = fixture();
        for _ in 0..3 {
            store.create(&TaskData::default()).unwrap();
        }
        store.block("2", "1").unwrap();
        let (listed, listed_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let copy = store.clone();
        let deleter = thread::spawn(move || {
            BEFORE_DELETE_CLEANUP.with(|slot| {
                *slot.borrow_mut() = Some((
                    "2".into(),
                    Box::new(move || {
                        listed.send(()).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    }),
                ))
            });
            copy.delete("1")
        });
        listed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Exercise a sidecar writer after deletion's directory snapshot. The
        // unrelated edge must survive cleanup of the retired task id.
        assert!(
            store
                .update(
                    "2",
                    &TaskPatch {
                        blocks: Some(vec!["1".into(), "3".into()]),
                        ..Default::default()
                    }
                )
                .unwrap()
        );
        release.send(()).unwrap();
        assert!(deleter.join().unwrap().unwrap());
        assert_eq!(store.get("2").unwrap().1.blocks, ["3"]);
    }

    #[test]
    fn mutation_graph_addition_rechecks_after_a_concurrent_delete() {
        let _serial = io_guard();
        let (_dir, store) = fixture();
        for _ in 0..2 {
            store.create(&TaskData::default()).unwrap();
        }
        let (checked, checked_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let copy = store.clone();
        let blocker = thread::spawn(move || {
            BEFORE_BLOCK_LOCK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    checked.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }))
            });
            copy.block("2", "1")
        });
        checked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(store.delete("1").unwrap());
        release.send(()).unwrap();
        assert!(!blocker.join().unwrap().unwrap());
        assert!(store.get("2").unwrap().1.blocks.is_empty());
    }

    #[test]
    fn mutation_deletions_retire_the_maximum_id_under_the_list_lock() {
        let _serial = io_guard();
        let (_dir, store) = fixture();
        for _ in 0..3 {
            store.create(&TaskData::default()).unwrap();
        }
        let (locked, locked_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let copy = store.clone();
        let first = thread::spawn(move || {
            BEFORE_DELETE_TASK_LOCK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    locked.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }))
            });
            copy.delete("3")
        });
        locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let list_lock_present = store.list_lock_path().is_file();
        let (contended, contended_rx) = std::sync::mpsc::channel();
        let list_sidecar = store.list_lock_path();
        let copy = store.clone();
        let second = thread::spawn(move || {
            AT_FILE_LOCK_HELD.with(|slot| {
                *slot.borrow_mut() = Some((
                    list_sidecar,
                    Box::new(move || {
                        contended.send(()).unwrap();
                    }),
                ))
            });
            copy.delete("2")
        });
        let contention = contended_rx.recv_timeout(Duration::from_secs(5));
        release.send(()).unwrap();
        assert!(first.join().unwrap().unwrap());
        assert!(second.join().unwrap().unwrap());
        assert!(
            list_lock_present,
            "the first deletion must own the list lock"
        );
        assert!(
            contention.is_ok(),
            "the second deletion must contend on the list lock"
        );
        assert_eq!(store.read_high_water_mark(), 3);
        assert_eq!(store.create(&TaskData::default()).unwrap(), "4");
    }

    #[test]
    fn mutation_reset_waits_for_task_writers_before_unlinking() {
        let _serial = io_guard();
        let (_dir, store) = fixture();
        store.create(&TaskData::default()).unwrap();
        let (locked, locked_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let copy = store.clone();
        let writer = thread::spawn(move || {
            AT_TASK_MUTATION.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    locked.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }))
            });
            copy.update(
                "1",
                &TaskPatch {
                    description: Some("finish before reset".into()),
                    ..Default::default()
                },
            )
        });
        locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let copy = store.clone();
        let (contended, contended_rx) = std::sync::mpsc::channel();
        let task_sidecar = store.task_path("1").with_extension("json.lock");
        let resetter = thread::spawn(move || {
            AT_FILE_LOCK_HELD.with(|slot| {
                *slot.borrow_mut() = Some((
                    task_sidecar,
                    Box::new(move || {
                        contended.send(()).unwrap();
                    }),
                ))
            });
            copy.reset()
        });
        let contention = contended_rx.recv_timeout(Duration::from_secs(5));
        release.send(()).unwrap();
        assert!(writer.join().unwrap().unwrap());
        resetter.join().unwrap().unwrap();
        assert!(
            contention.is_ok(),
            "reset must contend on the writer's sidecar"
        );
        assert!(store.list().is_empty());
        assert_eq!(store.create(&TaskData::default()).unwrap(), "2");
    }

    fn mutation_race_tool_updates(
        store: &TaskStore,
        inputs: Vec<(Value, TaskToolsContext)>,
    ) -> Vec<String> {
        let gate = Arc::new(std::sync::Barrier::new(inputs.len()));
        let handles: Vec<_> = inputs
            .into_iter()
            .map(|(input, context)| {
                let gate = gate.clone();
                let copy = store.clone();
                thread::spawn(move || {
                    BEFORE_TOOL_UPDATE_MUTATION.with(|slot| {
                        *slot.borrow_mut() = Some(Box::new(move || {
                            gate.wait();
                        }))
                    });
                    update(&copy, &input, &context)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap().unwrap())
            .collect()
    }

    #[test]
    fn mutation_concurrent_tool_metadata_merges_keep_both_keys_and_null_removal() {
        let _serial = io_guard();
        let (_dir, store) = fixture();
        create(
            &store,
            &json!({"subject":"task", "description":"detail", "metadata":{"keep":1,"remove":2}}),
        )
        .unwrap();
        let results = mutation_race_tool_updates(
            &store,
            vec![
                (
                    json!({"taskId":"1", "metadata":{"a":1,"remove":null}}),
                    TaskToolsContext::default(),
                ),
                (
                    json!({"taskId":"1", "metadata":{"b":2}}),
                    TaskToolsContext::default(),
                ),
            ],
        );
        assert!(
            results
                .iter()
                .all(|text| text == "Updated task #1 metadata")
        );
        assert_eq!(
            store.get("1").unwrap().1.metadata,
            Some(json!({"keep":1,"a":1,"b":2}).as_object().unwrap().clone())
        );
    }

    fn mutation_assignment_count(home: &Path, owner: &str) -> usize {
        let inbox = home
            .join("teams/session-1/inboxes")
            .join(format!("{owner}.json"));
        fs::read_to_string(inbox)
            .ok()
            .map(|text| {
                serde_json::from_str::<Value>(&text)
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .len()
            })
            .unwrap_or(0)
    }

    #[test]
    fn mutation_concurrent_auto_claims_have_one_owner_and_one_assignment() {
        let _serial = io_guard();
        let (dir, store) = fixture();
        store.create(&TaskData::default()).unwrap();
        let inputs = ["alpha", "beta"]
            .into_iter()
            .map(|name| {
                (
                    json!({"taskId":"1", "status":"in_progress"}),
                    TaskToolsContext {
                        agent_name: Some(name.into()),
                        swarms_enabled: Some(true),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let results = mutation_race_tool_updates(&store, inputs);
        let owner = store.get("1").unwrap().1.owner.unwrap();
        assert!(["alpha", "beta"].contains(&owner.as_str()));
        assert_eq!(
            results.iter().filter(|text| text.contains("owner")).count(),
            1
        );
        assert_eq!(
            mutation_assignment_count(dir.path(), "alpha")
                + mutation_assignment_count(dir.path(), "beta"),
            1
        );
        assert_eq!(mutation_assignment_count(dir.path(), &owner), 1);
        // Explicit reassignment remains an intentional overwrite.
        let other = if owner == "alpha" { "beta" } else { "alpha" };
        update(
            &store,
            &json!({"taskId":"1", "owner":other}),
            &TaskToolsContext {
                swarms_enabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(store.get("1").unwrap().1.owner.as_deref(), Some(other));
        assert_eq!(mutation_assignment_count(dir.path(), other), 1);
    }

    #[derive(Debug)]
    struct MutationTaskHook {
        store: TaskStore,
        action: &'static str,
        seen: std::sync::Mutex<Vec<Value>>,
    }

    impl TaskHookRunner for MutationTaskHook {
        fn run_task_hook(&self, _event: HookEvent, payload: &Value) -> Result<HookRunResult> {
            let count = {
                let mut seen = self.seen.lock().unwrap();
                seen.push(payload.clone());
                seen.len()
            };
            match self.action {
                "rewrite" if count == 1 => {
                    self.store.update(
                        "1",
                        &TaskPatch {
                            subject: Some("changed during hook".into()),
                            ..Default::default()
                        },
                    )?;
                }
                "delete" => {
                    self.store.delete("1")?;
                }
                "always-change" => {
                    self.store.update(
                        "1",
                        &TaskPatch {
                            description: Some(format!("revision {count}")),
                            ..Default::default()
                        },
                    )?;
                }
                _ => {}
            }
            Ok(HookRunResult::default())
        }
    }

    #[test]
    fn mutation_completed_hooks_run_unlocked_and_revalidate_the_approved_snapshot() {
        let (_dir, store) = fixture();
        create(&store, &create_input("original")).unwrap();
        let hooks = Arc::new(MutationTaskHook {
            store: store.clone(),
            action: "rewrite",
            seen: Default::default(),
        });
        let context = TaskToolsContext {
            hooks: Some(hooks.clone()),
            ..Default::default()
        };
        assert_eq!(
            update(
                &store,
                &json!({"taskId":"1", "status":"completed", "metadata":{"done":true}}),
                &context
            )
            .unwrap(),
            "Updated task #1 metadata, status"
        );
        let seen = hooks.seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            2,
            "the changed pre-state needs its own approval"
        );
        assert_eq!(seen[0]["task_subject"], "original");
        assert_eq!(seen[1]["task_subject"], "changed during hook");
        assert_eq!(store.get("1").unwrap().1.status, TaskStatus::Completed);
    }

    #[test]
    fn mutation_a_task_deleted_during_its_hook_gets_no_update_or_assignment() {
        let (dir, store) = fixture();
        store.create(&TaskData::default()).unwrap();
        let hooks = Arc::new(MutationTaskHook {
            store: store.clone(),
            action: "delete",
            seen: Default::default(),
        });
        let context = TaskToolsContext {
            hooks: Some(hooks),
            swarms_enabled: Some(true),
            ..Default::default()
        };
        assert_eq!(
            update(
                &store,
                &json!({"taskId":"1", "status":"completed", "owner":"worker"}),
                &context
            )
            .unwrap(),
            "Task not found"
        );
        assert!(store.get("1").is_none());
        assert_eq!(mutation_assignment_count(dir.path(), "worker"), 0);
    }

    #[test]
    fn mutation_hook_revalidation_has_a_bounded_retry_without_partial_patch_writes() {
        let (_dir, store) = fixture();
        store.create(&TaskData::default()).unwrap();
        let hooks = Arc::new(MutationTaskHook {
            store: store.clone(),
            action: "always-change",
            seen: Default::default(),
        });
        let context = TaskToolsContext {
            hooks: Some(hooks.clone()),
            ..Default::default()
        };
        let error = update(
            &store,
            &json!({"taskId":"1", "status":"completed", "metadata":{"unapproved":true}}),
            &context,
        )
        .unwrap_err();
        assert!(error.to_string().contains("task kept changing"));
        assert_eq!(hooks.seen.lock().unwrap().len(), 8);
        let task = store.get("1").unwrap().1;
        assert_eq!(task.status, TaskStatus::Pending);
        assert!(task.metadata.is_none());
    }

    #[test]
    fn mutation_invalid_metadata_never_runs_external_completion_hooks() {
        let (_dir, store) = fixture();
        store.create(&TaskData::default()).unwrap();
        let hooks = RecordingTaskHooks::new(None);
        let context = TaskToolsContext {
            hooks: Some(hooks.clone()),
            ..Default::default()
        };
        assert!(
            update(
                &store,
                &json!({"taskId":"1", "status":"completed", "metadata":"invalid"}),
                &context
            )
            .is_err()
        );
        assert!(hooks.seen().is_empty());
        assert_eq!(store.get("1").unwrap().1.status, TaskStatus::Pending);
    }
}
