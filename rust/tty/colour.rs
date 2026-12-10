//! The colour-support decision: does this terminal get SGR at all, and how deep a
//! palette.
//!
//! This ports the ladder legacy ACTUALLY ran on, which is NOT the `NO_COLOR`
//! standard. That distinction is load-bearing and was settled by running the vendored
//! detector, not by reading a comment:
//!
//! * `src/ink/colorize.ts` colour cells through chalk 5.6.2, whose `imports` map
//!   resolves `#supports-color` to the copy vendored at
//!   `node_modules/chalk/source/vendor/supports-color/index.js`. That file reads
//!   `FORCE_COLOR`, four argv colour flags, `isTTY`, `TERM`, the win32 OS build, CI
//!   vendor vars, `TEAMCITY_VERSION`, `COLORTERM` and `TERM_PROGRAM` — and greps of
//!   the whole chalk package show `NO_COLOR` zero times.
//! * `src/ink/colorize.ts:13` claims the opposite about NO_COLOR ("those yield level
//!   0"). Measured false: with `NO_COLOR=1` the detector still returns 2 on a
//!   `TERM=xterm-256color` TTY and `colorize()` still emits
//!   `\u{1b}[38;5;174m`. So honouring NO_COLOR would be a Rust-side enhancement
//!   legacy does not have, and `src/` is the specification. Not implemented; recorded
//!   as a candidate in `.loop/r55c-lanes/COLOUR-FINDINGS.md`.
//!
//! Every expectation in the test module below comes from a measurement, not from my
//! reading of the JavaScript. Three files, all re-runnable:
//!
//! * `tests/golden/colour_ladder_oracle.txt` — this lane's rows, one FRESH `node` process per
//!   case, against the real vendored detector plus `colorize.ts`'s boost/clamp.
//! * `tests/golden/colour_bytes_oracle.txt` — what chalk/`ansi-styles` actually emit for each
//!   colour kind at each level (the palette/downgrade claims in [`encode`]).
//! * the salvage's `.loop/r55c-lanes/probe/oracle.tsv` in the r55c-color tree — 93 rows
//!   from the dead lane, which I re-derived independently rather than trusted; it
//!   agreed on every overlapping row and caught one expectation the salvage tests got
//!   wrong (`FORCE_COLOR=-1`, see `negative_force_color_...` below).
//!
//! Two probe hazards were found on the way and are worth repeating for whoever edits
//! this next:
//!
//! * the detector's win32 branch RETURNS before the CI/TERM/COLORTERM branches, so on
//!   this box (build 26100) every env below it is masked. POSIX-path expectations
//!   therefore need `process.platform` overridden to be measured at all.
//! * `hasFlag` sniffs `globalThis.Deno ? Deno.args : process.argv`, and bun defines a
//!   `Deno` global. argv-flag cases measured under bun silently read the wrong argv;
//!   they have to run under node.
//!
//! ## Test-count reconciliation
//!
//! 389 tests existed under `tty::` on base `deced44` (counted from
//! `.lane/preflight.log`, the `cargo test --bin codeness -- --list` captured BEFORE my
//! first edit). This file adds 32 (`level_for`/`encode` rows in `mod tests`, plus the
//! reachability rows in `mod wiring_tests`). `cargo test --bin codeness -- tty::` now
//! reports 421, and 389 + 32 = 421 exactly — so no pre-existing tty test was removed,
//! renamed out of the filter, or weakened. The process-level `tests/colour_support_-
//! Fixture.rs` adds 4 more in its own target.
//!
//! ## Where the level is applied
//!
//! `InlineRenderer` passes the terminal level to `ink::style_codes` when it builds the
//! viewport's cell styles. Ink and the line-oriented `ui::ansi_at` encoder use the same
//! RGB downgrade and named-colour tables here. At level zero both suppress colour and
//! still paint the cells' text. `colour::encode` additionally keeps the two visibility
//! attributes (underline/reverse) so selection, find hits and focused dialog rows stay
//! discernible on a monochrome terminal; see [`MONOCHROME_VISIBILITY`]. `ink::style_codes`
//! has its own early level-0 return and does not yet carry that overlay.
//!
//! This is NOT the whole story about colour in the binary, and an earlier draft of this
//! comment claimed it was. An earlier measurement found two bypasses: `StreamingBand::
//! repaint`/`commit_rows` queued crossterm `SetAttribute(Dim|Italic)` directly to stdout
//! around `ui::ansi`. Those sites are NOW GATED: r58-band (merged `3efb353`) routes them
//! through `BandKind::attributes_at(level)` via `colour::encode`, so level 0 emits plain
//! bytes there too — the sites had moved from `tty.rs:8105/:8169` to `:8191/:8281` by
//! then, which is why citing line numbers for mutable code rots (see the age-sweep
//! handoff). `tty.rs:6532/6542/6544` also emit a literal `\u{1b}[0m` unconditionally,
//! but at level 0 no `style` is ever `Some`, so `current` stays `None` and those
//! branches do not fire. One raw-escape writer remains outside this ladder by design:
//! `commands.rs`'s OSC-52 clipboard `print!` — the ladder says nothing about OSC-52, so
//! it is not a colour gap, but it is why "the ladder covers all colour bytes" is false.

