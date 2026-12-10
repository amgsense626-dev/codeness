//! Shared external-command read-only tables — the `git` / `gh` / `docker`
//! allowlists that the Bash and PowerShell tools read from one place.
//!
//! Source of truth: legacy `src/utils/shell/readOnlyCommandValidation.ts`,
//! which both `src/tools/BashTool/readOnlyValidation.ts` and
//! `src/tools/PowerShellTool/readOnlyValidation.ts` import from. The PowerShell
//! side pulls exactly four names out of it (`PowerShellTool/readOnlyValidation.ts:23-29`):
//!
//! * `GIT_READ_ONLY_COMMANDS` (`:107-983`) — read by `isGitSafe` at
//!   `PowerShellTool/readOnlyValidation.ts:1652-1661` as
//!   `GIT_READ_ONLY_COMMANDS['git <a> <b>']` then `GIT_READ_ONLY_COMMANDS['git <a>']`.
//! * `GH_READ_ONLY_COMMANDS` (`:984-1385`) — read by `isGhSafe` at
//!   `:1719-1726`, same two-then-one word key order.
//! * `DOCKER_READ_ONLY_COMMANDS` (`:1386-1410`) — read by `isDockerSafe` at
//!   `:1790-1793` (one-word key only).
//! * `EXTERNAL_READONLY_COMMANDS` (`:1539-1543`) — the flag-free fast path at
//!   `:1784-1786`.
//!
//! # What is deliberately NOT here
//!
//! * `RIPGREP_READ_ONLY_COMMANDS` (`:1416`) and `PYRIGHT_READ_ONLY_COMMANDS`
//!   (`:1504`). The PowerShell validator never imports them, and
//!   [`shared_command_config`] is only ever called with a `git `/`gh `/`docker `
//!   prefixed key by its three call sites in
//!   [`super::powershell_readonly_validation`], so an `rg`/`pyright`/`aki` entry
//!   would be unreachable data. They stay in
//!   `super::readonly_validation`'s bash-side allowlist.
//! * Any `regex` field. Legacy's `ExternalCommandConfig`
//!   (`readOnlyCommandValidation.ts:26-38`) has no `regex` member at all — it is
//!   `{ safeFlags, additionalCommandIsDangerousCallback?, respectsDoubleDash? }`
//!   — so `regex: None` is provably right for every entry here rather than an
//!   assumption.
//! * `respectsDoubleDash`. No entry in `GIT_READ_ONLY_COMMANDS`,
//!   `GH_READ_ONLY_COMMANDS` or `DOCKER_READ_ONLY_COMMANDS` sets it (the only
//!   `respectsDoubleDash: false` in the legacy file is pyright at `:1507`), so
//!   every config built here gets the legacy default of `true`.
//!
//! # Duplication, and why it is not a refactor opportunity *yet*
//!
//! `super::readonly_validation` (the Bash port) holds the same data again as the
//! private `git_read_only_commands()` / `gh_read_only_commands()` functions and
//! its own private copies of the six danger callbacks. This module duplicates it
//! instead of re-exporting because none of those are `pub`, and the two tables
//! are consumed differently: bash merges them into `getCommandAllowlist()` in
//! insertion order for prefix scanning, while this module is keyed lookup only.
//! Both copies trace to the same legacy lines, and the entries here were
//! transcribed from the already-audited bash port, so they agree today. The
//! follow-up (not done here) is to make `readonly_validation`'s table functions
//! `pub(crate)` and delete one copy.
//!
//! The `EXTERNAL_READONLY_COMMANDS` const shadows the bash-side const of the
//! same name (`readonly_validation.rs:3081`, private). Same two entries, same
//! legacy source lines `:1541-1542`.

use super::readonly_validation::CommandConfig;
use super::readonly_validation::DangerousCallback;
use super::readonly_validation::FlagArgType as FA;

/// One shared danger callback, named so the tables stay plain data. Legacy
/// stores an anonymous closure per config; naming them lets
/// [`shared_command_config`] check that the caller's resolver actually supplied
/// one (see the fail-closed rule below).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedCallback {
    /// `readOnlyValidation.ts:283-303` (`git reflog`).
    GitReflog,
    /// `readOnlyValidation.ts:478-488` (`git remote show`).
    GitRemoteShow,
    /// `readOnlyValidation.ts:495-503` (`git remote`).
    GitRemote,
    /// `readOnlyValidation.ts:739-806` (`git tag`).
    GitTag,
    /// `readOnlyValidation.ts:851-982` (`git branch`).
    GitBranch,
    /// `ghIsDangerousCallback` (`readOnlyValidation.ts:944-982`), attached to
    /// every `gh *` entry (`:993`, `:1014`, `:1025`, `:1038`, `:1048`, `:1067`,
    /// `:1075`, `:1099`, `:1117`, `:1129`, `:1140`, `:1149`, `:1164`, `:1174`,
    /// `:1187`, `:1200`, `:1216` and the four `gh search *` entries after it).
    Gh,
}

impl SharedCallback {
    /// The legacy table key this marker is attached to — `"gh"` standing for all
    /// 17 `gh *` entries that carry it. Used by the wiring test.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn key_fragment(self) -> &'static str {
        match self {
            SharedCallback::GitReflog => "git reflog",
            SharedCallback::GitRemoteShow => "git remote show",
            SharedCallback::GitRemote => "git remote",
            SharedCallback::GitTag => "git tag",
            SharedCallback::GitBranch => "git branch",
            SharedCallback::Gh => "gh",
        }
    }
}

// ============================================================================
// Danger callbacks — duplicates of `readonly_validation`'s private versions.
// Bodies transcribed verbatim from the bash port (`readonly_validation.rs:509`,
// `:523`, `:537`, `:542`, `:600`, `:653`) which is itself the port of the
// legacy closures cited on [`SharedCallback`].
// ============================================================================

