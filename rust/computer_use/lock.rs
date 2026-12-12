//! Port of `src/utils/computerUse/computerUseLock.ts`.
//!
//! A file-based, cross-session mutex so two Claude sessions never drive the
//! mouse at once. The protocol is an `O_EXCL` test-and-set with stale-PID
//! recovery, and the edge cases *are* the file: a corrupt lock is deleted and
//! retried, a dead owner's lock is deleted and retried, and a race between two
//! recovering sessions is settled by whichever exclusive create the OS lets
//! win — the loser reports the winner's session id, or the literal `unknown`.
//!
//! Everything outside this module's logic goes through [`LockEnv`], so the
//! whole state machine runs against a tempdir and a recording fake. Nothing
//! here captures a screen, injects input, or launches an app.
//!
//! Divergence (deliberate, recorded): legacy resolves the path through
//! `getClaudeConfigHomeDir()` (`computerUseLock.ts:44-46` ->
//! `envUtils.ts:7-14`, i.e. `CLAUDE_CONFIG_DIR` or `~/.codeness`). The lock is a
//! *write*, and the locked config-isolation contract says the Rust CLI writes
//! `~/.codeness` and reads `~/.codeness` read-only, so [`SystemLockEnv`] resolves
//! `CODENESS_CONFIG_DIR` / `~/.codeness`. The filename is unchanged.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// `computerUseLock.ts:10`.
pub const LOCK_FILENAME: &str = "computer-use.lock";

/// `computerUseLock.ts:16-20`. `acquiredAt` is written but never validated on
/// read (see [`parse_lock`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerUseLock {
    pub session_id: String,
    pub pid: i64,
    pub acquired_at: u64,
}

/// `computerUseLock.ts:22-25`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcquireResult {
    /// `kind: 'acquired'`. `fresh: true` on the first acquisition of a computer-use
    /// turn (callers fire the enter notification); `false` when re-entrant.
    Acquired { fresh: bool },
    /// `kind: 'blocked'` — another live session holds it.
    Blocked { by: String },
}

/// `computerUseLock.ts:27-31`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckResult {
    Free,
    HeldBySelf,
    Blocked { by: String },
}

/// `computerUseLock.ts:31-32` — the two shared `acquired` singletons.
const FRESH: AcquireResult = AcquireResult::Acquired { fresh: true };
const REENTRANT: AcquireResult = AcquireResult::Acquired { fresh: false };

impl AcquireResult {
    /// `kind === 'acquired'`, either flavour.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_acquired(&self) -> bool {
        matches!(self, Self::Acquired { .. })
    }
}

/// A shutdown cleanup hook — legacy's `() => Promise<void>`
/// (`cleanupRegistry.ts:14`). Rust's shutdown path is synchronous here, and the
/// only hook this module registers deletes a file, so no async signature is
/// needed.
pub type CleanupHook = Arc<dyn Fn() + Send + Sync>;

/// The unregister function `registerCleanup` returns (`cleanupRegistry.ts:17`).
/// Invoking it removes the hook; it does not run the hook.
pub type Unregister = Box<dyn FnOnce() + Send + Sync>;

/// Everything outside this module's own logic.
pub trait LockEnv: Send + Sync {
    /// `getClaudeConfigHomeDir()` — the directory the lock lives in.
    fn config_home(&self) -> PathBuf;
    /// `getSessionId()` (`bootstrap/state.ts`).
    fn session_id(&self) -> String;
    /// `process.pid`.
    fn pid(&self) -> i64;
    /// `Date.now()`.
    fn now_ms(&self) -> u64;
    /// `computerUseLock.ts:65-72` — `process.kill(pid, 0)` inside a `try/catch`,
    /// so any failure (including EPERM against a process owned by someone else)
    /// reads as "not running". The legacy comment also records the PID-reuse
    /// window: an unrelated process that inherits the dead owner's pid will look
    /// alive. Reproduced, not fixed.
    fn is_process_running(&self, pid: i64) -> bool;
    /// `logForDebugging`.
    fn log_debug(&self, message: &str);
    /// `registerCleanup(fn)` (`cleanupRegistry.ts:14-17`).
    fn register_cleanup(&self, hook: CleanupHook) -> Unregister;