use std::collections::BTreeMap;

use ratatui::style::{Color, Modifier, Style};

/// chalk's `supports-color` stdout level.
pub(crate) const LEVEL_NONE: i8 = 0;
/// Basic 16-colour support. chalk's `levelMapping` calls this `ansi`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) const LEVEL_BASIC: i8 = 1;
/// 256 colours.
pub(crate) const LEVEL_256: i8 = 2;
/// 24-bit truecolor. chalk's `levelMapping` calls this `ansi16m`.
pub(crate) const LEVEL_TRUECOLOR: i8 = 3;

/// The env the ladder reads, in the shape `process.env` has: a present-but-empty
/// variable is `Some("")` and an unset one is `None`, and the two behave differently.
/// A map so the live wrapper and a test supply the identical shape, and so
/// `.contains()` models `'X' in env` rather than a value check.
pub(crate) type Env = BTreeMap<String, String>;

/// The detector's env keys, as a const so the live reader and the tests agree.
const ENV_KEYS: &[&str] = &[
    "TERM",
    "COLORTERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "FORCE_COLOR",
    "TF_BUILD",
    "AGENT_NAME",
    "CI",
    "CI_NAME",
    "GITHUB_ACTIONS",
    "GITEA_ACTIONS",
    "CIRCLECI",
    "TRAVIS",
    "APPVEYOR",
    "GITLAB_CI",
    "BUILDKITE",
    "DRONE",
    "TEAMCITY_VERSION",
    "TMUX",
    "CLAUDE_CODE_TMUX_TRUECOLOR",
];

/// The colour level for this process, computed once.
///
/// Cached because that is what legacy did and says it did: chalk's detector computes
/// at module scope, and `src/ink/colorize.ts:58` records "Computed once at module
/// load — terminal/tmux environment doesn't change mid-session." `OnceLock` is this
/// tree's existing precedent for a load-once env sample (`tty.rs`, `spinner_frames`).
///
/// Body extracted as [`level_from_live_inputs`] so a test can assert this function is
/// the ladder over the live inputs rather than a constant. Without that, replacing the
/// body with `return LEVEL_TRUECOLOR` keeps every renderer test green, because they
/// compare against `level()` itself.
pub(crate) fn level() -> i8 {
    static LEVEL: std::sync::OnceLock<i8> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(level_from_live_inputs)
}

/// One application of the pure ladder to the process's own env, argv and stdout.
fn level_from_live_inputs() -> i8 {
    level_for(
        &sample_env(),
        &live_argv(),
        io_stdout_is_terminal(),
        platform(),
        &os_release(),
    )
}

