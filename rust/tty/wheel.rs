//! Wheel-scroll acceleration: the port of legacy's `computeWheelStep` /
//! `initWheelAccel` / `readScrollSpeedBase` from
//! `src/components/ScrollKeybindingHandler.tsx:47-326`.
//!
//! Legacy is NOT "1 row per wheel event". A wheel tick is the unit of
//! intent; the handler converts it to rows with a stateful accelerator:
//!
//! * Native terminals (`xtermJs = false`): a 40 ms hard window ramps the
//!   multiplier up to 6 (trackpad flicks rail to the cap; slow swipes reset
//!   to the base every event), and a physical-mouse encoder bounce
//!   (flip-then-flip-back within 200 ms) confirms `wheelMode`, which uses the
//!   xterm.js decay curve with STEP 15 / cap 15 so a fast mouse spin covers
//!   ground. `pendingFlip` defers a direction flip by one event so the next
//!   event can tell a bounce from a real reversal; it returns 0 for the
//!   deferred event.
//! * xterm.js (VS Code / Cursor integrated terminals, `xtermJs = true`):
//!   the exponential-decay curve (half-life 150 ms, STEP 5, caps 3/6 by gap)
//!   with the fractional carry (`frac`) that keeps a 1.5 multiplier averaging
//!   1,2,1,2 rows instead of always flooring to 1.
//!
//! `rust/tty.rs` feeds a fixed 1 row per wheel event through
//! `InputEvent::ScrollUp`/`ScrollDown` today — see the module header of the
//! call site — so this module is the landing spot for the real conversion.
//! Timestamps are `f64` milliseconds on the caller's clock (legacy passes
//! `performance.now()`), which keeps the pure function testable without a
//! wall clock: fixtures pass literal offsets and assert literal rows.

/// Hard-window native ramp: events closer than this ramp the multiplier,
/// anything slower resets to the base. (`WHEEL_ACCEL_WINDOW_MS`)
pub const WHEEL_ACCEL_WINDOW_MS: f64 = 40.0;
/// Native ramp step per in-window event. (`WHEEL_ACCEL_STEP`)
pub const WHEEL_ACCEL_STEP: f64 = 0.3;
/// Native multiplier cap. (`WHEEL_ACCEL_MAX`)
pub const WHEEL_ACCEL_MAX: f64 = 6.0;

/// A bounce flip-back must arrive within this to confirm wheel mode.
/// (`WHEEL_BOUNCE_GAP_MAX_MS`)
pub const WHEEL_BOUNCE_GAP_MAX_MS: f64 = 200.0;
/// Wheel-mode decay STEP (xterm.js STEP x3 for the lower event rate).
/// (`WHEEL_MODE_STEP`)
pub const WHEEL_MODE_STEP: f64 = 15.0;
/// Wheel-mode multiplier cap. (`WHEEL_MODE_CAP`)
pub const WHEEL_MODE_CAP: f64 = 15.0;
/// Max multiplier growth per wheel-mode event. (`WHEEL_MODE_RAMP`)
pub const WHEEL_MODE_RAMP: f64 = 3.0;
/// Idle gap past which wheel mode disengages (possible device switch).
/// (`WHEEL_MODE_IDLE_DISENGAGE_MS`)
pub const WHEEL_MODE_IDLE_DISENGAGE_MS: f64 = 1500.0;

/// xterm.js decay half-life. (`WHEEL_DECAY_HALFLIFE_MS`)
pub const WHEEL_DECAY_HALFLIFE_MS: f64 = 150.0;
/// xterm.js decay STEP. (`WHEEL_DECAY_STEP`)
pub const WHEEL_DECAY_STEP: f64 = 5.0;
/// Same-batch events below this gap are proportional reporting: 1 row.
/// (`WHEEL_BURST_MS`)
pub const WHEEL_BURST_MS: f64 = 5.0;
/// Gap at or above which the decay cap is the slow (precision) cap.
/// (`WHEEL_DECAY_GAP_MS`)
pub const WHEEL_DECAY_GAP_MS: f64 = 80.0;
/// Decay cap for slow events. (`WHEEL_DECAY_CAP_SLOW`)
pub const WHEEL_DECAY_CAP_SLOW: f64 = 3.0;
/// Decay cap for fast events. (`WHEEL_DECAY_CAP_FAST`)
pub const WHEEL_DECAY_CAP_FAST: f64 = 6.0;
/// Idle gap past which the decay curve restarts at the kick value.
/// (`WHEEL_DECAY_IDLE_MS`)
pub const WHEEL_DECAY_IDLE_MS: f64 = 500.0;

/// Trackpad-flick signature: this many consecutive sub-`WHEEL_BURST_MS`
/// events disengage wheel mode (mouse produces <= 3, trackpad 100+).
const TRACKPAD_BURST_COUNT: u32 = 5;

/// `WheelAccelState` (`ScrollKeybindingHandler.tsx:142-170`). All times are
/// milliseconds on the caller's clock; `time` starts at 0, so the first
/// event's gap is its own timestamp, exactly like legacy's `time: 0`.
#[derive(Clone, Debug)]
pub struct WheelAccelState {
    pub time: f64,
    pub mult: f64,
    /// 0 = unset, 1 = down, -1 = up.
    pub dir: i32,
    pub xterm_js: bool,
    pub frac: f64,
    pub base: f64,
    pub pending_flip: bool,
    pub wheel_mode: bool,
    pub burst_count: u32,
}