/// `git reflog` — blocks the write-capable subcommands.
pub fn git_reflog_dangerous(_raw: &str, args: &[String]) -> bool {
    const DANGEROUS_SUBCOMMANDS: &[&str] = &["expire", "delete", "exists"];
    for token in args {
        if token.is_empty() || token.starts_with('-') {
            continue;
        }
        // First positional decides; anything after a safe first positional is
        // a ref argument.
        return DANGEROUS_SUBCOMMANDS.contains(&token.as_str());
    }
    false // No positional = bare `git reflog` = safe
}

/// `git remote show` — exactly one alphanumeric remote name.
pub fn git_remote_show_dangerous(_raw: &str, args: &[String]) -> bool {
    let positional: Vec<&String> = args.iter().filter(|a| *a != "-n").collect();
    if positional.len() != 1 {
        return true;
    }
    let name = positional[0];
    !(!name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

/// `git remote` — only bare `git remote` or `-v`/`--verbose`.
pub fn git_remote_dangerous(_raw: &str, args: &[String]) -> bool {
    args.iter().any(|a| a != "-v" && a != "--verbose")
}

/// `git tag` — a bare positional without `-l`/`--list` creates a tag.
pub fn git_tag_dangerous(_raw: &str, args: &[String]) -> bool {
    const FLAGS_WITH_ARGS: &[&str] = &[
        "--contains",
        "--no-contains",
        "--merged",
        "--no-merged",
        "--points-at",
        "--sort",
        "--format",
        "-n",
    ];
    let mut i = 0;
    let mut seen_list_flag = false;
    let mut seen_dash_dash = false;
    while i < args.len() {
        let token = &args[i];
        if token.is_empty() {
            i += 1;
            continue;
        }
        if token == "--" && !seen_dash_dash {
            seen_dash_dash = true;
            i += 1;
            continue;
        }
        if !seen_dash_dash && token.starts_with('-') {
            if token == "--list" || token == "-l" {
                seen_list_flag = true;
            } else {
                let chars: Vec<char> = token.chars().collect();
                if chars.len() > 2 && chars[0] == '-' && chars[1] != '-' && !token.contains('=') {
                    // Short-flag bundle like -li, -il containing 'l'
                    if chars[1..].contains(&'l') {
                        seen_list_flag = true;
                    }
                }
            }
            if token.contains('=') {
                i += 1;
            } else if FLAGS_WITH_ARGS.contains(&token.as_str()) {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            // Non-flag positional (or post-`--` positional): safe only after
            // -l/--list, then it is a pattern, not a tag name.
            if !seen_list_flag {
                return true;
            }
            i += 1;
        }
    }
    false
}

/// `git branch` — a bare positional without `-l`/`--list` or an optional-arg
/// filter flag creates a branch.
pub fn git_branch_dangerous(_raw: &str, args: &[String]) -> bool {
    const FLAGS_WITH_ARGS: &[&str] = &["--contains", "--no-contains", "--points-at", "--sort"];
    const FLAGS_WITH_OPTIONAL_ARGS: &[&str] = &["--merged", "--no-merged"];
    let mut i = 0;
    let mut last_flag = String::new();
    let mut seen_list_flag = false;
    let mut seen_dash_dash = false;
    while i < args.len() {
        let token = &args[i];
        if token.is_empty() {
            i += 1;
            continue;
        }
        if token == "--" && !seen_dash_dash {
            seen_dash_dash = true;
            last_flag.clear();
            i += 1;
            continue;
        }
        if !seen_dash_dash && token.starts_with('-') {
            if token == "--list" || token == "-l" {
                seen_list_flag = true;
            } else {
                let chars: Vec<char> = token.chars().collect();
                if chars.len() > 2 && chars[0] == '-' && chars[1] != '-' && !token.contains('=') {
                    if chars[1..].contains(&'l') {
                        seen_list_flag = true;
                    }
                }
            }
            if token.contains('=') {
                last_flag = token.split('=').next().unwrap_or_default().to_string();
                i += 1;
            } else if FLAGS_WITH_ARGS.contains(&token.as_str()) {
                last_flag = token.clone();
                i += 2;
            } else {
                last_flag = token.clone();
                i += 1;
            }
        } else {
            let last_flag_has_optional_arg = FLAGS_WITH_OPTIONAL_ARGS.contains(&last_flag.as_str());
            if !seen_list_flag && !last_flag_has_optional_arg {
                return true; // Branch creation
            }
            i += 1;
        }
    }
    false
}

/// `ghIsDangerousCallback` — blocks network exfiltration via `HOST/OWNER/REPO`
/// repo specs, URLs and SSH-style targets.
pub fn gh_is_dangerous_callback(_raw: &str, args: &[String]) -> bool {
    for token in args {
        if token.is_empty() {
            continue;
        }
        let value: &str = if token.starts_with('-') {
            match token.find('=') {
                None => continue, // flag without inline value
                Some(index) => {
                    let value = &token[index + 1..];
                    if value.is_empty() {
                        continue;
                    }
                    value
                }
            }
        } else {
            token
        };
        // Skip values that are clearly not repo specs.
        if !value.contains('/') && !value.contains("://") && !value.contains('@') {
            continue;
        }
        if value.contains("://") {
            return true;
        }
        if value.contains('@') {
            return true;
        }
        if value.chars().filter(|c| *c == '/').count() >= 2 {
            return true;
        }
    }
    false
}

/// The authoritative key → callback mapping for the tables below. The PowerShell
/// validator supplies its own resolver to [`shared_command_config`]; this one is
/// what that resolver must agree with, and the wiring test compares the two
/// views key by key.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn callback_for_key(key: &str) -> Option<DangerousCallback> {
    match key {
        "git reflog" => Some(git_reflog_dangerous),
        "git remote show" => Some(git_remote_show_dangerous),
        "git remote" => Some(git_remote_dangerous),
        "git tag" => Some(git_tag_dangerous),
        "git branch" => Some(git_branch_dangerous),
        _ if key.starts_with("gh ") => Some(gh_is_dangerous_callback),
        _ => None,
    }
}

// ============================================================================
// `EXTERNAL_READONLY_COMMANDS` (`readOnlyCommandValidation.ts:1539-1543`)
// ============================================================================

/// `EXTERNAL_READONLY_COMMANDS` (`:1539-1543`) — commands whose *entire*
/// invocation is trusted once the two-word key matches, because they take no
/// flag constraints ("Only commands that work identically in bash and
/// PowerShell on Windows", `:1535-1536`). Consumed by `isDockerSafe`'s fast path
/// (`PowerShellTool/readOnlyValidation.ts:1786`).
pub const EXTERNAL_READONLY_COMMANDS: &[&str] = &[
    // `:1541`
    "docker ps",
    // `:1542`
    "docker images",
];

// ============================================================================
// The shared tables
// ============================================================================

/// One keyed entry of the shared tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedCommandEntry {
    /// Legacy object key, verbatim (`'git diff'`, `'git config --get'`, …).
    /// Lookup is exact-match and case-sensitive; the PowerShell callers
    /// lowercase the command words before building the key, so every key here
    /// is lowercase. Flag spellings keep their case (`-R` vs `-r`).
    pub key: &'static str,
    /// `safeFlags` — ordered `(flag, arg-type)` pairs; last occurrence wins
    /// (`CommandConfig::flag_type` in `super::readonly_validation`).
    pub flags: &'static [(&'static str, FA)],
    /// `additionalCommandIsDangerousCallback`, when the legacy entry has one.
    pub callback: Option<SharedCallback>,
}

