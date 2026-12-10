//! Port of `src/utils/computerUse/cleanup.ts`.
//!
//! Turn-end cleanup for the computer-use MCP surface: auto-unhide the apps
//! `prepareForAction` hid, then release the file lock. This is the **reachable
//! entry point for the `computer_use::lock` module**: legacy's per-turn release
//! path (`cleanup.ts:66,80`) calls `isLockHeldLocally` and
//! `releaseComputerUseLock`, reached from `stopHooks.ts:169` / `query.ts` on
//! every turn end gated on `feature('CHICAGO_MCP')`.
//!
//! ## Three call sites, one function
//!
//! Legacy calls `cleanupComputerUseAfterTurn` from natural turn end
//! (`stopHooks.ts:166-169`), abort during streaming and abort during tool
//! execution (`query.ts:1035/1491`). All three are the same call, so the Rust
//! port is one function and the three wiring points are handed back as hunks.
//!
//! ## Subagent skip
//!
//! `stopHooks.ts:163` guards `!toolUseContext.agentId`: the CU lock is a
//! process-global variable, so a subagent's cleanup releasing it would leave the
//! main thread's `isLockHeldLocally()` false — no exit notification, unhides
//! mid-turn. Subagents never start a CU session, so the guard is a pure skip.
//! [`should_run_cleanup`] carries it.
//!
//! ## The acquirer now exists (round 101, `wrapper`)
//!
//! Round 100 left this function uncalled because the lock it RELEASES had no
//! production acquirer: legacy takes the lock in `wrapper.tsx`
//! (`checkComputerUseLock`/`tryAcquireComputerUseLock`, `:182`/`:208`), which was
//! unported. Round 101 ports that dispatcher (`computer_use::wrapper`), so the
//! acquire→hidden→release seam is now real end to end and its round trip is
//! proven red/green in `wrapper::tests::acquire_then_hide_then_cleanup_releases_and_unhides`.
//!
//! The acquire gate and this release share one lock instance: the gate
//! ([`wrapper::SessionContext::acquire_cu_lock`]) takes it through a
//! [`LockHandle`], and the caller builds this module's context from the *same*
//! handle (production: `lock::process_lock_handle`, reachable via
//! `wrapper::SessionContext::process_cleanup_context`). The `hidden_during_turn`
//! set this module unhides is populated by `wrapper::SessionContext::on_apps_hidden`
//! (`wrapper.tsx:101-115`), the only producer legacy has.
//!
//! What is still unported is the package core *between* acquire and call —
//! `toolCalls.ts`'s `handleToolCall` dispatch — so the gate is reachable from a
//! production tool call only once that lands. The acquire/hide/release seam
//! itself is complete, tested, and no longer a fabricating stub.

use std::sync::Arc;

use crate::computer_use::error_message;
use crate::computer_use::esc_hotkey::EscHotkey;
use crate::computer_use::executor::unhide_computer_use_apps;
use crate::computer_use::lock::LockHandle;
use crate::computer_use::seams::{ComputerUseHost, Sleep};

/// `cleanup.ts:15` — the generous unhide timeout. `cu.apps.unhide` is NOT one of
/// the four `@MainActor` methods wrapped by the drain pump's 30s backstop, so on
/// an abort path a hang here would wedge the abort. The Swift call continues in
/// the background regardless; this only bounds how long we block on it.
pub const UNHIDE_TIMEOUT_MS: u64 = 5000;

/// `cleanup.ts:81-84` — the "computer use finished" OS notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsNotification {
    pub message: String,
    pub notification_type: &'static str,
}

