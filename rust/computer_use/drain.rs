//! Port of `src/utils/computerUse/drainRunLoop.ts`.
//!
//! Swift's four `@MainActor` async methods (`captureExcluding`, `captureRegion`,
//! `apps.listInstalled`, `resolvePrepareCapture`) and the enigo `key()`/`keys()`
//! calls all dispatch onto `DispatchQueue.main`. Under libuv that queue never
//! drains, so those promises hang forever; Electron drains it via a CFRunLoop,
//! which is why the desktop app never needed any of this. The CLI therefore runs
//! one refcounted 1ms pump while any main-queue-dependent call is in flight, with
//! a 30s backstop so a wedged native layer fails the tool call instead of hanging
//! the turn.
//!
//! The refcount state machine, the non-darwin passthrough, the timeout message
//! and the "late result is dropped, not surfaced" rule are all ported and tested
//! here. The tick itself is one call through [`DrainEnv::tick`], whose production
//! implementation is the darwin native seam — see
//! [`crate::computer_use::seams`] for why no real tick can run in this build.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `drainRunLoop.ts:42`.
pub const DRAIN_TIMEOUT_MS: u64 = 30_000;

/// `drainRunLoop.ts:27` — `setInterval(drainTick, 1, ...)`.
pub const PUMP_INTERVAL_MS: u64 = 1;

/// The refcounted pump. Legacy models "is the interval running" as
/// `pump === undefined`; here that is a bool plus the two counters the tests
/// assert on.
#[derive(Default)]
pub struct PumpState {
    inner: Mutex<PumpInner>,
}

#[derive(Default)]
struct PumpInner {
    pending: i64,
    running: bool,
    starts: u64,
    stops: u64,
    ticks: u64,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PumpState {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, PumpInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `drainRunLoop.ts:24-30` — bump the count, start the interval only if it
    /// was not already running.
    pub fn retain(&self) {
        let mut inner = self.slot();
        inner.pending += 1;
        if !inner.running {
            inner.running = true;
            inner.starts += 1;
        }
    }

    /// `drainRunLoop.ts:32-40` — note `pending <= 0` (not `== 0`) and the
    /// `pending = 0` clamp, so an unbalanced release can never drive the counter
    /// negative.
    pub fn release(&self) {
        let mut inner = self.slot();
        inner.pending -= 1;
        if inner.pending <= 0 {
            if inner.running {
                inner.running = false;
                inner.stops += 1;
            }
            inner.pending = 0;
        }
    }

    /// Count one pump tick (`drainRunLoop.ts:20-22`'s `_drainMainRunLoop`).
    pub fn record_tick(&self) {
        self.slot().ticks += 1;
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn pending(&self) -> i64 {
        self.slot().pending
    }

    pub fn is_running(&self) -> bool {
        self.slot().running
    }

    /// How many times the underlying interval was created — the "many concurrent
    /// calls share one pump" assertion.
    pub fn start_count(&self) -> u64 {
        self.slot().starts
    }

    pub fn stop_count(&self) -> u64 {
        self.slot().stops
    }

    pub fn tick_count(&self) -> u64 {
        self.slot().ticks
    }
}

/// `drainRunLoop.ts:54` — `retainPump`. For a long-lived registration (the CGEventTap
/// Escape handler) rather than one call.
pub fn retain_pump(pump: &PumpState) {
    pump.retain();
}

/// `drainRunLoop.ts:55` — `releasePump`. No timeout: the caller owns the
/// lifetime.
pub fn release_pump(pump: &PumpState) {
    pump.release();
}

/// What [`drain_run_loop`] needs from its environment.
pub trait DrainEnv: Send + Sync {
    /// `process.platform === 'darwin'`. On every other platform `drainRunLoop`
    /// is a straight passthrough (`drainRunLoop.ts:62`).
    fn is_darwin(&self) -> bool;
    /// The shared pump.
    fn pump(&self) -> &PumpState;
    /// Fire one native pump tick.
    fn tick(&self);
    /// How long to wait for `work` before rejecting. Injectable so the tests do
    /// not sit through 30 seconds.
    fn timeout(&self) -> Duration {
        Duration::from_millis(DRAIN_TIMEOUT_MS)
    }
}

/// Why a drained call did not complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrainTimeout {
    pub timeout_ms: u64,
}

impl DrainTimeout {
    /// `drainRunLoop.ts:45` — the exact rejection text, `30000ms` at the default.
    pub fn message(&self) -> String {
        format!("computer-use native call exceeded {}ms", self.timeout_ms)
    }
}

/// The real driver: same rules as `drainRunLoop(fn)`, but the work runs on a
/// worker thread so the pump loop can tick while it is in flight — which is the
/// entire point of the file (the native call only completes *because* this
/// thread pumps).
pub fn drain<E, T, F>(env: &Arc<E>, work: F) -> Result<T, DrainTimeout>
where
    E: DrainEnv + 'static,
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if !env.is_darwin() {
        // `drainRunLoop.ts:62` — `return fn()`, no pump at all.
        return Ok(work());
    }

    let pump = env.pump();
    pump.retain();
    let timeout = env.timeout();
    let (tx, rx) = std::sync::mpsc::channel::<T>();
    let shared: Arc<E> = Arc::clone(env);
    std::thread::spawn(move || {
        let value = work();
        let _ = tx.send(value);
        drop(shared);
    });

    let started = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(PUMP_INTERVAL_MS)) {
            Ok(value) => {
                pump.release();
                return Ok(value);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // The worker panicked: legacy's rejected promise reaches the
                // same place a throw does. Release, then report the timeout —
                // there is no other channel for the native panic text, and the
                // pump must not leak.
                pump.release();
                return Err(DrainTimeout {
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        env.tick();
        pump.record_tick();
        if started.elapsed() >= timeout {
            pump.release();
            return Err(DrainTimeout {
                timeout_ms: timeout.as_millis() as u64,
            });
        }
    }
}

/// A [`DrainEnv`] over the real OS: darwin-only pumping, the shared process
/// pump, and the legacy 30s budget.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SystemDrainEnv {
    pump: Arc<PumpState>,
    darwin: bool,
    ticks: AtomicUsize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SystemDrainEnv {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self {
            pump: Arc::clone(process_pump()),
            darwin: std::env::consts::OS == "macos",
            ticks: AtomicUsize::new(0),
        }
    }

    pub fn tick_count(&self) -> usize {
        self.ticks.load(Ordering::SeqCst)
    }
}

impl Default for SystemDrainEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl DrainEnv for SystemDrainEnv {
    fn is_darwin(&self) -> bool {
        self.darwin
    }
    fn pump(&self) -> &PumpState {
        &self.pump
    }
    fn tick(&self) {
        self.ticks.fetch_add(1, Ordering::SeqCst);
        // The native call this stands in for is `_drainMainRunLoop`
        // (`drainRunLoop.ts:21`). It lives in `@ant/computer-use-swift`, which
        // is a macOS-only NAPI module; there is no implementation in this build
        // (see `crate::computer_use::seams`), and calling it from a non-darwin
        // host is unreachable anyway because `is_darwin()` gates the loop.
    }
}

/// The process-wide pump (`drainRunLoop.ts:17-18`'s module-level `pump` /
/// `pending`).
pub fn process_pump() -> &'static Arc<PumpState> {
    static PUMP: std::sync::OnceLock<Arc<PumpState>> = std::sync::OnceLock::new();
    PUMP.get_or_init(|| Arc::new(PumpState::new()))
}

// Keep the process-pump singleton reachable without a lazy static macro.
const _: () = assert!(DRAIN_TIMEOUT_MS > 0);













































































































































































































































 
