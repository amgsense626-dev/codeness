//! `src/tools/BashTool/shouldUseSandbox.ts` — the per-command decision of
//! whether a Bash / PowerShell invocation runs inside the sandbox.
//!
//! Legacy exports one function, `shouldUseSandbox(input)`, plus the private
//! `containsExcludedCommand(command)` helper. `src/utils/Shell.ts:171-259`
//! consumes the result as `useSandbox`, `BashTool.tsx:896` feeds it to the
//! shell runner, `bashPermissions.ts:1834` and
//! `utils/permissions/permissions.ts:1098,1193` consult it for the
//! auto-allow-if-sandboxed path, and `BashPermissionRequest.tsx:276` uses it
//! to label the prompt. Every one of those call sites is a behaviour this
//! module exists to reproduce.
//!
//! The port keeps legacy's branch order exactly and injects every ambient
//! fact, because the legacy function reaches into three singletons
//! (`SandboxManager`, `getSettings_DEPRECATED`, growthbook). [`SandboxGate`]
//! carries what the tool *input* supplies; [`SandboxGateSettings`] carries
//! what settings supply.
//!
//! ## What the gate cannot decide on its own
//!
//! Branch 1 is `SandboxManager.isSandboxingEnabled()`, which folds in
//! `isSupportedPlatform()`, `checkDependencies()` and the undocumented
//! `sandbox.enabledPlatforms`. Those are host probes, owned by
//! `crate::sandbox::is_sandboxing_enabled` (which takes them as arguments) and
//! by `commands.rs::SandboxHost::detect`, not by this file. Callers pass the
//! already-computed boolean as [`SandboxGateSettings::sandboxing_enabled`].

// Absolute paths rather than `super::`, so this file is compilable from
// wherever its `mod` declaration sits: `rust/tools/mod.rs` once the
// orchestrator hoists it, and from `rust/tools/shell_tools.rs` (a `#[path]`
// declaration) until then. See the note above the declaration.
use crate::permission_rules::{
    ShellPermissionRule, match_wildcard_pattern, parse_permission_rule,
};
use crate::sandbox::{SettingsView, are_unsandboxed_commands_allowed, get_excluded_commands};
use crate::tools::bash_semantics::split_command_deprecated;
use crate::tools::path_validation::strip_safe_wrappers;
use serde_json::Value;

/// `BINARY_HIJACK_VARS = /^(LD_|DYLD_|PATH$)/`
/// (`src/tools/BashTool/bashPermissions.ts:708`).
///
/// The blocklist the excludedCommands matcher hands to
/// [`strip_all_leading_env_vars`]: these variables can load code or libraries,
/// so a command that sets one is NOT stripped down to its bare program name.
/// Verified against the oracle: `LD_PRELOAD=/x docker ps` and
/// `PATH=/x docker ps` do not match `docker:*`, while `LS_COLORS=x ls` does
/// collapse to `ls`.
fn is_binary_hijack_var(name: &str) -> bool {
    name.starts_with("LD_") || name.starts_with("DYLD_") || name == "PATH"
}

/// Consumes `[ \t]+` from `at`, returning the index after it.
fn skip_horizontal(chars: &[char], at: usize) -> usize {
    let mut k = at;
    while matches!(chars.get(k), Some(' ') | Some('\t')) {
        k += 1;
    }
    k
}

/// The `NAME` captured by legacy's `ENV_VAR_PATTERN`
/// (`bashPermissions.ts:760`): `[A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?`,
/// ending just before `\+?=`. Returns the name and the index of the `+`/`=`.
fn match_env_var_name(chars: &[char]) -> Option<(String, usize)> {
    let end = chars.len();
    let mut i = 0;
    if i >= end || !(chars[i].is_ascii_alphabetic() || chars[i] == '_') {
        return None;
    }
    i += 1;
    while i < end && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
        i += 1;
    }
    if chars.get(i) == Some(&'[') {
        let mut j = i + 1;
        while j < end && chars[j] != ']' {
            j += 1;
        }
        if j >= end {
            return None; // no closing bracket: the subscript class cannot match
        }
        i = j + 1;
    }
    Some((chars[..i].iter().collect(), i))
}