/// `initWheelAccel(xtermJs, base)` (`ScrollKeybindingHandler.tsx:314-326`).
pub fn init_wheel_accel(xterm_js: bool, base: f64) -> WheelAccelState {
    WheelAccelState {
        time: 0.0,
        mult: base,
        dir: 0,
        xterm_js,
        frac: 0.0,
        base,
        pending_flip: false,
        wheel_mode: false,
        burst_count: 0,
    }
}

/// `readScrollSpeedBase` (`ScrollKeybindingHandler.tsx:305-310`): read
/// `CLAUDE_CODE_SCROLL_SPEED`, default 1, NaN/<=0 -> 1, clamp to 20. Legacy
/// reads `process.env` at call time; this port takes the raw string so the
/// parse is pure and testable, and the host passes the env value in.
pub fn read_scroll_speed_base(raw: Option<&str>) -> f64 {
    let Some(raw) = raw else { return 1.0 };
    let Ok(n) = raw.trim().parse::<f64>() else {
        return 1.0;
    };
    if !n.is_finite() || n <= 0.0 {
        1.0
    } else {
        n.min(20.0)
    }
}

/// `computeWheelStep(state, dir, now)` (`ScrollKeybindingHandler.tsx:176-297`):
/// rows to scroll for one wheel event, mutating the accelerator. `dir` is
/// 1 (down/wheel-down) or -1 (up/wheel-up); `now` is milliseconds on the
/// caller's clock. Returns 0 when a native direction flip is deferred for
/// bounce detection.
pub fn compute_wheel_step(state: &mut WheelAccelState, dir: i32, now: f64) -> usize {
    if !state.xterm_js {
        // Device-switch guard 1: idle disengage, before the pending-flip
        // resolve, so a pending bounce cannot bypass it.
        if state.wheel_mode && now - state.time > WHEEL_MODE_IDLE_DISENGAGE_MS {
            state.wheel_mode = false;
            state.burst_count = 0;
            state.mult = state.base;
        }

        // Resolve a deferred flip against the pre-flip dir/time.
        if state.pending_flip {
            state.pending_flip = false;
            if dir != state.dir || now - state.time > WHEEL_BOUNCE_GAP_MAX_MS {
                // Real reversal (or a too-late flip-back): commit, the
                // deferred event's 1 row is lost (acceptable latency).
                state.dir = dir;
                state.time = now;
                state.mult = state.base;
                return state.mult.floor() as usize;
            }
            // Bounce confirmed: flipped back within the window.
            state.wheel_mode = true;
        }
        let gap = now - state.time;
        if dir != state.dir && state.dir != 0 {
            // Flip: defer; the next event decides bounce vs. real reversal.
            state.pending_flip = true;
            state.time = now;
            return 0;
        }
        state.dir = dir;
        state.time = now;

        // Mouse (wheel mode, sticky until a device-switch signal).
        if state.wheel_mode {
            if gap < WHEEL_BURST_MS {
                if state.burst_count + 1 >= TRACKPAD_BURST_COUNT {
                    // Trackpad-flick signature: disengage.
                    state.wheel_mode = false;
                    state.burst_count = 0;
                    state.mult = state.base;
                } else {
                    state.burst_count += 1;
                    return 1;
                }
            } else {
                state.burst_count = 0;
            }
        }
        if state.wheel_mode {
            let m = 0.5_f64.powf(gap / WHEEL_DECAY_HALFLIFE_MS);
            let cap = WHEEL_MODE_CAP.max(state.base * 2.0);
            let next = 1.0 + (state.mult - 1.0) * m + WHEEL_MODE_STEP * m;
            state.mult = cap.min(next).min(state.mult + WHEEL_MODE_RAMP);
            return state.mult.floor() as usize;
        }

        // Trackpad / hi-res (native, non-wheel-mode): 40 ms hard window.
        if gap > WHEEL_ACCEL_WINDOW_MS {
            state.mult = state.base;
        } else {
            let cap = WHEEL_ACCEL_MAX.max(state.base * 2.0);
            state.mult = (state.mult + WHEEL_ACCEL_STEP).min(cap);
        }
        return state.mult.floor() as usize;
    }

    // xterm.js (VS Code / browser wheel events): exponential decay.
    let gap = now - state.time;
    let same_dir = dir == state.dir;
    state.time = now;
    state.dir = dir;
    if same_dir && gap < WHEEL_BURST_MS {
        return 1;
    }
    if !same_dir || gap > WHEEL_DECAY_IDLE_MS {
        // Reversal or long idle: restart at the kick value so the first
        // click after a pause moves a visible amount.
        state.mult = 2.0;
        state.frac = 0.0;
    } else {
        let m = 0.5_f64.powf(gap / WHEEL_DECAY_HALFLIFE_MS);
        let cap = if gap >= WHEEL_DECAY_GAP_MS {
            WHEEL_DECAY_CAP_SLOW
        } else {
            WHEEL_DECAY_CAP_FAST
        };
        state.mult = (1.0 + (state.mult - 1.0) * m + WHEEL_DECAY_STEP * m).min(cap);
    }
    let total = state.mult + state.frac;
    let rows = total.floor();
    state.frac = total - rows;
    rows as usize
}


















































































































































































































































































 
