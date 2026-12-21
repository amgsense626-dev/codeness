//! OSC 8 terminal hyperlink support detection and version parsing.
//!
//! Port of `src/ink/supports-hyperlinks.ts` and the `supports-hyperlinks`
//! package (`node_modules/supports-hyperlinks/index.js`), extracted from
//! `rust/tty.rs` so the detection rules and version parsers stay self-contained
//! and directly unit-testable without mutating process environment variables.

use std::io::IsTerminal;

use super::colour;

/// `ADDITIONAL_HYPERLINK_TERMINALS` (`src/ink/supports-hyperlinks.ts:5-12`):
/// terminals that support OSC 8 but that the `supports-hyperlinks` package does
/// not detect. Matched against `TERM_PROGRAM` and `LC_TERMINAL` (the latter is
/// preserved inside tmux, where `TERM_PROGRAM` is overwritten to `tmux`).
///
/// The literal order and spelling are legacy's, including the mixed case of
/// `Hyper` and the two iTerm spellings.
pub(crate) const ADDITIONAL_HYPERLINK_TERMINALS: [&str; 6] = [
    "ghostty",
    "Hyper",
    "kitty",
    "alacritty",
    "iTerm.app",
    "iTerm2",
];

/// The env keys [`supports_hyperlinks_lib`] and [`supports_hyperlinks_with`]
/// read, sampled into `colour::Env`'s shape (a present-but-empty variable is
/// `Some("")`, an absent one has no key — the two are different decisions here:
/// `WT_SESSION` is tested for presence, the rest for truthiness).
const HYPERLINK_ENV_KEYS: &[&str] = &[
    "CI",
    "CURSOR_TRACE_ID",
    "FORCE_HYPERLINK",
    "LC_TERMINAL",
    "NETLIFY",
    "TEAMCITY_VERSION",
    "TERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "VTE_VERSION",
    "WT_SESSION",
];

/// `process.env` restricted to [`HYPERLINK_ENV_KEYS`].
fn hyperlink_env() -> colour::Env {
    let mut env = colour::Env::new();
    for key in HYPERLINK_ENV_KEYS {
        if let Ok(value) = std::env::var(key) {
            env.insert((*key).to_owned(), value);
        }
    }
    env
}

/// `supportsHyperlinks()` (`src/ink/supports-hyperlinks.ts:26-57`) over this
/// process's own stdout — the gate on every OSC 8 byte the renderer emits.
///
/// Split into two pure halves so the truth table is assertable without mutating
/// the process env (`colour.rs`'s module header explains why that is not safe
/// in this binary): [`supports_hyperlinks_lib`] is the package's answer for
/// stdout, and [`supports_hyperlinks_with`] is legacy's wrapper. Those two are
/// exactly legacy's `options.stdoutSupported` and `options.env` seams.
///
/// Legacy computes the library half once at module load
/// (`supportsHyperlinksLib.stdout`); this recomputes it per frame from a handful
/// of `env::var` reads plus the already-cached [`colour::level`].
pub(super) fn supports_hyperlinks() -> bool {
    let env = hyperlink_env();
    let stdout_supported = supports_hyperlinks_lib(
        &env,
        &std::env::args().skip(1).collect::<Vec<_>>(),
        std::io::stdout().is_terminal(),
        colour::level() > colour::LEVEL_NONE,
        "win32",
    );
    supports_hyperlinks_with(&env, stdout_supported)
}

/// The wrapper body of `supportsHyperlinks` (`supports-hyperlinks.ts:29-56`):
/// the library answer short-circuits, then the terminals the library misses.
/// `stdout_supported` is legacy's `options.stdoutSupported` (i.e.
/// `supportsHyperlinksLib.stdout`) and `env` is `options.env ?? process.env`.
fn supports_hyperlinks_with(env: &colour::Env, stdout_supported: bool) -> bool {
    // `const stdoutSupported = options?.stdoutSupported ?? supportsHyperlinksLib.stdout`
    if stdout_supported {
        return true;
    }
    // `if (termProgram && ADDITIONAL_HYPERLINK_TERMINALS.includes(termProgram))`
    if env
        .get("TERM_PROGRAM")
        .is_some_and(|program| ADDITIONAL_HYPERLINK_TERMINALS.contains(&program.as_str()))
    {
        return true;
    }
    // `LC_TERMINAL` survives tmux, which rewrites `TERM_PROGRAM` to `tmux`.
    if env
        .get("LC_TERMINAL")
        .is_some_and(|terminal| ADDITIONAL_HYPERLINK_TERMINALS.contains(&terminal.as_str()))
    {
        return true;
    }
    // Kitty sets `TERM=xterm-kitty`.
    if env.get("TERM").is_some_and(|term| term.contains("kitty")) {
        return true;
    }
    false
}

