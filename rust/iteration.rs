//! Durable bookkeeping for explicitly managed iteration runs.
//!
//! This module stores references to an existing task-list id and task ids only.
//! It does not execute tasks, invoke models, inspect credentials, or mutate Git.
//! Callers supply existing TaskStore ids; their existence is not checked here.
//! Phase advancement is bookkeeping, not evidence that reviews/tests passed.
//! The caller owns the config directory and must not replace run directories or
//! lock files while handles are in use. Locks coordinate cooperating writers;
//! they are not a security boundary against directory tampering. `now_ms` is a
//! caller-injected epoch clock; monotonic history is checked, not wall-clock truth.
use anyhow::{Context, Result, ensure};
use fs4::{FileExt, TryLockError};
use parking_lot::{FairMutex, FairMutexGuard};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, Weak},
    thread,
    time::{Duration, Instant},
};

const MAX_DURATION_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_ROUNDS: u32 = 10_000;
const LOCK_WAIT: Duration = Duration::from_secs(5);
const SCHEMA_VERSION: u32 = 1;
const PHASES: [Phase; 8] = [
    Phase::Scan,
    Phase::Audit,
    Phase::Plan,
    Phase::Develop,
    Phase::Review,
    Phase::Test,
    Phase::Integrate,
    Phase::Report,
];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Scan,
    Audit,
    Plan,
    Develop,
    Review,
    Test,
    Integrate,
    Report,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Paused,
    Stopped,
    NeedsReconciliation,
    Completed,
}

/// Persisted, versioned iteration-run manifest. Fields are intentionally bounded.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunManifest {
    pub schema_version: u32,
    pub run_id: String,
    pub task_list_id: String,
    pub task_ids: Vec<String>,
    pub started_at_ms: u64,
    pub deadline_at_ms: u64,
    pub updated_at_ms: u64,
    pub current_round: u32,
    pub phase: Phase,
    pub status: Status,
    pub max_rounds: u32,
    pub hard_token_budget: u64,
    pub consumed_tokens: u64,
    pub checkpoint: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RunStore {
    home: PathBuf,
    run_id: String,
    local_lock: Arc<FairMutex<()>>,
}

struct RunLock<'a> {
    // Release the OS lock before admitting the next local waiter.
    _file: File,
    _local: FairMutexGuard<'a, ()>,
}

