//! Process, daemon, background-session, and shutdown lifecycle primitives.
//!
//! The module deliberately keeps orchestration out of signal handlers and out of
//! the CLI parser.  Callers can use these small, filesystem-backed primitives
//! from a daemon supervisor or a background-session command without depending on
//! provider/session serialization details.

#[cfg(windows)]
#[path = "windows_process.rs"]
pub(crate) mod windows_process;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const MAX_LIFECYCLE_LOCK_BYTES: u64 = 64 * 1024;
const MAX_BACKGROUND_RECORD_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DAEMON_LEASE_BYTES: u64 = 64 * 1024;
const MAX_WORKTREE_INCLUDE_BYTES: u64 = 1024 * 1024;

fn read_bounded_lifecycle_bytes(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "lifecycle document is not a regular file",
        ));
    }
    read_bounded_lifecycle_bytes_from_reader(file, metadata.len(), max_bytes)
}

fn read_bounded_lifecycle_bytes_from_reader(
    mut reader: impl Read,
    initial_len: u64,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    if initial_len > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "lifecycle document exceeds its size limit",
        ));
    }
    let capacity = usize::try_from(initial_len).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "lifecycle document grew past its size limit",
        ));
    }
    Ok(bytes)
}

fn read_bounded_lifecycle_text(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let bytes = read_bounded_lifecycle_bytes(path, max_bytes)?;
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ShutdownReason {
    Interrupt = 1,
    Terminate = 2,
    Hangup = 3,
}

impl ShutdownReason {
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Interrupt => 130,
            Self::Terminate => 143,
            Self::Hangup => 129,
        }
    }

    fn from_value(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Interrupt),
            2 => Some(Self::Terminate),
            3 => Some(Self::Hangup),
            _ => None,
        }
    }
}

static SIGNAL_STATE: OnceLock<Arc<AtomicU8>> = OnceLock::new();

/// Serialises [`ShutdownController::install`]. Without it two concurrent
/// callers can both observe `SIGNAL_STATE` empty, each publish its own Arc to
/// [`WINDOWS_CTRL_STATE`] and register a second handler; the one whose
/// `SIGNAL_STATE.set` loses then holds a controller no signal will ever reach.
static INSTALL_LOCK: Mutex<()> = Mutex::new(());

#[cfg(windows)]
static WINDOWS_CTRL_STATE: OnceLock<Arc<AtomicU8>> = OnceLock::new();

#[cfg(windows)]
const CTRL_C_EVENT: u32 = 0;
#[cfg(windows)]
const CTRL_BREAK_EVENT: u32 = 1;
#[cfg(windows)]
const CTRL_CLOSE_EVENT: u32 = 2;
#[cfg(windows)]
const CTRL_LOGOFF_EVENT: u32 = 5;
#[cfg(windows)]
const CTRL_SHUTDOWN_EVENT: u32 = 6;

#[cfg(windows)]
type HandlerRoutine = usize;

#[cfg(windows)]
fn windows_ctrl_handler(state: &AtomicU8, ctrl_type: u32) -> bool {
    // First reason wins, mirroring the Unix signal bridge: repeated
    // signals must not change the exit contract while cleanup runs.
    let reason = match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => ShutdownReason::Interrupt,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => ShutdownReason::Terminate,
        _ => return false,
    };
    let _ = state.compare_exchange(0, reason as u8, Ordering::AcqRel, Ordering::Acquire);
    true
}

#[cfg(windows)]
unsafe extern "system" fn windows_ctrl_handler_entry(ctrl_type: u32) -> i32 {
    if let Some(state) = WINDOWS_CTRL_STATE.get()
        && windows_ctrl_handler(state, ctrl_type)
    {
        return 1;
    }
    0
}

/// A PID alone can name a different process after the worker has exited.
/// Windows creation time (UTC ticks) is used as the stable worker identity.
pub(crate) fn process_identity(pid: u32) -> Result<Option<String>> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Ok(None);
    }
    windows_process::identity(pid)
        .with_context(|| format!("could not inspect worker {pid} creation time"))
}

/// The result of asking the OS whether a PID is live.
///
/// `Unknown` exists on purpose. The OS can deny a process query; reading that
/// as "dead" would mark a healthy background job Failed (and let a live
/// daemon's lease be reclaimed) just because a side query went wrong. Anything
/// that destroys state on a negative answer must abstain on `Unknown`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessPresence {
    Alive,
    Dead,
    Unknown,
}

impl ProcessPresence {
    pub const fn is_alive(self) -> bool {
        matches!(self, Self::Alive)
    }
}

impl From<bool> for ProcessPresence {
    fn from(alive: bool) -> Self {
        if alive { Self::Alive } else { Self::Dead }
    }
}

fn process_is_alive(pid: u32) -> bool {
    process_probe(pid).is_alive()
}

/// The terminal restore sequence for graceful shutdown, mirroring legacy
/// `cleanupTerminalModes` (`src/utils/gracefulShutdown.ts:59-136`).
///
/// Order is load-bearing: mouse tracking is disabled FIRST (so the terminal
/// stops sending events while the rest of the teardown runs), then Ink's
/// alt-screen exit is handed to the seed's renderer (see
/// [`graceful_terminal_restore_plan`]), followed by the extended-key,
/// focus, bracketed-paste, cursor-restore, and title/progress clears —
/// exactly the order `gracefulShutdown.ts:64-115` writes them. Every
/// sequence is a no-op on a terminal that does not support it, and the
/// caller writes the plan to stdout only when stdout is a TTY (the
/// `if (!process.stdout.isTTY) return` gate at `gracefulShutdown.ts:60`).
/// This process never enables extended keys, focus reporting, or the
/// tab-status OSC, so three of the legacy sequences have no mode to
/// release and are deliberately omitted: emitting their disables would be
/// dead resets. The sequence set emitted is:
/// - mouse: `ESC[?1006l ESC[?1003l ESC[?1002l ESC[?1000l` (crossterm
///   `DisableMouseCapture`, the same four `CSI ? N l` sequences legacy
///   `DISABLE_MOUSE_TRACKING` at `src/ink/termio/dec.ts:56-60` emits,
///   in the same order)
/// - alt-screen exit: `ESC[?1049l` (crossterm `LeaveAlternateScreen`;
///   legacy `EXIT_ALT_SCREEN` at `dec.ts:46`, emitted by Ink's
///   `unmount()` exactly once — see the plan note below)
/// - bracketed paste: `ESC[?2004l` (crossterm `DisableBracketedPaste`;
///   legacy `DBP` at `dec.ts:40`)
/// - cursor: `ESC[?25h` (legacy `SHOW_CURSOR` at `dec.ts:43`)
/// - iTerm2 progress: `ESC]9;4;0 BEL` (legacy `CLEAR_ITERM2_PROGRESS`,
///   `src/ink/termio/osc.ts:444`)
/// - terminal title: `ESC]0; BEL` (legacy `CLEAR_TERMINAL_TITLE`,
///   `osc.ts:450`; suppressed when `CLAUDE_CODE_DISABLE_TERMINAL_TITLE`
///   is truthy, per `gracefulShutdown.ts:123-131`)
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn graceful_terminal_restore_sequence() -> &'static [u8] {
    b"\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1049l\x1b[?2004l\x1b[?25h\x1b]9;4;0\x07\x1b]0;\x07"
}

/// The ordered steps of the graceful-shutdown terminal restore, factored
/// out of the writer so the ordering is assertable without a terminal.
///
/// Legacy separates two kinds of work in `cleanupTerminalModes`
/// (`gracefulShutdown.ts:59-136`): escape sequences written synchronously
/// via `writeSync(1, …)`, and the Ink instance teardown
/// (`inst.unmount()` + `inst.drainStdin()` + `inst.detachForShutdown()`
/// at `:86-106`). The Rust TUI (`rust/tty.rs`) owns its renderer and
/// guards in the same roles, so the plan returns the steps in the legacy
/// order and the caller executes each against the live objects:
///
/// 1. `DisableMouse` — legacy `writeSync(1, DISABLE_MOUSE_TRACKING)`
///    at `:70`, FIRST so the terminal's round-trip stops injecting
///    events while unmount runs.
/// 2. `InkUnmount` — legacy `inst.unmount()` at `:89` guarded by
///    `isAltScreenActive` (`:87`), with the manual `EXIT_ALT_SCREEN`
///    fallback at `:93` when the reconciler throws. Emits `ESC[?1049l`
///    exactly once; without it, Ink's `signal-exit`-registered unmount
///    would emit the same sequence again inside `forceExit() →
///    process.exit()` and trigger a second DECRC that clobbers the
///    resume hint (`:74-85`).
///    `detachForShutdown` at `:106` marks the instance unmounted so that
///    deferred unmount early-returns.
/// 3. `DrainStdin` — legacy `inst?.drainStdin()` at `:98` and again at
///    `:209` in `forceExit`, catching events queued during unmount.
/// 4. `DisableExtendedKeys` — legacy `writeSync(1,
///    DISABLE_MODIFY_OTHER_KEYS)` (`ESC[>4m`, `csi.ts:319`) and
///    `DISABLE_KITTY_KEYBOARD` (`ESC[<u`, `csi.ts:307`) at `:109-110`
///    (omitted here: this process never enables them).
/// 5. `DisableFocus` — legacy `writeSync(1, DFE)` (`ESC[?1004l`,
///    `dec.ts:42`) at `:112` (omitted for the same reason).
/// 6. `DisableBracketedPaste` — legacy `writeSync(1, DBP)` at `:114`.
/// 7. `ShowCursor` — legacy `writeSync(1, SHOW_CURSOR)` at `:116`.
/// 8. `ClearProgress` — legacy `writeSync(1, CLEAR_ITERM2_PROGRESS)`
///    at `:119`.
/// 9. `ClearTabStatus` — legacy `writeSync(1,
///    wrapForMultiplexer(CLEAR_TAB_STATUS))` at `:121` gated by
///    `supportsTabStatus()` (`USER_TYPE === 'ant'`, `osc.ts:467`)
///    (omitted: this process never enables the OSC 21337 indicator).
/// 10. `ClearTitle` — legacy `CLEAR_TERMINAL_TITLE` at `:129`, or
///     `process.title = ''` on win32 at `:127`, gated by
///     `CLAUDE_CODE_DISABLE_TERMINAL_TITLE` at `:125`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum GracefulTerminalStep {
    DisableMouse,
    InkUnmount,
    DrainStdin,
    DisableExtendedKeys,
    DisableFocus,
    DisableBracketedPaste,
    ShowCursor,
    ClearProgress,
    ClearTabStatus,
    ClearTitle,
}

/// The steps the graceful-shutdown terminal restore performs, in order.
/// See [`GracefulTerminalStep`] for the per-step legacy provenance.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn graceful_terminal_restore_plan() -> [GracefulTerminalStep; 10] {
    [
        GracefulTerminalStep::DisableMouse,
        GracefulTerminalStep::InkUnmount,
        GracefulTerminalStep::DrainStdin,
        GracefulTerminalStep::DisableExtendedKeys,
        GracefulTerminalStep::DisableFocus,
        GracefulTerminalStep::DisableBracketedPaste,
        GracefulTerminalStep::ShowCursor,
        GracefulTerminalStep::ClearProgress,
        GracefulTerminalStep::ClearTabStatus,
        GracefulTerminalStep::ClearTitle,
    ]
}

/// Whether the terminal-title clear from [`graceful_terminal_restore_plan`]
/// should be emitted. Legacy respects `CLAUDE_CODE_DISABLE_TERMINAL_TITLE`:
/// if the user opted out of title changes, the exit path does not clear
/// their existing title either (`gracefulShutdown.ts:123-131`). Pure so
/// the gate is assertable without an env-mutating test.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn should_clear_terminal_title(disable_value: Option<&str>) -> bool {
    !disable_value.is_some_and(env_flag_truthy)
}

/// Legacy's `isEnvTruthy` (`src/utils/envUtils.ts`): `1`, `true`, `yes`,
/// `on` (case-insensitive) are truthy; everything else, including empty,
/// `0`, and `false`, is falsy. Matches `env_flag_debug`'s list above.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn env_flag_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Write [`graceful_terminal_restore_sequence`] to `out` when `out` is a
/// terminal, the caller armed the restore, and the title gate is open.
/// Errors are ignored: the process is already on the way out and a dead
/// terminal (SIGHUP after close) must not panic inside the shutdown path
/// (`gracefulShutdown.ts:132-135` swallows write errors the same way, and
/// `forceExit` at `:193-232` falls back to SIGKILL when `process.exit()`
/// throws `EIO` on a dead TTY).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_graceful_terminal_restore(out: &mut impl Write, armed: bool, is_terminal: bool) {
    if !armed || !is_terminal {
        return;
    }
    if !should_clear_terminal_title(
        std::env::var("CLAUDE_CODE_DISABLE_TERMINAL_TITLE")
            .ok()
            .as_deref(),
    ) {
        // The title leg is gated; write everything before it verbatim and
        // stop, so a terminal the user asked to keep its title keeps it.
        // The sequence is the fixed layout documented on
        // `graceful_terminal_restore_sequence`; the title leg occupies
        // the trailing `ESC]0; BEL` (5 bytes). Preserve the preceding
        // progress-clear BEL so the OSC command remains terminated.
        let sequence = graceful_terminal_restore_sequence();
        let split = sequence.len() - b"\x1b]0;\x07".len();
        let _ = out.write_all(&sequence[..split]);
        let _ = out.flush();
        return;
    }
    let _ = out.write_all(graceful_terminal_restore_sequence());
    let _ = out.flush();
}

/// Probe a PID's presence. See [`ProcessPresence`] for why this is three-valued.
///
/// `pub(crate)` rather than private because `chrome.rs`'s stale-socket sweep
/// needs exactly this answer (`process.kill(pid, 0)` in legacy) and must not
/// carry a second copy of the platform FFI; the `Unknown` discipline that
/// protects a lease here protects a socket file there.
pub(crate) fn process_probe(pid: u32) -> ProcessPresence {
    // A PID outside the OS range cannot exist, so it is definitively stale and
    // needs no probe. This is the same bound `process_identity` applies; asking
    // the OS anyway would turn an impossible value into an inconclusive probe
    // (Windows `tasklist` rejects the filter outright) and wedge the lease.
    if pid == 0 || pid > i32::MAX as u32 {
        return ProcessPresence::Dead;
    }
    match windows_process::presence(pid) {
        Ok(true) => ProcessPresence::Alive,
        Ok(false) => ProcessPresence::Dead,
        Err(_) => ProcessPresence::Unknown,
    }
}

#[derive(Clone, Debug)]
pub struct ShutdownController {
    state: Arc<AtomicU8>,
}

impl ShutdownController {
    /// Install the signal bridge once and return a cheap poll handle.
    pub fn install() -> anyhow::Result<Self> {
        // Re-check under the lock: the first caller publishes SIGNAL_STATE,
        // every later caller must return that same Arc rather than racing to
        // install a second, unreachable one.
        let _install_guard = INSTALL_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(state) = SIGNAL_STATE.get() {
            return Ok(Self {
                state: Arc::clone(state),
            });
        }

        let state = Arc::new(AtomicU8::new(0));

        // Windows has no SIGINT/SIGTERM/SIGHUP; the equivalent is the
        // console control handler (Ctrl+C, Ctrl+Break, window close).
        // Publish the state before installing the
        // handler so a signal arriving during registration sees the
        // populated WINDOWS_CTRL_STATE. Ctrl+C/Ctrl+Break map to
        // Interrupt (130), close/logoff/shutdown map to Terminate
        // (143), mirroring the Unix SIGINT/SIGTERM mapping. The unix
        // `signal_hook` arm and the no-signal fallback were deleted with the
        // non-Windows targets (round 120).
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetConsoleCtrlHandler(handler: HandlerRoutine, add: i32) -> i32;
        }
        let _ = WINDOWS_CTRL_STATE.set(Arc::clone(&state));
        unsafe {
            let installed =
                SetConsoleCtrlHandler(windows_ctrl_handler_entry as *const () as HandlerRoutine, 1);
            if installed == 0 {
                anyhow::bail!("failed to install Windows ctrl handler");
            }
        }

        let _ = SIGNAL_STATE.set(Arc::clone(&state));
        Ok(Self { state })
    }

    pub fn reason(&self) -> Option<ShutdownReason> {
        ShutdownReason::from_value(self.state.load(Ordering::Acquire))
    }

    pub fn requested(&self) -> bool {
        self.reason().is_some()
    }

    /// Produce a cancellation token that can be passed to workers.
    pub fn cancellation_token(&self) -> CancellationToken {
        CancellationToken::from_shutdown_state(Arc::clone(&self.state))
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn token(&self) -> CancellationToken {
        self.cancellation_token()
    }
}

/// Cooperative cancellation for provider, daemon, and child-process loops.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
    shutdown_state: Option<Arc<AtomicU8>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl CancellationToken {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    fn from_shutdown_state(state: Arc<AtomicU8>) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            shutdown_state: Some(state),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
            || self
                .shutdown_state
                .as_ref()
                .and_then(|state| ShutdownReason::from_value(state.load(Ordering::Acquire)))
                .is_some()
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            bail!("operation cancelled")
        }
        Ok(())
    }

    pub fn wait(&self, duration: Duration) -> bool {
        let deadline = std::time::Instant::now() + duration;
        while !self.is_cancelled() {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            thread::sleep((deadline - now).min(Duration::from_millis(10)));
        }
        true
    }
}

/// A filesystem lease used to keep one daemon supervisor per state directory.
#[derive(Debug)]
pub struct DaemonLease {
    path: PathBuf,
    file: Option<File>,
    info: DaemonLeaseInfo,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonLeaseInfo {
    pub pid: u32,
    /// Stable process identity when the platform exposes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_identity: Option<String>,
    pub started_at: u64,
    pub kind: String,
}

/// What a daemon-lease reclaim pass decided, given the two reads the acquire loop
/// takes around its removal. Factored out of [`DaemonLease::acquire`] for the same
/// reason [`registry_lock_is_stale`] and [`resolve_launch_identity`] exist in this
/// file: the arm's judgement is pure, and only the caller's `create_new` race makes
/// it hard to observe. Nothing here spawns a thread or reads a clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaseReclaim {
    /// The lease still holds what we inspected: take it.
    Remove,
    /// Its contents changed under us — a concurrent owner won the `create_new`
    /// race. Benign, so re-observe instead of failing.
    Retry,
    /// Re-observing has been tried as often as [`DAEMON_LEASE_MAX_CHANGES`] allows:
    /// stop and say so rather than spin.
    GiveUp,
}

/// How many times [`DaemonLease::acquire`] will re-observe a lease whose contents
/// keep changing under it. With the arm no longer bailing, this is the only thing
/// bounding that path, so it needs a number; `RegistryLock::acquire` gets the same
/// protection from its `for _ in 0..100` loop, which bounds every arm at once.
const DAEMON_LEASE_MAX_CHANGES: u32 = 100;

fn create_daemon_lease_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const DELETE: u32 = 0x0001_0000;
        // Readers may inspect the owner, but a live lease cannot be modified,
        // renamed or replaced. Delete the same file object when its final
        // handle closes, so an old guard cannot unlink a successor by path.
        const FILE_SHARE_READ: u32 = 1;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        options
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    }
    options.open(path)
}