/// `createSupportsHyperlinks(process.stdout)` from the `supports-hyperlinks`
/// package (`node_modules/supports-hyperlinks/index.js:38-170`), which legacy
/// reads once as `supportsHyperlinksLib.stdout`.
///
/// Pure over `env`/`argv`/`is_tty`/`colour_supported`/`platform`, the shape
/// [`colour::level_for`] already uses. The clauses are in the package's order,
/// and the order is load-bearing: `FORCE_HYPERLINK` beats the argv flags, the
/// argv flags beat `NETLIFY`, and all three beat the colour and TTY checks.
///
/// Two clauses are mapped rather than ported:
///
/// * `createSupportsColor(stream)` is [`colour::level`] `> 0`. That is the same
///   vendored chalk detector the cells are styled with, and `colorize.ts`'s
///   boost/clamp only move a level between 2 and 3, so the `> 0` truthiness is
///   unchanged (see `colour.rs`).
/// * `process.platform` is the literal passed in; production passes `"win32"`,
///   which is what this build always is, so every branch after that check is
///   reachable only from tests.
fn supports_hyperlinks_lib(
    env: &colour::Env,
    argv: &[String],
    is_tty: bool,
    colour_supported: bool,
    platform: &str,
) -> bool {
    // `if (FORCE_HYPERLINK)`: a present non-empty value, then
    // `!(len > 0 && parseInt(v, 10) === 0)`. Only a leading integer 0 forbids
    // links; an unparseable value is NaN, and `NaN === 0` is false, so it
    // passes.
    if let Some(raw) = env.get("FORCE_HYPERLINK").filter(|raw| !raw.is_empty()) {
        return parse_int_10(raw) != 0.0;
    }
    for flag in [
        "no-hyperlink",
        "no-hyperlinks",
        "hyperlink=false",
        "hyperlink=never",
    ] {
        if has_flag(flag, argv) {
            return false;
        }
    }
    for flag in ["hyperlink=true", "hyperlink=always"] {
        if has_flag(flag, argv) {
            return true;
        }
    }
    // Netlify runs no TTY, so it needs no `supportsColor` check.
    if env.get("NETLIFY").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    // If they specify no colours, they probably do not want hyperlinks.
    if !colour_supported {
        return false;
    }
    // `stream && !stream.isTTY`.
    if !is_tty {
        return false;
    }
    // `'WT_SESSION' in process.env`: PRESENCE, not truthiness.
    if env.contains_key("WT_SESSION") {
        return true;
    }
    if platform == "win32" {
        return false;
    }
    if env.get("CI").is_some_and(|value| !value.is_empty()) {
        return false;
    }
    if env
        .get("TEAMCITY_VERSION")
        .is_some_and(|value| !value.is_empty())
    {
        return false;
    }
    if let Some(program) = env.get("TERM_PROGRAM").filter(|value| !value.is_empty()) {
        let raw_version = env.get("TERM_PROGRAM_VERSION").map(String::as_str);
        let (major, minor, _) = parse_version(raw_version);
        match program.as_str() {
            "iTerm.app" => {
                return if major == 3.0 {
                    minor >= 1.0
                } else {
                    major > 3.0
                };
            }
            "WezTerm" => {
                // Nix packages WezTerm with its own `0-unstable-YYYY-MM-DD`
                // scheme, compared as a date string.
                if let Some(date) = raw_version.and_then(nix_unstable_date) {
                    return date >= "2020-06-20";
                }
                return major >= 20_200_620.0;
            }
            "vscode" => {
                // Cursor forked VS Code and supports hyperlinks in 0.x.x.
                if env
                    .get("CURSOR_TRACE_ID")
                    .is_some_and(|value| !value.is_empty())
                {
                    return true;
                }
                return major > 1.0 || (major == 1.0 && minor >= 72.0);
            }
            "ghostty" | "zed" => return true,
            _ => {}
        }
    }
    if let Some(raw) = env.get("VTE_VERSION").filter(|value| !value.is_empty()) {
        // 0.50.0 was supposed to support hyperlinks but throws a segfault.
        if raw.as_str() == "0.50.0" {
            return false;
        }
        let (major, minor, _) = parse_version(Some(raw.as_str()));
        return major > 0.0 || minor >= 50.0;
    }
    match env.get("TERM").map(String::as_str) {
        Some("alacritty" | "xterm-kitty") => true,
        _ => false,
    }
}

