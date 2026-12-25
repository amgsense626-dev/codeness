//! Mouse capture & fullscreen gate — port of `src/utils/fullscreen.ts`.
//!
//! SGR mouse tracking (DEC 1000/1002/1003/1006) takes the mouse away from the
//! terminal emulator: while it is on, a click-drag is reported to us instead of
//! being used for the terminal's own copy-on-select. Legacy therefore only turns
//! it on where the app has a real use for it, and gives the user an escape hatch
//! (`CLAUDE_CODE_DISABLE_MOUSE=1`) to keep alt-screen and keyboard scrolling while
//! handing the mouse back. Rust used to enable it unconditionally for every
//! interactive user, which broke native selection for all of them while the loop
//! only ever consumed wheel events (`run_tui`'s `Event::Mouse` arm maps
//! `scroll:lineUp` / `scroll:lineDown` and nothing else).
//!
//! The gate is one predicate over plain `Option<&str>` env values plus the
//! interactive bit, so it is testable without a terminal and without mutating
//! `std::env` (which would race the other env-reading tests in this binary).

use std::sync::atomic::{AtomicBool, Ordering};

/// `isEnvTruthy` (`src/utils/envUtils.ts:32-37`): `1`/`true`/`yes`/`on` after
/// JS `toLowerCase().trim()`. Unset and empty are both false -- JS `!envVar`
/// short-circuits on `""` before the value list is consulted.
///
/// Local rather than `crate::config::is_env_truthy`: that one takes `&str`, so it
/// cannot express "unset", which is a distinct input here. Deliberately stricter
/// than the neighbouring `plain_repl_requested()`'s `!= "0"` shape, because
/// legacy's value set is the specification (see the asymmetry test).
pub(super) fn env_truthy(value: Option<&str>) -> bool {
    match value {
        Some(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        None => false,
    }
}

/// `isEnvDefinedFalsy` (`src/utils/envUtils.ts:39-47`): `0`/`false`/`no`/`off`.
/// Unset and empty are NOT falsy -- `if (envVar === undefined) return false`
/// then `if (!envVar) return false` -- so an empty var falls through to the
/// default rather than acting as an explicit opt-out.
fn env_defined_falsy(value: Option<&str>) -> bool {
    match value {
        Some(value) if !value.is_empty() => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        _ => false,
    }
}

/// The env-only half of `isTmuxControlModeEnvHeuristic`
/// (`src/utils/fullscreen.ts:29-36`): tmux is running, the terminal emulator is
/// iTerm2, and `TERM` is not a screen-/tmux-family value. That combination means
/// `tmux -CC`, where iTerm2 renders the panes natively, alt-screen plus mouse
/// tracking corrupts terminal state on double-click and the wheel is dead.
///
/// DIVERGENCE, recorded: legacy backs this heuristic with a synchronous
/// `tmux display-message -p '#{client_control_mode}'` probe
/// (`fullscreen.ts:56-86`) for the SSH case where `TERM_PROGRAM` does not
/// propagate, because the probe lost an async race against React render. The Rust
/// TUI has no equivalent render race -- the gate is read once, before the loop
/// starts -- and spawning a subprocess from a pure predicate is not something
/// these tests can cover offline, so only the heuristic ports. A coder-tmux user
/// gets mouse capture where legacy would not, which is the pre-existing
/// behaviour of every other path in this module, not a new regression.
pub(super) fn tmux_control_mode_from_env(
    tmux: Option<&str>,
    term_program: Option<&str>,
    term: Option<&str>,
) -> bool {
    if tmux.unwrap_or("").is_empty() {
        return false;
    }
    if term_program != Some("iTerm.app") {
        return false;
    }
    let term = term.unwrap_or("");
    !term.starts_with("screen") && !term.starts_with("tmux")
}

/// `isFullscreenEnvEnabled` (`src/utils/fullscreen.ts:112-129`), argument-shaped.
///
/// Order is load-bearing and mirrors legacy exactly: an explicit falsy
/// `CLAUDE_CODE_NO_FLICKER` wins over an explicit truthy one, the tmux -CC
/// auto-disable comes next, and `USER_TYPE === 'ant'` is the fallthrough default.
/// The last comparison is exact-string: `'Ant'`, `'ant '` and `''` are all false,
/// because `process.env.USER_TYPE === 'ant'` is strict equality.
///
/// Read at runtime, not baked in at build time. `isFullscreenEnvEnabled` consults
/// `process.env` on every call in legacy (`fullscreen.ts:128`), and this port
/// already reads `USER_TYPE` live everywhere else it matters —
/// `InteractiveState::next_permission_mode`, `api.rs:1707`, `api.rs:3256`.
/// Legacy's shipped
/// bundle additionally injects the var as a build define (see the DCE note at
/// `envUtils.ts:137`); the Rust binary has no such flavor, so the practical
/// consequence is that NOTHING sets it automatically here and the default for
/// anyone running it is the external one — no mouse capture. `USER_TYPE=ant`
/// reproduces legacy's ant default; `CLAUDE_CODE_NO_FLICKER=1` opts in without
/// touching identity, which is the branch that matters for external users.
pub(super) fn fullscreen_env_enabled_with(
    no_flicker: Option<&str>,
    user_type: Option<&str>,
    tmux_control_mode: bool,
) -> bool {
    if env_defined_falsy(no_flicker) {
        return false;
    }
    if env_truthy(no_flicker) {
        return true;
    }
    if tmux_control_mode {
        return false;
    }
    user_type == Some("ant")
}

/// `isFullscreenActive()` (`src/utils/fullscreen.ts:162-164`):
/// `getIsInteractive() && isFullscreenEnvEnabled()`. Argument-shaped so the
/// interactive bit is the caller's (`interactive_terminal_available()` at the
/// loop, `false` for `--print`/SDK/teammates) rather than process state.
fn is_fullscreen_active_with(
    interactive: bool,
    no_flicker: Option<&str>,
    user_type: Option<&str>,
    tmux_control_mode: bool,
) -> bool {
    interactive && fullscreen_env_enabled_with(no_flicker, user_type, tmux_control_mode)
}

/// Live read of [`is_fullscreen_active_with`], mirroring legacy's per-call
/// `process.env` reads.
///
/// NOTE: this legacy gate no longer decides alt-screen ownership — the
/// session viewport enters unconditionally at loop start (opt out with
/// `CODENESS_SESSION_VIEWPORT=0`). The gate now drives only the inline
/// fallback renderer's mouse-capture decision and the tmux hint; see the
/// `mouse_capture` computation in `run_tui`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_fullscreen_active(interactive: bool) -> bool {
    let no_flicker = std::env::var("CLAUDE_CODE_NO_FLICKER").ok();
    let user_type = std::env::var("USER_TYPE").ok();
    let tmux = std::env::var("TMUX").ok();
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let term = std::env::var("TERM").ok();
    is_fullscreen_active_with(
        interactive,
        no_flicker.as_deref(),
        user_type.as_deref(),
        tmux_control_mode_from_env(tmux.as_deref(), term_program.as_deref(), term.as_deref()),
    )
}