fn daemon_lease_reclaim(first: Option<&str>, second: Option<&str>, changes: u32) -> LeaseReclaim {
    if first == second {
        return LeaseReclaim::Remove;
    }
    if changes >= DAEMON_LEASE_MAX_CHANGES {
        LeaseReclaim::GiveUp
    } else {
        LeaseReclaim::Retry
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl DaemonLease {
    pub fn acquire(path: impl Into<PathBuf>, kind: impl Into<String>) -> Result<Self> {
        Self::acquire_observing(path, kind, |path| {
            read_bounded_lifecycle_text(path, MAX_DAEMON_LEASE_BYTES).ok()
        })
    }

    /// [`DaemonLease::acquire`] with the reclaim pass's second read supplied by the
    /// caller. Production passes a real re-read; a test can script one observation,
    /// which is the only deterministic way to stand in the gap where a concurrent
    /// owner wins the `create_new` race (the same reason this file factors
    /// [`resolve_launch_identity`] out behind a closure). The first read stays on
    /// disk, so a scripted pass still has to agree with what the loop inspected.
    fn acquire_observing(
        path: impl Into<PathBuf>,
        kind: impl Into<String>,
        mut reread: impl FnMut(&Path) -> Option<String>,
    ) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("could not create lease directory {}", parent.display())
            })?;
        }
        let info = DaemonLeaseInfo {
            pid: std::process::id(),
            process_identity: process_identity(std::process::id())?,
            started_at: timestamp(),
            kind: kind.into(),
        };
        let bytes = serde_json::to_vec_pretty(&info).context("could not encode daemon lease")?;
        let mut attempts = 0;
        let mut changes = 0;
        let mut file = loop {
            match create_daemon_lease_file(&path) {
                Ok(file) => break file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let contents = read_bounded_lifecycle_text(&path, MAX_DAEMON_LEASE_BYTES).ok();
                    let holder = contents
                        .as_deref()
                        .and_then(|value| serde_json::from_str::<DaemonLeaseInfo>(value).ok());
                    let Some(holder) = holder else {
                        bail!("daemon lease already held: {}", path.display());
                    };
                    let live = process_identity(holder.pid)?;
                    let identity_matches =
                        match (holder.process_identity.as_deref(), live.as_deref()) {
                            (Some(expected), Some(actual)) => expected == actual,
                            // Legacy leases are safe to report as held, but are not
                            // reclaimed based on PID alone.
                            _ => false,
                        };
                    if identity_matches {
                        bail!(
                            "daemon lease already held by pid {} (started_at {}, kind {})",
                            holder.pid,
                            holder.started_at,
                            holder.kind
                        );
                    }
                    if holder.process_identity.is_none()
                        && process_probe(holder.pid) != ProcessPresence::Dead
                    {
                        // Alive, or merely unprovable: either way a legacy lease
                        // with no identity must not be reclaimed, because the
                        // holder may still be running.
                        bail!(
                            "daemon lease has legacy live PID {}; refusing reclaim",
                            holder.pid
                        );
                    }
                    // Re-read before removing a stale lease. This prevents a
                    // concurrent owner that won a create_new race from being
                    // removed after the first read.
                    match daemon_lease_reclaim(
                        contents.as_deref(),
                        reread(&path).as_deref(),
                        changes,
                    ) {
                        // The lease is what we came to remove: take it.
                        LeaseReclaim::Remove => {}
                        // A concurrent owner won the race. That is benign, and the
                        // twin arm in `RegistryLock::acquire` re-observes rather than
                        // failing; do the same here instead of turning the race into a
                        // hard error. Re-reading from the top of the loop also means
                        // the next pass sees the winner's live lease and reports
                        // "already held by pid" — the caller's real answer.
                        LeaseReclaim::Retry => {
                            changes += 1;
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        // Still changing after the bound: stop spinning and say so.
                        LeaseReclaim::GiveUp => bail!(
                            "could not acquire daemon lease {} (contents changed \
                             {changes} times while reclaiming)",
                            path.display()
                        ),
                    }
                    if attempts >= 1 {
                        bail!("could not acquire daemon lease {}", path.display());
                    }
                    fs::remove_file(&path).with_context(|| {
                        format!("could not reclaim stale daemon lease {}", path.display())
                    })?;
                    attempts += 1;
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("could not create daemon lease {}", path.display())
                    });
                }
            }
        };
        file.write_all(&bytes)
            .with_context(|| format!("could not write daemon lease {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("could not sync daemon lease {}", path.display()))?;
        Ok(Self {
            path,
            file: Some(file),
            info,
        })
    }

    pub fn info(&self) -> &DaemonLeaseInfo {
        &self.info
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn release(mut self) -> Result<()> {
        self.remove_file()
    }

    fn remove_file(&mut self) -> Result<()> {
        let Some(file) = self.file.take() else {
            return Ok(());
        };
        drop(file);
        // Windows deletes this lease from the owning handle's
        // FILE_FLAG_DELETE_ON_CLOSE. The path must never be re-opened or
        // unlinked here: a stale guard could otherwise remove a successor.
        // Keep the non-Windows test facade's historical cleanup semantics;
        // the shipped CLI is guarded Windows-only at the crate boundary.
        #[cfg(not(windows))]
        match fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("could not release daemon lease {}", self.path.display())
                });
            }
        }
        Ok(())
    }
}

impl Drop for DaemonLease {
    fn drop(&mut self) {
        let _ = self.remove_file();
    }
}

/// A child process with bounded shutdown and a safe default against orphaning.
pub struct ManagedChild {
    child: Child,
    label: String,
    kill_on_drop: bool,
}

impl std::fmt::Debug for ManagedChild {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ManagedChild")
            .field("pid", &self.child.id())
            .field("label", &self.label)
            .field("kill_on_drop", &self.kill_on_drop)
            .finish()
    }
}

impl ManagedChild {
    pub fn spawn(command: &mut Command, label: impl Into<String>) -> Result<Self> {
        let label = label.into();
        let child = command
            .spawn()
            .with_context(|| format!("could not spawn {label}"))?;
        Ok(Self {
            child,
            label,
            kill_on_drop: true,
        })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn detach(&mut self) {
        self.kill_on_drop = false;
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        self.child
            .try_wait()
            .with_context(|| format!("could not poll child {}", self.label))
    }

    /// Request graceful termination, then force kill after `grace`.
    /// `Some(status)` means the child exited; `None` means it survived the
    /// deadline and remains owned by this handle.
    pub fn stop(&mut self, grace: Duration) -> Result<Option<ExitStatus>> {
        if let Some(status) = self.try_wait()? {
            return Ok(Some(status));
        }
        // Windows has no portable SIGTERM equivalent. Allow a cooperative exit
        // until the deadline, then use taskkill to stop the entire tree. The
        // unix `kill -TERM` / `child.kill()` arms were deleted with the
        // non-Windows targets (round 120).
        if let Some(status) = self.wait_timeout(grace)? {
            return Ok(Some(status));
        }
        request_termination(self.child.id(), &self.label)?;
        if let Some(status) = self.wait_timeout(grace)? {
            return Ok(Some(status));
        }
        self.child
            .kill()
            .with_context(|| format!("could not force-kill child {}", self.label))?;
        self.wait_timeout(grace)
    }

    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<ExitStatus>> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            thread::sleep((deadline - now).min(Duration::from_millis(10)));
        }
    }
}

fn request_termination(pid: u32, label: &str) -> Result<()> {
    // Windows taskkill /T terminates the tree (it does not deliver Ctrl+C).
    // The worker should first observe a registry stop request; taskkill is
    // the bounded fallback if it does not respond.
    let status = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T"])
        .status()
        .with_context(|| format!("could not request termination of child {label}"))?;
    if !status.success() {
        bail!("could not request termination of child {label}");
    }
    Ok(())
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if self.kill_on_drop {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Owns the daemon lease and every worker spawned by the daemon.
///
/// The supervisor is intentionally transport-agnostic: the daemon entry point
/// supplies worker commands, while this type guarantees one lease, bounded
/// worker shutdown, and child reaping on every return path.
pub struct DaemonSupervisor {
    lease: DaemonLease,
    workers: Vec<ManagedChild>,
}

impl std::fmt::Debug for DaemonSupervisor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DaemonSupervisor")
            .field("lease", &self.lease.info())
            .field("workers", &self.workers)
            .finish()
    }
}

impl DaemonSupervisor {
    pub fn acquire(lease_path: impl Into<PathBuf>, kind: impl Into<String>) -> Result<Self> {
        Ok(Self {
            lease: DaemonLease::acquire(lease_path, kind)?,
            workers: Vec::new(),
        })
    }

    pub fn lease(&self) -> &DaemonLease {
        &self.lease
    }

    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    pub fn spawn_worker(&mut self, command: &mut Command, label: impl Into<String>) -> Result<u32> {
        let worker = ManagedChild::spawn(command, label)?;
        let pid = worker.id();
        self.workers.push(worker);
        Ok(pid)
    }

    /// Reap workers that already exited and return their statuses.
    pub fn reap_finished(&mut self) -> Result<Vec<(u32, ExitStatus)>> {
        let mut finished = Vec::new();
        let mut remaining = Vec::with_capacity(self.workers.len());
        for mut worker in self.workers.drain(..) {
            let pid = worker.id();
            if let Some(status) = worker.try_wait()? {
                finished.push((pid, status));
            } else {
                remaining.push(worker);
            }
        }
        self.workers = remaining;
        Ok(finished)
    }

    /// Stop the supervisor before its workers, then release the lease.
    ///
    /// Daemon cleanup is ordered supervisor-first: the supervisor is the
    /// termination target (`daemon_stop`'s SIGTERM reaches the lease
    /// owner at `rust/lifecycle.rs:2247`) and it in turn is the only
    /// process that knows its workers' PIDs, so the supervisor stopping
    /// the workers is what transitively stops them — the workers'
    /// `kill_on_drop` reaping in [`ManagedChild`] is the per-child
    /// analogue. `run_daemon` (`:2360`) calls this after its poll loop
    /// observes `shutdown.requested()`, so the ordering is: supervisor's
    /// shutdown flag observed → every worker stopped (first error
    /// preserved while attempting the rest) → lease released.
    pub fn shutdown(&mut self, grace: Duration) -> Result<Vec<(u32, Option<ExitStatus>)>> {
        let mut statuses = shutdown_worker_list(&mut self.workers, grace)?;
        let lease_result = supervisor_shutdown_step(&mut self.lease);
        statuses.push((self.lease.info().pid, current_process_status()));
        lease_result.map(|()| statuses)
    }
}

/// The worker-first-then-lease sequence of daemon shutdown, extracted
/// so the ordering is assertable without spawning processes.
///
/// `daemon_stop` (`rust/lifecycle.rs:2230-2271`) signals the lease owner
/// first — `request_termination(info.pid, "daemon")` at `:2247` — then
/// waits out `grace`, then force-kills the supervisor alone
/// (`force_terminate(info.pid)` at `:2255`), and only then removes the
/// lease file (`:2258-2266`). The supervisor process's own
/// `DaemonSupervisor::shutdown` mirrors it: [`ManagedChild::stop`] on
/// every worker, then the lease removal. Nothing in the legacy tree
/// defines a daemon-supervisor shutdown order (the `src/daemon/` fast
/// path at `src/entrypoints/cli.tsx:164` has no implementation to port
/// — see `.lane/REPORT.md`), so this ordering is the Rust supervisor's
/// documented contract, not a legacy replication.
fn shutdown_worker_list(
    workers: &mut Vec<ManagedChild>,
    grace: Duration,
) -> Result<Vec<(u32, Option<ExitStatus>)>> {
    let mut statuses = Vec::with_capacity(workers.len());
    let mut first_error = None;
    for worker in workers.iter_mut() {
        let pid = worker.id();
        match worker.stop(grace) {
            Ok(status) => statuses.push((pid, status)),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
                statuses.push((pid, None));
            }
        }
    }
    workers.clear();
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(statuses)
}

fn supervisor_shutdown_step(lease: &mut DaemonLease) -> Result<()> {
    lease.remove_file()
}

/// The supervisor's own success status for the final `shutdown()` entry.
///
/// `ExitStatus` is opaque and only constructible from a child on Windows, so a
/// supervisor that just ran its own shutdown is not reaped as a child of itself:
/// `None`. Legacy's unix `ExitStatus::from_raw(0)` arm was deleted with the
/// non-Windows targets (round 120).
fn current_process_status() -> Option<ExitStatus> {
    None
}