/// `hasFlag` from the `has-flag` package: an exact argv element, where the first
/// `--` terminates the search. Mirrors `colour.rs`'s private copy; duplicated
/// rather than re-exported because `colour`'s is not `pub(crate)` and this file
/// owns no other file.
fn has_flag(flag: &str, argv: &[String]) -> bool {
    let needle = if flag.starts_with('-') {
        flag.to_owned()
    } else if flag.chars().count() == 1 {
        format!("-{flag}")
    } else {
        format!("--{flag}")
    };
    let Some(position) = argv.iter().position(|argument| *argument == needle) else {
        return false;
    };
    match argv.iter().position(|argument| argument == "--") {
        Some(terminator) => position < terminator,
        None => true,
    }
}

/// `parseVersion` (`node_modules/supports-hyperlinks/index.js:5-22`). A bare
/// three- or four-digit value packs minor and patch with no dots — `4601` is
/// 46.1.0 — via the regex `(\d{1,2})(\d{2})`, whose greedy first group backs
/// off once so a three-digit value splits `4|60`. Everything else is
/// `split('.')` with `parseInt` per part; `None` is JS `undefined`, which the
/// default parameter turns into `''` and therefore `NaN, NaN, NaN`.
fn parse_version(raw: Option<&str>) -> (f64, f64, f64) {
    let raw = raw.unwrap_or("");
    let bytes = raw.as_bytes();
    if (3..=4).contains(&bytes.len()) && bytes.iter().all(u8::is_ascii_digit) {
        let split = bytes.len() - 2;
        return (
            0.0,
            parse_int_10(&raw[..split]),
            parse_int_10(&raw[split..]),
        );
    }
    let mut parts = raw.split('.').map(parse_int_10);
    (
        parts.next().unwrap_or(f64::NAN),
        parts.next().unwrap_or(f64::NAN),
        parts.next().unwrap_or(f64::NAN),
    )
}

/// `0-unstable-YYYY-MM-DD` → the date, when the value has that exact shape.
fn nix_unstable_date(version: &str) -> Option<&str> {
    let date = version.strip_prefix("0-unstable-")?;
    let bytes = date.as_bytes();
    if bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        Some(date)
    } else {
        None
    }
}