fn local_run_lock(path: &Path) -> Arc<FairMutex<()>> {
    type RunLocks = HashMap<PathBuf, Weak<FairMutex<()>>>;
    static LOCKS: OnceLock<parking_lot::Mutex<RunLocks>> = OnceLock::new();
    let key = fs::canonicalize(path)
        .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    let mut locks = LOCKS.get_or_init(Default::default).lock();
    locks.retain(|_, lock| lock.strong_count() != 0);
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(FairMutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

impl RunStore {
    /// Creates a new run at `<config_home>/iteration/runs/<run_id>/state.json`.
    pub fn create(
        config_home: impl Into<PathBuf>,
        run_id: &str,
        task_list_id: &str,
        task_ids: Vec<String>,
        duration_ms: u64,
        max_rounds: u32,
        hard_token_budget: u64,
        now_ms: u64,
        checkpoint: Option<String>,
    ) -> Result<Self> {
        validate_run_id(run_id)?;
        validate_refs(task_list_id, &task_ids)?;
        ensure!(
            duration_ms > 0 && duration_ms <= MAX_DURATION_MS,
            "duration must be between 1ms and 24h"
        );
        ensure!(
            max_rounds > 0 && max_rounds <= MAX_ROUNDS,
            "max_rounds is out of bounds"
        );
        ensure!(hard_token_budget > 0, "hard token budget must be positive");
        validate_checkpoint(checkpoint.as_deref())?;
        let deadline_at_ms = now_ms
            .checked_add(duration_ms)
            .context("deadline overflow")?;
        let home = config_home.into();
        let dir = home.join("iteration").join("runs").join(run_id);
        fs::create_dir_all(&dir)
            .with_context(|| format!("create run directory {}", dir.display()))?;
        let store = Self::handle(home, run_id);
        let _lock = store.lock(true)?;
        let path = store.state_path();
        ensure_absent(&path)?;
        let state = RunManifest {
            schema_version: SCHEMA_VERSION,
            run_id: run_id.to_owned(),
            task_list_id: task_list_id.to_owned(),
            task_ids,
            started_at_ms: now_ms,
            deadline_at_ms,
            updated_at_ms: now_ms,
            current_round: 1,
            phase: Phase::Scan,
            status: Status::Running,
            max_rounds,
            hard_token_budget,
            consumed_tokens: 0,
            checkpoint,
        };
        validate_state(&state)?;
        write_new(&path, &state)?;
        drop(_lock);
        Ok(store)
    }

    /// Loads state without creating directories or rewriting data.
    pub fn load(config_home: impl Into<PathBuf>, run_id: &str) -> Result<RunManifest> {
        validate_run_id(run_id)?;
        let store = Self::handle(config_home.into(), run_id);
        store.read()
    }

    /// Opens an existing run without writing. Call `recover` explicitly before
    /// deciding how to handle previously running work after a restart.
    pub fn open(config_home: impl Into<PathBuf>, run_id: &str) -> Result<Self> {
        validate_run_id(run_id)?;
        let store = Self::handle(config_home.into(), run_id);
        store.read()?;
        Ok(store)
    }

    pub fn read(&self) -> Result<RunManifest> {
        read_state(&self.state_path(), &self.run_id)
    }

    fn handle(home: PathBuf, run_id: &str) -> Self {
        let local_lock = local_run_lock(&home.join("iteration").join("runs").join(run_id));
        Self {
            home,
            run_id: run_id.to_owned(),
            local_lock,
        }
    }

    pub fn pause(&self, now_ms: u64) -> Result<RunManifest> {
        self.update(now_ms, |s| {
            ensure!(s.status == Status::Running, "only running runs can pause");
            s.status = Status::Paused;
            Ok(())
        })
    }
    pub fn resume(&self, now_ms: u64) -> Result<RunManifest> {
        self.update(now_ms, |s| {
            ensure!(s.status == Status::Paused, "only paused runs can resume");
            ensure!(now_ms < s.deadline_at_ms, "run deadline has passed");
            ensure!(
                s.consumed_tokens < s.hard_token_budget,
                "token budget exhausted"
            );
            s.status = Status::Running;
            Ok(())
        })
    }
    /// Stopping is also permitted after expiration; it never schedules work.
    pub fn stop(&self, now_ms: u64) -> Result<RunManifest> {
        self.update_unchecked_deadline(now_ms, |s| {
            ensure!(
                matches!(
                    s.status,
                    Status::Running | Status::Paused | Status::NeedsReconciliation
                ),
                "run cannot be stopped in this state"
            );
            s.status = Status::Stopped;
            Ok(())
        })
    }

    /// Explicit recovery never replays work; an in-flight run requires reconciliation.
    pub fn recover(&self, now_ms: u64) -> Result<RunManifest> {
        self.update_unchecked_deadline(now_ms, |s| {
            if s.status == Status::Running {
                s.status = Status::NeedsReconciliation;
            }
            Ok(())
        })
    }

    pub fn advance_phase(&self, now_ms: u64) -> Result<RunManifest> {
        self.update(now_ms, |s| {
            ensure!(
                s.status == Status::Running,
                "phase can advance only while running"
            );
            ensure!(
                s.consumed_tokens < s.hard_token_budget,
                "token budget exhausted"
            );
            ensure!(
                s.phase != Phase::Report,
                "report phase requires explicit round acceptance"
            );
            s.phase = PHASES
                .iter()
                .position(|p| *p == s.phase)
                .and_then(|i| PHASES.get(i + 1))
                .copied()
                .context("invalid phase")?;
            Ok(())
        })
    }

    pub fn record_usage(&self, now_ms: u64, tokens: u64) -> Result<RunManifest> {
        self.update(now_ms, |s| {
            ensure!(
                s.status == Status::Running,
                "usage can be recorded only while running"
            );
            s.consumed_tokens = s
                .consumed_tokens
                .checked_add(tokens)
                .context("token usage overflow")?;
            ensure!(
                s.consumed_tokens <= s.hard_token_budget,
                "token budget exceeded"
            );
            Ok(())
        })
    }

    /// Completes the report. `accept_next_round` starts the next round at scan;
    /// declining acceptance marks the bookkeeping run completed.
    pub fn finish_round(&self, now_ms: u64, accept_next_round: bool) -> Result<RunManifest> {
        self.update(now_ms, |s| {
            ensure!(
                s.status == Status::Running && s.phase == Phase::Report,
                "only a running report phase can finish"
            );
            ensure!(
                s.consumed_tokens < s.hard_token_budget,
                "token budget exhausted"
            );
            if accept_next_round {
                ensure!(s.current_round < s.max_rounds, "maximum rounds reached");
                s.current_round = s.current_round.checked_add(1).context("round overflow")?;
                s.phase = Phase::Scan;
            } else {
                s.status = Status::Completed;
            }
            Ok(())
        })
    }

    fn update<F>(&self, now_ms: u64, op: F) -> Result<RunManifest>
    where
        F: FnOnce(&mut RunManifest) -> Result<()>,
    {
        self.update_inner(now_ms, true, op)
    }
    fn update_unchecked_deadline<F>(&self, now_ms: u64, op: F) -> Result<RunManifest>
    where
        F: FnOnce(&mut RunManifest) -> Result<()>,
    {
        self.update_inner(now_ms, false, op)
    }
    fn update_inner<F>(&self, now_ms: u64, enforce_deadline: bool, op: F) -> Result<RunManifest>
    where
        F: FnOnce(&mut RunManifest) -> Result<()>,
    {
        let _lock = self.lock(false)?;
        let path = self.state_path();
        let mut state = read_state(&path, &self.run_id)?;
        ensure!(now_ms >= state.updated_at_ms, "clock rollback detected");
        ensure!(
            now_ms < state.deadline_at_ms || !enforce_deadline,
            "run deadline has passed"
        );
        let previous = state.clone();
        op(&mut state)?;
        // Recovery of paused/terminal runs is a true no-op, including timestamps.
        if state == previous {
            return Ok(state);
        }
        state.updated_at_ms = now_ms;
        validate_state(&state)?;
        let bytes = serde_json::to_vec_pretty(&state)?;
        crate::fs_atomic::write_atomic(&path, &bytes, &crate::fs_atomic::WriteOptions::default())?;
        Ok(state)
    }
    fn run_dir(&self) -> PathBuf {
        self.home.join("iteration").join("runs").join(&self.run_id)
    }
    fn state_path(&self) -> PathBuf {
        self.run_dir().join("state.json")
    }
    fn lock(&self, create: bool) -> Result<RunLock<'_>> {
        let start = Instant::now();
        // OS try_lock polling lets one hot writer reacquire between every
        // other thread's 10ms polls. FIFO local handoff prevents that starvation;
        // independently opened handles for the same directory share this queue.
        let local = self
            .local_lock
            .try_lock_for(LOCK_WAIT)
            .context("lock iteration run (5s timeout)")?;
        let dir = self.run_dir();
        if create {
            fs::create_dir_all(&dir)?;
        }
        let path = dir.join(".lock");
        let file = OpenOptions::new()
            .create(create)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("open run lock {}", path.display()))?;
        loop {
            match FileExt::try_lock(&file) {
                Ok(()) => {
                    return Ok(RunLock {
                        _file: file,
                        _local: local,
                    });
                }
                Err(TryLockError::WouldBlock) if start.elapsed() < LOCK_WAIT => {
                    thread::sleep(Duration::from_millis(10))
                }
                Err(e) => return Err(e).context("lock iteration run (5s timeout)"),
            }
        }
    }
}