// Longer than the worker's 10-second registration wait. Expiry only means the
// launch handoff timed out, not that an unregistered process is proven dead.
const BACKGROUND_REGISTRATION_GRACE_SECS: u64 = 30;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundState {
    Starting,
    Running,
    Stopping,
    Exited,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundSessionRecord {
    pub id: String,
    pub pid: Option<u32>,
    /// Windows worker creation time (UTC ticks). Older records without this
    /// value are read-only: never signal an unverified reused PID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_identity: Option<String>,
    pub started_at: u64,
    pub updated_at: u64,
    pub state: BackgroundState,
    pub command: Vec<String>,
    pub cwd: Option<String>,
    pub log_path: Option<String>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

impl BackgroundSessionRecord {
    pub fn new(id: impl Into<String>, command: Vec<String>) -> Result<Self> {
        let id = id.into();
        validate_lifecycle_id(&id)?;
        let now = timestamp();
        Ok(Self {
            id,
            pid: None,
            process_identity: None,
            started_at: now,
            updated_at: now,
            state: BackgroundState::Starting,
            command,
            cwd: None,
            log_path: None,
            exit_code: None,
            error: None,
        })
    }

    pub fn touch(&mut self) {
        self.updated_at = timestamp();
    }
}

/// Per-session JSON registry for `--background`, `ps`, `logs`, `attach`, and
/// `kill` integrations. Each record is independently atomically replaced, so
/// one session cannot corrupt another record.
#[derive(Clone, Debug)]
pub struct BackgroundSessionRegistry {
    root: PathBuf,
}

impl BackgroundSessionRegistry {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)
            .with_context(|| format!("could not create background registry {}", root.display()))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn register(&self, record: &BackgroundSessionRecord) -> Result<()> {
        validate_lifecycle_id(&record.id)?;
        let _lock = RegistryLock::acquire(self.lock_path(&record.id))?;
        let path = self.path_for(&record.id);
        if path.exists() {
            bail!("background session already exists: {}", record.id);
        }
        self.write_unlocked(record)
    }

    pub fn load(&self, id: &str) -> Result<BackgroundSessionRecord> {
        validate_lifecycle_id(id)?;
        let _lock = RegistryLock::acquire(self.lock_path(id))?;
        self.read_unlocked(id)
    }

    fn read_unlocked(&self, id: &str) -> Result<BackgroundSessionRecord> {
        let path = self.path_for(id);
        let contents = read_bounded_lifecycle_text(&path, MAX_BACKGROUND_RECORD_BYTES)
            .with_context(|| format!("could not read background session {}", id))?;
        let record: BackgroundSessionRecord = serde_json::from_str(&contents)
            .with_context(|| format!("invalid background session record {}", path.display()))?;
        if record.id != id {
            bail!(
                "background record {} contains a different id",
                path.display()
            );
        }
        Ok(record)
    }

    fn load_after_launch(&self, id: &str) -> Result<BackgroundSessionRecord> {
        // The record is committed with temp-file + atomic rename. During the
        // launch handoff the worker polls the same record frequently, so taking
        // the registry lock here can starve the short-lived parent. Reads are
        // safe without the lock because readers see either the old complete
        // file or the new complete file, never a partial write.
        for attempt in 0..100 {
            match self.read_unlocked(id) {
                Ok(record) => return Ok(record),
                Err(error)
                    if attempt < 99
                        && (error
                            .to_string()
                            .contains("could not read background session")
                            || error.to_string().contains("invalid background session")) =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("launch load retry loop always returns")
    }

    pub fn update(&self, record: &BackgroundSessionRecord) -> Result<()> {
        validate_lifecycle_id(&record.id)?;
        let _lock = RegistryLock::acquire(self.lock_path(&record.id))?;
        if !self.path_for(&record.id).exists() {
            bail!("background session does not exist: {}", record.id);
        }
        self.write_unlocked(record)
    }

    fn update_after_worker_exit(&self, record: &BackgroundSessionRecord) -> Result<()> {
        for attempt in 0..100 {
            match self.update(record) {
                Ok(()) => return Ok(()),
                Err(error)
                    if error
                        .to_string()
                        .contains("background session is being modified")
                        && attempt < 99 =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("worker registry update retry loop always returns")
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn remove(&self, id: &str) -> Result<()> {
        validate_lifecycle_id(id)?;
        let _lock = RegistryLock::acquire(self.lock_path(id))?;
        match fs::remove_file(self.path_for(id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                Err(error).with_context(|| format!("could not remove background session {id}"))
            }
        }
    }

    pub fn list(&self) -> Result<Vec<BackgroundSessionRecord>> {
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            let _lock = RegistryLock::acquire(self.lock_path(id))?;
            let contents = read_bounded_lifecycle_text(&path, MAX_BACKGROUND_RECORD_BYTES)
                .with_context(|| format!("could not read background record {}", path.display()))?;
            let record: BackgroundSessionRecord = serde_json::from_str(&contents)
                .with_context(|| format!("invalid background record {}", path.display()))?;
            if record.id != id {
                bail!(
                    "background record {} contains a different id",
                    path.display()
                );
            }
            records.push(record);
        }
        records.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
        Ok(records)
    }

    fn path_for(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    fn lock_path(&self, id: &str) -> PathBuf {
        self.root.join(format!(".{id}.lock"))
    }

    fn write_unlocked(&self, record: &BackgroundSessionRecord) -> Result<()> {
        let path = self.path_for(&record.id);
        let bytes =
            serde_json::to_vec_pretty(record).context("could not encode background record")?;
        let mut temporary = tempfile::NamedTempFile::new_in(&self.root).with_context(|| {
            format!(
                "could not create a temporary file in {}",
                self.root.display()
            )
        })?;
        temporary
            .write_all(&bytes)
            .with_context(|| format!("could not write {}", temporary.path().display()))?;
        if let Ok(metadata) = fs::metadata(&path) {
            temporary
                .as_file()
                .set_permissions(metadata.permissions())?;
        }
        temporary.as_file().sync_all().ok();
        temporary
            .persist(&path)
            .map_err(|error| error.error)
            .with_context(|| format!("could not commit {}", path.display()))?;
        Ok(())
    }
}

/// How long the registry holds a per-session lock in the normal case, and the
/// hard ceiling after which a lock that cannot prove its holder is alive is
/// treated as abandoned. A lock is only ever held for one atomic record write,
/// so this is orders of magnitude above any real critical section.
const REGISTRY_LOCK_MAX_AGE_SECS: u64 = 30;

/// The payload of a registry lock file.
///
/// A bare PID cannot prove liveness on Windows — the OS recycles PIDs — so a
/// lock left behind by a crashed process could otherwise never be reclaimed
/// once its PID happened to be reused by anything else. The recorded creation
/// identity makes "is this still my holder?" decidable; the timestamp is only a
/// backstop for payloads written by an older build (no identity at all).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RegistryLockPayload {
    pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<String>,
    taken_at: u64,
}

impl RegistryLockPayload {
    /// The payload of the process taking the lock. The caller's own creation
    /// identity is resolved once per process and cached: on Windows resolving it
    /// spawns PowerShell, which must not repeat on every lock acquisition.
    fn current() -> Self {
        Self {
            pid: std::process::id(),
            identity: current_process_identity().map(str::to_owned),
            taken_at: timestamp(),
        }
    }

    /// Parse a lock file. Anything that is not the current JSON form is read as
    /// a legacy `"<pid>"` payload; something that is not even that (empty or
    /// unreadable) yields pid 0 with no identity, which the staleness rule
    /// treats as abandoned. A lock this build cannot interpret must never wedge
    /// a session forever.
    fn parse(contents: Option<&str>) -> Self {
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
                };
            }
        }
        Self {
            pid: 0,
            identity: None,
            taken_at: 0,
        }
    }

    fn encode(&self) -> String {
        // Serialisation of this struct cannot fail; a lock file is not worth an
        // error path of its own.
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Our own creation identity, computed at most once per process.
fn current_process_identity() -> Option<&'static str> {
    static IDENTITY: OnceLock<Option<String>> = OnceLock::new();
    IDENTITY
        .get_or_init(|| process_identity(std::process::id()).ok().flatten())
        .as_deref()
}

/// Age of a lock in seconds, preferring the recorded `taken_at` and falling back
/// to the file's mtime for a legacy payload that predates the timestamp field.
/// An unreadable mtime ages the lock out completely, so the session can never be
/// wedged by a lock file this build cannot interpret.
///
/// The mtime arm subtracts at full `Duration` precision and truncates to seconds
/// only at the end, deliberately — taking `as_secs()` on the mtime first quantises
/// the result upward by up to a whole second, so a lock written 0.3 ms ago read as
/// a second old. Here that is a ~1-in-30 distortion of [`REGISTRY_LOCK_MAX_AGE_SECS`]
/// rather than the mutual-exclusion hole it was in `session.rs:2065-2077`, where the
/// same arithmetic met a grace of exactly one second; it is fixed because the shape
/// is wrong, not because this call could steal a live writer's lock.
/// See [`lock_age_secs_at`] for the rest of the contract, and
/// `age_is_not_truncated_before_it_is_subtracted` for the boundary.
fn lock_age_secs(payload: &RegistryLockPayload, path: &Path) -> u64 {
    lock_age_secs_at(
        // A clock before the epoch reads as age 0 on both arms, which is what
        // `timestamp()`'s `unwrap_or_default()` did before this function was
        // split: a lock is honoured rather than stolen, and the caller's retry
        // loop fails closed. Deliberate divergence from `session.rs:2079-2088`,
        // which fully ages this case instead; pinned by
        // `an_unreadable_clock_honours_the_lock_rather_than_stealing_it`.
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO),
        payload,
        path,
    )
}

/// [`lock_age_secs`] with the decision clock passed in.
///
/// This is the whole of the age arithmetic, and the live path reaches it through
/// [`lock_age_secs`], a one-line clock read over this function — so nothing that
/// decides a lock's age is outside a test's control. The split exists because the
/// defect it guards is phase-of-the-second: the truncated form only mis-ages a
/// lock when the write and the decision land on either side of a whole second,
/// which against the live clock is a coin land every few thousand attempts rather
/// than something a test may rely on. So the boundary is *driven* here with a
/// synthetic `now`, exactly as `session.rs:2103` does.
fn lock_age_secs_at(now: Duration, payload: &RegistryLockPayload, path: &Path) -> u64 {
    // `taken_at` is written in whole seconds by [`timestamp`], so this arm subtracts
    // a floored stamp from a full-precision clock and can be wrong by just under a
    // second in EITHER direction: the error is `frac(t_write) - frac(t_decide)`, so a
    // lock 1.999 s old can read as 1 s and one 0.9998 s old can read as 0 s. Bounded
    // by the same under-one-second quantum as the mtime arm below, and here against
    // [`REGISTRY_LOCK_MAX_AGE_SECS`] = 30. Deliberately NOT fixed: closing it means
    // widening the field to milliseconds, which makes every seconds-granularity
    // payload already on disk read as ~1.7e9 s old — instantly reclaimable, so the
    // upgrade would steal live writers' locks. Full trade, with the algebra asserted
    // rather than claimed, in `taken_at_is_second_granularity_on_purpose`.
    if payload.taken_at > 0 {
        return now
            .saturating_sub(Duration::from_secs(payload.taken_at))
            .as_secs();
    }
    match fs::metadata(path).and_then(|metadata| metadata.modified()) {
        Ok(modified) => modified
            .duration_since(std::time::UNIX_EPOCH)
            // `saturating_sub` keeps a future-dated mtime (clock skew, or a lock
            // written by a faster clock) at age 0, i.e. honoured rather than stolen.
            .map(|since| now.saturating_sub(since).as_secs())
            .unwrap_or(u64::MAX),
        Err(_) => u64::MAX,
    }
}

/// Pure staleness decision, so the PID-reuse logic is testable without racing
/// the process table.
///
/// * holder PID has a recorded identity: the lock is stale unless that identity
///   still matches, which covers both "gone" and "PID recycled".
/// * legacy payload with no identity: a live PID is honoured only up to
///   `max_age_secs`; after that the lock is abandoned rather than permanent.
fn registry_lock_is_stale(
    payload: &RegistryLockPayload,
    holder_alive: bool,
    identity_matches: bool,
    age_secs: u64,
    max_age_secs: u64,
) -> bool {
    if payload.identity.is_some() {
        return !identity_matches;
    }
    !holder_alive || age_secs >= max_age_secs
}

#[derive(Debug)]
struct RegistryLock {
    #[cfg(not(windows))]
    path: PathBuf,
    /// Retaining the handle closes the create-before-payload stale-lock race.
    /// Windows also deletes this exact file object on close.
    _file: File,
    /// The exact bytes written to the lock file. [`Drop`] compares them before
    /// unlinking so a lock that was judged stale and replaced by another owner
    /// is not deleted out from under its new holder.
    #[cfg(not(windows))]
    token: String,
}

impl RegistryLock {
    fn acquire(path: PathBuf) -> Result<Self> {
        let payload = RegistryLockPayload::current();
        let bytes = payload.encode();
        for _ in 0..100 {
            match create_registry_lock_file(&path) {
                Ok(mut file) => {
                    file.write_all(bytes.as_bytes()).with_context(|| {
                        format!("could not write registry lock {}", path.display())
                    })?;
                    file.sync_all().ok();
                    return Ok(Self {
                        #[cfg(not(windows))]
                        path,
                        _file: file,
                        #[cfg(not(windows))]
                        token: bytes.clone(),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let contents =
                        read_bounded_lifecycle_text(&path, MAX_LIFECYCLE_LOCK_BYTES).ok();
                    let holder = RegistryLockPayload::parse(contents.as_deref());
                    let live_identity = process_identity(holder.pid)?;
                    let identity_matches =
                        match (holder.identity.as_deref(), live_identity.as_deref()) {
                            (Some(expected), Some(actual)) => expected == actual,
                            _ => false,
                        };
                    if !registry_lock_is_stale(
                        &holder,
                        process_is_alive(holder.pid),
                        identity_matches,
                        lock_age_secs(&holder, &path),
                        REGISTRY_LOCK_MAX_AGE_SECS,
                    ) {
                        bail!("background session is being modified: {}", path.display());
                    }
                    // Re-read before removing: a concurrent owner that won the
                    // create_new race must not have its fresh lock deleted.
                    if read_bounded_lifecycle_text(&path, MAX_LIFECYCLE_LOCK_BYTES).ok() != contents
                    {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    match fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(remove_error)
                            if remove_error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(remove_error)
                            if remove_error.kind() == std::io::ErrorKind::PermissionDenied =>
                        {
                            // A newly-created Windows owner retains a handle
                            // that deliberately denies delete/rename while it
                            // writes the payload. Re-read after the short
                            // initialization window instead of treating that
                            // live owner as a terminal cleanup failure.
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        Err(remove_error) => {
                            return Err(remove_error).with_context(|| {
                                format!("could not reclaim registry lock {}", path.display())
                            });
                        }
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("could not create registry lock {}", path.display())
                    });
                }
            }
        }
        bail!("could not acquire registry lock {}", path.display())
    }
}

fn create_registry_lock_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const DELETE: u32 = 0x0001_0000;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        options
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    }
    options.open(path)
}

impl Drop for RegistryLock {
    fn drop(&mut self) {
        // Windows deletes the exact owned file object on final-handle close.
        // The Unix fallback removes only the matching token and keeps the
        // historical rename-before-check protection.
        #[cfg(not(windows))]
        {
            static RELEASE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let Some(name) = self.path.file_name().and_then(|name| name.to_str()) else {
                return;
            };
            let seq = RELEASE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let private = self
                .path
                .with_file_name(format!(".{name}.release.{}.{seq}", std::process::id()));
            if fs::rename(&self.path, &private).is_err() {
                return;
            }
            if read_bounded_lifecycle_text(&private, MAX_LIFECYCLE_LOCK_BYTES)
                .ok()
                .as_deref()
                == Some(self.token.as_str())
            {
                let _ = fs::remove_file(&private);
            } else {
                let _ = fs::rename(&private, &self.path);
            }
        }
    }
}

/// Launch a supervised background request. The worker, rather than the short-lived
/// caller, owns the model process and writes its terminal status to disk.
/// `request_args` must be the ordinary foreground CLI arguments (without --bg).
/// Resolve a freshly spawned worker's stable process identity without ever
/// confusing "cannot tell yet" with "gone".
///
/// Windows queries the kernel creation FILETIME through an owned process
/// handle, avoiding shell/CIM ambiguity. A missing identity plus Alive/Unknown
/// must surface an error, not a false death certificate. Only a definitive
/// Dead probe may collapse a query failure to None.
fn launch_identity(pid: u32) -> Result<Option<String>> {
    resolve_launch_identity(process_identity(pid), || process_probe(pid))
}

fn resolve_launch_identity(
    identity: Result<Option<String>>,
    presence: impl FnOnce() -> ProcessPresence,
) -> Result<Option<String>> {
    match identity {
        Ok(Some(identity)) => Ok(Some(identity)),
        Ok(None) => match presence() {
            ProcessPresence::Dead => Ok(None),
            ProcessPresence::Alive => {
                bail!("worker is alive but its creation identity is unavailable")
            }
            ProcessPresence::Unknown => bail!("worker creation identity and liveness are unknown"),
        },
        Err(error) => {
            if presence() == ProcessPresence::Dead {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}

pub fn start_background(
    registry: &BackgroundSessionRegistry,
    executable: &Path,
    id: &str,
    request_args: &[String],
    cwd: &Path,
) -> Result<BackgroundSessionRecord> {
    validate_lifecycle_id(id)?;
    if !cwd.is_dir() {
        bail!(
            "background working directory does not exist: {}",
            cwd.display()
        );
    }
    if request_args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--bg" | "--background" | "--lifecycle-background-worker"
        ) || arg.starts_with("--bg=")
            || arg.starts_with("--background=")
    }) {
        bail!("background request must not recursively start a worker");
    }
    let log_path = fs::canonicalize(registry.root())?.join(format!("{id}.log"));
    let executable = fs::canonicalize(executable)?;
    let cwd = fs::canonicalize(cwd)?;
    let mut record = BackgroundSessionRecord::new(
        id,
        std::iter::once(executable.to_string_lossy().into_owned())
            .chain(request_args.iter().cloned())
            .collect(),
    )?;
    record.cwd = Some(cwd.to_string_lossy().into_owned());
    record.log_path = Some(log_path.to_string_lossy().into_owned());
    // Reserve the identifier before spawning to avoid two callers adopting one PID.
    registry.register(&record)?;
    let launched = (|| -> Result<u32> {
        let log = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&log_path)
            .with_context(|| format!("could not create background log {}", log_path.display()))?;
        let mut command = Command::new(executable);
        command
            .arg("--lifecycle-background-worker")
            .arg(registry.root())
            .arg(id)
            .arg("--")
            .args(request_args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        let mut child = ManagedChild::spawn(&mut command, "background worker")?;
        let pid = child.id();
        let Some(identity) = launch_identity(pid)? else {
            // Only a worker the OS no longer reports as alive can be unnamed,
            // so this really is "exited before we could record it" — never a
            // transient probe miss.
            bail!("background worker exited before its identity could be recorded");
        };
        record.process_identity = Some(identity);
        record.pid = Some(pid);
        record.state = BackgroundState::Running;
        record.touch();
        // Publish PID before detaching. A failed write or a registration that
        // lost to timeout/completion must reap the child, not detach it.
        if !registry.update_if_active(&record)? {
            bail!("background worker registration was superseded for {id}");
        }
        child.detach();
        Ok(pid)
    })();
    match launched {
        Ok(_) => registry.load_after_launch(id),
        Err(error) => {
            record.state = BackgroundState::Failed;
            record.error = Some(format!("{error:#}"));
            record.touch();
            // Do not replace a timeout or worker completion committed while
            // the launching process was delayed.
            let _ = registry.update_if_active(&record)?;
            Err(error)
        }
    }
}

/// Worker entry point: receives `root id -- foreground-args...` from start_background.
/// Its own PID remains in the registry; it never writes protocol output to stdout.
pub fn run_background_worker(
    registry: &BackgroundSessionRegistry,
    executable: &Path,
    id: &str,
    args: &[String],
    shutdown: &ShutdownController,
) -> Result<i32> {
    // The launching process must publish the PID and creation identity before
    // this worker runs the request (which may finish before CIM can inspect it).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut record = loop {
        let record = registry.load(id)?;
        if record.pid == Some(std::process::id()) && record.process_identity.is_some() {
            break record;
        }
        if !matches!(
            record.state,
            BackgroundState::Starting | BackgroundState::Running
        ) || std::time::Instant::now() >= deadline
        {
            bail!("background worker {id} was not registered with its process identity");
        }
        thread::sleep(Duration::from_millis(20));
    };
    let log_path = PathBuf::from(
        record
            .log_path
            .as_deref()
            .context("missing background log")?,
    );
    let log = OpenOptions::new().append(true).open(log_path)?;
    let mut command = Command::new(executable);
    command
        .args(args)
        .current_dir(record.cwd.as_deref().context("missing background cwd")?)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    let result = (|| -> Result<i32> {
        if shutdown.requested() {
            return Ok(shutdown.reason().map_or(1, ShutdownReason::exit_code));
        }
        let mut child = ManagedChild::spawn(&mut command, "background request")?;
        loop {
            if let Some(status) = child.wait_timeout(Duration::from_millis(50))? {
                return Ok(status.code().unwrap_or(1));
            }
            if shutdown.requested() || registry.load(id)?.state == BackgroundState::Stopping {
                break;
            }
        }
        record.state = BackgroundState::Stopping;
        record.touch();
        registry.update(&record)?;
        let status = child.stop(Duration::from_secs(2))?;
        Ok(shutdown.reason().map_or_else(
            || {
                status
                    .and_then(|status| status.code())
                    .filter(|code| *code != 0)
                    .unwrap_or(130)
            },
            ShutdownReason::exit_code,
        ))
    })();
    // The worker must commit a terminal state even if a short-lived `ps`
    // process is holding the per-session lock at this exact moment. The
    // in-memory record already contains the immutable launch metadata, so use
    // it as a safe fallback and let update_after_worker_exit retry the write.
    record = match registry.load(id) {
        Ok(current) => current,
        Err(_) => record,
    };
    record.state = if result.as_ref().is_ok_and(|code| *code == 0) {
        BackgroundState::Exited
    } else {
        BackgroundState::Failed
    };
    record.exit_code = result.as_ref().ok().copied();
    record.error = result
        .as_ref()
        .err()
        .map(|error| format!("{error:#}"))
        .or_else(|| {
            result
                .as_ref()
                .ok()
                .filter(|code| **code != 0)
                .map(|code| format!("background request exited with status {code}"))
        });
    record.touch();
    registry.update_after_worker_exit(&record)?;
    result
}

impl BackgroundSessionRegistry {
    /// Update only while still active; preserves worker completion during launch races.
    fn update_if_active(&self, record: &BackgroundSessionRecord) -> Result<bool> {
        for attempt in 0..100 {
            match self.update_if_active_once(record) {
                Ok(value) => return Ok(value),
                Err(error)
                    if error
                        .to_string()
                        .contains("background session is being modified")
                        && attempt < 99 =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("update retry loop always returns")
    }

    fn update_if_active_once(&self, record: &BackgroundSessionRecord) -> Result<bool> {
        let _lock = RegistryLock::acquire(self.lock_path(&record.id))?;
        let current: BackgroundSessionRecord = serde_json::from_slice(
            &read_bounded_lifecycle_bytes(&self.path_for(&record.id), MAX_BACKGROUND_RECORD_BYTES)?,
        )?;
        if matches!(
            current.state,
            BackgroundState::Exited | BackgroundState::Failed
        ) || (current.state == BackgroundState::Stopping
            && record.state == BackgroundState::Running)
        {
            return Ok(false);
        }
        self.write_unlocked(record)?;
        Ok(true)
    }

    /// Expire an unregistered launch under the same lock used to publish its
    /// PID. The candidate observed by refresh may already be out of date, so
    /// only the latest state and timestamp can authorize this transition.
    fn expire_registration_at(&self, id: &str, now: u64) -> Result<BackgroundSessionRecord> {
        validate_lifecycle_id(id)?;
        let _lock = RegistryLock::acquire(self.lock_path(id))?;
        let mut record = self.read_unlocked(id)?;
        if record.state == BackgroundState::Starting
            && record.pid.is_none()
            && record.process_identity.is_none()
            && now
                .checked_sub(record.updated_at)
                .is_some_and(|age| age >= BACKGROUND_REGISTRATION_GRACE_SECS)
        {
            record.state = BackgroundState::Failed;
            record.error = Some("background worker registration timed out before PID and process identity were recorded".into());
            record.updated_at = now;
            self.write_unlocked(&record)?;
        }
        Ok(record)
    }

    /// Report unexpected exits even if a worker is killed externally. Terminal
    /// records stay available for `ps` and `logs`, rather than disappearing.
    /// Unregistered launches instead fail after a conservative registration
    /// grace period; that diagnosis makes no claim about process liveness.
    ///
    /// For registered workers, only a *definitive* "gone" answer marks Failed.
    /// When the OS probe is inconclusive the record is returned unchanged:
    /// the display can be stale, the persisted outcome may not.
    pub fn refresh(&self, id: &str) -> Result<BackgroundSessionRecord> {
        self.refresh_at(id, timestamp())
    }

    fn refresh_at(&self, id: &str, now: u64) -> Result<BackgroundSessionRecord> {
        let mut record = self.load(id)?;
        if record.state == BackgroundState::Starting && record.pid.is_none() {
            return self.expire_registration_at(id, now);
        }
        if matches!(
            record.state,
            BackgroundState::Starting | BackgroundState::Running | BackgroundState::Stopping
        ) {
            let identity_matches = match (record.pid, record.process_identity.as_deref()) {
                // `ps` is called from a fresh short-lived process on every
                // refresh. On Windows, resolving creation time by spawning
                // PowerShell is too expensive for that hot path. Liveness is
                // sufficient for display; `stop` performs the authoritative
                // creation-time check immediately before signaling. Legacy's
                // unix `process_identity` arm was deleted with the non-Windows
                // targets (round 120).
                (Some(pid), Some(_)) => process_probe(pid),
                // Old records deliberately become stale instead of allowing a
                // PID-only action, so no probe is needed.
                _ => ProcessPresence::Dead,
            };
            if identity_matches == ProcessPresence::Unknown {
                return Ok(record);
            }
            if identity_matches == ProcessPresence::Dead {
                // A worker commits its terminal record immediately before its
                // process exits. Give that commit (and a transient Windows
                // process-table observation) a short window before declaring
                // the record stale; otherwise `ps` can turn a successful job
                // into Failed during the final write.
                // Allow the worker several seconds to commit its terminal
                // record after the OS process table reports it as gone.
                for _ in 0..200 {
                    thread::sleep(Duration::from_millis(25));
                    record = self.load(id)?;
                    if !matches!(
                        record.state,
                        BackgroundState::Starting
                            | BackgroundState::Running
                            | BackgroundState::Stopping
                    ) {
                        return Ok(record);
                    }
                    let still_matches = match (record.pid, record.process_identity.as_deref()) {
                        (Some(pid), Some(_)) => process_probe(pid),
                        _ => ProcessPresence::Dead,
                    };
                    // Alive: the worker is still running. Unknown: we cannot
                    // prove otherwise, so leave the record alone rather than
                    // destroying a good outcome with a failed side probe.
                    if still_matches != ProcessPresence::Dead {
                        return Ok(record);
                    }
                }
                record.state = BackgroundState::Failed;
                record.error = Some(if record.process_identity.is_none() {
                    "background worker record has no process identity; refusing PID reuse".into()
                } else {
                    "background worker exited or process identity changed".into()
                });
                record.touch();
                let _ = self.update_if_active(&record)?;
                record = self.load(id)?;
            }
        }
        Ok(record)
    }

    pub fn read_log(&self, id: &str, limit: usize) -> Result<Vec<u8>> {
        let record = self.load(id)?;
        let path = record.log_path.context("background session has no log")?;
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(
            size.saturating_sub(limit.min(1024 * 1024) as u64),
        ))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Stream a background session log until its worker reaches a terminal
    /// state. Existing output is replayed first, then newly appended bytes are
    /// forwarded as they become available. This is the headless equivalent of
    /// attaching to a background session: it never takes over the worker's
    /// stdin or sends signals.
    pub fn follow_log(
        &self,
        id: &str,
        output: &mut impl Write,
        poll_interval: Duration,
    ) -> Result<BackgroundSessionRecord> {
        let mut record = self.load(id)?;
        let path = PathBuf::from(
            record
                .log_path
                .as_deref()
                .context("background session has no log")?,
        );
        let mut file = loop {
            match OpenOptions::new().read(true).open(&path) {
                Ok(file) => break file,
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && matches!(
                            record.state,
                            BackgroundState::Starting
                                | BackgroundState::Running
                                | BackgroundState::Stopping
                        ) =>
                {
                    record = self.refresh(id)?;
                    if matches!(
                        record.state,
                        BackgroundState::Exited | BackgroundState::Failed
                    ) {
                        return Err(error).with_context(|| {
                            format!("background log disappeared: {}", path.display())
                        });
                    }
                    thread::sleep(poll_interval);
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("could not open background log {}", path.display())
                    });
                }
            }
        };
        let mut offset = 0u64;
        loop {
            let current = self.refresh(id)?;
            offset = copy_log_tail(&mut file, offset, output)?;
            output.flush()?;
            if matches!(
                current.state,
                BackgroundState::Exited | BackgroundState::Failed
            ) {
                // The worker writes its terminal registry record immediately
                // after its child exits. Read once more so bytes flushed by
                // the child just before exit cannot be stranded behind the
                // terminal-state observation.
                let _ = copy_log_tail(&mut file, offset, output)?;
                output.flush()?;
                return Ok(current);
            }
            thread::sleep(poll_interval);
        }
    }

    /// Stop an active worker; refresh translates unexpected termination into Failed.
    /// A completed worker cannot be signaled again (its PID may have been reused).
    pub fn stop(&self, id: &str, grace: Duration) -> Result<BackgroundSessionRecord> {
        let mut record = self.refresh(id)?;
        if !matches!(
            record.state,
            BackgroundState::Starting | BackgroundState::Running | BackgroundState::Stopping
        ) {
            return Ok(record);
        }
        let pid = record.pid.context("background worker has no PID yet")?;
        let expected_identity = record
            .process_identity
            .clone()
            .context("background worker record has no process identity; refusing to signal")?;
        if process_identity(pid)?.as_deref() != Some(expected_identity.as_str()) {
            record.state = BackgroundState::Failed;
            record.error =
                Some("background worker process identity changed; refusing to signal".into());
            record.touch();
            let _ = self.update_if_active(&record)?;
            return self.load(id);
        }
        record.state = BackgroundState::Stopping;
        record.touch();
        if !self.update_if_active(&record)? {
            return self.load(id);
        }
        if process_identity(pid)?.as_deref() == Some(expected_identity.as_str()) {
            // The unix `request_termination` + grace loop lived here; on Windows
            // `stop` uses taskkill `/T` (non-Windows arm deleted, round 120).
            let deadline = std::time::Instant::now() + grace;
            while process_identity(pid)?.as_deref() == Some(expected_identity.as_str())
                && std::time::Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(100));
            }
            if process_identity(pid)?.as_deref() == Some(expected_identity.as_str()) {
                force_terminate(pid)?;
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while process_identity(pid)?.as_deref() == Some(expected_identity.as_str())
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(100));
        }
        self.refresh(id)
    }
}

