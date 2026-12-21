//! Pre-parser dispatch decisions for `run_with_argv`.
//!
//! The caller supplies the existing commander-compatible help predicate and
//! performs every output, error and process exit. This leaf only inspects argv.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupDispatch {
    BuildInfo,
    AssistantHelpRefusal,
    ExpandedHelp,
    TopLevelHelp { print_mode: bool },
    Continue,
}

pub fn decide(
    argv: &[String],
    mut top_level_help: impl FnMut(&[String]) -> bool,
) -> StartupDispatch {
    if argv.len() == 2 && argv[1] == "--build-info" {
        return StartupDispatch::BuildInfo;
    }
    if argv.get(1).map(String::as_str) == Some("assistant")
        && argv
            .iter()
            .skip(2)
            .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        return StartupDispatch::AssistantHelpRefusal;
    }
    if expanded_help_requested(argv, &mut top_level_help) {
        return StartupDispatch::ExpandedHelp;
    }
    if top_level_help_requested(argv, &mut top_level_help) {
        return StartupDispatch::TopLevelHelp {
            print_mode: print_mode_help_requested(argv),
        };
    }
    StartupDispatch::Continue
}

/// True when the help flag is a TOP-LEVEL request: legacy prints its static
/// 8-command page for `--help`, `-h`, `--bogus --help`, `-V --help`,
/// `-p hi --help`, `--help mcp` and `--tools Read mcp --help` alike. A
/// subcommand-first shape (`mcp --help`) carries a non-empty path and keeps the
/// normal per-verb page.
fn top_level_help_requested(
    argv: &[String],
    top_level_help: &mut impl FnMut(&[String]) -> bool,
) -> bool {
    // R7's bare-legacy oracle answers these exact two-token shapes with the
    // static page, even though preload usually reaches commander's required-
    // value parser and fails. Rust has one production argv shape, so route only
    // the measured shapes; do not turn every `<required-option> --help` into a
    // global help request.
    //
    // `--setting-sources` and `--system-prompt-file` are deliberately absent:
    // both are read by legacy before help (settings during module evaluation,
    // the prompt file in startup validation), so their `--help` remains a value
    // and produces invalid-source / missing-file respectively. `--sdk-url` is
    // included because BOTH bare and preload legacy print help for it.
    const BARE_LEGACY_HELP_VALUES: &[&str] = &[
        "--allowed-tools",
        "--disallowed-tools",
        "--name",
        "--parent-session-id",
        "--permission-prompt-tool",
        "--prefill",
        "--resume-session-at",
        "--rewind-files",
        "--sdk-url",
        "--team-name",
        "--workload",
    ];
    if argv.len() == 3
        && matches!(argv[2].as_str(), "--help" | "-h")
        && BARE_LEGACY_HELP_VALUES.contains(&argv[1].as_str())
    {
        return true;
    }
    top_level_help(argv)
}

/// True when `-p`/`--print` IMMEDIATELY precedes the help spelling. Legacy's
/// print path renders the reduced page only for the bare `-p --help` shape
/// (measured 7,516 B); once a prompt or operand sits between them
/// (`-p hi --help`, the r126 capture) commander prints the full 8-command
/// top-level page instead (8,484 B after the program-token normalisation).
fn print_mode_help_requested(argv: &[String]) -> bool {
    let args = argv.get(1..).unwrap_or(&[]);
    args.windows(2).any(|window| {
        matches!(window[0].as_str(), "-p" | "--print")
            && matches!(window[1].as_str(), "--help" | "-h")
    })
}

/// The hidden `--help-all` escape hatch for the expanded clap page (all 33
/// declared commands). It reuses the same position rules as `--help` by
/// rewriting the token before the scan, so a subcommand-first `mcp --help-all`
/// is not mistaken for a top-level request.
fn expanded_help_requested(
    argv: &[String],
    top_level_help: &mut impl FnMut(&[String]) -> bool,
) -> bool {
    if !argv.iter().skip(1).any(|arg| arg == "--help-all") {
        return false;
    }
    let rewritten: Vec<String> = argv
        .iter()
        .map(|arg| {
            if arg == "--help-all" {
                "--help".to_owned()
            } else {
                arg.clone()
            }
        })
        .collect();
    top_level_help(&rewritten)
}
