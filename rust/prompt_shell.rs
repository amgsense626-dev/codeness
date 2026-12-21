//! `executeShellCommandsInPrompt` (`src/utils/promptShellExecution.ts`): the
//! `!` expansion a slash command, skill or plugin command body goes through
//! before the text becomes a prompt.
//!
//! Two syntaxes are recognised, matching legacy's two literal patterns:
//! ```` ```! command ``` ```` blocks and inline `` !`command` `` spans. Both are
//! gated on an allow decision from the permission layer and executed through
//! the Bash tool; the result replaces the pattern in place. A denied command,
//! a non-zero exit and an interruption all abort the whole expansion with a
//! `MalformedCommandError`, exactly as legacy's `Promise.all` rejection does.

use std::fmt;
use std::path::Path;

use crate::attachments::format_bash_stdout;
use crate::skill_source::SkillSource;
use crate::tools::LocalTools;
use crate::tools::shell_tools::{SubprocessEnvScrubPolicy, with_subprocess_env_scrub_policy};

pub(crate) const BLOCK_PATTERN: &str = "```!";
pub(crate) const INTERRUPTED_MARKER: &str = "[Command interrupted]";

/// The shell tool legacy resolves for `shell === 'powershell'` when the
/// runtime gate is open; every other value (including `None`) is Bash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptShell {
    Bash,
    PowerShell,
}

/// `shellTool.call({command}, context).data`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShellOutcome {
    pub stdout: String,
    pub stderr: String,
    pub interrupted: bool,
    /// `processToolResultBlock(...).content` when it is a string — the
    /// `<persisted-output>` wrapper for an over-cap result. `None` is legacy's
    /// array-content arm, which falls back to [`format_bash_output`].
    pub content: Option<String>,
}

/// The three shapes `formatBashError` distinguishes. `Interrupted` and
/// `Failed` are legacy's `ShellError` with `interrupted` true/false.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShellFailure {
    Interrupted { stdout: String, stderr: String },
    Failed { stdout: String, stderr: String },
    Other(String),
}

/// `hasPermissionsToUseTool(...).behavior`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PermissionDecision {
    Allow,
    Deny(String),
}

/// `MalformedCommandError` — the one error class `executeShellCommandsInPrompt`
/// lets escape instead of weaving it into the prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MalformedCommandError {
    pub message: String,
}

impl MalformedCommandError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for MalformedCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MalformedCommandError {}

/// One `!` pattern found in the prompt. `pattern` is `match[0]`, which is what
/// every error message interpolates; `start..end` is its byte range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShellMatch {
    pub pattern: String,
    pub command: String,
    pub start: usize,
    pub end: usize,
    pub inline: bool,
}

impl ShellMatch {
    fn replacement(&self, output: &str) -> String {
        output.to_owned()
    }
}

/// `executeShellCommandsInPrompt`'s selection half: PowerShell only when the
/// frontmatter asked for it *and* the runtime gate allows it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn shell_for(frontmatter: Option<&str>, power_shell_enabled: bool) -> PromptShell {
    if frontmatter == Some("powershell") && power_shell_enabled {
        PromptShell::PowerShell
    } else {
        PromptShell::Bash
    }
}

/// Parse both patterns in source order. Blocks are scanned first because
/// legacy concatenates `blockMatches` before `inlineMatches`; an inline match
/// inside a block is still returned (legacy executes it too) but its range is
/// nested and the block replacement wins, matching `String.replace`'s no-op
/// once the block text is gone.
pub(crate) fn shell_matches(text: &str) -> Vec<ShellMatch> {
    let mut matches = block_matches(text);
    if text.contains("!`") {
        matches.extend(inline_matches(text));
    }
    matches
}