    /// `getLockPath()` (`computerUseLock.ts:44-46`).
    fn lock_path(&self) -> PathBuf {
        self.config_home().join(LOCK_FILENAME)
    }

    /// Atomic OS create; tests can interleave a competing writer immediately
    /// before this boundary rather than relying on thread timing.
    fn create_lock_file(&self, path: &Path, body: &[u8]) -> std::io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        file.write_all(body)
    }
}

// ---------------------------------------------------------------------------
// Pure state machine, callable with any env
// ---------------------------------------------------------------------------

/// `computerUseLock.ts:34-42` — the runtime type guard.
///
/// Only `sessionId: string` and `pid: number` are required. `acquiredAt` is
/// *not* checked, so a lock file written by an older build without it is still
/// valid. Note the JS `'pid' in value && typeof value.pid === 'number'` pair: a
/// string `"3"` fails, which is what `as_i64()` gives us.
pub fn parse_lock(value: &serde_json::Value) -> Option<ComputerUseLock> {
    let map = value.as_object()?;
    let session_id = map.get("sessionId").and_then(|v| v.as_str())?;
    let pid = map.get("pid").and_then(json_to_i64)?;
    let acquired_at = map
        .get("acquiredAt")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
        .unwrap_or(0);
    Some(ComputerUseLock {
        session_id: session_id.to_owned(),
        pid,
        acquired_at,
    })
}

fn json_to_i64(value: &serde_json::Value) -> Option<i64> {
    // `typeof value.pid === 'number'` admits floats, so a non-integer number
    // still parses; the liveness probe on it will simply fail, which is the
    // stale-lock path.
    value.as_i64().or_else(|| value.as_f64().map(|f| f as i64))
}

/// `computerUseLock.ts:48-56` — read + parse; every failure mode is "no lock":
/// missing file, unreadable, invalid UTF-8, invalid JSON, or a JSON value that
/// fails the guard.
pub fn read_lock(env: &dyn LockEnv) -> Option<ComputerUseLock> {
    let raw = fs::read(env.lock_path()).ok()?;
    let text = String::from_utf8(raw).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&text).ok()?;
    parse_lock(&parsed)
}

/// `computerUseLock.ts:79-87` — atomic create with the `wx` flag.
/// `Ok(true)` = we created it; `Ok(false)` = `EEXIST`; `Err` = anything else,
/// which legacy re-throws and the tool surfaces as a failure.
pub fn try_create_exclusive(env: &dyn LockEnv, lock: &ComputerUseLock) -> Result<bool, String> {
    // `jsonStringify(lock)` over the object literal — key order is declaration
    // order in `tryAcquireComputerUseLock` (`computerUseLock.ts:150-154`), which
    // `json!` preserves because serde_json keeps insertion order only with the
    // `preserve_order` feature. It is not enabled, so the map is sorted; the
    // bytes are machine-read on the other side and never compared, so ordering
    // is not observable.
    let Ok(body) = serde_json::to_vec(&serde_json::json!({
        "sessionId": lock.session_id,
        "pid": lock.pid,
        "acquiredAt": lock.acquired_at,
    })) else {
        return Ok(false);
    };
    let path = env.lock_path();
    match env.create_lock_file(&path, &body) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(format!("{}: {}", path.display(), err)),
    }
}

/// Legacy's `await unlink(p).catch(() => {})`.
fn unlink_quietly(path: &Path) {
    let _ = fs::remove_file(path);
}

/// `computerUseLock.ts:110-122` — check without acquiring.
///
/// `request_access` / `list_granted_applications` reach the tool surface through
/// this (the package's `defersLockAcquire` contract): asking for permission must
/// not fire the enter notification or the overlay. It *does* do stale-PID
/// recovery, so a dead session cannot block `request_access`, and it *never*
/// creates — that is [`try_acquire_lock`]'s job.
pub fn check_lock(env: &dyn LockEnv) -> CheckResult {
    let Some(existing) = read_lock(env) else {
        return CheckResult::Free;
    };
    if existing.session_id == env.session_id() {
        return CheckResult::HeldBySelf;
    }
    if env.is_process_running(existing.pid) {
        return CheckResult::Blocked {
            by: existing.session_id,
        };
    }
    env.log_debug(&stale_message(&existing));
    unlink_quietly(&env.lock_path());
    CheckResult::Free
}