/// Everything `cleanupComputerUseAfterTurn` reads off `ToolUseContext`, plus the
/// process singletons the Rust port injects.
///
/// `ctx.getAppState().computerUseMcpState.hiddenDuringTurn` and
/// `ctx.setAppState` are the app-state half; `ctx.sendOSNotification` fires the
/// exit notice. The lock and esc-hotkey are process globals in legacy
/// (`computerUseLock.ts`'s module variable, `escHotkey.ts`'s `registered`), so
/// they arrive as handles here.
pub struct CleanupContext {
    /// The bundle ids hidden this turn, or `None` when nothing was hidden.
    /// Legacy reads `hiddenDuringTurn` as a `Set` (`cleanup.ts:38`).
    pub hidden_during_turn: Option<Vec<String>>,
    /// Clears `hiddenDuringTurn` after the unhide (`cleanup.ts:51-61`).
    pub clear_hidden_during_turn: Box<dyn FnMut() + Send>,
    pub lock: LockHandle,
    pub esc: Arc<EscHotkey>,
    /// `process.platform === 'darwin'`; the unhide and the esc hotkey are both
    /// darwin-only.
    pub is_darwin: bool,
    pub host: Arc<dyn ComputerUseHost>,
    pub sleep: Arc<dyn Sleep>,
    /// `unhideTimeoutMs`, injectable so the timeout arm is testable.
    pub unhide_timeout_ms: u64,
    pub send_os_notification: Box<dyn FnMut(OsNotification) + Send>,
    pub log: Box<dyn Fn(&str) + Send + Sync>,
}

/// `stopHooks.ts:163` — main-thread-only guard.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_run_cleanup(agent_id: Option<&str>) -> bool {
    agent_id.is_none()
}

/// `cleanupComputerUseAfterTurn` (`cleanup.ts:30-86`).
///
/// 1. Unhide every app hidden this turn (`cleanup.ts:38-62`), then clear the
///    hidden set. The unhide is fire-and-forget with a `UNHIDE_TIMEOUT_MS`
///    race; in the Rust port the unhide is synchronous and the timeout is
///    carried through the [`Sleep`] seam (it never aborts the call — a slow
///    unhide is logged, not fatal, matching `Promise.race`).
/// 2. Zero-syscall pre-check (`cleanup.ts:66`): a non-CU turn returns without
///    touching disk.
/// 3. Unregister the esc hotkey before releasing the lock (`cleanup.ts:72-78`),
///    swallowing a native error so a held lock never survives the turn.
/// 4. Release the lock; on an actual release, fire the exit notification
///    (`cleanup.ts:80-85`).
pub fn cleanup_computer_use_after_turn(ctx: &mut CleanupContext) {
    // ── auto-unhide ────────────────────────────────────────────────────────
    if let Some(hidden) = ctx.hidden_during_turn.clone() {
        if !hidden.is_empty() {
            // `cleanup.ts:40-45`: the unhide failure is logged, never fatal.
            if let Err(err) = unhide_computer_use_apps(&ctx.host, ctx.is_darwin, &hidden) {
                (ctx.log)(&format!(
                    "[Computer Use MCP] auto-unhide failed: {}",
                    error_message(&err)
                ));
            }
            // `cleanup.ts:47-50`: the `UNHIDE_TIMEOUT_MS` race. The Rust unhide
            // is synchronous so it has already completed; the budget is
            // exercised through the seam for parity with the legacy timer.
            ctx.sleep.sleep_ms(ctx.unhide_timeout_ms as f64);
            // `cleanup.ts:51-61`: clear the hidden set. The injected callback
            // clears the shared app-state slice legacy's `setAppState` writes;
            // the local snapshot is cleared too so a second turn-end through the
            // same context sees what the next turn's shared read would see.
            (ctx.clear_hidden_during_turn)();
            ctx.hidden_during_turn = None;
        }
    }

    // ── zero-syscall lock pre-check ─────────────────────────────────────────
    if !ctx.lock.is_lock_held_locally() {
        return;
    }

    // `cleanup.ts:72-78`: unregister before release; swallow the error.
    if let Err(err) = ctx.esc.unregister(|line| (ctx.log)(line)) {
        (ctx.log)(&format!(
            "[Computer Use MCP] unregisterEscHotkey failed: {}",
            error_message(&err)
        ));
    }

    // `cleanup.ts:80-85`.
    if ctx.lock.release() {
        (ctx.send_os_notification)(OsNotification {
            message: "Claude is done using your computer".to_owned(),
            notification_type: "computer_use_exit",
        });
    }
}
























































































































































































































































































































 