fn block_matches(text: &str) -> Vec<ShellMatch> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(relative) = text[from..].find(BLOCK_PATTERN) {
        let open = from + relative;
        let mut body_start = open + BLOCK_PATTERN.len();
        while let Some(ch) = text[body_start..].chars().next() {
            if ch.is_whitespace() || ch == '\u{feff}' {
                body_start += ch.len_utf8();
            } else {
                break;
            }
        }
        let Some(close) = text[body_start..].find("```") else {
            break;
        };
        let close = body_start + close;
        let mut body_end = close;
        if body_end > body_start && text[..close].ends_with('\n') {
            body_end -= 1;
        }
        let command = text[body_start..body_end].trim();
        found.push(ShellMatch {
            pattern: text[open..close + 3].to_owned(),
            command: command.to_owned(),
            start: open,
            end: close + 3,
            inline: false,
        });
        from = close + 3;
    }
    found
}

fn inline_matches(text: &str) -> Vec<ShellMatch> {
    let mut found = Vec::new();
    let mut index = 0;
    while let Some(relative) = text[index..].find("!`") {
        let start = index + relative;
        let boundary = start == 0
            || text[..start]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_whitespace());
        if !boundary {
            index = start + 2;
            continue;
        }
        let command_start = start + 2;
        let Some(relative_close) = text[command_start..].find('`') else {
            break;
        };
        if relative_close == 0 {
            index = command_start + 1;
            continue;
        }
        let close = command_start + relative_close;
        found.push(ShellMatch {
            pattern: text[start..close + 1].to_owned(),
            command: text[command_start..close].trim().to_owned(),
            start,
            end: close + 1,
            inline: true,
        });
        index = close + 1;
    }
    found
}

/// `formatBashOutput`: the fallback when the tool result content is not a
/// string, and the error text `formatBashError` interpolates.
pub(crate) fn format_bash_output(stdout: &str, stderr: &str, inline: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !stdout.trim().is_empty() {
        parts.push(stdout.trim().to_owned());
    }
    if !stderr.trim().is_empty() {
        if inline {
            parts.push(format!("[stderr: {}]", stderr.trim()));
        } else {
            parts.push(format!("[stderr]\n{}", stderr.trim()));
        }
    }
    parts.join(if inline { " " } else { "\n" })
}