fn stale_message(lock: &ComputerUseLock) -> String {
    format!(
        "Recovering stale computer-use lock from session {} (PID {})",
        lock.session_id, lock.pid
    )
}

/// `computerUseLock.ts:148-195`. `Err` only where legacy re-throws (a non-EEXIST
/// create failure, or a failed `mkdir`).
pub fn try_acquire_lock(env: &dyn LockEnv, on_acquire: &dyn Fn()) -> Result<AcquireResult, String> {
    let session_id = env.session_id();
    let lock = ComputerUseLock {
        session_id: session_id.clone(),
        pid: env.pid(),
        acquired_at: env.now_ms(),
    };

    // `mkdir(getClaudeConfigHomeDir(), {recursive: true})` — the config home
    // itself, not a lock subdirectory.
    fs::create_dir_all(env.config_home())
        .map_err(|err| format!("{}: {}", env.config_home().display(), err))?;

    // Fresh acquisition.
    if try_create_exclusive(env, &lock)? {
        on_acquire();
        return Ok(FRESH);
    }

    let Some(existing) = read_lock(env) else {
        // Corrupt/unparseable — treat as stale: there is no blocking id to
        // report, so nothing to preserve.
        unlink_quietly(&env.lock_path());
        if try_create_exclusive(env, &lock)? {
            on_acquire();
            return Ok(FRESH);
        }
        return Ok(blocked_after_race(env));
    };

    // Already held by this session — re-entrant, no notification, no new hook.
    if existing.session_id == session_id {
        return Ok(REENTRANT);
    }

    // Another live session holds it.
    if env.is_process_running(existing.pid) {
        return Ok(AcquireResult::Blocked {
            by: existing.session_id,
        });
    }

    // Stale: unlink, then retry the exclusive create. If another session is
    // recovering at the same moment, one create wins and the other reads it.
    env.log_debug(&stale_message(&existing));
    unlink_quietly(&env.lock_path());
    if try_create_exclusive(env, &lock)? {
        on_acquire();
        return Ok(FRESH);
    }
    Ok(blocked_after_race(env))
}

/// `(await readLock())?.sessionId ?? 'unknown'` (`computerUseLock.ts:173, 194`).
fn blocked_after_race(env: &dyn LockEnv) -> AcquireResult {
    AcquireResult::Blocked {
        by: read_lock(env)
            .map(|lock| lock.session_id)
            .unwrap_or_else(|| "unknown".to_owned()),
    }
}

/// The state legacy keeps in the module-level `unregisterCleanup` binding
/// (`computerUseLock.ts:14`): the handle for the shutdown hook we registered,
/// present exactly while we believe we hold the lock.
#[derive(Default)]
pub struct HeldHandle {
    unregister: Mutex<Option<Unregister>>,
}

/// `computerUseLock.ts:202-215`.
///
/// The handle is dropped **before** the ownership check, so after a release the
/// cheap local gate is false even if the file on disk turned out to belong to
/// another session. Idempotent: a second call returns `false`.
pub fn release_lock(env: &dyn LockEnv, handle: &HeldHandle) -> bool {
    let unregister = take_handle(handle);
    if let Some(unregister) = unregister {
        unregister();
    }

    let Some(existing) = read_lock(env) else {
        return false;
    };
    if existing.session_id != env.session_id() {
        return false;
    }
    match fs::remove_file(env.lock_path()) {
        Ok(()) => {
            env.log_debug("Released computer-use lock");
            true
        }
        Err(_) => false,
    }
}

fn take_handle(handle: &HeldHandle) -> Option<Unregister> {
    let mut slot = handle
        .unregister
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    slot.take()
}

/// `computerUseLock.ts:94-99` — the registration the `on_acquire` callback
/// performs in the free-function form, exposed so an [`LockHandle`] can install
/// it. Order preserved: unregister the previous handler *first*, so a
/// double-acquire never leaves two live hooks racing to delete one path.
fn install_handler(env: &Arc<dyn LockEnv>, handle: &HeldHandle, release_slot: Arc<HeldHandle>) {
    if let Some(previous) = take_handle(handle) {
        previous();
    }
    let hook_env = Arc::clone(env);
    let unregister = env.register_cleanup(Arc::new(move || {
        // `registerCleanup(async () => { await releaseComputerUseLock() })` —
        // the shutdown path re-enters release, which is idempotent.
        let _ = release_lock(&*hook_env, &release_slot);
    }));
    let mut slot = handle
        .unregister
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(unregister);
}

