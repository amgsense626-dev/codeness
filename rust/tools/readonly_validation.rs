//! Ports of the legacy read-only / command-shape validators.
//!
//! Legacy sources (the TypeScript tree is the behavioural spec):
//!
//! * `src/utils/shell/readOnlyCommandValidation.ts` — the shared flag maps and
//!   `validateFlags`.
//! * `src/tools/BashTool/readOnlyValidation.ts` — the command classifier behind
//!   read-only detection (`BashTool.isConcurrencySafe(input)`).
//! * `src/tools/BashTool/pathValidation.ts` — path-argument validation; see
//!   [`super::path_validation`].
//!
//! Everything that the legacy modules import from outside this pair of files is
//! injected through [`ReadOnlyDeps`] so the ported logic stays a pure function
//! of its inputs. The differential corpus in the tests was captured from the
//! legacy tree running under bun 1.4.0.

use super::bash_semantics::{
    BashInput, PermissionBehavior, PermissionResult, ShellToken, extract_heredocs,
    parse_shell_tokens, placeholder_salt_for, preserve_env, restore_heredocs,
    sed_command_is_allowed_by_allowlist, split_command_deprecated,
};
use regex::Regex;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Compile-once cache for this module's fixed regexes. Patterns are literals
/// or leaked at init, so the cache key is `&'static str`.
fn cached_regex(pattern: &'static str) -> &'static Regex {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, &'static Regex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.get(pattern) {
        return existing;
    }
    let compiled: &'static Regex = Box::leak(Box::new(
        Regex::new(pattern).expect("static regex must compile"),
    ));
    guard.insert(pattern, compiled);
    compiled
}

// ============================================================================
// Flag argument types and `validateFlags`.
// ============================================================================

/// `FlagArgType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagArgType {
    /// No argument (`--color`, `-n`).
    None,
    /// Integer argument (`--context=3`).
    Number,
    /// Any string argument (`--relative=path`).
    Str,
    /// Single character (delimiter).
    Char,
    /// Literal `{}` only.
    Braces,
    /// Literal `EOF` only.
    Eof,
}

/// `validateFlagArgument`.
pub fn validate_flag_argument(value: &str, arg_type: FlagArgType) -> bool {
    match arg_type {
        FlagArgType::None => false, // Should not have been called for 'none' type
        FlagArgType::Number => value.chars().all(|c| c.is_ascii_digit()) && !value.is_empty(),
        FlagArgType::Str => true, // Any string including empty is valid
        FlagArgType::Char => value.chars().count() == 1,
        FlagArgType::Braces => value == "{}",
        FlagArgType::Eof => value == "EOF",
    }
}

/// `FLAG_PATTERN = /^-[a-zA-Z0-9_-]/`.
fn flag_pattern_matches(token: &str) -> bool {
    let mut chars = token.chars();
    if chars.next() != Some('-') {
        return false;
    }
    matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A `(rawCommand, args) => boolean` callback from the legacy configs. All
/// legacy callbacks in this module set are pure functions of their arguments.
pub type DangerousCallback = fn(&str, &[String]) -> bool;

/// `CommandConfig` / `ExternalCommandConfig` from the legacy validation maps.
#[derive(Clone)]
pub struct CommandConfig {
    /// `safeFlags`: ordered `(flag, type)` pairs. Later entries win, matching
    /// JavaScript object-spread overwrite semantics.
    pub safe_flags: Vec<(&'static str, FlagArgType)>,
    /// An optional regex used for additional validation beyond flag parsing.
    pub regex: Option<&'static Regex>,
    /// Optional custom validation: `true` means dangerous.
    pub additional_command_is_dangerous_callback: Option<DangerousCallback>,
    /// When false, the tool does NOT respect POSIX `--` end-of-options.
    pub respects_double_dash: bool,
}

impl CommandConfig {
    fn flags(flags: Vec<(&'static str, FlagArgType)>) -> Self {
        Self {
            safe_flags: flags,
            regex: None,
            additional_command_is_dangerous_callback: None,
            respects_double_dash: true,
        }
    }

    fn with_callback(flags: Vec<(&'static str, FlagArgType)>, callback: DangerousCallback) -> Self {
        Self {
            safe_flags: flags,
            regex: None,
            additional_command_is_dangerous_callback: Some(callback),
            respects_double_dash: true,
        }
    }

    /// `config.safeFlags[flag]`: last occurrence wins.
    fn flag_type(&self, flag: &str) -> Option<FlagArgType> {
        self.safe_flags
            .iter()
            .rev()
            .find(|(name, _)| *name == flag)
            .map(|(_, arg_type)| *arg_type)
    }
}

/// Options bag of `validateFlags`.
pub struct ValidateFlagsOptions<'a> {
    pub command_name: Option<&'a str>,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub raw_command: Option<&'a str>,
    pub xargs_target_commands: Option<&'a [&'a str]>,
}

/// `validateFlags` — validates the flags/arguments portion of a tokenized
/// command against a config.
pub fn validate_flags(
    tokens: &[String],
    start_index: usize,
    config: &CommandConfig,
    options: &ValidateFlagsOptions<'_>,
) -> bool {
    let mut i = start_index;

    while i < tokens.len() {
        let mut token = tokens[i].clone();

        // Special handling for xargs: once we find the target command, stop
        // validating flags.
        if let Some(targets) = options.xargs_target_commands
            && options.command_name == Some("xargs")
            && (!token.starts_with('-') || token == "--")
        {
            if token == "--" && i + 1 < tokens.len() {
                i += 1;
                token = tokens[i].clone();
            }
            if targets.contains(&token.as_str()) {
                break;
            }
            return false;
        }

        if token == "--" {
            // SECURITY: Only break if the tool respects POSIX `--`.
            if config.respects_double_dash {
                break; // Everything after -- is arguments
            }
            // Tool doesn't respect --: treat as positional arg, keep validating
            i += 1;
            continue;
        }

        if token.starts_with('-') && token.chars().count() > 1 && flag_pattern_matches(&token) {
            // Handle --flag=value format. `hasEquals` tracks whether the token
            // CONTAINS `=` (even with an empty value) separately from whether
            // the value is non-empty.
            let has_equals = token.contains('=');
            let (flag, inline_value) = match token.split_once('=') {
                Some((flag, value)) => (flag.to_string(), value.to_string()),
                None => (token.clone(), String::new()),
            };

            if flag.is_empty() {
                return false;
            }

            let Some(flag_arg_type) = config.flag_type(&flag) else {
                // Special case: git commands support -<number> as shorthand for
                // -n <number>.
                if options.command_name == Some("git") && is_git_numeric_shorthand(&flag) {
                    i += 1;
                    continue;
                }

                // Handle flags with directly attached numeric arguments
                // (e.g., -A20, -B10) — only for grep and rg.
                if matches!(options.command_name, Some("grep") | Some("rg"))
                    && flag.starts_with('-')
                    && !flag.starts_with("--")
                    && flag.chars().count() > 2
                {
                    let chars: Vec<char> = flag.chars().collect();
                    let potential_flag: String = chars[..2].iter().collect();
                    let potential_value: String = chars[2..].iter().collect();

                    if let Some(candidate_type) = config.flag_type(&potential_flag)
                        && potential_value.chars().all(|c| c.is_ascii_digit())
                        && !potential_value.is_empty()
                    {
                        if candidate_type == FlagArgType::Number
                            || candidate_type == FlagArgType::Str
                        {
                            if validate_flag_argument(&potential_value, candidate_type) {
                                i += 1;
                                continue;
                            }
                            return false; // Invalid attached value
                        }
                    }
                }

                // Handle combined single-letter flags like -nr. All bundled
                // flags must be no-arg type — an arg-taking flag in a bundle
                // consumes the NEXT token in GNU getopt, which this handler
                // does not model.
                if flag.starts_with('-') && !flag.starts_with("--") && flag.chars().count() > 2 {
                    for single in flag.chars().skip(1) {
                        let single_flag = format!("-{single}");
                        let Some(single_type) = config.flag_type(&single_flag) else {
                            return false; // One of the combined flags is not safe
                        };
                        if single_type != FlagArgType::None {
                            return false; // Arg-taking flag in a bundle
                        }
                    }
                    i += 1;
                    continue;
                }
                return false; // Unknown flag
            };

            // Validate flag arguments
            if flag_arg_type == FlagArgType::None {
                if has_equals {
                    return false; // Flag should not have a value
                }
                i += 1;
            } else {
                let arg_value: String;
                if has_equals {
                    arg_value = inline_value;
                    i += 1;
                } else {
                    let next = tokens.get(i + 1);
                    let missing = match next {
                        None => true,
                        Some(next) => {
                            next.starts_with('-')
                                && next.chars().count() > 1
                                && flag_pattern_matches(next)
                        }
                    };
                    if missing {
                        return false; // Missing required argument
                    }
                    arg_value = next.cloned().unwrap_or_default();
                    i += 2;
                }

                // Defense-in-depth: for string arguments, reject values that
                // start with '-' — exception: git's --sort allows a '-' prefix
                // for reverse sorting.
                if flag_arg_type == FlagArgType::Str && arg_value.starts_with('-') {
                    let reverse_sort = flag == "--sort"
                        && options.command_name == Some("git")
                        && is_reverse_sort_value(&arg_value);
                    if !reverse_sort {
                        return false;
                    }
                }

                if !validate_flag_argument(&arg_value, flag_arg_type) {
                    return false;
                }
            }
        } else {
            // Non-flag argument (revision specs, file paths, ...) is allowed
            i += 1;
        }
    }

    true
}

/// `flag.match(/^-\d+$/)`.
fn is_git_numeric_shorthand(flag: &str) -> bool {
    let Some(rest) = flag.strip_prefix('-') else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

/// `argValue.match(/^-[a-zA-Z]/)` for git's `--sort` reverse values.
fn is_reverse_sort_value(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next() == Some('-') && matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
}

/// The subset of `validateFlags` options the legacy configs actually consult.
fn flags_options<'a>(
    command_name: &'a str,
    raw_command: &'a str,
    xargs_targets: Option<&'a [&'a str]>,
) -> ValidateFlagsOptions<'a> {
    ValidateFlagsOptions {
        command_name: Some(command_name),
        raw_command: Some(raw_command),
        xargs_target_commands: xargs_targets,
    }
}

// ============================================================================
// UNC path detection — `containsVulnerableUncPath`.
// ============================================================================

/// `containsVulnerableUncPath(pathOrCommand)`. The legacy guard only runs on
/// Windows; the platform comes in as a parameter.
pub fn contains_vulnerable_unc_path(path_or_command: &str, platform_windows: bool) -> bool {
    // Only check on Windows platform
    if !platform_windows {
        return false;
    }

    // 1. General UNC paths with backslashes: \\server, \\server\share, ...
    if cached_regex(r"(?i)\\\\[^\s\\/]+(?:@(?:\d+|ssl))?(?:[\\/]|$|\s)").is_match(path_or_command) {
        return true;
    }

    // 2. Forward-slash UNC paths, excluding URLs (`(?<!:)` lookbehind).
    if contains_forward_slash_unc(path_or_command) {
        return true;
    }

    // 3. Mixed-separator UNC paths (forward slash + backslashes).
    if cached_regex(r"/\\{2,}[^\s\\/]").is_match(path_or_command) {
        return true;
    }

    // 4. Mixed-separator UNC paths (backslashes + forward slash).
    if cached_regex(r"\\{2,}\/[^\s\\/]").is_match(path_or_command) {
        return true;
    }

    // 5. WebDAV SSL/port patterns.
    if cached_regex(r"(?i)@SSL@\d+").is_match(path_or_command) {
        return true;
    }
    if cached_regex(r"(?i)@\d+@SSL").is_match(path_or_command) {
        return true;
    }

    // 6. DavWWWRoot marker (Windows WebDAV redirector).
    if cached_regex("(?i)DavWWWRoot").is_match(path_or_command) {
        return true;
    }

    // 7. UNC paths with IPv4 addresses (defense-in-depth).
    for pattern in [
        r"^\\\\(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})[\\/]",
        r"^\/\/(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})[\\/]",
    ] {
        if cached_regex(pattern).is_match(path_or_command) {
            return true;
        }
    }

    // 8. UNC paths with bracketed IPv6 addresses (defense-in-depth).
    for pattern in [
        r"^\\\\(\[[\da-fA-F:]+\])[\\/]",
        r"^\/\/(\[[\da-fA-F:]+\])[\\/]",
    ] {
        if cached_regex(pattern).is_match(path_or_command) {
            return true;
        }
    }

    false
}

/// `/(?<!:)\/\/[^\s\\/]+(?:@(?:\d+|ssl))?(?:[\\/]|$|\s)/i` — the lookbehind is
/// not supported by the regex crate, so it is checked by hand: a `//` that is
/// preceded by a non-colon character.
fn contains_forward_slash_unc(text: &str) -> bool {
    let bytes: Vec<char> = text.chars().collect();
    let re = cached_regex(r"(?i)^\/\/[^\s\\/]+(?:@(?:\d+|ssl))?(?:[\\/]|$|\s)");
    for start in 0..bytes.len() {
        if bytes[start] != '/' || bytes.get(start + 1) != Some(&'/') {
            continue;
        }
        if start > 0 && bytes[start - 1] == ':' {
            continue; // URL scheme — excluded by the lookbehind
        }
        let candidate: String = bytes[start..].iter().collect();
        if re.is_match(&candidate) {
            return true;
        }
    }
    false
}