fn copy_log_tail(file: &mut File, offset: u64, output: &mut impl Write) -> Result<u64> {
    let size = file.metadata()?.len();
    if size <= offset {
        return Ok(offset);
    }
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::with_capacity((size - offset).min(1024 * 1024) as usize);
    file.take(size - offset).read_to_end(&mut bytes)?;
    output.write_all(&bytes)?;
    Ok(offset + bytes.len() as u64)
}

fn force_terminate(pid: u32) -> Result<()> {
    let args = ["/F", "/T", "/PID", &pid.to_string()];
    let status = Command::new("taskkill").args(args).status()?;
    if !status.success() {
        bail!("could not force-stop worker {pid}");
    }
    Ok(())
}

/// Chrome native messaging frames contain one little-endian u32 length and a JSON body.
/// A clean EOF before a new header closes the host; a partial header/body is an error.
///
/// A one-shot read off a transport the caller already holds. It is NOT a drop-in
/// for the native-host stdin loop, and the difference is load-bearing: here an
/// out-of-range length is an `Err`, whereas legacy's `ChromeMessageReader`
/// resolves that case to `null` — the same value as EOF — logs one line, and
/// sends Chrome no frame (`chromeNativeHost.ts:480-485`), which is what
/// [`crate::chrome::pump_chrome_stdin`] reproduces. Routing host stdin through
/// this helper would turn a silent disconnect into a reported failure.
///
/// This helper is reached only from its own test today; nothing wires either
/// path to a real stream.
///
/// The body is decoded into [`JsValue`], not `serde_json::Value`, because the
/// host re-serializes foreign tool_response / notification / tool_request
/// payloads it did not create (`chromeNativeHost.ts:301,323,404`) and
/// `serde_json` diverges from `JSON.stringify` on exactly that data: `-0` prints
/// as `-0.0`, `1e400` is a hard parse error where V8 yields `Infinity` and then
/// `null`, and integer-like object keys are not hoisted ahead of insertion
/// order. Measured against live V8 in
/// `.tmp-vim-probe/chromeq2/ORACLE.md` (cases D1-D9).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_chrome_frame(input: &mut impl Read) -> Result<Option<crate::chrome::JsValue>> {
    match crate::chrome::read_chrome_frame_bytes(input) {
        Ok(body) => {
            let text = String::from_utf8_lossy(&body);
            let value = crate::chrome::js_parse(&text).map_err(|e| {
                anyhow::anyhow!("Chrome native message body is not valid JSON: {}", e.msg)
            })?;
            if !matches!(value, crate::chrome::JsValue::Object(_)) {
                bail!("Chrome native message must be a JSON object");
            }
            Ok(Some(value))
        }
        // A clean EOF before a header is the documented "Chrome disconnected".
        Err(crate::chrome::ChromeFrameRead::Eof) => Ok(None),
        Err(crate::chrome::ChromeFrameRead::InvalidLength(length)) => {
            bail!("Chrome native message length out of range: {length}");
        }
        Err(crate::chrome::ChromeFrameRead::Truncated) => {
            bail!("Chrome native message truncated mid-frame");
        }
        Err(crate::chrome::ChromeFrameRead::Malformed) => {
            bail!("Chrome native message body is not valid JSON");
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_chrome_frame(output: &mut impl Write, value: &crate::chrome::JsValue) -> Result<()> {
    if !matches!(value, crate::chrome::JsValue::Object(_)) {
        bail!("Chrome native message must be a JSON object");
    }
    crate::chrome::send_chrome_message(output, &crate::chrome::js_stringify(value))
        .map_err(anyhow::Error::from)
}

/// A worktree is owned by Git; never remove its directory directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitWorktree {
    pub path: PathBuf,
    pub branch: String,
    pub created: bool,
}

/// The launch checkout a worktree was branched from — the two record fields
/// legacy's `createWorktreeForSession` fills after the add
/// (`src/utils/worktree.ts:739-762`).
///
/// - `original_branch` is the branch of the launch directory (`getBranch()`,
///   read before anything is created, `:739`). A detached `HEAD` is `None`,
///   not the `"HEAD"` sentinel `getBranch()` returns: a sentinel is not a
///   branch name, and the record type is `Option<String>`.
/// - `original_head_commit` is the commit the worktree was branched from: the
///   launch repository's `HEAD` for a new worktree (`baseSha`, `:371`) or the
///   existing worktree's own `HEAD` when one is resumed (`existingHead`,
///   `:242-253`, `:742`).
///
/// Both are `None` when the probe failed. Nothing is guessed: this value is
/// persisted into the session transcript and later compared against real
/// history by `countWorktreeChanges`, so a placeholder would be a lie about
/// the repository rather than a harmless default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorktreeOrigin {
    pub original_branch: Option<String>,
    pub original_head_commit: Option<String>,
}

/// Worktree slugs are user-visible names but become both a directory and a
/// branch suffix. Keep the same conservative character set as the legacy
/// implementation while allowing slash-separated names for compatibility.
pub fn validate_worktree_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        bail!("worktree name must be between 1 and 64 characters");
    }
    for segment in name.split('/') {
        if segment.is_empty() || matches!(segment, "." | "..") {
            bail!("worktree name contains an empty or traversal segment");
        }
        if !segment.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        }) {
            bail!(
                "worktree name segments may contain only letters, digits, dots, underscores, and dashes"
            );
        }
    }
    Ok(())
}

/// Generate a stable-enough name for the legacy `--worktree` form without an
/// explicit slug. The session id is created later, so this only needs to avoid
/// collisions between concurrent invocations.
pub fn default_worktree_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "session-{}-{}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn repository_root(repository: &Path) -> Result<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(repository)
        .output()
        .context("--worktree requires git installed and a git repository")?;
    if !output.status.success() {
        bail!("--worktree requires a git repository");
    }
    let common = PathBuf::from(String::from_utf8(output.stdout)?.trim());
    let common = if common.is_absolute() {
        common
    } else {
        repository.join(common)
    };
    let common = fs::canonicalize(&common).with_context(|| {
        format!(
            "could not resolve git common directory {}",
            common.display()
        )
    })?;
    Ok(git_compatible_path(
        common
            .parent()
            .map(Path::to_path_buf)
            .context("git common directory has no repository root")?,
    ))
}

fn git_compatible_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let value = path.to_string_lossy();
        if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = value.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn flatten_worktree_name(name: &str) -> String {
    name.replace('/', "+")
}

/// One `.worktreeinclude` line after legacy's clean-up: trim, drop blank lines
/// and `#` comments (`src/utils/worktree.ts:402-408`).
fn worktree_include_pattern_lines(content: &str) -> Vec<String> {
    content
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

/// `logForDebugging` sink for the worktree steps: this build has no debug-log
/// file, so lines surface on stderr under `CLAUDE_DEBUG` (the convention
/// `bridge_debug` documents at `lifecycle.rs:4472-4479`).
fn worktree_debug(message: &str) {
    if env_flag_debug() {
        eprintln!("codeness: {message}");
    }
}

/// Legacy logs a failed post-creation step at `{ level: 'warn' }` and keeps
/// going — a copy failure never aborts the worktree
/// (`src/utils/worktree.ts:485-495`) and a symlink failure never aborts the
/// directory loop (`:125-136`).
fn worktree_warn(message: &str) {
    eprintln!("codeness: warning: {message}");
}

/// `git ls-files --others --ignored --exclude-standard` in `repository`: the
/// gitignored-but-untracked entries `.worktreeinclude` may draw from
/// (`src/utils/worktree.ts:413-417`). With no `dirs`, fully-ignored
/// directories stay collapsed to a single `dir/` entry (`--directory`,
/// `:410-412`); with `dirs`, that second scoped call expands them (`:459-471`).
/// `None` mirrors legacy's "git failed or printed nothing" arms (`:418-420`,
/// `:472`).
fn worktree_gitignored_entries(repository: &Path, dirs: &[String]) -> Option<Vec<String>> {
    let mut command = Command::new("git");
    command.args(["ls-files", "--others", "--ignored", "--exclude-standard"]);
    if dirs.is_empty() {
        command.arg("--directory");
    } else {
        command.arg("--").args(dirs);
    }
    let output = command.current_dir(repository).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(
        stdout
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Whether a collapsed `dir/` entry must be expanded because a
/// `.worktreeinclude` pattern could target a path inside it
/// (`src/utils/worktree.ts:430-458`): the pattern's literal path prefix is the
/// directory, the directory falls under an anchored glob's literal prefix, or
/// the directory itself matches a pattern (`dir` keeps its trailing `/`, as in
/// legacy).
fn worktree_include_expands_dir(
    patterns: &[String],
    matcher: &crate::git_state::Gitignore,
    dir: &str,
) -> bool {
    let targets_inside = patterns.iter().any(|pattern| {
        let normalized = pattern.strip_prefix('/').unwrap_or(pattern);
        if normalized.starts_with(dir) {
            return true;
        }
        match normalized.find(['*', '?', '[']) {
            Some(index) if index > 0 => dir.starts_with(&normalized[..index]),
            _ => false,
        }
    });
    targets_inside || matcher.is_ignored(dir.trim_end_matches('/'), true)
}

/// `copyWorktreeIncludeFiles` (`src/utils/worktree.ts:391`): copy the files the
/// repository's `.worktreeinclude` selects into a new worktree, preserving
/// relative paths.
///
/// The filter rule is legacy's, and it is an AND: a file must be **both**
/// matched by a `.worktreeinclude` pattern **and** gitignored
/// (`src/utils/worktree.ts:380-382`). The candidate set is therefore
/// `git ls-files --others --ignored --exclude-standard` (`:413-417`) — tracked
/// files are already checked out in the worktree, and untracked-but-not-ignored
/// files are never copied even when a pattern names them.
///
/// Best-effort throughout, matching legacy exactly: a missing
/// `.worktreeinclude` is a no-op (`:396-400`), an empty pattern list is a no-op
/// (`:406-408`), a failing or empty `ls-files` is a no-op (`:418-420`), and a
/// failed per-file copy is logged and skipped without stopping the loop or
/// unwinding the copies already made (`:485-495`).
pub fn copy_worktree_include_files(repository: &Path, worktree: &Path) -> Vec<String> {
    let Ok(content) = read_bounded_lifecycle_text(
        &repository.join(".worktreeinclude"),
        MAX_WORKTREE_INCLUDE_BYTES,
    ) else {
        return Vec::new();
    };
    let patterns = worktree_include_pattern_lines(&content);
    if patterns.is_empty() {
        return Vec::new();
    }
    let Some(entries) = worktree_gitignored_entries(repository, &[]) else {
        return Vec::new();
    };
    let matcher = crate::git_state::Gitignore::parse(&patterns.join("\n"));
    // `--directory` emits collapsed dirs with a trailing slash; everything else
    // is an individual file (`src/utils/worktree.ts:425-428`).
    let collapsed: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.ends_with('/'))
        .map(String::as_str)
        .collect();
    let mut files: Vec<String> = entries
        .iter()
        .filter(|entry| !entry.ends_with('/') && matcher.is_ignored(entry.as_str(), false))
        .cloned()
        .collect();
    let dirs_to_expand: Vec<String> = collapsed
        .iter()
        .copied()
        .filter(|dir| worktree_include_expands_dir(&patterns, &matcher, dir))
        .map(str::to_owned)
        .collect();
    if !dirs_to_expand.is_empty() {
        if let Some(expanded) = worktree_gitignored_entries(repository, &dirs_to_expand) {
            for file in expanded {
                if !file.ends_with('/') && matcher.is_ignored(&file, false) {
                    files.push(file);
                }
            }
        }
    }
    let mut copied = Vec::new();
    for relative in files {
        let destination = worktree.join(&relative);
        let outcome = match destination.parent() {
            Some(parent) => fs::create_dir_all(parent)
                .and_then(|()| fs::copy(repository.join(&relative), &destination).map(|_| ())),
            None => fs::copy(repository.join(&relative), &destination).map(|_| ()),
        };
        match outcome {
            Ok(()) => copied.push(relative),
            Err(error) => worktree_warn(&format!("failed to copy {relative} to worktree: {error}")),
        }
    }
    if !copied.is_empty() {
        worktree_debug(&format!(
            "copied {} files from .worktreeinclude: {}",
            copied.len(),
            copied.join(", ")
        ));
    }
    copied
}

/// `containsPathTraversal` (`src/utils/path.ts:133-135`): a `..` segment
/// anywhere in the configured relative directory.
fn contains_parent_segment(path: &str) -> bool {
    path.split(['/', '\\']).any(|segment| segment == "..")
}

fn symlink_directory(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source, destination)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(source, destination)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (source, destination);
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// `symlinkDirectories` (`src/utils/worktree.ts:102-138`): link configured
/// directories (typically `node_modules`) from the main repository into the new
/// worktree so they are not duplicated on disk.
///
/// Skips match legacy exactly: a `..` segment is refused with a warning
/// (`:109-115`, `src/utils/path.ts:133`), a source that does not exist yet and
/// an already-existing destination are skipped silently (`:127-129`), and any
/// other failure is logged as a warning and the loop continues (`:130-136`).
pub fn symlink_worktree_directories(repository: &Path, worktree: &Path, dirs: &[String]) {
    for dir in dirs {
        if contains_parent_segment(dir) {
            worktree_warn(&format!(
                "skipping symlink for {dir:?}: path traversal detected"
            ));
            continue;
        }
        let source = repository.join(dir);
        let destination = worktree.join(dir);
        // Legacy's `ENOENT: source doesn't exist yet (expected - skip silently)`
        // arm (`:127-128`) is checked up front because Windows creates a
        // dangling directory symlink instead of failing with ENOENT.
        if fs::symlink_metadata(&source).is_err() {
            continue;
        }
        match symlink_directory(&source, &destination) {
            Ok(()) => worktree_debug(&format!(
                "symlinked {dir} from main repository to worktree to avoid disk bloat"
            )),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => worktree_warn(&format!("failed to symlink {dir}: {error}")),
        }
    }
}

/// `settings.worktree.symlinkDirectories` (`src/utils/worktree.ts:581-582`),
/// read from the merged settings chain with the repository as the project root
/// so the project/local layers resolve from the repository even when the
/// process cwd is nested. Best-effort: an unreadable chain yields no links.
fn worktree_symlink_directories(repository: &Path) -> Vec<String> {
    let Ok(base) = crate::config::SettingsPaths::resolve() else {
        return Vec::new();
    };
    let paths = crate::config::SettingsPaths {
        cwd: repository.to_path_buf(),
        ..base
    };
    let policy = crate::config::local_policy_sources(&paths);
    let enabled = crate::config::enabled_setting_sources();
    let settings =
        crate::config::load_settings_with_errors(&paths, &enabled, &policy, None).settings;
    settings
        .get("worktree")
        .and_then(|worktree| worktree.get("symlinkDirectories"))
        .and_then(serde_json::Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The two `performPostCreationSetup` steps this build ports
/// (`src/utils/worktree.ts:510`): symlink the configured directories
/// (`:580-585`, first) and copy `.worktreeinclude` matches (`:587-588`,
/// second). Legacy runs both only for a newly created worktree, never when an
/// existing one is resumed (`:746-754`), and never rolls the worktree back.
pub fn apply_worktree_post_creation_setup(repository: &Path, worktree: &Path) {
    let dirs = worktree_symlink_directories(repository);
    if !dirs.is_empty() {
        symlink_worktree_directories(repository, worktree, &dirs);
    }
    let _ = copy_worktree_include_files(repository, worktree);
}

/// `git rev-parse HEAD` in `directory`, `None` when the commit cannot be read
/// (not a checkout, unborn `HEAD`, no such directory, git missing).
fn git_head_commit(directory: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(directory)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!commit.is_empty()).then_some(commit)
}

pub fn create_git_worktree(repository: &Path, name: &str) -> Result<GitWorktree> {
    create_git_worktree_with_origin(repository, name).map(|(worktree, _origin)| worktree)
}

/// [`create_git_worktree`] plus the [`WorktreeOrigin`] a session record needs to
/// describe the worktree it just entered.
///
/// The branch is read from `repository` before anything is created, because
/// legacy captures `originalBranch` first (`src/utils/worktree.ts:739`) — after
/// `git worktree add` the launch directory still holds the same branch, but
/// reading it up front is what makes the value provably pre-worktree. The
/// commit is read after the creation: a new worktree reports the launch `HEAD`
/// it was branched from, a resumed one reports its own `HEAD`.
///
/// The branch probe is the one place that must not see a verbatim path.
/// `main.rs`'s `--worktree` startup passes `std::env::current_dir()`, which is
/// plain, but `EnterWorktree` hands over `Workspace::root()` — canonicalized,
/// i.e. `\\?\C:\…` on Windows — and `git rev-parse` rejects that prefix. So the
/// probe runs on the de-verbatim'd path (the same one `git worktree add` gets
/// a few lines down).
pub fn create_git_worktree_with_origin(
    repository: &Path,
    name: &str,
) -> Result<(GitWorktree, WorktreeOrigin)> {
    validate_worktree_name(name)?;
    let root = repository_root(repository)?;
    let launch_dir = git_compatible_path(repository.to_path_buf());
    let original_branch = crate::session::current_git_branch(&launch_dir);
    let slug = flatten_worktree_name(name);
    let path = root.join(".claude").join("worktrees").join(&slug);
    let branch = format!("worktree-{slug}");
    if path.exists() {
        if !path.is_dir() {
            bail!(
                "existing worktree path is not a directory: {}",
                path.display()
            );
        }
        let status = Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(&path)
            .output()?;
        if !status.status.success() || status.stdout != b"true\n" && status.stdout != b"true\r\n" {
            bail!(
                "existing worktree path is not a git worktree: {}",
                path.display()
            );
        }
        if !crate::worktree_git::is_registered_worktree(&root, &path).map_err(anyhow::Error::msg)? {
            bail!(
                "existing worktree path is not registered as a usable worktree in this repository: {}",
                path.display()
            );
        }
        // Resume: legacy reports the head the worktree already has, not the
        // launch repository's (`:242-253`).
        let origin = WorktreeOrigin {
            original_branch,
            original_head_commit: git_head_commit(&path),
        };
        let branch = crate::worktree_git::symbolic_head_branch(&path).unwrap_or_default();
        return Ok((
            GitWorktree {
                path,
                branch,
                created: false,
            },
            origin,
        ));
    }
    fs::create_dir_all(path.parent().context("missing worktree parent")?)?;
    crate::worktree_git::create_worktree_preserving_branch(&root, &path, &branch)
        .map_err(anyhow::Error::msg)?;
    // `performPostCreationSetup` runs only for a newly created worktree
    // (`src/utils/worktree.ts:746-754`). Both steps are best-effort, so a
    // failure here never turns a successful `git worktree add` into an error.
    apply_worktree_post_creation_setup(&root, &path);
    // Read the checkout so a surviving branch records its current tip; a new
    // branch still records the launch HEAD it was based on.
    let origin = WorktreeOrigin {
        original_branch,
        original_head_commit: git_head_commit(&path),
    };
    let branch = crate::worktree_git::symbolic_head_branch(&path).unwrap_or_default();
    Ok((
        GitWorktree {
            path,
            branch,
            created: true,
        },
        origin,
    ))
}

/// Keep user worktrees by default. Removal requires a separately confirmed call.
pub fn remove_git_worktree(repository: &Path, worktree: &GitWorktree) -> Result<()> {
    remove_git_worktree_forced(repository, worktree, false)
}

/// Remove a worktree, optionally discarding its uncommitted changes.
/// `git worktree remove` refuses a dirty worktree unless `--force` is passed,
/// so a forced removal must forward the flag to git as well.
pub fn remove_git_worktree_forced(
    repository: &Path,
    worktree: &GitWorktree,
    force: bool,
) -> Result<()> {
    let root = repository_root(repository)?;
    let expected = root.join(".claude").join("worktrees");
    let actual = git_compatible_path(fs::canonicalize(&worktree.path)?);
    if !actual.starts_with(&expected) || actual.parent() != Some(expected.as_path()) {
        bail!("worktree path is outside the repository worktree directory");
    }
    let mut command = Command::new("git");
    command.arg("worktree").arg("remove");
    if force {
        command.arg("--force");
    }
    let output = command.arg(&worktree.path).current_dir(&root).output()?;
    if !output.status.success() {
        bail!(
            "git worktree remove failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// `--tmux` is POSIX-only in legacy; the Windows port never probes for tmux.
/// The user-facing refusal (colour, `Error:` prefix) is rendered by the
/// `TmuxRefusal` path in `main.rs`; this helper only carries the message.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn ensure_tmux_supported() -> Result<()> {
    bail!("--tmux is not supported on Windows")
}

/// Parsed remote-control destination. Transport/authentication remains above
/// this module; this type prevents malformed destinations entering a supervisor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteEndpoint {
    pub scheme: String,
    pub authority: String,
    pub path: String,
}

impl RemoteEndpoint {
    pub fn parse(value: &str) -> Result<Self> {
        let parsed = reqwest::Url::parse(value)
            .with_context(|| format!("invalid remote endpoint: {value}"))?;
        let (scheme, remainder) = value
            .split_once("://")
            .context("remote endpoint must use scheme://host")?;
        if !matches!(scheme, "http" | "https" | "ws" | "wss") {
            bail!("unsupported remote endpoint scheme: {scheme}");
        }
        if parsed.username() != "" || parsed.password().is_some() {
            bail!("remote endpoint cannot contain embedded credentials");
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            bail!("remote endpoint cannot contain a query or fragment");
        }
        let authority_end = remainder.find('/').unwrap_or(remainder.len());
        let authority = &remainder[..authority_end];
        if authority.is_empty() || authority.chars().any(char::is_whitespace) {
            bail!("remote endpoint host is empty or invalid");
        }
        let path = if authority_end == remainder.len() {
            "/".to_owned()
        } else {
            remainder[authority_end..].to_owned()
        };
        Ok(Self {
            scheme: scheme.to_owned(),
            authority: authority.to_owned(),
            path,
        })
    }

    pub fn as_url(&self) -> String {
        format!("{}://{}{}", self.scheme, self.authority, self.path)
    }
}

/// Read the process-wide signal state after the main run has flushed state.
pub fn requested_reason() -> Option<ShutdownReason> {
    SIGNAL_STATE
        .get()
        .and_then(|state| ShutdownReason::from_value(state.load(Ordering::Acquire)))
}

// ---------------------------------------------------------------------------
// background housekeeping (`src/utils/backgroundHousekeeping.ts`)
// ---------------------------------------------------------------------------

/// `backgroundHousekeeping.ts:26` -- recurring cleanup every 24 hours.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const RECURRING_CLEANUP_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;

/// `backgroundHousekeeping.ts:29` -- very slow operations start ten minutes
/// after startup.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const VERY_SLOW_OPS_DELAY_MS: u64 = 10 * 60 * 1000;

/// `backgroundHousekeeping.ts:46-48` -- an interaction in the last minute
/// defers the slow operations again.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const INTERACTION_QUIET_WINDOW_MS: i64 = 60 * 1000;

/// `backgroundHousekeeping.ts:44-75`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum HousekeepingOp {
    CleanupOldMessageFiles,
    CleanupOldVersions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SlowOpDecision {
    Defer,
    Run(HousekeepingOp),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_defer_very_slow_ops(
    is_interactive: bool,
    last_interaction_ms: i64,
    now_ms: i64,
) -> bool {
    is_interactive && last_interaction_ms > now_ms.saturating_sub(INTERACTION_QUIET_WINDOW_MS)
}

/// The two slow operations run in order, with the message sweep once per
/// session (`needsCleanup` in legacy).
#[derive(Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BackgroundHousekeeping {
    needs_cleanup: bool,
}

impl Default for BackgroundHousekeeping {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BackgroundHousekeeping {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self {
            needs_cleanup: true,
        }
    }

    pub fn needs_cleanup(&self) -> bool {
        self.needs_cleanup
    }

    pub fn next(
        &mut self,
        is_interactive: bool,
        last_interaction_ms: i64,
        now_ms: i64,
    ) -> SlowOpDecision {
        if should_defer_very_slow_ops(is_interactive, last_interaction_ms, now_ms) {
            return SlowOpDecision::Defer;
        }
        if self.needs_cleanup {
            self.needs_cleanup = false;
            return SlowOpDecision::Run(HousekeepingOp::CleanupOldMessageFiles);
        }
        SlowOpDecision::Run(HousekeepingOp::CleanupOldVersions)
    }
}

/// `backgroundHousekeeping.ts:85` -- recurring cleanup is ant-only.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn recurring_cleanup_enabled(user_type: Option<&str>) -> bool {
    user_type == Some("ant")
}

/// `cleanup.ts:22` -- the default retention window.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_CLEANUP_PERIOD_DAYS: u64 = 30;

/// `cleanup.ts:25-30` -- `Date.now() - cleanupPeriodDays * 86_400_000`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn cleanup_cutoff_ms(now_ms: i64, cleanup_period_days: Option<u64>) -> i64 {
    let days = cleanup_period_days.unwrap_or(DEFAULT_CLEANUP_PERIOD_DAYS);
    // The retention comes from a settings file, so it is not trusted to fit
    // the arithmetic: a huge value saturates to the oldest representable
    // instant, which (like legacy's Invalid Date) prunes nothing.
    let period_ms = i64::try_from(days)
        .unwrap_or(i64::MAX)
        .saturating_mul(24 * 60 * 60 * 1000);
    now_ms.saturating_sub(period_ms)
}

/// `gracefulShutdown.ts:418-429` -- the failsafe scales with the SessionEnd
/// hook budget but never drops below five seconds.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SHUTDOWN_FAILSAFE_MIN_MS: u64 = 5000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SHUTDOWN_FAILSAFE_HEADROOM_MS: u64 = 3500;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn shutdown_failsafe_timeout_ms(session_end_timeout_ms: u64) -> u64 {
    (session_end_timeout_ms + SHUTDOWN_FAILSAFE_HEADROOM_MS).max(SHUTDOWN_FAILSAFE_MIN_MS)
}

// ---------------------------------------------------------------------------
// SDK event queue (`src/utils/sdkEventQueue.ts`)
// ---------------------------------------------------------------------------

/// `sdkEventQueue.ts:74` -- drop-oldest cap.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SDK_EVENT_QUEUE_CAPACITY: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SdkTaskStatus {
    Completed,
    Failed,
    Stopped,
}

