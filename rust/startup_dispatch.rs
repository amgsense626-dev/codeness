//! Pre-parser dispatch decisions for `run_with_argv`.
//!
//! The caller performs every output, error and process exit.

use crate::cli_args::{EarlyExit, HelpPage, help_request_prefix};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupDispatch {
    BuildInfo,
    AssistantHelpRefusal,
    RemoteAliasHelp(usize),
    ExpandedHelp,
    TopLevelHelp { print_mode: bool },
    Continue,
}

pub fn decide(argv: &[String]) -> StartupDispatch {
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
    if bare_legacy_help(argv) {
        return StartupDispatch::TopLevelHelp { print_mode: false };
    }
    let Some(EarlyExit::Help { path, page, .. }) = help_request_prefix(argv) else {
        return StartupDispatch::Continue;
    };
    match page {
        HelpPage::RemoteAlias(index) => StartupDispatch::RemoteAliasHelp(index),
        HelpPage::Expanded => StartupDispatch::ExpandedHelp,
        HelpPage::Print => StartupDispatch::TopLevelHelp { print_mode: true },
        HelpPage::Standard if path.is_empty() => {
            StartupDispatch::TopLevelHelp { print_mode: false }
        }
        HelpPage::Standard if path == ["assistant"] => StartupDispatch::AssistantHelpRefusal,
        HelpPage::Standard => StartupDispatch::Continue,
    }
}

fn bare_legacy_help(argv: &[String]) -> bool {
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
        "--allowedTools",
        "--disallowed-tools",
        "--disallowedTools",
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
    argv.len() == 3
        && matches!(argv[2].as_str(), "--help" | "-h")
        && BARE_LEGACY_HELP_VALUES.contains(&argv[1].as_str())
}