fn validate_run_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid run id"
    );
    Ok(())
}
fn validate_refs(list: &str, ids: &[String]) -> Result<()> {
    ensure!(
        !list.is_empty()
            && list.len() <= 128
            && list
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid task-list id"
    );
    ensure!(
        !ids.is_empty() && ids.len() <= 1024,
        "task ids must contain 1..=1024 entries"
    );
    for id in ids {
        ensure!(
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "invalid task id"
        );
    }
    Ok(())
}
fn validate_checkpoint(checkpoint: Option<&str>) -> Result<()> {
    if let Some(hash) = checkpoint {
        ensure!(
            (hash.len() == 40 || hash.len() == 64) && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "checkpoint must be a 40- or 64-character git hash"
        );
    }
    Ok(())
}
fn validate_state(s: &RunManifest) -> Result<()> {
    ensure!(
        s.schema_version == SCHEMA_VERSION,
        "unsupported run schema version"
    );
    validate_run_id(&s.run_id)?;
    validate_refs(&s.task_list_id, &s.task_ids)?;
    ensure!(s.started_at_ms <= s.updated_at_ms, "invalid run timestamps");
    ensure!(
        s.deadline_at_ms
            .checked_sub(s.started_at_ms)
            .is_some_and(|d| d > 0 && d <= MAX_DURATION_MS),
        "invalid run duration"
    );
    ensure!(
        s.max_rounds > 0
            && s.max_rounds <= MAX_ROUNDS
            && s.current_round > 0
            && s.current_round <= s.max_rounds,
        "invalid round limits"
    );
    ensure!(
        s.hard_token_budget > 0 && s.consumed_tokens <= s.hard_token_budget,
        "invalid token budget"
    );
    if matches!(
        s.status,
        Status::Running | Status::Paused | Status::Completed
    ) {
        ensure!(
            s.updated_at_ms < s.deadline_at_ms,
            "unsafe future timestamp"
        );
    }
    ensure!(
        s.status != Status::Completed || s.phase == Phase::Report,
        "completed run must have a report"
    );
    validate_checkpoint(s.checkpoint.as_deref())?;
    Ok(())
}
fn read_state(path: &Path, run_id: &str) -> Result<RunManifest> {
    let mut bytes = Vec::new();
    File::open(path)
        .with_context(|| format!("read run state {}", path.display()))?
        .take(512 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 512 * 1024, "run manifest too large");
    let state: RunManifest =
        serde_json::from_slice(&bytes).context("invalid or unsupported run manifest")?;
    validate_state(&state)?;
    ensure!(state.run_id == run_id, "run id does not match manifest");
    Ok(state)
}
fn ensure_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => anyhow::bail!("run already exists"),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("check run path {}", path.display())),
    }
}