impl SdkTaskStatus {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SdkSessionState {
    Idle,
    Running,
    RequiresAction,
}

impl SdkSessionState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::RequiresAction => "requires_action",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SdkUsage {
    pub total_tokens: u64,
    pub tool_uses: u64,
    pub duration_ms: u64,
}

/// One legacy `SdkEvent`; the optional fields mirror the per-variant shapes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SdkEvent {
    pub subtype: String,
    pub task_id: Option<String>,
    pub tool_use_id: Option<String>,
    pub description: Option<String>,
    pub usage: Option<SdkUsage>,
    pub last_tool_name: Option<String>,
    pub summary: Option<String>,
    pub status: Option<String>,
    pub output_file: Option<String>,
    pub task_type: Option<String>,
    pub workflow_name: Option<String>,
    pub prompt: Option<String>,
    pub state: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SdkEvent {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn task_started(task_id: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            subtype: "task_started".to_string(),
            task_id: Some(task_id.into()),
            description: Some(description.into()),
            ..Self::default()
        }
    }

    pub fn task_progress(
        task_id: impl Into<String>,
        description: impl Into<String>,
        usage: SdkUsage,
    ) -> Self {
        Self {
            subtype: "task_progress".to_string(),
            task_id: Some(task_id.into()),
            description: Some(description.into()),
            usage: Some(usage),
            ..Self::default()
        }
    }

    /// `sdkEventQueue.ts:114-133` -- `output_file` and `summary` default to the
    /// empty string, not omission.
    pub fn task_terminated(
        task_id: impl Into<String>,
        status: SdkTaskStatus,
        tool_use_id: Option<&str>,
        summary: Option<&str>,
        output_file: Option<&str>,
        usage: Option<SdkUsage>,
    ) -> Self {
        Self {
            subtype: "task_notification".to_string(),
            task_id: Some(task_id.into()),
            tool_use_id: tool_use_id.map(str::to_string),
            summary: Some(summary.unwrap_or("").to_string()),
            status: Some(status.as_str().to_string()),
            output_file: Some(output_file.unwrap_or("").to_string()),
            usage,
            ..Self::default()
        }
    }

    pub fn session_state_changed(state: SdkSessionState) -> Self {
        Self {
            subtype: "session_state_changed".to_string(),
            state: Some(state.as_str().to_string()),
            ..Self::default()
        }
    }

    /// The wire shape: `type: "system"`, then the subtype and whatever optionals
    /// the variant carries.
    pub fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("type".to_string(), serde_json::json!("system"));
        map.insert("subtype".to_string(), serde_json::json!(self.subtype));
        let strings = [
            ("task_id", &self.task_id),
            ("tool_use_id", &self.tool_use_id),
            ("description", &self.description),
            ("last_tool_name", &self.last_tool_name),
            ("summary", &self.summary),
            ("status", &self.status),
            ("output_file", &self.output_file),
            ("task_type", &self.task_type),
            ("workflow_name", &self.workflow_name),
            ("prompt", &self.prompt),
            ("state", &self.state),
        ];
        for (key, value) in strings {
            if let Some(value) = value {
                map.insert(key.to_string(), serde_json::json!(value));
            }
        }
        if let Some(usage) = self.usage {
            map.insert(
                "usage".to_string(),
                serde_json::json!({
                    "total_tokens": usage.total_tokens,
                    "tool_uses": usage.tool_uses,
                    "duration_ms": usage.duration_ms,
                }),
            );
        }
        serde_json::Value::Object(map)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SdkEventEnvelope {
    pub event: SdkEvent,
    pub uuid: String,
    pub session_id: String,
}

/// `sdkEventQueue.ts:75-101` -- only headless sessions enqueue; the TUI never
/// drains, so it must never accumulate.
#[derive(Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SdkEventQueue {
    non_interactive: bool,
    events: VecDeque<SdkEvent>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SdkEventQueue {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(non_interactive: bool) -> Self {
        Self {
            non_interactive,
            events: VecDeque::new(),
        }
    }

    pub fn enqueue(&mut self, event: SdkEvent) -> bool {
        if !self.non_interactive {
            return false;
        }
        if self.events.len() >= SDK_EVENT_QUEUE_CAPACITY {
            self.events.pop_front();
        }
        self.events.push_back(event);
        true
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// `drainSdkEvents`: splice the queue and stamp `uuid` + `session_id` on
    /// every event; the uuid source is injected so tests stay deterministic.
    pub fn drain(
        &mut self,
        session_id: &str,
        mut mint_uuid: impl FnMut() -> String,
    ) -> Vec<SdkEventEnvelope> {
        if self.events.is_empty() {
            return Vec::new();
        }
        let events: Vec<SdkEvent> = self.events.drain(..).collect();
        events
            .into_iter()
            .map(|event| SdkEventEnvelope {
                event,
                uuid: mint_uuid(),
                session_id: session_id.to_string(),
            })
            .collect()
    }
}

pub(crate) fn validate_lifecycle_id(id: &str) -> Result<()> {
    if id.trim().is_empty()
        || id == "."
        || id == ".."
        || id.len() > 128
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        bail!("lifecycle id must be a safe filename");
    }
    Ok(())
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ---------------------------------------------------------------------------
// Command handlers: daemon, daemon worker, worktree
// ---------------------------------------------------------------------------
//
// These are the *real* handlers behind `codeness daemon ...` and
// `codeness worktree ...`. They return a `LifecycleCommandOutcome` (lines for
// stdout, messages for stderr, an explicit exit code) so the CLI layer only has
// to print and exit; nothing here writes to the terminal directly, which keeps
// every branch assertable in tests.

/// Explicit process exit codes for lifecycle commands. Legacy `cli/exit.ts`
/// only distinguishes 0/1, so anything finer is additive and documented here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum LifecycleExitCode {
    /// The command completed.
    Ok = 0,
    /// The command ran but failed (I/O error, dirty worktree, bad state).
    Failure = 1,
    /// The command or its arguments were not understood.
    Usage = 2,
    /// The requested daemon is not running.
    NotRunning = 3,
    /// A live daemon already owns the lease.
    AlreadyRunning = 4,
    /// The capability is not implemented in this build; never a silent success.
    Unsupported = 5,
}

impl LifecycleExitCode {
    pub const fn code(self) -> i32 {
        self as i32
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// Result of a lifecycle command handler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleCommandOutcome {
    pub exit_code: LifecycleExitCode,
    pub lines: Vec<String>,
    pub errors: Vec<String>,
}

impl LifecycleCommandOutcome {
    pub fn ok(lines: Vec<String>) -> Self {
        Self {
            exit_code: LifecycleExitCode::Ok,
            lines,
            errors: Vec::new(),
        }
    }

    pub fn failed(exit_code: LifecycleExitCode, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            lines: Vec::new(),
            errors: vec![message.into()],
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_ok(&self) -> bool {
        self.exit_code.is_ok()
    }
}

/// Write an outcome to the given streams. The caller owns the exit call.
pub fn emit_outcome(
    outcome: &LifecycleCommandOutcome,
    out: &mut impl Write,
    errors: &mut impl Write,
) -> Result<()> {
    for line in &outcome.lines {
        writeln!(out, "{line}")?;
    }
    for line in &outcome.errors {
        writeln!(errors, "{line}")?;
    }
    Ok(())
}

/// Live daemon state derived from the lease file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonStatus {
    Running(DaemonLeaseInfo),
    Stopped,
    /// A lease file exists but cannot be trusted; never treated as running.
    Unknown {
        path: PathBuf,
        reason: String,
    },
}

impl DaemonStatus {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn lease(&self) -> Option<&DaemonLeaseInfo> {
        match self {
            Self::Running(info) => Some(info),
            Self::Stopped | Self::Unknown { .. } => None,
        }
    }
}

/// `codeness daemon <subcommand>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonCommand {
    Start,
    Status,
    Stop,
    Unknown(String),
}

impl DaemonCommand {
    pub fn parse(argv: &[String]) -> Self {
        match argv.first().map(String::as_str) {
            None | Some("start" | "run") => Self::Start,
            Some("status" | "ps") => Self::Status,
            Some("stop" | "shutdown" | "kill") => Self::Stop,
            Some(other) => Self::Unknown(other.to_owned()),
        }
    }

    pub const fn names() -> [&'static str; 3] {
        ["start", "status", "stop"]
    }
}

/// How a lease file's evidence reads, before it becomes a user-facing status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseReading {
    Running,
    Stopped,
    /// The holder cannot be classified. Reported as `Unknown`, never as
    /// `Stopped`: `run_daemon` treats a non-running lease as free, and guessing
    /// would start a second supervisor beside a live one.
    Undeterminable,
}

/// Classify one lease from the evidence the OS gave us. Pure so the Windows
/// PID-reuse cases are testable without racing the process table.
///
/// * `recorded_identity` — creation time stored in the lease, if any.
/// * `live_identity` — the creation time of whoever holds that PID now, `None`
///   when no process does.
/// * `presence` — the liveness probe, only consulted for a legacy lease that
///   recorded no identity.
pub fn classify_lease(
    recorded_identity: Option<&str>,
    live_identity: Option<&str>,
    presence: ProcessPresence,
) -> LeaseReading {
    match (recorded_identity, live_identity) {
        // Creation time is the stable identity; a reused PID cannot match it.
        (Some(expected), Some(actual)) => {
            if expected == actual {
                LeaseReading::Running
            } else {
                LeaseReading::Stopped
            }
        }
        // The lease names a process that no longer exists at all.
        (Some(_), None) => LeaseReading::Stopped,
        // A legacy lease has no creation time, so liveness is the only signal
        // available for *reporting* (`daemon_stop` still refuses to signal one).
        (None, _) => match presence {
            ProcessPresence::Alive => LeaseReading::Running,
            ProcessPresence::Dead => LeaseReading::Stopped,
            ProcessPresence::Unknown => LeaseReading::Undeterminable,
        },
    }
}

/// Read the daemon lease and classify it. A stale lease (process gone, or a
/// reused PID whose creation time differs) reports `Stopped` rather than
/// pretending a daemon is running.
pub fn daemon_status(lease_path: &Path) -> DaemonStatus {
    let Ok(contents) = read_bounded_lifecycle_text(lease_path, MAX_DAEMON_LEASE_BYTES) else {
        return DaemonStatus::Stopped;
    };
    let info = match serde_json::from_str::<DaemonLeaseInfo>(&contents) {
        Ok(info) => info,
        Err(error) => {
            return DaemonStatus::Unknown {
                path: lease_path.to_path_buf(),
                reason: format!("lease file is not a valid daemon lease: {error}"),
            };
        }
    };
    // Creation time and the liveness probe are alternatives, not cumulative:
    // an identity-bearing lease is classified by its creation time, a legacy one
    // by the probe. Each costs a subprocess spawn, so only the needed one runs.
    let (live_identity, presence) = if info.process_identity.is_some() {
        let live = match process_identity(info.pid) {
            Ok(live) => live,
            Err(error) => {
                return DaemonStatus::Unknown {
                    path: lease_path.to_path_buf(),
                    reason: format!("{error:#}"),
                };
            }
        };
        (live, ProcessPresence::Dead)
    } else {
        (None, process_probe(info.pid))
    };
    match classify_lease(
        info.process_identity.as_deref(),
        live_identity.as_deref(),
        presence,
    ) {
        LeaseReading::Running => DaemonStatus::Running(info),
        LeaseReading::Stopped => DaemonStatus::Stopped,
        LeaseReading::Undeterminable => DaemonStatus::Unknown {
            path: lease_path.to_path_buf(),
            reason: format!(
                "pid {} may still hold this lease and its liveness could not be determined",
                info.pid
            ),
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonStopOutcome {
    pub status: DaemonStatus,
    pub signalled: bool,
}

/// Stop a running daemon and clear its lease.
///
/// A lease without a verified creation time is refused rather than signalled:
/// the PID may already belong to an unrelated process.
pub fn daemon_stop(lease_path: &Path, grace: Duration) -> Result<DaemonStopOutcome> {
    let status = daemon_status(lease_path);
    let DaemonStatus::Running(info) = &status else {
        return Ok(DaemonStopOutcome {
            status,
            signalled: false,
        });
    };
    let expected = info.process_identity.clone().context(
        "daemon lease has no process identity; refusing to signal a possibly reused PID",
    )?;
    if process_identity(info.pid)?.as_deref() != Some(expected.as_str()) {
        bail!(
            "daemon process identity changed; refusing to signal pid {}",
            info.pid
        );
    }
    request_termination(info.pid, "daemon")?;
    let deadline = std::time::Instant::now() + grace;
    while process_identity(info.pid)?.as_deref() == Some(expected.as_str())
        && std::time::Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(50));
    }
    if process_identity(info.pid)?.as_deref() == Some(expected.as_str()) {
        force_terminate(info.pid)?;
    }
    // A stopped supervisor must not leave a lease that blocks the next start.
    match fs::remove_file(lease_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!("could not remove daemon lease {}", lease_path.display())
            });
        }
    }
    Ok(DaemonStopOutcome {
        status,
        signalled: true,
    })
}

/// A worker the supervisor spawns as `codeness --daemon-worker=<kind> [args...]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonWorkerCommand {
    pub kind: String,
    pub args: Vec<String>,
}

impl DaemonWorkerCommand {
    pub fn new(kind: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            kind: kind.into(),
            args,
        }
    }
}

/// Worker kinds with a real implementation. Any other kind is a hard error.
pub const DAEMON_WORKER_PROBE: &str = "lifecycle-probe";
pub const DAEMON_WORKER_BACKGROUND: &str = "background-session";
pub const KNOWN_DAEMON_WORKERS: [&str; 2] = [DAEMON_WORKER_PROBE, DAEMON_WORKER_BACKGROUND];