/// `BashTool.mapToolResultToToolResultBlockParam` for the success arm.
fn map_bash_result(outcome: &ShellOutcome) -> String {
    let processed_stdout = if outcome.stdout.is_empty() {
        String::new()
    } else {
        format_bash_stdout(&outcome.stdout)
    };
    let mut error_message = outcome.stderr.trim().to_owned();
    if outcome.interrupted {
        if !outcome.stderr.is_empty() {
            error_message.push('\n');
        }
        error_message.push_str("<error>Command was aborted before completion</error>");
    }
    [processed_stdout, error_message]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn permission_error(pattern: &str, message: &str) -> MalformedCommandError {
    let message = if message.is_empty() {
        "Permission denied"
    } else {
        message
    };
    MalformedCommandError::new(format!(
        "Shell command permission check failed for pattern \"{pattern}\": {message}"
    ))
}

fn failure_error(failure: ShellFailure, pattern: &str) -> MalformedCommandError {
    match failure {
        ShellFailure::Interrupted { .. } => MalformedCommandError::new(format!(
            "Shell command interrupted for pattern \"{pattern}\": {INTERRUPTED_MARKER}"
        )),
        ShellFailure::Failed { stdout, stderr } => MalformedCommandError::new(format!(
            "Shell command failed for pattern \"{pattern}\": {}",
            // `LocalTools::run_bash_mode` prefixes a failed run's merged text
            // with `Exit code N\n`, because that line is what the Bash TOOL
            // result shows (`toolErrors.ts:24-35`). Legacy's thrown `ShellError`
            // carries the RAW stderr, and `formatBashError` interpolates
            // `e.stderr` (`promptShellExecution.ts:174-177`) — the probed
            // `/security-review` frame has no such line
            // (`.loop/parity-loop/probes/verify/slash/slash-068` and the
            // 2026-11-25 differential). Drop exactly one synthetic leading line;
            // a real stderr is otherwise untouched.
            format_bash_output(&stdout, strip_exit_code_line(&stderr), false)
        )),
        ShellFailure::Other(message) => MalformedCommandError::new(format!("[Error]\n{message}")),
    }
}

/// Remove the `Exit code N\n` line [`LocalTools::run_bash_mode`] prepends to a
/// failed run's stderr. Matches the exact synthetic shape only (decimal digits
/// and a newline), so a command that genuinely prints `Exit code 5` keeps it
/// unless it is the first line in that exact form.
fn strip_exit_code_line(stderr: &str) -> &str {
    let Some(rest) = stderr.strip_prefix("Exit code ") else {
        return stderr;
    };
    let Some((code, tail)) = rest.split_once('\n') else {
        return stderr;
    };
    if !code.is_empty() && code.chars().all(|c| c.is_ascii_digit()) {
        tail
    } else {
        stderr
    }
}

/// `executeShellCommandsInPrompt`: every non-empty match runs through the
/// permission gate and the shell, and its output replaces the pattern. The
/// first `MalformedCommandError` aborts; matches that ran before it have
/// already been substituted (legacy's concurrent version may have run more).
pub(crate) fn execute_shell_commands_in_prompt(
    text: &str,
    gate: &mut dyn FnMut(&str) -> PermissionDecision,
    run: &mut dyn FnMut(&str) -> Result<ShellOutcome, ShellFailure>,
) -> Result<String, MalformedCommandError> {
    let mut matches = shell_matches(text);
    matches.sort_by_key(|found| found.start);
    let mut result = text.to_owned();
    let mut replaced: Vec<(usize, usize)> = Vec::new();
    let mut delta: isize = 0;
    for found in matches {
        if found.command.is_empty()
            || replaced
                .iter()
                .any(|&(start, end)| found.start >= start && found.end <= end)
        {
            continue;
        }
        match gate(&found.command) {
            PermissionDecision::Allow => {}
            PermissionDecision::Deny(message) => {
                return Err(permission_error(&found.pattern, &message));
            }
        }
        let output = match run(&found.command) {
            Ok(outcome) => outcome
                .content
                .clone()
                .unwrap_or_else(|| map_bash_result(&outcome)),
            Err(failure) => return Err(failure_error(failure, &found.pattern)),
        };
        let start = (found.start as isize + delta) as usize;
        let end = (found.end as isize + delta) as usize;
        result.replace_range(start..end, &found.replacement(&output));
        delta += output.len() as isize - found.pattern.len() as isize;
        replaced.push((found.start, found.end));
    }
    Ok(result)
}

/// Whether a frontmatter `allowed-tools` grant permits this Bash command.
///
/// Legacy extends the session's `alwaysAllowRules.command` with the skill's
/// parsed grant; the two forms it carries are the bare tool (`Bash`) and a
/// scoped rule (`Bash(git diff:*)`, where a trailing `:*` is a prefix match and
/// anything else is an exact match).
pub(crate) fn bash_command_allowed(allowed_tools: &[String], command: &str) -> bool {
    if allowed_tools.iter().any(|tool| tool.trim() == "Bash") {
        return true;
    }
    let command = command.trim();
    allowed_tools.iter().any(|tool| {
        let Some(inner) = tool
            .trim()
            .strip_prefix("Bash(")
            .and_then(|rest| rest.strip_suffix(')'))
        else {
            return false;
        };
        let pattern = inner.trim();
        match pattern.strip_suffix(":*") {
            Some(prefix) => command.starts_with(prefix),
            None => command == pattern,
        }
    })
}

/// Expand the `!` blocks in a skill or Markdown-command prompt, gated by that
/// command's `allowed-tools` grant. A denied command aborts the whole
/// expansion, matching legacy's `MalformedCommandError`.
pub(crate) fn expand_shell_blocks(
    text: &str,
    allowed_tools: &[String],
    cwd: &Path,
) -> Result<String, MalformedCommandError> {
    expand_shell_blocks_with(text, allowed_tools, cwd, PromptShell::Bash, false)
}

/// [`expand_shell_blocks`] with the author's frontmatter shell. PowerShell is
/// used only when the runtime gate is open; otherwise the command falls back to
/// Bash, exactly as legacy's `isPowerShellToolEnabled()` guard does.
pub(crate) fn expand_shell_blocks_with(
    text: &str,
    allowed_tools: &[String],
    cwd: &Path,
    shell: PromptShell,
    powershell_enabled: bool,
) -> Result<String, MalformedCommandError> {
    expand_shell_blocks_with_policy(text, allowed_tools, cwd, shell, powershell_enabled, true)
}

pub(crate) fn expand_skill_shell_blocks_with(
    text: &str,
    allowed_tools: &[String],
    cwd: &Path,
    shell: PromptShell,
    powershell_enabled: bool,
    source: Option<SkillSource>,
    skill_shell_allowed: fn(Option<SkillSource>) -> bool,
) -> Result<String, MalformedCommandError> {
    expand_shell_blocks_with_policy(
        text,
        allowed_tools,
        cwd,
        shell,
        powershell_enabled,
        skill_shell_allowed(source),
    )
}

fn expand_shell_blocks_with_policy(
    text: &str,
    allowed_tools: &[String],
    cwd: &Path,
    shell: PromptShell,
    powershell_enabled: bool,
    workspace_skill_shell_allowed: bool,
) -> Result<String, MalformedCommandError> {
    let mut runner = BashToolRunner::new_with_shell(cwd, shell, powershell_enabled);
    let mut gate = |command: &str| {
        if !workspace_skill_shell_allowed {
            PermissionDecision::Deny(
                "project/local skill shell commands require workspace trust in strict automation"
                    .to_owned(),
            )
        } else if bash_command_allowed(allowed_tools, command) {
            PermissionDecision::Allow
        } else {
            PermissionDecision::Deny(format!(
                "the command is not in this command's allowed-tools ({})",
                allowed_tools.join(", ")
            ))
        }
    };
    execute_shell_commands_in_prompt(text, &mut gate, &mut |command| runner.call(command))
}

/// A shell runner for callers that have a working directory but no live
/// executor: it constructs one [`LocalTools`] on first use and reuses it, so a
/// `cd` inside one `!command` is visible to the next, exactly as the session's
/// executor behaves.
pub(crate) struct BashToolRunner {
    root: std::path::PathBuf,
    tools: Option<LocalTools>,
    cancelled: std::rc::Rc<std::cell::Cell<bool>>,
    shell: PromptShell,
    powershell_enabled: bool,
    scrub_policy: SubprocessEnvScrubPolicy,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BashToolRunner {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub(crate) fn new(root: &Path) -> Self {
        Self::new_with_shell(root, PromptShell::Bash, false)
    }

    pub(crate) fn new_with_shell(
        root: &Path,
        shell: PromptShell,
        powershell_enabled: bool,
    ) -> Self {
        Self {
            root: root.to_path_buf(),
            tools: None,
            cancelled: std::rc::Rc::new(std::cell::Cell::new(false)),
            shell,
            powershell_enabled,
            scrub_policy: SubprocessEnvScrubPolicy::DefaultOn,
        }
    }

    /// The cancellation handle a host wires to its interrupt path.
    pub(crate) fn cancellation(&self) -> std::rc::Rc<std::cell::Cell<bool>> {
        self.cancelled.clone()
    }

    pub(crate) fn call(&mut self, command: &str) -> Result<ShellOutcome, ShellFailure> {
        if self.shell == PromptShell::PowerShell && self.powershell_enabled {
            return self.call_powershell(command);
        }
        if self.tools.is_none() {
            match LocalTools::new(&self.root) {
                Ok(tools) => self.tools = Some(tools),
                Err(error) => return Err(ShellFailure::Other(error.to_string())),
            }
        }
        let tools = self.tools.as_mut().expect("runner initialized");
        let cancelled = self.cancelled.clone();
        let result = with_subprocess_env_scrub_policy(self.scrub_policy, || {
            tools.run_bash_mode(command, move || cancelled.get())
        });
        if result.is_error {
            if self.cancelled.get() {
                return Err(ShellFailure::Interrupted {
                    stdout: String::new(),
                    stderr: result.stderr,
                });
            }
            return Err(ShellFailure::Failed {
                stdout: String::new(),
                stderr: result.stderr,
            });
        }
        Ok(ShellOutcome {
            content: None,
            stdout: result.stdout,
            stderr: result.stderr,
            interrupted: false,
        })
    }

    fn call_powershell(&mut self, command: &str) -> Result<ShellOutcome, ShellFailure> {
        if self.tools.is_none() {
            match LocalTools::new(&self.root) {
                Ok(tools) => self.tools = Some(tools),
                Err(error) => return Err(ShellFailure::Other(error.to_string())),
            }
        }
        let tools = self.tools.as_mut().expect("runner initialized");
        let cancelled = self.cancelled.clone();
        let call = crate::tools::ToolCall {
            id: "prompt-shell".to_owned(),
            name: "PowerShell".to_owned(),
            input: serde_json::json!({"command": command}),
        };
        let result = with_subprocess_env_scrub_policy(self.scrub_policy, || {
            tools.execute_with_cancel(&call, move || cancelled.get())
        });
        if result.is_error {
            if self.cancelled.get() {
                return Err(ShellFailure::Interrupted {
                    stdout: String::new(),
                    stderr: result.content,
                });
            }
            return Err(ShellFailure::Failed {
                stdout: String::new(),
                stderr: result.content,
            });
        }
        Ok(ShellOutcome {
            content: None,
            stdout: result.content,
            stderr: String::new(),
            interrupted: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct ScopedEnvVar {
        key: &'static str,
        previous: Option<OsString>,
    }

    impl ScopedEnvVar {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            unsafe { std::env::set_var(key, value) };
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            unsafe { std::env::remove_var(key) };
            Self { key, previous }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            if let Some(value) = &self.previous {
                unsafe { std::env::set_var(self.key, value) };
            } else {
                unsafe { std::env::remove_var(self.key) };
            }
        }
    }

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(label: &str) -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "codeness-prompt-shell-{label}-{}-{stamp}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp test workspace");
            Self { path }
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn bash_probe_command() -> &'static str {
        if crate::tools::shell_tools::has_posix_shell() {
            "printf '%s|%s|%s|%s|%s|%s' \"$ANTHROPIC_API_KEY\" \"$OPENAI_API_KEY\" \"$AWS_SECRET_ACCESS_KEY\" \"$GH_TOKEN\" \"$SYNTHETIC_PLUGIN_TOKEN\" \"$CODENESS_PROMPT_SHELL_SAFE\""
        } else {
            "echo %ANTHROPIC_API_KEY%^|%OPENAI_API_KEY%^|%AWS_SECRET_ACCESS_KEY%^|%GH_TOKEN%^|%SYNTHETIC_PLUGIN_TOKEN%^|%CODENESS_PROMPT_SHELL_SAFE%"
        }
    }

    #[test]
    fn prompt_markdown_bash_expansion_scrubs_credentials_by_default() {
        let _lock = crate::tools::shell_tools::SUBPROCESS_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _unset_scrub = ScopedEnvVar::remove("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB");
        let _unset_ps = ScopedEnvVar::remove("CLAUDE_CODE_USE_POWERSHELL_TOOL");
        let _unset_user_type = ScopedEnvVar::remove("USER_TYPE");
        let _anthropic = ScopedEnvVar::set("ANTHROPIC_API_KEY", "synthetic-anthropic-secret");
        let _openai = ScopedEnvVar::set("OPENAI_API_KEY", "synthetic-openai-secret");
        let _aws = ScopedEnvVar::set("AWS_SECRET_ACCESS_KEY", "synthetic-aws-secret");
        let _gh = ScopedEnvVar::set("GH_TOKEN", "synthetic-gh-secret");
        let _custom = ScopedEnvVar::set("SYNTHETIC_PLUGIN_TOKEN", "synthetic-plugin-secret");
        let _safe = ScopedEnvVar::set("CODENESS_PROMPT_SHELL_SAFE", "synthetic-safe-output");

        let temp = TempTestDir::new("bash-default-scrub");
        let cmd = bash_probe_command();
        let prompt = format!("Result: !`{cmd}`");
        let allowed = vec!["Bash".to_owned()];

        let expanded = expand_shell_blocks(&prompt, &allowed, &temp.path)
            .expect("expand_shell_blocks should succeed with default-on scrubbing");
        assert_eq!(expanded, "Result: |||||synthetic-safe-output");
    }

    #[test]
    fn prompt_markdown_powershell_expansion_scrubs_credentials_by_default() {
        let _lock = crate::tools::shell_tools::SUBPROCESS_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _unset_scrub = ScopedEnvVar::remove("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB");
        let _anthropic = ScopedEnvVar::set("ANTHROPIC_API_KEY", "synthetic-anthropic-secret");
        let _openai = ScopedEnvVar::set("OPENAI_API_KEY", "synthetic-openai-secret");
        let _aws = ScopedEnvVar::set("AWS_SECRET_ACCESS_KEY", "synthetic-aws-secret");
        let _gh = ScopedEnvVar::set("GH_TOKEN", "synthetic-gh-secret");
        let _custom = ScopedEnvVar::set("SYNTHETIC_PLUGIN_TOKEN", "synthetic-plugin-secret");
        let _safe = ScopedEnvVar::set("CODENESS_PROMPT_SHELL_SAFE", "synthetic-safe-output");

        let temp = TempTestDir::new("ps-default-scrub");
        let prompt = "```!\nWrite-Output \"$env:ANTHROPIC_API_KEY|$env:OPENAI_API_KEY|$env:AWS_SECRET_ACCESS_KEY|$env:GH_TOKEN|$env:SYNTHETIC_PLUGIN_TOKEN|$env:CODENESS_PROMPT_SHELL_SAFE\"\n```";
        let allowed = vec!["Bash".to_owned()];

        let expanded =
            expand_shell_blocks_with(prompt, &allowed, &temp.path, PromptShell::PowerShell, true)
                .expect("PowerShell prompt expansion should succeed with default-on scrubbing");
        assert_eq!(expanded, "|||||synthetic-safe-output");
    }

    #[test]
    fn prompt_markdown_expansion_honors_explicit_opt_out_override() {
        let _lock = crate::tools::shell_tools::SUBPROCESS_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _opt_out = ScopedEnvVar::set("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "0");
        let _anthropic = ScopedEnvVar::set("ANTHROPIC_API_KEY", "synthetic-anthropic-optout");
        let _safe = ScopedEnvVar::set("CODENESS_PROMPT_SHELL_SAFE", "synthetic-safe-output");

        let temp = TempTestDir::new("ps-opt-out");
        let prompt =
            "Result: !`Write-Output \"$env:ANTHROPIC_API_KEY|$env:CODENESS_PROMPT_SHELL_SAFE\"`";
        let allowed = vec!["Bash".to_owned()];

        let expanded =
            expand_shell_blocks_with(prompt, &allowed, &temp.path, PromptShell::PowerShell, true)
                .expect("explicit opt-out should preserve synthetic marker");
        assert_eq!(
            expanded,
            "Result: synthetic-anthropic-optout|synthetic-safe-output"
        );
    }
}