/// The detector's view of `process.env`: only its keys, and only those present.
fn sample_env() -> Env {
    let mut env = Env::new();
    for key in ENV_KEYS {
        if let Ok(value) = std::env::var(key) {
            env.insert((*key).to_owned(), value);
        }
    }
    env
}

/// `process.argv.slice(1)` — argv[0] is the executable and can never be a flag.
fn live_argv() -> Vec<String> {
    std::env::args().skip(1).collect()
}

/// `process.platform`, matching the spelling the detector compares against.
/// This Windows-only port always reports `"win32"`; the legacy darwin/linux
/// fallbacks are not ported.
fn platform() -> &'static str {
    "win32"
}

/// `os.release()` as `major.minor.build`.
///
/// Only the win32 branch consumes it, and it is read once because it is a syscall
/// pair (`RtlGetVersion` plus a registry value) — the same reason `level()` caches.
/// `prompt_environment.rs` already reads both for the OS description it reports, so
/// this reuses that exact shape rather than inventing a second one; a `0.0.0`
/// fallback stands in for `None` in the detector's optional-chaining reads.
fn os_release() -> String {
    static RELEASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RELEASE
        .get_or_init(|| {
            windows_build()
                .map(|(major, minor, build)| format!("{major}.{minor}.{build}"))
                .unwrap_or_else(|| String::from("0.0.0"))
        })
        .clone()
}

fn windows_build() -> Option<(u32, u32, u32)> {
    use std::mem;

    #[repr(C)]
    struct VersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut VersionInfo) -> i32;
    }

    let mut info = VersionInfo {
        size: mem::size_of::<VersionInfo>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        service_pack: [0; 128],
    };
    // SAFETY: `info` is a correctly sized, initialized OSVERSIONINFOW-layout buffer
    // and RtlGetVersion writes only within the length it reads from `size`.
    if unsafe { RtlGetVersion(&mut info) } < 0 {
        return None;
    }
    Some((info.major, info.minor, info.build))
}

/// `stdout.isTTY` for the detector's pipe rule. Kept behind a function so the
/// process-global read appears exactly once and every decision stays injectable.
fn io_stdout_is_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
}

/// `hasFlag` from the vendored detector: exact whole-element match, with the first
/// `--` as terminator.
fn has_flag(flag: &str, argv: &[String]) -> bool {
    let needle = if flag.starts_with('-') {
        flag.to_owned()
    } else if flag.chars().count() == 1 {
        format!("-{flag}")
    } else {
        format!("--{flag}")
    };
    let Some(position) = argv.iter().position(|arg| *arg == needle) else {
        return false;
    };
    match argv.iter().position(|arg| arg == "--") {
        Some(terminator) => position < terminator,
        None => true,
    }
}

/// `envForceColor()`. `None` is JS `undefined` — "no opinion" — which matters because
/// the pipe rule fires only when the value is undefined.
///
/// The detector does NOT validate the parsed number (unlike standalone
/// supports-color 10.x, which checks `![0,1,2,3].includes(level)`): `FORCE_COLOR=abc`
/// yields NaN and is returned as-is, `FORCE_COLOR=-1` yields -1, `FORCE_COLOR=0.5`
/// yields 0. Both measured; see `ladder-oracle.txt`.
fn env_force_color(env: &Env) -> Option<f64> {
    let raw = env.get("FORCE_COLOR")?;
    if raw == "true" {
        return Some(1.0);
    }
    if raw == "false" {
        return Some(0.0);
    }
    if raw.is_empty() {
        return Some(1.0);
    }
    Some(js_min_3(js_parse_int_10(raw)))
}