/// The worker kinds the foreground supervisor (`codeness daemon start`) spawns.
///
/// The lifecycle probe is registered as the minimal seed worker so `daemon
/// start` supervises a real child instead of blocking forever with nothing
/// to supervise (the refusal that previously lived in `main.rs::dispatch_daemon`).
pub fn registered_daemon_workers() -> Vec<DaemonWorkerCommand> {
    vec![DaemonWorkerCommand::new(DAEMON_WORKER_PROBE, Vec::new())]
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonRunOutcome {
    pub pid: u32,
    pub exit_code: i32,
    /// Every worker that was reaped, with its exit status when it had one.
    pub workers: Vec<(u32, Option<i32>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonStartOutcome {
    /// The supervisor took the lease and ran to completion.
    Ran(DaemonRunOutcome),
    /// A live supervisor already owns the lease.
    AlreadyRunning(DaemonLeaseInfo),
}

/// Run the daemon supervisor in the foreground until shutdown.
///
/// The lease is acquired first (so two daemons cannot both supervise the same
/// state directory) and released on every return path. When at least one worker
/// was configured, the supervisor also exits once every worker has exited.
pub fn run_daemon(
    lease_path: impl Into<PathBuf>,
    kind: impl Into<String>,
    workers: &[DaemonWorkerCommand],
    shutdown: &ShutdownController,
    poll_interval: Duration,
) -> Result<DaemonStartOutcome> {
    let lease_path = lease_path.into();
    if let DaemonStatus::Running(info) = daemon_status(&lease_path) {
        return Ok(DaemonStartOutcome::AlreadyRunning(info));
    }
    let executable = std::env::current_exe().context("could not locate the codeness executable")?;
    let mut supervisor = DaemonSupervisor::acquire(lease_path, kind)?;
    let pid = supervisor.lease().info().pid;
    for worker in workers {
        let mut command = Command::new(&executable);
        command
            .arg("--daemon-worker")
            .arg(&worker.kind)
            .args(&worker.args)
            .stdin(Stdio::null());
        supervisor.spawn_worker(&mut command, format!("daemon worker {}", worker.kind))?;
    }
    let mut reaped = Vec::new();
    let exit_code = loop {
        for (worker_pid, status) in supervisor.reap_finished()? {
            reaped.push((worker_pid, status.code()));
        }
        if shutdown.requested() {
            break shutdown.reason().map_or(1, ShutdownReason::exit_code);
        }
        if !workers.is_empty() && supervisor.worker_count() == 0 {
            break 0;
        }
        thread::sleep(poll_interval);
    };
    // `DaemonSupervisor::shutdown` appends its own final entry after the
    // workers so the caller can observe the supervisor-first ordering. That
    // entry is not a worker: `DaemonRunOutcome.workers` is the list
    // `main.rs` prints as "workers N" (`rust/main.rs:3543`) and
    // `run_daemon_reports_an_existing_lease_and_releases_its_own_on_shutdown`
    // pins it empty when no worker was configured. On Windows
    // `current_process_status` is `None`, so without this exclusion every run
    // reported one phantom worker.
    for (worker_pid, status) in supervisor.shutdown(Duration::from_secs(5))? {
        if worker_pid == pid {
            continue;
        }
        reaped.push((worker_pid, status.and_then(|status| status.code())));
    }
    Ok(DaemonStartOutcome::Ran(DaemonRunOutcome {
        pid,
        exit_code,
        workers: reaped,
    }))
}

/// Run a `--daemon-worker=<kind>` child. Only kinds with a real implementation
/// are accepted; an unknown kind is a hard error, so a misconfigured supervisor
/// fails loudly instead of looking like it worked.
pub fn run_daemon_worker(
    kind: &str,
    args: &[String],
    shutdown: &ShutdownController,
) -> Result<i32> {
    let executable = std::env::current_exe().context("could not locate the codeness executable")?;
    run_daemon_worker_with(&executable, kind, args, shutdown)
}

/// Testable form of [`run_daemon_worker`] with an explicit request executable.
pub fn run_daemon_worker_with(
    executable: &Path,
    kind: &str,
    args: &[String],
    shutdown: &ShutdownController,
) -> Result<i32> {
    match kind {
        DAEMON_WORKER_PROBE => {
            // A real probe: the worker must be able to observe its own stable
            // process identity and the shutdown flag, or it is not healthy.
            if process_identity(std::process::id())?.is_none() {
                bail!("lifecycle probe could not read its own process identity");
            }
            if shutdown.requested() {
                return Ok(shutdown.reason().map_or(1, ShutdownReason::exit_code));
            }
            Ok(0)
        }
        DAEMON_WORKER_BACKGROUND => {
            let root = args
                .first()
                .context("background-session worker requires a registry path")?;
            let id = args
                .get(1)
                .context("background-session worker requires a session id")?;
            validate_lifecycle_id(id)?;
            if args.get(2).map(String::as_str) != Some("--") {
                bail!("background-session worker requires -- before request arguments");
            }
            let registry = BackgroundSessionRegistry::new(root)?;
            run_background_worker(&registry, executable, id, &args[3..], shutdown)
        }
        other => bail!(
            "unknown daemon worker kind {other}; supported kinds: {}",
            KNOWN_DAEMON_WORKERS.join(", ")
        ),
    }
}

/// Dispatch `codeness daemon [status|stop]`. `start` runs in the foreground and
/// is handled by [`run_daemon`], which needs the caller's shutdown controller.
pub fn daemon_command(
    lease_path: &Path,
    argv: &[String],
    grace: Duration,
) -> Result<LifecycleCommandOutcome> {
    match DaemonCommand::parse(argv) {
        DaemonCommand::Status => Ok(daemon_status_outcome(lease_path)),
        DaemonCommand::Stop => Ok(match daemon_stop(lease_path, grace) {
            Ok(outcome) => {
                let mut result = match &outcome.status {
                    DaemonStatus::Running(info) => LifecycleCommandOutcome::ok(vec![format!(
                        "stopped daemon pid {} (kind {})",
                        info.pid, info.kind
                    )]),
                    _ => LifecycleCommandOutcome::failed(
                        LifecycleExitCode::NotRunning,
                        "no daemon is running",
                    ),
                };
                if !outcome.signalled {
                    result.exit_code = LifecycleExitCode::NotRunning;
                    result.lines.clear();
                    if result.errors.is_empty() {
                        result.errors.push("no daemon is running".into());
                    }
                }
                result
            }
            Err(error) => {
                LifecycleCommandOutcome::failed(LifecycleExitCode::Failure, format!("{error:#}"))
            }
        }),
        DaemonCommand::Start => Ok(LifecycleCommandOutcome::failed(
            LifecycleExitCode::Usage,
            format!(
                "`daemon start` runs in the foreground and must be invoked through lifecycle::run_daemon; \
                 supported subcommands here: {}",
                DaemonCommand::names().join(", ")
            ),
        )),
        DaemonCommand::Unknown(name) => Ok(LifecycleCommandOutcome::failed(
            LifecycleExitCode::Usage,
            format!(
                "unknown daemon subcommand {name}; supported: {}",
                DaemonCommand::names().join(", ")
            ),
        )),
    }
}

/// `codeness daemon status` as a printable outcome.
pub fn daemon_status_outcome(lease_path: &Path) -> LifecycleCommandOutcome {
    match daemon_status(lease_path) {
        DaemonStatus::Running(info) => LifecycleCommandOutcome::ok(vec![
            format!("running: pid {}", info.pid),
            format!("kind: {}", info.kind),
            format!("started_at: {}", info.started_at),
            format!(
                "process_identity: {}",
                info.process_identity.as_deref().unwrap_or("unknown")
            ),
        ]),
        DaemonStatus::Stopped => LifecycleCommandOutcome {
            exit_code: LifecycleExitCode::NotRunning,
            lines: vec!["stopped".into()],
            errors: Vec::new(),
        },
        DaemonStatus::Unknown { path, reason } => LifecycleCommandOutcome::failed(
            LifecycleExitCode::Failure,
            format!("cannot read daemon lease {}: {reason}", path.display()),
        ),
    }
}

/// List the worktrees the CLI manages under `<repository>/.claude/worktrees`.
pub fn list_worktrees(repository: &Path) -> Result<Vec<GitWorktree>> {
    let directory = repository_root(repository)?
        .join(".claude")
        .join("worktrees");
    let mut worktrees = Vec::new();
    let Ok(entries) = fs::read_dir(&directory) else {
        return Ok(worktrees);
    };
    for entry in entries {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        let Some(slug) = path
            .file_name()
            .and_then(|value| value.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        worktrees.push(GitWorktree {
            path,
            branch: format!("worktree-{slug}"),
            created: false,
        });
    }
    worktrees.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(worktrees)
}

/// Locate one managed worktree by its (possibly slash-separated) name.
pub fn find_worktree(repository: &Path, name: &str) -> Result<GitWorktree> {
    validate_worktree_name(name)?;
    let path = repository_root(repository)?
        .join(".claude")
        .join("worktrees")
        .join(flatten_worktree_name(name));
    if !path.is_dir() {
        bail!("no worktree named {name}");
    }
    Ok(GitWorktree {
        branch: format!("worktree-{}", flatten_worktree_name(name)),
        path,
        created: false,
    })
}

/// Remove a managed worktree. Without `force`, a worktree with uncommitted
/// changes is refused so user work cannot be discarded by accident.
pub fn remove_worktree(repository: &Path, name: &str, force: bool) -> Result<GitWorktree> {
    let worktree = find_worktree(repository, name)?;
    if !force
        && crate::worktree_git::worktree_has_uncommitted_changes(&worktree.path)
            .map_err(anyhow::Error::msg)?
    {
        bail!("worktree {name} has uncommitted changes; pass --force to remove it");
    }
    remove_git_worktree_forced(repository, &worktree, force)?;
    Ok(worktree)
}

pub fn worktree_status(repository: &Path) -> Result<Vec<String>> {
    let root = repository_root(repository)?;
    let directory = root.join(".claude").join("worktrees");
    let mut lines = vec![
        format!("repository: {}", root.display()),
        format!("worktrees: {}", directory.display()),
    ];
    match fs::canonicalize(repository) {
        Ok(current) if current.starts_with(&directory) => lines.push(format!(
            "cwd: inside worktree {}",
            git_compatible_path(current).display()
        )),
        _ => lines.push("cwd: primary checkout".into()),
    }
    Ok(lines)
}

/// Real `worktree` subcommand handler for the lifecycle layer. `list`,
/// `status`, `add`, and `remove` are implemented; `--tmux` is reported as
/// unsupported rather than silently ignored. The `commands.rs` slash-command
/// handler delegates here for the same semantics.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn worktree_subcommand(repository: &Path, argv: &[String]) -> Result<LifecycleCommandOutcome> {
    if argv
        .iter()
        .any(|argument| argument == "--tmux" || argument.starts_with("--tmux="))
    {
        return Ok(LifecycleCommandOutcome::failed(
            LifecycleExitCode::Unsupported,
            "--tmux worktree sessions are not implemented in this build",
        ));
    }
    let subcommand = argv.first().map(String::as_str);
    let name = match subcommand {
        Some("add" | "create" | "remove" | "rm") => {
            let Some(name) = argv.get(1) else {
                let usage = match subcommand {
                    Some("remove" | "rm") => "usage: worktree remove <name> [--force]",
                    _ => "usage: worktree add <name>",
                };
                return Ok(LifecycleCommandOutcome::failed(
                    LifecycleExitCode::Usage,
                    usage,
                ));
            };
            Some(name.clone())
        }
        Some("list" | "ls" | "status") | None => None,
        Some(other) => {
            return Ok(LifecycleCommandOutcome::failed(
                LifecycleExitCode::Usage,
                format!(
                    "unknown worktree subcommand {other}; supported: list, status, add, remove"
                ),
            ));
        }
    };
    let result = match subcommand {
        Some("add" | "create") => {
            create_git_worktree(repository, name.as_deref().unwrap_or_default()).map(|worktree| {
                vec![format!(
                    "{} worktree {} on branch {}",
                    if worktree.created {
                        "created"
                    } else {
                        "reused"
                    },
                    worktree.path.display(),
                    worktree.branch
                )]
            })
        }
        Some("remove" | "rm") => {
            let force = argv
                .iter()
                .any(|argument| argument == "--force" || argument == "-f");
            remove_worktree(repository, name.as_deref().unwrap_or_default(), force)
                .map(|worktree| vec![format!("removed worktree {}", worktree.path.display())])
        }
        Some("status") => worktree_status(repository),
        _ => list_worktrees(repository).map(|worktrees| {
            worktrees
                .iter()
                .map(|worktree| format!("{}\t{}", worktree.branch, worktree.path.display()))
                .collect()
        }),
    };
    Ok(match result {
        Ok(lines) => LifecycleCommandOutcome::ok(lines),
        Err(error) => {
            LifecycleCommandOutcome::failed(LifecycleExitCode::Failure, format!("{error:#}"))
        }
    })
}

// ---------------------------------------------------------------------------
// Remote-control bridge: work secrets, session-id tagging, JWT expiry, poll
// config, flush gating (src/bridge/workSecret.ts, sessionIdCompat.ts,
// jwtUtils.ts, pollConfig.ts, pollConfigDefaults.ts, flushGate.ts)
//
// This is the bridge's decision logic: everything the transport layer must get
// right before it touches a socket. It deliberately owns no I/O — the SSE /
// WebSocket / SSH handlers that would consume these types are not implemented
// in this build, and the CLI reports them as unavailable rather than pretending
// a session connected.
// ---------------------------------------------------------------------------

/// Tolerant base64url decode. Node's `Buffer.from(x, 'base64url')` accepts an
/// unpadded payload and the standard alphabet too, so both are normalised here
/// before decoding.
fn decode_base64url(value: &str) -> Result<Vec<u8>> {
    use base64::Engine;
    let normalized: String = value
        .trim()
        .chars()
        .map(|character| match character {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let stripped = normalized.trim_end_matches('=');
    let padding = (4 - stripped.len() % 4) % 4;
    let mut padded = stripped.to_owned();
    padded.push_str(&"=".repeat(padding));
    base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .context("payload is not valid base64url")
}

/// `SESSION_INGRESS_PREFIX` that the work poll attaches to bearer tokens.
pub const SESSION_INGRESS_SECRET_PREFIX: &str = "sk-ant-si-";

/// `decodeWorkSecret` — base64url JSON with a version, a non-empty ingress
/// token, and an API base URL.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct WorkSecret {
    pub session_ingress_token: String,
    pub api_base_url: String,
    /// Server-driven CCR v2 selector (`ccr_v2_compat_enabled`).
    pub use_code_sessions: bool,
    /// The opaque remainder: sources, auth, mcp_config, environment_variables.
    pub claims: serde_json::Value,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn decode_work_secret(secret: &str) -> Result<WorkSecret> {
    // The secret is the base64url payload itself (types.ts:29); the
    // `sk-ant-si-` prefix belongs to bearer-token strings and is NOT stripped
    // here — the legacy decoder feeds the raw secret to `Buffer.from`, so a
    // prefixed secret fails to decode (probe: JSON parse error).
    let bytes = decode_base64url(secret)?;
    let parsed: serde_json::Value =
        serde_json::from_slice(&bytes).context("work secret payload is not valid JSON")?;
    // `parsed.version !== 1` — only the JSON number 1 passes (`1`, `1.0` and
    // `1e0` all parse to the number 1 in JS), and a payload that is not an
    // object reports the same `unknown` text as a missing version.
    let object = match parsed.as_object() {
        Some(object) if work_secret_version_is_one(object) => object,
        _ => bail!(
            "Unsupported work secret version: {}",
            work_secret_version_text(&parsed)
        ),
    };
    let session_ingress_token = object
        .get("session_ingress_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .context("Invalid work secret: missing or empty session_ingress_token")?
        .to_owned();
    let api_base_url = object
        .get("api_base_url")
        .and_then(serde_json::Value::as_str)
        .context("Invalid work secret: missing api_base_url")?
        .to_owned();
    Ok(WorkSecret {
        session_ingress_token,
        api_base_url,
        use_code_sessions: object
            .get("use_code_sessions")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        claims: parsed,
    })
}

/// JS `parsed.version === 1`: any JSON number whose float value is exactly 1
/// (`1`, `1.0`, `1e0` are the same number after `JSON.parse`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn work_secret_version_is_one(object: &serde_json::Map<String, serde_json::Value>) -> bool {
    object.get("version").and_then(serde_json::Value::as_f64) == Some(1.0)
}

/// The value leg of `` `Unsupported work secret version: ${parsed.version}` ``:
/// the version when an object carries the key, else the literal `unknown`
/// (which is also what a payload that is not an object reports).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn work_secret_version_text(parsed: &serde_json::Value) -> String {
    match parsed.as_object().and_then(|object| object.get("version")) {
        Some(version) => js_display(version),
        None => "unknown".to_owned(),
    }
}

/// JS `String(value)` over the JSON subset, for the one authored error message
/// whose interpolated value the legacy template literal stringifies.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_display(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(flag) => flag.to_string(),
        serde_json::Value::Number(number) => number_to_js_string(number),
        serde_json::Value::String(text) => text.clone(),
        // Array.prototype.toString joins with "," and renders null/undefined
        // as an empty string.
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| match item {
                serde_json::Value::Null => String::new(),
                other => js_display(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        serde_json::Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// JS number-to-string: integral values print without a decimal point (and
/// `-0` prints as `0`). Magnitudes at or above 1e21 use exponent notation in
/// JS (`1e+21`) but print in full here; no real version value reaches that.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn number_to_js_string(number: &serde_json::Number) -> String {
    let Some(float) = number.as_f64() else {
        return number.to_string();
    };
    if float == float.trunc() && float.abs() < 1e21 {
        format!("{}", float as i128)
    } else {
        format!("{float}")
    }
}

/// `buildSdkUrl` — localhost talks straight to session-ingress over `ws://` and
/// `/v2/`; production goes through Envoy over `wss://` with `/v1/`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_sdk_url(api_base_url: &str, session_id: &str) -> String {
    let localhost = api_base_url.contains("localhost") || api_base_url.contains("127.0.0.1");
    let protocol = if localhost { "ws" } else { "wss" };
    let version = if localhost { "v2" } else { "v1" };
    // `/^https?:\/\//` replaces at most ONE leading scheme; `trim_start_matches`
    // would strip repeated occurrences and mis-handle a base like
    // `https://http://host` (probe: the legacy URL keeps the inner scheme).
    let without_scheme = api_base_url
        .strip_prefix("https://")
        .or_else(|| api_base_url.strip_prefix("http://"))
        .unwrap_or(api_base_url);
    // `/\/+$/` strips every trailing slash.
    let host = without_scheme.trim_end_matches('/');
    format!("{protocol}://{host}/{version}/session_ingress/ws/{session_id}")
}

/// `buildCCRv2SdkUrl` — an HTTP(S) base the child derives SSE and worker paths from.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_ccr_v2_sdk_url(api_base_url: &str, session_id: &str) -> String {
    format!(
        "{}/v1/code/sessions/{session_id}",
        api_base_url.trim_end_matches('/')
    )
}

/// `sameSessionId` — tagged IDs carry the same UUID under a different prefix
/// (`session_*` for the compat layer, `cse_*` for the work queue), so a bridge
/// must not reject its own session as foreign.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn same_session_id(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    // The body is everything after the last underscore, which covers both
    // `{tag}_{body}` and `{tag}_staging_{body}`.
    let a_body = &a[a.rfind('_').map_or(0, |index| index + 1)..];
    let b_body = &b[b.rfind('_').map_or(0, |index| index + 1)..];
    // A minimum length avoids matching short tag remnants from malformed IDs.
    // JS `.length` counts UTF-16 code units, so an astral body of two code
    // points is length 4 and passes (probe: `a_😀😀` matches).
    a_body.encode_utf16().count() >= 4 && a_body == b_body
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const COMPAT_SESSION_TAG: &str = "session_";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const INFRA_SESSION_TAG: &str = "cse_";

/// `toCompatSessionId` — re-tag `cse_*` to `session_*` for the v1 compat
/// endpoints. A no-op for other IDs, and a no-op when the shim gate is off.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_compat_session_id(id: &str, shim_enabled: bool) -> String {
    let Some(body) = id.strip_prefix(INFRA_SESSION_TAG) else {
        return id.to_owned();
    };
    if !shim_enabled {
        return id.to_owned();
    }
    format!("{COMPAT_SESSION_TAG}{body}")
}

/// `toInfraSessionId` — the inverse, for calls below the compat layer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_infra_session_id(id: &str) -> String {
    match id.strip_prefix(COMPAT_SESSION_TAG) {
        Some(body) => format!("{INFRA_SESSION_TAG}{body}"),
        None => id.to_owned(),
    }
}

/// `decodeJwtPayload` — the middle segment of a `header.payload.signature`
/// token, with the session-ingress prefix stripped. `None` for a malformed
/// token or a payload that is not valid JSON. The legacy function returns
/// whatever `JSON.parse` produced, so scalars and arrays are returned here
/// too; a JSON `null` payload is `None` because `null` is the unparseable
/// sentinel in the legacy contract and is indistinguishable from a failure.
pub fn decode_jwt_payload(token: &str) -> Option<serde_json::Value> {
    let jwt = token
        .strip_prefix(SESSION_INGRESS_SECRET_PREFIX)
        .unwrap_or(token);
    let mut parts = jwt.split('.');
    let (Some(_header), Some(payload), Some(_signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let bytes = decode_base64url(payload).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    (!value.is_null()).then_some(value)
}

/// `decodeJwtExpiry` — the `exp` claim in Unix seconds. The legacy check is
/// `typeof payload.exp === 'number'`, so any JSON number qualifies —
/// fractional, negative, or zero — and rejecting a falsy zero is the caller's
/// job (`schedule`'s `if (!expiry)`).
pub fn decode_jwt_expiry(token: &str) -> Option<f64> {
    decode_jwt_payload(token)?.as_object()?.get("exp")?.as_f64()
}

/// Token refresh timings from `jwtUtils.ts`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TOKEN_REFRESH_BUFFER_MS: u64 = 5 * 60 * 1000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const FALLBACK_REFRESH_INTERVAL_MS: u64 = 30 * 60 * 1000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_REFRESH_FAILURES: u32 = 3;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const REFRESH_RETRY_DELAY_MS: u64 = 60_000;
/// Floor so a server-supplied `expires_in` smaller than the refresh buffer
/// cannot turn the poll loop into a tight spin.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MIN_REFRESH_DELAY_MS: u64 = 30_000;

/// What the caller's timer should do next. The bridge owns the real timer and
/// the network call; this module owns the arithmetic and the failure policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum RefreshDecision {
    /// The token is not a decodable JWT: keep whatever timer is already armed.
    KeepExisting,
    /// Refresh now (expiry is inside the buffer window).
    Immediate,
    /// Arm a timer for this many milliseconds.
    After(u64),
}

/// `schedule()` — delay from a JWT's absolute `exp` claim. A non-decodable
/// token keeps the existing timer, and so does a falsy `exp` of 0 (legacy
/// `if (!expiry)`); an expiry at or inside the buffer window fires immediately.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn refresh_decision_for_token(token: &str, now_ms: u64, buffer_ms: u64) -> RefreshDecision {
    let Some(expiry_s) = decode_jwt_expiry(token) else {
        return RefreshDecision::KeepExisting;
    };
    if expiry_s == 0.0 {
        // `!expiry` is true for 0 (and -0), so the existing timer is preserved
        // rather than replaced with an immediate refresh.
        return RefreshDecision::KeepExisting;
    }
    // delayMs = expiry*1000 - Date.now() - buffer; <= 0 refreshes immediately.
    let delay_ms = expiry_s * 1000.0 - now_ms as f64 - buffer_ms as f64;
    if delay_ms > 0.0 {
        RefreshDecision::After(delay_ms as u64)
    } else {
        RefreshDecision::Immediate
    }
}

/// `scheduleFromExpiresIn()` — delay from a relative TTL, with the 30 s floor.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn refresh_decision_for_expires_in(
    expires_in_s: u64,
    now_ms: u64,
    buffer_ms: u64,
) -> RefreshDecision {
    let expiry_ms = now_ms.saturating_add(expires_in_s.saturating_mul(1000));
    let raw = expiry_ms.saturating_sub(buffer_ms);
    RefreshDecision::After(raw.max(MIN_REFRESH_DELAY_MS))
}