/// One `NAME=value ` prefix unit of legacy's
/// ```text
/// /^([A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?)\+?=(?:'[^'\n\r]*'
///   |"(?:\\.|[^"$`\\\n\r])*" | \\. | [^ \t\n\r$`;|&()<>\\"'"])*[ \t]+/
/// ```
/// reporting the variable name and the consumed length. The value classes are
/// deliberately broader than `path_validation`'s allow-rule pattern: `=`, `+`,
/// `@`, `~`, `,` must match (otherwise `FOO=a=b denied` trivially bypasses a
/// deny), while shell-injection characters (`$`, backtick, `;`, `|`, `&`,
/// parens, redirects, quotes, backslash) and any whitespace end the value. The
/// trailing whitespace is horizontal-only, which the legacy comment marks
/// load-bearing.
fn match_env_var_assignment(command: &str) -> Option<(String, usize)> {
    let chars: Vec<char> = command.chars().collect();
    let (name, mut i) = match_env_var_name(&chars)?;
    if chars.get(i) == Some(&'+') {
        i += 1;
    }
    if chars.get(i) != Some(&'=') {
        return None;
    }
    i += 1;

    // The value: a run of segments, each branch of the alternation matching at
    // least one character, so the loop always progresses or stops.
    loop {
        let Some(&ch) = chars.get(i) else { break };
        match ch {
            '\'' => {
                i += 1;
                // '[^'\n\r]*' then the closing quote; no closing quote means
                // this branch fails, and the other branches cannot start at a
                // quote, so the whole pattern stops here.
                let mut closed = false;
                while let Some(&c) = chars.get(i) {
                    if c == '\'' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    if matches!(c, '\n' | '\r') {
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    break;
                }
            }
            '"' => {
                let start = i;
                i += 1;
                let mut closed = false;
                while let Some(&c) = chars.get(i) {
                    match c {
                        '"' => {
                            closed = true;
                            i += 1;
                            break;
                        }
                        '\\' => {
                            // \\. — a line terminator cannot be escaped here
                            if matches!(chars.get(i + 1), Some(x) if *x != '\n' && *x != '\r') {
                                i += 2;
                            } else {
                                break;
                            }
                        }
                        // [^"$`\\\n\r]
                        '\n' | '\r' | '$' | '`' => break,
                        _ => i += 1,
                    }
                }
                if !closed {
                    i = start;
                    break;
                }
            }
            '\\' => {
                if matches!(chars.get(i + 1), Some(x) if *x != '\n' && *x != '\r') {
                    i += 2;
                } else {
                    break;
                }
            }
            // [^ \t\n\r$`;|&()<>\\"'"]
            c if !matches!(
                c,
                ' ' | '\t'
                    | '\n'
                    | '\r'
                    | '$'
                    | '`'
                    | ';'
                    | '|'
                    | '&'
                    | '('
                    | ')'
                    | '<'
                    | '>'
                    | '\\'
                    | '"'
                    | '\''
            ) =>
            {
                i += 1;
            }
            _ => break,
        }
    }

    // [ \t]+ must follow the value.
    let after = skip_horizontal(&chars, i);
    if after == i {
        return None;
    }
    Some((name, after))
}

/// `stripCommentLines` as used by both strippers
/// (`bashPermissions.ts:941-963`): drop blank and `#`-only lines; when every
/// line is a comment, keep the original text.
fn strip_comment_lines(command: &str) -> String {
    let kept: Vec<&str> = command
        .split('\n')
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        })
        .collect();
    if kept.is_empty() {
        return command.to_string();
    }
    kept.join("\n")
}

/// `stripAllLeadingEnvVars(command, BINARY_HIJACK_VARS)`
/// (`bashPermissions.ts:733-776`) with the blocklist the excludedCommands
/// matcher passes. A blocked variable stops the loop *after* that round's
/// comment strip, so the assignment stays in the result.
fn strip_all_leading_env_vars(command: &str) -> String {
    let mut stripped = command.to_string();
    let mut previous = String::new();
    while stripped != previous {
        previous = stripped.clone();
        stripped = strip_comment_lines(&stripped);
        let Some((name, consumed)) = match_env_var_assignment(&stripped) else {
            continue;
        };
        if is_binary_hijack_var(&name) {
            break;
        }
        stripped = stripped.chars().skip(consumed).collect();
    }
    stripped.trim().to_string()
}