/// `isMouseClicksDisabled()` (`src/utils/fullscreen.ts:152-154`): the explicit
/// truthy opt-out that leaves wheel scrolling alone but ignores clicks/drags.
fn is_mouse_clicks_disabled_with(disable_clicks: Option<&str>) -> bool {
    env_truthy(disable_clicks)
}

/// Live read of [`is_mouse_clicks_disabled_with`]; legacy re-reads
/// `process.env.CLAUDE_CODE_DISABLE_MOUSE_CLICKS` on every call.
pub fn is_mouse_clicks_disabled() -> bool {
    let disable_clicks = std::env::var("CLAUDE_CODE_DISABLE_MOUSE_CLICKS").ok();
    is_mouse_clicks_disabled_with(disable_clicks.as_deref())
}

/// The one-time tmux hint text (`fullscreen.ts:196-198`).
const TMUX_MOUSE_HINT: &str = "tmux detected \u{b7} scroll with PgUp/PgDn \u{b7} or add \
     'set -g mouse on' to ~/.tmux.conf for wheel scroll";

/// Module-level once-per-session flag, legacy's `checkedTmuxMouseHint`.
static TMUX_MOUSE_HINT_CHECKED: AtomicBool = AtomicBool::new(false);

/// `maybeGetTmuxMouseHint()` (`src/utils/fullscreen.ts:171-200`), argument-shaped.
///
/// Gate order is legacy's: `TMUX` first (a probe without it would ask some other
/// tmux server), then fullscreen-active and not `-CC`, then the once flag, and
/// only then the `tmux show -Av mouse` read. `show_mouse` returns `Some(true)`
/// for `mouse on`, `Some(false)` for an off/empty value, and `None` when the
/// probe failed or tmux is unavailable; only `Some(false)` yields the hint.
fn maybe_tmux_mouse_hint_with(
    tmux: Option<&str>,
    fullscreen_active: bool,
    tmux_control_mode: bool,
    checked: &AtomicBool,
    show_mouse: impl FnOnce() -> Option<bool>,
) -> Option<&'static str> {
    if tmux.unwrap_or("").is_empty() {
        return None;
    }
    if !fullscreen_active || tmux_control_mode {
        return None;
    }
    if checked.swap(true, Ordering::Relaxed) {
        return None;
    }
    match show_mouse() {
        Some(false) => Some(TMUX_MOUSE_HINT),
        _ => None,
    }
}