// ---------------------------------------------------------------------------
// Object form: env + local handle, which is what a caller wires once per
// process and then uses the way `wrapper.tsx` / `cleanup.ts` do.
// ---------------------------------------------------------------------------

/// A lock session: one [`LockEnv`] plus the local "do we hold it" handle.
pub struct LockHandle {
    env: Arc<dyn LockEnv>,
    held: Arc<HeldHandle>,
}

impl Clone for LockHandle {
    fn clone(&self) -> Self {
        Self {
            env: Arc::clone(&self.env),
            held: Arc::clone(&self.held),
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LockHandle {
    pub fn new(env: Arc<dyn LockEnv>) -> Self {
        Self {
            env,
            held: Arc::new(HeldHandle::default()),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn env(&self) -> &Arc<dyn LockEnv> {
        &self.env
    }

    /// `isLockHeldLocally` (`computerUseLock.ts:130-132`) — zero-syscall, so the
    /// per-turn cleanup can skip the disk on a non-computer-use turn
    /// (`cleanup.ts:64-66`).
    pub fn is_lock_held_locally(&self) -> bool {
        self.held
            .unregister
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    pub fn lock_path(&self) -> PathBuf {
        self.env.lock_path()
    }

    pub fn check(&self) -> CheckResult {
        check_lock(&*self.env)
    }

    /// Acquire, and on a fresh success register the shutdown release hook —
    /// legacy does both inside `tryAcquireComputerUseLock`
    /// (`computerUseLock.ts:159-193`).
    pub fn try_acquire(&self) -> Result<AcquireResult, String> {
        let cb_env = Arc::clone(&self.env);
        let cb_held = Arc::clone(&self.held);
        try_acquire_lock(&*self.env, &move || {
            install_handler(&cb_env, &cb_held, Arc::clone(&cb_held));
        })
    }

    pub fn release(&self) -> bool {
        release_lock(&*self.env, &self.held)
    }

    /// Forget the local handle without touching disk. Test teardown for a
    /// handle whose file was planted by another fixture.
    pub fn clear_local_state(&self) {
        let _ = take_handle(&self.held);
    }
}

// ---------------------------------------------------------------------------
// Production environment
// ---------------------------------------------------------------------------

/// The real [`LockEnv`]: filesystem, live PID probe, `CODENESS_CONFIG_DIR` /
/// `~/.codeness`, and a cleanup registry this handle owns — because there is no
/// cross-lane shutdown registry to register with yet, so the owner of the
/// process shutdown path drives [`SystemLockEnv::run_cleanup_functions`].
pub struct SystemLockEnv {
    session_id: Mutex<String>,
    /// Behind an `Arc` because the unregister handle `register_cleanup` returns
    /// must be `'static` (`Unregister = Box<dyn FnOnce() + Send + Sync>`) while
    /// still reaching this list.
    cleanup: Arc<Mutex<Vec<(u64, CleanupHook)>>>,
    next_token: Mutex<u64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SystemLockEnv {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: Mutex::new(session_id.into()),
            cleanup: Arc::new(Mutex::new(Vec::new())),
            next_token: Mutex::new(0),
        }
    }

    /// `getSessionId()` is mutable across a resume/fork, so the owner refreshes
    /// it rather than rebuilding the handle.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn set_session_id(&self, session_id: impl Into<String>) {
        let mut slot = self
            .session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = session_id.into();
    }

    /// `runCleanupFunctions` (`cleanupRegistry.ts:23-25`) for the hooks this env
    /// received. Legacy runs them concurrently; these are independent by
    /// contract (each deletes one file), so sequential is a recorded difference
    /// with no observable effect. Hooks are removed as they are taken, so a hook
    /// cannot double-fire.
    pub fn run_cleanup_functions(&self) {
        let pending = std::mem::take(
            &mut *self
                .cleanup
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for (_, hook) in pending {
            hook();
        }
    }

    pub fn cleanup_hook_count(&self) -> usize {
        self.cleanup
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

impl LockEnv for SystemLockEnv {
    fn config_home(&self) -> PathBuf {
        codeness_config_home()
    }

    fn session_id(&self) -> String {
        self.session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn pid(&self) -> i64 {
        std::process::id() as i64
    }

    fn now_ms(&self) -> u64 {
        crate::computer_use::now_ms()
    }

    fn is_process_running(&self, pid: i64) -> bool {
        // Reuse the lifecycle lane's audited probe rather than a second
        // OpenProcess/kill(0) implementation: it applies the `pid <= 1` guard
        // (`native_installer.ts`-equivalent PID semantics) and maps any
        // failure, including EPERM, to "not running" — the same net behaviour
        // as legacy's blanket `catch { return false }`.
        crate::native_installer::is_process_running(
            &crate::native_installer::SystemProcessProbe,
            pid,
        )
    }

    fn log_debug(&self, message: &str) {
        crate::computer_use::log_debug(message);
    }

    fn register_cleanup(&self, hook: CleanupHook) -> Unregister {
        let token = {
            let mut next = self
                .next_token
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *next += 1;
            *next
        };
        self.cleanup
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((token, Arc::clone(&hook)));
        // Owned handle: the returned closure must be 'static.
        let slot = Arc::clone(&self.cleanup);
        Box::new(move || {
            slot.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .retain(|(t, _)| *t != token);
        })
    }
}

/// `$CODENESS_CONFIG_DIR`, else `~/.codeness`. Same resolution order the settings
/// chain uses (`config.rs:382-387`), duplicated here rather than reached into a
/// private helper of another lane.
pub fn codeness_config_home() -> PathBuf {
    if let Some(value) = std::env::var_os("CODENESS_CONFIG_DIR") {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    crate::config::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".codeness")
}

// ---------------------------------------------------------------------------
// Process-global surface (what `wrapper.tsx`'s acquire and `cleanup.ts`'s
// per-turn release call). Built lazily so the session id is whatever the CLI
// has settled on by the first computer-use tool call.
// ---------------------------------------------------------------------------

/// Install the process-global handle. `main.rs` calls this once, after the
/// session id is known, with a handle built over a [`SystemLockEnv`] (or over a
/// test env when `CODENESS_CONFIG_DIR` points at a tempdir).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_process_handle(handle: LockHandle) {
    let mut slot = process_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(handle);
}

/// Drop the process-global handle without releasing. Test teardown.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_process_handle() {
    let mut slot = process_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = None;
}

fn process_slot() -> &'static Mutex<Option<LockHandle>> {
    static HANDLE: OnceLock<Mutex<Option<LockHandle>>> = OnceLock::new();
    HANDLE.get_or_init(|| Mutex::new(None))
}

/// The installed handle, or a lazily built one over [`SystemLockEnv`] using
/// [`crate::computer_use::session_id`].
fn process_handle() -> LockHandle {
    {
        let slot = process_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(handle) = slot.as_ref() {
            return handle.clone();
        }
    }
    let env = Arc::new(SystemLockEnv::new(crate::computer_use::session_id()));
    let handle = LockHandle::new(env);
    // Note: this installs the *first* handle only. A session id that changes
    // later must be pushed with `set_process_handle`, which is why `main.rs`
    // wires the setter explicitly rather than relying on this fallback.
    let mut slot = process_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    slot.get_or_insert_with(|| handle.clone());
    slot.clone().expect("just inserted")
}

/// `isLockHeldLocally` against the process handle.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_lock_held_locally() -> bool {
    process_handle().is_lock_held_locally()
}

/// The process-global handle itself, cloned. `wrapper`'s acquire gate and
/// `cleanup`'s per-turn release must act on the *same* lock instance; the free
/// helpers above hide the handle, so a `CleanupContext` (which needs the
/// `LockHandle`) reaches it here. Cloning shares the same `HeldHandle`, so
/// `is_lock_held_locally` observes the acquire the gate made.
pub fn process_lock_handle() -> LockHandle {
    process_handle()
}

/// `checkComputerUseLock`.
pub fn check_computer_use_lock() -> CheckResult {
    process_handle().check()
}

/// `tryAcquireComputerUseLock`.
pub fn try_acquire_computer_use_lock() -> Result<AcquireResult, String> {
    process_handle().try_acquire()
}

/// `releaseComputerUseLock`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn release_computer_use_lock() -> bool {
    process_handle().release()
}































































































































































































































































































































































































































































































































































































































































































































































































 