/// Per-session refresh bookkeeping: one generation per session (so an in-flight
/// async refresh can detect that it was superseded) and a capped failure count.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TokenRefreshState {
    generations: std::collections::BTreeMap<String, u64>,
    failures: std::collections::BTreeMap<String, u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum RefreshAttempt {
    /// Run the refresh: the token is still current and we have (or will get) one.
    Proceed,
    /// This call was superseded by a newer schedule/cancel; do nothing.
    Stale,
    /// No OAuth token, and the retry budget is spent.
    GiveUp,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TokenRefreshState {
    /// `nextGeneration` — invalidates any in-flight refresh for the session.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn bump_generation(&mut self, session_id: &str) -> u64 {
        let next = self.generations.get(session_id).copied().unwrap_or(0) + 1;
        self.generations.insert(session_id.to_owned(), next);
        next
    }

    pub fn generation(&self, session_id: &str) -> u64 {
        self.generations.get(session_id).copied().unwrap_or(0)
    }

    /// `doRefresh`'s entry guard and failure accounting. `have_oauth_token` is
    /// the result of the caller's `getAccessToken()`.
    pub fn attempt(
        &mut self,
        session_id: &str,
        generation: u64,
        have_oauth_token: bool,
    ) -> RefreshAttempt {
        if self.generation(session_id) != generation {
            return RefreshAttempt::Stale;
        }
        if have_oauth_token {
            self.failures.remove(session_id);
            return RefreshAttempt::Proceed;
        }
        let failures = self.failures.get(session_id).copied().unwrap_or(0) + 1;
        self.failures.insert(session_id.to_owned(), failures);
        if failures < MAX_REFRESH_FAILURES {
            return RefreshAttempt::Proceed;
        }
        RefreshAttempt::GiveUp
    }

    /// The follow-up interval after a successful refresh.
    pub const fn follow_up_delay(&self) -> u64 {
        FALLBACK_REFRESH_INTERVAL_MS
    }

    /// The retry interval after a missing-token failure.
    pub const fn retry_delay(&self) -> u64 {
        REFRESH_RETRY_DELAY_MS
    }

    /// `cancel` — drop the failure budget and invalidate in-flight work.
    pub fn cancel(&mut self, session_id: &str) {
        self.bump_generation(session_id);
        self.failures.remove(session_id);
    }

    /// `cancelAll`.
    pub fn cancel_all(&mut self) {
        let sessions: Vec<String> = self.generations.keys().cloned().collect();
        for session_id in sessions {
            self.bump_generation(&session_id);
        }
        self.failures.clear();
    }

    pub fn failure_count(&self, session_id: &str) -> u32 {
        self.failures.get(session_id).copied().unwrap_or(0)
    }
}

/// `DEFAULT_POLL_CONFIG` plus the GrowthBook schema bounds from `pollConfig.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PollIntervalConfig {
    pub poll_interval_ms_not_at_capacity: u64,
    pub poll_interval_ms_at_capacity: u64,
    pub non_exclusive_heartbeat_interval_ms: u64,
    pub multisession_poll_interval_ms_not_at_capacity: u64,
    pub multisession_poll_interval_ms_partial_capacity: u64,
    pub multisession_poll_interval_ms_at_capacity: u64,
    pub reclaim_older_than_ms: u64,
    pub session_keepalive_interval_v2_ms: u64,
}

impl Default for PollIntervalConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms_not_at_capacity: 2_000,
            poll_interval_ms_at_capacity: 600_000,
            // 0 = disabled; at-capacity liveness then relies on polling.
            non_exclusive_heartbeat_interval_ms: 0,
            multisession_poll_interval_ms_not_at_capacity: 2_000,
            multisession_poll_interval_ms_partial_capacity: 2_000,
            multisession_poll_interval_ms_at_capacity: 600_000,
            // Matches the server's DEFAULT_RECLAIM_OLDER_THAN_MS.
            reclaim_older_than_ms: 5_000,
            // 0 = disabled; pushes a silent keep_alive frame at this interval.
            session_keepalive_interval_v2_ms: 120_000,
        }
    }
}

/// `getPollIntervalConfig` — validate a served config and fall back to
/// `DEFAULT_POLL_CONFIG` for the WHOLE object on any violation. A partially
/// trusted config is worse than the default: one bad field disables the
/// fat-finger floor for every field, and the at-capacity liveness refinements
/// exist to stop a tight poll loop against the server's auth path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_poll_config(raw: Option<&serde_json::Value>) -> PollIntervalConfig {
    let Some(object) = raw.and_then(serde_json::Value::as_object) else {
        return PollIntervalConfig::default();
    };
    let default = PollIntervalConfig::default();
    // Positive integer with a floor; `seek` fields keep the 100 ms
    // defense-in-depth minimum, and 0-or->=100 fields reject unit confusion.
    let integer = |key: &str| -> Option<u64> { object.get(key).and_then(|value| value.as_u64()) };
    let mut config = default;
    for (key, slot) in [
        (
            "poll_interval_ms_not_at_capacity",
            PollSlot::Seek(&mut config.poll_interval_ms_not_at_capacity),
        ),
        (
            "poll_interval_ms_at_capacity",
            PollSlot::ZeroOrFloor(&mut config.poll_interval_ms_at_capacity),
        ),
        (
            "non_exclusive_heartbeat_interval_ms",
            PollSlot::Any(&mut config.non_exclusive_heartbeat_interval_ms),
        ),
        (
            "multisession_poll_interval_ms_not_at_capacity",
            PollSlot::Seek(&mut config.multisession_poll_interval_ms_not_at_capacity),
        ),
        (
            "multisession_poll_interval_ms_partial_capacity",
            PollSlot::Seek(&mut config.multisession_poll_interval_ms_partial_capacity),
        ),
        (
            "multisession_poll_interval_ms_at_capacity",
            PollSlot::ZeroOrFloor(&mut config.multisession_poll_interval_ms_at_capacity),
        ),
        (
            "reclaim_older_than_ms",
            PollSlot::Positive(&mut config.reclaim_older_than_ms),
        ),
        (
            "session_keepalive_interval_v2_ms",
            PollSlot::Any(&mut config.session_keepalive_interval_v2_ms),
        ),
    ] {
        let Some(value) = integer(key) else {
            // Absent keys take the documented default.
            continue;
        };
        let valid = match slot {
            PollSlot::Seek(slot) => {
                let ok = value >= 100;
                if ok {
                    *slot = value;
                }
                ok
            }
            PollSlot::ZeroOrFloor(slot) => {
                let ok = value == 0 || value >= 100;
                if ok {
                    *slot = value;
                }
                ok
            }
            PollSlot::Any(slot) => {
                *slot = value;
                true
            }
            PollSlot::Positive(slot) => {
                let ok = value >= 1;
                if ok {
                    *slot = value;
                }
                ok
            }
        };
        if !valid {
            log_poll_config_rejected(key, value);
            return default;
        }
    }
    // Object-level refinements: at least one at-capacity liveness mechanism must
    // be enabled, for both the single-session and multisession loops.
    if config.non_exclusive_heartbeat_interval_ms == 0
        && (config.poll_interval_ms_at_capacity == 0
            || config.multisession_poll_interval_ms_at_capacity == 0)
    {
        log_poll_config_rejected("at_capacity_liveness", 0);
        return default;
    }
    config
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum PollSlot<'a> {
    Seek(&'a mut u64),
    ZeroOrFloor(&'a mut u64),
    Any(&'a mut u64),
    Positive(&'a mut u64),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn log_poll_config_rejected(field: &str, value: u64) {
    // The legacy path logs through GrowthBook analytics; keeping the reason on
    // stderr under CLAUDE_DEBUG matches how the rest of this build reports
    // settings-level diagnostics without pulling in the analytics domain.
    if env_flag_debug() {
        eprintln!("codeness: bridge poll config rejected ({field}={value}), using defaults");
    }
}

fn env_flag_debug() -> bool {
    std::env::var("CLAUDE_DEBUG").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// `FlushGate` — queue message writes while the initial history flush is in
/// flight, so new messages cannot interleave with the replay.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FlushGate<T> {
    active: bool,
    pending: Vec<T>,
}

// Manual impl: deriving `Default` would demand `T: Default`, which the element
// type has no reason to provide.
impl<T> Default for FlushGate<T> {
    fn default() -> Self {
        Self {
            active: false,
            pending: Vec::new(),
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<T> FlushGate<T> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Mark the flush as in progress; `enqueue` starts buffering.
    pub fn start(&mut self) {
        self.active = true;
    }

    /// End the flush and hand back the queued items for draining.
    pub fn end(&mut self) -> Vec<T> {
        self.active = false;
        std::mem::take(&mut self.pending)
    }

    /// Buffer the items if a flush is active. `false` means "send directly".
    pub fn enqueue(&mut self, items: impl IntoIterator<Item = T>) -> bool {
        if !self.active {
            return false;
        }
        self.pending.extend(items);
        true
    }

    /// Discard the queue on a permanent transport close; returns the count.
    pub fn drop(&mut self) -> usize {
        self.active = false;
        let count = self.pending.len();
        self.pending.clear();
        count
    }

    /// Clear the active flag but keep the queue: a transport replacement will
    /// drain it in its own flush.
    pub fn deactivate(&mut self) {
        self.active = false;
    }
}

// ---------------------------------------------------------------------------
// Remote-control bridge: inbound message and attachment shaping
// (src/bridge/inboundMessages.ts:21-80, src/bridge/inboundAttachments.ts:42-175)
//
// The reader loop that consumes these lives in the CLI print path, which this
// build does not implement. These are its pure halves: extract content/uuid
// from a loosely-typed SDK message, repair image blocks whose `media_type` is
// missing or mis-cased (mobile-apps#5825), validate `file_attachments`,
// sanitize the on-disk file name, and shape the @"path" prefix.
//
// The live OAuth fetch of one attachment (inboundAttachments.ts:68-117: axios
// GET, 30 s timeout, bearer token) stays a caller-injected closure, so
// everything downstream of the fetched bytes runs and is tested offline.
// ---------------------------------------------------------------------------

/// JS truthiness over the JSON subset: absent, `null`, `false`, `0`/`-0` and
/// `""` are falsy; empty arrays and objects are truthy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn json_truthy(value: Option<&serde_json::Value>) -> bool {
    match value {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(flag)) => *flag,
        Some(serde_json::Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(serde_json::Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

/// Content leg of an inbound message. `Other` is the loosely-typed passthrough:
/// truthy content that is neither a string nor an array is carried verbatim
/// (probe: `content: 5` and `content: {x:1}` come back unchanged).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum InboundContent {
    Text(String),
    Blocks(Vec<serde_json::Value>),
    Other(serde_json::Value),
}

/// Result of `extractInboundMessageFields` (inboundMessages.ts:21-40).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct InboundMessageFields {
    pub content: InboundContent,
    pub uuid: Option<String>,
}

/// `extractInboundMessageFields` (inboundMessages.ts:21-40). `None` is the
/// legacy `undefined`: non-user type, or missing/falsy content — the empty
/// string is falsy and skipped, the empty array is skipped by its own check
/// (probe). `uuid` qualifies only as a string; the empty string is kept.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_inbound_message_fields(msg: &serde_json::Value) -> Option<InboundMessageFields> {
    if msg.get("type").and_then(serde_json::Value::as_str) != Some("user") {
        return None;
    }
    let content = msg
        .get("message")
        .and_then(|message| message.get("content"))
        .filter(|value| json_truthy(Some(*value)))?;
    let content = match content {
        serde_json::Value::String(text) => InboundContent::Text(text.clone()),
        serde_json::Value::Array(blocks) if blocks.is_empty() => return None,
        serde_json::Value::Array(blocks) => {
            InboundContent::Blocks(normalize_image_blocks(blocks).unwrap_or_else(|| blocks.clone()))
        }
        other => InboundContent::Other(other.clone()),
    };
    let uuid = msg
        .get("uuid")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Some(InboundMessageFields { content, uuid })
}

/// `isMalformedBase64Image` (inboundMessages.ts:75-80): an `image` block whose
/// base64 source has a FALSY `media_type` — absent, `null`, `""`, `0` or
/// `false` all count, while a truthy non-string such as `42` leaves the block
/// alone (probe).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_malformed_base64_image(block: &serde_json::Value) -> bool {
    if block.get("type").and_then(serde_json::Value::as_str) != Some("image") {
        return false;
    }
    let Some(source) = block.get("source") else {
        return false;
    };
    if source.get("type").and_then(serde_json::Value::as_str) != Some("base64") {
        return false;
    }
    !json_truthy(source.get("media_type"))
}

/// `normalizeImageBlocks` (inboundMessages.ts:52-73). `None` mirrors the legacy
/// fast path returning the original array reference — nothing needed repair.
/// `Some` is a fresh array: each malformed block is rebuilt as
/// `{type, media_type, data}` (camelCase `mediaType` and any other source keys
/// are dropped, the payload data is preserved verbatim), every other element is
/// carried over unchanged.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn normalize_image_blocks(blocks: &[serde_json::Value]) -> Option<Vec<serde_json::Value>> {
    if !blocks.iter().any(is_malformed_base64_image) {
        return None;
    }
    Some(
        blocks
            .iter()
            .map(|block| {
                if !is_malformed_base64_image(block) {
                    return block.clone();
                }
                let source = block
                    .get("source")
                    .expect("a malformed block has a base64 source");
                let media_type = source
                    .get("mediaType")
                    .and_then(serde_json::Value::as_str)
                    .filter(|media_type| !media_type.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| detect_image_media_type(source.get("data")).to_owned());
                let mut normalized_source = serde_json::Map::new();
                normalized_source.insert("type".to_owned(), serde_json::json!("base64"));
                normalized_source.insert("media_type".to_owned(), serde_json::json!(media_type));
                // `data: undefined` stays keyless (JSON.stringify drops it); a
                // present value — even null or a non-string — is preserved
                // (probe: `data: 5` survives next to the detected type).
                if let Some(data) = source.get("data") {
                    normalized_source.insert("data".to_owned(), data.clone());
                }
                let mut normalized = block.clone();
                if let Some(object) = normalized.as_object_mut() {
                    object.insert(
                        "source".to_owned(),
                        serde_json::Value::Object(normalized_source),
                    );
                }
                normalized
            })
            .collect(),
    )
}

/// `detectImageFormatFromBase64(block.source.data)`, whose `data` argument is
/// untyped at runtime. Strings go through the ported detector
/// (image_resizer.rs:113); byte arrays follow `Buffer.from(array)` semantics
/// (each element ToNumber, then `& 255` — probe: `[255,216,255,224]` detects
/// jpeg); anything else makes `Buffer.from` throw, which legacy catches and
/// turns into `image/png` (probe: number, boolean, and object data).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn detect_image_media_type(data: Option<&serde_json::Value>) -> &'static str {
    match data {
        Some(serde_json::Value::String(text)) => {
            crate::image_resizer::detect_image_format_from_base64(text)
        }
        Some(serde_json::Value::Array(items)) => {
            let bytes: Vec<u8> = items
                .iter()
                .map(|item| match item {
                    serde_json::Value::Number(number) => {
                        let value = number.as_f64().unwrap_or(0.0);
                        ((value.trunc() as i64) & 0xff) as u8
                    }
                    serde_json::Value::Bool(true) => 1,
                    _ => 0,
                })
                .collect();
            crate::image_resizer::detect_image_format_from_buffer(&bytes)
        }
        _ => "image/png",
    }
}

/// `InboundAttachment` (inboundAttachments.ts:31-39) — the two keys the zod
/// schema keeps; unknown keys are stripped and one invalid element fails the
/// whole array (probe: `[{good}, {missing file_name}]` -> `[]`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct InboundAttachment {
    pub file_uuid: String,
    pub file_name: String,
}

/// `extractInboundAttachments` (inboundAttachments.ts:42-48): all-or-nothing,
/// and `[]` for anything that is not `{file_attachments: [{file_uuid,
/// file_name}]}` — a non-object message, a missing/null/non-array field, or a
/// single bad element.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_inbound_attachments(msg: &serde_json::Value) -> Vec<InboundAttachment> {
    let Some(items) = msg
        .get("file_attachments")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let mut attachments = Vec::with_capacity(items.len());
    for item in items {
        let Some(file_uuid) = item.get("file_uuid").and_then(serde_json::Value::as_str) else {
            return Vec::new();
        };
        let Some(file_name) = item.get("file_name").and_then(serde_json::Value::as_str) else {
            return Vec::new();
        };
        attachments.push(InboundAttachment {
            file_uuid: file_uuid.to_owned(),
            file_name: file_name.to_owned(),
        });
    }
    attachments
}

/// The basename step of `sanitizeFileName` (inboundAttachments.ts:56):
/// `path.basename`, which is the win32 flavor on Windows — both separators
/// split, trailing separators strip, and `..` survives as `..` (probe).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn file_name_component(path: &str) -> String {
    let is_separator = |character: char| character == '/' || character == '\\';
    let trimmed = path.trim_end_matches(is_separator);
    match trimmed.rfind(is_separator) {
        Some(index) => trimmed[index + 1..].to_owned(),
        None => trimmed.to_owned(),
    }
}