/// `tmux show -Av mouse` (`fullscreen.ts:189-193`): `-A` folds in inherited
/// global values, which is the effective session value legacy wants.
fn tmux_mouse_option_is_on() -> Option<bool> {
    let output = std::process::Command::new("tmux")
        .args(["show", "-Av", "mouse"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(stdout.trim() == "on")
}

/// Live read of [`maybe_tmux_mouse_hint_with`]. Fire-and-forget from TUI
/// startup; returns the hint at most once per process.
pub fn maybe_get_tmux_mouse_hint() -> Option<&'static str> {
    let tmux = std::env::var("TMUX").ok();
    let no_flicker = std::env::var("CLAUDE_CODE_NO_FLICKER").ok();
    let user_type = std::env::var("USER_TYPE").ok();
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let term = std::env::var("TERM").ok();
    let tmux_control_mode =
        tmux_control_mode_from_env(tmux.as_deref(), term_program.as_deref(), term.as_deref());
    let fullscreen_active = is_fullscreen_active_with(
        super::interactive_terminal_available(),
        no_flicker.as_deref(),
        user_type.as_deref(),
        tmux_control_mode,
    );
    maybe_tmux_mouse_hint_with(
        tmux.as_deref(),
        fullscreen_active,
        tmux_control_mode,
        &TMUX_MOUSE_HINT_CHECKED,
        tmux_mouse_option_is_on,
    )
}

/// Whether the interactive loop should take the mouse. Port of the two predicates
/// legacy composes at its alt-screen call sites: `<AlternateScreen
/// mouseTracking={isMouseTrackingEnabled()}>` (`src/screens/REPL.tsx:4538`,
/// `:5057`), which is only ever reached under `isFullscreenEnvEnabled()`
/// (`REPL.tsx:5055`), where `isFullscreenActive()` =
/// `getIsInteractive() && isFullscreenEnvEnabled()` (`fullscreen.ts:162-164`).
///
/// `interactive` is the caller's `interactive_terminal_available()` (`--print`,
/// SDK and in-process teammates never enter the TUI, so they never capture the
/// mouse); the env values are passed in by [`mouse_capture_enabled`] and read
/// live, exactly as legacy's `process.env` reads are live on every call.
fn mouse_capture_enabled_with(
    interactive: bool,
    no_flicker: Option<&str>,
    user_type: Option<&str>,
    disable_mouse: Option<&str>,
    tmux_control_mode: bool,
) -> bool {
    if !is_fullscreen_active_with(interactive, no_flicker, user_type, tmux_control_mode) {
        return false;
    }
    // `isMouseTrackingEnabled` (`fullscreen.ts:140-142`). This is the
    // selection-preserving escape hatch: alt-screen and keyboard scrolling stay,
    // only the mouse goes back to the terminal.
    !env_truthy(disable_mouse)
}

/// Live read of the gate, mirroring legacy's per-call `process.env` reads. Kept
/// separate from [`mouse_capture_enabled_with`] so the decision is testable
/// offline instead of by mutating process env.
pub fn mouse_capture_enabled(interactive: bool) -> bool {
    // Bound as owned values, then handed out as `Option<&str>`: the predicate
    // takes borrowed input so the offline tests can pass literals, and a
    // `.ok()` temporary inside the call expression does not live long enough.
    // An unset var is `None` and an empty one is `Some("")`, which is the
    // distinction legacy's `process.env` makes and the asymmetry tests pin.
    let no_flicker = std::env::var("CLAUDE_CODE_NO_FLICKER").ok();
    let user_type = std::env::var("USER_TYPE").ok();
    let disable_mouse = std::env::var("CLAUDE_CODE_DISABLE_MOUSE").ok();
    let tmux = std::env::var("TMUX").ok();
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let term = std::env::var("TERM").ok();
    mouse_capture_enabled_with(
        interactive,
        no_flicker.as_deref(),
        user_type.as_deref(),
        disable_mouse.as_deref(),
        tmux_control_mode_from_env(tmux.as_deref(), term_program.as_deref(), term.as_deref()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_truthy_and_falsy_asymmetry() {
        for truthy in ["1", "true", "TRUE", "yes", "Yes", "on", " ON \t"] {
            assert!(env_truthy(Some(truthy)), "{truthy:?} must be truthy");
            assert!(
                !env_defined_falsy(Some(truthy)),
                "{truthy:?} must not be defined-falsy"
            );
        }
        for falsy in ["0", "false", "FALSE", "no", "No", "off", " off "] {
            assert!(!env_truthy(Some(falsy)), "{falsy:?} must not be truthy");
            assert!(
                env_defined_falsy(Some(falsy)),
                "{falsy:?} must be defined-falsy"
            );
        }
        for neutral in [None, Some(""), Some("   "), Some("2"), Some("maybe")] {
            assert!(!env_truthy(neutral), "{neutral:?} must not be truthy");
            assert!(
                !env_defined_falsy(neutral),
                "{neutral:?} must not be defined-falsy"
            );
        }
    }

    #[test]
    fn tmux_control_mode_heuristic() {
        assert!(!tmux_control_mode_from_env(
            None,
            Some("iTerm.app"),
            Some("xterm-256color")
        ));
        assert!(!tmux_control_mode_from_env(
            Some(""),
            Some("iTerm.app"),
            Some("xterm-256color")
        ));
        assert!(!tmux_control_mode_from_env(
            Some("/tmp/tmux-1000/default,1,0"),
            Some("WezTerm"),
            Some("xterm-256color")
        ));
        assert!(!tmux_control_mode_from_env(
            Some("/tmp/tmux-1000/default,1,0"),
            Some("iterm.app"),
            Some("xterm-256color")
        ));
        assert!(tmux_control_mode_from_env(
            Some("/tmp/tmux-1000/default,1,0"),
            Some("iTerm.app"),
            Some("xterm-256color")
        ));
        assert!(tmux_control_mode_from_env(
            Some("/tmp/tmux-1000/default,1,0"),
            Some("iTerm.app"),
            None
        ));
        for nested in ["screen", "screen-256color", "tmux", "tmux-256color"] {
            assert!(
                !tmux_control_mode_from_env(
                    Some("/tmp/tmux-1000/default,1,0"),
                    Some("iTerm.app"),
                    Some(nested)
                ),
                "TERM={nested:?} is not tmux -CC"
            );
        }
    }

    #[test]
    fn fullscreen_env_precedence_and_strict_ant_match() {
        assert!(!fullscreen_env_enabled_with(Some("0"), Some("ant"), false));
        assert!(!fullscreen_env_enabled_with(
            Some("false"),
            Some("ant"),
            false
        ));
        assert!(fullscreen_env_enabled_with(Some("1"), None, true));
        assert!(fullscreen_env_enabled_with(Some("true"), None, true));
        assert!(!fullscreen_env_enabled_with(None, Some("ant"), true));
        assert!(!fullscreen_env_enabled_with(Some(""), Some("ant"), true));
        assert!(fullscreen_env_enabled_with(None, Some("ant"), false));
        assert!(fullscreen_env_enabled_with(Some(""), Some("ant"), false));
        assert!(fullscreen_env_enabled_with(
            Some("unknown"),
            Some("ant"),
            false
        ));
        for non_ant in [None, Some(""), Some("Ant"), Some("ant "), Some("external")] {
            assert!(
                !fullscreen_env_enabled_with(None, non_ant, false),
                "USER_TYPE={non_ant:?} must not match strict 'ant'"
            );
        }
    }

    #[test]
    fn fullscreen_active_requires_interactive() {
        assert!(!is_fullscreen_active_with(
            false,
            Some("1"),
            Some("ant"),
            false
        ));
        assert!(is_fullscreen_active_with(true, Some("1"), None, false));
        assert!(!is_fullscreen_active_with(true, None, None, false));
    }

    #[test]
    fn mouse_clicks_disabled_truthiness() {
        assert!(is_mouse_clicks_disabled_with(Some("1")));
        assert!(is_mouse_clicks_disabled_with(Some("true")));
        assert!(!is_mouse_clicks_disabled_with(None));
        assert!(!is_mouse_clicks_disabled_with(Some("")));
        assert!(!is_mouse_clicks_disabled_with(Some("0")));
        assert!(!is_mouse_clicks_disabled_with(Some("2")));
    }

    #[test]
    fn tmux_mouse_hint_gate_order_and_once_latch() {
        let checked = AtomicBool::new(false);
        assert_eq!(
            maybe_tmux_mouse_hint_with(None, true, false, &checked, || {
                panic!("must not probe without TMUX")
            }),
            None
        );
        assert_eq!(
            maybe_tmux_mouse_hint_with(Some(""), true, false, &checked, || {
                panic!("must not probe with empty TMUX")
            }),
            None
        );
        assert_eq!(
            maybe_tmux_mouse_hint_with(Some("/tmp/tmux"), false, false, &checked, || {
                panic!("must not probe when fullscreen inactive")
            }),
            None
        );
        assert_eq!(
            maybe_tmux_mouse_hint_with(Some("/tmp/tmux"), true, true, &checked, || {
                panic!("must not probe in tmux -CC")
            }),
            None
        );
        assert!(
            !checked.load(Ordering::Relaxed),
            "early gate exits must not flip the once-latch"
        );

        assert_eq!(
            maybe_tmux_mouse_hint_with(Some("/tmp/tmux"), true, false, &checked, || Some(false)),
            Some(TMUX_MOUSE_HINT)
        );
        assert!(checked.load(Ordering::Relaxed));
        assert_eq!(
            maybe_tmux_mouse_hint_with(Some("/tmp/tmux"), true, false, &checked, || {
                panic!("must not probe after once-latch is set")
            }),
            None
        );

        let checked_on = AtomicBool::new(false);
        assert_eq!(
            maybe_tmux_mouse_hint_with(Some("/tmp/tmux"), true, false, &checked_on, || Some(true)),
            None
        );
        assert!(checked_on.load(Ordering::Relaxed));

        let checked_err = AtomicBool::new(false);
        assert_eq!(
            maybe_tmux_mouse_hint_with(Some("/tmp/tmux"), true, false, &checked_err, || None),
            None
        );
        assert!(checked_err.load(Ordering::Relaxed));
    }

    #[test]
    fn mouse_capture_gate_and_disable_escape_hatch() {
        assert!(!mouse_capture_enabled_with(
            false,
            Some("1"),
            Some("ant"),
            None,
            false
        ));
        assert!(!mouse_capture_enabled_with(true, None, None, None, false));
        assert!(!mouse_capture_enabled_with(
            true,
            Some("0"),
            Some("ant"),
            None,
            false
        ));
        assert!(!mouse_capture_enabled_with(
            true,
            None,
            Some("ant"),
            None,
            true
        ));

        assert!(mouse_capture_enabled_with(
            true,
            Some("1"),
            None,
            None,
            false
        ));
        assert!(mouse_capture_enabled_with(
            true,
            Some("1"),
            None,
            Some(""),
            false
        ));
        assert!(mouse_capture_enabled_with(
            true,
            Some("1"),
            None,
            Some("0"),
            false
        ));
        assert!(mouse_capture_enabled_with(
            true,
            Some("1"),
            None,
            Some("maybe"),
            false
        ));
        assert!(mouse_capture_enabled_with(
            true,
            None,
            Some("ant"),
            None,
            false
        ));

        for opt_out in ["1", "true", "yes", "on"] {
            assert!(
                !mouse_capture_enabled_with(true, Some("1"), Some("ant"), Some(opt_out), false),
                "CLAUDE_CODE_DISABLE_MOUSE={opt_out:?} must opt out"
            );
        }
    }
}