/// Every variant of `command` the excludedCommands matcher tries: the text
/// itself plus the fixed-point closure of the two strippers
/// (`shouldUseSandbox.ts:82-101`). Order is preserved: legacy iterates
/// candidates inside the pattern loop and returns on the first hit, so the
/// sequence is part of the observable behaviour when several patterns match.
fn match_candidates(command: &str, user_type_is_ant: bool) -> Vec<String> {
    let mut candidates = vec![command.to_string()];
    let mut start = 0usize;
    while start < candidates.len() {
        let end = candidates.len();
        for index in start..end {
            let cmd = candidates[index].clone();
            for variant in [
                strip_all_leading_env_vars(&cmd),
                strip_safe_wrappers(&cmd, user_type_is_ant),
            ] {
                if !candidates.iter().any(|seen| seen == &variant) {
                    candidates.push(variant);
                }
            }
        }
        start = end;
    }
    candidates
}

/// The ant-only dynamic blocklist from
/// `getFeatureValue_CACHED_MAY_BE_STALE('tengu_sandbox_disabled_commands')`,
/// legacy default `{ commands: [], substrings: [] }`. Injected: growthbook is
/// not this layer's business, and the list is only consulted for
/// `USER_TYPE=ant` builds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisabledCommands {
    pub commands: Vec<String>,
    pub substrings: Vec<String>,
}

/// The settings-derived half of the gate: what
/// `SandboxManager`/`getSettings_DEPRECATED` answer for this session, fixed
/// once so the per-call inputs borrow from it.
#[derive(Clone, Debug, Default)]
pub struct SandboxGateSettings {
    /// `SandboxManager.isSandboxingEnabled()` — the whole-platform answer,
    /// already folding in `isSupportedPlatform()`, `checkDependencies()` and
    /// `enabledPlatforms`. See the module docs for why it is an input.
    pub sandboxing_enabled: bool,
    /// `settings.sandbox.allowUnsandboxedCommands ?? true`.
    pub allow_unsandboxed_commands: bool,
    /// `settings.sandbox.excludedCommands ?? []`.
    pub excluded_commands: Vec<String>,
    /// `process.env.USER_TYPE === 'ant'`.
    pub user_type_is_ant: bool,
    /// `tengu_sandbox_disabled_commands`, ant-only.
    pub disabled_commands: Option<DisabledCommands>,
}

impl SandboxGateSettings {
    /// The settings half of the gate from a merged settings view.
    ///
    /// `sandboxing_enabled` is supplied by the caller (host probes) and
    /// `user_type_is_ant` is read from the process environment, exactly where
    /// legacy reads it.
    pub fn from_settings(merged: &SettingsView, sandboxing_enabled: bool) -> Self {
        Self {
            sandboxing_enabled,
            allow_unsandboxed_commands: crate::sandbox::js_truthy(
                &are_unsandboxed_commands_allowed(merged),
            ),
            excluded_commands: get_excluded_commands(merged),
            user_type_is_ant: std::env::var("USER_TYPE").is_ok_and(|value| value == "ant"),
            disabled_commands: None,
        }
    }
}

/// The tool-call half of the gate — legacy's `Partial<SandboxInput>`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SandboxGate<'a> {
    /// `input.command`, which the tool schema allows to be absent.
    pub command: Option<&'a str>,
    /// `input.dangerouslyDisableSandbox`.
    pub dangerously_disable_sandbox: bool,
}