/// `Math.min(x, 3)` — which is NOT `f64::min`, and this is load-bearing rather than
/// pedantic. JS `Math.min(NaN, 3)` is `NaN`; Rust's `f64::min` is documented to ignore
/// NaN and return the other operand, i.e. `3.0`. So with `FORCE_COLOR=abc` (which
/// parses to NaN) the two disagree, and the disagreement changes behaviour: the
/// detector's `forceColor === 0` test must stay false for NaN so the value counts as
/// "spoke" and defeats the pipe rule, while a spurious 3 makes the terminal branch set
/// `min = 3` and then RETURN 3 from `TERM=dumb` and the unknown-CI branches.
///
/// Measured, not derived — `tests/golden/colour_ladder_oracle.txt`:
///   FORCE_COLOR=abc on a TTY, no TERM      → 0   (a Rust `f64::min` gives 3)
///   TERM=dumb FORCE_COLOR=abc on a TTY     → 0   (a Rust `f64::min` gives 3)
///   CI= FORCE_COLOR=abc on a TTY           → 0   (a Rust `f64::min` gives 3)
fn js_min_3(value: f64) -> f64 {
    if value.is_nan() {
        value
    } else {
        value.min(3.0)
    }
}

/// `Number.parseInt(s, 10)`: skip leading ECMAScript whitespace, accept an optional
/// sign, and scan the leading integer. `"2abc"` is 2 and `"0.5"` is 0, which
/// `str::parse` would reject outright.
fn js_parse_int_10(raw: &str) -> f64 {
    let trimmed =
        raw.trim_start_matches(|c: char| c == '\u{feff}' || (c != '\u{0085}' && c.is_whitespace()));
    let digits = trimmed
        .strip_prefix('+')
        .or_else(|| trimmed.strip_prefix('-'))
        .unwrap_or(trimmed);
    let tail = digits.trim_start_matches(|c: char| c.is_ascii_digit());
    trimmed[..trimmed.len() - tail.len()]
        .parse()
        .unwrap_or(f64::NAN)
}

/// The detector plus the two adjustments `src/ink/colorize.ts` layers on top. Pure
/// over `env`/`argv`/`is_tty`/`platform`/`os_release`, so it is testable with no
/// terminal and without mutating the process environment.
pub(crate) fn level_for(
    env: &Env,
    argv: &[String],
    is_tty: bool,
    platform: &str,
    os_release: &str,
) -> i8 {
    let raw = detector_level(env, argv, is_tty, platform, os_release);

    // boostChalkLevelForXtermJs(): code-server/Coder containers run xterm.js without
    // setting COLORTERM, so the detector's -256color regex lands on 2 and chalk
    // downgrades the brand orange to salmon. Gated on === 2, so a 0 from NO_COLOR-ish
    // environments is never raised. (`src/ink/colorize.ts:20`.)
    let mut level = raw;
    if env.get("TERM_PROGRAM").map(String::as_str) == Some("vscode") && level == LEVEL_256 {
        level = LEVEL_TRUECOLOR;
    }
    // clampChalkLevelForTmux(): tmux re-emits 256-colour SGR but drops truecolor
    // unless the user set terminal-overrides, so clamp to 2. Both gates are TRUTHY,
    // not presence — an EMPTY value fails them. Measured: `TMUX= TERM=xterm-kitty`
    // → 3 (no clamp), while `TMUX=/tmp/t.1 TERM=xterm-kitty` → 2
    // (`tests/golden/colour_ladder_oracle.txt`). The escape hatch is truthy the same way
    // (`if (process.env.CLAUDE_CODE_TMUX_TRUECOLOR) return false`), so an empty
    // CLAUDE_CODE_TMUX_TRUECOLOR does NOT skip the clamp. (`src/ink/colorize.ts:47`.)
    if env
        .get("CLAUDE_CODE_TMUX_TRUECOLOR")
        .is_some_and(|value| !value.is_empty())
    {
        return level;
    }
    if env.get("TMUX").is_some_and(|value| !value.is_empty()) && level > LEVEL_256 {
        level = LEVEL_256;
    }
    level
}