/// `GIT_READ_ONLY_COMMANDS` (`readOnlyCommandValidation.ts:107-983`), in legacy
/// key order. The shared flag groups legacy spreads in
/// (`GIT_REF_SELECTION_FLAGS` `:44`, `GIT_DATE_FILTER_FLAGS` `:51`,
/// `GIT_LOG_DISPLAY_FLAGS` `:58`, `GIT_COUNT_FLAGS` `:67`, `GIT_STAT_FLAGS`
/// `:73`, `GIT_COLOR_FLAGS` `:82`, `GIT_PATCH_FLAGS` `:88`,
/// `GIT_AUTHOR_FILTER_FLAGS` `:97`) are expanded inline, matching the bash port.
const GIT_SHARED_COMMANDS: &[SharedCommandEntry] = &[
    SharedCommandEntry {
        key: "git diff",
        flags: &[
            ("--stat", FA::None),
            ("--numstat", FA::None),
            ("--shortstat", FA::None),
            ("--name-only", FA::None),
            ("--name-status", FA::None),
            ("--color", FA::None),
            ("--no-color", FA::None),
            ("--dirstat", FA::None),
            ("--summary", FA::None),
            ("--patch-with-stat", FA::None),
            ("--word-diff", FA::None),
            ("--word-diff-regex", FA::Str),
            ("--color-words", FA::None),
            ("--no-renames", FA::None),
            ("--no-ext-diff", FA::None),
            ("--check", FA::None),
            ("--ws-error-highlight", FA::Str),
            ("--full-index", FA::None),
            ("--binary", FA::None),
            ("--abbrev", FA::Number),
            ("--break-rewrites", FA::None),
            ("--find-renames", FA::None),
            ("--find-copies", FA::None),
            ("--find-copies-harder", FA::None),
            ("--irreversible-delete", FA::None),
            ("--diff-algorithm", FA::Str),
            ("--histogram", FA::None),
            ("--patience", FA::None),
            ("--minimal", FA::None),
            ("--ignore-space-at-eol", FA::None),
            ("--ignore-space-change", FA::None),
            ("--ignore-all-space", FA::None),
            ("--ignore-blank-lines", FA::None),
            ("--inter-hunk-context", FA::Number),
            ("--function-context", FA::None),
            ("--exit-code", FA::None),
            ("--quiet", FA::None),
            ("--cached", FA::None),
            ("--staged", FA::None),
            ("--pickaxe-regex", FA::None),
            ("--pickaxe-all", FA::None),
            ("--no-index", FA::None),
            ("--relative", FA::Str),
            ("--diff-filter", FA::Str),
            ("-p", FA::None),
            ("-u", FA::None),
            ("-s", FA::None),
            ("-M", FA::None),
            ("-C", FA::None),
            ("-B", FA::None),
            ("-D", FA::None),
            ("-l", FA::None),
            // SECURITY: -S/-G/-O take REQUIRED string arguments.
            ("-S", FA::Str),
            ("-G", FA::Str),
            ("-O", FA::Str),
            ("-R", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git log",
        flags: &[
            ("--oneline", FA::None),
            ("--graph", FA::None),
            ("--decorate", FA::None),
            ("--no-decorate", FA::None),
            ("--date", FA::Str),
            ("--relative-date", FA::None),
            ("--all", FA::None),
            ("--branches", FA::None),
            ("--tags", FA::None),
            ("--remotes", FA::None),
            ("--since", FA::Str),
            ("--after", FA::Str),
            ("--until", FA::Str),
            ("--before", FA::Str),
            ("--max-count", FA::Number),
            ("-n", FA::Number),
            ("--stat", FA::None),
            ("--numstat", FA::None),
            ("--shortstat", FA::None),
            ("--name-only", FA::None),
            ("--name-status", FA::None),
            ("--color", FA::None),
            ("--no-color", FA::None),
            ("--patch", FA::None),
            ("-p", FA::None),
            ("--no-patch", FA::None),
            ("--no-ext-diff", FA::None),
            ("-s", FA::None),
            ("--author", FA::Str),
            ("--committer", FA::Str),
            ("--grep", FA::Str),
            ("--abbrev-commit", FA::None),
            ("--full-history", FA::None),
            ("--dense", FA::None),
            ("--sparse", FA::None),
            ("--simplify-merges", FA::None),
            ("--ancestry-path", FA::None),
            ("--source", FA::None),
            ("--first-parent", FA::None),
            ("--merges", FA::None),
            ("--no-merges", FA::None),
            ("--reverse", FA::None),
            ("--walk-reflogs", FA::None),
            ("--skip", FA::Number),
            ("--max-age", FA::Number),
            ("--min-age", FA::Number),
            ("--no-min-parents", FA::None),
            ("--no-max-parents", FA::None),
            ("--follow", FA::None),
            ("--no-walk", FA::None),
            ("--left-right", FA::None),
            ("--cherry-mark", FA::None),
            ("--cherry-pick", FA::None),
            ("--boundary", FA::None),
            ("--topo-order", FA::None),
            ("--date-order", FA::None),
            ("--author-date-order", FA::None),
            ("--pretty", FA::Str),
            ("--format", FA::Str),
            ("--diff-filter", FA::Str),
            ("-S", FA::Str),
            ("-G", FA::Str),
            ("--pickaxe-regex", FA::None),
            ("--pickaxe-all", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git show",
        flags: &[
            ("--oneline", FA::None),
            ("--graph", FA::None),
            ("--decorate", FA::None),
            ("--no-decorate", FA::None),
            ("--date", FA::Str),
            ("--relative-date", FA::None),
            ("--stat", FA::None),
            ("--numstat", FA::None),
            ("--shortstat", FA::None),
            ("--name-only", FA::None),
            ("--name-status", FA::None),
            ("--color", FA::None),
            ("--no-color", FA::None),
            ("--patch", FA::None),
            ("-p", FA::None),
            ("--no-patch", FA::None),
            ("--no-ext-diff", FA::None),
            ("-s", FA::None),
            ("--abbrev-commit", FA::None),
            ("--word-diff", FA::None),
            ("--word-diff-regex", FA::Str),
            ("--color-words", FA::None),
            ("--pretty", FA::Str),
            ("--format", FA::Str),
            ("--first-parent", FA::None),
            ("--raw", FA::None),
            ("--diff-filter", FA::Str),
            ("-m", FA::None),
            ("--quiet", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git shortlog",
        flags: &[
            ("--all", FA::None),
            ("--branches", FA::None),
            ("--tags", FA::None),
            ("--remotes", FA::None),
            ("--since", FA::Str),
            ("--after", FA::Str),
            ("--until", FA::Str),
            ("--before", FA::Str),
            ("-s", FA::None),
            ("--summary", FA::None),
            ("-n", FA::None),
            ("--numbered", FA::None),
            ("-e", FA::None),
            ("--email", FA::None),
            ("-c", FA::None),
            ("--committer", FA::None),
            ("--group", FA::Str),
            ("--format", FA::Str),
            ("--no-merges", FA::None),
            ("--author", FA::Str),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git reflog",
        flags: &[
            ("--oneline", FA::None),
            ("--graph", FA::None),
            ("--decorate", FA::None),
            ("--no-decorate", FA::None),
            ("--date", FA::Str),
            ("--relative-date", FA::None),
            ("--all", FA::None),
            ("--branches", FA::None),
            ("--tags", FA::None),
            ("--remotes", FA::None),
            ("--since", FA::Str),
            ("--after", FA::Str),
            ("--until", FA::Str),
            ("--before", FA::Str),
            ("--max-count", FA::Number),
            ("-n", FA::Number),
            ("--author", FA::Str),
            ("--committer", FA::Str),
            ("--grep", FA::Str),
        ],
        callback: Some(SharedCallback::GitReflog),
    },
    SharedCommandEntry {
        key: "git stash list",
        flags: &[
            ("--oneline", FA::None),
            ("--graph", FA::None),
            ("--decorate", FA::None),
            ("--no-decorate", FA::None),
            ("--date", FA::Str),
            ("--relative-date", FA::None),
            ("--all", FA::None),
            ("--branches", FA::None),
            ("--tags", FA::None),
            ("--remotes", FA::None),
            ("--max-count", FA::Number),
            ("-n", FA::Number),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git ls-remote",
        flags: &[
            ("--branches", FA::None),
            ("-b", FA::None),
            ("--tags", FA::None),
            ("-t", FA::None),
            ("--heads", FA::None),
            ("-h", FA::None),
            ("--refs", FA::None),
            ("--quiet", FA::None),
            ("-q", FA::None),
            ("--exit-code", FA::None),
            ("--get-url", FA::None),
            ("--symref", FA::None),
            ("--sort", FA::Str),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git status",
        flags: &[
            ("--short", FA::None),
            ("-s", FA::None),
            ("--branch", FA::None),
            ("-b", FA::None),
            ("--porcelain", FA::None),
            ("--long", FA::None),
            ("--verbose", FA::None),
            ("-v", FA::None),
            ("--untracked-files", FA::Str),
            ("-u", FA::Str),
            ("--ignored", FA::None),
            ("--ignore-submodules", FA::Str),
            ("--column", FA::None),
            ("--no-column", FA::None),
            ("--ahead-behind", FA::None),
            ("--no-ahead-behind", FA::None),
            ("--renames", FA::None),
            ("--no-renames", FA::None),
            ("--find-renames", FA::Str),
            ("-M", FA::Str),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git blame",
        flags: &[
            ("--color", FA::None),
            ("--no-color", FA::None),
            ("-L", FA::Str),
            ("--porcelain", FA::None),
            ("-p", FA::None),
            ("--line-porcelain", FA::None),
            ("--incremental", FA::None),
            ("--root", FA::None),
            ("--show-stats", FA::None),
            ("--show-name", FA::None),
            ("--show-number", FA::None),
            ("-n", FA::None),
            ("--show-email", FA::None),
            ("-e", FA::None),
            ("-f", FA::None),
            ("--date", FA::Str),
            ("-w", FA::None),
            ("--ignore-rev", FA::Str),
            ("--ignore-revs-file", FA::Str),
            ("-M", FA::None),
            ("-C", FA::None),
            ("--score-debug", FA::None),
            ("--abbrev", FA::Number),
            ("-s", FA::None),
            ("-l", FA::None),
            ("-t", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git ls-files",
        flags: &[
            ("--cached", FA::None),
            ("-c", FA::None),
            ("--deleted", FA::None),
            ("-d", FA::None),
            ("--modified", FA::None),
            ("-m", FA::None),
            ("--others", FA::None),
            ("-o", FA::None),
            ("--ignored", FA::None),
            ("-i", FA::None),
            ("--stage", FA::None),
            ("-s", FA::None),
            ("--killed", FA::None),
            ("-k", FA::None),
            ("--unmerged", FA::None),
            ("-u", FA::None),
            ("--directory", FA::None),
            ("--no-empty-directory", FA::None),
            ("--eol", FA::None),
            ("--full-name", FA::None),
            ("--abbrev", FA::Number),
            ("--debug", FA::None),
            ("-z", FA::None),
            ("-t", FA::None),
            ("-v", FA::None),
            ("-f", FA::None),
            ("--exclude", FA::Str),
            ("-x", FA::Str),
            ("--exclude-from", FA::Str),
            ("-X", FA::Str),
            ("--exclude-per-directory", FA::Str),
            ("--exclude-standard", FA::None),
            ("--error-unmatch", FA::None),
            ("--recurse-submodules", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git config --get",
        flags: &[
            ("--local", FA::None),
            ("--global", FA::None),
            ("--system", FA::None),
            ("--worktree", FA::None),
            ("--default", FA::Str),
            ("--type", FA::Str),
            ("--bool", FA::None),
            ("--int", FA::None),
            ("--bool-or-int", FA::None),
            ("--path", FA::None),
            ("--expiry-date", FA::None),
            ("-z", FA::None),
            ("--null", FA::None),
            ("--name-only", FA::None),
            ("--show-origin", FA::None),
            ("--show-scope", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git remote show",
        flags: &[("-n", FA::None)],
        callback: Some(SharedCallback::GitRemoteShow),
    },
    SharedCommandEntry {
        key: "git remote",
        flags: &[("-v", FA::None), ("--verbose", FA::None)],
        callback: Some(SharedCallback::GitRemote),
    },
    SharedCommandEntry {
        key: "git merge-base",
        flags: &[
            ("--is-ancestor", FA::None),
            ("--fork-point", FA::None),
            ("--octopus", FA::None),
            ("--independent", FA::None),
            ("--all", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git rev-parse",
        flags: &[
            ("--verify", FA::None),
            ("--short", FA::Str),
            ("--abbrev-ref", FA::None),
            ("--symbolic", FA::None),
            ("--symbolic-full-name", FA::None),
            ("--show-toplevel", FA::None),
            ("--show-cdup", FA::None),
            ("--show-prefix", FA::None),
            ("--git-dir", FA::None),
            ("--git-common-dir", FA::None),
            ("--absolute-git-dir", FA::None),
            ("--show-superproject-working-tree", FA::None),
            ("--is-inside-work-tree", FA::None),
            ("--is-inside-git-dir", FA::None),
            ("--is-bare-repository", FA::None),
            ("--is-shallow-repository", FA::None),
            ("--is-shallow-update", FA::None),
            ("--path-prefix", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git rev-list",
        flags: &[
            ("--all", FA::None),
            ("--branches", FA::None),
            ("--tags", FA::None),
            ("--remotes", FA::None),
            ("--since", FA::Str),
            ("--after", FA::Str),
            ("--until", FA::Str),
            ("--before", FA::Str),
            ("--max-count", FA::Number),
            ("-n", FA::Number),
            ("--author", FA::Str),
            ("--committer", FA::Str),
            ("--grep", FA::Str),
            ("--count", FA::None),
            ("--reverse", FA::None),
            ("--first-parent", FA::None),
            ("--ancestry-path", FA::None),
            ("--merges", FA::None),
            ("--no-merges", FA::None),
            ("--min-parents", FA::Number),
            ("--max-parents", FA::Number),
            ("--no-min-parents", FA::None),
            ("--no-max-parents", FA::None),
            ("--skip", FA::Number),
            ("--max-age", FA::Number),
            ("--min-age", FA::Number),
            ("--walk-reflogs", FA::None),
            ("--oneline", FA::None),
            ("--abbrev-commit", FA::None),
            ("--pretty", FA::Str),
            ("--format", FA::Str),
            ("--abbrev", FA::Number),
            ("--full-history", FA::None),
            ("--dense", FA::None),
            ("--sparse", FA::None),
            ("--source", FA::None),
            ("--graph", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git describe",
        flags: &[
            ("--tags", FA::None),
            ("--match", FA::Str),
            ("--exclude", FA::Str),
            ("--long", FA::None),
            ("--abbrev", FA::Number),
            ("--always", FA::None),
            ("--contains", FA::None),
            ("--first-match", FA::None),
            ("--exact-match", FA::None),
            ("--candidates", FA::Number),
            ("--dirty", FA::None),
            ("--broken", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git cat-file",
        flags: &[
            ("-t", FA::None),
            ("-s", FA::None),
            ("-p", FA::None),
            ("-e", FA::None),
            ("--batch-check", FA::None),
            ("--allow-undetermined-type", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git for-each-ref",
        flags: &[
            ("--format", FA::Str),
            ("--sort", FA::Str),
            ("--count", FA::Number),
            ("--contains", FA::Str),
            ("--no-contains", FA::Str),
            ("--merged", FA::Str),
            ("--no-merged", FA::Str),
            ("--points-at", FA::Str),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git grep",
        flags: &[
            ("-e", FA::Str),
            ("-E", FA::None),
            ("--extended-regexp", FA::None),
            ("-G", FA::None),
            ("--basic-regexp", FA::None),
            ("-F", FA::None),
            ("--fixed-strings", FA::None),
            ("-P", FA::None),
            ("--perl-regexp", FA::None),
            ("-i", FA::None),
            ("--ignore-case", FA::None),
            ("-v", FA::None),
            ("--invert-match", FA::None),
            ("-w", FA::None),
            ("--word-regexp", FA::None),
            ("-n", FA::None),
            ("--line-number", FA::None),
            ("-c", FA::None),
            ("--count", FA::None),
            ("-l", FA::None),
            ("--files-with-matches", FA::None),
            ("-L", FA::None),
            ("--files-without-match", FA::None),
            ("-h", FA::None),
            ("-H", FA::None),
            ("--heading", FA::None),
            ("--break", FA::None),
            ("--full-name", FA::None),
            ("--color", FA::None),
            ("--no-color", FA::None),
            ("-o", FA::None),
            ("--only-matching", FA::None),
            ("-A", FA::Number),
            ("--after-context", FA::Number),
            ("-B", FA::Number),
            ("--before-context", FA::Number),
            ("-C", FA::Number),
            ("--context", FA::Number),
            ("--and", FA::None),
            ("--or", FA::None),
            ("--not", FA::None),
            ("--max-depth", FA::Number),
            ("--untracked", FA::None),
            ("--no-index", FA::None),
            ("--recurse-submodules", FA::None),
            ("--cached", FA::None),
            ("--threads", FA::Number),
            ("-q", FA::None),
            ("--quiet", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git stash show",
        flags: &[
            ("--stat", FA::None),
            ("--numstat", FA::None),
            ("--shortstat", FA::None),
            ("--name-only", FA::None),
            ("--name-status", FA::None),
            ("--color", FA::None),
            ("--no-color", FA::None),
            ("--patch", FA::None),
            ("-p", FA::None),
            ("--no-patch", FA::None),
            ("--no-ext-diff", FA::None),
            ("-s", FA::None),
            ("--word-diff", FA::None),
            ("--word-diff-regex", FA::Str),
            ("--diff-filter", FA::Str),
            ("--abbrev", FA::Number),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git worktree list",
        flags: &[
            ("--porcelain", FA::None),
            ("-v", FA::None),
            ("--verbose", FA::None),
            ("--expire", FA::Str),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "git tag",
        flags: &[
            ("-l", FA::None),
            ("--list", FA::None),
            ("-n", FA::Number),
            ("--contains", FA::Str),
            ("--no-contains", FA::Str),
            ("--merged", FA::Str),
            ("--no-merged", FA::Str),
            ("--sort", FA::Str),
            ("--format", FA::Str),
            ("--points-at", FA::Str),
            ("--column", FA::None),
            ("--no-column", FA::None),
            ("-i", FA::None),
            ("--ignore-case", FA::None),
        ],
        callback: Some(SharedCallback::GitTag),
    },
    SharedCommandEntry {
        key: "git branch",
        flags: &[
            ("-l", FA::None),
            ("--list", FA::None),
            ("-a", FA::None),
            ("--all", FA::None),
            ("-r", FA::None),
            ("--remotes", FA::None),
            ("-v", FA::None),
            ("-vv", FA::None),
            ("--verbose", FA::None),
            ("--color", FA::None),
            ("--no-color", FA::None),
            ("--column", FA::None),
            ("--no-column", FA::None),
            // SECURITY: --abbrev stays 'number'; the detached form is
            // caught by the callback.
            ("--abbrev", FA::Number),
            ("--no-abbrev", FA::None),
            ("--contains", FA::Str),
            ("--no-contains", FA::Str),
            ("--merged", FA::None),
            ("--no-merged", FA::None),
            ("--points-at", FA::Str),
            ("--sort", FA::Str),
            ("--show-current", FA::None),
            ("-i", FA::None),
            ("--ignore-case", FA::None),
        ],
        callback: Some(SharedCallback::GitBranch),
    },
];

/// `DOCKER_READ_ONLY_COMMANDS` (`readOnlyCommandValidation.ts:1386-1410`) —
/// only the two entries that carry flag constraints. `docker ps` and
/// `docker images` are NOT here; they live in
/// [`EXTERNAL_READONLY_COMMANDS`] and are matched by the fast path.
const DOCKER_SHARED_COMMANDS: &[SharedCommandEntry] = &[
    SharedCommandEntry {
        key: "docker logs",
        flags: &[
            ("--follow", FA::None),
            ("-f", FA::None),
            ("--tail", FA::Str),
            ("-n", FA::Str),
            ("--timestamps", FA::None),
            ("-t", FA::None),
            ("--since", FA::Str),
            ("--until", FA::Str),
            ("--details", FA::None),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "docker inspect",
        flags: &[
            ("--format", FA::Str),
            ("-f", FA::Str),
            ("--type", FA::Str),
            ("--size", FA::None),
            ("-s", FA::None),
        ],
        callback: None,
    },
];

/// `GH_READ_ONLY_COMMANDS` (`readOnlyCommandValidation.ts:984-1380`) — ant-only,
/// network-dependent, in legacy key order.
///
/// SECURITY: the five `gh search *` entries (`:1220`, `:1248`, `:1288`, `:1338`,
/// `:1365`) close their object right after `safeFlags` — grep the
/// `additionalCommandIsDangerousCallback` lines and the last is `:1216`
/// (`gh label list`). So legacy runs *no* repo-spec callback on the search
/// subcommands, and this table records that (`callback: None`) rather than
/// copying the bash port, where `gh_read_only_commands()`'s `push` helper
/// (`readonly_validation.rs:2479-2481`) attaches `gh_dangerous` to all 22.
/// That bash-side difference is a parity question for the Bash lane, not
/// something to settle from this file.
const GH_SHARED_COMMANDS: &[SharedCommandEntry] = &[
    SharedCommandEntry {
        key: "gh pr view",
        flags: &[
            ("--json", FA::Str),
            ("--comments", FA::None),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh pr list",
        flags: &[
            ("--state", FA::Str),
            ("-s", FA::Str),
            ("--author", FA::Str),
            ("--assignee", FA::Str),
            ("--label", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--base", FA::Str),
            ("--head", FA::Str),
            ("--search", FA::Str),
            ("--json", FA::Str),
            ("--draft", FA::None),
            ("--app", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh pr diff",
        flags: &[
            ("--color", FA::Str),
            ("--name-only", FA::None),
            ("--patch", FA::None),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh pr checks",
        flags: &[
            ("--watch", FA::None),
            ("--required", FA::None),
            ("--fail-fast", FA::None),
            ("--json", FA::Str),
            ("--interval", FA::Number),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh issue view",
        flags: &[
            ("--json", FA::Str),
            ("--comments", FA::None),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh issue list",
        flags: &[
            ("--state", FA::Str),
            ("-s", FA::Str),
            ("--assignee", FA::Str),
            ("--author", FA::Str),
            ("--label", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--milestone", FA::Str),
            ("--search", FA::Str),
            ("--json", FA::Str),
            ("--app", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh repo view",
        flags: &[("--json", FA::Str)],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh run list",
        flags: &[
            ("--branch", FA::Str),
            ("-b", FA::Str),
            ("--status", FA::Str),
            ("-s", FA::Str),
            ("--workflow", FA::Str),
            // NOTE: -w is --workflow here, NOT --web (gh run list has no --web).
            ("-w", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--json", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
            ("--event", FA::Str),
            ("-e", FA::Str),
            ("--user", FA::Str),
            ("-u", FA::Str),
            ("--created", FA::Str),
            ("--commit", FA::Str),
            ("-c", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh run view",
        flags: &[
            ("--log", FA::None),
            ("--log-failed", FA::None),
            ("--exit-status", FA::None),
            ("--verbose", FA::None),
            // NOTE: -v is --verbose here, NOT --web.
            ("-v", FA::None),
            ("--json", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
            ("--job", FA::Str),
            ("-j", FA::Str),
            ("--attempt", FA::Number),
            ("-a", FA::Number),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        // NOTE: --show-token/-t intentionally excluded (leaks secrets), `:1120`.
        key: "gh auth status",
        flags: &[
            ("--active", FA::None),
            ("-a", FA::None),
            ("--hostname", FA::Str),
            ("-h", FA::Str),
            ("--json", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh pr status",
        flags: &[
            ("--conflict-status", FA::None),
            ("-c", FA::None),
            ("--json", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh issue status",
        flags: &[("--json", FA::Str), ("--repo", FA::Str), ("-R", FA::Str)],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh release list",
        flags: &[
            ("--exclude-drafts", FA::None),
            ("--exclude-pre-releases", FA::None),
            ("--json", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--order", FA::Str),
            ("-O", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        // NOTE: --web/-w intentionally excluded (opens browser), `:1167`.
        key: "gh release view",
        flags: &[("--json", FA::Str), ("--repo", FA::Str), ("-R", FA::Str)],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh workflow list",
        flags: &[
            ("--all", FA::None),
            ("-a", FA::None),
            ("--json", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        // NOTE: --web/-w intentionally excluded (opens browser), `:1190`.
        key: "gh workflow view",
        flags: &[
            ("--ref", FA::Str),
            ("-r", FA::Str),
            ("--yaml", FA::None),
            ("-y", FA::None),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        // NOTE: --web/-w intentionally excluded (opens browser), `:1203`.
        key: "gh label list",
        flags: &[
            ("--json", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--order", FA::Str),
            ("--search", FA::Str),
            ("-S", FA::Str),
            ("--sort", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
        ],
        callback: Some(SharedCallback::Gh),
    },
    SharedCommandEntry {
        key: "gh search repos",
        flags: &[
            ("--archived", FA::None),
            ("--created", FA::Str),
            ("--followers", FA::Str),
            ("--forks", FA::Str),
            ("--good-first-issues", FA::Str),
            ("--help-wanted-issues", FA::Str),
            ("--include-forks", FA::Str),
            ("--json", FA::Str),
            ("--language", FA::Str),
            ("--license", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--match", FA::Str),
            ("--number-topics", FA::Str),
            ("--order", FA::Str),
            ("--owner", FA::Str),
            ("--size", FA::Str),
            ("--sort", FA::Str),
            ("--stars", FA::Str),
            ("--topic", FA::Str),
            ("--updated", FA::Str),
            ("--visibility", FA::Str),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "gh search issues",
        flags: &[
            ("--app", FA::Str),
            ("--assignee", FA::Str),
            ("--author", FA::Str),
            ("--closed", FA::Str),
            ("--commenter", FA::Str),
            ("--comments", FA::Str),
            ("--created", FA::Str),
            ("--include-prs", FA::None),
            ("--interactions", FA::Str),
            ("--involves", FA::Str),
            ("--json", FA::Str),
            ("--label", FA::Str),
            ("--language", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--locked", FA::None),
            ("--match", FA::Str),
            ("--mentions", FA::Str),
            ("--milestone", FA::Str),
            ("--no-assignee", FA::None),
            ("--no-label", FA::None),
            ("--no-milestone", FA::None),
            ("--no-project", FA::None),
            ("--order", FA::Str),
            ("--owner", FA::Str),
            ("--project", FA::Str),
            ("--reactions", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
            ("--sort", FA::Str),
            ("--state", FA::Str),
            ("--team-mentions", FA::Str),
            ("--updated", FA::Str),
            ("--visibility", FA::Str),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "gh search prs",
        flags: &[
            ("--app", FA::Str),
            ("--assignee", FA::Str),
            ("--author", FA::Str),
            ("--base", FA::Str),
            ("-B", FA::Str),
            ("--checks", FA::Str),
            ("--closed", FA::Str),
            ("--commenter", FA::Str),
            ("--comments", FA::Str),
            ("--created", FA::Str),
            ("--draft", FA::None),
            ("--head", FA::Str),
            ("-H", FA::Str),
            ("--interactions", FA::Str),
            ("--involves", FA::Str),
            ("--json", FA::Str),
            ("--label", FA::Str),
            ("--language", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--locked", FA::None),
            ("--match", FA::Str),
            ("--mentions", FA::Str),
            ("--merged", FA::None),
            ("--merged-at", FA::Str),
            ("--milestone", FA::Str),
            ("--no-assignee", FA::None),
            ("--no-label", FA::None),
            ("--no-milestone", FA::None),
            ("--no-project", FA::None),
            ("--order", FA::Str),
            ("--owner", FA::Str),
            ("--project", FA::Str),
            ("--reactions", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
            ("--review", FA::Str),
            ("--review-requested", FA::Str),
            ("--reviewed-by", FA::Str),
            ("--sort", FA::Str),
            ("--state", FA::Str),
            ("--team-mentions", FA::Str),
            ("--updated", FA::Str),
            ("--visibility", FA::Str),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "gh search commits",
        flags: &[
            ("--author", FA::Str),
            ("--author-date", FA::Str),
            ("--author-email", FA::Str),
            ("--author-name", FA::Str),
            ("--committer", FA::Str),
            ("--committer-date", FA::Str),
            ("--committer-email", FA::Str),
            ("--committer-name", FA::Str),
            ("--hash", FA::Str),
            ("--json", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--merge", FA::None),
            ("--order", FA::Str),
            ("--owner", FA::Str),
            ("--parent", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
            ("--sort", FA::Str),
            ("--tree", FA::Str),
            ("--visibility", FA::Str),
        ],
        callback: None,
    },
    SharedCommandEntry {
        key: "gh search code",
        flags: &[
            ("--extension", FA::Str),
            ("--filename", FA::Str),
            ("--json", FA::Str),
            ("--language", FA::Str),
            ("--limit", FA::Number),
            ("-L", FA::Number),
            ("--match", FA::Str),
            ("--owner", FA::Str),
            ("--repo", FA::Str),
            ("-R", FA::Str),
            ("--size", FA::Str),
        ],
        callback: None,
    },
];

/// The entry for an exact legacy key, dispatched on the command word so a
/// `git` lookup never scans the `gh` table.
pub fn shared_command_entry(key: &str) -> Option<&'static SharedCommandEntry> {
    let table: &'static [SharedCommandEntry] = if key.starts_with("git ") {
        GIT_SHARED_COMMANDS
    } else if key.starts_with("gh ") {
        GH_SHARED_COMMANDS
    } else if key.starts_with("docker ") {
        DOCKER_SHARED_COMMANDS
    } else {
        // `rg`/`pyright`/`aki` are legacy exports of the same file but reach
        // neither caller of this function; see the module header.
        return None;
    };
    table.iter().find(|entry| entry.key == key)
}









 

/// `GIT_READ_ONLY_COMMANDS[key] ?? GH_READ_ONLY_COMMANDS[key] ??
/// DOCKER_READ_ONLY_COMMANDS[key]`, shaped as the bash port's [`CommandConfig`]
/// so it drops straight into `validate_flags`.
///
/// `callback_of` is the caller's `(key) -> dangerous-callback` resolver — the
/// PowerShell validator's `callback_of` (`powershell_readonly_validation.rs:817`).
///
/// FAIL CLOSED: when the legacy entry carries a danger callback and the caller's
/// resolver returns `None` for that key, this returns `None` rather than a
/// callback-less config. Returning the config anyway would turn `git tag v1.0`
/// into an approved tag creation and `git branch new-topic` into an approved
/// branch creation, because those two entries rely entirely on their callback to
/// reject a bare positional. A resolver that does not know the callback is a
/// wiring bug, and the correct outcome of a wiring bug here is a prompt.
pub fn shared_command_config(
    key: &str,
    callback_of: fn(&str) -> Option<DangerousCallback>,
) -> Option<CommandConfig> {
    let entry = shared_command_entry(key)?;
    let callback = match entry.callback {
        None => None,
        Some(_) => {
            let resolved = callback_of(key);
            if resolved.is_none() {
                return None;
            }
            resolved
        }
    };
    Some(CommandConfig {
        safe_flags: entry.flags.to_vec(),
        // Legacy `ExternalCommandConfig` has no `regex` field, so no shared
        // entry can carry one. See the module header.
        regex: None,
        additional_command_is_dangerous_callback: callback,
        // Legacy default: only pyright (`:1507`) opts out of `--` handling.
        respects_double_dash: true,
    })
}











































































































































































 