// ============================================================================
// Shared git flag groups.
// ============================================================================

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GIT_REF_SELECTION_FLAGS: &[(&str, FlagArgType)] = &[
    ("--all", FlagArgType::None),
    ("--branches", FlagArgType::None),
    ("--tags", FlagArgType::None),
    ("--remotes", FlagArgType::None),
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GIT_DATE_FILTER_FLAGS: &[(&str, FlagArgType)] = &[
    ("--since", FlagArgType::Str),
    ("--after", FlagArgType::Str),
    ("--until", FlagArgType::Str),
    ("--before", FlagArgType::Str),
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GIT_LOG_DISPLAY_FLAGS: &[(&str, FlagArgType)] = &[
    ("--oneline", FlagArgType::None),
    ("--graph", FlagArgType::None),
    ("--decorate", FlagArgType::None),
    ("--no-decorate", FlagArgType::None),
    ("--date", FlagArgType::Str),
    ("--relative-date", FlagArgType::None),
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GIT_COUNT_FLAGS: &[(&str, FlagArgType)] = &[
    ("--max-count", FlagArgType::Number),
    ("-n", FlagArgType::Number),
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GIT_STAT_FLAGS: &[(&str, FlagArgType)] = &[
    ("--stat", FlagArgType::None),
    ("--numstat", FlagArgType::None),
    ("--shortstat", FlagArgType::None),
    ("--name-only", FlagArgType::None),
    ("--name-status", FlagArgType::None),
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GIT_COLOR_FLAGS: &[(&str, FlagArgType)] = &[
    ("--color", FlagArgType::None),
    ("--no-color", FlagArgType::None),
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GIT_PATCH_FLAGS: &[(&str, FlagArgType)] = &[
    ("--patch", FlagArgType::None),
    ("-p", FlagArgType::None),
    ("--no-patch", FlagArgType::None),
    ("--no-ext-diff", FlagArgType::None),
    ("-s", FlagArgType::None),
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GIT_AUTHOR_FILTER_FLAGS: &[(&str, FlagArgType)] = &[
    ("--author", FlagArgType::Str),
    ("--committer", FlagArgType::Str),
    ("--grep", FlagArgType::Str),
];

/// `SAFE_TARGET_COMMANDS_FOR_XARGS`.
const SAFE_TARGET_COMMANDS_FOR_XARGS: &[&str] = &["echo", "printf", "wc", "grep", "head", "tail"];

/// `NON_CREATING_WRITE_COMMANDS`.
const NON_CREATING_WRITE_COMMANDS: &[&str] = &["rm", "rmdir", "sed"];

/// `GIT_INTERNAL_PATTERNS`.
fn is_git_internal_path(path: &str) -> bool {
    // Normalize path by removing a leading `./` or `/`.
    let normalized = match path.strip_prefix("./") {
        Some(rest) => rest,
        None => match path.strip_prefix('/') {
            Some(rest) => rest,
            None => path,
        },
    };
    let checks: [(&str, bool); 4] = [
        ("HEAD", false),   // ^HEAD$
        ("objects", true), // ^objects(?:\/|$)
        ("refs", true),    // ^refs(?:\/|$)
        ("hooks", true),   // ^hooks(?:\/|$)
    ];
    checks.iter().any(|(prefix, allow_slash)| {
        if *allow_slash {
            normalized == *prefix || normalized.starts_with(&format!("{prefix}/"))
        } else {
            normalized == *prefix
        }
    })
}

/// `git reflog` callback — blocks known write-capable subcommands.
fn git_reflog_dangerous(_raw: &str, args: &[String]) -> bool {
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

/// `git remote show` callback — exactly one alphanumeric remote name.
fn git_remote_show_dangerous(_raw: &str, args: &[String]) -> bool {
    let positional: Vec<&String> = args.iter().filter(|a| *a != "-n").collect();
    if positional.len() != 1 {
        return true;
    }
    let name = positional[0];
    // `return !/^[a-zA-Z0-9_-]+$/.test(positional[0])`
    !(!name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

/// `git remote` callback — only bare `git remote` or `-v/--verbose`.
fn git_remote_dangerous(_raw: &str, args: &[String]) -> bool {
    args.iter().any(|a| a != "-v" && a != "--verbose")
}

/// `git tag` callback — a bare positional without `-l/--list` creates a tag.
fn git_tag_dangerous(_raw: &str, args: &[String]) -> bool {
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

/// `git branch` callback — a bare positional without `-l/--list` or an
/// optional-arg filter flag creates a branch.
fn git_branch_dangerous(_raw: &str, args: &[String]) -> bool {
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
                last_flag = token.split('=').next().unwrap_or("").to_string();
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
fn gh_dangerous(_raw: &str, args: &[String]) -> bool {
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

/// Compact constructor for the declarative flag maps.
macro_rules! flags_cfg {
    ( $( $flag:literal : $ty:ident ),* $(,)? ) => {
        CommandConfig::flags(vec![ $( ($flag, FlagArgType::$ty) ),* ])
    };
}

/// `GIT_READ_ONLY_COMMANDS` — complete map of all git subcommands, in the
/// legacy insertion order.
fn git_read_only_commands() -> Vec<(&'static str, CommandConfig)> {
    vec![
        (
            "git diff",
            flags_cfg![
                // GIT_STAT_FLAGS
                "--stat": None,
                "--numstat": None,
                "--shortstat": None,
                "--name-only": None,
                "--name-status": None,
                // GIT_COLOR_FLAGS
                "--color": None,
                "--no-color": None,
                // Display and comparison flags
                "--dirstat": None,
                "--summary": None,
                "--patch-with-stat": None,
                "--word-diff": None,
                "--word-diff-regex": Str,
                "--color-words": None,
                "--no-renames": None,
                "--no-ext-diff": None,
                "--check": None,
                "--ws-error-highlight": Str,
                "--full-index": None,
                "--binary": None,
                "--abbrev": Number,
                "--break-rewrites": None,
                "--find-renames": None,
                "--find-copies": None,
                "--find-copies-harder": None,
                "--irreversible-delete": None,
                "--diff-algorithm": Str,
                "--histogram": None,
                "--patience": None,
                "--minimal": None,
                "--ignore-space-at-eol": None,
                "--ignore-space-change": None,
                "--ignore-all-space": None,
                "--ignore-blank-lines": None,
                "--inter-hunk-context": Number,
                "--function-context": None,
                "--exit-code": None,
                "--quiet": None,
                "--cached": None,
                "--staged": None,
                "--pickaxe-regex": None,
                "--pickaxe-all": None,
                "--no-index": None,
                "--relative": Str,
                // Diff filtering
                "--diff-filter": Str,
                // Short flags
                "-p": None,
                "-u": None,
                "-s": None,
                "-M": None,
                "-C": None,
                "-B": None,
                "-D": None,
                "-l": None,
                // SECURITY: -S/-G/-O take REQUIRED string arguments.
                "-S": Str,
                "-G": Str,
                "-O": Str,
                "-R": None,
            ],
        ),
        (
            "git log",
            flags_cfg![
                // GIT_LOG_DISPLAY_FLAGS
                "--oneline": None,
                "--graph": None,
                "--decorate": None,
                "--no-decorate": None,
                "--date": Str,
                "--relative-date": None,
                // GIT_REF_SELECTION_FLAGS
                "--all": None,
                "--branches": None,
                "--tags": None,
                "--remotes": None,
                // GIT_DATE_FILTER_FLAGS
                "--since": Str,
                "--after": Str,
                "--until": Str,
                "--before": Str,
                // GIT_COUNT_FLAGS
                "--max-count": Number,
                "-n": Number,
                // GIT_STAT_FLAGS
                "--stat": None,
                "--numstat": None,
                "--shortstat": None,
                "--name-only": None,
                "--name-status": None,
                // GIT_COLOR_FLAGS
                "--color": None,
                "--no-color": None,
                // GIT_PATCH_FLAGS
                "--patch": None,
                "-p": None,
                "--no-patch": None,
                "--no-ext-diff": None,
                "-s": None,
                // GIT_AUTHOR_FILTER_FLAGS
                "--author": Str,
                "--committer": Str,
                "--grep": Str,
                // Additional display flags
                "--abbrev-commit": None,
                "--full-history": None,
                "--dense": None,
                "--sparse": None,
                "--simplify-merges": None,
                "--ancestry-path": None,
                "--source": None,
                "--first-parent": None,
                "--merges": None,
                "--no-merges": None,
                "--reverse": None,
                "--walk-reflogs": None,
                "--skip": Number,
                "--max-age": Number,
                "--min-age": Number,
                "--no-min-parents": None,
                "--no-max-parents": None,
                "--follow": None,
                // Commit traversal flags
                "--no-walk": None,
                "--left-right": None,
                "--cherry-mark": None,
                "--cherry-pick": None,
                "--boundary": None,
                // Ordering flags
                "--topo-order": None,
                "--date-order": None,
                "--author-date-order": None,
                // Format control
                "--pretty": Str,
                "--format": Str,
                // Diff filtering
                "--diff-filter": Str,
                // Pickaxe search
                "-S": Str,
                "-G": Str,
                "--pickaxe-regex": None,
                "--pickaxe-all": None,
            ],
        ),
        (
            "git show",
            flags_cfg![
                // GIT_LOG_DISPLAY_FLAGS
                "--oneline": None,
                "--graph": None,
                "--decorate": None,
                "--no-decorate": None,
                "--date": Str,
                "--relative-date": None,
                // GIT_STAT_FLAGS
                "--stat": None,
                "--numstat": None,
                "--shortstat": None,
                "--name-only": None,
                "--name-status": None,
                // GIT_COLOR_FLAGS
                "--color": None,
                "--no-color": None,
                // GIT_PATCH_FLAGS
                "--patch": None,
                "-p": None,
                "--no-patch": None,
                "--no-ext-diff": None,
                "-s": None,
                // Additional display flags
                "--abbrev-commit": None,
                "--word-diff": None,
                "--word-diff-regex": Str,
                "--color-words": None,
                "--pretty": Str,
                "--format": Str,
                "--first-parent": None,
                "--raw": None,
                // Diff filtering
                "--diff-filter": Str,
                // Short flags
                "-m": None,
                "--quiet": None,
            ],
        ),
        (
            "git shortlog",
            flags_cfg![
                "--all": None,
                "--branches": None,
                "--tags": None,
                "--remotes": None,
                "--since": Str,
                "--after": Str,
                "--until": Str,
                "--before": Str,
                // Summary options
                "-s": None,
                "--summary": None,
                "-n": None,
                "--numbered": None,
                "-e": None,
                "--email": None,
                "-c": None,
                "--committer": None,
                // Grouping
                "--group": Str,
                // Formatting
                "--format": Str,
                // Filtering
                "--no-merges": None,
                "--author": Str,
            ],
        ),
        (
            "git reflog",
            CommandConfig::with_callback(
                flags_cfg![
                    "--oneline": None,
                    "--graph": None,
                    "--decorate": None,
                    "--no-decorate": None,
                    "--date": Str,
                    "--relative-date": None,
                    "--all": None,
                    "--branches": None,
                    "--tags": None,
                    "--remotes": None,
                    "--since": Str,
                    "--after": Str,
                    "--until": Str,
                    "--before": Str,
                    "--max-count": Number,
                    "-n": Number,
                    "--author": Str,
                    "--committer": Str,
                    "--grep": Str,
                ]
                .safe_flags,
                git_reflog_dangerous,
            ),
        ),
        (
            "git stash list",
            flags_cfg![
                "--oneline": None,
                "--graph": None,
                "--decorate": None,
                "--no-decorate": None,
                "--date": Str,
                "--relative-date": None,
                "--all": None,
                "--branches": None,
                "--tags": None,
                "--remotes": None,
                "--max-count": Number,
                "-n": Number,
            ],
        ),
        (
            "git ls-remote",
            flags_cfg![
                // Branch/tag filtering flags
                "--branches": None,
                "-b": None,
                "--tags": None,
                "-t": None,
                "--heads": None,
                "-h": None,
                "--refs": None,
                // Output control flags
                "--quiet": None,
                "-q": None,
                "--exit-code": None,
                "--get-url": None,
                "--symref": None,
                // Sorting flags
                "--sort": Str,
            ],
        ),
        (
            "git status",
            flags_cfg![
                // Output format flags
                "--short": None,
                "-s": None,
                "--branch": None,
                "-b": None,
                "--porcelain": None,
                "--long": None,
                "--verbose": None,
                "-v": None,
                // Untracked files handling
                "--untracked-files": Str,
                "-u": Str,
                // Ignore options
                "--ignored": None,
                "--ignore-submodules": Str,
                // Column display
                "--column": None,
                "--no-column": None,
                // Ahead/behind info
                "--ahead-behind": None,
                "--no-ahead-behind": None,
                // Rename detection
                "--renames": None,
                "--no-renames": None,
                "--find-renames": Str,
                "-M": Str,
            ],
        ),
        (
            "git blame",
            flags_cfg![
                // GIT_COLOR_FLAGS
                "--color": None,
                "--no-color": None,
                // Line range
                "-L": Str,
                // Output format
                "--porcelain": None,
                "-p": None,
                "--line-porcelain": None,
                "--incremental": None,
                "--root": None,
                "--show-stats": None,
                "--show-name": None,
                "--show-number": None,
                "-n": None,
                "--show-email": None,
                "-e": None,
                "-f": None,
                // Date formatting
                "--date": Str,
                // Ignore whitespace
                "-w": None,
                // Ignore revisions
                "--ignore-rev": Str,
                "--ignore-revs-file": Str,
                // Move/copy detection
                "-M": None,
                "-C": None,
                "--score-debug": None,
                // Abbreviation
                "--abbrev": Number,
                // Other options
                "-s": None,
                "-l": None,
                "-t": None,
            ],
        ),
        (
            "git ls-files",
            flags_cfg![
                // File selection
                "--cached": None,
                "-c": None,
                "--deleted": None,
                "-d": None,
                "--modified": None,
                "-m": None,
                "--others": None,
                "-o": None,
                "--ignored": None,
                "-i": None,
                "--stage": None,
                "-s": None,
                "--killed": None,
                "-k": None,
                "--unmerged": None,
                "-u": None,
                // Output format
                "--directory": None,
                "--no-empty-directory": None,
                "--eol": None,
                "--full-name": None,
                "--abbrev": Number,
                "--debug": None,
                "-z": None,
                "-t": None,
                "-v": None,
                "-f": None,
                // Exclude patterns
                "--exclude": Str,
                "-x": Str,
                "--exclude-from": Str,
                "-X": Str,
                "--exclude-per-directory": Str,
                "--exclude-standard": None,
                // Error handling
                "--error-unmatch": None,
                // Recursion
                "--recurse-submodules": None,
            ],
        ),
        (
            "git config --get",
            flags_cfg![
                "--local": None,
                "--global": None,
                "--system": None,
                "--worktree": None,
                "--default": Str,
                "--type": Str,
                "--bool": None,
                "--int": None,
                "--bool-or-int": None,
                "--path": None,
                "--expiry-date": None,
                "-z": None,
                "--null": None,
                "--name-only": None,
                "--show-origin": None,
                "--show-scope": None,
            ],
        ),
        (
            "git remote show",
            CommandConfig::with_callback(
                flags_cfg!["-n": None].safe_flags,
                git_remote_show_dangerous,
            ),
        ),
        (
            "git remote",
            CommandConfig::with_callback(
                flags_cfg![
                    "-v": None,
                    "--verbose": None,
                ]
                .safe_flags,
                git_remote_dangerous,
            ),
        ),
        (
            "git merge-base",
            flags_cfg![
                "--is-ancestor": None,
                "--fork-point": None,
                "--octopus": None,
                "--independent": None,
                "--all": None,
            ],
        ),
        (
            "git rev-parse",
            flags_cfg![
                "--verify": None,
                "--short": Str,
                "--abbrev-ref": None,
                "--symbolic": None,
                "--symbolic-full-name": None,
                "--show-toplevel": None,
                "--show-cdup": None,
                "--show-prefix": None,
                "--git-dir": None,
                "--git-common-dir": None,
                "--absolute-git-dir": None,
                "--show-superproject-working-tree": None,
                "--is-inside-work-tree": None,
                "--is-inside-git-dir": None,
                "--is-bare-repository": None,
                "--is-shallow-repository": None,
                "--is-shallow-update": None,
                "--path-prefix": None,
            ],
        ),
        (
            "git rev-list",
            flags_cfg![
                "--all": None,
                "--branches": None,
                "--tags": None,
                "--remotes": None,
                "--since": Str,
                "--after": Str,
                "--until": Str,
                "--before": Str,
                "--max-count": Number,
                "-n": Number,
                "--author": Str,
                "--committer": Str,
                "--grep": Str,
                // Counting
                "--count": None,
                // Traversal control
                "--reverse": None,
                "--first-parent": None,
                "--ancestry-path": None,
                "--merges": None,
                "--no-merges": None,
                "--min-parents": Number,
                "--max-parents": Number,
                "--no-min-parents": None,
                "--no-max-parents": None,
                "--skip": Number,
                "--max-age": Number,
                "--min-age": Number,
                "--walk-reflogs": None,
                // Output formatting
                "--oneline": None,
                "--abbrev-commit": None,
                "--pretty": Str,
                "--format": Str,
                "--abbrev": Number,
                "--full-history": None,
                "--dense": None,
                "--sparse": None,
                "--source": None,
                "--graph": None,
            ],
        ),
        (
            "git describe",
            flags_cfg![
                "--tags": None,
                "--match": Str,
                "--exclude": Str,
                "--long": None,
                "--abbrev": Number,
                "--always": None,
                "--contains": None,
                "--first-match": None,
                "--exact-match": None,
                "--candidates": Number,
                "--dirty": None,
                "--broken": None,
            ],
        ),
        (
            "git cat-file",
            flags_cfg![
                "-t": None,
                "-s": None,
                "-p": None,
                "-e": None,
                "--batch-check": None,
                "--allow-undetermined-type": None,
            ],
        ),
        (
            "git for-each-ref",
            flags_cfg![
                "--format": Str,
                "--sort": Str,
                "--count": Number,
                "--contains": Str,
                "--no-contains": Str,
                "--merged": Str,
                "--no-merged": Str,
                "--points-at": Str,
            ],
        ),
        (
            "git grep",
            flags_cfg![
                // Pattern matching modes
                "-e": Str,
                "-E": None,
                "--extended-regexp": None,
                "-G": None,
                "--basic-regexp": None,
                "-F": None,
                "--fixed-strings": None,
                "-P": None,
                "--perl-regexp": None,
                // Match control
                "-i": None,
                "--ignore-case": None,
                "-v": None,
                "--invert-match": None,
                "-w": None,
                "--word-regexp": None,
                // Output control
                "-n": None,
                "--line-number": None,
                "-c": None,
                "--count": None,
                "-l": None,
                "--files-with-matches": None,
                "-L": None,
                "--files-without-match": None,
                "-h": None,
                "-H": None,
                "--heading": None,
                "--break": None,
                "--full-name": None,
                "--color": None,
                "--no-color": None,
                "-o": None,
                "--only-matching": None,
                // Context
                "-A": Number,
                "--after-context": Number,
                "-B": Number,
                "--before-context": Number,
                "-C": Number,
                "--context": Number,
                // Boolean operators for multi-pattern
                "--and": None,
                "--or": None,
                "--not": None,
                // Scope control
                "--max-depth": Number,
                "--untracked": None,
                "--no-index": None,
                "--recurse-submodules": None,
                "--cached": None,
                // Threads
                "--threads": Number,
                // Quiet
                "-q": None,
                "--quiet": None,
            ],
        ),
        (
            "git stash show",
            flags_cfg![
                "--stat": None,
                "--numstat": None,
                "--shortstat": None,
                "--name-only": None,
                "--name-status": None,
                "--color": None,
                "--no-color": None,
                "--patch": None,
                "-p": None,
                "--no-patch": None,
                "--no-ext-diff": None,
                "-s": None,
                // Diff options
                "--word-diff": None,
                "--word-diff-regex": Str,
                "--diff-filter": Str,
                "--abbrev": Number,
            ],
        ),
        (
            "git worktree list",
            flags_cfg![
                "--porcelain": None,
                "-v": None,
                "--verbose": None,
                "--expire": Str,
            ],
        ),
        (
            "git tag",
            CommandConfig::with_callback(
                flags_cfg![
                    // List mode flags
                    "-l": None,
                    "--list": None,
                    "-n": Number,
                    "--contains": Str,
                    "--no-contains": Str,
                    "--merged": Str,
                    "--no-merged": Str,
                    "--sort": Str,
                    "--format": Str,
                    "--points-at": Str,
                    "--column": None,
                    "--no-column": None,
                    "-i": None,
                    "--ignore-case": None,
                ]
                .safe_flags,
                git_tag_dangerous,
            ),
        ),
        (
            "git branch",
            CommandConfig::with_callback(
                flags_cfg![
                    // List mode flags
                    "-l": None,
                    "--list": None,
                    "-a": None,
                    "--all": None,
                    "-r": None,
                    "--remotes": None,
                    "-v": None,
                    "-vv": None,
                    "--verbose": None,
                    // Display options
                    "--color": None,
                    "--no-color": None,
                    "--column": None,
                    "--no-column": None,
                    // SECURITY: --abbrev stays 'number'; the detached form is
                    // caught by the callback.
                    "--abbrev": Number,
                    "--no-abbrev": None,
                    // Filtering
                    "--contains": Str,
                    "--no-contains": Str,
                    "--merged": None,
                    "--no-merged": None,
                    "--points-at": Str,
                    // Sorting
                    "--sort": Str,
                    // Show current
                    "--show-current": None,
                    "-i": None,
                    "--ignore-case": None,
                ]
                .safe_flags,
                git_branch_dangerous,
            ),
        ),
    ]
}

/// `sed` callback — anything the sed allowlist rejects is dangerous.
fn sed_dangerous(raw: &str, _args: &[String]) -> bool {
    !sed_command_is_allowed_by_allowlist(raw, false)
}

/// `ps` callback — block the BSD-style `e` modifier (shows environment).
fn ps_dangerous(_raw: &str, args: &[String]) -> bool {
    let re = cached_regex(r"^[a-zA-Z]*e[a-zA-Z]*$");
    args.iter().any(|a| !a.starts_with('-') && re.is_match(a))
}

/// `date` callback — positional arguments must be `+`-prefixed format strings.
fn date_dangerous(_raw: &str, args: &[String]) -> bool {
    const FLAGS_WITH_ARGS: &[&str] = &[
        "-d",
        "--date",
        "-r",
        "--reference",
        "--iso-8601",
        "--rfc-3339",
    ];
    let mut i = 0;
    while i < args.len() {
        let token = &args[i];
        if token.starts_with("--") && token.contains('=') {
            // Long flag with =value, already consumed
            i += 1;
        } else if token.starts_with('-') {
            if FLAGS_WITH_ARGS.contains(&token.as_str()) {
                i += 2; // Skip flag and its argument
            } else {
                i += 1; // Just skip the flag
            }
        } else {
            // Positional argument - must start with + for format strings
            if !token.starts_with('+') {
                return true; // Dangerous
            }
            i += 1;
        }
    }
    false
}

/// `lsof` callback — `+m` creates a mount supplement file (writes to disk).
fn lsof_dangerous(_raw: &str, args: &[String]) -> bool {
    args.iter().any(|a| a == "+m" || a.starts_with("+m"))
}

/// `tput` callback — capabilities that modify terminal state are dangerous.
fn tput_dangerous(_raw: &str, args: &[String]) -> bool {
    const DANGEROUS_CAPABILITIES: &[&str] = &[
        "init", "reset", "rs1", "rs2", "rs3", "is1", "is2", "is3", "iprog", "if", "rf", "clear",
        "flash", "mc0", "mc4", "mc5", "mc5i", "mc5p", "pfkey", "pfloc", "pfx", "pfxl", "smcup",
        "rmcup",
    ];
    let mut i = 0;
    let mut after_double_dash = false;
    while i < args.len() {
        let token = &args[i];
        if token == "--" {
            after_double_dash = true;
            i += 1;
        } else if !after_double_dash && token.starts_with('-') {
            // Defense-in-depth: block -S even if it passed validateFlags.
            if token == "-S" {
                return true;
            }
            if !token.starts_with("--") && token.chars().count() > 2 && token.contains('S') {
                return true;
            }
            if token == "-T" {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            if DANGEROUS_CAPABILITIES.contains(&token.as_str()) {
                return true;
            }
            i += 1;
        }
    }
    false
}

/// `pyright` callback — `--watch`/`-w` keeps a long-lived writer process.
fn pyright_dangerous(_raw: &str, args: &[String]) -> bool {
    args.iter().any(|t| t == "--watch" || t == "-w")
}

/// The non-git, non-gh entries of `COMMAND_ALLOWLIST`, in legacy order.
fn builtin_command_allowlist(platform_windows: bool) -> Vec<(&'static str, CommandConfig)> {
    let mut entries: Vec<(&'static str, CommandConfig)> = Vec::new();

    // On Windows, xargs can be used as a data-to-code bridge: remove it.
    if !platform_windows {
        entries.push((
            "xargs",
            flags_cfg![
                "-I": Braces,
                "-n": Number,
                "-P": Number,
                "-L": Number,
                "-s": Number,
                "-E": Eof,
                "-0": None,
                "-t": None,
                "-r": None,
                "-x": None,
                "-d": Char,
            ],
        ));
    }

    entries.extend(git_read_only_commands());

    entries.push((
        "file",
        flags_cfg![
            // Output format flags
            "--brief": None,
            "-b": None,
            "--mime": None,
            "-i": None,
            "--mime-type": None,
            "--mime-encoding": None,
            "--apple": None,
            // Behavior flags
            "--check-encoding": None,
            "-c": None,
            "--exclude": Str,
            "--exclude-quiet": Str,
            "--print0": None,
            "-0": None,
            "-f": Str,
            "-F": Str,
            "--separator": Str,
            "--help": None,
            "--version": None,
            "-v": None,
            // Following/dereferencing
            "--no-dereference": None,
            "-h": None,
            "--dereference": None,
            "-L": None,
            // Magic file options
            "--magic-file": Str,
            "-m": Str,
            // Other safe options
            "--keep-going": None,
            "-k": None,
            "--list": None,
            "-l": None,
            "--no-buffer": None,
            "-n": None,
            "--preserve-date": None,
            "-p": None,
            "--raw": None,
            "-r": None,
            "-s": None,
            "--special-files": None,
            // Uncompress flag for archives
            "--uncompress": None,
            "-z": None,
        ],
    ));

    entries.push((
        "sed",
        CommandConfig {
            additional_command_is_dangerous_callback: Some(sed_dangerous),
            ..flags_cfg![
                // Expression flags
                "--expression": Str,
                "-e": Str,
                // Output control
                "--quiet": None,
                "--silent": None,
                "-n": None,
                // Extended regex
                "--regexp-extended": None,
                "-r": None,
                "--posix": None,
                "-E": None,
                // Line handling
                "--line-length": Number,
                "-l": Number,
                "--zero-terminated": None,
                "-z": None,
                "--separate": None,
                "-s": None,
                "--unbuffered": None,
                "-u": None,
                // Debugging/help
                "--debug": None,
                "--help": None,
                "--version": None,
            ]
        },
    ));

    entries.push((
        "sort",
        flags_cfg![
            "--ignore-leading-blanks": None,
            "-b": None,
            "--dictionary-order": None,
            "-d": None,
            "--ignore-case": None,
            "-f": None,
            "--general-numeric-sort": None,
            "-g": None,
            "--human-numeric-sort": None,
            "-h": None,
            "--ignore-nonprinting": None,
            "-i": None,
            "--month-sort": None,
            "-M": None,
            "--numeric-sort": None,
            "-n": None,
            "--random-sort": None,
            "-R": None,
            "--reverse": None,
            "-r": None,
            "--sort": Str,
            "--stable": None,
            "-s": None,
            "--unique": None,
            "-u": None,
            "--version-sort": None,
            "-V": None,
            "--zero-terminated": None,
            "-z": None,
            "--key": Str,
            "-k": Str,
            "--field-separator": Str,
            "-t": Str,
            "--check": None,
            "-c": None,
            "--check-char-order": None,
            "-C": None,
            "--merge": None,
            "-m": None,
            "--buffer-size": Str,
            "-S": Str,
            "--parallel": Number,
            "--batch-size": Number,
            "--help": None,
            "--version": None,
        ],
    ));

    entries.push((
        "man",
        flags_cfg![
            "-a": None,
            "--all": None,
            "-d": None,
            "-f": None,
            "--whatis": None,
            "-h": None,
            "-k": None,
            "--apropos": None,
            "-l": Str,
            "-w": None,
            "-S": Str,
            "-s": Str,
        ],
    ));

    // help command — only bash builtin help flags, so that an aliased `help`
    // (oh-my-zsh common-aliases) cannot reach man's -P (arbitrary execution).
    entries.push((
        "help",
        flags_cfg![
            "-d": None,
            "-m": None,
            "-s": None,
        ],
    ));

    entries.push((
        "netstat",
        flags_cfg![
            "-a": None,
            "-L": None,
            "-l": None,
            "-n": None,
            "-f": Str,
            "-g": None,
            "-i": None,
            "-I": Str,
            "-s": None,
            "-r": None,
            "-m": None,
            "-v": None,
        ],
    ));

    entries.push((
        "ps",
        CommandConfig {
            additional_command_is_dangerous_callback: Some(ps_dangerous),
            ..flags_cfg![
                "-e": None,
                "-A": None,
                "-a": None,
                "-d": None,
                "-N": None,
                "--deselect": None,
                "-f": None,
                "-F": None,
                "-l": None,
                "-j": None,
                "-y": None,
                "-w": None,
                "-ww": None,
                "--width": Number,
                "-c": None,
                "-H": None,
                "--forest": None,
                "--headers": None,
                "--no-headers": None,
                "-n": Str,
                "--sort": Str,
                "-L": None,
                "-T": None,
                "-m": None,
                "-C": Str,
                "-G": Str,
                "-g": Str,
                "-p": Str,
                "--pid": Str,
                "-q": Str,
                "--quick-pid": Str,
                "-s": Str,
                "--sid": Str,
                "-t": Str,
                "--tty": Str,
                "-U": Str,
                "-u": Str,
                "--user": Str,
                "--help": None,
                "--info": None,
                "-V": None,
                "--version": None,
            ]
        },
    ));

    entries.push((
        "base64",
        CommandConfig {
            respects_double_dash: false,
            ..flags_cfg![
                "-d": None,
                "-D": None,
                "--decode": None,
                "-b": Number,
                "--break": Number,
                "-w": Number,
                "--wrap": Number,
                "-i": Str,
                "--input": Str,
                "--ignore-garbage": None,
                "-h": None,
                "--help": None,
                "--version": None,
            ]
        },
    ));

    entries.push((
        "grep",
        flags_cfg![
            // Pattern flags
            "-e": Str,
            "--regexp": Str,
            "-f": Str,
            "--file": Str,
            "-F": None,
            "--fixed-strings": None,
            "-G": None,
            "--basic-regexp": None,
            "-E": None,
            "--extended-regexp": None,
            "-P": None,
            "--perl-regexp": None,
            // Matching control
            "-i": None,
            "--ignore-case": None,
            "--no-ignore-case": None,
            "-v": None,
            "--invert-match": None,
            "-w": None,
            "--word-regexp": None,
            "-x": None,
            "--line-regexp": None,
            // Output control
            "-c": None,
            "--count": None,
            "--color": Str,
            "--colour": Str,
            "-L": None,
            "--files-without-match": None,
            "-l": None,
            "--files-with-matches": None,
            "-m": Number,
            "--max-count": Number,
            "-o": None,
            "--only-matching": None,
            "-q": None,
            "--quiet": None,
            "--silent": None,
            "-s": None,
            "--no-messages": None,
            // Output line prefix
            "-b": None,
            "--byte-offset": None,
            "-H": None,
            "--with-filename": None,
            "-h": None,
            "--no-filename": None,
            "--label": Str,
            "-n": None,
            "--line-number": None,
            "-T": None,
            "--initial-tab": None,
            "-u": None,
            "--unix-byte-offsets": None,
            "-Z": None,
            "--null": None,
            "-z": None,
            "--null-data": None,
            // Context control
            "-A": Number,
            "--after-context": Number,
            "-B": Number,
            "--before-context": Number,
            "-C": Number,
            "--context": Number,
            "--group-separator": Str,
            "--no-group-separator": None,
            // File and directory selection
            "-a": None,
            "--text": None,
            "--binary-files": Str,
            "-D": Str,
            "--devices": Str,
            "-d": Str,
            "--directories": Str,
            "--exclude": Str,
            "--exclude-from": Str,
            "--exclude-dir": Str,
            "--include": Str,
            "-r": None,
            "--recursive": None,
            "-R": None,
            "--dereference-recursive": None,
            // Other options
            "--line-buffered": None,
            "-U": None,
            "--binary": None,
            // Help and version
            "--help": None,
            "-V": None,
            "--version": None,
        ],
    ));

    entries.push((
        "rg",
        flags_cfg![
            // Pattern flags
            "-e": Str,
            "--regexp": Str,
            "-f": Str,
            // Common search options
            "-i": None,
            "--ignore-case": None,
            "-S": None,
            "--smart-case": None,
            "-F": None,
            "--fixed-strings": None,
            "-w": None,
            "--word-regexp": None,
            "-v": None,
            "--invert-match": None,
            // Output options
            "-c": None,
            "--count": None,
            "-l": None,
            "--files-with-matches": None,
            "--files-without-match": None,
            "-n": None,
            "--line-number": None,
            "-o": None,
            "--only-matching": None,
            "-A": Number,
            "--after-context": Number,
            "-B": Number,
            "--before-context": Number,
            "-C": Number,
            "--context": Number,
            "-H": None,
            "-h": None,
            "--heading": None,
            "--no-heading": None,
            "-q": None,
            "--quiet": None,
            "--column": None,
            // File filtering
            "-g": Str,
            "--glob": Str,
            "-t": Str,
            "--type": Str,
            "-T": Str,
            "--type-not": Str,
            "--type-list": None,
            "--hidden": None,
            "--no-ignore": None,
            "-u": None,
            // Common options
            "-m": Number,
            "--max-count": Number,
            "-d": Number,
            "--max-depth": Number,
            "-a": None,
            "--text": None,
            "-z": None,
            "-L": None,
            "--follow": None,
            // Display options
            "--color": Str,
            "--json": None,
            "--stats": None,
            // Help and version
            "--help": None,
            "--version": None,
            "--debug": None,
            // Special argument separator
            "--": None,
        ],
    ));

    for (name, label) in [
        ("sha256sum", "SHA-256"),
        ("sha1sum", "SHA-1"),
        ("md5sum", "MD5"),
    ] {
        let _ = label;
        entries.push((
            name,
            flags_cfg![
                // Mode flags
                "-b": None,
                "--binary": None,
                "-t": None,
                "--text": None,
                // Check/verify flags
                "-c": None,
                "--check": None,
                "--ignore-missing": None,
                "--quiet": None,
                "--status": None,
                "--strict": None,
                "-w": None,
                "--warn": None,
                // Output format flags
                "--tag": None,
                "-z": None,
                "--zero": None,
                // Help and version
                "--help": None,
                "--version": None,
            ],
        ));
    }

    entries.push((
        "tree",
        flags_cfg![
            // Listing options
            "-a": None,
            "-d": None,
            "-l": None,
            "-f": None,
            "-x": None,
            "-L": Number,
            // SECURITY: -R removed (writes 00Tree.html files with -H).
            "-P": Str,
            "-I": Str,
            "--gitignore": None,
            "--gitfile": Str,
            "--ignore-case": None,
            "--matchdirs": None,
            "--metafirst": None,
            "--prune": None,
            "--info": None,
            "--infofile": Str,
            "--noreport": None,
            "--charset": Str,
            "--filelimit": Number,
            // File display options
            "-q": None,
            "-N": None,
            "-Q": None,
            "-p": None,
            "-u": None,
            "-g": None,
            "-s": None,
            "-h": None,
            "--si": None,
            "--du": None,
            "-D": None,
            "--timefmt": Str,
            "-F": None,
            "--inodes": None,
            "--device": None,
            // Sorting options
            "-v": None,
            "-t": None,
            "-c": None,
            "-U": None,
            "-r": None,
            "--dirsfirst": None,
            "--filesfirst": None,
            "--sort": Str,
            // Graphics/output options
            "-i": None,
            "-A": None,
            "-S": None,
            "-n": None,
            "-C": None,
            "-X": None,
            "-J": None,
            "-H": Str,
            "--nolinks": None,
            "--hintro": Str,
            "--houtro": Str,
            "-T": Str,
            "--hyperlink": None,
            "--scheme": Str,
            "--authority": Str,
            // Input options (read from file, not write)
            "--fromfile": None,
            "--fromtabfile": None,
            "--fflinks": None,
            // Help and version
            "--help": None,
            "--version": None,
        ],
    ));

    entries.push((
        "date",
        CommandConfig {
            additional_command_is_dangerous_callback: Some(date_dangerous),
            ..flags_cfg![
                // Display options (safe - don't modify system time)
                "-d": Str,
                "--date": Str,
                "-r": Str,
                "--reference": Str,
                "-u": None,
                "--utc": None,
                "--universal": None,
                // Output format options
                "-I": None,
                "--iso-8601": Str,
                "-R": None,
                "--rfc-email": None,
                "--rfc-3339": Str,
                // Debug/help
                "--debug": None,
                "--help": None,
                "--version": None,
            ]
        },
    ));

    entries.push((
        "hostname",
        CommandConfig {
            regex: Some(cached_regex(
                r"^hostname(?:\s+(?:-[a-zA-Z]|--[a-zA-Z-]+))*\s*$",
            )),
            ..flags_cfg![
                "-f": None,
                "--fqdn": None,
                "--long": None,
                "-s": None,
                "--short": None,
                "-i": None,
                "--ip-address": None,
                "-I": None,
                "--all-ip-addresses": None,
                "-a": None,
                "--alias": None,
                "-d": None,
                "--domain": None,
                "-A": None,
                "--all-fqdns": None,
                "-v": None,
                "--verbose": None,
                "-h": None,
                "--help": None,
                "-V": None,
                "--version": None,
            ]
        },
    ));

    entries.push((
        "info",
        flags_cfg![
            // Navigation/display options (safe)
            "-f": Str,
            "--file": Str,
            "-d": Str,
            "--directory": Str,
            "-n": Str,
            "--node": Str,
            "-a": None,
            "--all": None,
            "-k": Str,
            "--apropos": Str,
            "-w": None,
            "--where": None,
            "--location": None,
            "--show-options": None,
            "--vi-keys": None,
            "--subnodes": None,
            "-h": None,
            "--help": None,
            "--usage": None,
            "--version": None,
        ],
    ));

    entries.push((
        "lsof",
        CommandConfig {
            additional_command_is_dangerous_callback: Some(lsof_dangerous),
            ..flags_cfg![
                "-?": None,
                "-h": None,
                "-v": None,
                "-a": None,
                "-b": None,
                "-C": None,
                "-l": None,
                "-n": None,
                "-N": None,
                "-O": None,
                "-P": None,
                "-Q": None,
                "-R": None,
                "-t": None,
                "-U": None,
                "-V": None,
                "-X": None,
                "-H": None,
                "-E": None,
                "-F": None,
                "-g": None,
                "-i": None,
                "-K": None,
                "-L": None,
                "-o": None,
                "-r": None,
                "-s": None,
                "-S": None,
                "-T": None,
                "-x": None,
                "-A": Str,
                "-c": Str,
                "-d": Str,
                "-e": Str,
                "-k": Str,
                "-p": Str,
                "-u": Str,
                // OMITTED (writes to disk): -D
            ]
        },
    ));

    entries.push((
        "pgrep",
        flags_cfg![
            "-d": Str,
            "--delimiter": Str,
            "-l": None,
            "--list-name": None,
            "-a": None,
            "--list-full": None,
            "-v": None,
            "--inverse": None,
            "-w": None,
            "--lightweight": None,
            "-c": None,
            "--count": None,
            "-f": None,
            "--full": None,
            "-g": Str,
            "--pgroup": Str,
            "-G": Str,
            "--group": Str,
            "-i": None,
            "--ignore-case": None,
            "-n": None,
            "--newest": None,
            "-o": None,
            "--oldest": None,
            "-O": Str,
            "--older": Str,
            "-P": Str,
            "--parent": Str,
            "-s": Str,
            "--session": Str,
            "-t": Str,
            "--terminal": Str,
            "-u": Str,
            "--euid": Str,
            "-U": Str,
            "--uid": Str,
            "-x": None,
            "--exact": None,
            "-F": Str,
            "--pidfile": Str,
            "-L": None,
            "--logpidfile": None,
            "-r": Str,
            "--runstates": Str,
            "--ns": Str,
            "--nslist": Str,
            "--help": None,
            "-V": None,
            "--version": None,
        ],
    ));

    entries.push((
        "tput",
        CommandConfig {
            additional_command_is_dangerous_callback: Some(tput_dangerous),
            ..flags_cfg![
                "-T": Str,
                "-V": None,
                "-x": None,
                // SECURITY: -S (stdin capability names) deliberately excluded.
            ]
        },
    ));

    entries.push((
        "ss",
        flags_cfg![
            "-h": None,
            "--help": None,
            "-V": None,
            "--version": None,
            "-n": None,
            "--numeric": None,
            "-r": None,
            "--resolve": None,
            "-a": None,
            "--all": None,
            "-l": None,
            "--listening": None,
            "-o": None,
            "--options": None,
            "-e": None,
            "--extended": None,
            "-m": None,
            "--memory": None,
            "-p": None,
            "--processes": None,
            "-i": None,
            "--info": None,
            "-s": None,
            "--summary": None,
            "-4": None,
            "--ipv4": None,
            "-6": None,
            "--ipv6": None,
            "-0": None,
            "--packet": None,
            "-t": None,
            "--tcp": None,
            "-M": None,
            "--mptcp": None,
            "-S": None,
            "--sctp": None,
            "-u": None,
            "--udp": None,
            "-d": None,
            "--dccp": None,
            "-w": None,
            "--raw": None,
            "-x": None,
            "--unix": None,
            "--tipc": None,
            "--vsock": None,
            "-f": Str,
            "--family": Str,
            "-A": Str,
            "--query": Str,
            "--socket": Str,
            "-Z": None,
            "--context": None,
            "-z": None,
            "--contexts": None,
            "-b": None,
            "--bpf": None,
            "-E": None,
            "--events": None,
            "-H": None,
            "--no-header": None,
            "-O": None,
            "--oneline": None,
            "--tipcinfo": None,
            "--tos": None,
            "--cgroup": None,
            "--inet-sockopt": None,
            // SECURITY: -K/--kill, -D/--diag, -F/--filter excluded.
        ],
    ));

    for name in ["fd", "fdfind"] {
        entries.push((
            name,
            flags_cfg![
                // SECURITY: -x/--exec and -X/--exec-batch deliberately excluded.
                "-h": None,
                "--help": None,
                "-V": None,
                "--version": None,
                "-H": None,
                "--hidden": None,
                "-I": None,
                "--no-ignore": None,
                "--no-ignore-vcs": None,
                "--no-ignore-parent": None,
                "-s": None,
                "--case-sensitive": None,
                "-i": None,
                "--ignore-case": None,
                "-g": None,
                "--glob": None,
                "--regex": None,
                "-F": None,
                "--fixed-strings": None,
                "-a": None,
                "--absolute-path": None,
                // SECURITY: -l/--list-details EXCLUDED.
                "-L": None,
                "--follow": None,
                "-p": None,
                "--full-path": None,
                "-0": None,
                "--print0": None,
                "-d": Number,
                "--max-depth": Number,
                "--min-depth": Number,
                "--exact-depth": Number,
                "-t": Str,
                "--type": Str,
                "-e": Str,
                "--extension": Str,
                "-S": Str,
                "--size": Str,
                "--changed-within": Str,
                "--changed-before": Str,
                "-o": Str,
                "--owner": Str,
                "-E": Str,
                "--exclude": Str,
                "--ignore-file": Str,
                "-c": Str,
                "--color": Str,
                "-j": Number,
                "--threads": Number,
                "--max-buffer-time": Str,
                "--max-results": Number,
                "-1": None,
                "-q": None,
                "--quiet": None,
                "--show-errors": None,
                "--strip-cwd-prefix": None,
                "--one-file-system": None,
                "--prune": None,
                "--search-path": Str,
                "--base-directory": Str,
                "--path-separator": Str,
                "--batch-size": Number,
                "--no-require-git": None,
                "--hyperlink": Str,
                "--and": Str,
                "--format": Str,
            ],
        ));
    }

    entries.push((
        "pyright",
        CommandConfig {
            respects_double_dash: false, // pyright treats -- as a file path
            additional_command_is_dangerous_callback: Some(pyright_dangerous),
            ..flags_cfg![
                "--outputjson": None,
                "--project": Str,
                "-p": Str,
                "--pythonversion": Str,
                "--pythonplatform": Str,
                "--typeshedpath": Str,
                "--venvpath": Str,
                "--level": Str,
                "--stats": None,
                "--verbose": None,
                "--version": None,
                "--dependencies": None,
                "--warnings": None,
            ]
        },
    ));

    entries.push((
        "docker logs",
        flags_cfg![
            "--follow": None,
            "-f": None,
            "--tail": Str,
            "-n": Str,
            "--timestamps": None,
            "-t": None,
            "--since": Str,
            "--until": Str,
            "--details": None,
        ],
    ));

    entries.push((
        "docker inspect",
        flags_cfg![
            "--format": Str,
            "-f": Str,
            "--type": Str,
            "--size": None,
            "-s": None,
        ],
    ));

    entries
}

/// `GH_READ_ONLY_COMMANDS` — ant-only, network-dependent, in legacy order.
fn gh_read_only_commands() -> Vec<(&'static str, CommandConfig)> {
    let mut entries: Vec<(&'static str, CommandConfig)> = Vec::new();
    let mut push = |name: &'static str, flags: Vec<(&'static str, FlagArgType)>| {
        entries.push((name, CommandConfig::with_callback(flags, gh_dangerous)));
    };

    push(
        "gh pr view",
        vec![
            ("--json", FlagArgType::Str),
            ("--comments", FlagArgType::None),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh pr list",
        vec![
            ("--state", FlagArgType::Str),
            ("-s", FlagArgType::Str),
            ("--author", FlagArgType::Str),
            ("--assignee", FlagArgType::Str),
            ("--label", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--base", FlagArgType::Str),
            ("--head", FlagArgType::Str),
            ("--search", FlagArgType::Str),
            ("--json", FlagArgType::Str),
            ("--draft", FlagArgType::None),
            ("--app", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh pr diff",
        vec![
            ("--color", FlagArgType::Str),
            ("--name-only", FlagArgType::None),
            ("--patch", FlagArgType::None),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh pr checks",
        vec![
            ("--watch", FlagArgType::None),
            ("--required", FlagArgType::None),
            ("--fail-fast", FlagArgType::None),
            ("--json", FlagArgType::Str),
            ("--interval", FlagArgType::Number),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh issue view",
        vec![
            ("--json", FlagArgType::Str),
            ("--comments", FlagArgType::None),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh issue list",
        vec![
            ("--state", FlagArgType::Str),
            ("-s", FlagArgType::Str),
            ("--assignee", FlagArgType::Str),
            ("--author", FlagArgType::Str),
            ("--label", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--milestone", FlagArgType::Str),
            ("--search", FlagArgType::Str),
            ("--json", FlagArgType::Str),
            ("--app", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push("gh repo view", vec![("--json", FlagArgType::Str)]);
    push(
        "gh run list",
        vec![
            ("--branch", FlagArgType::Str),
            ("-b", FlagArgType::Str),
            ("--status", FlagArgType::Str),
            ("-s", FlagArgType::Str),
            ("--workflow", FlagArgType::Str),
            ("-w", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--json", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
            ("--event", FlagArgType::Str),
            ("-e", FlagArgType::Str),
            ("--user", FlagArgType::Str),
            ("-u", FlagArgType::Str),
            ("--created", FlagArgType::Str),
            ("--commit", FlagArgType::Str),
            ("-c", FlagArgType::Str),
        ],
    );
    push(
        "gh run view",
        vec![
            ("--log", FlagArgType::None),
            ("--log-failed", FlagArgType::None),
            ("--exit-status", FlagArgType::None),
            ("--verbose", FlagArgType::None),
            ("-v", FlagArgType::None),
            ("--json", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
            ("--job", FlagArgType::Str),
            ("-j", FlagArgType::Str),
            ("--attempt", FlagArgType::Number),
            ("-a", FlagArgType::Number),
        ],
    );
    push(
        "gh auth status",
        vec![
            ("--active", FlagArgType::None),
            ("-a", FlagArgType::None),
            ("--hostname", FlagArgType::Str),
            ("-h", FlagArgType::Str),
            ("--json", FlagArgType::Str),
        ],
    );
    push(
        "gh pr status",
        vec![
            ("--conflict-status", FlagArgType::None),
            ("-c", FlagArgType::None),
            ("--json", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh issue status",
        vec![
            ("--json", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh release list",
        vec![
            ("--exclude-drafts", FlagArgType::None),
            ("--exclude-pre-releases", FlagArgType::None),
            ("--json", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--order", FlagArgType::Str),
            ("-O", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh release view",
        vec![
            ("--json", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh workflow list",
        vec![
            ("--all", FlagArgType::None),
            ("-a", FlagArgType::None),
            ("--json", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh workflow view",
        vec![
            ("--ref", FlagArgType::Str),
            ("-r", FlagArgType::Str),
            ("--yaml", FlagArgType::None),
            ("-y", FlagArgType::None),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh label list",
        vec![
            ("--json", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--order", FlagArgType::Str),
            ("--search", FlagArgType::Str),
            ("-S", FlagArgType::Str),
            ("--sort", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
        ],
    );
    push(
        "gh search repos",
        vec![
            ("--archived", FlagArgType::None),
            ("--created", FlagArgType::Str),
            ("--followers", FlagArgType::Str),
            ("--forks", FlagArgType::Str),
            ("--good-first-issues", FlagArgType::Str),
            ("--help-wanted-issues", FlagArgType::Str),
            ("--include-forks", FlagArgType::Str),
            ("--json", FlagArgType::Str),
            ("--language", FlagArgType::Str),
            ("--license", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--match", FlagArgType::Str),
            ("--number-topics", FlagArgType::Str),
            ("--order", FlagArgType::Str),
            ("--owner", FlagArgType::Str),
            ("--size", FlagArgType::Str),
            ("--sort", FlagArgType::Str),
            ("--stars", FlagArgType::Str),
            ("--topic", FlagArgType::Str),
            ("--updated", FlagArgType::Str),
            ("--visibility", FlagArgType::Str),
        ],
    );
    push(
        "gh search issues",
        vec![
            ("--app", FlagArgType::Str),
            ("--assignee", FlagArgType::Str),
            ("--author", FlagArgType::Str),
            ("--closed", FlagArgType::Str),
            ("--commenter", FlagArgType::Str),
            ("--comments", FlagArgType::Str),
            ("--created", FlagArgType::Str),
            ("--include-prs", FlagArgType::None),
            ("--interactions", FlagArgType::Str),
            ("--involves", FlagArgType::Str),
            ("--json", FlagArgType::Str),
            ("--label", FlagArgType::Str),
            ("--language", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--locked", FlagArgType::None),
            ("--match", FlagArgType::Str),
            ("--mentions", FlagArgType::Str),
            ("--milestone", FlagArgType::Str),
            ("--no-assignee", FlagArgType::None),
            ("--no-label", FlagArgType::None),
            ("--no-milestone", FlagArgType::None),
            ("--no-project", FlagArgType::None),
            ("--order", FlagArgType::Str),
            ("--owner", FlagArgType::Str),
            ("--project", FlagArgType::Str),
            ("--reactions", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
            ("--sort", FlagArgType::Str),
            ("--state", FlagArgType::Str),
            ("--team-mentions", FlagArgType::Str),
            ("--updated", FlagArgType::Str),
            ("--visibility", FlagArgType::Str),
        ],
    );
    push(
        "gh search prs",
        vec![
            ("--app", FlagArgType::Str),
            ("--assignee", FlagArgType::Str),
            ("--author", FlagArgType::Str),
            ("--base", FlagArgType::Str),
            ("-B", FlagArgType::Str),
            ("--checks", FlagArgType::Str),
            ("--closed", FlagArgType::Str),
            ("--commenter", FlagArgType::Str),
            ("--comments", FlagArgType::Str),
            ("--created", FlagArgType::Str),
            ("--draft", FlagArgType::None),
            ("--head", FlagArgType::Str),
            ("-H", FlagArgType::Str),
            ("--interactions", FlagArgType::Str),
            ("--involves", FlagArgType::Str),
            ("--json", FlagArgType::Str),
            ("--label", FlagArgType::Str),
            ("--language", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--locked", FlagArgType::None),
            ("--match", FlagArgType::Str),
            ("--mentions", FlagArgType::Str),
            ("--merged", FlagArgType::None),
            ("--merged-at", FlagArgType::Str),
            ("--milestone", FlagArgType::Str),
            ("--no-assignee", FlagArgType::None),
            ("--no-label", FlagArgType::None),
            ("--no-milestone", FlagArgType::None),
            ("--no-project", FlagArgType::None),
            ("--order", FlagArgType::Str),
            ("--owner", FlagArgType::Str),
            ("--project", FlagArgType::Str),
            ("--reactions", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
            ("--review", FlagArgType::Str),
            ("--review-requested", FlagArgType::Str),
            ("--reviewed-by", FlagArgType::Str),
            ("--sort", FlagArgType::Str),
            ("--state", FlagArgType::Str),
            ("--team-mentions", FlagArgType::Str),
            ("--updated", FlagArgType::Str),
            ("--visibility", FlagArgType::Str),
        ],
    );
    push(
        "gh search commits",
        vec![
            ("--author", FlagArgType::Str),
            ("--author-date", FlagArgType::Str),
            ("--author-email", FlagArgType::Str),
            ("--author-name", FlagArgType::Str),
            ("--committer", FlagArgType::Str),
            ("--committer-date", FlagArgType::Str),
            ("--committer-email", FlagArgType::Str),
            ("--committer-name", FlagArgType::Str),
            ("--hash", FlagArgType::Str),
            ("--json", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--merge", FlagArgType::None),
            ("--order", FlagArgType::Str),
            ("--owner", FlagArgType::Str),
            ("--parent", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
            ("--sort", FlagArgType::Str),
            ("--tree", FlagArgType::Str),
            ("--visibility", FlagArgType::Str),
        ],
    );
    push(
        "gh search code",
        vec![
            ("--extension", FlagArgType::Str),
            ("--filename", FlagArgType::Str),
            ("--json", FlagArgType::Str),
            ("--language", FlagArgType::Str),
            ("--limit", FlagArgType::Number),
            ("-L", FlagArgType::Number),
            ("--match", FlagArgType::Str),
            ("--owner", FlagArgType::Str),
            ("--repo", FlagArgType::Str),
            ("-R", FlagArgType::Str),
            ("--size", FlagArgType::Str),
        ],
    );

    // aki — Anthropic internal knowledge-base search CLI (ant-only).
    entries.push((
        "aki",
        flags_cfg![
            "-h": None,
            "--help": None,
            "-k": None,
            "--keyword": None,
            "-s": None,
            "--semantic": None,
            "--no-adaptive": None,
            "-n": Number,
            "--limit": Number,
            "-o": Number,
            "--offset": Number,
            "--source": Str,
            "--exclude-source": Str,
            "-a": Str,
            "--after": Str,
            "-b": Str,
            "--before": Str,
            "--collection": Str,
            "--drive": Str,
            "--folder": Str,
            "--descendants": None,
            "-m": Str,
            "--meta": Str,
            "-t": Str,
            "--threshold": Str,
            "--kw-weight": Str,
            "--sem-weight": Str,
            "-j": None,
            "--json": None,
            "-c": None,
            "--chunk": None,
            "--preview": None,
            "-d": None,
            "--full-doc": None,
            "-v": None,
            "--verbose": None,
            "--stats": None,
            "-S": Number,
            "--summarize": Number,
            "--explain": None,
            "--examine": Str,
            "--url": Str,
            "--multi-turn": Number,
            "--multi-turn-model": Str,
            "--multi-turn-context": Str,
            "--no-rerank": None,
            "--audit": None,
            "--local": None,
            "--staging": None,
        ],
    ));

    entries
}

/// `getCommandAllowlist()` — insertion-ordered entries for the current
/// platform and user type. Order matters: the first matching multi-word
/// pattern wins.
fn command_allowlist(
    platform_windows: bool,
    user_type_is_ant: bool,
) -> Vec<(&'static str, CommandConfig)> {
    static CACHE: [OnceLock<Vec<(&'static str, CommandConfig)>>; 4] = [
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
    ];
    let slot = usize::from(platform_windows) * 2 + usize::from(user_type_is_ant);
    CACHE[slot]
        .get_or_init(|| {
            let mut entries = builtin_command_allowlist(platform_windows);
            if user_type_is_ant {
                let mut ant = gh_read_only_commands();
                // `{...allowlist, ...ANT_ONLY_COMMAND_ALLOWLIST}`: keys already
                // present keep their position; new keys append.
                for (name, config) in ant.drain(..) {
                    if let Some(existing) = entries.iter_mut().find(|(key, _)| *key == name) {
                        existing.1 = config;
                    } else {
                        entries.push((name, config));
                    }
                }
            }
            entries
        })
        .clone()
}

// ============================================================================
// `isCommandSafeViaFlagParsing` — the allowlist-based classifier.
// ============================================================================

/// Parse a command with shell-quote semantics, mapping globs back to strings.
/// Returns `None` when the parse fails or an operator/comment is present.
fn parse_simple_tokens(command: &str) -> Option<Vec<String>> {
    let tokens = parse_shell_tokens(command, &preserve_env).ok()?;

    // `hasOperators`: anything that is not a string (or a glob, which is
    // mapped to its pattern) rejects the command.
    let mut mapped: Vec<String> = Vec::with_capacity(tokens.len());
    for token in tokens {
        match token {
            ShellToken::Str(text) => mapped.push(text),
            ShellToken::Glob(pattern) => mapped.push(pattern),
            ShellToken::Op(_) | ShellToken::Comment(_) => return None,
        }
    }
    if mapped.is_empty() {
        return None;
    }
    Some(mapped)
}

/// `token.includes('{') && (token.includes(',') || token.includes('..'))`.
fn has_brace_expansion(token: &str) -> bool {
    token.contains('{') && (token.contains(',') || token.contains(".."))
}

/// `isCommandSafeViaFlagParsing`.
pub fn is_command_safe_via_flag_parsing(
    command: &str,
    platform_windows: bool,
    user_type_is_ant: bool,
) -> bool {
    let Some(tokens) = parse_simple_tokens(command) else {
        return false;
    };

    // Find matching command configuration. Check for multi-word commands first
    // (e.g., "git diff", "git stash list"); the first match in insertion order
    // wins.
    let allowlist = command_allowlist(platform_windows, user_type_is_ant);
    let mut matched: Option<(&CommandConfig, usize)> = None;
    for (pattern, config) in &allowlist {
        let cmd_tokens: Vec<&str> = pattern.split(' ').collect();
        if tokens.len() < cmd_tokens.len() {
            continue;
        }
        if cmd_tokens
            .iter()
            .enumerate()
            .all(|(i, cmd_token)| tokens[i] == *cmd_token)
        {
            matched = Some((config, cmd_tokens.len()));
            break;
        }
    }
    let Some((command_config, command_tokens)) = matched else {
        return false; // Command not in allowlist
    };

    // Special handling for git ls-remote to reject URLs.
    if tokens[0] == "git" && tokens.get(1).map(String::as_str) == Some("ls-remote") {
        for token in tokens.iter().skip(2) {
            if !token.starts_with('-') {
                if token.contains("://") {
                    return false;
                }
                if token.contains('@') || token.contains(':') {
                    return false;
                }
                if token.contains('$') {
                    return false;
                }
            }
        }
    }

    // SECURITY: Reject ANY token containing `$` (variable expansion) or brace
    // expansion obfuscation. This check must run BEFORE validateFlags and
    // BEFORE callbacks.
    for token in tokens.iter().skip(command_tokens) {
        if token.is_empty() {
            continue;
        }
        if token.contains('$') {
            return false;
        }
        if has_brace_expansion(token) {
            return false;
        }
    }

    // Validate flags starting after the command tokens.
    let xargs_targets = if tokens[0] == "xargs" {
        Some(SAFE_TARGET_COMMANDS_FOR_XARGS)
    } else {
        None
    };
    let options = flags_options(&tokens[0], command, xargs_targets);
    if !validate_flags(&tokens, command_tokens, command_config, &options) {
        return false;
    }

    if let Some(regex) = command_config.regex {
        if !regex.is_match(command) {
            return false;
        }
    }
    if command_config.regex.is_none() && command.contains('`') {
        return false;
    }
    // Block newlines and carriage returns in grep/rg patterns — they can be
    // used for injection.
    if command_config.regex.is_none()
        && (tokens[0] == "rg" || tokens[0] == "grep")
        && (command.contains('\n') || command.contains('\r'))
    {
        return false;
    }
    if let Some(callback) = command_config.additional_command_is_dangerous_callback
        && callback(command, &tokens[command_tokens..])
    {
        return false;
    }

    true
}

// ============================================================================
// `READONLY_COMMAND_REGEXES` — the hand-written read-only matchers.
// ============================================================================

/// `makeRegexForSafeCommand`: `^command(?:\s|$)[^<>()$`|{}&;\n\r]*$`.
fn make_regex_for_safe_command(command: &str) -> String {
    format!("^{command}(?:\\s|$)[^<>()$`|{{}}&;\\n\\r]*$")
}

/// `EXTERNAL_READONLY_COMMANDS`.
const EXTERNAL_READONLY_COMMANDS: &[&str] = &["docker ps", "docker images"];

/// `READONLY_COMMANDS`.
const READONLY_COMMANDS: &[&str] = &[
    // Time and date
    "cal", "uptime", // File content viewing
    "cat", "head", "tail", "wc", "stat", "strings", "hexdump", "od", "nl", // System info
    "id", "uname", "free", "df", "du", "locale", "groups", "nproc",
    // Path information
    "basename", "dirname", "realpath", // Text processing
    "cut", "paste", "tr", "column", "tac", "rev", "fold", "expand", "unexpand", "fmt", "comm",
    "cmp", "numfmt",   // Path information (additional)
    "readlink", // File comparison
    "diff",     // true and false
    "true", "false", // Misc. safe commands
    "sleep", "which", "type", "expr", "test", "getconf", "seq", "tsort", "pr",
];

/// The hand-written regexes of `READONLY_COMMAND_REGEXES` that need no
/// lookahead, plus the two that do ([`ReadOnlyMatcher::Jq`] and
/// [`ReadOnlyMatcher::Find`]).
enum ReadOnlyMatcher {
    Simple(&'static Regex),
    Jq,
    Find,
}

fn readonly_command_matchers() -> &'static Vec<ReadOnlyMatcher> {
    static MATCHERS: OnceLock<Vec<ReadOnlyMatcher>> = OnceLock::new();
    MATCHERS.get_or_init(|| {
        let mut matchers: Vec<ReadOnlyMatcher> = Vec::new();
        // EXTERNAL_READONLY_COMMANDS and READONLY_COMMANDS through
        // makeRegexForSafeCommand. The built pattern is leaked so the
        // compile-once cache can key on it.
        for command in EXTERNAL_READONLY_COMMANDS
            .iter()
            .chain(READONLY_COMMANDS.iter())
        {
            let pattern: &'static str =
                Box::leak(make_regex_for_safe_command(command).into_boxed_str());
            matchers.push(ReadOnlyMatcher::Simple(cached_regex(pattern)));
        }
        for pattern in [
            // Echo that doesn't execute commands or use variables. Newlines
            // are allowed in single quotes but not in double quotes; an
            // optional trailing `2>&1` is allowed.
            r#"^echo(?:\s+(?:'[^']*'|"[^"$<>\n\r]*"|[^|;&`$(){}><#\\!"'\s]+))*(?:\s+2>&1)?\s*$"#,
            // Claude CLI help
            r"^claude -h$",
            r"^claude --help$",
            // Only allow flags, no input/output files
            r"^uniq(?:\s+(?:-[a-zA-Z]+|--[a-zA-Z-]+(?:=\S+)?|-[fsw]\s+\d+))*(?:\s|$)\s*$",
            // System info
            r"^pwd$",
            r"^whoami$",
            // Development tools version checking - exact match only.
            r"^node -v$",
            r"^node --version$",
            r"^python --version$",
            r"^python3 --version$",
            // Misc. safe commands
            r"^history(?:\s+\d+)?\s*$",
            r"^alias$",
            r"^arch(?:\s+(?:--help|-h))?\s*$",
            // Network commands
            r"^ip addr$",
            r"^ifconfig(?:\s+[a-zA-Z][a-zA-Z0-9_-]*)?\s*$",
            // Path commands
            r#"^cd(?:\s+(?:'[^']*'|"[^"]*"|[^\s;|&`$(){}><#\\]+))?$"#,
            r"^ls(?:\s+[^<>()$`|{}&;\n\r]*)?$",
        ] {
            matchers.push(ReadOnlyMatcher::Simple(cached_regex(pattern)));
        }
        matchers.push(ReadOnlyMatcher::Jq);
        matchers.push(ReadOnlyMatcher::Find);
        matchers
    })
}

impl ReadOnlyMatcher {
    fn matches(&self, command: &str) -> bool {
        match self {
            ReadOnlyMatcher::Simple(regex) => regex.is_match(command),
            ReadOnlyMatcher::Jq => jq_is_read_only(command),
            ReadOnlyMatcher::Find => find_is_read_only(command),
        }
    }
}

struct JqCommandArgv {
    tokens: Vec<String>,
    uncertain: bool,
    has_shell_operator: bool,
}

struct JqOptionScan {
    dangerous: bool,
    filter_index: Option<usize>,
}

/// Parse the initial jq command segment. Shell expansion and globs are
/// uncertain because they can change argv after this classifier runs.
fn jq_command_argv(command: &str) -> Result<JqCommandArgv, ()> {
    let mut uncertain = jq_has_shell_expansion_or_unbalanced_quotes(command);
    let Ok(shell_tokens) = parse_shell_tokens(command, &preserve_env) else {
        return Err(());
    };
    // Stop at a shell operator/comment, but retain and inspect the jq segment
    // before it. This also avoids mistaking a later command's flags for jq's.
    let mut tokens = Vec::new();
    let mut has_shell_operator = false;
    for token in shell_tokens {
        match token {
            ShellToken::Str(text) => tokens.push(text),
            ShellToken::Glob(text) => {
                uncertain = true;
                tokens.push(text);
            }
            ShellToken::Op(_) => {
                has_shell_operator = true;
                break;
            }
            ShellToken::Comment(_) => break,
        }
    }
    Ok(JqCommandArgv {
        tokens,
        uncertain,
        has_shell_operator,
    })
}

/// Scan jq argv in parser order for file-reading or file-loaded-code options.
/// jq short bundles are inspected character-by-character, so `-nfpayload.jq`
/// still sets `FROM_FILE` before jq rejects the remaining characters. Value-
/// taking options consume their operands first, and a standalone `--` ends
/// option parsing only if it was not consumed as an operand. Tokenization,
/// shell expansion and globs that cannot be classified are denied
/// conservatively; this never executes jq or opens a path.
pub(super) fn jq_has_forbidden_file_option(command: &str) -> bool {
    let Ok(argv) = jq_command_argv(command) else {
        // Do not let malformed argv skip the jq gate.
        return true;
    };
    if argv.tokens.first().map(String::as_str) != Some("jq") {
        return false;
    }
    argv.uncertain || jq_option_scan(&argv.tokens).dangerous
}

/// Return the first filter and whether argv is dangerous or not safely
/// classified. The option state is shared by the complete validator and
/// read-only matcher.
fn jq_option_scan(tokens: &[String]) -> JqOptionScan {
    let mut index = 1;
    let mut filter_index = None;
    while let Some(arg) = tokens.get(index).map(String::as_str) {
        // jq checks for a standalone terminator before parsing any option.
        if arg == "--" {
            if filter_index.is_none() && index + 1 < tokens.len() {
                filter_index = Some(index + 1);
            }
            return JqOptionScan {
                dangerous: false,
                filter_index,
            };
        }

        // Existing deny behavior for flags that load code, modules or data.
        // These are recognized before operand handling because the flag itself
        // is forbidden even though jq would also consume following values.
        if [
            "--from-file",
            "--rawfile",
            "--slurpfile",
            "--argfile",
            "--library-path",
            "--run-tests",
        ]
        .iter()
        .any(|option| arg == *option || arg.starts_with(&format!("{option}=")))
        {
            return JqOptionScan {
                dangerous: true,
                filter_index,
            };
        }

        // Long options with operands consume those argv entries even when the
        // value starts with '-' or is exactly '--'.
        if matches!(arg, "--arg" | "--argjson") {
            if index + 2 >= tokens.len() {
                return JqOptionScan {
                    dangerous: true,
                    filter_index,
                };
            }
            index += 3;
            continue;
        }
        if arg == "--indent" {
            if index + 1 >= tokens.len() {
                return JqOptionScan {
                    dangerous: true,
                    filter_index,
                };
            }
            index += 2;
            continue;
        }
        if matches!(arg, "--args" | "--jsonargs") {
            // jq's outer argv loop tests option-ness BEFORE consulting these
            // modes, so later dash-prefixed values still undergo option parsing.
            index += 1;
            continue;
        }

        if let Some(long) = arg.strip_prefix("--") {
            // These long options do not take argv operands. Listing the known
            // safe forms lets the scanner fail closed on unknown option syntax
            // without treating an option value as though it were another flag.
            if matches!(
                long,
                "slurp"
                    | "raw-input"
                    | "null-input"
                    | "raw-output"
                    | "raw-output0"
                    | "join-output"
                    | "compact-output"
                    | "color-output"
                    | "monochrome-output"
                    | "ascii-output"
                    | "sort-keys"
                    | "unbuffered"
                    | "stream"
                    | "stream-errors"
                    | "seq"
                    | "binary"
                    | "tab"
                    | "exit-status"
                    | "args"
                    | "jsonargs"
                    | "help"
                    | "version"
                    | "build-configuration"
                    | "debug-dump-disasm"
                    | "debug-trace"
                    | "debug-trace=all"
            ) {
                index += 1;
                continue;
            }
            // Unknown or malformed long options are not a safely classified
            // argv shape. In particular --arg=value does not silently skip
            // what jq might interpret as data.
            return JqOptionScan {
                dangerous: true,
                filter_index,
            };
        }

        if let Some(short) = arg.strip_prefix('-')
            && short
                .chars()
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic())
        {
            for option in short.chars() {
                if option == 'f' {
                    return JqOptionScan {
                        dangerous: true,
                        filter_index,
                    };
                }
                if option == 'L' {
                    // -L consumes the rest of this argv token or its next token;
                    // the legacy gate rejects the library-path option itself.
                    return JqOptionScan {
                        dangerous: true,
                        filter_index,
                    };
                }
                if !matches!(
                    option,
                    's' | 'r'
                        | 'j'
                        | 'c'
                        | 'C'
                        | 'M'
                        | 'a'
                        | 'S'
                        | 'R'
                        | 'n'
                        | 'e'
                        | 'b'
                        | 'h'
                        | 'V'
                ) {
                    // jq will reject an unrecognized short-option character.
                    // Fail closed rather than accidentally treating an attached
                    // script path as an input path or filter.
                    return JqOptionScan {
                        dangerous: true,
                        filter_index,
                    };
                }
            }
            index += 1;
            continue;
        }

        // Non-option argv entries may be the filter, input paths, or --args
        // values. jq still checks later argv entries for options, so continue.
        if filter_index.is_none() {
            filter_index = Some(index);
        }
        index += 1;
    }
    JqOptionScan {
        dangerous: false,
        filter_index,
    }
}

fn jq_option_scan_is_dangerous(tokens: &[String]) -> bool {
    jq_option_scan(tokens).dangerous
}

/// Extract only the filter argument for jq's `system()` check. An uncertain
/// shell parse or option scan is returned as `None` so the caller fails closed.
pub(super) fn jq_filter_for_system_check(command: &str) -> Option<String> {
    let argv = jq_command_argv(command).ok()?;
    if argv.tokens.first().map(String::as_str) != Some("jq")
        || argv.uncertain
        || argv.has_shell_operator
    {
        return None;
    }
    let scan = jq_option_scan(&argv.tokens);
    if scan.dangerous {
        return None;
    }
    Some(
        scan.filter_index
            .and_then(|index| argv.tokens.get(index))
            .cloned()
            .unwrap_or_default(),
    )
}

/// Classify jq argv before checking the bounded read-only command shape. Option
/// flags are interpreted only in option position; after `--`, even a token
/// spelled `--rawfile` is filter/input text rather than an option.
fn jq_is_read_only(command: &str) -> bool {
    if !command.starts_with("jq") {
        return false;
    }
    let Ok(argv) = jq_command_argv(command) else {
        return false;
    };
    if argv.tokens.first().map(String::as_str) != Some("jq")
        || argv.uncertain
        || argv.has_shell_operator
        || jq_option_scan_is_dangerous(&argv.tokens)
        || jq_lookahead_dangerous(&argv.tokens)
    {
        return false;
    }

    // Keep the old bounded shell-text shape check, but allow jq's flags to
    // appear between positional arguments as jq's argv parser permits. The
    // option-state scan above handles consumed operands and `--` before this
    // shape-only regex runs.
    cached_regex(
        r#"^jq(?:\s+(?:-[a-zA-Z]+|--[a-zA-Z-]+(?:=\S+)?|--|'[^'`]*'|"[^"`]*"|[^-\s'"][^\s]*))+\s*$"#,
    )
    .is_match(command)
}

/// Preserve the legacy `env` / `$ENV` read-only exclusions using decoded argv.
/// File-loading flags are handled separately by the option-state scan above.
fn jq_lookahead_dangerous(tokens: &[String]) -> bool {
    tokens.iter().skip(1).any(|token| jq_token_uses_env(token))
}

fn jq_token_uses_env(token: &str) -> bool {
    if let Some(position) = token.find("$ENV") {
        let after = token[position + "$ENV".len()..].chars().next();
        if after.is_none_or(|c| !is_js_word_char(c)) {
            return true;
        }
    }

    let mut search_from = 0;
    while let Some(relative) = token[search_from..].find("env") {
        let position = search_from + relative;
        let before = token[..position].chars().next_back();
        let after = token[position + 3..].chars().next();
        if before.is_none_or(|c| !is_js_word_char(c))
            && after.is_none_or(|c| !is_js_word_char(c))
        {
            return true;
        }
        search_from = position + 3;
    }
    false
}

/// `$name`, command substitution, unquoted globs and unterminated shell quoting
/// make the eventual jq argv uncertain. Single-quoted jq source is literal
/// shell text.
fn jq_has_shell_expansion_or_unbalanced_quotes(command: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    for c in command.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        match c {
            '\'' if quote != Some('"') => {
                quote = if quote == Some('\'') { None } else { Some('\'') };
            }
            '"' if quote != Some('\'') => {
                quote = if quote == Some('"') { None } else { Some('"') };
            }
            '$' | '`' if quote != Some('\'') => return true,
            '*' | '?' | '[' | ']' if quote.is_none() => return true,
            _ => {}
        }
    }
    quote.is_some() || escaped
}

fn is_js_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `^find(?:\s+(?:\\[()]|(?!-delete\b|-exec\b|-execdir\b|-ok\b|-okdir\b|
/// -fprint0?\b|-fls\b|-fprintf\b)[^<>()$`|{}&;\n\r\s]|\s)+)?$` — the negative
/// lookahead is evaluated per token by [`find_forbidden_token`].
fn find_is_read_only(command: &str) -> bool {
    let regex = cached_regex(r"^find(?:\s+(?:\\[()]|[^<>()$`|{}&;\n\r\s]|\s)+)?$");
    if !regex.is_match(command) {
        return false;
    }
    // The negative lookahead fires on any token starting with a forbidden flag.
    !command
        .split(|c: char| super::bash_semantics::is_js_whitespace(c))
        .skip(1)
        .any(find_forbidden_token)
}

/// The `(?!-delete\b|...)` lookahead applied to one whitespace-separated token.
fn find_forbidden_token(token: &str) -> bool {
    for prefix in [
        "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fls", "-fprintf",
    ] {
        if let Some(rest) = token.strip_prefix(prefix) {
            let next = rest.chars().next();
            if next.is_none() || !is_js_word_char(next.unwrap()) {
                return true;
            }
        }
    }
    // `-fprint0?`: the optional trailing `0` is part of the flag.
    if let Some(rest) = token.strip_prefix("-fprint") {
        let rest = match rest.strip_prefix('0') {
            Some(rest) => rest,
            None => rest,
        };
        let next = rest.chars().next();
        if next.is_none() || !is_js_word_char(next.unwrap()) {
            return true;
        }
    }
    false
}

// ============================================================================
// `isCommandReadOnly`.
// ============================================================================

/// `containsUnquotedExpansion`: unquoted glob characters or expandable `$`
/// variables outside single quotes.
fn contains_unquoted_expansion(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;

    for (i, current) in chars.iter().enumerate() {
        let current = *current;

        // Handle escape sequences.
        if escaped {
            escaped = false;
            continue;
        }

        // SECURITY: Only treat backslash as escape OUTSIDE single quotes.
        if current == '\\' && !in_single_quote {
            escaped = true;
            continue;
        }

        // Update quote state.
        if current == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            continue;
        }

        if current == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            continue;
        }

        // Inside single quotes: everything is literal.
        if in_single_quote {
            continue;
        }

        // `$` followed by a variable-name or special-parameter character.
        if current == '$' {
            let next = chars.get(i + 1);
            if let Some(next) = next
                && matches!(next, 'A'..='Z' | 'a'..='z' | '_' | '@' | '*' | '#' | '?' | '!' | '$' | '0'..='9' | '-')
            {
                return true;
            }
        }

        // Globs are literal inside double quotes too.
        if in_double_quote {
            continue;
        }

        if matches!(current, '?' | '*' | '[' | ']') {
            return true;
        }
    }

    false
}

/// `isCommandReadOnly`.
pub fn is_command_read_only(command: &str, platform_windows: bool, user_type_is_ant: bool) -> bool {
    // Handle common stderr-to-stdout redirection pattern.
    let mut test_command = super::bash_semantics::js_trim(command).to_string();
    if test_command.ends_with(" 2>&1") {
        // Remove the stderr redirection for pattern matching.
        let trimmed_len = test_command.len() - 5;
        test_command = super::bash_semantics::js_trim(&test_command[..trimmed_len]).to_string();
    }

    // Check for Windows UNC paths that could be vulnerable to WebDAV attacks.
    if contains_vulnerable_unc_path(&test_command, platform_windows) {
        return false;
    }

    // Unquoted glob characters and expandable `$` variables could bypass the
    // regex-based security checks.
    if contains_unquoted_expansion(&test_command) {
        return false;
    }

    if is_command_safe_via_flag_parsing(&test_command, platform_windows, user_type_is_ant) {
        return true;
    }

    let git_c_flag = has_git_flag_spelling(&test_command, "-c");
    let git_exec_path = has_git_flag_spelling(&test_command, "--exec-path");
    let git_config_env = has_git_flag_spelling(&test_command, "--config-env");
    for matcher in readonly_command_matchers() {
        if matcher.matches(&test_command) {
            // Prevent git commands with -c / --exec-path / --config-env.
            if test_command.contains("git") && (git_c_flag || git_exec_path || git_config_env) {
                return false;
            }
            return true;
        }
    }
    false
}

/// `/\s-c[\s=]/`, `/\s--exec-path[\s=]/`, `/\s--config-env[\s=]/` computed
/// eagerly (the legacy code re-tests them per matching regex).
fn has_git_flag_spelling(command: &str, flag: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    for i in 0..chars.len() {
        if !super::bash_semantics::is_js_whitespace(chars[i]) {
            continue;
        }
        let rest: String = chars[i + 1..].iter().collect();
        if let Some(after) = rest.strip_prefix(flag) {
            if let Some(next) = after.chars().next()
                && (super::bash_semantics::is_js_whitespace(next) || next == '=')
            {
                return true;
            }
        }
    }
    false
}

// ============================================================================
// Git-related compound-command guards.
// ============================================================================

/// `commandHasAnyGit`.
fn command_has_any_git(command: &str, is_normalized_git_command: &dyn Fn(&str) -> bool) -> bool {
    split_command_deprecated(command)
        .iter()
        .any(|subcmd| (is_normalized_git_command)(super::bash_semantics::js_trim(subcmd)))
}

/// `extractWritePathsFromSubcommand`.
fn extract_write_paths_from_subcommand(subcommand: &str) -> Vec<String> {
    let Some(tokens) = parse_simple_tokens(subcommand) else {
        return Vec::new();
    };
    let Some(base_cmd) = tokens.first() else {
        return Vec::new();
    };
    let Some(command) = super::path_validation::PathCommand::from_name(base_cmd) else {
        return Vec::new();
    };
    let op_type = super::path_validation::command_operation_type(command);
    if !matches!(
        op_type,
        super::path_validation::FileOperationType::Write
            | super::path_validation::FileOperationType::Create
    ) || NON_CREATING_WRITE_COMMANDS.contains(&base_cmd.as_str())
    {
        return Vec::new();
    }
    // `cd` (the only extractor that consults the home directory) is a read
    // command and can never reach this branch.
    super::path_validation::path_extract(command, &tokens[1..], "")
}

/// `commandWritesToGitInternalPaths`.
fn command_writes_to_git_internal_paths(command: &str) -> bool {
    for subcmd in split_command_deprecated(command) {
        let trimmed = super::bash_semantics::js_trim(&subcmd);

        for path in extract_write_paths_from_subcommand(trimmed) {
            if is_git_internal_path(&path) {
                return true;
            }
        }

        let extracted = extract_output_redirections(trimmed);
        for redirection in extracted.redirections {
            if is_git_internal_path(&redirection.target) {
                return true;
            }
        }
    }
    false
}

// ============================================================================
// `checkReadOnlyConstraints`.
// ============================================================================

/// Everything `checkReadOnlyConstraints` imports from outside this module set.
pub struct ReadOnlyDeps<'a> {
    pub platform_windows: bool,
    pub user_type_is_ant: bool,
    /// `bashCommandIsSafe_DEPRECATED(...).behavior` (bashSecurity.ts).
    pub bash_command_is_safe: &'a dyn Fn(&str) -> PermissionBehavior,
    /// `isNormalizedGitCommand` (bashPermissions.ts).
    pub is_normalized_git_command: &'a dyn Fn(&str) -> bool,
    /// `isCurrentDirectoryBareGitRepo` (utils/git.ts).
    pub is_current_directory_bare_git_repo: &'a dyn Fn() -> bool,
    /// `SandboxManager.isSandboxingEnabled()`.
    pub is_sandboxing_enabled: &'a dyn Fn() -> bool,
    /// `getCwd()`.
    pub get_cwd: &'a dyn Fn() -> String,
    /// `getOriginalCwd()`.
    pub get_original_cwd: &'a dyn Fn() -> String,
}

/// `checkReadOnlyConstraints` — the single exported validator behind
/// `BashTool.isConcurrencySafe(input)`.
pub fn check_read_only_constraints(
    input: &BashInput,
    compound_command_has_cd: bool,
    deps: &ReadOnlyDeps<'_>,
) -> PermissionResult {
    let command = &input.command;

    // Detect if the command is not parseable and return early.
    if parse_shell_tokens(command, &preserve_env).is_err() {
        return PermissionResult::passthrough(
            "Command cannot be parsed, requires further permission checks",
        );
    }

    // Check the original command for safety before splitting.
    if (deps.bash_command_is_safe)(command) != PermissionBehavior::Passthrough {
        return PermissionResult::passthrough(
            "Command is not read-only, requires further permission checks",
        );
    }

    // Check for Windows UNC paths in the original command before transformation.
    if contains_vulnerable_unc_path(command, deps.platform_windows) {
        return PermissionResult {
            behavior: PermissionBehavior::Ask,
            message: Some(
                "Command contains Windows UNC path that could be vulnerable to WebDAV attacks"
                    .to_string(),
            ),
            decision_reason: None,
            suggestions: None,
            updated_input: None,
            blocked_path: None,
        };
    }

    // Check once if any subcommand is a git command.
    let has_git_command = command_has_any_git(command, deps.is_normalized_git_command);

    // SECURITY: Block compound commands that have both cd AND git.
    if compound_command_has_cd && has_git_command {
        return PermissionResult::passthrough(
            "Compound commands with cd and git require permission checks for enhanced security",
        );
    }

    // SECURITY: Block git commands if the current directory looks like a
    // bare/exploited git repo.
    if has_git_command && (deps.is_current_directory_bare_git_repo)() {
        return PermissionResult::passthrough(
            "Git commands in directories with bare repository structure require permission checks for enhanced security",
        );
    }

    // SECURITY: Block compound commands that write to git-internal paths AND
    // run git.
    if has_git_command && command_writes_to_git_internal_paths(command) {
        return PermissionResult::passthrough(
            "Compound commands that create git internal files and run git require permission checks for enhanced security",
        );
    }

    // SECURITY: Only auto-allow git commands as read-only if we're in the
    // original cwd (or sandbox is disabled).
    if has_git_command
        && (deps.is_sandboxing_enabled)()
        && (deps.get_cwd)() != (deps.get_original_cwd)()
    {
        return PermissionResult::passthrough(
            "Git commands outside the original working directory require permission checks when sandbox is enabled",
        );
    }

    // Check if all subcommands are read-only.
    let all_subcommands_read_only = split_command_deprecated(command).iter().all(|subcmd| {
        if (deps.bash_command_is_safe)(subcmd) != PermissionBehavior::Passthrough {
            return false;
        }
        is_command_read_only(subcmd, deps.platform_windows, deps.user_type_is_ant)
    });

    if all_subcommands_read_only {
        return PermissionResult {
            behavior: PermissionBehavior::Allow,
            message: None,
            decision_reason: None,
            suggestions: None,
            updated_input: Some(input.clone()),
            blocked_path: None,
        };
    }

    // If not read-only, return passthrough to let other checks handle it.
    PermissionResult::passthrough("Command is not read-only, requires further permission checks")
}

// ============================================================================
// `extractOutputRedirections` — a pure port of the parts of
// `utils/bash/commands.ts` that the two validators consume.
// ============================================================================

/// `'>' | '>>'`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedirectionOperator {
    Gt,
    GtGt,
}

impl RedirectionOperator {
    pub fn as_str(self) -> &'static str {
        match self {
            RedirectionOperator::Gt => ">",
            RedirectionOperator::GtGt => ">>",
        }
    }
}

/// One captured output redirection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputRedirection {
    pub target: String,
    pub operator: RedirectionOperator,
}

/// `extractOutputRedirections`'s return shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedRedirections {
    pub command_without_redirections: String,
    pub redirections: Vec<OutputRedirection>,
    pub has_dangerous_redirection: bool,
}

/// `extractOutputRedirections(cmd)`.
pub fn extract_output_redirections(cmd: &str) -> ExtractedRedirections {
    let mut redirections: Vec<OutputRedirection> = Vec::new();
    let mut has_dangerous_redirection = false;

    // SECURITY: Extract heredocs BEFORE line-continuation joining AND parsing.
    let salt = placeholder_salt_for(cmd);
    let (heredoc_extracted, heredocs) = extract_heredocs(cmd, &salt, false);

    // SECURITY: Join line continuations AFTER heredoc extraction, BEFORE
    // parsing.
    let processed_command = join_line_continuations(&heredoc_extracted);

    let Ok(parsed) = parse_shell_tokens(&processed_command, &preserve_env) else {
        // SECURITY: FAIL-CLOSED on parse failure.
        return ExtractedRedirections {
            command_without_redirections: cmd.to_string(),
            redirections: Vec::new(),
            has_dangerous_redirection: true,
        };
    };

    // Find redirected subshells (e.g., "(cmd) > file").
    let mut redirected_subshells: Vec<usize> = Vec::new();
    let mut paren_stack: Vec<(usize, bool)> = Vec::new();
    for (i, part) in parsed.iter().enumerate() {
        if is_op(part, "(") {
            let prev = i.checked_sub(1).and_then(|index| parsed.get(index));
            let is_start = i == 0
                || matches!(prev, Some(ShellToken::Op(op)) if matches!(op.as_str(), "&&" | "||" | ";" | "|"));
            paren_stack.push((i, is_start));
        } else if is_op(part, ")") && !paren_stack.is_empty() {
            let (opening_index, is_start) = paren_stack.pop().unwrap();
            let next = parsed.get(i + 1);
            if is_start
                && (is_op(next.unwrap_or(&ShellToken::Str(String::new())), ">")
                    || is_op(next.unwrap_or(&ShellToken::Str(String::new())), ">>"))
            {
                redirected_subshells.push(opening_index);
                redirected_subshells.push(i);
            }
        }
    }

    // Process command and extract redirections.
    let mut kept: Vec<ShellToken> = Vec::new();
    let mut cmd_sub_depth = 0usize;

    let mut i = 0usize;
    while i < parsed.len() {
        let part = parsed[i].clone();
        let prev = i.checked_sub(1).and_then(|index| parsed.get(index));
        let next = parsed.get(i + 1);

        // Skip redirected subshell parens.
        if (is_op(&part, "(") || is_op(&part, ")")) && redirected_subshells.contains(&i) {
            i += 1;
            continue;
        }

        // Track command substitution depth.
        if is_op(&part, "(") && matches!(prev, Some(ShellToken::Str(text)) if text.ends_with('$')) {
            cmd_sub_depth += 1;
        } else if is_op(&part, ")") && cmd_sub_depth > 0 {
            cmd_sub_depth -= 1;
        }

        // Extract redirections outside command substitutions.
        if cmd_sub_depth == 0 {
            let next_next = parsed.get(i + 2);
            let next_next_next = parsed.get(i + 3);
            let outcome = handle_redirection(
                &part,
                prev,
                next,
                next_next,
                next_next_next,
                &mut redirections,
                &mut kept,
            );
            if outcome.dangerous {
                has_dangerous_redirection = true;
            }
            if outcome.skip > 0 {
                // The operator itself is consumed by the `continue`; `skip`
                // covers the tokens after it (see the legacy for-loop's `i++`).
                i += outcome.skip + 1;
                continue;
            }
        }

        kept.push(part);
        i += 1;
    }

    ExtractedRedirections {
        command_without_redirections: restore_heredocs(
            vec![reconstruct_command(&kept, &processed_command)],
            &heredocs,
        )
        .into_iter()
        .next()
        .unwrap_or_default(),
        redirections,
        has_dangerous_redirection,
    }
}

/// The `\\+\n` repair used by `extractOutputRedirections`: an odd run of
/// backslashes before a newline loses one backslash and the newline; an even
/// run is kept verbatim.
fn join_line_continuations(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            let mut j = i;
            while j < chars.len() && chars[j] == '\\' {
                j += 1;
            }
            let count = j - i;
            if j < chars.len() && chars[j] == '\n' {
                if count % 2 == 1 {
                    for _ in 0..count - 1 {
                        out.push('\\');
                    }
                } else {
                    for _ in 0..count {
                        out.push('\\');
                    }
                    out.push('\n');
                }
                i = j + 1;
            } else {
                for _ in 0..count {
                    out.push('\\');
                }
                i = j;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn is_op(part: &ShellToken, op: &str) -> bool {
    matches!(part, ShellToken::Op(value) if value == op)
}

/// `isSimpleTarget`.
fn is_simple_target(target: Option<&ShellToken>) -> bool {
    let Some(ShellToken::Str(target)) = target else {
        return false;
    };
    if target.is_empty() {
        return false;
    }
    !target.starts_with('!')
        && !target.starts_with('=')
        && !target.starts_with('~')
        && !target.contains('$')
        && !target.contains('`')
        && !target.contains('*')
        && !target.contains('?')
        && !target.contains('[')
        && !target.contains('{')
}

/// `hasDangerousExpansion`.
fn has_dangerous_expansion(target: Option<&ShellToken>) -> bool {
    match target {
        Some(ShellToken::Glob(_)) => true,
        Some(ShellToken::Op(_)) | Some(ShellToken::Comment(_)) => false,
        None => false,
        Some(ShellToken::Str(target)) => {
            if target.is_empty() {
                return false;
            }
            target.contains('$')
                || target.contains('%')
                || target.contains('`')
                || target.contains('*')
                || target.contains('?')
                || target.contains('[')
                || target.contains('{')
                || target.starts_with('!')
                || target.starts_with('=')
                || target.starts_with('~')
        }
    }
}

/// `isFileDescriptor` from `handleRedirection`: a string of digits.
fn is_file_descriptor(part: Option<&ShellToken>) -> bool {
    matches!(part, Some(ShellToken::Str(text)) if is_digits(super::bash_semantics::js_trim(text)))
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

/// `next === '!'`.
fn is_bang(part: Option<&ShellToken>) -> bool {
    matches!(part, Some(ShellToken::Str(text)) if text == "!")
}

struct RedirectionOutcome {
    skip: usize,
    dangerous: bool,
}

fn outcome(skip: usize, dangerous: bool) -> RedirectionOutcome {
    RedirectionOutcome { skip, dangerous }
}

/// `handleRedirection`.
fn handle_redirection(
    part: &ShellToken,
    prev: Option<&ShellToken>,
    next: Option<&ShellToken>,
    next_next: Option<&ShellToken>,
    next_next_next: Option<&ShellToken>,
    redirections: &mut Vec<OutputRedirection>,
    kept: &mut Vec<ShellToken>,
) -> RedirectionOutcome {
    // Handle > and >> operators.
    for operator in [RedirectionOperator::Gt, RedirectionOperator::GtGt] {
        if !is_op(part, operator.as_str()) {
            continue;
        }

        // File descriptor redirection (2>, 3>, etc.)
        if is_file_descriptor(prev) {
            let fd = super::bash_semantics::js_trim(match prev {
                Some(ShellToken::Str(text)) => text,
                _ => "",
            })
            .to_string();
            // ZSH force clobber (2>! file, 2>>! file).
            if is_bang(next) && is_simple_target(next_next) {
                return handle_file_descriptor_redirection(
                    &fd,
                    operator,
                    next_next,
                    redirections,
                    kept,
                    2,
                );
            }
            if is_bang(next) && has_dangerous_expansion(next_next) {
                return outcome(0, true);
            }
            // POSIX force overwrite (2>| file, 2>>| file).
            if is_op(next.unwrap_or(&ShellToken::Str(String::new())), "|")
                && is_simple_target(next_next)
            {
                return handle_file_descriptor_redirection(
                    &fd,
                    operator,
                    next_next,
                    redirections,
                    kept,
                    2,
                );
            }
            if is_op(next.unwrap_or(&ShellToken::Str(String::new())), "|")
                && has_dangerous_expansion(next_next)
            {
                return outcome(0, true);
            }
            // 2>!filename (no space).
            if let Some(ShellToken::Str(next_text)) = next
                && let Some(second) = next_text.chars().nth(1)
                && next_text.starts_with('!')
                && next_text.chars().count() > 1
                && second != '!'
                && second != '-'
                && second != '?'
                && !second.is_ascii_digit()
            {
                let after_bang: String = next_text.chars().skip(1).collect();
                if has_dangerous_expansion(Some(&ShellToken::Str(after_bang.clone()))) {
                    return outcome(0, true);
                }
                return handle_file_descriptor_redirection(
                    &fd,
                    operator,
                    Some(&ShellToken::Str(after_bang)),
                    redirections,
                    kept,
                    1,
                );
            }
            return handle_file_descriptor_redirection(&fd, operator, next, redirections, kept, 1);
        }

        // >| force overwrite (parsed as > followed by |).
        if is_op(next.unwrap_or(&ShellToken::Str(String::new())), "|")
            && is_simple_target(next_next)
        {
            if let Some(ShellToken::Str(target)) = next_next {
                redirections.push(OutputRedirection {
                    target: target.clone(),
                    operator,
                });
            }
            return outcome(2, false);
        }
        if is_op(next.unwrap_or(&ShellToken::Str(String::new())), "|")
            && has_dangerous_expansion(next_next)
        {
            return outcome(0, true);
        }

        // >! ZSH force clobber (parsed as > followed by "!").
        if is_bang(next) && is_simple_target(next_next) {
            if let Some(ShellToken::Str(target)) = next_next {
                redirections.push(OutputRedirection {
                    target: target.clone(),
                    operator,
                });
            }
            return outcome(2, false);
        }
        if is_bang(next) && has_dangerous_expansion(next_next) {
            return outcome(0, true);
        }

        // >!filename (no space).
        if let Some(ShellToken::Str(next_text)) = next
            && let Some(second) = next_text.chars().nth(1)
            && next_text.starts_with('!')
            && next_text.chars().count() > 1
            && second != '!'
            && second != '-'
            && second != '?'
            && !second.is_ascii_digit()
        {
            let after_bang: String = next_text.chars().skip(1).collect();
            if has_dangerous_expansion(Some(&ShellToken::Str(after_bang.clone()))) {
                return outcome(0, true);
            }
            redirections.push(OutputRedirection {
                target: after_bang,
                operator,
            });
            return outcome(1, false);
        }

        // >>&! and >>&| — combined stdout/stderr with force.
        if is_op(next.unwrap_or(&ShellToken::Str(String::new())), "&") {
            if is_bang(next_next) && is_simple_target(next_next_next) {
                if let Some(ShellToken::Str(target)) = next_next_next {
                    redirections.push(OutputRedirection {
                        target: target.clone(),
                        operator,
                    });
                }
                return outcome(3, false);
            }
            if is_bang(next_next) && has_dangerous_expansion(next_next_next) {
                return outcome(0, true);
            }
            if is_op(next_next.unwrap_or(&ShellToken::Str(String::new())), "|")
                && is_simple_target(next_next_next)
            {
                if let Some(ShellToken::Str(target)) = next_next_next {
                    redirections.push(OutputRedirection {
                        target: target.clone(),
                        operator,
                    });
                }
                return outcome(3, false);
            }
            if is_op(next_next.unwrap_or(&ShellToken::Str(String::new())), "|")
                && has_dangerous_expansion(next_next_next)
            {
                return outcome(0, true);
            }
            // >>& pattern (plain combined append without force modifier).
            if is_simple_target(next_next) {
                if let Some(ShellToken::Str(target)) = next_next {
                    redirections.push(OutputRedirection {
                        target: target.clone(),
                        operator,
                    });
                }
                return outcome(2, false);
            }
            if has_dangerous_expansion(next_next) {
                return outcome(0, true);
            }
        }

        // Standard stdout redirection.
        if is_simple_target(next) {
            if let Some(ShellToken::Str(target)) = next {
                redirections.push(OutputRedirection {
                    target: target.clone(),
                    operator,
                });
            }
            return outcome(1, false);
        }

        // Redirection operator found but target has dangerous expansion.
        if has_dangerous_expansion(next) {
            return outcome(0, true);
        }
    }

    // Handle >& operator.
    if is_op(part, ">&") {
        // File descriptor redirect (2>&1) - preserve as-is.
        if is_file_descriptor(prev) && is_file_descriptor(next) {
            return outcome(0, false);
        }

        // >&| POSIX force clobber for combined stdout/stderr.
        if is_op(next.unwrap_or(&ShellToken::Str(String::new())), "|")
            && is_simple_target(next_next)
        {
            if let Some(ShellToken::Str(target)) = next_next {
                redirections.push(OutputRedirection {
                    target: target.clone(),
                    operator: RedirectionOperator::Gt,
                });
            }
            return outcome(2, false);
        }
        if is_op(next.unwrap_or(&ShellToken::Str(String::new())), "|")
            && has_dangerous_expansion(next_next)
        {
            return outcome(0, true);
        }

        // >&! ZSH force clobber for combined stdout/stderr.
        if is_bang(next) && is_simple_target(next_next) {
            if let Some(ShellToken::Str(target)) = next_next {
                redirections.push(OutputRedirection {
                    target: target.clone(),
                    operator: RedirectionOperator::Gt,
                });
            }
            return outcome(2, false);
        }
        if is_bang(next) && has_dangerous_expansion(next_next) {
            return outcome(0, true);
        }

        // Redirect both stdout and stderr to file.
        if is_simple_target(next) && !is_file_descriptor(next) {
            if let Some(ShellToken::Str(target)) = next {
                redirections.push(OutputRedirection {
                    target: target.clone(),
                    operator: RedirectionOperator::Gt,
                });
            }
            return outcome(1, false);
        }

        if !is_file_descriptor(next) && has_dangerous_expansion(next) {
            return outcome(0, true);
        }
    }

    outcome(0, false)
}

/// `handleFileDescriptorRedirection`.
fn handle_file_descriptor_redirection(
    fd: &str,
    operator: RedirectionOperator,
    target: Option<&ShellToken>,
    redirections: &mut Vec<OutputRedirection>,
    kept: &mut Vec<ShellToken>,
    skip_count: usize,
) -> RedirectionOutcome {
    let is_stdout = fd == "1";
    let target_text = match target {
        Some(ShellToken::Str(text)) => Some(text.as_str()),
        _ => None,
    };
    let is_file_target =
        target.is_some() && is_simple_target(target) && target_text.is_some_and(|t| !is_digits(t));
    let is_fd_target = target_text.is_some_and(|t| is_digits(super::bash_semantics::js_trim(t)));

    // Always remove the fd number from kept.
    if !kept.is_empty() {
        kept.pop();
    }

    // SECURITY: Check for dangerous expansion FIRST before any early returns.
    if !is_fd_target && has_dangerous_expansion(target) {
        return outcome(0, true);
    }

    // Handle file redirection (simple targets like 2>/tmp/file).
    if is_file_target {
        if let Some(ShellToken::Str(text)) = target {
            redirections.push(OutputRedirection {
                target: text.clone(),
                operator,
            });
        }
        // Non-stdout: preserve the redirection in the command.
        if !is_stdout {
            kept.push(ShellToken::Str(format!("{fd}{}", operator.as_str())));
            if let Some(ShellToken::Str(text)) = target {
                kept.push(ShellToken::Str(text.clone()));
            }
        }
        return outcome(skip_count, false);
    }

    // Handle fd-to-fd redirection (e.g., 2>&1). Only preserve for non-stdout.
    if !is_stdout {
        kept.push(ShellToken::Str(format!("{fd}{}", operator.as_str())));
        if let Some(token) = target {
            kept.push(token.clone());
            return outcome(1, false);
        }
    }

    outcome(0, false)
}

/// `detectCommandSubstitution`.
fn detect_command_substitution(
    prev: Option<&ShellToken>,
    kept: &[ShellToken],
    index: usize,
) -> bool {
    let Some(ShellToken::Str(prev_text)) = prev else {
        return false;
    };
    if prev_text == "$" {
        return true; // Standalone $
    }

    if prev_text.ends_with('$') {
        // Variable assignment pattern (e.g., result=$).
        if prev_text.contains('=') && prev_text.ends_with("=$") {
            return true;
        }

        // Look for text immediately after the closing ).
        let mut depth = 1usize;
        let mut j = index + 1;
        while j < kept.len() && depth > 0 {
            if is_op(&kept[j], "(") {
                depth += 1;
            }
            if is_op(&kept[j], ")") {
                depth -= 1;
                if depth == 0
                    && let Some(ShellToken::Str(after)) = kept.get(j + 1)
                {
                    return !after.starts_with(' ');
                }
            }
            j += 1;
        }
    }
    false
}

/// `needsQuoting`.
fn needs_quoting(text: &str) -> bool {
    // Don't quote file descriptor redirects (e.g., '2>', '2>>').
    if is_fd_redirect_spelling(text) {
        return false;
    }
    if text.chars().any(super::bash_semantics::is_js_whitespace) {
        return true;
    }
    text.chars().count() == 1 && "><|&;()".contains(text)
}

/// `/^\d+>>?$/`.
fn is_fd_redirect_spelling(text: &str) -> bool {
    let stripped = text.strip_suffix(">>").or_else(|| text.strip_suffix('>'));
    match stripped {
        Some(rest) => is_digits(rest),
        None => false,
    }
}

/// `addToken`.
fn add_token(result: &str, token: &str, no_space: bool) -> String {
    if result.is_empty() || no_space {
        return format!("{result}{token}");
    }
    format!("{result} {token}")
}

/// shell-quote's `quote` for a single argument.
fn shell_quote_one(text: &str) -> String {
    if text.is_empty() {
        return "''".to_string();
    }
    let has_double_or_space_or_backslash = text.contains('"')
        || text.contains('\\')
        || text.chars().any(super::bash_semantics::is_js_whitespace);
    let has_single = text.contains('\'');
    if has_double_or_space_or_backslash && !has_single {
        let escaped = text.replace('\'', "\\'");
        return format!("'{escaped}'");
    }
    if text.contains('"') || has_single || text.chars().any(super::bash_semantics::is_js_whitespace)
    {
        let mut out = String::from("\"");
        for c in text.chars() {
            if matches!(c, '"' | '\\' | '$' | '`' | '!') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
        return out;
    }
    // Replace `([A-Za-z]:)?([#!"$&'()*,:;<=>?@[\\\]^`{|}])` with `$1\$2`.
    const CLASS: &str = "#!\"$&'()*,:;<=>?@[\\]^`{|}";
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let drive_prefix = chars[i].is_ascii_alphabetic()
            && chars.get(i + 1) == Some(&':')
            && chars.get(i + 2).is_some_and(|c| CLASS.contains(*c));
        if drive_prefix {
            out.push(chars[i]);
            out.push(':');
            out.push('\\');
            out.push(chars[i + 2]);
            i += 3;
        } else if CLASS.contains(chars[i]) {
            out.push('\\');
            out.push(chars[i]);
            i += 1;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// `reconstructCommand`.
fn reconstruct_command(kept: &[ShellToken], original_cmd: &str) -> String {
    if kept.is_empty() {
        return original_cmd.to_string();
    }

    let mut result = String::new();
    let mut cmd_sub_depth = 0usize;
    let mut in_process_sub = false;

    let mut i = 0usize;
    while i < kept.len() {
        let part = &kept[i];
        let prev = i.checked_sub(1).and_then(|index| kept.get(index));
        let next = kept.get(i + 1);

        // Handle strings.
        if let ShellToken::Str(part_text) = part {
            let has_command_separator =
                part_text.contains('|') || part_text.contains('&') || part_text.contains(';');
            let text = if has_command_separator {
                format!("\"{part_text}\"")
            } else if needs_quoting(part_text) {
                shell_quote_one(part_text)
            } else {
                part_text.clone()
            };

            let ends_with_dollar = text.ends_with('$');
            let next_is_paren = matches!(next, Some(token) if is_op(token, "("));

            let no_space = result.ends_with('(')
                || matches!(prev, Some(ShellToken::Str(prev_text)) if prev_text == "$")
                || matches!(prev, Some(token) if is_op(token, ")"));

            // Special case: add space after <(.
            if result.ends_with("<(") {
                result = format!("{result} {text}");
            } else {
                result = add_token(&result, &text, no_space);
            }

            if ends_with_dollar && next_is_paren {
                // No space is added before the next ( in this case.
            }
            i += 1;
            continue;
        }

        // Handle operators; comments have no `op` and are dropped.
        let op = match part {
            ShellToken::Op(op) => op.as_str(),
            ShellToken::Glob(pattern) => {
                result = add_token(&result, pattern, false);
                i += 1;
                continue;
            }
            ShellToken::Comment(_) => {
                i += 1;
                continue;
            }
            ShellToken::Str(_) => unreachable!(),
        };

        // Handle file descriptor redirects (2>&1).
        if op == ">&"
            && matches!(prev, Some(ShellToken::Str(text)) if is_digits(text))
            && matches!(next, Some(ShellToken::Str(text)) if is_digits(text))
        {
            let prev_text = match prev {
                Some(ShellToken::Str(text)) => text.clone(),
                _ => String::new(),
            };
            let next_text = match next {
                Some(ShellToken::Str(text)) => text.clone(),
                _ => String::new(),
            };
            // Remove the previous number and any preceding space.
            if let Some(last_index) = result.rfind(&prev_text) {
                result = format!("{}{prev_text}{op}{next_text}", &result[..last_index]);
            }
            i += 2; // Skip next
            continue;
        }

        // Handle heredocs.
        if op == "<" && is_op(next.unwrap_or(&ShellToken::Str(String::new())), "<") {
            if let Some(ShellToken::Str(delimiter)) = kept.get(i + 2) {
                result = add_token(&result, delimiter, false);
                i += 3; // Skip << and delimiter
                continue;
            }
        }

        // Handle here-strings (always preserve the operator).
        if op == "<<<" {
            result = add_token(&result, op, false);
            i += 1;
            continue;
        }

        // Handle parentheses.
        if op == "(" {
            let is_cmd_sub = detect_command_substitution(prev, kept, i);

            if is_cmd_sub || cmd_sub_depth > 0 {
                cmd_sub_depth += 1;
                if result.ends_with(' ') {
                    result.pop();
                }
                result.push('(');
            } else if result.ends_with('$') {
                // Handle case like result=$ where $ ends a string.
                if detect_command_substitution(prev, kept, i) {
                    cmd_sub_depth += 1;
                    result.push('(');
                } else {
                    result = add_token(&result, "(", false);
                }
            } else {
                let no_space = result.ends_with("<(") || result.ends_with('(');
                result = add_token(&result, "(", no_space);
            }
            i += 1;
            continue;
        }

        if op == ")" {
            if in_process_sub {
                in_process_sub = false;
                result.push(')'); // Add the closing paren for process substitution
                i += 1;
                continue;
            }
            if cmd_sub_depth > 0 {
                cmd_sub_depth -= 1;
            }
            result.push(')'); // No space before )
            i += 1;
            continue;
        }

        // Handle process substitution.
        if op == "<(" {
            in_process_sub = true;
            result = add_token(&result, op, false);
            i += 1;
            continue;
        }

        // All other operators.
        if matches!(op, "&&" | "||" | "|" | ";" | ">" | ">>" | "<") {
            result = add_token(&result, op, false);
        }
        i += 1;
    }

    let trimmed = super::bash_semantics::js_trim(&result);
    if trimmed.is_empty() {
        original_cmd.to_string()
    } else {
        trimmed.to_string()
    }
}































































































































































































































 