impl<'a> SandboxGate<'a> {
    /// Read the gate inputs out of a tool input JSON, where the flag lives
    /// exactly where legacy declares it (`BashTool.inputSchema`).
    pub fn from_input(input: &'a Value) -> Self {
        Self {
            command: input.get("command").and_then(Value::as_str),
            dangerously_disable_sandbox: input
                .get("dangerouslyDisableSandbox")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }
}

/// `containsExcludedCommand` (`shouldUseSandbox.ts:21-128`).
///
/// Legacy's NOTE, carried over because it governs how much weight this check
/// may bear:
///
/// > excludedCommands is a user-facing convenience feature, not a security
/// > boundary. It is not a security bug to be able to bypass excludedCommands
/// > — the sandbox permission system (which prompts users) is the actual
/// > security control.
///
/// That is why this port keeps it: it is the user's stated preference for what
/// must never be wrapped. The oracle shows the non-boundary is real rather
/// than theoretical — `FOO=$bar docker ps` escapes the `docker:*` exclusion
/// because `$` terminates an unquoted env value, so the candidate keeps its
/// prefix and the command is sandboxed anyway, while `export FOO=bar && docker
/// ps` is *not* sandboxed because the `&&`-split hands `docker ps` over on its
/// own. Both directions are heuristics. This gate adds no authority the legacy
/// function did not have, and no caller may treat `false` as "approved".
fn contains_excluded_command(command: &str, settings: &SandboxGateSettings) -> bool {
    // 1. ant-only dynamic list. Substring first, then the program name of each
    //    split part.
    if settings.user_type_is_ant
        && let Some(disabled) = &settings.disabled_commands
    {
        for substring in &disabled.substrings {
            if command.contains(substring.as_str()) {
                return true;
            }
        }
        for part in split_command(command) {
            let base = part.trim().split(' ').next().unwrap_or("");
            if !base.is_empty() && disabled.commands.iter().any(|c| c == base) {
                return true;
            }
        }
    }

    // 2. user-configured exclusions from settings.
    if settings.excluded_commands.is_empty() {
        return false;
    }
    // Split compound commands ("docker ps && curl evil.com") so a match on the
    // first subcommand cannot smuggle the rest out of the sandbox.
    let subcommands = split_command(command);
    for subcommand in &subcommands {
        let trimmed = subcommand.trim();
        let candidates = match_candidates(trimmed, settings.user_type_is_ant);
        for pattern in &settings.excluded_commands {
            match parse_permission_rule(pattern) {
                ShellPermissionRule::Prefix(prefix) => {
                    let with_space = format!("{prefix} ");
                    if candidates
                        .iter()
                        .any(|cand| cand == prefix || cand.starts_with(&with_space))
                    {
                        return true;
                    }
                }
                ShellPermissionRule::Exact(exact) => {
                    if candidates.iter().any(|cand| cand == exact) {
                        return true;
                    }
                }
                // `bashPermissions.matchWildcardPattern` forwards to the shared
                // matcher without the case-insensitive flag the PowerShell
                // caller passes.
                ShellPermissionRule::Wildcard(pattern) => {
                    if candidates
                        .iter()
                        .any(|cand| match_wildcard_pattern(pattern, cand, false))
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// `splitCommand_DEPRECATED` under the two `try { … } catch` arms of
/// `containsExcludedCommand`.
///
/// The legacy splitter *can* throw (malformed bash syntax), and legacy maps a
/// throw to "no subcommands" in the ant branch and to `[command]` in the
/// settings branch. The ported splitter returns `Vec::new()` instead of
/// throwing, and a probe of 47 inputs — including `echo $(`, `echo "unterminated`,
/// `if then`, `true && (`, `| a`, `#` and bare whitespace
/// (`.tmp-vim-probe/sandbox-split-throw-probe.ts`) — showed **zero** throws.
/// Empty output is therefore not evidence of a parse failure, so it is passed
/// through as an empty list, which reproduces every probed answer. The catch
/// arms stay unmodelled rather than guessed at.
fn split_command(command: &str) -> Vec<String> {
    split_command_deprecated(command)
}

/// `shouldUseSandbox(input)` — legacy's branch order, exactly:
///
/// 1. `!isSandboxingEnabled()` → `false`
/// 2. `dangerouslyDisableSandbox && areUnsandboxedCommandsAllowed()` → `false`
/// 3. `!input.command` → `false`
/// 4. `containsExcludedCommand(input.command)` → `false`
/// 5. otherwise `true`
///
/// `command` is JS-falsy-tested, so `None` and `Some("")` both take branch 3
/// (the oracle's first corpus column is `false` for every settings shape).
pub fn should_use_sandbox(gate: &SandboxGate<'_>, settings: &SandboxGateSettings) -> bool {
    if !settings.sandboxing_enabled {
        return false;
    }
    if gate.dangerously_disable_sandbox && settings.allow_unsandboxed_commands {
        return false;
    }
    let Some(command) = gate.command.filter(|c| !c.is_empty()) else {
        return false;
    };
    if contains_excluded_command(command, settings) {
        return false;
    }
    true
}

/// The convenience wrapper a shell executor calls: the flag and the command
/// both come out of the tool input JSON. This is the path
/// `crate::tools::shell_tools::evaluate` takes.
pub fn should_use_sandbox_for_input(input: &Value, settings: &SandboxGateSettings) -> bool {
    should_use_sandbox(&SandboxGate::from_input(input), settings)
}


























































































































































































































































































































































































































































































































































































































































































































































 