/// `sanitizeFileName` (inboundAttachments.ts:55-58): basename, then every
/// character outside `[a-zA-Z0-9._-]` becomes `_`, then empty -> `attachment`.
/// The replacement regex runs per UTF-16 code unit, so an astral emoji
/// contributes two underscores (probe: `émoji😀.png` -> `_moji__.png`). The
/// name comes from the network, so this is the untrusted-input boundary.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sanitize_attachment_file_name(name: &str) -> String {
    let base = file_name_component(name);
    let mut sanitized = String::with_capacity(base.len());
    for character in base.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            sanitized.push(character);
        } else {
            for _ in 0..character.len_utf16() {
                sanitized.push('_');
            }
        }
    }
    if sanitized.is_empty() {
        "attachment".to_owned()
    } else {
        sanitized
    }
}

/// Eight random lowercase hex characters, standing in for
/// `randomUUID().slice(0, 8)` (inboundAttachments.ts:101-103) — only reached
/// when `file_uuid` is empty. Not security-sensitive; a failing OS RNG must not
/// fail the best-effort attachment path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn random_hex_8() -> String {
    let mut bytes = [0_u8; 4];
    if getrandom::fill(&mut bytes).is_err() {
        return "00000000".to_owned();
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The `{prefix}-{safeName}` disk name from `resolveOne`
/// (inboundAttachments.ts:100-105): the first eight characters of the uuid (the
/// whole id when shorter — probe: `ab` stays `ab`) or eight random hex chars
/// when it is empty, then `[^a-zA-Z0-9_-]` replaced with `_`. The prefix makes
/// same-name collisions impossible across messages and within one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn attachment_disk_name(file_uuid: &str, file_name: &str) -> String {
    let sliced: String = file_uuid.chars().take(8).collect();
    let prefix = if sliced.is_empty() {
        random_hex_8()
    } else {
        sliced
    };
    let prefix: String = prefix
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    format!("{prefix}-{}", sanitize_attachment_file_name(file_name))
}

/// `<config home>/uploads/<session id>` (inboundAttachments.ts:60-62). The
/// config home and the session id are the caller's seam — legacy defaults to
/// `getClaudeConfigHomeDir()` plus the live id from bootstrap state.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn inbound_uploads_dir(config_home: &Path, session_id: &str) -> PathBuf {
    config_home.join("uploads").join(session_id)
}

/// Tail of `resolveInboundAttachments` (inboundAttachments.ts:126-133): the
/// quoted `@"path"` form — `extractAtMentionedFiles` truncates unquoted refs at
/// the first space, which breaks a home dir like `/Users/John Smith/` — joined
/// with spaces, followed by one trailing space. Empty when nothing resolved.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_attachment_path_refs(paths: &[String]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let mut prefix = paths
        .iter()
        .map(|path| format!("@\"{path}\""))
        .collect::<Vec<_>>()
        .join(" ");
    prefix.push(' ');
    prefix
}

/// `resolveOne` + `resolveInboundAttachments` (inboundAttachments.ts:68-133)
/// with the transport collapsed into `fetch`: it returns the attachment bytes
/// (the live caller does an oauth-authed GET with a 30 s timeout) or `None` on
/// any failure — no token, non-2xx, network, disk. Best-effort: a failed
/// attachment is skipped, never a batch failure.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_inbound_attachments(
    uploads_dir: &Path,
    attachments: &[InboundAttachment],
    fetch: impl Fn(&str) -> Option<Vec<u8>>,
) -> String {
    if attachments.is_empty() {
        return String::new();
    }
    bridge_debug(&format!(
        "[bridge:inbound-attach] resolving {} attachment(s)",
        attachments.len()
    ));
    let mut resolved = Vec::new();
    for attachment in attachments {
        let Some(data) = fetch(&attachment.file_uuid) else {
            bridge_debug(&format!(
                "[bridge:inbound-attach] fetch {} failed",
                attachment.file_uuid
            ));
            continue;
        };
        let out_path = uploads_dir.join(attachment_disk_name(
            &attachment.file_uuid,
            &attachment.file_name,
        ));
        if let Err(error) =
            fs::create_dir_all(uploads_dir).and_then(|()| fs::write(&out_path, &data))
        {
            bridge_debug(&format!(
                "[bridge:inbound-attach] write {} failed: {error}",
                out_path.display()
            ));
            continue;
        }
        bridge_debug(&format!(
            "[bridge:inbound-attach] resolved {} -> {} ({} bytes)",
            attachment.file_uuid,
            out_path.display(),
            data.len()
        ));
        resolved.push(out_path.to_string_lossy().into_owned());
    }
    format_attachment_path_refs(&resolved)
}

/// `prependPathRefs` (inboundAttachments.ts:142-161). Targets the LAST text
/// block — the reader takes `inputString` from the final processed block, so
/// refs in block 0 are silently ignored for `[text, image]` content. With no
/// text block it appends `{type: "text", text: prefix.trimEnd()}`. Legacy would
/// throw for a non-string/non-array content here; `Other` is left unchanged.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn prepend_path_refs(content: &InboundContent, prefix: &str) -> InboundContent {
    if prefix.is_empty() {
        return content.clone();
    }
    match content {
        InboundContent::Text(text) => InboundContent::Text(format!("{prefix}{text}")),
        InboundContent::Blocks(blocks) => {
            let mut blocks = blocks.clone();
            let last_text = blocks.iter().rposition(|block| {
                block.get("type").and_then(serde_json::Value::as_str) == Some("text")
            });
            match last_text {
                Some(index) => {
                    // `prefix + b.text` stringifies a missing/null/non-string
                    // `text` the JS way (probe: -> `@"a" undefined`, `@"a" 5`,
                    // `@"a" null`); other block keys survive the spread.
                    let text = match blocks[index].get("text") {
                        Some(value) => js_display(value),
                        None => "undefined".to_owned(),
                    };
                    if let Some(object) = blocks[index].as_object_mut() {
                        object.insert(
                            "text".to_owned(),
                            serde_json::json!(format!("{prefix}{text}")),
                        );
                    }
                    InboundContent::Blocks(blocks)
                }
                None => {
                    blocks.push(serde_json::json!({ "type": "text", "text": prefix.trim_end() }));
                    InboundContent::Blocks(blocks)
                }
            }
        }
        InboundContent::Other(value) => InboundContent::Other(value.clone()),
    }
}

/// `resolveAndPrepend` (inboundAttachments.ts:167-175): extract, resolve,
/// prepend. A message without `file_attachments` — the common case — touches no
/// disk and returns the content unchanged.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_and_prepend(
    msg: &serde_json::Value,
    content: &InboundContent,
    uploads_dir: &Path,
    fetch: impl Fn(&str) -> Option<Vec<u8>>,
) -> InboundContent {
    let attachments = extract_inbound_attachments(msg);
    if attachments.is_empty() {
        return content.clone();
    }
    let prefix = resolve_inbound_attachments(uploads_dir, &attachments, fetch);
    prepend_path_refs(content, &prefix)
}

// ---------------------------------------------------------------------------
// Remote-control bridge: crash-recovery pointer (src/bridge/bridgePointer.ts:19-210)
//
// Written right after a bridge session is created, refreshed hourly (the
// backend TTL is rolling), cleared on a clean shutdown, so an unclean death
// leaves a trail `remote-control --continue` can offer to resume. Staleness is
// the FILE's mtime against a 4-hour window — a no-op rewrite is a refresh.
// Read/clear are best-effort (a crash-recovery file must never itself cause a
// crash), and stale/invalid pointers are deleted so they stop re-prompting.
// Scoped per working directory (sanitized, beside the transcript dirs) so two
// concurrent bridges in different repos cannot clobber each other. The fanout
// read for `--continue` takes its worktree list from an injected provider; the
// real one shells out to `git worktree list --porcelain` with a 5 s timeout,
// so the pick/freshness rules are exercisable without git.
// ---------------------------------------------------------------------------

/// `BRIDGE_POINTER_TTL_MS` (bridgePointer.ts:40).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BRIDGE_POINTER_TTL_MS: u64 = 4 * 60 * 60 * 1000;

/// `MAX_WORKTREE_FANOUT` (bridgePointer.ts:19): above this the `--continue`
/// fallback is current-dir-only rather than a parallel stat burst.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_WORKTREE_FANOUT: usize = 50;

/// `BridgePointer.source` (bridgePointer.ts:46).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum BridgePointerSource {
    Standalone,
    Repl,
}

/// The pointer file body, in the written key order of bridgeMain.ts:2715-2719
/// (`sessionId`, `environmentId`, `source`; no trailing newline).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgePointer {
    pub session_id: String,
    pub environment_id: String,
    pub source: BridgePointerSource,
}

/// `BridgePointer & { ageMs }` (bridgePointer.ts:85).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgePointerReading {
    pub pointer: BridgePointer,
    pub age_ms: u64,
}

/// `getBridgePointerPath` (bridgePointer.ts:52-54): the pointer lives beside
/// the transcript dirs, `projects/<sanitizePath(dir)>/bridge-pointer.json`.
/// Uses the ported `sanitizePath`; for paths over 200 characters its hash
/// suffix differs from Bun's (session.rs:143-160 documents the tolerance).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_bridge_pointer_path(projects_dir: &Path, dir: &str) -> PathBuf {
    projects_dir
        .join(crate::session::sanitize_path(dir))
        .join("bridge-pointer.json")
}

/// `writeBridgePointer` (bridgePointer.ts:62-74). Best-effort by contract:
/// failures log and return without touching the caller. Re-calling with the
/// same values is the hourly refresh — same bytes, new mtime.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_bridge_pointer(projects_dir: &Path, dir: &str, pointer: &BridgePointer) {
    let path = get_bridge_pointer_path(projects_dir, dir);
    let result = (|| -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, serde_json::to_string(pointer)?)?;
        Ok(())
    })();
    match result {
        Ok(()) => bridge_debug(&format!("[bridge:pointer] wrote {}", path.display())),
        Err(error) => bridge_debug(&format!("[bridge:pointer] write failed: {error}")),
    }
}

/// `readBridgePointer` (bridgePointer.ts:83-113). `None` for a missing or
/// unreadable file, corrupted JSON, a schema mismatch, or a pointer whose mtime
/// is more than [`BRIDGE_POINTER_TTL_MS`] old — the last two also DELETE the
/// file so it cannot re-prompt after the backend has GC'd the environment. A
/// stat/read failure returns `None` without clearing (the legacy try/catch
/// wraps both syscalls before the schema check).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_bridge_pointer(
    projects_dir: &Path,
    dir: &str,
    now_ms: u64,
) -> Option<BridgePointerReading> {
    let path = get_bridge_pointer_path(projects_dir, dir);
    let metadata = fs::metadata(&path).ok()?;
    let mtime = metadata.modified().ok()?;
    let raw = read_bounded_lifecycle_text(&path, MAX_LIFECYCLE_LOCK_BYTES).ok()?;
    let mtime_ms = match mtime.duration_since(UNIX_EPOCH) {
        Ok(since_epoch) => since_epoch.as_millis() as i128,
        Err(before_epoch) => -(before_epoch.duration().as_millis() as i128),
    };
    // Object-only: serde's derived structs also accept the SEQUENCE form
    // (`["s","e","standalone"]`), which the zod schema rejects — parse through
    // a Value first so an array payload counts as a schema mismatch (probe).
    let parsed = serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .filter(|value| value.is_object())
        .and_then(|value| serde_json::from_value::<BridgePointer>(value).ok());
    let Some(parsed) = parsed else {
        bridge_debug(&format!(
            "[bridge:pointer] invalid schema, clearing: {}",
            path.display()
        ));
        clear_bridge_pointer(projects_dir, dir);
        return None;
    };
    // `Math.max(0, Date.now() - mtimeMs)` — a future mtime reports age 0.
    let age_ms = (now_ms as i128 - mtime_ms).max(0) as u64;
    if age_ms > BRIDGE_POINTER_TTL_MS {
        bridge_debug(&format!(
            "[bridge:pointer] stale (>4h mtime), clearing: {}",
            path.display()
        ));
        clear_bridge_pointer(projects_dir, dir);
        return None;
    }
    Some(BridgePointerReading {
        pointer: parsed,
        age_ms,
    })
}

/// `clearBridgePointer` (bridgePointer.ts:190-202): idempotent — ENOENT is the
/// expected state after a clean shutdown.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_bridge_pointer(projects_dir: &Path, dir: &str) {
    let path = get_bridge_pointer_path(projects_dir, dir);
    match fs::remove_file(&path) {
        Ok(()) => bridge_debug(&format!("[bridge:pointer] cleared {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => bridge_debug(&format!("[bridge:pointer] clear failed: {error}")),
    }
}

/// The pointer plus the directory it was found in (bridgePointer.ts:129-131),
/// so the caller can clear the right file on resume failure.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgePointerHit {
    pub pointer: BridgePointerReading,
    pub dir: PathBuf,
}

/// `readBridgePointerAcrossWorktrees` (bridgePointer.ts:129-184): the REPL
/// bridge writes its pointer under the original cwd, which EnterWorktree may
/// have mutated, while `--continue` runs in the shell cwd — so this checks the
/// launch dir first (one stat, zero exec) and only then fans out across git
/// worktree siblings for the freshest pointer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_bridge_pointer_across_worktrees(
    projects_dir: &Path,
    dir: &Path,
    now_ms: u64,
) -> Option<BridgePointerHit> {
    read_bridge_pointer_across_worktrees_with(
        projects_dir,
        dir,
        now_ms,
        get_worktree_paths_portable,
    )
}

/// The fanout with the worktree listing injected, so the dedupe/cap/freshness
/// rules are testable without git.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn read_bridge_pointer_across_worktrees_with(
    projects_dir: &Path,
    dir: &Path,
    now_ms: u64,
    list_worktrees: impl Fn(&Path) -> Vec<PathBuf>,
) -> Option<BridgePointerHit> {
    let dir_text = dir.to_string_lossy();
    if let Some(pointer) = read_bridge_pointer(projects_dir, &dir_text, now_ms) {
        return Some(BridgePointerHit {
            pointer,
            dir: dir.to_path_buf(),
        });
    }
    let worktrees = list_worktrees(dir);
    if worktrees.len() <= 1 {
        return None;
    }
    if worktrees.len() > MAX_WORKTREE_FANOUT {
        bridge_debug(&format!(
            "[bridge:pointer] {} worktrees exceeds fanout cap {MAX_WORKTREE_FANOUT}, skipping",
            worktrees.len()
        ));
        return None;
    }
    // Dedupe against `dir`; sanitizePath normalizes case/separators so the
    // worktree-list output matches the fast-path key (`C:/` vs stored `c:/`).
    let dir_key = crate::session::sanitize_path(&dir_text);
    let mut freshest: Option<BridgePointerHit> = None;
    for worktree in worktrees {
        let worktree_text = worktree.to_string_lossy();
        if crate::session::sanitize_path(&worktree_text) == dir_key {
            continue;
        }
        let Some(pointer) = read_bridge_pointer(projects_dir, &worktree_text, now_ms) else {
            continue;
        };
        // Strictly lower wins, so a tie keeps the earlier worktree-list entry.
        if freshest
            .as_ref()
            .is_none_or(|current| pointer.age_ms < current.pointer.age_ms)
        {
            freshest = Some(BridgePointerHit {
                pointer,
                dir: worktree,
            });
        }
    }
    if let Some(hit) = &freshest {
        bridge_debug(&format!(
            "[bridge:pointer] fanout found pointer in worktree {} (ageMs={})",
            hit.dir.display(),
            hit.pointer.age_ms
        ));
    }
    freshest
}

/// `getWorktreePathsPortable` (getWorktreePathsPortable.ts:12-27):
/// `git worktree list --porcelain` with a 5 s timeout; `[]` on anything — not a
/// repo, git missing, non-zero exit, timeout. The legacy NFC normalization is
/// not reproduced: paths are only compared after `sanitizePath`, which keeps
/// ASCII alone, so normalization cannot change the comparison.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_worktree_paths_portable(cwd: &Path) -> Vec<PathBuf> {
    let Ok(mut child) = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return Vec::new();
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Vec::new();
                }
                break;
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            // execFile's 5 s timeout kills the child; a hung git must not hang
            // `--continue`.
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
        }
    }
    let Some(mut stdout) = child.stdout.take() else {
        return Vec::new();
    };
    let mut text = String::new();
    if stdout.read_to_string(&mut text).is_err() {
        return Vec::new();
    }
    parse_worktree_porcelain(&text)
}

/// The stdout half of `getWorktreePathsPortable`: keep `worktree <path>` lines
/// only (HEAD/branch/blank lines are dropped).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_worktree_porcelain(stdout: &str) -> Vec<PathBuf> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .collect()
}

/// `logForDebugging` for the bridge slices: this build has no debug-log sink,
/// so lines surface on stderr under `CLAUDE_DEBUG` (the same convention as
/// `log_poll_config_rejected`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn bridge_debug(message: &str) {
    if env_flag_debug() {
        eprintln!("codeness: {message}");
    }
}

#[cfg(test)]
mod bounded_lifecycle_read_tests {
    use super::{
        MAX_BACKGROUND_RECORD_BYTES, MAX_DAEMON_LEASE_BYTES, MAX_LIFECYCLE_LOCK_BYTES,
        MAX_WORKTREE_INCLUDE_BYTES, copy_worktree_include_files,
        read_bounded_lifecycle_bytes_from_reader, read_bounded_lifecycle_text,
    };
    use std::io::{self, Cursor, Read};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        consumed: Arc<AtomicUsize>,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.inner.read(buffer)?;
            self.consumed.fetch_add(count, Ordering::Relaxed);
            Ok(count)
        }
    }

    #[test]
    fn lock_reader_accepts_exact_limit_and_rejects_initial_oversize() {
        assert_eq!(
            read_bounded_lifecycle_bytes_from_reader(Cursor::new(b"1234"), 4, 4).unwrap(),
            b"1234"
        );
        let error = read_bounded_lifecycle_bytes_from_reader(Cursor::new(b"12345"), 5, 4)
            .expect_err("oversized metadata is refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn lifecycle_reader_stops_at_cap_plus_one_when_metadata_is_stale() {
        let consumed = Arc::new(AtomicUsize::new(0));
        let reader = CountingReader {
            inner: Cursor::new(vec![b'x'; 128]),
            consumed: Arc::clone(&consumed),
        };
        assert!(read_bounded_lifecycle_bytes_from_reader(reader, 1, 64).is_err());
        assert_eq!(consumed.load(Ordering::Relaxed), 65);
    }

    #[test]
    fn worktree_include_reader_uses_the_shared_one_mib_bound() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().join("repo");
        let worktree = directory.path().join("worktree");
        std::fs::create_dir_all(&repository).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();

        let path = repository.join(".worktreeinclude");
        std::fs::write(&path, vec![b'x'; MAX_WORKTREE_INCLUDE_BYTES as usize]).unwrap();
        assert!(read_bounded_lifecycle_text(&path, MAX_WORKTREE_INCLUDE_BYTES).is_ok());

        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_WORKTREE_INCLUDE_BYTES + 1).unwrap();
        assert!(read_bounded_lifecycle_text(&path, MAX_WORKTREE_INCLUDE_BYTES).is_err());
        assert!(copy_worktree_include_files(&repository, &worktree).is_empty());
    }

    #[test]
    fn growing_worktree_include_reader_stops_at_cap_plus_one() {
        let consumed = Arc::new(AtomicUsize::new(0));
        let reader = CountingReader {
            inner: Cursor::new(vec![b'x'; MAX_WORKTREE_INCLUDE_BYTES as usize + 16]),
            consumed: Arc::clone(&consumed),
        };
        assert!(
            read_bounded_lifecycle_bytes_from_reader(reader, 1, MAX_WORKTREE_INCLUDE_BYTES)
                .is_err()
        );
        assert_eq!(
            consumed.load(Ordering::Relaxed),
            MAX_WORKTREE_INCLUDE_BYTES as usize + 1
        );
    }

    #[test]
    fn lifecycle_payload_caps_cover_the_active_document_classes() {
        assert_eq!(MAX_LIFECYCLE_LOCK_BYTES, 64 * 1024);
        assert_eq!(MAX_DAEMON_LEASE_BYTES, 64 * 1024);
        assert_eq!(MAX_BACKGROUND_RECORD_BYTES, 4 * 1024 * 1024);
        assert_eq!(MAX_WORKTREE_INCLUDE_BYTES, 1024 * 1024);

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lock");
        std::fs::write(&path, b"holder-token").unwrap();
        assert_eq!(
            read_bounded_lifecycle_text(&path, 64).unwrap(),
            "holder-token"
        );
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(65).unwrap();
        assert!(read_bounded_lifecycle_text(&path, 64).is_err());
    }
}