/// JS `Number.parseInt(raw, 10)`: leading whitespace, an optional sign, then the
/// longest digit run; no digits is `NaN`.
fn parse_int_10(raw: &str) -> f64 {
    let trimmed = raw.trim_start_matches([' ', '\t', '\n', '\r']);
    let (digits, sign) = match trimmed.strip_prefix('-') {
        Some(rest) => (rest, -1.0),
        None => (trimmed.strip_prefix('+').unwrap_or(trimmed), 1.0),
    };
    let run: String = digits.chars().take_while(char::is_ascii_digit).collect();
    match run.parse::<f64>() {
        Ok(value) => value * sign,
        Err(_) => f64::NAN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> colour::Env {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn argv_of(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn wrapper_detects_additional_terminals_lc_terminal_and_kitty_term() {
        for terminal in ADDITIONAL_HYPERLINK_TERMINALS {
            let env = env_of(&[("TERM_PROGRAM", terminal)]);
            assert!(
                supports_hyperlinks_with(&env, false),
                "TERM_PROGRAM={terminal} should be detected"
            );
            let lc_env = env_of(&[("TERM_PROGRAM", "tmux"), ("LC_TERMINAL", terminal)]);
            assert!(
                supports_hyperlinks_with(&lc_env, false),
                "LC_TERMINAL={terminal} should survive tmux"
            );
        }

        assert!(supports_hyperlinks_with(
            &env_of(&[("TERM", "xterm-kitty")]),
            false
        ));
        assert!(supports_hyperlinks_with(&env_of(&[]), true));
        assert!(!supports_hyperlinks_with(
            &env_of(&[
                ("TERM_PROGRAM", "Apple_Terminal"),
                ("TERM", "xterm-256color")
            ]),
            false
        ));
    }

    #[test]
    fn force_hyperlink_and_argv_flags_precedence_and_opt_outs() {
        // FORCE_HYPERLINK=0 beats --hyperlink=always and NETLIFY.
        let force_off = env_of(&[("FORCE_HYPERLINK", "0"), ("NETLIFY", "true")]);
        assert!(!supports_hyperlinks_lib(
            &force_off,
            &argv_of(&["--hyperlink=always"]),
            true,
            true,
            "linux"
        ));

        // FORCE_HYPERLINK non-numeric is NaN (!= 0) and beats --no-hyperlink, !tty, !colour.
        let force_on = env_of(&[("FORCE_HYPERLINK", "yes")]);
        assert!(supports_hyperlinks_lib(
            &force_on,
            &argv_of(&["--no-hyperlink"]),
            false,
            false,
            "win32"
        ));

        // Empty FORCE_HYPERLINK falls through to argv flags.
        let empty_force = env_of(&[("FORCE_HYPERLINK", ""), ("NETLIFY", "1")]);
        assert!(!supports_hyperlinks_lib(
            &empty_force,
            &argv_of(&["--no-hyperlinks"]),
            true,
            true,
            "linux"
        ));

        // Negative flags beat positive flags and NETLIFY.
        for neg in [
            "--no-hyperlink",
            "--no-hyperlinks",
            "--hyperlink=false",
            "--hyperlink=never",
        ] {
            assert!(
                !supports_hyperlinks_lib(
                    &env_of(&[("NETLIFY", "true")]),
                    &argv_of(&["--hyperlink=true", neg]),
                    true,
                    true,
                    "linux"
                ),
                "{neg} must opt out"
            );
        }

        // Positive flags beat !tty and !colour.
        for pos in ["--hyperlink=true", "--hyperlink=always"] {
            assert!(
                supports_hyperlinks_lib(&env_of(&[]), &argv_of(&[pos]), false, false, "win32"),
                "{pos} must opt in"
            );
        }

        // `--` terminates flag scanning.
        assert!(supports_hyperlinks_lib(
            &env_of(&[("NETLIFY", "1")]),
            &argv_of(&["--", "--no-hyperlink"]),
            false,
            false,
            "win32"
        ));
    }

    #[test]
    fn platform_tty_colour_wt_session_and_ci_fallbacks() {
        // NETLIFY passes without TTY or colour.
        assert!(supports_hyperlinks_lib(
            &env_of(&[("NETLIFY", "true")]),
            &[],
            false,
            false,
            "win32"
        ));
        // Missing colour or non-TTY fails even with WT_SESSION.
        let wt = env_of(&[("WT_SESSION", "")]);
        assert!(!supports_hyperlinks_lib(&wt, &[], true, false, "win32"));
        assert!(!supports_hyperlinks_lib(&wt, &[], false, true, "win32"));
        // WT_SESSION checks key presence, so empty value still passes on win32 TTY+colour.
        assert!(supports_hyperlinks_lib(&wt, &[], true, true, "win32"));
        // win32 without WT_SESSION returns false even with POSIX terminal env vars.
        let win_with_iterm = env_of(&[
            ("TERM_PROGRAM", "iTerm.app"),
            ("TERM_PROGRAM_VERSION", "3.5.0"),
        ]);
        assert!(!supports_hyperlinks_lib(
            &win_with_iterm,
            &[],
            true,
            true,
            "win32"
        ));
        // CI and TEAMCITY_VERSION opt out on POSIX.
        assert!(!supports_hyperlinks_lib(
            &env_of(&[("CI", "true"), ("TERM_PROGRAM", "ghostty")]),
            &[],
            true,
            true,
            "darwin"
        ));
        assert!(!supports_hyperlinks_lib(
            &env_of(&[("TEAMCITY_VERSION", "2024.1"), ("TERM_PROGRAM", "zed")]),
            &[],
            true,
            true,
            "linux"
        ));
        // Plain fallback without recognized terminal env vars is false.
        assert!(!supports_hyperlinks_lib(
            &env_of(&[]),
            &[],
            true,
            true,
            "linux"
        ));
    }

    #[test]
    fn terminal_version_thresholds_and_posix_detectors() {
        // iTerm.app: >= 3.1
        assert!(!supports_hyperlinks_lib(
            &env_of(&[
                ("TERM_PROGRAM", "iTerm.app"),
                ("TERM_PROGRAM_VERSION", "3.0.9")
            ]),
            &[],
            true,
            true,
            "darwin"
        ));
        assert!(supports_hyperlinks_lib(
            &env_of(&[
                ("TERM_PROGRAM", "iTerm.app"),
                ("TERM_PROGRAM_VERSION", "3.1.0")
            ]),
            &[],
            true,
            true,
            "darwin"
        ));
        assert!(supports_hyperlinks_lib(
            &env_of(&[
                ("TERM_PROGRAM", "iTerm.app"),
                ("TERM_PROGRAM_VERSION", "4.0.0")
            ]),
            &[],
            true,
            true,
            "darwin"
        ));

        // WezTerm: YYYYMMDD >= 20200620 or Nix 0-unstable-YYYY-MM-DD >= 2020-06-20.
        assert!(!supports_hyperlinks_lib(
            &env_of(&[
                ("TERM_PROGRAM", "WezTerm"),
                ("TERM_PROGRAM_VERSION", "20200619-000000")
            ]),
            &[],
            true,
            true,
            "linux"
        ));
        assert!(supports_hyperlinks_lib(
            &env_of(&[
                ("TERM_PROGRAM", "WezTerm"),
                ("TERM_PROGRAM_VERSION", "20200620-160318")
            ]),
            &[],
            true,
            true,
            "linux"
        ));
        assert!(!supports_hyperlinks_lib(
            &env_of(&[
                ("TERM_PROGRAM", "WezTerm"),
                ("TERM_PROGRAM_VERSION", "0-unstable-2020-06-19")
            ]),
            &[],
            true,
            true,
            "linux"
        ));
        assert!(supports_hyperlinks_lib(
            &env_of(&[
                ("TERM_PROGRAM", "WezTerm"),
                ("TERM_PROGRAM_VERSION", "0-unstable-2020-06-20")
            ]),
            &[],
            true,
            true,
            "linux"
        ));

        // vscode: >= 1.72, or Cursor fork via CURSOR_TRACE_ID.
        assert!(!supports_hyperlinks_lib(
            &env_of(&[
                ("TERM_PROGRAM", "vscode"),
                ("TERM_PROGRAM_VERSION", "1.71.9")
            ]),
            &[],
            true,
            true,
            "linux"
        ));
        assert!(supports_hyperlinks_lib(
            &env_of(&[
                ("TERM_PROGRAM", "vscode"),
                ("TERM_PROGRAM_VERSION", "1.72.0")
            ]),
            &[],
            true,
            true,
            "linux"
        ));
        assert!(supports_hyperlinks_lib(
            &env_of(&[
                ("TERM_PROGRAM", "vscode"),
                ("TERM_PROGRAM_VERSION", "0.45.0"),
                ("CURSOR_TRACE_ID", "trace-1")
            ]),
            &[],
            true,
            true,
            "linux"
        ));

        // ghostty / zed and TERM fallbacks.
        for program in ["ghostty", "zed"] {
            assert!(supports_hyperlinks_lib(
                &env_of(&[("TERM_PROGRAM", program)]),
                &[],
                true,
                true,
                "linux"
            ));
        }
        assert!(supports_hyperlinks_lib(
            &env_of(&[("TERM", "alacritty")]),
            &[],
            true,
            true,
            "linux"
        ));
        assert!(supports_hyperlinks_lib(
            &env_of(&[("TERM", "xterm-kitty")]),
            &[],
            true,
            true,
            "linux"
        ));

        // VTE_VERSION: 0.50.0 segfault special-case is false; packed 5000 is true; 4909 is false.
        assert!(!supports_hyperlinks_lib(
            &env_of(&[("VTE_VERSION", "0.50.0")]),
            &[],
            true,
            true,
            "linux"
        ));
        assert!(supports_hyperlinks_lib(
            &env_of(&[("VTE_VERSION", "5000")]),
            &[],
            true,
            true,
            "linux"
        ));
        assert!(!supports_hyperlinks_lib(
            &env_of(&[("VTE_VERSION", "4909")]),
            &[],
            true,
            true,
            "linux"
        ));
        assert!(supports_hyperlinks_lib(
            &env_of(&[("VTE_VERSION", "1.0.0")]),
            &[],
            true,
            true,
            "linux"
        ));
    }

    #[test]
    fn parse_version_nix_date_and_parse_int_10_edge_cases() {
        assert_eq!(parse_version(Some("4601")), (0.0, 46.0, 1.0));
        assert_eq!(parse_version(Some("460")), (0.0, 4.0, 60.0));
        assert_eq!(parse_version(Some("3.1.2")), (3.0, 1.0, 2.0));

        let (maj, min, pat) = parse_version(None);
        assert!(maj.is_nan() && min.is_nan() && pat.is_nan());

        assert_eq!(
            nix_unstable_date("0-unstable-2024-05-01"),
            Some("2024-05-01")
        );
        assert_eq!(nix_unstable_date("0-unstable-2024-5-1"), None);
        assert_eq!(nix_unstable_date("2024-05-01"), None);

        assert_eq!(parse_int_10("  -42px"), -42.0);
        assert_eq!(parse_int_10("+0"), 0.0);
        assert!(parse_int_10("abc").is_nan());
    }
}