fn write_new(path: &Path, state: &RunManifest) -> Result<()> {
    // The per-run OS lock remains held across the existence check and commit.
    ensure_absent(path)?;
    let bytes = serde_json::to_vec_pretty(state)?;
    crate::fs_atomic::write_atomic(path, &bytes, &crate::fs_atomic::WriteOptions::default())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn create(home: &Path, id: &str) -> RunStore {
        RunStore::create(
            home,
            id,
            "list_1",
            vec!["task_1".into()],
            60_000,
            3,
            100,
            1_000,
            None,
        )
        .unwrap()
    }
    fn bytes(store: &RunStore) -> Vec<u8> {
        fs::read(store.state_path()).unwrap()
    }
    fn report(store: &RunStore) {
        for expected in PHASES.iter().skip(1) {
            assert_eq!(store.advance_phase(1_001).unwrap().phase, *expected);
        }
    }

    #[test]
    fn round_trip_collision_and_read_only_load() {
        let dir = tempdir().unwrap();
        let absent = dir.path().join("absent");
        assert!(RunStore::load(&absent, "run").is_err());
        assert!(RunStore::open(&absent, "run").is_err());
        assert!(!absent.exists());
        let store = create(dir.path(), "run_1");
        let original = bytes(&store);
        assert_eq!(
            RunStore::load(dir.path(), "run_1").unwrap(),
            store.read().unwrap()
        );
        assert_eq!(
            RunStore::open(dir.path(), "run_1")
                .unwrap()
                .read()
                .unwrap()
                .status,
            Status::Running
        );
        assert!(
            RunStore::create(
                dir.path(),
                "run_1",
                "list",
                vec!["1".into()],
                1,
                1,
                1,
                1000,
                None
            )
            .is_err()
        );
        assert_eq!(bytes(&store), original);
        assert_eq!(store.read().unwrap().checkpoint, None);
    }

    #[test]
    fn unsafe_ids_and_invalid_limits_never_create_directories() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("new");
        for id in [
            "",
            "../escape",
            "a/b",
            "a\\b",
            ".",
            "..",
            "a:b",
            "é",
            "a.b",
            "run ",
            &"a".repeat(65),
        ] {
            assert!(
                RunStore::create(&home, id, "list", vec!["1".into()], 1, 1, 1, 0, None).is_err()
            );
            assert!(RunStore::load(&home, id).is_err());
        }
        for (duration, rounds, budget, now) in [
            (0, 1, 1, 0),
            (MAX_DURATION_MS + 1, 1, 1, 0),
            (1, 0, 1, 0),
            (1, MAX_ROUNDS + 1, 1, 0),
            (1, 1, 0, 0),
            (1, 1, 1, u64::MAX),
        ] {
            assert!(
                RunStore::create(
                    &home,
                    "run",
                    "list",
                    vec!["1".into()],
                    duration,
                    rounds,
                    budget,
                    now,
                    None
                )
                .is_err()
            );
        }
        assert!(
            RunStore::create(
                &home,
                "run",
                "list",
                vec!["1".into()],
                1,
                1,
                1,
                0,
                Some("not-a-hash".into())
            )
            .is_err()
        );
        assert!(!home.exists());
        let store = RunStore::create(
            &home,
            &"a".repeat(64),
            "list",
            vec!["1".into()],
            MAX_DURATION_MS,
            MAX_ROUNDS,
            u64::MAX,
            0,
            Some("a".repeat(40)),
        )
        .unwrap();
        assert_eq!(store.read().unwrap().checkpoint, Some("a".repeat(40)));
    }

    #[test]
    fn schema_errors_and_corruption_are_preserved() {
        let dir = tempdir().unwrap();
        let store = create(dir.path(), "bad");
        let original = bytes(&store);
        let value: serde_json::Value = serde_json::from_slice(&original).unwrap();
        let mut invalid = vec![b"{broken".to_vec()];
        for (key, replacement) in [
            ("schema_version", serde_json::json!(99)),
            ("phase", serde_json::json!("future")),
            ("extra", serde_json::json!(true)),
            ("deadline_at_ms", serde_json::json!(1000)),
            ("updated_at_ms", serde_json::json!(999)),
            ("current_round", serde_json::json!(0)),
            ("consumed_tokens", serde_json::json!(101)),
            ("run_id", serde_json::json!("other")),
        ] {
            let mut changed = value.clone();
            changed[key] = replacement;
            invalid.push(serde_json::to_vec(&changed).unwrap());
        }
        for corrupt in invalid {
            fs::write(store.state_path(), &corrupt).unwrap();
            assert!(store.read().is_err());
            assert!(store.pause(1001).is_err());
            assert!(store.recover(1001).is_err());
            assert_eq!(bytes(&store), corrupt);
            assert!(
                RunStore::create(
                    dir.path(),
                    "bad",
                    "list",
                    vec!["1".into()],
                    1,
                    1,
                    1,
                    1000,
                    None
                )
                .is_err()
            );
            assert_eq!(bytes(&store), corrupt);
        }
    }

    #[test]
    fn phases_round_acceptance_and_no_duplicate_completion() {
        let dir = tempdir().unwrap();
        let store = create(dir.path(), "run");
        let initial = bytes(&store);
        assert!(store.finish_round(1001, true).is_err());
        assert_eq!(bytes(&store), initial);
        report(&store);
        assert!(store.advance_phase(1001).is_err());
        let next = store.finish_round(1001, true).unwrap();
        assert_eq!(next.current_round, 2);
        assert_eq!(next.phase, Phase::Scan);
        let original = bytes(&store);
        assert!(store.finish_round(1001, true).is_err());
        assert_eq!(bytes(&store), original);
        report(&store);
        assert_eq!(
            store.finish_round(1001, false).unwrap().status,
            Status::Completed
        );
        let complete = bytes(&store);
        assert!(store.finish_round(1001, false).is_err());
        assert!(store.resume(1001).is_err());
        assert!(store.stop(1001).is_err());
        assert_eq!(bytes(&store), complete);
    }

    #[test]
    fn max_rounds_cannot_be_extended() {
        let dir = tempdir().unwrap();
        let store = RunStore::create(
            dir.path(),
            "run",
            "list",
            vec!["1".into()],
            60000,
            1,
            100,
            1000,
            None,
        )
        .unwrap();
        report(&store);
        let original = bytes(&store);
        assert!(store.finish_round(1001, true).is_err());
        assert_eq!(bytes(&store), original);
        assert_eq!(
            store.finish_round(1001, false).unwrap().status,
            Status::Completed
        );
    }

    #[test]
    fn pause_resume_stop_and_clock_checks() {
        let dir = tempdir().unwrap();
        let store = create(dir.path(), "run");
        let original = bytes(&store);
        assert!(store.pause(999).is_err());
        assert!(store.pause(61000).is_err());
        assert_eq!(bytes(&store), original);
        assert_eq!(store.pause(1001).unwrap().status, Status::Paused);
        let paused = bytes(&store);
        assert!(store.pause(1002).is_err());
        assert!(store.advance_phase(1002).is_err());
        assert!(store.record_usage(1002, 1).is_err());
        assert!(store.resume(1000).is_err());
        assert!(store.resume(61000).is_err());
        assert_eq!(bytes(&store), paused);
        assert_eq!(store.resume(1002).unwrap().status, Status::Running);
        assert_eq!(store.stop(61001).unwrap().status, Status::Stopped);
        let stopped = bytes(&store);
        assert!(store.stop(61002).is_err());
        assert!(store.resume(61002).is_err());
        assert!(store.advance_phase(61002).is_err());
        assert_eq!(bytes(&store), stopped);
    }

    #[test]
    fn token_overflow_exhaustion_and_no_resume() {
        let dir = tempdir().unwrap();
        let store = RunStore::create(
            dir.path(),
            "run",
            "list",
            vec!["1".into()],
            60000,
            1,
            u64::MAX,
            1000,
            None,
        )
        .unwrap();
        store.record_usage(1001, u64::MAX - 1).unwrap();
        let original = bytes(&store);
        assert!(store.record_usage(1001, 2).is_err());
        assert_eq!(bytes(&store), original);
        store.record_usage(1001, 1).unwrap();
        let exhausted = bytes(&store);
        assert!(store.advance_phase(1001).is_err());
        assert!(store.record_usage(1001, 1).is_err());
        assert_eq!(bytes(&store), exhausted);
        store.pause(1001).unwrap();
        let paused = bytes(&store);
        assert!(store.resume(1001).is_err());
        assert_eq!(bytes(&store), paused);
        store.stop(1001).unwrap();
        let small = create(dir.path(), "small");
        assert!(small.record_usage(1001, 101).is_err());
        assert_eq!(small.read().unwrap().consumed_tokens, 0);
    }

    #[test]
    fn recovery_preserves_paused_terminal_and_requires_reconciliation() {
        let dir = tempdir().unwrap();
        for phase in PHASES {
            let store = create(dir.path(), &format!("{phase:?}"));
            while store.read().unwrap().phase != phase {
                store.advance_phase(1001).unwrap();
            }
            let recovered = RunStore::open(dir.path(), &format!("{phase:?}"))
                .unwrap()
                .recover(61001)
                .unwrap();
            assert_eq!(recovered.phase, phase);
            assert_eq!(recovered.status, Status::NeedsReconciliation);
            let before = bytes(&store);
            assert!(store.resume(61001).is_err());
            assert!(store.advance_phase(61001).is_err());
            assert!(store.record_usage(61001, 1).is_err());
            assert_eq!(bytes(&store), before);
            store.stop(61002).unwrap();
        }
        let paused = create(dir.path(), "paused");
        paused.pause(1001).unwrap();
        let complete = create(dir.path(), "complete");
        report(&complete);
        complete.finish_round(1001, false).unwrap();
        let stopped = create(dir.path(), "stopped");
        stopped.stop(1001).unwrap();
        for store in [paused, complete, stopped] {
            let before = bytes(&store);
            store.recover(61001).unwrap();
            assert_eq!(bytes(&store), before);
        }
    }

    #[test]
    fn future_persisted_timestamp_blocks_unsafe_writes() {
        let dir = tempdir().unwrap();
        let store = create(dir.path(), "future");
        let mut state = store.read().unwrap();
        state.updated_at_ms = 2000;
        fs::write(store.state_path(), serde_json::to_vec(&state).unwrap()).unwrap();
        let before = bytes(&store);
        assert!(store.pause(1001).is_err());
        assert!(store.recover(1001).is_err());
        assert!(store.stop(1001).is_err());
        assert_eq!(bytes(&store), before);
    }

    #[test]
    fn concurrent_create_and_usage_do_not_lose_updates() {
        let dir = tempdir().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let joins: Vec<_> = (0..8)
            .map(|_| {
                let home = dir.path().to_owned();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    RunStore::create(
                        home,
                        "run",
                        "list",
                        vec!["1".into()],
                        60000,
                        3,
                        1000,
                        1000,
                        None,
                    )
                })
            })
            .collect();
        let winners: Vec<_> = joins
            .into_iter()
            .filter_map(|j| j.join().unwrap().ok())
            .collect();
        assert_eq!(winners.len(), 1);
        let store = &winners[0];
        let joins: Vec<_> = (0..8)
            .map(|_| {
                let store = RunStore::open(dir.path(), "run").unwrap();
                thread::spawn(move || -> Result<()> {
                    for _ in 0..20 {
                        store.record_usage(1001, 1)?;
                    }
                    Ok(())
                })
            })
            .collect();
        // Always join every worker before an assertion can drop the TempDir;
        // otherwise the first failure deletes files still used by its siblings.
        let outcomes: Vec<_> = joins.into_iter().map(|join| join.join()).collect();
        for outcome in outcomes {
            outcome
                .expect("usage worker panicked")
                .expect("usage update failed");
        }
        assert_eq!(store.read().unwrap().consumed_tokens, 160);
    }

    #[test]
    fn failed_atomic_commit_preserves_original_bytes_and_releases_lock() {
        let dir = tempdir().unwrap();
        let store = create(dir.path(), "run");
        let before = bytes(&store);
        // Deny delete sharing on the existing destination, forcing Windows'
        // atomic replacement to fail while reads and writes remain possible.
        use std::os::windows::fs::OpenOptionsExt;
        let held = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(store.state_path())
            .unwrap();
        assert!(store.record_usage(1001, 1).is_err());
        assert_eq!(bytes(&store), before);
        drop(held);
        assert_eq!(store.record_usage(1001, 1).unwrap().consumed_tokens, 1);
        assert_eq!(fs::read_dir(store.run_dir()).unwrap().count(), 2);
    }

    #[test]
    fn lock_contention_times_out_without_writing() {
        let dir = tempdir().unwrap();
        let store = create(dir.path(), "run");
        let lock = store.lock(false).unwrap();
        let original = bytes(&store);
        let start = Instant::now();
        assert!(store.pause(1001).is_err());
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(bytes(&store), original);
        drop(lock);
        store.pause(1001).unwrap();
    }
}