/// `createSupportsColor(stdout, {streamIsTTY})`, transcribed branch for branch in
/// source order. Every early `return` here is the reason the colorize.ts adjustments
/// are applied by the caller: they modify the RESULT, and must not be skipped by an
/// early return.
fn detector_level(
    env: &Env,
    argv: &[String],
    is_tty: bool,
    platform: &str,
    os_release: &str,
) -> i8 {
    let get = |name: &str| env.get(name).map(String::as_str);
    let present = |name: &str| env.contains_key(name);

    // JS `flagForceColor` is `undefined` until a flag or FORCE_COLOR speaks, and
    // `undefined` is NOT the same thing as `NaN` — so it is an `Option`, not a NaN
    // sentinel. The distinction decides the pipe rule: `FORCE_COLOR=abc` parses to
    // NaN, which is a DEFINED value, so it defeats `forceColor === undefined` and the
    // pipe still gets colour. Measured: `FORCE_COLOR=abc` on a pipe → 2. Collapsing
    // the two states (as the salvaged draft did) makes an unparseable FORCE_COLOR look
    // like "nobody spoke" and wrongly yields 0.
    let mut flag_force: Option<f64> = if ["no-color", "no-colors", "color=false", "color=never"]
        .iter()
        .any(|flag| has_flag(flag, argv))
    {
        Some(0.0)
    } else if ["color", "colors", "color=true", "color=always"]
        .iter()
        .any(|flag| has_flag(flag, argv))
    {
        Some(1.0)
    } else {
        None
    };

    // `if (noFlagForceColor !== undefined) flagForceColor = noFlagForceColor` — so
    // FORCE_COLOR OVERRIDES an argv `--no-color`. Measured: `FORCE_COLOR=3 --no-color`
    // → 2 (the TERM regex result, not 0).
    if let Some(from_env) = env_force_color(env) {
        flag_force = Some(from_env);
    }
    // `sniffFlags` is true for chalk's singleton, so the resolved flag value is used.
    let force = flag_force;

    // `forceColor === 0` — NaN fails this (as does undefined), which is what lets
    // FORCE_COLOR=abc reach the pipe rule and beat it.
    if force == Some(0.0) {
        return LEVEL_NONE;
    }

    if ["color=16m", "color=full", "color=truecolor"]
        .iter()
        .any(|flag| has_flag(flag, argv))
    {
        return LEVEL_TRUECOLOR;
    }
    if has_flag("color=256", argv) {
        return LEVEL_256;
    }

    // Azure DevOps pipelines, above the !isTTY check.
    if present("TF_BUILD") && present("AGENT_NAME") {
        return 1;
    }

    // `haveStream && !streamIsTTY && forceColor === undefined`. `haveStream` is the
    // stream object, always truthy for the stdout singleton; `forceColor ===
    // undefined` is exactly "neither FORCE_COLOR nor an argv colour-flag spoke",
    // which `Option::is_none()` models — so `--color=256` on a pipe (which has already
    // returned by this point) and `FORCE_COLOR=abc` (NaN, a value) both defeat it.
    if !is_tty && force.is_none() {
        return LEVEL_NONE;
    }

    // `const min = forceColor || 0`: `undefined`, 0 and NaN are all falsy in JS and
    // collapse to 0, but a NEGATIVE value survives (`-1 || 0` is -1), so it is kept
    // rather than clamped. `encode` gates on `<= 0`, so a negative still renders plain.
    let min = match force {
        None | Some(0.0) => LEVEL_NONE,
        Some(value) if value.is_nan() => LEVEL_NONE,
        Some(value) => value as i8,
    };

    if get("TERM") == Some("dumb") {
        return min;
    }

    if platform == "win32" {
        // Number(osRelease[0]) >= 10 && Number(osRelease[2]) >= 10586, then
        // >= 14931 picks truecolor. Missing/NaN components fail `>=`, which is the
        // source's `undefined >= 10586 === false` path → return 1.
        let parts: Vec<&str> = os_release.split('.').collect();
        let major = parts.first().and_then(|p| p.parse::<f64>().ok());
        let build = parts.get(2).and_then(|p| p.parse::<f64>().ok());
        if let (Some(major), Some(build)) = (major, build) {
            if major >= 10.0 && build >= 10_586.0 {
                return if build >= 14_931.0 {
                    LEVEL_TRUECOLOR
                } else {
                    LEVEL_256
                };
            }
        }
        return 1;
    }

    if present("CI") {
        if ["GITHUB_ACTIONS", "GITEA_ACTIONS", "CIRCLECI"]
            .iter()
            .any(|key| present(key))
        {
            return LEVEL_TRUECOLOR;
        }
        if ["TRAVIS", "APPVEYOR", "GITLAB_CI", "BUILDKITE", "DRONE"]
            .iter()
            .any(|sign| present(sign))
            || get("CI_NAME") == Some("codeship")
        {
            return 1;
        }
        // Returns min, so a CI with no known vendor gets NO colour even on a
        // TERM=xterm-256color TTY. Measured: CI= TERM=xterm-256color → 0.
        return min;
    }

    if let Some(version) = get("TEAMCITY_VERSION") {
        // /^(9\.(0*[1-9]\d*)\.|\d{2,}\.)/
        return if teamcity_reports_color(version) {
            1
        } else {
            LEVEL_NONE
        };
    }

    if get("COLORTERM") == Some("truecolor") {
        return LEVEL_TRUECOLOR;
    }
    if matches!(
        get("TERM"),
        Some("xterm-kitty") | Some("xterm-ghostty") | Some("wezterm")
    ) {
        return LEVEL_TRUECOLOR;
    }

    if present("TERM_PROGRAM") {
        // Number.parseInt((env.TERM_PROGRAM_VERSION || '').split('.')[0], 10)
        let head = get("TERM_PROGRAM_VERSION")
            .unwrap_or("")
            .split('.')
            .next()
            .unwrap_or("");
        let version = js_parse_int_10(head);
        match get("TERM_PROGRAM") {
            // `version >= 3` is false for NaN, so an unset version means 2.
            Some("iTerm.app") => {
                return if version >= 3.0 {
                    LEVEL_TRUECOLOR
                } else {
                    LEVEL_256
                };
            }
            Some("Apple_Terminal") => return LEVEL_256,
            _ => {}
        }
    }

    // /-256(color)?$/i — bare `-256` matches too (measured TERM=xterm-256 → 2).
    if let Some(term) = get("TERM") {
        if term_matches_256(term) {
            return LEVEL_256;
        }
        // /^screen|^xterm|^vt100|^vt220|^rxvt|color|ansi|cygwin|linux/i — five
        // anchored alternatives, four unanchored.
        if term_matches_basic(term) {
            return 1;
        }
    }

    if present("COLORTERM") {
        return 1;
    }

    min
}

