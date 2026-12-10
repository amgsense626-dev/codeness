//! Port of `src/utils/computerUse/escHotkey.ts`.
//!
//! A global Escape-to-abort. While registered, Escape is consumed system-wide,
//! which is prompt-injection defence: a model-driven action cannot dismiss a
//! permission dialog by pressing Escape. Lifecycle is pinned to the lock —
//! register on a *fresh* acquire (`wrapper.tsx`'s `acquireCuLock`), unregister on
//! release (`cleanup.ts`) — and because the tap's `CFRunLoopSource` sits in
//! `.defaultMode` on the main run loop, the registration holds a drain-pump
//! retain for its whole lifetime.
//!
//! Four behaviours are load-bearing and tested here:
//! 1. darwin-only (`escHotkey.ts:26`) — a non-mac host returns `false` and never
//!    touches the pump or the host;
//! 2. idempotence (`:27`) — a second register returns `true` without a second
//!    `retainPump`, which would otherwise leak a pump reference no release
//!    balances;
//! 3. a `false` from `registerEscape` (`:29-34`) logs and returns `false`
//!    **without** retaining — `CGEvent.tapCreate` failed, usually a missing
//!    Accessibility grant. Computer use still works, just without the abort;
//! 4. `releasePump()` runs in a `finally` (`:43-49`), so a throwing native
//!    `unregister()` still drops the pump and still clears `registered`.
//!
//! [`EscHotkey::notify_expected_escape`] is the hole punched for
//! model-synthesized Escapes: the executor's `key("escape")` calls it before
//! posting the event so the tap does not read the model's own keypress as a user
//! abort. Swift schedules a 100ms decay so a CGEvent that never reaches the
//! callback does not eat the user's next Escape.

use std::sync::{Arc, Mutex};

use crate::computer_use::drain::{PumpState, release_pump, retain_pump};
use crate::computer_use::seams::NativeSurface;

/// `escHotkey.ts:23` — the module-level `registered` flag, plus the two handles
/// the register path needs in order to release them symmetrically.
pub struct EscHotkey {
    state: Mutex<Inner>,
}

struct Inner {
    registered: bool,
    host: Option<Arc<dyn NativeSurface>>,
    pump: Option<Arc<PumpState>>,
    /// The callback the tap holds. Retained so a test can fire the abort exactly
    /// the way the native layer would.
    on_escape: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for EscHotkey {
    fn default() -> Self {
        Self {
            state: Mutex::new(Inner {
                registered: false,
                host: None,
                pump: None,
                on_escape: None,
            }),
        }
    }
}

impl EscHotkey {
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `registered` (`escHotkey.ts:23`).
    pub fn is_registered(&self) -> bool {
        self.state().registered
    }

    /// `escHotkey.ts:25-39`.
    ///
    /// Returns whether Escape will abort the turn. `false` off-darwin, or when
    /// the native `registerEscape` reported failure.
    ///
    /// `log` receives the two legacy debug lines verbatim (`[cu-esc] registered`,
    /// `[cu-esc] registerEscape returned false`); the caller routes them to
    /// `logForDebugging`, which is why it is a callback rather than an
    /// `eprintln!` — the level differs between the two sites
    /// (`warn` at `:32`, default at `:37`).
    pub fn register(
        &self,
        host: Arc<dyn NativeSurface>,
        pump: Arc<PumpState>,
        is_darwin: bool,
        on_escape: Arc<dyn Fn() + Send + Sync>,
        mut log: impl FnMut(&str),
    ) -> bool {
        if !is_darwin {
            // `escHotkey.ts:26` — the platform guard runs *before* the
            // `registered` check, so a repeat call off-darwin cannot report a
            // success it never earned.
            return false;
        }
        if self.is_registered() {
            // `escHotkey.ts:27` — true, and critically no second retain.
            return true;
        }
        if !host.register_escape(Arc::clone(&on_escape)) {
            log("[cu-esc] registerEscape returned false");
            return false;
        }
        retain_pump(&pump);
        {
            let mut state = self.state();
            state.registered = true;
            state.host = Some(host);
            state.pump = Some(pump);
            state.on_escape = Some(on_escape);
        }
        log("[cu-esc] registered");
        true
    }

    /// `escHotkey.ts:41-50`.
    ///
    /// The native error is *returned*, not swallowed: this function models the
    /// hotkey module, while `cleanup.ts:70-77` is the caller that swallows (a held
    /// lock blocks the next session, so a NAPI unregister failure must not prevent
    /// the release). What the `finally` guarantees is that the pump reference
    /// drops and the flag clears either way.
    pub fn unregister(&self, mut log: impl FnMut(&str)) -> Result<(), String> {
        if !self.is_registered() {
            // Idempotent — no-ops if registration failed at acquire
            // (`cleanup.ts:69`'s comment).
            return Ok(());
        }
        let (host, pump) = {
            let state = self.state();
            (state.host.clone(), state.pump.clone())
        };

        let mut result = Ok(());
        if let Some(host) = host.as_ref() {
            result = host.unregister_hotkey();
        }
        // `finally` (`escHotkey.ts:45-49`): release, clear, log — even on throw.
        if let Some(pump) = pump {
            release_pump(&pump);
        }
        {
            let mut state = self.state();
            state.registered = false;
            state.host = None;
            state.pump = None;
            state.on_escape = None;
        }
        log("[cu-esc] unregistered");
        result
    }

    /// `escHotkey.ts:52-55` — no-op when not registered, so the executor can call
    /// it on every bare-Escape keypress with no platform check of its own.
    pub fn notify_expected_escape(&self) {
        if !self.is_registered() {
            return;
        }
        if let Some(host) = self.state().host.clone() {
            host.notify_expected_escape();
        }
    }

    /// Fire the registered Escape callback, the way the CGEventTap would.
    /// Returns false when nothing is registered. Production never calls this;
    /// the tests use it to prove the abort callback is the one that was passed
    /// in, and that it survives registration.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn fire_escape(&self) -> bool {
        // Clone then drop the guard before calling: `std::sync::Mutex` is not
        // reentrant, and the callback is free to call back into this type (the
        // production callback aborts the turn, which reaches `cleanup`).
        let callback = {
            let state = self.state();
            if !state.registered {
                return false;
            }
            state.on_escape.clone()
        };
        match callback {
            Some(cb) => {
                cb();
                true
            }
            None => false,
        }
    }
}

































































































































































































































































 