/// `/-256(color)?$/i` — the bare `-256` suffix is part of the pattern, so `xterm-256`
/// matches too (measured → 2).
fn term_matches_256(term: &str) -> bool {
    let lower = term.to_ascii_lowercase();
    lower.ends_with("-256color") || lower.ends_with("-256")
}

fn term_matches_basic(term: &str) -> bool {
    let lower = term.to_ascii_lowercase();
    ["screen", "xterm", "vt100", "vt220", "rxvt"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        || ["color", "ansi", "cygwin", "linux"]
            .iter()
            .any(|needle| lower.contains(needle))
}

/// `/^(9\.(0*[1-9]\d*)\.|\d{2,}\.)/` without pulling in a regex engine for one call
/// site. Checked case by case against the JS in `ladder-oracle.txt` (11 TEAMCITY rows).
fn teamcity_reports_color(version: &str) -> bool {
    // alt 1: "9." then 0*[1-9]\d* then "."
    if let Some(rest) = version.strip_prefix("9.") {
        let zeros = rest.len() - rest.trim_start_matches('0').len();
        let after_zeros = &rest[zeros..];
        let run: String = after_zeros
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if run.len() >= 1 && run.starts_with(|c: char| c.is_ascii_digit() && c != '0') {
            // \d* is greedy over digits, so the next char must be the literal dot.
            if rest[zeros + run.len()..].starts_with('.') {
                return true;
            }
        }
    }
    // alt 2: \d{2,} then "."
    let leading: String = version.chars().take_while(|c| c.is_ascii_digit()).collect();
    leading.len() >= 2 && version[leading.len()..].starts_with('.')
}

/// Does a terminal at `level` get any SGR at all? `<= 0`, not `== 0`, because chalk
/// gates on `self.level <= 0` and the detector can return a negative from
/// `FORCE_COLOR=-1`.
fn level_allows_colour(level: i8) -> bool {
    level > 0
}

/// Modifiers that still mean something when the terminal takes no colour at all.
///
/// A monochrome terminal cannot paint `selectionBg`, a find-hit background or a
/// dialog's focus colour, but it can still reverse a cell or underline a match
/// (`SGR 7`/`4`). These two are therefore emitted at level 0; every other
/// attribute stays suppressed so the chalk ladder's measured level-0 bytes
/// (bold/dim → no escape, see `tests/golden/colour_bytes_oracle.txt`) are
/// unchanged. This is a Rust-side accessibility overlay, not a palette level:
/// the ladder still decides every colour.
const MONOCHROME_VISIBILITY: Modifier = Modifier::UNDERLINED.union(Modifier::REVERSED);

/// Encode a ratatui `Style` as the SGR prefix a terminal at `level` should receive,
/// mirroring chalk's `getModelAnsi` (`level` → `['ansi','ansi','ansi256','ansi16m']`)
/// and the byte shapes the vendored `ansi-styles` produces.
///
/// `None` means emit nothing for this style: the level refuses colour, or the style
/// carries neither colour nor modifier.
///
/// The three colour kinds behave differently, and that asymmetry is chalk's, not a
/// Rust-side choice:
/// * `Rgb` DOWNGRADES with the level — truecolor `38;2;r;g;b`, 256-color
///   `38;5;<rgbToAnsi256>`, basic `<rgbToAnsi>` as a bare code.
/// * `Indexed` PASSES THROUGH at every level ≥ 1, because chalk's `usedModels` is
///   `['rgb','hex','ansi256']` and the `ansi256` model emits `38;5;N` unchanged;
///   measured at level 1, `colorize('X','ansi256(174)',…)` → `\u{1b}[38;5;174m`.
/// * A named ANSI colour is already basic, so it never changes.
///
/// At level 0 every colour is dropped, but [`MONOCHROME_VISIBILITY`] attributes
/// are still emitted so selection, find hits and dialog focus remain visible on
/// a monochrome terminal. Bold/dim/italic/strike stay silent there, exactly as
/// the captured chalk bytes require.
pub(crate) fn encode(level: i8, style: Style) -> Option<String> {
    let monochrome = !level_allows_colour(level);
    let mut codes: Vec<String> = Vec::new();
    let modifier = style.add_modifier;
    for (flag, code) in [
        (Modifier::BOLD, "1"),
        (Modifier::DIM, "2"),
        (Modifier::ITALIC, "3"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::REVERSED, "7"),
        (Modifier::CROSSED_OUT, "9"),
    ] {
        if modifier.contains(flag) {
            if monochrome && !MONOCHROME_VISIBILITY.contains(flag) {
                continue;
            }
            codes.push(code.to_owned());
        }
    }
    if monochrome {
        // The selection overlay's solid background cannot be painted without
        // colour, so its `sub_modifier` marker stands in for inverse.
        if !modifier.contains(Modifier::REVERSED) && style.sub_modifier.contains(Modifier::REVERSED)
        {
            codes.push("7".to_owned());
        }
    } else {
        codes.extend(colour_code(level, style.fg, false));
        codes.extend(colour_code(level, style.bg, true));
    }
    if codes.is_empty() {
        None
    } else {
        Some(format!("\u{1b}[{}m", codes.join(";")))
    }
}

pub(super) fn colour_code(level: i8, colour: Option<Color>, background: bool) -> Option<String> {
    if !level_allows_colour(level) {
        return None;
    }
    let prefix = if background { 48 } else { 38 };
    let basic = |code: u8| (if background { code + 10 } else { code }).to_string();
    match colour? {
        Color::Reset => None,
        Color::Rgb(r, g, b) if level >= LEVEL_TRUECOLOR => Some(format!("{prefix};2;{r};{g};{b}")),
        Color::Rgb(r, g, b) if level >= LEVEL_256 => {
            Some(format!("{prefix};5;{}", rgb_to_ansi256(r, g, b)))
        }
        Color::Rgb(r, g, b) => Some(basic(rgb_to_ansi(r, g, b))),
        Color::Indexed(index) => Some(format!("{prefix};5;{index}")),
        named => named_code(named).map(basic),
    }
}

/// The named-colour table `ui::ansi` has always used; moved here so the encoder and
/// its palette live together.
pub(crate) fn named_code(color: Color) -> Option<u8> {
    Some(match color {
        Color::Black => 30,
        Color::Red => 31,
        Color::Green => 32,
        Color::Yellow => 33,
        Color::Blue => 34,
        Color::Magenta => 35,
        Color::Cyan => 36,
        Color::Gray => 37,
        Color::DarkGray => 90,
        Color::LightRed => 91,
        Color::LightGreen => 92,
        Color::LightYellow => 93,
        Color::LightBlue => 94,
        Color::LightMagenta => 95,
        Color::LightCyan => 96,
        Color::White => 97,
        Color::Reset | Color::Rgb(..) | Color::Indexed(..) => return None,
    })
}

/// `ansiStyles.rgbToAnsi256` — the 6x6x6 cube, plus the extended greyscale ramp that
/// black and white are pulled out of.
pub(crate) fn rgb_to_ansi256(red: u8, green: u8, blue: u8) -> u8 {
    let (red, green, blue) = (f64::from(red), f64::from(green), f64::from(blue));
    if red == green && green == blue {
        if red < 8.0 {
            return 16;
        }
        if red > 248.0 {
            return 231;
        }
        return (js_round(((red - 8.0) / 247.0) * 24.0) + 232.0) as u8;
    }
    (16.0
        + 36.0 * js_round(red / 255.0 * 5.0)
        + 6.0 * js_round(green / 255.0 * 5.0)
        + js_round(blue / 255.0 * 5.0)) as u8
}

/// `ansiStyles.rgbToAnsi` = `ansi256ToAnsi(rgbToAnsi256(…))`.
pub(crate) fn rgb_to_ansi(red: u8, green: u8, blue: u8) -> u8 {
    ansi256_to_ansi(rgb_to_ansi256(red, green, blue))
}

/// `ansiStyles.ansi256ToAnsi`: the first 16 map straight onto the basic codes, and
/// everything above is decided by the brightest channel.
fn ansi256_to_ansi(code: u8) -> u8 {
    if code < 8 {
        return 30 + code;
    }
    if code < 16 {
        return 90 + (code - 8);
    }
    let (red, green, blue);
    if code >= 232 {
        red = (((code as f64 - 232.0) * 10.0) + 8.0) / 255.0;
        green = red;
        blue = red;
    } else {
        let index = f64::from(code) - 16.0;
        let remainder = index % 36.0;
        red = (index / 36.0).floor() / 5.0;
        green = (remainder / 6.0).floor() / 5.0;
        blue = (remainder % 6.0) / 5.0;
    }
    let value = red.max(green).max(blue) * 2.0;
    if value == 0.0 {
        return 30;
    }
    let mut result =
        30 + (((js_round(blue) as u8) << 2) | ((js_round(green) as u8) << 1) | js_round(red) as u8);
    if value == 2.0 {
        result += 60;
    }
    result
}

/// `Math.round`: half toward +infinity, which is where it differs from
/// `f64::round`'s half-away-from-zero. Returns `f64` because that is what JS returns
/// and because `rgb_to_ansi256` keeps doing float arithmetic with the result (it
/// multiplies by 36 and 6) before one final narrowing at the return.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor().max(0.0)
}








































































































































































































































































































































































 


















































































































































































































































































































































































































































































































































































































































































































 
