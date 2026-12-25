//! Shell execution tools (Bash, PowerShell) and the bounded process runner they
//! share with the search tools.

// `src/utils/shellConfig.ts`. Declared here for the same reason as the gate
// above: the module is this lane's, and a `#[path]` keeps `rust/tools/mod.rs`
// untouched. It is `pub(crate)` because its consumers (doctor / installer)
// live outside this module.
//
// `dead_code` is expected until the doctor/install surface calls it: this is
// the named twin the inventory row asked for, and its tests are the only
// callers today.
#[path = "shell_config.rs"]
#[allow(dead_code)]
pub(crate) mod shell_config;

use self::shell_config::shell_config_paths;
use super::background_tasks::{BackgroundTasks, MAX_TASK_OUTPUT_BYTES};
use super::bash_sandbox_gate::{SandboxGateSettings, should_use_sandbox_for_input};
use super::bash_semantics::ShellToken;
use super::workspace::Workspace;
use crate::sandbox::SettingsView;
use anyhow::{Context, Result, bail};
use std::{
    env, fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    sync::Mutex,
    sync::atomic::{AtomicUsize, Ordering},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) const STREAM_LIMIT: usize = 64 * 1024;
pub(crate) const COMMAND_LIMIT: usize = 16 * 1024;
pub(super) const INCOMPLETE_CAPTURE_NOTICE: &str = "[shell output capture incomplete]";
/// `MAX_PERSISTED_SIZE` (`BashTool.tsx:733`, `PowerShellTool.tsx:596`): the
/// prefix of the source output file copied into `tool-results/`. The source
/// remains intact until a verified artifact can replace it.
const MAX_PERSISTED_SIZE: u64 = 64 * 1024 * 1024;
/// `BASH_MAX_OUTPUT_DEFAULT` / `BASH_MAX_OUTPUT_UPPER_LIMIT`
/// (`src/utils/shell/outputLimits.ts:3-4`).
const BASH_MAX_OUTPUT_DEFAULT: usize = 30_000;
const BASH_MAX_OUTPUT_UPPER_LIMIT: usize = 150_000;
/// Bounded-runner floors for non-tool callers (`file_tools`,
/// `search_tools`, `lsp_tool`), which pass their own explicit timeouts to
/// `run_bounded`. Tool calls take the legacy budgets from
/// [`effective_timeout_ms`], not these.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) const BASH_TIMEOUT: Duration = Duration::from_secs(15);
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) const POWERSHELL_TIMEOUT: Duration = Duration::from_secs(30);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// `head -n 1000` in `getUserSnapshotContent` (`ShellSnapshot.ts:238,243-244,
/// 256,258`). Legacy caps each option/alias section silently — it writes no
/// truncation marker, so neither does this port.
const SNAPSHOT_SECTION_LINE_LIMIT: usize = 1000;
/// `maxBuffer: 1024 * 1024` (`ShellSnapshot.ts:469`) and the size gate in
/// [`create_shell_snapshot_for`]: an over-cap *file* is a failed snapshot, not
/// a truncated one. Only the per-section `head -n 1000` caps truncate.
const SNAPSHOT_MAX_BYTES: u64 = 1024 * 1024;

/// `MAX_TIMEOUT_MS` / `DEFAULT_TIMEOUT_MS` in `src/utils/timeouts.ts:2-3`.
const MAX_TIMEOUT_MS: u64 = 600_000;
const LEGACY_DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// The directory the foreground shell's intermediate `.output` file lives in.
///
/// Legacy writes every foreground Bash/PowerShell call through
/// `TaskOutput`'s file mode, so the sink is `getTaskOutputPath(taskId)` =
/// `<projectTemp>/<session>/tasks/<taskId>.output`
/// (`src/utils/task/diskOutput.ts:49-74`). The live tasks directory in this
/// port is the one [`super::background_tasks::BackgroundTasks`] owns
/// (`<config home>/tasks/<task list>`), and `main.rs` installs it once at
/// registry open. `None` (unit tests, or a build with no task registry) keeps
/// the previous fallback: the sink sits beside the final copy in
/// `tool-results/`. A failed model-facing copy retains the sink for recovery.
static TASK_OUTPUT_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Bind the directory foreground shell sinks are written into.
///
/// `main.rs` calls this once with `BackgroundTasks::tasks_dir()` so the sink
/// matches the task registry the rest of the session uses. A test may call it
/// directly to assert the path; production never changes it after startup,
/// mirroring legacy's memoized `_taskOutputDir`
/// (`diskOutput.ts:49-55`).
pub(crate) fn install_task_output_dir(directory: Option<PathBuf>) {
    if let Ok(mut slot) = TASK_OUTPUT_DIR.lock() {
        *slot = directory;
    }
}

fn task_output_directory() -> Option<PathBuf> {
    TASK_OUTPUT_DIR.lock().ok().and_then(|slot| slot.clone())
}

/// `getPlatform() === 'windows'` half of `isPowerShellToolEnabled()`
/// (`src/utils/shell/shellToolUtils.ts:18-23`). This binary is Windows-only
/// (`main.rs`'s `compile_error!`), but the parameter keeps the pure predicate
/// testable against the legacy table.
fn powershell_tool_enabled_for(
    windows: bool,
    user_type: Option<&str>,
    use_powershell_tool: Option<&str>,
) -> bool {
    if !windows {
        return false;
    }
    if user_type == Some("ant") {
        // Ant defaults ON; only an explicit falsy value opts out.
        !crate::attachments::is_env_defined_falsy(use_powershell_tool)
    } else {
        // External defaults OFF; only an explicit truthy value opts in.
        crate::attachments::is_env_truthy(use_powershell_tool)
    }
}

/// `resolveDefaultShell()` (`src/utils/shell/resolveDefaultShell.ts:12-14`):
/// `settings.defaultShell`, else `'bash'`. The schema validates the enum, and
/// legacy compares against the literal `'powershell'`, so any other value —
/// absent, `'bash'`, or an unrepresentable document — is bash.
fn default_shell_from_settings(settings: Option<&serde_json::Value>) -> &'static str {
    match settings
        .and_then(|settings| settings.get("defaultShell"))
        .and_then(serde_json::Value::as_str)
    {
        Some("powershell") => "powershell",
        _ => "bash",
    }
}

/// `usePowerShell = isPowerShellToolEnabled() && resolveDefaultShell() ===
/// 'powershell'` (`src/utils/processUserInput/processBashCommand.tsx:26`),
/// returning the tool name the `!` path must run.
fn select_bash_mode_shell(
    windows: bool,
    user_type: Option<&str>,
    use_powershell_tool: Option<&str>,
    default_shell: &str,
) -> &'static str {
    if powershell_tool_enabled_for(windows, user_type, use_powershell_tool)
        && default_shell == "powershell"
    {
        "PowerShell"
    } else {
        "Bash"
    }
}

/// `getInitialSettings()` for the one key the `!` path reads. Legacy caches the
/// initial settings for the whole session; resolving per `!` command keeps this
/// port stateless and means a mid-session settings edit is visible slightly
/// sooner than legacy's cache would show it. The flag (`--settings`) is not
/// threaded to the tool boundary; the merged user/project/local/policy chain is
/// the same one every other settings consumer reads.
fn configured_default_shell() -> &'static str {
    let Ok(paths) = crate::config::SettingsPaths::resolve() else {
        return "bash";
    };
    let enabled = crate::config::enabled_setting_sources();
    let policy = crate::config::local_policy_sources(&paths);
    let merged = crate::config::load_settings_with_errors(&paths, &enabled, &policy, None).settings;
    default_shell_from_settings(Some(&merged))
}

/// Parse one `BASH_*_TIMEOUT_MS` value the way legacy's
/// `parseInt(value, 10)` does (`src/utils/timeouts.ts:13-19,31-35`): leading
/// whitespace is skipped, a leading integer prefix is taken (`"12px"` is 12,
/// `"7e3"` is 7, `"0x10"` is 0), and anything with no positive integer prefix
/// (`""`, `"abc"`, `"0"`, `"-5"`) is rejected. A strict `u64` parse would
/// reject `"12px"` and `" 42 "` that legacy accepts, and accept nothing
/// legacy rejects — this keeps the two in step.
fn parse_timeout_env(raw: &str) -> Option<u64> {
    let digits: String = raw
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok().filter(|value| *value > 0)
}

/// `getMaxOutputLength` (`src/utils/shell/outputLimits.ts:6-14`): the byte
/// count of the output file that is returned inline. `BASH_MAX_OUTPUT_LENGTH`
/// goes through `validateBoundedIntEnvVar`: a missing/empty value keeps the
/// 30 000 default, an unparseable or non-positive value also keeps it, and a
/// larger value is capped at 150 000.
pub(crate) fn max_output_length() -> usize {
    max_output_length_for(env::var("BASH_MAX_OUTPUT_LENGTH").ok().as_deref())
}

fn max_output_length_for(raw: Option<&str>) -> usize {
    // Same predicate as `validateBoundedIntEnvVar`, including the `=abc`
    // fall-through and the cap. Kept in `background_tasks` because the task
    // formatter and this reader must never disagree on the parsing rules.
    super::background_tasks::bounded_int_env(
        raw,
        BASH_MAX_OUTPUT_DEFAULT,
        BASH_MAX_OUTPUT_UPPER_LIMIT,
    )
}

/// `getDefaultBashTimeoutMs` (`src/utils/timeouts.ts:8-21`): two minutes,
/// raised by `BASH_DEFAULT_TIMEOUT_MS` via [`parse_timeout_env`].
fn default_timeout_ms() -> u64 {
    env::var("BASH_DEFAULT_TIMEOUT_MS")
        .ok()
        .and_then(|value| parse_timeout_env(&value))
        .unwrap_or(LEGACY_DEFAULT_TIMEOUT_MS)
}

/// `getMaxBashTimeoutMs` (`src/utils/timeouts.ts:28-39`): ten minutes, raised
/// by `BASH_MAX_TIMEOUT_MS` and never below `BASH_DEFAULT_TIMEOUT_MS`.
fn max_timeout_ms() -> u64 {
    let default = default_timeout_ms();
    env::var("BASH_MAX_TIMEOUT_MS")
        .ok()
        .and_then(|value| parse_timeout_env(&value))
        .map_or_else(
            || MAX_TIMEOUT_MS.max(default),
            |maximum| maximum.max(default),
        )
}

/// The effective foreground timeout for one shell call:
/// `timeout || getDefaultTimeoutMs()` for Bash (`BashTool.tsx:860`, passed
/// through unclamped) and `Math.min(timeout || getDefaultTimeoutMs(),
/// getMaxTimeoutMs())` for PowerShell (`PowerShellTool.tsx:698`). Zero and
/// absent both mean "unset", as `timeout || default` does; the caller has
/// already rejected negatives via `non_negative_usize` (legacy's truthy
/// `-5` was an executor leak, not a contract).
fn effective_timeout_ms(name: &str, requested: Option<usize>) -> u64 {
    let explicit = requested
        .filter(|value| *value > 0)
        .map(|value| value as u64);
    match name {
        "PowerShell" => {
            explicit.map_or_else(default_timeout_ms, |value| value.min(max_timeout_ms()))
        }
        _ => explicit.unwrap_or_else(default_timeout_ms),
    }
}

// `getShellConfig` (`src/utils/Shell.ts:139-146`) memoizes the bash provider
// once per session; the provider owns the one shell snapshot legacy's
// `createAndSaveSnapshot` takes at construction. Keep the same lifecycle, and
// cache a failed resolution/snapshot as `None`, so a broken profile cannot
// make every tool call pay the ten second creation timeout.
static SHELL_CONFIG: std::sync::OnceLock<Mutex<Option<Option<ShellConfig>>>> =
    std::sync::OnceLock::new();
static CWD_TRACKING_ID: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShellSnapshot {
    shell: PathBuf,
    path: PathBuf,
}

/// `ShellConfig = { provider }` (`src/utils/Shell.ts:46-48`), reduced to the
/// two facts this process reuses: the discovered POSIX shell and the snapshot
/// that `createBashShellProvider` creates eagerly. This is the named twin of
/// `getShellConfig` ([`get_shell_config`]) and the type
/// [`build_child_with_environment`] takes instead of re-resolving the shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShellConfig {
    shell: PathBuf,
    snapshot: Option<ShellSnapshot>,
}

/// Quote one shell word without invoking a shell while constructing it.
///
/// The legacy provider uses the same single-quote strategy for snapshot paths
/// and command text.  Keeping this helper local also means a path supplied by
/// `CLAUDE_ENV_FILE` cannot turn into an extra command fragment.
fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// `windowsPathToPosixPath` (`src/utils/windowsPaths.ts:128`): the pure
/// converter Git Bash needs for the paths embedded in a Windows command line.
///
/// `C:\Users\foo` -> `/c/Users/foo`, a `\\server\share` UNC path -> the
/// `//server/share` MSYS form, an already-POSIX path is only separator-flipped,
/// and a bare `C:` (no separator) is left as-is because the drive regex
/// requires `[:/\\]` after the letter. Legacy only calls this on Windows; on a
/// POSIX host a real path never contains a drive letter or backslash, so the
/// identity branch is the same value, and calling it unconditionally keeps the
/// port warning-free and single-sourced.
fn windows_path_to_posix_path(path: &str) -> String {
    if path.starts_with("\\\\") {
        return path.replace('\\', "/");
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        if bytes[2] == b'/' || bytes[2] == b'\\' {
            let drive = bytes[0].to_ascii_lowercase() as char;
            return format!("/{drive}{}", path[2..].replace('\\', "/"));
        }
    }
    path.replace('\\', "/")
}

/// Strip a Windows `\\?\` verbatim prefix for a child process's working
/// directory.
///
/// Git Bash (MSYS2) cannot resolve `\\?\C:\...`: it treats the prefix as a
/// literal path segment and the shell exits 1 with no output, so a `Bash` call
/// launched from a canonicalized (verbatim) directory fails silently. The spawn
/// keeps the plain `C:\...` spelling instead. The UNC verbatim form
/// (`\\?\UNC\server\share`) is left untouched, and every POSIX host borrows the
/// path unchanged.
fn strip_verbatim_prefix(path: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            if !rest.to_ascii_lowercase().starts_with("unc\\") {
                return std::borrow::Cow::Owned(PathBuf::from(rest));
            }
        }
    }
    std::borrow::Cow::Borrowed(path)
}

fn shell_path_is_supported(path: &Path) -> bool {
    // A POSIX-spelled absolute path such as `/bin/bash.exe` is NOT a Windows
    // absolute path: `is_file()` resolves it against the current drive and can
    // report true for a completely different binary, or false for the real one.
    // Measured in round 101: the inherited `SHELL` was `/bin/bash.exe`, this
    // predicate accepted it, and every spawn died inside msys with
    // `NtCreateDirectoryObject ... 0xC0000022` -- while the SAME test passed with
    // `SHELL=/bin/bash`, because that spelling happened to resolve through a
    // different branch. Requiring a rooted Windows path (or a bare name that
    // `resolve_shell_value` then searches PATH for) removes the ambiguity.
    if !path.is_absolute() {
        return false;
    }
    if !path.is_file() {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    name == "bash" || name == "zsh" || name == "bash.exe" || name == "zsh.exe"
}

/// Existence is not enough: a shell must also START on this host.
///
/// The `SHELL` variable in a Git-Bash-launched process is the POSIX spelling
/// `/bin/bash`. `shell_path_is_supported` accepts that path (it is a real file
/// with the right name) and the spawn then dies inside msys with
/// `fatal error - NtCreateDirectoryObject(\BaseNamedObjects\msys-2.0S…):
/// 0xC0000022`, because that binary cannot create its namespace under this
/// process's token. Measured in round 101: `runs_commands_in_the_workspace_…`
/// failed twice in a row alone with `exit code: -1073741502` and no stdout,
/// while `SHELL=/bin/bash` made the same test pass.
///
/// So an inherited `SHELL`/`CLAUDE_CODE_SHELL` is only honoured when the binary
/// actually runs. This is the same rule legacy's `findSuitableShell` applies
/// implicitly by execFile-ing the candidate; here it is explicit and cheap (one
/// `--version` with a short bound).
fn shell_starts(path: &Path) -> bool {
    let mut command = Command::new(path);
    command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    scrub_subprocess_environment(&mut command);
    matches!(
        command.status(),
        Ok(status) if status.success()
    )
}

fn resolve_shell_value(value: std::ffi::OsString) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    if shell_path_is_supported(&path) && shell_starts(&path) {
        return Some(path);
    }
    // `CLAUDE_CODE_SHELL=bash` is accepted by Node's execFile lookup even
    // though it is not an absolute path. Resolve bare names through PATH so
    // the Rust provider does not silently drop an explicit override.
    if path.components().count() == 1 {
        let path_env = env::var_os("PATH")?;
        for directory in env::split_paths(&path_env) {
            let candidate = directory.join(&path);
            if shell_path_is_supported(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// The Git-with-Bash shell a Windows host resolves for the `Bash` tool,
/// replicating legacy's `findGitBashPath` / `findSuitableShell` selection
/// (`src/utils/windowsPaths.ts:98`, `src/utils/Shell.ts:73`).
///
/// Legacy's Bash tool is *always* the discovered POSIX shell — on Windows that
/// is git-bash, never `cmd.exe`. Its provider spawns `binShell` directly
/// (`bashProvider.ts:200`), and startup binds `SHELL` to git-bash
/// (`setShellIfWindows`, `windowsPaths.ts:87`), so a Windows `Bash` call runs
/// `$((...))`, `$HOME` (POSIX), `< /dev/null` and single-quote stripping, while
/// `cmd /C` would instead expand `%VAR%`, keep single quotes literal and read
/// `\` as a path separator. An explicit `CLAUDE_CODE_GIT_BASH_PATH` wins next;
/// otherwise the shell is `which bash` on `PATH` (first `bash.exe`, then a bare
/// `bash`), which is the order `whichSync` uses.
fn windows_posix_shell() -> Option<PathBuf> {
    if let Some(value) = env::var_os("CLAUDE_CODE_GIT_BASH_PATH") {
        let path = PathBuf::from(value);
        if shell_path_is_supported(&path) && shell_starts(&path) {
            return Some(path);
        }
    }
    // Legacy's `findGitBashPath` (`windowsPaths.ts:98`) derives `bin/bash.exe`
    // from `whichSync(git)` — `git.exe` normally lives under `bin/` or `cmd/`,
    // one level below that. This host's `git` resolves to `E:\tools\mingit\cmd\git`
    // whose sibling is `cmd/git.exe` (beside-useless: the probe showed
    // `../../bin/bash.exe` does NOT exist there), so that derivation is skipped
    // on failure and falls back to `which bash` on `PATH`.
    if let Some(git_path) = resolve_shell_value_for_git() {
        let candidate = git_path
            .parent()
            .and_then(|parent| parent.parent())
            .map(|parent| parent.join("bin").join("bash.exe"));
        if let Some(candidate) = candidate {
            if shell_path_is_supported(&candidate) && shell_starts(&candidate) {
                return Some(candidate);
            }
        }
    }
    let path_env = env::var_os("PATH")?;
    for directory in env::split_paths(&path_env) {
        for name in ["bash.exe", "bash"] {
            let candidate = directory.join(name);
            if shell_path_is_supported(&candidate) && shell_starts(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// `whichSync(git)` for the git-bash derivation: first `git` found on `PATH`.
/// Returns the resolved path of the executable; `None` when no git is on PATH.
fn resolve_shell_value_for_git() -> Option<PathBuf> {
    let path_env = env::var_os("PATH")?;
    for directory in env::split_paths(&path_env) {
        for name in ["git.exe", "git"] {
            let candidate = directory.join(name);
            if candidate.is_file() {
                let name_ok = candidate
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| {
                        let lower = n.to_ascii_lowercase();
                        lower == "git.exe" || lower == "git"
                    });
                if name_ok {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// `findPowerShell` (`src/utils/shell/powershellDetection.ts:29-63`):
/// PowerShell Core `pwsh` first (7+), then Windows PowerShell `powershell`.
///
/// This is a `PATH` stat sweep, not `which`'s `PATHEXT` machinery: Windows
/// resolves a bare `pwsh` through `.exe` anyway, so checking the explicit
/// `pwsh.exe`/`powershell.exe` spellings first and the extensionless ones
/// second is the same order on this host, and an extensionless POSIX `pwsh` is
/// still found. Legacy's Linux arm probes `/opt/microsoft/powershell/7` when
/// `which` lands on a snap launcher; this CLI is Windows-only, so that branch
/// is not ported.
fn find_powershell() -> Option<PathBuf> {
    let path_env = env::var_os("PATH")?;
    for name in ["pwsh.exe", "pwsh", "powershell.exe", "powershell"] {
        for directory in env::split_paths(&path_env) {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// `findSuitableShell` (`src/utils/Shell.ts:73-137`).
///
/// Legacy's order, kept exactly:
///  1. `CLAUDE_CODE_SHELL`, but only when it names a bash/zsh binary that
///     starts (`isExecutable`'s `X_OK`, then its `--version` fallback —
///     [`shell_starts`] is the same rule);
///  2. `SHELL`, under the same bash/zsh restriction — legacy unshifts it ahead
///     of every discovered candidate before the final `find(isExecutable)`;
///  3. discovery ([`windows_posix_shell`] on Windows: a `git`-derived
///     `bin/bash.exe`, then `bash.exe`/`bash` on `PATH`).
///
/// Legacy's POSIX `/bin`, `/usr/bin`, `/usr/local/bin`, `/opt/homebrew/bin`
/// candidate list is not ported separately: on Windows those spellings are not
/// where a POSIX shell lives, and the `PATH` sweep already visits every host
/// directory. A host with no POSIX shell keeps [`build_child`]'s `cmd /C`
/// fallback instead of legacy's thrown "No suitable shell found", which would
/// turn every Bash call into a tool error on a Git-less Windows box.
fn find_suitable_shell() -> Option<PathBuf> {
    find_suitable_shell_with(
        env::var_os("CLAUDE_CODE_SHELL"),
        env::var_os("SHELL"),
        windows_posix_shell(),
    )
}

/// The ordering half of [`find_suitable_shell`], with its three inputs
/// explicit. Every candidate is validated by the production rule — supported
/// basename plus a binary that actually starts — so a test can drive the order
/// from real files without mutating the process environment. `discovered` is
/// already the product of that validation, but re-checking it keeps the
/// contract uniform.
fn find_suitable_shell_with(
    override_value: Option<std::ffi::OsString>,
    env_shell: Option<std::ffi::OsString>,
    discovered: Option<PathBuf>,
) -> Option<PathBuf> {
    for value in [override_value, env_shell].into_iter().flatten() {
        if let Some(path) = resolve_shell_value(value) {
            return Some(path);
        }
    }
    discovered.filter(|path| shell_path_is_supported(path) && shell_starts(path))
}

/// `getConfigFile` (`src/utils/bash/ShellSnapshot.ts:181-191`): a zsh shell
/// sources `~/.zshrc`, a bash shell `~/.bashrc`, anything else `~/.profile`.
/// The zsh/bash spellings come from [`shell_config_paths`] so the startup-file
/// table has one owner; `ZDOTDIR` therefore moves zsh's file here too, which
/// is `shellConfig.ts`'s rule (the snapshot source hard-coded `homedir()`, but
/// a relocated `ZDOTDIR` is the directory zsh itself reads).
fn shell_config_path(shell: &Path) -> Option<PathBuf> {
    let home = crate::config::home_dir()?;
    let name = shell
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let zdotdir = env::var_os("ZDOTDIR").map(PathBuf::from);
    let paths = shell_config_paths(zdotdir.as_deref(), &home);
    Some(if name.starts_with("zsh") {
        paths.zsh
    } else if name.starts_with("bash") {
        paths.bash
    } else {
        home.join(".profile")
    })
}

fn snapshot_directory() -> Option<PathBuf> {
    let config_home = env::var_os("CODENESS_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| crate::config::home_dir().map(|home| home.join(".codeness")))?;
    Some(config_home.join("shell-snapshots"))
}

/// Quote one shell word exactly as `shell-quote`'s `quote([value])` does
/// (`node_modules/shell-quote/quote.js:3-18`), the function legacy's
/// `ShellSnapshot.ts` uses for every rg path, argument and alias target.
///
/// A strict port rather than [`shell_quote`]: `shell-quote` leaves a safe word
/// bare (`rg`, `/usr/bin/rg`), single-quotes a word carrying whitespace or a
/// backslash (`'C:\tools\rg.exe'`), double-quotes when a single quote is also
/// present, and backslash-escapes the remaining metacharacters. The drive
/// prefix exception (`C:` before a special character is kept literal) is the
/// source of the `C\:/tools/rg.exe` spelling legacy emits for a forward-slash
/// Windows path. `char::is_whitespace` stands in for JavaScript `\s`; the only
/// difference is the BOM, which no command path carries.
fn quote_shell_word(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    let has_double_space_or_backslash = value
        .chars()
        .any(|c| c == '"' || c.is_whitespace() || c == '\\');
    let has_single = value.contains('\'');
    if has_double_space_or_backslash && !has_single {
        return format!("'{value}'");
    }
    if value
        .chars()
        .any(|c| c == '"' || c == '\'' || c.is_whitespace())
    {
        let mut quoted = String::with_capacity(value.len() + 2);
        quoted.push('"');
        for c in value.chars() {
            if matches!(c, '"' | '\\' | '$' | '`' | '!') {
                quoted.push('\\');
            }
            quoted.push(c);
        }
        quoted.push('"');
        return quoted;
    }
    let mut escaped = String::with_capacity(value.len());
    let chars: Vec<char> = value.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        // `([A-Za-z]:)?([special])`: a drive prefix immediately followed by a
        // special character keeps the colon literal.
        if chars[index].is_ascii_alphabetic()
            && index + 2 < chars.len()
            && chars[index + 1] == ':'
            && is_shell_quote_special(chars[index + 2])
        {
            escaped.push(chars[index]);
            escaped.push(':');
            escaped.push('\\');
            escaped.push(chars[index + 2]);
            index += 3;
            continue;
        }
        if is_shell_quote_special(chars[index]) {
            escaped.push('\\');
        }
        escaped.push(chars[index]);
        index += 1;
    }
    escaped
}

/// The `[...]` character class `shell-quote` escapes in an otherwise-bare word
/// (`quote.js:17`).
fn is_shell_quote_special(c: char) -> bool {
    matches!(
        c,
        '#' | '!'
            | '"'
            | '$'
            | '&'
            | '\''
            | '('
            | ')'
            | '*'
            | ','
            | ':'
            | ';'
            | '<'
            | '='
            | '>'
            | '?'
            | '@'
            | '['
            | '\\'
            | ']'
            | '^'
            | '`'
            | '{'
            | '|'
            | '}'
    )
}

/// `createRipgrepShellIntegration()`'s result (`ShellSnapshot.ts:65-92`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum RipgrepShellIntegration {
    /// `{ type: 'alias', snippet }` — a system or vendored binary plus its
    /// fixed args, already shell-quoted.
    Alias(String),
    /// `{ type: 'function', snippet }` — the Bun `ARGV0` dispatch arm. The
    /// Rust resolver has no embedded-ripgrep arm (`ripgrep.rs:98-119`), so
    /// production passes no `argv0`; the arm still exists because it is part
    /// of the legacy contract and the tests pin it.
    Function { argv0: String, binary: String },
}

impl RipgrepShellIntegration {
    fn snippet(&self) -> String {
        match self {
            Self::Alias(target) => target.clone(),
            Self::Function { argv0, binary } => argv0_shell_function("rg", argv0, binary, &[]),
        }
    }
}

/// `createRipgrepShellIntegration()` (`ShellSnapshot.ts:65-92`): a function
/// that sets `ARGV0` when the resolver named one (embedded Bun), otherwise an
/// alias target built from the binary and its fixed args.
fn create_ripgrep_shell_integration(
    binary_path: &str,
    args: &[String],
    argv0: Option<&str>,
) -> RipgrepShellIntegration {
    if let Some(argv0) = argv0 {
        return RipgrepShellIntegration::Function {
            argv0: argv0.to_owned(),
            binary: binary_path.to_owned(),
        };
    }
    let mut target = quote_shell_word(binary_path);
    for arg in args {
        target.push(' ');
        target.push_str(&quote_shell_word(arg));
    }
    RipgrepShellIntegration::Alias(target)
}

/// `createArgv0ShellFunction()` (`ShellSnapshot.ts:35-59`): the zsh/MSYS
/// `ARGV0` path, the `exec -a` path, and the subshell fallback, in that order.
/// `prepend_args` are injected literally, as legacy requires valid shell words.
fn argv0_shell_function(
    function: &str,
    argv0: &str,
    binary_path: &str,
    prepend_args: &[&str],
) -> String {
    let quoted_path = quote_shell_word(binary_path);
    let suffix = if prepend_args.is_empty() {
        "\"$@\"".to_owned()
    } else {
        format!("{} \"$@\"", prepend_args.join(" "))
    };
    [
        format!("function {function} {{"),
        "  if [[ -n $ZSH_VERSION ]]; then".to_owned(),
        format!("    ARGV0={argv0} {quoted_path} {suffix}"),
        "  elif [[ \"$OSTYPE\" == \"msys\" ]] || [[ \"$OSTYPE\" == \"cygwin\" ]] || [[ \"$OSTYPE\" == \"win32\" ]]; then".to_owned(),
        format!("    ARGV0={argv0} {quoted_path} {suffix}"),
        "  elif [[ $BASHPID != $$ ]]; then".to_owned(),
        format!("    exec -a {argv0} {quoted_path} {suffix}"),
        "  else".to_owned(),
        format!("    (exec -a {argv0} {quoted_path} {suffix})"),
        "  fi".to_owned(),
        "}".to_owned(),
    ]
    .join("\n")
}

/// `VCS_DIRECTORIES_TO_EXCLUDE` (`ShellSnapshot.ts:98-105`), also the list the
/// grep-tool wrapper passes as `--exclude-dir`.
const VCS_DIRECTORIES_TO_EXCLUDE: [&str; 6] = [".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

/// `createFindGrepShellIntegration()` (`ShellSnapshot.ts:153-179`): always
/// shadow `find`/`grep` with the bfs/ugrep dispatchers when a binary is
/// supplied. The `unalias` lines come first because bash resolves aliases
/// before function definitions, so a user `alias find=gfind` would otherwise
/// win over the wrapper.
fn create_find_grep_shell_integration(binary_path: &Path) -> String {
    let binary = binary_path.to_string_lossy();
    let mut grep_args = vec![
        "-G".to_owned(),
        "--ignore-files".to_owned(),
        "--hidden".to_owned(),
        "-I".to_owned(),
    ];
    grep_args.extend(
        VCS_DIRECTORIES_TO_EXCLUDE
            .iter()
            .map(|directory| format!("--exclude-dir={directory}")),
    );
    let grep_args: Vec<&str> = grep_args.iter().map(String::as_str).collect();
    [
        "unalias find 2>/dev/null || true".to_owned(),
        "unalias grep 2>/dev/null || true".to_owned(),
        argv0_shell_function(
            "find",
            "bfs",
            binary.as_ref(),
            &["-regextype", "findutils-default"],
        ),
        argv0_shell_function("grep", "ugrep", binary.as_ref(), &grep_args),
    ]
    .join("\n")
}

/// The integration snippets a snapshot appends after the captured user state
/// and before the `PATH` export.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SnapshotIntegrations {
    ripgrep: RipgrepShellIntegration,
    find_grep: Option<String>,
}

/// The integration builder with the rg resolution already flattened, so the
/// process resolver and the tests share one construction site.
fn snapshot_integrations_with_ripgrep(
    command: &str,
    args: &[String],
    rg_argv0: Option<&str>,
    embedded_search_binary: Option<&Path>,
) -> SnapshotIntegrations {
    SnapshotIntegrations {
        ripgrep: create_ripgrep_shell_integration(command, args, rg_argv0),
        find_grep: embedded_search_binary.map(create_find_grep_shell_integration),
    }
}

/// Resolve the integrations from an injected config, so the alias arm and the
/// already-resolved `argv0` arm are both reachable without touching the
/// process environment.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn snapshot_integrations_from(
    config: &crate::ripgrep::Config,
    rg_argv0: Option<&str>,
    embedded_search_binary: Option<&Path>,
) -> SnapshotIntegrations {
    snapshot_integrations_with_ripgrep(
        &config.command,
        &config.args,
        rg_argv0,
        embedded_search_binary,
    )
}

/// `getRipgrepConfig()`'s bundled arm (`ripgrep.ts:47-56`) as the snapshot
/// consumes it: `<process.execPath> --no-config` with `argv0: 'rg'`.
///
/// Legacy takes this arm whenever `isInBundledMode()` sees Bun's embedded
/// files. The Rust twin [`crate::computer_use::setup::is_in_bundled_mode`] is
/// the constant `false` — a native executable has no Bun bundle — so production
/// always takes the non-bundled arm below. The `bundled` parameter keeps the
/// embedded arm testable instead of deleting a branch legacy owns; the test
/// records that only an injected `true` can reach it today.
///
/// `exe` is `process.execPath`; when [`env::current_exe`] cannot answer, the
/// resolved command stands in rather than emitting an empty binary (legacy's
/// `process.execPath` is always present).
fn snapshot_ripgrep_resolution(
    config: &crate::ripgrep::Config,
    bundled: bool,
    exe: Option<&Path>,
) -> (String, Vec<String>, Option<String>) {
    if bundled {
        let command = exe.map_or_else(
            || config.command.clone(),
            |path| path.to_string_lossy().into_owned(),
        );
        return (
            command,
            vec!["--no-config".to_owned()],
            Some("rg".to_owned()),
        );
    }
    (config.command.clone(), config.args.clone(), None)
}

/// The process's integrations: the same rg resolution `/doctor` and the search
/// tools use, plus the embedded bfs/ugrep binary when this build advertises it.
///
/// `hasEmbeddedSearchTools()` (`embeddedTools.ts:15-21`) is already ported in
/// [`crate::attachments::has_embedded_search_tools`]; `process.execPath` maps
/// to [`env::current_exe`]. [`crate::embedded_search`] answers the wrapper's
/// `bfs`/`ugrep` invocation before clap, delegating to a host bfs/ugrep (or
/// GNU find/grep) because this binary carries no embedded copies. An unset
/// flag (the default) leaves `find`/`grep` untouched.
fn process_snapshot_integrations() -> SnapshotIntegrations {
    let config = crate::ripgrep::config();
    let exe = env::current_exe().ok();
    let (command, args, argv0) = snapshot_ripgrep_resolution(
        config,
        crate::computer_use::setup::is_in_bundled_mode(),
        exe.as_deref(),
    );
    snapshot_integrations_with_ripgrep(
        &command,
        &args,
        argv0.as_deref(),
        embedded_search_tools_binary().as_deref(),
    )
}

fn embedded_search_tools_binary() -> Option<PathBuf> {
    let flag = env::var("EMBEDDED_SEARCH_TOOLS").ok();
    let entrypoint = env::var("CLAUDE_CODE_ENTRYPOINT").ok();
    if !crate::attachments::has_embedded_search_tools(flag.as_deref(), entrypoint.as_deref()) {
        return None;
    }
    env::current_exe().ok()
}

/// The Claude Code section of the snapshot file (`getClaudeCodeSnapshotContent`,
/// `ShellSnapshot.ts:269-340`): the guarded rg alias/function, then the
/// find/grep shadow block when the build has one. The `PATH` export is emitted
/// by [`snapshot_script`] after this text, exactly as legacy appends it.
fn claude_code_snapshot_content(integrations: &SnapshotIntegrations) -> String {
    let mut content = String::from(
        "# Check for rg availability\n\
         if ! (unalias rg 2>/dev/null; command -v rg) >/dev/null 2>&1; then\n",
    );
    match &integrations.ripgrep {
        RipgrepShellIntegration::Alias(snippet) => {
            // Legacy's echo template resolves to `alias rg='<snippet>'` for
            // every input, including a snippet that is itself single-quoted
            // (the Windows vendored path), which is what `shell_quote` emits.
            content.push_str("  alias rg=");
            content.push_str(&shell_quote(snippet));
            content.push('\n');
        }
        RipgrepShellIntegration::Function { .. } => {
            content.push_str(&integrations.ripgrep.snippet());
            content.push('\n');
        }
    }
    content.push_str("fi\n");
    if let Some(find_grep) = &integrations.find_grep {
        content.push_str("# Shadow find/grep with embedded bfs/ugrep\n");
        content.push_str(find_grep);
        content.push('\n');
    }
    content
}

/// Write snapshot-file lines through the capturing shell with `printf`, one
/// quoted argument per line. `echo` would interpret backslashes under
/// `xpg_echo`; `printf '%s\n'` writes the bytes verbatim.
fn emit_snapshot_lines(script: &mut String, content: &str) {
    for line in content.lines() {
        script.push_str("  printf '%s\\n' ");
        script.push_str(&shell_quote(line));
        script.push('\n');
    }
}

/// `getUserSnapshotContent`'s function capture (`ShellSnapshot.ts:202-232`).
///
/// Keep plain names and double-underscore helpers. For Bash, NUL separates
/// complete function definitions (including here-docs) and `printf %q` quotes
/// each as one word for `eval` when sourced. Git Bash can load hundreds of
/// functions from its login profile, so both passes use builtins in a single
/// pipeline rather than starting an encoder and decoder for every function.
fn function_capture_lines(zsh: bool) -> Vec<String> {
    if zsh {
        vec![
            "typeset -f > /dev/null 2>&1".to_owned(),
            "typeset +f | grep -vE '^_[^_]' | while read func; do".to_owned(),
            "  typeset -f \"$func\"".to_owned(),
            "done".to_owned(),
        ]
    } else {
        vec![
            "builtin shopt -p extglob || :".to_owned(),
            "builtin declare -F | while IFS=' ' builtin read -r _ attrs func; do".to_owned(),
            "  [[ $func == _[!_]* ]] && continue".to_owned(),
            r#"  builtin declare -f -- "$func" && builtin printf '\0'"#.to_owned(),
            r#"  if [[ $attrs == *x* ]]; then builtin printf 'builtin export -f -- %q\0' "$func"; fi"#.to_owned(),
            "done | while IFS= builtin read -r -d '' definition; do".to_owned(),
            r#"  builtin printf 'builtin eval %q >/dev/null 2>&1\n' "$definition""#.to_owned(),
            "done".to_owned(),
        ]
    }
}

/// `getUserSnapshotContent`'s shell-option and alias capture
/// (`ShellSnapshot.ts:234-260`). Every unbounded section goes through
/// `head -n 1000`; MSYS/cygwin additionally drops `winpty` aliases because
/// Git Bash creates them for programs that need a Win32 console, and they fail
/// when there is no TTY. The `alias | sed ... | alias --` spelling is legacy's:
/// `alias -p`/`alias -L` is not byte-compatible with it.
fn user_state_capture_lines(zsh: bool) -> Vec<String> {
    let cap = format!("head -n {SNAPSHOT_SECTION_LINE_LIMIT}");
    let mut lines = vec!["echo '# Shell Options'".to_owned()];
    if zsh {
        lines.push(format!("setopt | sed 's/^/setopt /' | {cap}"));
    } else {
        lines.push(format!("shopt -p | {cap}"));
        lines.push(format!(
            "set -o | grep \"on\" | awk '{{print \"set -o \" $1}}' | {cap}"
        ));
        lines.push("echo 'shopt -s expand_aliases'".to_owned());
    }
    lines.push("echo '# Aliases'".to_owned());
    lines.push(
        "if [[ \"$OSTYPE\" == \"msys\" ]] || [[ \"$OSTYPE\" == \"cygwin\" ]]; then".to_owned(),
    );
    lines.push(format!(
        r#"  alias | grep -v "='winpty " | sed 's/^alias //g' | sed 's/^/alias -- /' | {cap}"#
    ));
    lines.push("else".to_owned());
    lines.push(format!(
        "  alias | sed 's/^alias //g' | sed 's/^/alias -- /' | {cap}"
    ));
    lines.push("fi".to_owned());
    lines
}

/// Build the script emitted into a shell snapshot file.
///
/// User functions/options/aliases are intentionally captured by the shell
/// itself rather than parsed in Rust.  This preserves Bash's quoting and
/// function grammar, and mirrors `ShellSnapshot.ts`.  The profile is sourced
/// with output suppressed because user startup files commonly print banners.
fn snapshot_script(
    shell: &Path,
    config: Option<&Path>,
    destination: &Path,
    integrations: &SnapshotIntegrations,
) -> String {
    let config_source = config
        .map(|path| {
            format!(
                ". {} >/dev/null 2>&1 || true",
                shell_quote(&path.to_string_lossy())
            )
        })
        .map_or_else(|| ":".to_owned(), |source| source);
    let output = shell_quote(&destination.to_string_lossy());
    let shell_name = shell
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut script = String::new();
    script.push_str("set +e\n");
    script.push_str(&config_source);
    script.push('\n');
    script.push_str("{\n");
    script.push_str("  echo '# Snapshot file'\n");
    script.push_str("  echo '# Unset all aliases to avoid conflicts with functions'\n");
    script.push_str("  echo 'unalias -a 2>/dev/null || true'\n");
    let zsh = shell_name.starts_with("zsh");
    script.push_str("  echo '# Functions'\n");
    for line in function_capture_lines(zsh) {
        script.push_str("  ");
        script.push_str(&line);
        script.push('\n');
    }
    for line in user_state_capture_lines(zsh) {
        script.push_str("  ");
        script.push_str(&line);
        script.push('\n');
    }
    emit_snapshot_lines(&mut script, &claude_code_snapshot_content(integrations));
    script.push_str("  printf 'export PATH=%q\\n' \"$PATH\"\n");
    script.push_str("} >| ");
    script.push_str(&output);
    script.push('\n');
    script
}

fn create_shell_snapshot_for(shell: &Path, cancelled: &impl Fn() -> bool) -> Option<ShellSnapshot> {
    let directory = snapshot_directory()?;
    if fs::create_dir_all(&directory).is_err() {
        return None;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let shell_name = shell
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("shell")
        .trim_end_matches(".exe");
    let destination = directory.join(format!(
        "snapshot-{shell_name}-{stamp}-{}.sh",
        std::process::id()
    ));
    let integrations = process_snapshot_integrations();
    let script = snapshot_script(
        shell,
        shell_config_path(shell).as_deref(),
        &destination,
        &integrations,
    );
    let mut command = Command::new(shell);
    command.args(["-l", "-c", &script]);
    command.env("SHELL", shell);
    command.env("GIT_EDITOR", "true");
    command.env("CLAUDECODE", "1");
    scrub_subprocess_environment(&mut command);
    let finished = run_snapshot_command(command, SNAPSHOT_TIMEOUT, cancelled)
        .is_ok_and(|status| status.success());
    let snapshot_size = fs::metadata(&destination).map_or(0, |metadata| metadata.len());
    if !finished || snapshot_size == 0 || snapshot_size > SNAPSHOT_MAX_BYTES {
        let _ = fs::remove_file(&destination);
        return None;
    }
    Some(ShellSnapshot {
        shell: shell.to_path_buf(),
        path: destination,
    })
}

/// The snapshot script writes directly to its destination. Login scripts can
/// start background services, so waiting for EOF on inherited output pipes
/// would add a full timeout even after the snapshot shell has finished.
fn run_snapshot_command(
    mut command: Command,
    timeout: Duration,
    cancelled: &impl Fn() -> bool,
) -> std::io::Result<std::process::ExitStatus> {
    use crate::lifecycle::windows_process::JobHandle;
    use std::io::{Error, ErrorKind};
    if cancelled() {
        return Err(ErrorKind::Interrupted.into());
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let started = Instant::now();
    let job = JobHandle::create()?;
    let mut child = job.spawn_helper(&mut command, 0)?;
    loop {
        let error = match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(status),
            Ok(Some(status)) => {
                let _ = job.terminate(1);
                return Ok(status);
            }
            Ok(None) if cancelled() => ErrorKind::Interrupted.into(),
            Ok(None) if started.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            Ok(None) => Error::new(ErrorKind::TimedOut, "shell snapshot timed out"),
            Err(error) => error,
        };
        let _ = job.terminate(1);
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
}

/// `getShellConfig` (`src/utils/Shell.ts:139-146`): resolve the POSIX shell
/// once and create its snapshot eagerly, exactly as
/// `createBashShellProvider` does when the memoized `getShellConfigImpl` runs.
/// The `OnceLock` is legacy's `memoize`: the first answer — including "no
/// shell" and "snapshot failed" — is the session's answer.
pub(crate) fn get_shell_config(cancelled: &impl Fn() -> bool) -> Option<ShellConfig> {
    let state = SHELL_CONFIG.get_or_init(|| Mutex::new(None));
    let mut guard = state.lock().ok()?;
    if let Some(cached) = guard.as_ref() {
        return cached.clone();
    }
    let config = find_suitable_shell().map(|shell| ShellConfig {
        snapshot: create_shell_snapshot_for(&shell, cancelled),
        shell,
    });
    if !cancelled() {
        *guard = Some(config.clone());
    }
    config
}

fn env_script_path() -> Option<PathBuf> {
    let value = env::var_os("CLAUDE_ENV_FILE")?;
    let path = PathBuf::from(value);
    path.is_file().then_some(path)
}

/// The session id the session-env directory is named after.
///
/// Legacy reads it from bootstrap state (`getSessionId()`,
/// `src/utils/sessionEnvironment.ts:19`); this process publishes no equivalent,
/// so the port probes the variables a launching runner may export. Nothing in
/// the CLI sets one — see the lane report's `ORCH:` item — so this leg
/// contributes only when an outer runner supplied it.
fn session_id_from_environment() -> Option<String> {
    [
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_SESSION_ID",
        "CODENESS_SESSION_ID",
    ]
    .into_iter()
    .find_map(|key| env::var_os(key).filter(|value| !value.is_empty()))
    // Session ids are UUIDs in practice; a non-UTF-8 id cannot name a legacy
    // session directory anyway, and `session_env_dir_path_in` rejects anything
    // that is not a single path segment.
    .map(|value| value.to_string_lossy().into_owned())
}

/// Policy for stripping inherited credential-like environment variables before
/// spawning a shell subprocess.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SubprocessEnvScrubPolicy {
    /// Interactive `Bash`/`PowerShell` tool contract: preserve inherited
    /// credentials unless `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB` is explicitly set
    /// to a truthy value (`1`, `true`, `yes`, `on`).
    #[default]
    EnvOptIn,
    /// Prompt/plugin/skill Markdown `!` shell expansion contract: scrub
    /// inherited credential-like environment variables by default even when
    /// `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB` is unset. An explicit falsy value
    /// (`0`, `false`, `no`, `off`) opts out.
    DefaultOn,
}

thread_local! {
    static SUBPROCESS_ENV_SCRUB_POLICY: std::cell::Cell<SubprocessEnvScrubPolicy> =
        const { std::cell::Cell::new(SubprocessEnvScrubPolicy::EnvOptIn) };
}

struct SubprocessEnvScrubPolicyGuard {
    previous: SubprocessEnvScrubPolicy,
}

impl Drop for SubprocessEnvScrubPolicyGuard {
    fn drop(&mut self) {
        SUBPROCESS_ENV_SCRUB_POLICY.with(|slot| slot.set(self.previous));
    }
}

/// Run `f` with `policy` active for shell subprocesses prepared on this thread.
///
/// The previous policy is restored via a `Drop` guard so nested calls and
/// unwinding panics cannot leak the policy to later interactive shell calls.
pub(crate) fn with_subprocess_env_scrub_policy<T>(
    policy: SubprocessEnvScrubPolicy,
    f: impl FnOnce() -> T,
) -> T {
    let previous = SUBPROCESS_ENV_SCRUB_POLICY.with(|slot| slot.replace(policy));
    let _guard = SubprocessEnvScrubPolicyGuard { previous };
    f()
}

fn current_subprocess_env_scrub_policy() -> SubprocessEnvScrubPolicy {
    SUBPROCESS_ENV_SCRUB_POLICY.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn has_posix_shell() -> bool {
    find_suitable_shell().is_some()
}

fn parse_subprocess_env_scrub_override(raw: Option<&str>) -> Option<bool> {
    let value = raw?.trim().to_ascii_lowercase();
    match value.as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn should_scrub_subprocess_env_for(
    policy: SubprocessEnvScrubPolicy,
    env_override: Option<&str>,
) -> bool {
    match parse_subprocess_env_scrub_override(env_override) {
        Some(explicit) => explicit,
        None => matches!(policy, SubprocessEnvScrubPolicy::DefaultOn),
    }
}

fn subprocess_env_scrub_enabled_for(policy: SubprocessEnvScrubPolicy) -> bool {
    // Keep the existing opt-in contract for interactive shell commands (`EnvOptIn`),
    // while allowing prompt/plugin Markdown shell expansion (`DefaultOn`) to scrub
    // inherited credentials by default unless explicitly opted out.
    should_scrub_subprocess_env_for(
        policy,
        env::var("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB").ok().as_deref(),
    )
}

/// Classifies inherited credential environment variable names using the
/// crate-wide subprocess credential policy in [`crate::security`].
#[cfg(test)]
fn is_subprocess_secret_env_name(name: &str) -> bool {
    crate::security::is_subprocess_credential_env_name(name)
}

fn scrub_subprocess_environment(command: &mut Command) {
    scrub_subprocess_environment_with_policy(command, current_subprocess_env_scrub_policy());
}

fn scrub_subprocess_environment_with_policy(
    command: &mut Command,
    policy: SubprocessEnvScrubPolicy,
) {
    // `subprocessEnv()` (`src/utils/subprocessEnv.ts:84-88`) spreads the
    // upstreamproxy map into every child. It is applied before the scrub
    // (legacy spreads it first) because no proxy key is in the scrub list, so
    // the order is not observable — but keeping legacy's order means a future
    // key added to both lists keeps behaving.
    let proxy_env = crate::upstream_proxy::get_upstream_proxy_env();
    for (key, value) in &proxy_env {
        command.env(key, value);
    }
    crate::lifecycle::windows_process::subprocess_env::apply_shell_environment(
        command,
        subprocess_env_scrub_enabled_for(policy),
    );
}

/// The session-environment text the provider splices into the command line, or
/// `None` when nothing contributes.
///
/// Legacy `getSessionEnvironmentScript()` (`src/utils/sessionEnvironment.ts:60-144`)
/// as this provider consumes it. Everything after "which files, in what order,
/// and what text" — the inherited `CLAUDE_ENV_FILE` first (`:72-90`), then every
/// `*-hook-N.sh` in the session directory in settings order (`:92-131`), each
/// trimmed with empty ones dropped, joined by `\n` (`:133-139`) — is
/// [`crate::hooks::session_environment_in`], the port's single implementation of
/// that contract. This function owns only the two inputs it resolves from the
/// process, and the gate legacy puts in front of the whole read (`:61-64`).
///
/// The gate is compile-time and covers both legs, which is why it lives here and
/// not in the read-back: a bash hook writes `export FOO=`, and the hook shell on
/// native Windows is PowerShell, which cannot parse it. `session_environment_in`
/// has no gate of its own — its doc says the caller owns this one.
fn session_environment_text() -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    let config_home = crate::hooks::codeness_config_home()?;
    let session_id = session_id_from_environment();
    session_environment_text_for(session_id.as_deref(), &config_home)
}

/// The composition [`session_environment_text`] performs, with the session id
/// handed in, so the no-session-id case is reachable from a test on any host.
///
/// An absent session id becomes the empty string rather than an early `None`:
/// legacy always has a session id (`getSessionId()` from bootstrap state), so
/// the only thing "no id" can mean here is "no session directory to scan" —
/// exactly what `session_env_dir_path_in` answers for an empty id
/// (`rust/hooks.rs:516`). An early `None` would also drop the inherited
/// `CLAUDE_ENV_FILE`, the leg legacy serves for an outer venv/conda runner
/// (`src/utils/sessionEnvironment.ts:72-90`), which the pre-swap code applied
/// first and unconditionally.
fn session_environment_text_for(session_id: Option<&str>, config_home: &Path) -> Option<String> {
    // `session_environment_in` documents `None` for a caller with no config home
    // at all, and a process that can resolve neither `CODENESS_CONFIG_DIR` nor
    // `~/.codeness` has no session directory to read either way.
    crate::hooks::session_environment_in(Some(config_home), session_id.unwrap_or_default())?.script
}

/// `getDisableExtglobCommand` (`src/utils/shell/bashProvider.ts:34-58`).
///
/// User startup files may enable extended globs, which would expand after our
/// security validation. With `CLAUDE_CODE_SHELL_PREFIX` set the executing
/// shell may differ from the discovered one, so both resets are emitted in one
/// brace group; otherwise the reset follows the shell's own spelling. An
/// unknown shell gets no reset, exactly as legacy returns `null`.
fn extglob_reset_command(shell: Option<&Path>, shell_prefix: Option<&str>) -> Option<String> {
    if shell_prefix.is_some() {
        return Some(
            "{ shopt -u extglob || setopt NO_EXTENDED_GLOB; } >/dev/null 2>&1 || true".to_owned(),
        );
    }
    let shell = shell?.to_string_lossy();
    if shell.contains("bash") {
        Some("shopt -u extglob 2>/dev/null || true".to_owned())
    } else if shell.contains("zsh") {
        Some("setopt NO_EXTENDED_GLOB 2>/dev/null || true".to_owned())
    } else {
        None
    }
}

/// `process.env.CLAUDE_CODE_SHELL_PREFIX` as the provider reads it: a missing
/// or empty value is unset (legacy's `if (process.env.CLAUDE_CODE_SHELL_PREFIX)`
/// is falsy for `""`).
fn shell_prefix_from_env() -> Option<String> {
    env::var("CLAUDE_CODE_SHELL_PREFIX")
        .ok()
        .filter(|value| !value.is_empty())
}

/// `formatShellPrefixCommand` (`src/utils/bash/shellPrefix.ts`): split the
/// prefix on its last ` -` so `wsl.exe -e sh -c` keeps its arguments, quote
/// the executable and the command with shell-quote's `quote([value])`, and
/// leave the argument tail verbatim. A ` -` at index 0 is not a split
/// (`spaceBeforeDash > 0` in legacy).
fn format_shell_prefix_command(prefix: &str, command: &str) -> String {
    match prefix.rfind(" -") {
        Some(position) if position > 0 => format!(
            "{} {} {}",
            quote_shell_word(&prefix[..position]),
            &prefix[position + 1..],
            quote_shell_word(command)
        ),
        _ => format!("{} {}", quote_shell_word(prefix), quote_shell_word(command)),
    }
}

/// Everything the provider puts on the command line before `eval <command>`, in
/// legacy's order (`src/utils/shell/bashProvider.ts:156-187`): snapshot, then
/// session environment, then the extended-glob reset.
///
/// Takes the session-env text, shell path and prefix as parameters rather than
/// reading the process environment, so the exact emitted bytes are reachable
/// from a test on any host — the same split the sandbox gate uses for its
/// platform arms.
fn command_prefix(
    snapshot: Option<&ShellSnapshot>,
    session_env: Option<&str>,
    shell: Option<&Path>,
    shell_prefix: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if let Some(snapshot) = snapshot {
        // Legacy converts the snapshot path with `windowsPathToPosixPath` on a
        // Windows host before splicing it into the Git Bash command
        // (`bashProvider.ts:161-166`), so the shell sees `/e/...` rather than
        // `E:\...` whose backslashes it would otherwise consume.
        let path = windows_path_to_posix_path(&snapshot.path.to_string_lossy());
        parts.push(format!(". {} 2>/dev/null || true", shell_quote(&path)));
    }
    // Legacy `if (sessionEnvScript)` (`bashProvider.ts:171`): an empty script
    // and no script inject the same nothing, which `SessionEnvironment`
    // documents as the one contract both shapes share.
    if let Some(session_env) = session_env.filter(|text| !text.is_empty()) {
        parts.push(session_env.to_owned());
    }
    if let Some(extglob) = extglob_reset_command(shell, shell_prefix) {
        parts.push(extglob);
    }
    parts.join(" && ")
}

/// The Bash shell a `Bash` call spawns, and the script it runs.
///
/// Legacy splices `source <snapshot>` (only once a snapshot exists), the
/// session-environment text, the extglob reset and `eval <command>` into one
/// `&&` chain (`bashProvider.ts:156-187`) and spawns the discovered POSIX shell
/// with `[-c, ("-l" when there is no snapshot), commandString]`
/// (`bashProvider.ts:200-206`). The command text is first normalized with the
/// Windows `>nul` rewrite (`bashProvider.ts:127`), and the shell is the same
/// one the snapshot named, so the wrapper keeps its cwd handling identical.
fn command_with_environment(
    command: &str,
    snapshot: Option<&ShellSnapshot>,
    shell: Option<&Path>,
    shell_prefix: Option<&str>,
) -> String {
    // `rewriteWindowsNullRedirect` (`src/utils/bash/shellQuoting.ts:126`): the
    // model sometimes emits a cmd-style `2>nul`, which under Git Bash would
    // create a literal file named `nul` (a reserved device name).
    let normalized = rewrite_windows_null_redirect(command);
    // `eval` is required for aliases: Bash expands aliases while parsing, so a
    // bare `source snapshot; alias-command` would miss aliases defined by the
    // source file.
    let eval = format!("eval {}", shell_quote(&normalized));
    let prefix = command_prefix(
        snapshot,
        session_environment_text().as_deref(),
        shell,
        shell_prefix,
    );
    if prefix.is_empty() {
        eval
    } else {
        format!("{prefix} && {eval}")
    }
}

/// `rewriteWindowsNullRedirect` (`src/utils/bash/shellQuoting.ts:126`).
///
/// Matches `(\d?&?>+\s*)[Nn][Uu][Ll]` followed by whitespace, end of string or
/// a shell separator, and rewrites the `nul` word to `/dev/null`. The regex is
/// intentionally quote-blind (legacy says so): `>null`, `>nullable`, `>nul.txt`
/// and `cat nul.txt` are left alone because the lookahead rejects them.
fn rewrite_windows_null_redirect(command: &str) -> String {
    let bytes = command.as_bytes();
    let mut output = String::with_capacity(command.len());
    let mut i = 0;
    while i < bytes.len() {
        // Try to match the redirection prefix `\d?&?>+\s*` starting at i.
        let mut p = i;
        if p < bytes.len() && bytes[p].is_ascii_digit() {
            p += 1;
        }
        if p < bytes.len() && bytes[p] == b'&' {
            p += 1;
        }
        let mut saw_gt = false;
        while p < bytes.len() && bytes[p] == b'>' {
            saw_gt = true;
            p += 1;
        }
        if !saw_gt {
            // No redirection here: copy one byte and advance.
            let next = next_char(command, i);
            output.push_str(&command[i..next]);
            i = next;
            continue;
        }
        // Skip the `\s*` run.
        let mut q = p;
        while q < bytes.len() && is_js_space(bytes[q]) {
            q += 1;
        }
        // Match the case-insensitive `nul` word.
        if q + 3 <= bytes.len()
            && bytes[q].eq_ignore_ascii_case(&b'n')
            && bytes[q + 1].eq_ignore_ascii_case(&b'u')
            && bytes[q + 2].eq_ignore_ascii_case(&b'l')
        {
            // The lookahead `(?=\s|$|[|&;)\n])` must hold after the word.
            let after = q + 3;
            let boundary_ok = after >= bytes.len()
                || is_js_space(bytes[after])
                || matches!(bytes[after], b'|' | b'&' | b';' | b')');
            if boundary_ok {
                // Keep the prefix bytes verbatim, emit the rewritten word.
                output.push_str(&command[i..q]);
                output.push_str("/dev/null");
                i = after;
                continue;
            }
        }
        // Prefix matched but not the `nul` word: copy the prefix and advance.
        output.push_str(&command[i..p.max(i + 1)]);
        i = p.max(i + 1);
    }
    output
}

/// Index just past the char starting at `i` (UTF-8 boundary safe).
fn next_char(s: &str, i: usize) -> usize {
    let mut j = i + 1;
    while j < s.len() && !s.is_char_boundary(j) {
        j += 1;
    }
    j.min(s.len())
}

/// JS `\s` for the ASCII range the regex uses; JS also matches some Unicode
/// spaces, but a `nul` rewrite on a non-ASCII-whitespace boundary is a case the
/// lookahead already treats as "not a boundary" for every host we run on.
fn is_js_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// The session's [`SandboxGateSettings`], plus the optional wrapper the gate's
/// `true` answer hands the command to.
///
/// Both live behind a process seam rather than a parameter of [`execute`]
/// because the caller of [`execute`] is the dispatcher in
/// `rust/tools/mod.rs`, which this lane may not edit; the orchestrator wires
/// the session settings in through [`set_sandbox_gate`].
///
/// The default is `None`, which makes [`command_would_be_sandboxed`] answer
/// `false` for every command, which is exactly what this file did before the
/// gate existed. Installing nothing cannot change what runs.
static SANDBOX_GATE: Mutex<SandboxGateState> = Mutex::new(SandboxGateState::detached());

#[derive(Default)]
struct SandboxGateState {
    settings: Option<SandboxGateSettings>,
    /// `SandboxManager.wrapWithSandbox` for this host: given the command text,
    /// return the prepared [`Command`] to spawn. Installed by whichever lane
    /// owns the sandbox runtime; `None` means no wrapper exists yet, so a
    /// `true` gate answer is recorded and the command runs as before.
    wrapper: Option<fn(&str) -> Result<Command>>,
    /// The last decision this process made, for the UI and the tests.
    last: Option<(String, bool)>,
    /// How many calls the gate answered `true` for.
    sandboxed: AtomicUsize,
}

impl SandboxGateState {
    const fn detached() -> Self {
        Self {
            settings: None,
            wrapper: None,
            last: None,
            sandboxed: AtomicUsize::new(0),
        }
    }
}

/// Install the session's sandbox gate. Passing settings with
/// `sandboxing_enabled: false` is how a host where the sandbox cannot run
/// declares that; [`clear_sandbox_gate`] detaches the executor again.
///
/// `sandboxing_enabled` must already fold in
/// `isSupportedPlatform()`, `checkDependencies()` and `enabledPlatforms` —
/// see [`crate::sandbox::is_sandboxing_enabled`] and `commands.rs::SandboxHost`.
/// On Windows native every call then resolves to `false`, matching legacy
/// (`commands.rs:14934`).
pub fn set_sandbox_gate(settings: SandboxGateSettings) {
    if let Ok(mut state) = SANDBOX_GATE.lock() {
        state.settings = Some(settings);
        state.last = None;
    }
}

/// Detach the gate: no settings, no wrapper, no recorded decision. This is the
/// state every test starts from and the state a session that never opted into
/// the sandbox stays in.
pub fn clear_sandbox_gate() {
    if let Ok(mut state) = SANDBOX_GATE.lock() {
        *state = SandboxGateState::detached();
    }
}

/// Hand the gate a wrapper for the sandbox runtime. Without one the decision
/// is only observed, never acted on.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_sandbox_wrapper(wrapper: fn(&str) -> Result<Command>) {
    if let Ok(mut state) = SANDBOX_GATE.lock() {
        state.wrapper = Some(wrapper);
    }
}

/// The installed settings, if any.
pub fn sandbox_gate_settings() -> Option<SandboxGateSettings> {
    SANDBOX_GATE
        .lock()
        .ok()
        .and_then(|state| state.settings.clone())
}

/// The gate's answer for one tool input against a gate state.
///
/// Pure on purpose: the tests assert what *would* be sandboxed without
/// installing anything process-wide, so no test can perturb a concurrently
/// running `execute`.
fn evaluate(state: &SandboxGateState, input: &serde_json::Value) -> bool {
    let Some(settings) = &state.settings else {
        // Detached: no sandbox runtime has been described to this executor.
        return false;
    };
    should_use_sandbox_for_input(input, settings)
}

/// Whether the gate would run this tool input inside the sandbox, i.e. legacy's
/// `shouldUseSandbox(input)` at `BashTool.tsx:896`. Records the answer; a
/// `true` also counts towards [`sandboxed_call_count`].
///
/// PowerShell is included because `PowerShellTool.tsx:746` calls the same
/// function, guarded by `getPlatform() === 'windows' ? false : …`. That guard
/// is not duplicated here: on Windows `isSandboxingEnabled()` is already false
/// (`sandbox_supported_platform` rejects `Platform::Windows`), so the settings
/// the host installs carry it.
pub(crate) fn command_would_be_sandboxed(name: &str, input: &serde_json::Value) -> bool {
    let Ok(mut guard) = SANDBOX_GATE.lock() else {
        // A poisoned gate must not sandbox by accident.
        return false;
    };
    let decision = evaluate(&guard, input);
    guard.last = Some((name.to_string(), decision));
    if decision {
        guard.sandboxed.fetch_add(1, Ordering::SeqCst);
    }
    decision
}

/// The last `(tool name, decision)` the gate answered, for the prompt label
/// (`BashPermissionRequest.tsx:276`) and for tests that must not spawn a real
/// sandbox.
// Measured (r72-deadcode): 0 callers in the binary and 0 in the test build.
// The wording above says the UI reads it "once the sandbox lane owns the
// prompt"; the sandbox lane owns the prompt now and nothing reads it. It is a
// read-back seam with no reader — kept, not deleted, because the recording half
// (`SANDBOX_GATE.last`) is still written by the live path.
#[allow(dead_code)]
pub fn last_sandbox_decision() -> Option<(String, bool)> {
    SANDBOX_GATE
        .lock()
        .ok()
        .and_then(|state| state.last.clone())
}

/// How many calls the gate answered `true` for since the process started.
// Measured (r72-deadcode): 0 callers in the binary and 0 in the test build.
// The wording above claims "the UI and tests" read it; neither does. The
// counter itself IS maintained on the live path (`SANDBOX_GATE.sandboxed` is
// incremented where the gate applies a command), so this is an unread
// accessor over live state rather than dead storage.
#[allow(dead_code)]
pub fn sandboxed_call_count() -> usize {
    SANDBOX_GATE
        .lock()
        .map_or(0, |state| state.sandboxed.load(Ordering::SeqCst))
}

/// Take the wrapper the gate installed, if any.
fn sandbox_wrapper() -> Option<fn(&str) -> Result<Command>> {
    SANDBOX_GATE.lock().ok().and_then(|state| state.wrapper)
}

// ============================================================================
// Session start: installing the gate as one indivisible step
// ============================================================================
//
// Every item below is live: `main.rs:401` calls [`install_sandbox_session`] in
// `main()`, so the whole block is reachable from the binary and none of it
// needs `#[allow(dead_code)]`. That was not always true — the block once
// carried a blanket annotation and a note pointing at
// `.loop/handoff/lane10-sandbox-wrapper.md`, telling the reader to apply the
// `main.rs` insert and then delete the attributes. The insert landed; the note
// and the attributes did not get removed with it (r72-deadcode). `cargo check
// --bin codeness` stays silent with no annotation here, which is the proof.

/// What a session-start install resolved to. On the Windows-only build
/// there is no sandbox runtime (the mac/linux-only `sandbox_wrap` module
/// was deleted), so a sandbox-enabled session resolves to `NoRuntime`
/// and the gate stays off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SandboxSessionKind {
    /// `isSandboxingEnabled()` is false — on Windows native this is always
    /// the case, since Windows is not a sandboxable platform. Legacy
    /// answers `shouldUseSandbox` `false` for every command here
    /// (`sandbox-adapter.ts:532-547`), so nothing is sandboxed and nothing
    /// errors.
    Disabled,
    /// `isSandboxingEnabled()` is true but no runtime was supplied, so there is
    /// nothing to wrap with. On the Windows-only build `supported_platform`
    /// is always false, so this arm is unreachable from configuration; it
    /// is kept for the injected-host tests.
    NoRuntime,
}

impl SandboxSessionKind {
    /// Whether the gate may answer `true` for this outcome.
    ///
    /// Only `Wrapping` may enable the gate in legacy; since no runtime
    /// exists on this build, the answer is always `false`. A `true` is
    /// not a harmless hint: it is what a permission prompt would read
    /// "sandboxed" from and what an auto-allow-if-sandboxed rule would
    /// spend its trust on, so it must never be recorded for a command
    /// that is then run bare.
    pub fn gate_enabled(self) -> bool {
        false
    }
}

/// The pure half of a session-start install: given whether sandboxing is
/// enabled for this session, decide what the gate should do. With no
/// sandbox runtime in this build, an enabled session has nothing to wrap
/// with (`NoRuntime`) and everything else is `Disabled`.
fn decide_sandbox_session(sandboxing_enabled: bool) -> SandboxSessionKind {
    if !sandboxing_enabled {
        return SandboxSessionKind::Disabled;
    }
    SandboxSessionKind::NoRuntime
}

/// What the two seams hold, read back after an install.
///
/// Existence is *proven* rather than assumed: a poisoned lock makes every
/// installer below a silent no-op, so the only honest answer to "is the
/// sandbox installed" is what the globals say now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct InstalledSeams {
    /// `sandbox_gate_settings()` — `None` when the gate is detached or its lock
    /// is poisoned.
    settings: Option<bool>,
    /// `SANDBOX_GATE.wrapper` is `Some`.
    wrapper: bool,
}

/// The pure half of a session-start install: what the settings and the host
/// facts add up to, before anything global is touched.
///
/// Split out so every arm is assertable without installing anything
/// process-wide, the same reason [`evaluate`] is pure.
fn plan_sandbox_session(
    merged: &SettingsView,
    host: &crate::sandbox::SandboxStartupHost,
) -> (SandboxGateSettings, SandboxSessionKind) {
    let sandboxing_enabled = crate::sandbox::js_truthy(&crate::sandbox::is_sandboxing_enabled(
        merged,
        host.supported_platform,
        &host.dependency_check,
        // Legacy passes the same merged object to both predicates
        // (`getSettings_DEPRECATED` is an alias of `getInitialSettings`); see
        // `crate::sandbox::sandbox_startup_decision`.
        Some(merged),
        host.platform,
    ));
    let kind = decide_sandbox_session(sandboxing_enabled);
    (
        SandboxGateSettings::from_settings(merged, kind.gate_enabled()),
        kind,
    )
}

/// The pure confirmation: was the plan actually installed?
///
/// `asked` is what [`plan_sandbox_session`] decided; `seams` is what the
/// globals hold now. Anything that did not land reports
/// [`SandboxSessionKind::Disabled`] and comes with the settings to install
/// instead, so a poisoned lock — where every installer is a no-op — can never
/// leave a gate that says `true` next to a command that runs bare. This upholds
/// the promise [`command_would_be_sandboxed`] makes about poisoning from the
/// other side: not only does a poisoned read answer `false`, a poisoned install
/// installs `false`.
fn confirm_install(
    asked: SandboxSessionKind,
    seams: InstalledSeams,
) -> (SandboxSessionKind, InstalledSeams) {
    let wrapping = asked.gate_enabled();
    let complete = seams.settings == Some(wrapping) && seams.wrapper == wrapping;
    if complete {
        return (asked, seams);
    }
    let mut downgraded = seams;
    downgraded.settings = Some(false);
    downgraded.wrapper = false;
    (SandboxSessionKind::Disabled, downgraded)
}

/// Read the seams back.
fn read_installed_seams() -> InstalledSeams {
    InstalledSeams {
        settings: sandbox_gate_settings().map(|settings| settings.sandboxing_enabled),
        wrapper: sandbox_wrapper().is_some(),
    }
}

/// Detach the gate and reinstall it. The gate is always rewritten whole:
/// [`clear_sandbox_gate`] drops both of its seams, so a stale wrapper from
/// a previous session cannot pair with these settings. There is no runtime
/// config to install on the Windows-only build (the mac/linux-only
/// `sandbox_wrap` module was deleted), so this is the whole install.
fn write_seams(settings: &SandboxGateSettings) {
    clear_sandbox_gate();
    set_sandbox_gate(settings.clone());
}

/// Install the session's sandbox gate from the merged settings and the host
/// facts, as one step.
///
/// `crate::sandbox::sandbox_startup_decision_for_host` (step 1 of
/// `docs/rust-rewrite/DEFECT-sandbox-startup-gate.md`) decided whether this
/// process may run at all; this is step 2, the per-command half. It reads no
/// configuration of its own: `merged` and `host` are parameters. The startup
/// `Warn`/`Refuse` text is *not* emitted here — step 1 owns those bytes and
/// repeating them would print them twice.
///
/// On the Windows-only build nothing is ever sandboxed: the gate is
/// installed with `sandboxing_enabled: false`, which is also exactly
/// legacy's per-command fallback when the sandbox is unavailable
/// (`sandbox-adapter.ts:532-547`).
pub(crate) fn install_sandbox_session(
    merged: &SettingsView,
    host: &crate::sandbox::SandboxStartupHost,
) -> SandboxSessionKind {
    let (settings, asked) = plan_sandbox_session(merged, host);
    write_seams(&settings);
    let (kind, _) = confirm_install(asked, read_installed_seams());
    if kind != asked {
        // Nothing landed — a poisoned lock is the realistic cause. Install the
        // disabled gate on its own so the globals can never disagree with the
        // answer the executor is about to give.
        write_seams(&SandboxGateSettings {
            sandboxing_enabled: false,
            ..settings
        });
    }
    kind
}

pub(crate) struct BoundedOutput {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub stdout_truncated: bool,
    output_file: Option<OutputFileReport>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct OutputFileReport {
    observed_bytes: u64,
    observed_exact: bool,
    payload_bytes: u64,
    capped: bool,
    failure: Option<String>,
}

impl OutputFileReport {
    fn is_complete(&self) -> bool {
        self.observed_exact
            && !self.capped
            && self.failure.is_none()
            && self.payload_bytes == self.observed_bytes
    }

    fn fail(&mut self, message: String) {
        if self.failure.is_none() {
            self.failure = Some(message);
        }
    }
}

#[derive(Debug)]
struct OutputSinkCreationError(String);

impl std::fmt::Display for OutputSinkCreationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for OutputSinkCreationError {}

/// The on-disk side of a foreground shell capture (`TaskOutput`'s file mode,
/// `src/utils/task/TaskOutput.ts:295-319`). Legacy gives the child a file
/// descriptor; this port keeps the child on pipes (the Windows MSYS2 note in
/// `background_tasks.rs:373-383`) and tees each chunk here instead.
struct OutputSink<Writer = fs::File> {
    file: Writer,
    report: OutputFileReport,
    limit: u64,
}

impl<Writer: Write> OutputSink<Writer> {
    fn new(file: Writer, limit: u64) -> Self {
        Self {
            file,
            report: OutputFileReport {
                observed_exact: true,
                ..OutputFileReport::default()
            },
            limit,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        match self.report.observed_bytes.checked_add(bytes.len() as u64) {
            Some(total) => self.report.observed_bytes = total,
            None => {
                self.report.observed_bytes = u64::MAX;
                self.report.observed_exact = false;
                self.report
                    .fail("output capture byte counter overflowed".into());
            }
        }
        if self.report.capped || self.report.failure.is_some() {
            return;
        }
        let remaining = self.limit.saturating_sub(self.report.payload_bytes);
        let allowed = remaining.min(bytes.len() as u64) as usize;
        let mut offset = 0;
        while offset < allowed {
            match self.file.write(&bytes[offset..allowed]) {
                Ok(0) => {
                    self.report
                        .fail("could not write output capture file: WriteZero".into());
                    return;
                }
                Ok(written) => {
                    offset += written;
                    self.report.payload_bytes += written as u64;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => {
                    self.report
                        .fail(format!("could not write output capture file: {error}"));
                    return;
                }
            }
        }
        if allowed < bytes.len() {
            self.report.capped = true;
            let marker = if self.limit == MAX_TASK_OUTPUT_BYTES {
                "\n[output truncated: exceeded 5GB disk cap]\n".to_owned()
            } else {
                format!(
                    "\n[output truncated: exceeded {} byte disk cap]\n",
                    self.limit
                )
            };
            if let Err(error) = self.file.write_all(marker.as_bytes()) {
                self.report
                    .fail(format!("could not write output capture marker: {error}"));
            }
        }
    }

    fn finish(&mut self) {
        if let Err(error) = self.file.flush() {
            self.report
                .fail(format!("could not flush output capture file: {error}"));
        }
    }
}

fn create_output_sink(path: &Path) -> Result<OutputSink> {
    let result = (|| -> std::io::Result<fs::File> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(path)
    })();
    result
        .map(|file| OutputSink::new(file, MAX_TASK_OUTPUT_BYTES))
        .map_err(|error| {
            anyhow::Error::new(OutputSinkCreationError(format!(
                "Command not started: could not create output capture file {}: {error}",
                path.display()
            )))
        })
}

type CapturedOutput = (Vec<u8>, bool);

struct CaptureOutput {
    receiver: Receiver<Result<CapturedOutput>>,
    partial: Arc<Mutex<CapturedOutput>>,
}

fn capture<Writer: Write + Send + 'static>(
    mut stream: impl Read + Send + 'static,
    sink: Option<Arc<Mutex<OutputSink<Writer>>>>,
    live: Option<Arc<Mutex<super::progress::LiveShellOutput>>>,
) -> CaptureOutput {
    let (tx, rx) = mpsc::sync_channel(1);
    let partial = Arc::new(Mutex::new((Vec::new(), false)));
    let reader_partial = Arc::clone(&partial);
    thread::spawn(move || {
        let mut content = Vec::new();
        let mut buffer = [0; 8192];
        let mut truncated = false;
        let result = (|| -> Result<(Vec<u8>, bool)> {
            loop {
                let size = stream.read(&mut buffer)?;
                if size == 0 {
                    break;
                }
                let remaining = STREAM_LIMIT.saturating_sub(content.len());
                content.extend_from_slice(&buffer[..size.min(remaining)]);
                truncated |= size > remaining;
                if let Ok(mut partial) = reader_partial.lock() {
                    let remaining = STREAM_LIMIT.saturating_sub(partial.0.len());
                    partial.0.extend_from_slice(&buffer[..size.min(remaining)]);
                    partial.1 |= size > remaining;
                }
                if let Some(sink) = &sink {
                    let mut sink = sink.lock().unwrap_or_else(|poisoned| {
                        let mut sink = poisoned.into_inner();
                        sink.report.fail("output capture lock was poisoned".into());
                        sink
                    });
                    sink.append(&buffer[..size]);
                }
                if let Some(live) = &live {
                    if let Ok(mut live) = live.lock() {
                        live.append(&buffer[..size]);
                    }
                }
            }
            Ok((content, truncated))
        })();
        let _ = tx.send(result);
    });
    CaptureOutput {
        receiver: rx,
        partial,
    }
}

/// Skip rows on the reader so a large offset uses constant space. Drain the
/// rest even after filling the page so the child can finish normally.
fn read_line_page(stream: impl Read, offset: usize) -> Result<(Vec<u8>, bool)> {
    use std::io::{self, BufRead, BufReader};

    let mut stream = BufReader::new(stream);
    for _ in 0..offset {
        if stream.skip_until(b'\n')? == 0 {
            return Ok((Vec::new(), false));
        }
    }
    let mut bytes = Vec::new();
    stream
        .by_ref()
        .take(STREAM_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() <= STREAM_LIMIT {
        return Ok((bytes, false));
    }
    io::copy(&mut stream, &mut io::sink())?;
    // A partial row could be a valid number or filename. Leave the entire
    // record for the following page, even if the split is on a UTF-8 boundary.
    let end = bytes[..STREAM_LIMIT]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .context("a single search result exceeds the capture limit")?;
    bytes.truncate(end + 1);
    Ok((bytes, true))
}

#[cfg(test)]
mod line_page_tests {
    use super::{STREAM_LIMIT, read_line_page};

    #[test]
    fn page_keeps_whole_rows_and_resumes_at_a_split_scalar() {
        let first = "x".repeat(STREAM_LIMIT - 3) + "\r\n";
        let text = format!("{first}界\nlast");
        assert_eq!(
            read_line_page(text.as_bytes(), 0).unwrap(),
            (first.as_bytes().to_vec(), true)
        );
        assert_eq!(
            read_line_page(text.as_bytes(), 1).unwrap(),
            ("界\nlast".as_bytes().to_vec(), false)
        );
        assert_eq!(
            read_line_page(text.as_bytes(), usize::MAX).unwrap(),
            (Vec::new(), false)
        );
    }

    #[test]
    fn page_retains_exact_limit_but_rejects_an_oversized_first_row() {
        let mut row = vec![b'x'; STREAM_LIMIT];
        assert_eq!(read_line_page(&row[..], 0).unwrap(), (row.clone(), false));
        row.push(b'x');
        assert!(read_line_page(&row[..], 0).is_err());
    }
}

fn receive_capture(
    capture: &CaptureOutput,
    started: Instant,
    timeout: Duration,
    cancelled: &impl Fn() -> bool,
) -> Result<CapturedOutput> {
    loop {
        if cancelled() {
            bail!("tool execution cancelled");
        }
        if started.elapsed() >= timeout {
            bail!("tool process timed out waiting for output pipes");
        }
        match capture.receiver.recv_timeout(Duration::from_millis(25)) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("tool process output reader stopped"),
        }
    }
}

/// Collect whatever a reader thread has already produced, waiting at most
/// `grace`.
///
/// Used on the timeout and cancellation paths: the child is dead, but the bytes
/// it wrote before dying are exactly what explains WHY it hung or failed. They
/// used to be dropped (the loop `bail!`ed straight out of
/// `run_bounded_inner`), so a command that printed forty lines of compiler
/// errors and then hung surfaced as the single sentence "tool process timed
/// out" and the model had nothing to act on.
fn drain_partial_capture(capture: &CaptureOutput, grace: Duration) -> Option<CapturedOutput> {
    match capture.receiver.recv_timeout(grace) {
        Ok(Ok(output)) => Some(output),
        _ => capture.partial.lock().ok().map(|partial| partial.clone()),
    }
}

fn partial_capture_detail(out: &CaptureOutput, err: &CaptureOutput) -> String {
    let mut detail = String::new();
    for (name, capture) in [("stdout", out), ("stderr", err)] {
        let Some((bytes, truncated)) = drain_partial_capture(capture, Duration::from_millis(150))
        else {
            continue;
        };
        let text = decode_shell_output(&bytes);
        let trimmed = text.trim_end();
        if !trimmed.is_empty() {
            detail.push_str(name);
            detail.push_str(": ");
            detail.push_str(trimmed);
            detail.push('\n');
        }
        if truncated {
            detail.push('[');
            detail.push_str(name);
            detail.push_str(" output truncated at ");
            detail.push_str(&STREAM_LIMIT.to_string());
            detail.push_str(" bytes]\n");
        }
    }
    detail
}

fn terminate_child(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        // Shell tools commonly create descendants. `/T` asks Windows to tear
        // down that tree; the direct wait below still establishes ownership of
        // the process this function spawned.
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .output();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Terminate a foreground process tree when the Windows job was installed.
///
/// The job is intentionally not configured with KILL_ON_JOB_CLOSE: legacy
/// foreground commands may launch a service and then exit successfully, and
/// that service is allowed to outlive the shell call. The owner explicitly
/// terminates the job only on cancellation, timeout, or a failed pipe drain.
fn terminate_child_tree(
    child: &mut std::process::Child,
    #[cfg(windows)] job: Option<&crate::lifecycle::windows_process::JobHandle>,
) {
    #[cfg(windows)]
    if let Some(job) = job {
        if job.terminate(1).is_err() {
            // A job termination failure should not discard the existing
            // best-effort process-tree fallback.
            terminate_child(child);
            return;
        }
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    terminate_child(child);
}

/// Run a prepared command with a hard wall-clock timeout and per-stream output
/// caps, honouring cooperative cancellation.
pub(crate) fn run_bounded(
    command: Command,
    cancelled: &impl Fn() -> bool,
    timeout: Duration,
) -> Result<BoundedOutput> {
    run_bounded_inner(command, cancelled, timeout, None, None, None)
}

/// Bound stdout by complete lines after the requested offset. The usual
/// process lifetime, cancellation and stderr handling apply to searches.
pub(crate) fn run_bounded_lines(
    command: Command,
    cancelled: &impl Fn() -> bool,
    timeout: Duration,
    offset: usize,
) -> Result<BoundedOutput> {
    run_bounded_inner_with_sink(
        command,
        cancelled,
        timeout,
        None,
        None,
        None,
        create_output_sink,
        Some(offset),
    )
}

/// Static half of a shell tick: the legacy `data.type`, the task id generated
/// before the child starts (`Shell.ts:285-286`) and the call's timeout.
#[derive(Clone, Debug)]
pub(crate) struct ShellProgressSpec {
    pub kind: &'static str,
    pub task_id: Option<String>,
    pub timeout_ms: u64,
}

/// [`run_bounded`] with a liveness callback for the child's poll loop.
pub(crate) fn run_bounded_progress(
    command: Command,
    cancelled: &impl Fn() -> bool,
    timeout: Duration,
    progress: Option<&mut dyn FnMut()>,
    spec: Option<ShellProgressSpec>,
) -> Result<BoundedOutput> {
    run_bounded_inner(command, cancelled, timeout, None, progress, spec)
}

/// [`run_bounded`] that also tees both streams into `output_path` — the
/// foreground shell tool's task output file. The in-memory prefix stays capped
/// at [`STREAM_LIMIT`]; the file receives everything up to the 5 GiB task cap.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn run_bounded_with_output_file(
    command: Command,
    cancelled: &impl Fn() -> bool,
    timeout: Duration,
    output_path: &Path,
) -> Result<BoundedOutput> {
    run_bounded_inner(command, cancelled, timeout, Some(output_path), None, None)
}

/// [`run_bounded_with_output_file`] with a liveness callback for the poll loop.
pub(crate) fn run_bounded_with_output_file_progress(
    command: Command,
    cancelled: &impl Fn() -> bool,
    timeout: Duration,
    output_path: &Path,
    progress: Option<&mut dyn FnMut()>,
    spec: Option<ShellProgressSpec>,
) -> Result<BoundedOutput> {
    run_bounded_inner(
        command,
        cancelled,
        timeout,
        Some(output_path),
        progress,
        spec,
    )
}

/// One tick's legacy payload: the live counters plus the static spec.
fn shell_tick_payload(
    live: &Arc<Mutex<super::progress::LiveShellOutput>>,
    spec: &ShellProgressSpec,
    started: Instant,
) -> super::progress::Payload {
    let (output, full_output, total_lines, total_bytes) = {
        let live = live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (output, full_output) = live.snapshot();
        (output, full_output, live.total_lines(), live.total_bytes())
    };
    super::progress::Payload::Shell(Box::new(super::progress::ShellProgressData {
        kind: spec.kind.to_owned(),
        output,
        full_output,
        elapsed_time_seconds: started.elapsed().as_secs_f64(),
        total_lines,
        total_bytes,
        task_id: spec.task_id.clone(),
        timeout_ms: Some(spec.timeout_ms),
    }))
}

/// Publish this tick's payload, fire the caller's callback, and drop the
/// payload if the host did not drain it.
fn emit_shell_tick(
    live: &Arc<Mutex<super::progress::LiveShellOutput>>,
    spec: &ShellProgressSpec,
    started: Instant,
    progress: &mut dyn FnMut(),
) {
    super::progress::publish_thread_payload(shell_tick_payload(live, spec, started));
    progress();
    super::progress::clear_thread_payload();
}

fn run_bounded_inner(
    command: Command,
    cancelled: &impl Fn() -> bool,
    timeout: Duration,
    output_path: Option<&Path>,
    progress: Option<&mut dyn FnMut()>,
    spec: Option<ShellProgressSpec>,
) -> Result<BoundedOutput> {
    run_bounded_inner_with_sink(
        command,
        cancelled,
        timeout,
        output_path,
        progress,
        spec,
        create_output_sink,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_bounded_inner_with_sink(
    mut command: Command,
    cancelled: &impl Fn() -> bool,
    timeout: Duration,
    output_path: Option<&Path>,
    mut progress: Option<&mut dyn FnMut()>,
    spec: Option<ShellProgressSpec>,
    open_sink: impl FnOnce(&Path) -> Result<OutputSink>,
    line_offset: Option<usize>,
) -> Result<BoundedOutput> {
    if cancelled() {
        if output_path.is_some() {
            return Err(anyhow::Error::new(OutputSinkCreationError(
                "Command not started: tool execution cancelled".into(),
            )));
        }
        bail!("tool execution cancelled");
    }
    // Legacy's bash provider appends `< /dev/null` inside the eval'd command
    // (`shellQuoting.ts:92-106`) and, for a pipeline, rewrites `a | b` to
    // `a < /dev/null | b` (`bashPipeCommand.ts`) so the redirect lands on the
    // first segment instead of on `eval` itself. Installing the null stdin on
    // the child process covers both shapes without parsing the pipe boundary:
    // the first segment sees EOF exactly as legacy's rewritten command does,
    // and any later segment reads the pipe, not this handle.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let sink = output_path
        .map(open_sink)
        .transpose()?
        .map(|sink| Arc::new(Mutex::new(sink)));
    #[cfg(windows)]
    let (mut child, process_job) = {
        use crate::lifecycle::windows_process::JobHandle;
        match JobHandle::create() {
            Ok(job) => {
                // spawn_helper creates the shell suspended, assigns it to the
                // job, and resumes it only after assignment. This closes the
                // window where a shell can start an untracked descendant.
                // A job creation failure retains the old taskkill fallback;
                // once a job was created, a failed contained spawn is surfaced
                // rather than silently running without the requested boundary.
                let child = job
                    .spawn_helper(&mut command, 0)
                    .with_context(|| format!("could not start tool process: {command:?}"))?;
                (child, Some(job))
            }
            Err(_) => (
                command
                    .spawn()
                    .with_context(|| format!("could not start tool process: {command:?}"))?,
                None,
            ),
        }
    };
    #[cfg(not(windows))]
    let mut child = command
        .spawn()
        .with_context(|| format!("could not start tool process: {command:?}"))?;
    // Both reader threads feed one live counter so a tick sees the output the
    // child has actually produced so far, not just its liveness
    // (`TaskOutput.ts:177`, `:238-251`).
    let live = Arc::new(Mutex::new(super::progress::LiveShellOutput::default()));
    let stdout = child.stdout.take().context("missing child stdout")?;
    let out = if let Some(offset) = line_offset {
        let (tx, rx) = mpsc::sync_channel(1);
        let partial = Arc::new(Mutex::new((Vec::new(), false)));
        let reader_partial = Arc::clone(&partial);
        thread::spawn(move || {
            let result = read_line_page(stdout, offset);
            if let Ok(output) = &result {
                if let Ok(mut partial) = reader_partial.lock() {
                    *partial = output.clone();
                }
            }
            let _ = tx.send(result);
        });
        CaptureOutput {
            receiver: rx,
            partial,
        }
    } else {
        capture(stdout, sink.clone(), Some(Arc::clone(&live)))
    };
    let err = capture(
        child.stderr.take().context("missing child stderr")?,
        sink.clone(),
        Some(Arc::clone(&live)),
    );
    let started = Instant::now();
    // The child is alive now. Report before the first poll so even a command
    // that exits immediately produces its first (elapsed 0.0) frame.
    if let (Some(callback), Some(spec)) = (progress.as_mut(), spec.as_ref()) {
        emit_shell_tick(&live, spec, started, *callback);
    } else if let Some(callback) = progress.as_mut() {
        callback();
    }
    let status = loop {
        if cancelled() || started.elapsed() >= timeout {
            let reason = if cancelled() {
                "tool execution cancelled"
            } else {
                "tool process timed out"
            };
            terminate_child_tree(
                &mut child,
                #[cfg(windows)]
                process_job.as_ref(),
            );
            // Bounded reader threads can outlive the child: descendants may
            // still hold the pipe handles. Take what each already produced
            // within a short grace window and report it with the failure, so
            // the model sees the compiler errors / partial output that explain
            // the timeout instead of one bare sentence.
            let detail = partial_capture_detail(&out, &err);
            if detail.trim().is_empty() {
                bail!("{reason}");
            }
            bail!(
                "{reason} (after {}s). Output captured before termination:\n{}",
                started.elapsed().as_secs_f64().floor(),
                detail.trim_end()
            );
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        match (progress.as_mut(), spec.as_ref()) {
            (Some(callback), Some(spec)) => {
                // The child is still alive: real liveness, not a timer. The
                // caller's throttle decides whether it becomes a frame.
                emit_shell_tick(&live, spec, started, *callback);
            }
            (Some(callback), None) => callback(),
            (None, _) => {}
        }
        thread::sleep(Duration::from_millis(25));
    };
    // A child can exit while a grandchild keeps its stdout/stderr handles open.
    // Bound the pipe wait too, rather than hanging forever after try_wait succeeds.
    let capture_result =
        receive_capture(&out, started, timeout, cancelled).and_then(|(stdout, out_truncated)| {
            receive_capture(&err, started, timeout, cancelled)
                .map(|(stderr, err_truncated)| (stdout, out_truncated, stderr, err_truncated))
        });
    let (stdout, out_truncated, stderr, err_truncated) = match capture_result {
        Ok(captured) => captured,
        Err(error) => {
            // The shell may already have exited while a descendant still owns
            // an inherited pipe. Reap the tracked tree before returning the
            // pipe timeout/cancellation error.
            terminate_child_tree(
                &mut child,
                #[cfg(windows)]
                process_job.as_ref(),
            );
            let detail = partial_capture_detail(&out, &err);
            if detail.trim().is_empty() {
                return Err(error);
            }
            return Err(anyhow::anyhow!(
                "{error}\nOutput captured before termination:\n{}",
                detail.trim_end()
            ));
        }
    };
    let output_file = sink.map(|sink| {
        let mut sink = sink.lock().unwrap_or_else(|poisoned| {
            let mut sink = poisoned.into_inner();
            sink.report.fail("output capture lock was poisoned".into());
            sink
        });
        sink.finish();
        sink.report.clone()
    });
    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
        truncated: out_truncated || err_truncated,
        stdout_truncated: out_truncated,
        output_file,
    })
}

/// Shape the [`Command`] for one shell-tool call, given the sandbox gate's
/// answer and the installed wrapper.
///
/// Split out of [`execute`] so the branch the gate adds can be asserted
/// without spawning anything: "what would this command run as" is the whole
/// question, and a test that reaches it costs no sandbox process.
fn build_child(
    name: &str,
    command: &str,
    sandboxed: bool,
    wrapper: Option<fn(&str) -> Result<Command>>,
) -> Result<Command> {
    if let (true, Some(wrapper)) = (sandboxed, wrapper) {
        // The gate said sandbox *and* a sandbox runtime is installed.
        return wrapper(command);
    }
    // Every other case — including a `true` with no runtime installed, so a
    // missing sandbox binary cannot turn a working command into a failed one —     // keeps the direct-spawn path this file had before the gate existed.
    if name == "PowerShell" {
        // `getCachedPowerShellPath()` (`Shell.ts:148-154`): the provider spawns
        // the discovered binary — `pwsh` when Core is installed, else Windows
        // PowerShell. The bare name stays as the last resort so a host where
        // the sweep finds nothing still reaches the same spawn error the
        // previous code produced.
        let program = find_powershell().unwrap_or_else(|| PathBuf::from("powershell"));
        let mut child = Command::new(program);
        child.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            command,
        ]);
        return Ok(child);
    }
    // The `Bash` tool runs the discovered POSIX shell — git-bash on Windows (see
    // [`find_suitable_shell`]), a real `sh`/`bash` elsewhere — with `-c`, the
    // same argv shape legacy's provider spawns (`bashProvider.ts:200`). The host
    // default is the fallback only when no POSIX shell exists (a Windows box
    // without Git Bash keeps `cmd /C` rather than failing the call outright); an
    // explicit `CLAUDE_CODE_SHELL`/`SHELL` already won inside the resolver.
    if let Some(shell) = find_suitable_shell() {
        let mut child = Command::new(shell);
        child.args(["-c", command]);
        return Ok(child);
    }
    let mut child = Command::new("cmd");
    child.args(["/D", "/S", "/C", command]);
    Ok(child)
}

fn build_child_with_environment(
    name: &str,
    command: &str,
    sandboxed: bool,
    wrapper: Option<fn(&str) -> Result<Command>>,
    config: Option<&ShellConfig>,
    cwd_tracking_path: Option<&Path>,
) -> Result<Command> {
    // PowerShell cannot source the Bash `.sh` files emitted by hooks.  Keep
    // its existing no-profile invocation and let the dedicated provider own
    // any future PowerShell environment overlay.
    if name != "Bash" {
        // `createPowerShellProvider().buildExecCommand`
        // (`src/utils/shell/powershellProvider.ts:70-74`) ALWAYS appends its
        // exit-code capture: PowerShell's own process status is 1 for any
        // failed last statement, so without this trailer `cmd /c exit 7`
        // surfaces as 1. The provider's shape is `command + cwdTracking`, with
        // the optional `Out-File` for the cwd path and `exit $_ec` last; the
        // leading `\n;` is legacy's, not a typo.
        let status =
            "$_ec = if ($null -ne $LASTEXITCODE) { $LASTEXITCODE } elseif ($?) { 0 } else { 1 }";
        // Force UTF-8 for everything this child writes.
        //
        // `powershell.exe` writes redirected stdout/stderr in the console's
        // active code page (CP936 on a Chinese Windows, CP437/CP850 elsewhere),
        // so `git`, `ipconfig` and every native tool that prints a non-ASCII
        // path or error hands us bytes that are not UTF-8. The capture side can
        // only decode UTF-16 (BOM or NUL distribution) and otherwise falls back
        // to lossy UTF-8, which turns every such character into U+FFFD — the
        // model then reads a file path it cannot open or an error it cannot
        // act on. Setting both encodings inside the child makes its output
        // UTF-8 by construction, so the decoder's lossy fallback is correct.
        //
        // `[Console]::OutputEncoding` governs the redirected streams;
        // `$OutputEncoding` governs what PowerShell hands to a native child's
        // stdin. Guarded with try/catch because a constrained-language or
        // hosted PowerShell can refuse to set the console encoding, and a
        // read-only console must not fail an otherwise valid command.
        let encoding = "try { [Console]::OutputEncoding = [Text.Encoding]::UTF8 } catch {}; try { $OutputEncoding = [Text.Encoding]::UTF8 } catch {}";
        // Capture the user's status before successful encoding helpers can
        // overwrite `$?`; otherwise a failing cmdlet is reported as success.
        let trailer = if let Some(path) = cwd_tracking_path {
            let output = path.to_string_lossy().replace('\'', "''");
            format!(
                "\n; {status}\n; {encoding}\n; (Get-Location).Path | Out-File -FilePath '{output}' -Encoding utf8 -NoNewline\n; exit $_ec"
            )
        } else {
            format!("\n; {status}\n; {encoding}\n; exit $_ec")
        };
        let prepared = format!("{command}{trailer}");
        return build_child(name, &prepared, sandboxed, wrapper);
    }
    let shell_prefix = shell_prefix_from_env();
    let mut prepared = command_with_environment(
        command,
        config.and_then(|config| config.snapshot.as_ref()),
        config.map(|config| config.shell.as_path()),
        shell_prefix.as_deref(),
    );
    // Keep cwd changes made by `cd` alive after this short-lived shell by
    // appending legacy's own trailer to the SAME `&&` chain
    // (`bashProvider.ts:190-196`). Two details are load-bearing:
    //
    //  * No subshell. `eval 'cd nested'` must change the shell that runs the
    //    trailing `pwd -P`; a `( ... )` wrapper hides the `cd` and records the
    //    unchanged directory, which is why the previous shape never persisted
    //    anything.
    //  * A failing command therefore skips the trailer (`&&`), and the child's
    //    status stays the command's -- exactly what legacy returns.
    //
    // On Windows the shell gets `shellCwdFilePath` (POSIX, `/e/...`) while the
    // reader keeps `cwdFilePath` (native, `E:\...`); `bashProvider.ts:112-120`
    // is the split, and [`windows_path_to_posix_path`] is the conversion the
    // snapshot path above already uses.
    if let Some(path) = cwd_tracking_path {
        let shell_path = windows_path_to_posix_path(&path.to_string_lossy());
        let output = shell_quote(&shell_path);
        prepared = format!("{prepared} && pwd -P >| {output}");
    }
    // `bashProvider.ts:189-194` runs `formatShellPrefixCommand` last, after the
    // `&&` chain (snapshot, env, extglob, eval, `pwd -P`) is whole, so the
    // prefix executable receives the entire line as one argument.
    if let Some(prefix) = shell_prefix.as_deref() {
        prepared = format_shell_prefix_command(prefix, &prepared);
    }
    if let (true, Some(wrapper)) = (sandboxed, wrapper) {
        return wrapper(&prepared);
    }
    if let Some(snapshot) = config
        .and_then(|config| config.snapshot.as_ref())
        .filter(|snapshot| snapshot.path.is_file())
    {
        let mut child = Command::new(&snapshot.shell);
        child.args(["-c", &prepared]);
        return Ok(child);
    }
    // The cached snapshot may have been removed by a temporary-directory
    // cleanup while the session is alive.  Legacy clears its cached path and
    // re-enters a login shell for this call so profile initialization is not
    // silently lost.  The shell is the memoized `getShellConfig` answer, not a
    // fresh probe: `findSuitableShell` runs once per session in legacy too.
    if let Some(config) = config {
        let mut child = Command::new(&config.shell);
        // `getSpawnArgs` (`bashProvider.ts:200-206`) builds
        // `['-c', ...(skipLoginShell ? [] : ['-l']), commandString]`, so the
        // login flag follows `-c`, not precedes it. Both orders start the same
        // shell, but the argv is the legacy bytes.
        child.args(["-c", "-l", &prepared]);
        return Ok(child);
    }
    // A CLAUDE_ENV_FILE may be supplied even when snapshot creation failed;
    // POSIX `sh` can still source the env definitions safely.
    if env_script_path().is_some() {
        let mut child = Command::new("sh");
        child.args(["-c", &prepared]);
        return Ok(child);
    }
    build_child(name, command, sandboxed, wrapper)
}

/// Where this process keeps its Rust-native session data: `<home>/data`, with
/// `home` from [`crate::config::codeness_home`] (`CODENESS_CONFIG_DIR`, else
/// `~/.codeness`).
///
/// This is deliberately the same derivation `SettingsSource::DefaultDir` uses
/// for `data_dir` (`rust/config.rs:1087`–`:1090`), so a run that resolves its
/// settings from the default directory writes here too. It is a re-derivation
/// rather than a read of the live `Settings`, because the tool runner is handed
/// a `Workspace` and not the settings object; threading it would mean changing
/// `rust/tools/mod.rs`, which is not this module's file. The consequence is
/// named in `crate::git_operation::session_transcript_path`: under
/// `--settings <file>`, legacy's `data_dir` moves to
/// `dirs::data_local_dir()/.codeness` while this stays on `codeness_home()`.
fn session_data_dir() -> Option<std::path::PathBuf> {
    crate::config::codeness_home().map(|home| home.join("data"))
}

/// Execute a `Bash` or `PowerShell` call.
///
/// Bash's result text is legacy's (`BashTool.tsx:555-622`, `toolErrors.ts:24-35`):
/// the merged stream text on success, `Exit code N` plus that text on a
/// semantic failure. A non-zero status alone is not failure --
/// `interpretCommandResult` exempts `grep`/`rg`/`find`/`diff`/`test`/`[` exit 1.
/// A failed result is returned as an error so the dispatcher marks the tool
/// result as failed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn execute(
    workspace: &mut Workspace,
    name: &str,
    input: &serde_json::Value,
    cancelled: &impl Fn() -> bool,
) -> Result<String> {
    execute_with_background(workspace, name, input, cancelled, None, None)
}

/// The parts of a shell call that are decided before the child is spawned.
///
/// Split out so [`execute_with_background`] and [`run_bash_mode`] share the
/// sandbox gate, snapshot lookup, cwd-tracking trailer and child construction;
/// only the background registry and the result handling differ.
struct PreparedShell {
    child: Command,
    tracking_path: Option<PathBuf>,
    timeout: Duration,
}

/// [`execute`] with the registry an explicit `run_in_background` task is
/// spawned into, and the directory a foreground over-threshold output is
/// copied into. A call that asks for the background without a registry is an
/// error rather than a silent foreground run.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn execute_with_background(
    workspace: &mut Workspace,
    name: &str,
    input: &serde_json::Value,
    cancelled: &impl Fn() -> bool,
    background: Option<&BackgroundTasks>,
    tool_results_dir: Option<&Path>,
) -> Result<String> {
    execute_with_background_progress(
        workspace,
        name,
        input,
        cancelled,
        background,
        tool_results_dir,
        None,
    )
}

/// [`execute_with_background`] with an in-flight liveness callback.
///
/// `progress` is invoked from [`run_bounded`]'s poll loop while the foreground
/// child is alive — roughly every 25 ms. The caller owns throttling; the
/// streaming executor passes a [`crate::streaming_tool_executor::ProgressReporter`],
/// which applies legacy's one-frame-per-30-s rule. A background spawn has no
/// in-flight phase to report and ignores the callback.
///
/// This is [`execute_with_background_data`] with the data half dropped:
/// [`execute_with_background`] keeps the text-only signature its test callers
/// use, while `LocalTools::try_execute` (`rust/tools/mod.rs`) calls the data
/// variant so legacy's `Out` can ride on `ToolResult::data`.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn execute_with_background_progress(
    workspace: &mut Workspace,
    name: &str,
    input: &serde_json::Value,
    cancelled: &impl Fn() -> bool,
    background: Option<&BackgroundTasks>,
    tool_results_dir: Option<&Path>,
    progress: Option<&mut dyn FnMut()>,
) -> Result<String> {
    let (content, _data) = execute_with_background_data(
        workspace,
        name,
        input,
        cancelled,
        background,
        tool_results_dir,
        progress,
    )?;
    Ok(content)
}

/// [`execute_with_background_progress`] plus legacy's `Out` for the call
/// (`ShellResultData`): the mapper text and the structured result together.
///
/// The second element is produced for every call — a foreground run takes its
/// fields from [`ForegroundShell::data`], an explicit `run_in_background` spawn
/// carries the task id with both background flags unset — `LocalTools`
/// stores it on `ToolResult::data`, so nothing recomputes it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_with_background_data(
    workspace: &mut Workspace,
    name: &str,
    input: &serde_json::Value,
    cancelled: &impl Fn() -> bool,
    background: Option<&BackgroundTasks>,
    tool_results_dir: Option<&Path>,
    progress: Option<&mut dyn FnMut()>,
) -> Result<(String, ShellResultData)> {
    let command = Workspace::input_str(input, "command")?;
    if command.is_empty() || command.len() > COMMAND_LIMIT || command.contains('\0') {
        bail!("command must be nonempty and at most 16 KiB without NUL");
    }
    // Legacy's schema fields (`BashTool.tsx:227-242`): a description for
    // UI/task display, an optional millisecond timeout and the background
    // switch. `dangerouslyDisableSandbox` is read by the gate below.
    let description = Workspace::optional_str(input, "description")?.unwrap_or("");
    let run_in_background = Workspace::optional_bool(input, "run_in_background")?.unwrap_or(false);
    let requested_timeout = Workspace::non_negative_usize(input, "timeout")?;
    let prepared = prepare_shell(
        workspace,
        name,
        command,
        input,
        requested_timeout,
        run_in_background,
        cancelled,
    )?;
    if run_in_background {
        let Some(background) = background else {
            bail!("run_in_background requires the background task registry");
        };
        let description = if description.is_empty() {
            command
        } else {
            description
        };
        let (task, output_path) =
            background.spawn_shell_command(prepared.child, command, description)?;
        // `BashTool.tsx:614-616`: the spawn result is the task id plus the file
        // the model can read with `Read`. This is the mapper's
        // `backgroundInfo` with neither background flag set — the model asked
        // for the background, so neither the user nor the assistant budget
        // moved it there.
        return Ok((
            background_info(&task.id, &output_path, None),
            // Legacy's explicit-background `data` (`BashTool.tsx:994-1000`):
            // the task id, empty streams, neither background flag.
            ShellResultData {
                background_task_id: Some(task.id.clone()),
                ..ShellResultData::default()
            },
        ));
    }
    let task_output_dir = task_output_directory();
    let sink_dir = task_output_dir.as_deref().or(tool_results_dir);
    let run = run_prepared_shell(
        workspace,
        name,
        command,
        prepared,
        cancelled,
        sink_dir,
        tool_results_dir,
        progress,
    )?;
    let data = run.data();
    if run.is_error {
        // Legacy throws `ShellError` before `data` exists, so a failed call has
        // no `Out` — only the mapper text that becomes the error message.
        bail!("{}", run.content);
    }
    Ok((run.content, data))
}

/// `!`-mode input (`processBashCommand.tsx:26-116`): select the shell exactly
/// as legacy does — `isPowerShellToolEnabled() &&
/// resolveDefaultShell() == 'powershell'` — then run `command` through that
/// shell tool with `dangerouslyDisableSandbox: true` and hand back the streams
/// unframed, so the caller can build `<bash-stdout>/<bash-stderr>`.
///
/// The selection is re-resolved per command from the merged settings chain.
/// Legacy caches `getInitialSettings()` for the session; see
/// [`configured_default_shell`] for the (benign, one-turn-early) difference.
pub(crate) fn run_bash_mode(
    workspace: &mut Workspace,
    command: &str,
    cancelled: &impl Fn() -> bool,
    tool_results_dir: Option<&Path>,
) -> Result<ForegroundShell> {
    let default_shell = configured_default_shell();
    let name = select_bash_mode_shell(
        cfg!(windows),
        std::env::var("USER_TYPE").ok().as_deref(),
        std::env::var("CLAUDE_CODE_USE_POWERSHELL_TOOL")
            .ok()
            .as_deref(),
        default_shell,
    );
    run_bash_mode_as(workspace, command, cancelled, tool_results_dir, name)
}

/// [`run_bash_mode`] with the shell name supplied. Production obtains it from
/// [`select_bash_mode_shell`]; the parameter exists so both shells' execution
/// paths are testable without mutating process-global settings or environment.
fn run_bash_mode_as(
    workspace: &mut Workspace,
    command: &str,
    cancelled: &impl Fn() -> bool,
    tool_results_dir: Option<&Path>,
    name: &str,
) -> Result<ForegroundShell> {
    if command.is_empty() || command.len() > COMMAND_LIMIT || command.contains('\0') {
        bail!("command must be nonempty and at most 16 KiB without NUL");
    }
    let input = serde_json::json!({
        "command": command,
        "description": "Bash mode",
        "dangerouslyDisableSandbox": true
    });
    let prepared = prepare_shell(workspace, name, command, &input, None, false, cancelled)?;
    let task_output_dir = task_output_directory();
    let sink_dir = task_output_dir.as_deref().or(tool_results_dir);
    run_prepared_shell(
        workspace,
        name,
        command,
        prepared,
        cancelled,
        sink_dir,
        tool_results_dir,
        None,
    )
}

/// Decide the sandbox answer, source the shell snapshot, leave the `pwd -P`
/// trailer for a foreground command and build the child.
fn prepare_shell(
    workspace: &mut Workspace,
    name: &str,
    command: &str,
    input: &serde_json::Value,
    requested_timeout: Option<usize>,
    run_in_background: bool,
    cancelled: &impl Fn() -> bool,
) -> Result<PreparedShell> {
    if cancelled() {
        bail!("tool execution cancelled");
    }
    // Legacy's `BashTool.tsx:896` computes `shouldUseSandbox(input)` at exactly
    // this point and `utils/Shell.ts:213` turns it into `useSandbox`, which
    // decides whether `SandboxManager.wrapWithSandbox` ever sees the command.
    let sandboxed = command_would_be_sandboxed(name, input);
    // `getShellConfig()` (`Shell.ts:139-146`): the bash provider carries the
    // discovered shell plus the one snapshot `createBashShellProvider` takes at
    // construction. Snapshot creation is best-effort by design — if a profile
    // is absent, malformed, or unavailable on this host, the direct spawn
    // below remains byte-compatible. PowerShell has no shell config; its
    // provider is the invocation [`build_child_with_environment`] builds.
    let config = if name == "Bash" {
        get_shell_config(cancelled)
    } else {
        None
    };
    if cancelled() {
        bail!("tool execution cancelled");
    }
    // Legacy's `Shell.exec` creates a cwd tracking file for EVERY foreground
    // provider call and adopts the directory the provider reports
    // (`Shell.ts:385-421`). Both providers write one:
    //  * bashProvider appends `pwd -P >| <shellCwdFilePath>`
    //    (`bashProvider.ts:190-196`) and hands the shell the POSIX spelling
    //    (`/e/...`) while the reader keeps the native one (`E:\...`);
    //  * powershellProvider appends
    //    `(Get-Location).Path | Out-File -FilePath '<cwdFilePath>'`
    //    (`powershellProvider.ts:65-74`, already rendered by
    //    [`build_child_with_environment`]) with a native path on both sides —
    //    the POSIX/native split is Bash's, not PowerShell's.
    // Omitting PowerShell here left its reset (`resetCwdIfOutsideProject`) and
    // persistence dead: the trailer had nothing to write and the reset gate
    // below never fired. A background call has no foreground result to update,
    // so it skips the trailer, and a sandboxed call is excluded until the
    // sandbox lane owns its temp path (legacy would move it into
    // `sandboxTmpDir`).
    let tracking_path = if !sandboxed && !run_in_background {
        let id = CWD_TRACKING_ID.fetch_add(1, Ordering::Relaxed);
        Some(env::temp_dir().join(format!("codeness-{}-cwd-{id}", std::process::id())))
    } else {
        None
    };
    let mut child = build_child_with_environment(
        name,
        command,
        sandboxed,
        sandbox_wrapper(),
        config.as_ref(),
        tracking_path.as_deref(),
    )?;
    scrub_subprocess_environment(&mut child);
    // Git Bash (MSYS2) cannot resolve a `\\?\C:\...` verbatim cwd: it treats
    // the prefix as a literal name and the shell exits 1 with no output.
    // `canonicalize`/`tempfile` emit the verbatim form, so strip it before the
    // spawn. Non-verbatim paths (every POSIX host) pass through unchanged.
    child.current_dir(strip_verbatim_prefix(workspace.root()).as_ref());
    // Legacy's foreground budget (`BashTool.tsx:860`,
    // `PowerShellTool.tsx:698`): `timeout || getDefaultTimeoutMs()`, with
    // PowerShell additionally clamped to `getMaxTimeoutMs()`. The 15/30s
    // constants above stay as the pre-existing bounded-runner floor for
    // non-tool callers; tool calls now take the legacy budgets, so the
    // advertised 120000ms default and the `BASH_*_TIMEOUT_MS` overrides both
    // reach the runner `run_bounded` already honours. Zero means "unset",
    // as `timeout || default` does.
    Ok(PreparedShell {
        child,
        tracking_path,
        timeout: Duration::from_millis(effective_timeout_ms(name, requested_timeout)),
    })
}

/// One foreground shell result: the raw streams (for `!` mode), the formatted
/// tool content, and the `tool-results/` copy legacy's Bash/PowerShell arms
/// make when the output file outgrew `getMaxOutputLength()`.
pub(crate) struct ForegroundShell {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub content: String,
    pub is_error: bool,
    pub persisted_output_path: Option<PathBuf>,
    pub persisted_output_size: Option<u64>,
    /// `Out.returnCodeInterpretation` (`BashTool.tsx:808`,
    /// `PowerShellTool.tsx:649`): `grep`'s "No matches found" and the rest of
    /// [`super::bash_semantics::interpret_command_result`]'s table. `None` for
    /// a failed command: legacy builds `Out` only after the `ShellError` throw.
    pub return_code_interpretation: Option<String>,
    /// `Out.noOutputExpected` (`BashTool.tsx:809`): [`is_silent_bash_command`]
    /// on this call's command. Always `false` for PowerShell, whose `Out`
    /// (`PowerShellTool.tsx:246-258`) has no such key and whose UI has no
    /// "Done" label.
    pub no_output_expected: bool,
}

impl ForegroundShell {
    /// The foreground half of legacy's `Out` (`BashTool.tsx:803-816`).
    ///
    /// `interrupted` is `false`: this runner treats cancellation as an error
    /// instead of returning an interrupted result (see
    /// [`powershell_tool_result`]), so no completed run is interrupted.
    /// `backgroundTaskId` and the two background flags belong to the arms
    /// [`backgrounded_result`] builds; a foreground call never has one.
    pub(crate) fn data(&self) -> ShellResultData {
        ShellResultData {
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
            interrupted: false,
            return_code_interpretation: self.return_code_interpretation.clone(),
            no_output_expected: self.no_output_expected,
            background_task_id: None,
            backgrounded_by_user: false,
            assistant_auto_backgrounded: false,
            persisted_output_path: self.persisted_output_path.clone(),
            persisted_output_size: self.persisted_output_size,
        }
    }
}

/// `shouldMaintainProjectWorkingDir` (`src/utils/envUtils.ts:111-113`):
/// `CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR` truthy means every Bash call
/// starts from the original cwd, and a `cd` inside it is reset silently.
fn should_maintain_project_working_dir() -> bool {
    env::var("CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR")
        .is_ok_and(|value| crate::config::is_env_truthy(&value))
}

/// `pathInAllowedWorkingPath` (`src/utils/permissions/filesystem.ts:683-705`):
/// true when the reported directory is one of the allowed working roots or
/// lies inside one. Both sides are canonicalized so a symlink/junction cannot
/// make an outside directory look like a child, and `\\?\` verbatim spellings
/// from [`Path::canonicalize`] compare equal on both sides.
fn path_is_within_allowed_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let candidate = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    roots.iter().any(|root| {
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());
        candidate.starts_with(&root)
    })
}

/// `resetCwdIfOutsideProject` (`src/tools/BashTool/utils.ts:170-192`).
///
/// Called after the shell provider adopted the reported directory, so
/// `workspace.root()` is legacy's `getCwd()`. Returns the original cwd when
/// the model must be told about the reset (the non-maintain arm); maintain
/// mode resets silently and returns `None`, exactly as the legacy function
/// returns `false` there.
fn reset_cwd_if_outside_project(workspace: &mut Workspace) -> Option<PathBuf> {
    let maintain = should_maintain_project_working_dir();
    let allowed = workspace.allowed_roots();
    let outside = !path_is_within_allowed_roots(workspace.root(), &allowed);
    if !maintain && !outside {
        return None;
    }
    if maintain {
        let _ = workspace.reset_shell_cwd();
        None
    } else if workspace.reset_shell_cwd() {
        Some(workspace.original_root().to_path_buf())
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn run_prepared_shell(
    workspace: &mut Workspace,
    name: &str,
    command: &str,
    prepared: PreparedShell,
    cancelled: &impl Fn() -> bool,
    sink_dir: Option<&Path>,
    tool_results_dir: Option<&Path>,
    progress: Option<&mut dyn FnMut()>,
) -> Result<ForegroundShell> {
    let PreparedShell {
        child,
        tracking_path,
        timeout,
    } = prepared;
    // Legacy always creates a task output file in file mode and deletes it
    // when the whole content fit inline (`TaskOutput.#readStdoutFromFile` ->
    // `outputFileRedundant` -> `deleteOutputFile`). The sink is
    // `<task dir>/<task id>.output`; `sink_dir` is the live task directory when
    // `main.rs` installed one, and falls back to `tool-results/` only for a
    // caller with no task registry. It is removed once redundant; if the
    // model-facing `<task id>.txt` copy fails, the sink remains readable.
    let sink_dir = sink_dir.or(tool_results_dir);
    // Legacy generates the task id before the child starts and puts it on
    // every progress payload (`Shell.ts:285-286` → `BashTool.tsx:674`), so the
    // id exists even on the sink-less path this port keeps for tests.
    let task_id = super::background_tasks::generate_task_id("local_bash");
    let output_file = sink_dir.map(|dir| {
        let path = dir.join(format!("{task_id}.output"));
        (task_id.clone(), path)
    });
    let spec = ShellProgressSpec {
        kind: if name == "PowerShell" {
            super::progress::POWERSHELL_PROGRESS
        } else {
            super::progress::BASH_PROGRESS
        },
        task_id: Some(task_id),
        timeout_ms: timeout.as_millis() as u64,
    };
    let output = match output_file.as_ref() {
        Some((_, path)) => run_bounded_with_output_file_progress(
            child,
            cancelled,
            timeout,
            path,
            progress,
            Some(spec),
        ),
        None => run_bounded_progress(child, cancelled, timeout, progress, Some(spec)),
    };
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            if let Some(path) = tracking_path.as_deref() {
                let _ = fs::remove_file(path);
            }
            if error.downcast_ref::<OutputSinkCreationError>().is_none() {
                if let Some((_, path)) = output_file.as_ref() {
                    let report = OutputFileReport {
                        failure: Some(error.to_string()),
                        ..OutputFileReport::default()
                    };
                    if let Ok(saved) = persist_foreground_capture(
                        path,
                        None,
                        &report,
                        &error.to_string(),
                        None,
                        MAX_PERSISTED_SIZE,
                    ) {
                        bail!("{}", saved.content);
                    }
                    let _ = fs::remove_file(path);
                }
            }
            return Err(error);
        }
    };
    if let Some(path) = tracking_path.as_deref() {
        if let Ok(reported) = fs::read_to_string(path) {
            let reported = reported.trim().trim_start_matches('\u{feff}');
            if !reported.is_empty() {
                // `pwd -P` under Git Bash spells a Windows directory POSIX-ly
                // (`/e/...`). Legacy converts the reported path back with
                // `posixPathToWindowsPath` before `setCwd` (`Shell.ts:400-414`);
                // without that conversion `Path::canonicalize` cannot resolve
                // the value. PowerShell's `(Get-Location).Path` is already
                // native, and the converter is identity for a path without a
                // leading `/`, so the same line serves both providers.
                // PowerShell 5.1's `Out-File -Encoding utf8` prefixes a BOM,
                // stripped above. `update_shell_cwd` returns Ok(false) when the
                // adopted directory no longer exists, which leaves `root()` at
                // the old value for the reset pass.
                let native = if cfg!(windows) {
                    crate::sandbox::posix_path_to_windows_path(reported)
                } else {
                    reported.to_owned()
                };
                let _ = workspace.update_shell_cwd(Path::new(&native));
            }
        }
        let _ = fs::remove_file(path);
    }
    // `resetCwdIfOutsideProject` (`src/tools/BashTool/utils.ts:170-192`) runs
    // after the provider adopted the reported directory and on every
    // foreground main-thread call. A `cd`/`Set-Location` outside the
    // workspace's allowed roots is undone, and the model is told where the
    // shell is now; in maintain mode the reset is silent. The notice is
    // appended only to a successful result: both legacy tools throw
    // `ShellError` (BashTool.tsx:939, PowerShellTool.tsx:584) before the
    // mapper that would carry `stderrForShellReset` runs.
    let shell_reset_notice = tracking_path
        .as_deref()
        .and_then(|_| reset_cwd_if_outside_project(workspace))
        .map(|original| {
            format!(
                "Shell cwd was reset to {}",
                strip_verbatim_prefix(&original).display()
            )
        });
    let stdout = decode_shell_output(&output.stdout);
    let stderr = decode_shell_output(&output.stderr);
    // Legacy hands `trackGitOperations` a single string: `result.stdout`
    // (`BashTool.tsx:683`, `PowerShellTool.tsx:504`), which for both shells
    // already contains stderr because the two share one descriptor — "stderr is
    // interleaved in stdout (merged fd) — result.stdout has both"
    // (`BashTool.tsx:685`); `PowerShellTool.tsx:565` says the same of its own
    // stream ("merged into stdout here"). This runner captures the streams
    // separately, so the merged text is rebuilt here with the same join legacy
    // uses for its other git-op scan: `(stdout ?? '') + '\n' + (stderr ?? '')`
    // (`collapseReadSearch.ts:568`). The newline shape cannot change what is
    // found — every pattern `trackGitOperations` reaches excludes whitespace —     // so this is the join, not an approximation of a merge.
    //
    // Divergence, named: a real merged descriptor interleaves the two streams
    // chronologically, so when a PR URL appears in *both* streams legacy matches
    // the earlier occurrence and this always matches stdout's. A URL in stderr
    // only is still found either way.
    let tracked_output = format!("{stdout}\n{stderr}");
    // `trackGitOperations` (`src/tools/shared/gitOperationTracking.ts:189`),
    // called where legacy calls it: once the command has finished, with its exit
    // code and merged output, before that output is turned into tool content. In
    // this fork the function's analytics and counter statements are inert —
    // OTLP counters are never created, because `initializeTelemetry` returns
    // before building a meter (`src/utils/telemetry/instrumentation.ts:402`, so
    // `setMeterState` never runs and `getCommitCounter()`/`getPrCounter()` stay
    // `null`). Its one live effect is the `pr-link` entry `linkSessionToPR`
    // appends (`src/utils/sessionStorage.ts:2759`). See `rust/git_operation.rs`
    // for exactly which statements the port replays and which it omits.
    //
    // The return value is dropped, which is what legacy's `void` signature
    // (`:193`) does; what makes this wiring rather than a no-op is the transcript
    // write the call performs, asserted end to end by
    // `tests/git_operation_wiring_fixture.rs`.
    //
    // A shell command that ran successfully must not turn into an error because
    // the tracking sink could not be located, so an unresolved home skips
    // tracking rather than propagating — legacy's call is in a `void import()`
    // chain for the same reason (`gitOperationTracking.ts:232`).
    if let Some(data_dir) = session_data_dir() {
        crate::git_operation::track_git_operations(
            &command,
            output.status.code().unwrap_or(-1),
            &tracked_output,
            &data_dir,
            workspace.root(),
        );
    }
    // Legacy's model-facing text: `mapToolResultToToolResultBlockParam`
    // (`BashTool.tsx:555-622`) sends the merged stream text for a successful
    // command, while a semantic failure goes through `ShellError` ->
    // `formatError` (`toolErrors.ts:24-35`), whose text is `Exit code N`
    // followed by that same output. `interpretCommandResult`
    // (`commandSemantics.ts:117`) decides whether a non-zero status is a
    // failure at all: `grep`/`rg`/`find`/`diff`/`test`/`[` exit 1 is not.
    //
    // PowerShell has its own mapper and semantics table
    // (`PowerShellTool/commandSemantics.ts`): the completed command's content is
    // the merged stream text, and only `grep`/`rg`/`findstr` exit 1 or
    // `robocopy` 0-7 are non-errors. A failure is `Exit code N` plus that
    // merged text.
    let result = if name == "Bash" {
        bash_tool_result(command, &stdout, &stderr, output.status.code())
    } else {
        powershell_tool_result(command, &stdout, &stderr, output.status.code())
    };
    let is_error = result.is_error;
    let error_status_line = is_error
        .then(|| result.content.lines().next())
        .flatten()
        .filter(|line| line.starts_with("Exit code "))
        .map(str::to_owned);
    let mut content = result.content;
    if !is_error {
        if let Some(notice) = shell_reset_notice {
            content = if content.is_empty() {
                notice
            } else {
                format!("{content}\n{notice}")
            };
        }
    }
    if output.truncated {
        content.push_str("\n(output truncated at 64 KiB per stream)");
    }
    let mut persisted_output_path = None;
    let mut persisted_output_size = None;
    let mut retain_output_file = false;
    if let (Some((task_id, source)), Some(report)) =
        (output_file.as_ref(), output.output_file.as_ref())
    {
        let file_size = fs::metadata(source).map(|meta| meta.len());
        let verified_complete = report.is_complete()
            && file_size
                .as_ref()
                .is_ok_and(|size| *size == report.payload_bytes);
        if !verified_complete
            || file_size
                .as_ref()
                .is_ok_and(|size| *size > max_output_length() as u64)
        {
            let destination =
                tool_results_dir.map(|directory| directory.join(format!("{task_id}.txt")));
            let recovery_status = output.status.code().map(|code| format!("Exit code {code}"));
            let status_line = if !verified_complete
                || file_size
                    .as_ref()
                    .is_ok_and(|size| *size > MAX_PERSISTED_SIZE)
            {
                recovery_status.as_deref()
            } else {
                error_status_line.as_deref()
            };
            match persist_foreground_capture(
                source,
                destination.as_deref(),
                report,
                &merge_streams(&stdout, &stderr),
                status_line,
                MAX_PERSISTED_SIZE,
            ) {
                Ok(saved) => {
                    retain_output_file = saved.path == *source;
                    content = saved.content;
                    persisted_output_path = Some(saved.path);
                    persisted_output_size = Some(saved.size);
                }
                Err(error) => {
                    retain_output_file = true;
                    content = format!(
                        "{INCOMPLETE_CAPTURE_NOTICE}\nCould not recover the output capture file: {error}\nOnly the bounded inline capture follows.\n\n{content}"
                    );
                }
            }
        }
    }
    if !retain_output_file {
        if let Some((_, path)) = output_file.as_ref() {
            let _ = fs::remove_file(path);
        }
    }
    Ok(ForegroundShell {
        stdout: stdout.to_string(),
        stderr: stderr.to_string(),
        exit_code: output.status.code(),
        content,
        is_error,
        persisted_output_path,
        persisted_output_size,
        return_code_interpretation: result.return_code_interpretation,
        no_output_expected: result.no_output_expected,
    })
}

/// `stripEmptyLines` (`src/tools/BashTool/utils.ts:20-39`): drop leading and
/// trailing lines that hold only whitespace, preserving the interior bytes.
fn strip_empty_lines(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let Some(start) = lines.iter().position(|line| !line.trim().is_empty()) else {
        return String::new();
    };
    let end = lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .unwrap_or(start);
    lines[start..=end].join("\n")
}

/// `ASSISTANT_BLOCKING_BUDGET_MS` (`BashTool.tsx:57`): how long assistant mode
/// lets a blocking foreground command hold the main thread before moving it to
/// the background (`:974-984`). The sentence below prints it in seconds, as
/// legacy does.
pub(crate) const ASSISTANT_BLOCKING_BUDGET_MS: u64 = 15_000;

/// `BASH_SEMANTIC_NEUTRAL_COMMANDS` (`BashTool.tsx:77`): pure output/status
/// commands. In `||` position they are skipped, so `false || true` on its own
/// does not make a command list silent.
const BASH_SEMANTIC_NEUTRAL_COMMANDS: [&str; 5] = ["echo", "printf", "true", "false", ":"];

/// `BASH_SILENT_COMMANDS` (`BashTool.tsx:81`): commands that normally print
/// nothing on success — the set behind `noOutputExpected`.
const BASH_SILENT_COMMANDS: [&str; 14] = [
    "mv", "cp", "rm", "mkdir", "rmdir", "chmod", "chown", "chgrp", "touch", "ln", "cd", "export",
    "unset", "wait",
];

/// Why a command that began in the foreground finished in the background.
///
/// Legacy sets at most one of the two flags: `assistantAutoBackgrounded` when
/// the blocking budget elapsed (`BashTool.tsx:979`, `:1022-1026`), and
/// `backgroundedByUser` when the user backgrounded it with Ctrl+B
/// (`:1095-1103`).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShellBackgroundOrigin {
    /// `Out.backgroundedByUser`.
    User,
    /// `Out.assistantAutoBackgrounded`.
    AssistantBudget,
}

#[allow(dead_code)]
impl ShellBackgroundOrigin {
    fn backgrounded_by_user(self) -> bool {
        matches!(self, Self::User)
    }

    fn assistant_auto_backgrounded(self) -> bool {
        matches!(self, Self::AssistantBudget)
    }
}

/// Legacy's `Out` (`BashTool.tsx:279-293`, `PowerShellTool.tsx:246-258`): the
/// structured result `BASH_OUTPUT_SCHEMA` (`rust/tools/mod.rs:1701`) advertises.
/// [`ForegroundShell::data`] produces the foreground half and
/// [`backgrounded_result`] the two background arms.
///
/// The struct is `Bash`'s shape; PowerShell's twin omits `noOutputExpected`
/// (its UI has no "Done" label, `PowerShellTool/UI.tsx:112`).
///
/// Produced on every shell call ([`execute_with_background_data`]) and
/// attached to `ToolResult::data` by `LocalTools::try_execute`
/// (`rust/tools/mod.rs`), which is what legacy's mapper answers with. The
/// fields and the texts are real — nothing here is a placeholder value.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ShellResultData {
    pub stdout: String,
    pub stderr: String,
    pub interrupted: bool,
    pub return_code_interpretation: Option<String>,
    pub no_output_expected: bool,
    pub background_task_id: Option<String>,
    pub backgrounded_by_user: bool,
    pub assistant_auto_backgrounded: bool,
    pub persisted_output_path: Option<PathBuf>,
    pub persisted_output_size: Option<u64>,
}

#[allow(dead_code)]
impl ShellResultData {
    /// The background arm of `Out`: the task id plus exactly one of the two
    /// flags (`BashTool.tsx:1083-1103`, `PowerShellTool.tsx:921-948`).
    fn backgrounded(task_id: &str, origin: ShellBackgroundOrigin) -> Self {
        Self {
            background_task_id: Some(task_id.to_owned()),
            backgrounded_by_user: origin.backgrounded_by_user(),
            assistant_auto_backgrounded: origin.assistant_auto_backgrounded(),
            ..Self::default()
        }
    }

    /// The object `BASH_OUTPUT_SCHEMA` describes, keyed the way the schema and
    /// legacy's `Out` spell it. Optional keys appear only when set: legacy's
    /// literal assigns JS `undefined` there (`BashTool.tsx:803-816`) and
    /// `JSON.stringify` drops those keys.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        object.insert("stdout".to_owned(), self.stdout.clone().into());
        object.insert("stderr".to_owned(), self.stderr.clone().into());
        object.insert("interrupted".to_owned(), self.interrupted.into());
        if let Some(interpretation) = &self.return_code_interpretation {
            object.insert(
                "returnCodeInterpretation".to_owned(),
                interpretation.clone().into(),
            );
        }
        object.insert(
            "noOutputExpected".to_owned(),
            self.no_output_expected.into(),
        );
        if let Some(task_id) = &self.background_task_id {
            object.insert("backgroundTaskId".to_owned(), task_id.clone().into());
        }
        if self.backgrounded_by_user {
            object.insert("backgroundedByUser".to_owned(), true.into());
        }
        if self.assistant_auto_backgrounded {
            object.insert("assistantAutoBackgrounded".to_owned(), true.into());
        }
        if let Some(path) = &self.persisted_output_path {
            object.insert(
                "persistedOutputPath".to_owned(),
                path.display().to_string().into(),
            );
        }
        if let Some(size) = self.persisted_output_size {
            object.insert("persistedOutputSize".to_owned(), size.into());
        }
        serde_json::Value::Object(object)
    }

    /// `BashToolResultMessage.tsx:156`: with no output the row shows
    /// `returnCodeInterpretation || (noOutputExpected ? "Done" : "(No output)")`.
    /// A background task shows "Running in the background" instead, and the
    /// cwd-reset notice is its own row, so both answer `None` here.
    fn empty_output_label(&self) -> Option<&str> {
        if self.background_task_id.is_some() {
            return None;
        }
        if !self.stdout.is_empty() || !self.stderr.trim().is_empty() {
            return None;
        }
        Some(
            self.return_code_interpretation
                .as_deref()
                .unwrap_or(if self.no_output_expected {
                    "Done"
                } else {
                    "(No output)"
                }),
        )
    }
}

/// `mapToolResultToToolResultBlockParam`'s `backgroundInfo`
/// (`BashTool.tsx:606-617`, `PowerShellTool.tsx:419-427`): the model-facing
/// sentence for a command that outlived the call. Precedence is legacy's: the
/// assistant budget, then the user flag, then a plain `run_in_background`
/// spawn.
fn background_info(
    task_id: &str,
    output_path: &Path,
    origin: Option<ShellBackgroundOrigin>,
) -> String {
    let output_path = output_path.display();
    match origin {
        Some(ShellBackgroundOrigin::AssistantBudget) => format!(
            "Command exceeded the assistant-mode blocking budget ({}s) and was moved to the background with ID: {task_id}. It is still running — you will be notified when it completes. Output is being written to: {output_path}. In assistant mode, delegate long-running work to a subagent or use run_in_background to keep this conversation responsive.",
            ASSISTANT_BLOCKING_BUDGET_MS / 1000
        ),
        Some(ShellBackgroundOrigin::User) => format!(
            "Command was manually backgrounded by user with ID: {task_id}. Output is being written to: {output_path}"
        ),
        None => format!(
            "Command running in background with ID: {task_id}. Output is being written to: {output_path}"
        ),
    }
}

/// The result legacy returns when a foreground command is moved to the
/// background mid-flight (`BashTool.tsx:1083-1103`,
/// `PowerShellTool.tsx:921-948`): empty streams, the task id, one flag, and
/// the mapper's `backgroundInfo` as the whole content — `[stdout, stderr,
/// backgroundInfo].filter(Boolean).join('\n')` with two empty strings.
///
/// `dead_code`: this port has no in-flight backgrounding control yet — the
/// runner blocks inside `run_bounded` and the TUI has no Ctrl+B arm — so the
/// tests below are the callers today. The text and both flags are legacy's
/// bytes, which is what the next wiring step will surface.
#[allow(dead_code)]
pub(crate) fn backgrounded_result(
    task_id: &str,
    output_path: &Path,
    origin: ShellBackgroundOrigin,
) -> (String, ShellResultData) {
    (
        background_info(task_id, output_path, Some(origin)),
        ShellResultData::backgrounded(task_id, origin),
    )
}

/// Add one trimmed, non-empty part to [`bash_command_parts`]' output.
fn push_command_part(current: &mut String, parts: &mut Vec<String>) {
    let part = current.trim();
    if !part.is_empty() {
        parts.push(part.to_owned());
    }
    current.clear();
}

/// The operator shape `splitCommandWithOperators` hands
/// [`is_silent_bash_command`]: words with the control operators and
/// redirections kept as their own entries, one entry per line.
///
/// That splitter is private to `rust/tools/bash_semantics.rs:964` and this lane
/// owns only this file, so the operator cases are rebuilt here for
/// classification — the same private-in-another-file situation
/// `collapse_read_search::bash_command_parts` documents. Quoted spans and
/// backslash escapes are honoured. `None` stands for the unterminated quote
/// that makes legacy's shell-quote parse throw, which `isSilentBashCommand`
/// catches as `false` (`BashTool.tsx:181-186`).
///
/// Divergence, named: heredoc bodies are not extracted, so their lines are
/// tokenized as commands. That can only make the answer `false` where legacy
/// might say `true` (e.g. `mv a b <<EOF`), i.e. `(No output)` instead of a
/// wrong `Done`.
fn bash_command_parts(command: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = command.chars().collect();
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                current.push('\\');
                if let Some(next) = chars.get(i + 1) {
                    current.push(*next);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            quote @ ('\'' | '"') => {
                let mut end = i + 1;
                while end < chars.len() && chars[end] != quote {
                    end += if quote == '"' && chars[end] == '\\' {
                        2
                    } else {
                        1
                    };
                }
                if end >= chars.len() {
                    return None;
                }
                current.extend(&chars[i..=end]);
                i = end + 1;
            }
            '\n' | '\r' => {
                push_command_part(&mut current, &mut parts);
                i += 1;
            }
            '|' | '&' | ';' | '<' | '>' | '(' | ')' => {
                push_command_part(&mut current, &mut parts);
                let three: String = chars[i..].iter().take(3).collect();
                let two: String = chars[i..].iter().take(2).collect();
                let operator = if three == "<<<" {
                    three
                } else if matches!(
                    two.as_str(),
                    "&&" | "||" | ">>" | ">&" | "|&" | ";&" | ";;" | "<<"
                ) {
                    two
                } else {
                    chars[i].to_string()
                };
                i += operator.chars().count();
                parts.push(operator);
            }
            other => {
                current.push(other);
                i += 1;
            }
        }
    }
    push_command_part(&mut current, &mut parts);
    Some(parts)
}

/// `isSilentBashCommand` (`BashTool.tsx:178-213`): true when every command in
/// the list normally prints nothing on success, so a successful run's empty
/// output is legacy's `Done` rather than `(No output)`.
///
/// `||` gets the one special case: a neutral fallback (`cmd || true`) is
/// skipped, so a command list made only of fallbacks is not silent. `&&`, `;`
/// and `|` do not (`:208-211`). Redirection targets are skipped only for
/// `>`, `>>` and `>&`, exactly the three legacy lists; `<` is a part of its own
/// and therefore never silent, as it is in legacy.
fn is_silent_bash_command(command: &str) -> bool {
    let Some(parts) = bash_command_parts(command) else {
        return false;
    };
    if parts.is_empty() {
        return false;
    }
    let mut has_non_fallback_command = false;
    let mut last_operator: Option<&str> = None;
    let mut skip_next_as_redirect_target = false;
    for part in &parts {
        if skip_next_as_redirect_target {
            skip_next_as_redirect_target = false;
            continue;
        }
        match part.as_str() {
            ">" | ">>" | ">&" => {
                skip_next_as_redirect_target = true;
                continue;
            }
            "||" | "&&" | "|" | ";" => {
                last_operator = Some(part.as_str());
                continue;
            }
            _ => {}
        }
        let base_command = part.split_whitespace().next().unwrap_or("");
        if base_command.is_empty() {
            continue;
        }
        if last_operator == Some("||") && BASH_SEMANTIC_NEUTRAL_COMMANDS.contains(&base_command) {
            continue;
        }
        has_non_fallback_command = true;
        if !BASH_SILENT_COMMANDS.contains(&base_command) {
            return false;
        }
    }
    has_non_fallback_command
}

/// One shell call's model-facing text plus the `Out` fields legacy computes
/// from the same command (`BashTool.tsx:808-809`, `PowerShellTool.tsx:649`).
#[derive(Debug, PartialEq, Eq)]
struct ShellContent {
    content: String,
    is_error: bool,
    return_code_interpretation: Option<String>,
    no_output_expected: bool,
}

/// The `Bash` tool's model-facing text, error flag, and the two `Out` fields.
///
/// Legacy gives the child ONE descriptor (`Shell.ts` `stdio: ['pipe', fd, fd]`),
/// so `result.stdout` already contains stderr and the mapper sends that merged
/// text. This runner keeps two pipes; [`merge_streams`] reproduces the byte
/// order of sequential writes, while a true cross-stream interleave is
/// unrecoverable and is the named divergence (the same one `tracked_output`
/// documents above).
///
/// `exit_code == None` takes legacy's `#exitHandler` fallback of 1
/// (`ShellCommand.ts:195-203`) rather than inventing a "signal" word.
///
/// A failed command carries neither `Out` field: legacy throws `ShellError`
/// (`BashTool.tsx:712-717`) before the `data` object is built, so the
/// interpretation exists only for the non-error exit codes that have one.
fn bash_tool_result(
    command: &str,
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
) -> ShellContent {
    let merged = merge_streams(stdout, stderr);
    let code = exit_code.unwrap_or(1);
    let interpretation =
        super::bash_semantics::interpret_command_result(command, i64::from(code), &merged, "");
    if interpretation.is_error {
        // `formatError` joins non-empty parts with `\n` and trims the result.
        let output = merged.trim_end();
        let content = if output.trim().is_empty() {
            format!("Exit code {code}")
        } else {
            format!("Exit code {code}\n{output}")
        };
        ShellContent {
            content,
            is_error: true,
            return_code_interpretation: None,
            no_output_expected: false,
        }
    } else {
        ShellContent {
            content: strip_empty_lines(&merged),
            is_error: false,
            return_code_interpretation: interpretation.message,
            no_output_expected: is_silent_bash_command(command),
        }
    }
}

/// Rebuild legacy's single merged descriptor from the two pipes this runner
/// captures: the streams written one after the other.
///
/// When BOTH streams are non-empty they meet with exactly one `\n`, added only
/// if stdout does not already end with one. A bare
/// `format!("{stdout}{stderr}")` fused the last stdout line with the first
/// stderr line whenever stdout had no trailing newline (`printf 'a'; printf 'b'
/// >&2` became `ab`), inventing a token the shell never wrote. The conditional
/// newline also leaves the common case byte-identical: stdout that ends with
/// `\n` already separates the streams, and an unconditional join would insert a
/// blank line that a single merged descriptor never contains.
///
/// A single-stream result is returned verbatim — the other common path, and
/// what the tracking join (`tracked_output`) already does.
///
/// The tracking path deliberately keeps its unconditional `"{stdout}\n{stderr}"`
/// join: `trackGitOperations` only regex-scans for whitespace-free tokens, so
/// an extra newline there is invisible, and changing it would touch a stream
/// the git-op transcript pins.
fn merge_streams(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) if stdout.ends_with('\n') => format!("{stdout}{stderr}"),
        (false, false) => format!("{stdout}\n{stderr}"),
        (true, false) => stderr.to_owned(),
        (false, true) => stdout.to_owned(),
        (true, true) => String::new(),
    }
}

struct PersistedForegroundCapture {
    path: PathBuf,
    size: u64,
    content: String,
}

fn copy_output_prefix(source: &Path, destination: &Path, limit: u64) -> std::io::Result<u64> {
    let input = fs::File::open(source)?;
    let expected = input.metadata()?.len().min(limit);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    if input.metadata()?.len() <= limit && fs::hard_link(source, destination).is_ok() {
        let result = fs::File::open(destination).and_then(|file| {
            let size = file.metadata()?.len();
            if size != expected {
                return Err(std::io::Error::other(
                    "output capture changed during promotion",
                ));
            }
            Ok(size)
        });
        if result.is_err() {
            let _ = fs::remove_file(destination);
        }
        return result;
    }
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let result = (|| {
        let copied = std::io::copy(&mut input.take(limit), &mut output)?;
        output.flush()?;
        if copied != expected || output.metadata()?.len() != expected {
            return Err(std::io::Error::other(
                "output capture changed during promotion",
            ));
        }
        let readable = fs::File::open(destination)?;
        if readable.metadata()?.len() != expected {
            return Err(std::io::Error::other(
                "output capture changed after promotion",
            ));
        }
        Ok(copied)
    })();
    drop(output);
    if result.is_err() {
        let _ = fs::remove_file(destination);
    }
    result
}

fn persist_foreground_capture(
    source: &Path,
    destination: Option<&Path>,
    report: &OutputFileReport,
    inline_preview: &str,
    error_status_line: Option<&str>,
    limit: u64,
) -> Result<PersistedForegroundCapture> {
    let source_file = fs::File::open(source)
        .with_context(|| format!("could not read captured output {}", source.display()))?;
    let source_size = source_file.metadata()?.len();
    let promoted = destination.and_then(|destination| {
        copy_output_prefix(source, destination, limit)
            .ok()
            .map(|size| (destination.to_owned(), size))
    });
    let (saved, saved_size) = promoted.unwrap_or_else(|| (source.to_owned(), source_size));
    let saved_file = fs::File::open(&saved)
        .with_context(|| format!("could not read retained output {}", saved.display()))?;
    if saved_file.metadata()?.len() != saved_size {
        bail!("retained output changed after verification");
    }
    let complete_capture = report.is_complete() && source_size == report.payload_bytes;
    let persistence_capped = saved_size < source_size;
    let prefix = if complete_capture || inline_preview.is_empty() {
        read_output_prefix(&saved, max_output_length())
            .context("could not read retained output preview")?
    } else {
        inline_preview.to_owned()
    };
    let trimmed = trim_shell_output(&prefix);
    // Head+tail preview: `trimmed` is only the file's prefix, so when more
    // was captured than the preview shows, append the file's true tail —
    // a shell command's verdict ("FAIL", final counts) is at its end, and
    // a head-only preview forced a re-read of the persisted file to see it.
    let (head, head_more) =
        crate::mcp::generate_preview(&trimmed, crate::mcp::PREVIEW_SIZE_BYTES / 2);
    let has_more = head_more || saved_size as usize > max_output_length();
    let preview = if has_more {
        let tail = read_output_tail(&saved, 8192)
            .map(|text| {
                let trimmed_tail = trim_shell_output(&text);
                crate::mcp::tail_utf16(&trimmed_tail, crate::mcp::PREVIEW_SIZE_BYTES / 2)
            })
            .unwrap_or_default();
        if tail.is_empty() {
            head
        } else {
            format!("{head}\n...[middle omitted; final output below]...\n{tail}")
        }
    } else {
        head
    };
    let mut content = if complete_capture && !persistence_capped {
        crate::mcp::build_large_tool_result_message(&crate::mcp::PersistedToolResult {
            filepath: saved.clone(),
            original_size: saved_size as usize,
            is_json: false,
            preview,
            has_more,
        })
    } else {
        let mut reasons = Vec::new();
        if let Some(failure) = &report.failure {
            let (failure, more) = crate::mcp::generate_preview(failure, 512);
            reasons.push(if more {
                format!("{failure} (diagnostic shortened)")
            } else {
                failure
            });
        }
        if report.capped {
            reasons.push(format!(
                "task output disk cap reached after {} payload bytes",
                report.payload_bytes
            ));
        }
        if report.observed_exact && source_size != report.payload_bytes && !report.capped {
            reasons.push(
                "captured file length differs from successfully written payload bytes".into(),
            );
        }
        if persistence_capped {
            reasons.push(format!("persistence cap retained first {saved_size} of {source_size} captured file bytes; remaining bytes were not persisted"));
        }
        if reasons.is_empty() {
            reasons.push("the pipe capture did not complete".into());
        }
        let observed = if report.observed_exact {
            report.observed_bytes.to_string()
        } else {
            format!("at least {}", report.observed_bytes.max(source_size))
        };
        if !complete_capture && !inline_preview.is_empty() {
            format!(
                "{INCOMPLETE_CAPTURE_NOTICE}\n{}\nObserved {observed} process-output bytes; retained artifact has {saved_size} bytes.\nPartial output saved to: {}\nThe bounded decoded inline capture below is separate from that partial file; it may omit later process output.\n\n{inline_preview}",
                reasons.join("; "),
                saved.display(),
            )
        } else {
            format!(
                "{}\n{INCOMPLETE_CAPTURE_NOTICE}\n{}\nObserved {observed} process-output bytes; retained artifact has {saved_size} bytes.\nPartial output saved to: {}\n\nPreview (retained file prefix):\n{preview}{}{}",
                crate::mcp::PERSISTED_OUTPUT_TAG,
                reasons.join("; "),
                saved.display(),
                if has_more { "\n...\n" } else { "\n" },
                crate::mcp::PERSISTED_OUTPUT_CLOSING_TAG,
            )
        }
    };
    if let Some(exit_line) = error_status_line {
        if let Some(tail) = content.strip_prefix(INCOMPLETE_CAPTURE_NOTICE) {
            content = format!("{INCOMPLETE_CAPTURE_NOTICE}\n{exit_line}{tail}");
        } else {
            content = content.replacen(
                crate::mcp::PERSISTED_OUTPUT_TAG,
                &format!("{}\n{exit_line}", crate::mcp::PERSISTED_OUTPUT_TAG),
                1,
            );
        }
    }
    Ok(PersistedForegroundCapture {
        path: saved,
        size: saved_size,
        content,
    })
}

/// Read at most `limit` bytes from the beginning of a retained output file.
/// The preview only needs [`max_output_length`].
fn read_output_prefix(path: &Path, limit: usize) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit as u64).read_to_end(&mut bytes).ok()?;
    Some(decode_shell_output(&bytes))
}

/// Read at most `limit` bytes from the END of a retained output file, so a
/// persisted-output preview can show where the output actually finished
/// (failures and summaries live at the tail) instead of only its head. A
/// mid-character or mid-UTF-16 cut decodes lossily; the preview's omission
/// marker sits next to it, so a replacement glyph at the seam is cosmetic.
fn read_output_tail(path: &Path, limit: usize) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(limit as u64);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(limit as u64).read_to_end(&mut bytes).ok()?;
    Some(decode_shell_output(&bytes))
}

/// Decode one captured shell stream into model-facing text.
///
/// `String::from_utf8_lossy` was the whole story before this function, and it
/// is the wrong answer twice on this host:
///
/// * **UTF-16.** PowerShell 5.1's `Out-File`/`Set-Content` default is
///   UTF-16LE, and a child that writes UTF-16 to its stdout (including
///   `powershell.exe` under some hosts) hands us code units with a `0x00` in
///   every other byte. Lossy decoding turns those into one U+FFFD per byte, so
///   the model receives `G\0e\0t\0…`-shaped mojibake it cannot read.
///   Alternatively — because NUL *is* valid UTF-8 — the NULs are preserved and
///   the text reaches the model with embedded `\0`s.
/// * **OEM code page.** Windows PowerShell 5.1 writes redirected output in the
///   console's active code page (typically CP437/CP850/CP936/CP1251), not UTF-8,
///   so every non-ASCII character of a native command's output is destroyed.
///   This function cannot remap an arbitrary OEM page without a table, so it
///   degrades to the lossy form there; the UTF-16 path is the part it fixes
///   exactly. See the round-01 report for the remaining OEM gap.
///
/// Detection is BOM first (definitive), then a byte-distribution test that only
/// runs when the stream actually contains a NUL — which is what keeps ordinary
/// UTF-8 (including text with a stray NUL) untouched.
pub(crate) fn decode_shell_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16_units(
            rest.chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
        );
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16_units(
            rest.chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]])),
        );
    }
    if bytes.contains(&0)
        && let Some(little_endian) = utf16_byte_order_hint(bytes)
    {
        return if little_endian {
            decode_utf16_units(
                bytes
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
            )
        } else {
            decode_utf16_units(
                bytes
                    .chunks_exact(2)
                    .map(|pair| u16::from_be_bytes([pair[0], pair[1]])),
            )
        };
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// `Some(true)` for UTF-16LE, `Some(false)` for UTF-16BE, `None` when the NUL
/// distribution does not look like UTF-16 at all.
///
/// Latin text in UTF-16 has a zero high byte for every character, so a quarter
/// of the code units is already a very strong signal; binary noise rarely
/// reaches it, and a stream with no NULs never gets here.
fn utf16_byte_order_hint(bytes: &[u8]) -> Option<bool> {
    if bytes.len() < 4 || bytes.len() % 2 != 0 {
        return None;
    }
    let units = bytes.len() / 2;
    let low_zeros = bytes.iter().step_by(2).filter(|byte| **byte == 0).count();
    let high_zeros = bytes
        .iter()
        .skip(1)
        .step_by(2)
        .filter(|byte| **byte == 0)
        .count();
    let threshold = units.div_ceil(4);
    match (high_zeros >= threshold, low_zeros >= threshold) {
        // A zero every other byte starting at the high byte: little-endian.
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }
}

fn decode_utf16_units(units: impl Iterator<Item = u16>) -> String {
    char::decode_utf16(units)
        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// `extractBaseCommand` (`src/tools/PowerShellTool/commandSemantics.ts:114-128`):
/// strip a leading `&`/`.` call operator, unquote the first token, take its
/// basename and lowercase it without the `.exe` suffix.
fn powershell_base_command(segment: &str) -> String {
    let trimmed = segment.trim();
    let stripped = match trimmed.chars().next() {
        Some(first @ ('&' | '.')) => {
            let rest = &trimmed[first.len_utf8()..];
            // The legacy regex is `^[&.]\s+`: the operator counts only when at
            // least one whitespace character follows it.
            if rest.starts_with(char::is_whitespace) {
                rest.trim_start()
            } else {
                trimmed
            }
        }
        _ => trimmed,
    };
    let first_token = stripped.split_whitespace().next().unwrap_or("");
    let mut unquoted = first_token;
    if let Some(rest) = unquoted.strip_prefix('"') {
        unquoted = rest;
    }
    if let Some(rest) = unquoted.strip_suffix('"') {
        unquoted = rest;
    }
    if let Some(rest) = unquoted.strip_prefix('\'') {
        unquoted = rest;
    }
    if let Some(rest) = unquoted.strip_suffix('\'') {
        unquoted = rest;
    }
    let basename = unquoted
        .rsplit(['\\', '/'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(unquoted);
    let lower = basename.to_ascii_lowercase();
    lower
        .strip_suffix(".exe")
        .map(str::to_owned)
        .unwrap_or(lower)
}

/// `heuristicallyExtractBaseCommand` (`commandSemantics.ts:130-143`): the
/// last non-empty `;`/`|` segment decides the exit code. This split is
/// deliberately quote-blind in legacy, and the note there says it must not be
/// used for security — only for exit-code interpretation.
fn heuristically_extract_powershell_base_command(command: &str) -> String {
    let last = command
        .split([';', '|'])
        .map(str::trim)
        .rfind(|segment| !segment.is_empty())
        .unwrap_or(command);
    powershell_base_command(last)
}

/// `interpretCommandResult` (`PowerShellTool/commandSemantics.ts:146-151`) and
/// its table (`:56-103`). The `message` is legacy's
/// `returnCodeInterpretation` (`PowerShellTool.tsx:649`), which its UI shows;
/// the content mapper itself sends only the streams.
fn interpret_powershell_result(command: &str, exit_code: i64) -> (bool, Option<String>) {
    match heuristically_extract_powershell_base_command(command).as_str() {
        // grep / ripgrep / findstr: 0 = matches, 1 = no match, 2+ = error.
        "grep" | "rg" | "findstr" => (
            exit_code >= 2,
            (exit_code == 1).then(|| "No matches found".to_string()),
        ),
        // robocopy's exit code is a bitfield: 0-7 success, 8+ a copy error.
        "robocopy" => (
            exit_code >= 8,
            match exit_code {
                0 => Some("No files copied (already in sync)".to_string()),
                1..=7 if exit_code & 1 != 0 => Some("Files copied successfully".to_string()),
                1..=7 => Some("Robocopy completed (no errors)".to_string()),
                _ => None,
            },
        ),
        _ => (
            exit_code != 0,
            (exit_code != 0).then(|| format!("Command failed with exit code {exit_code}")),
        ),
    }
}

/// The `PowerShell` tool's model-facing text and error flag.
///
/// On Windows (and for `pwsh` on POSIX) legacy gives the child ONE descriptor —
/// `exec` runs without `onStdout`, so `TaskOutput` is in file mode and both
/// stdout and stderr land in the output file, while `getStderr()` returns `''`
/// (`src/utils/task/TaskOutput.ts:329-334`; `PowerShellTool.tsx:565` says
/// "stderr is merged into stdout here"). `mapToolResultToToolResultBlockParam`
/// (`PowerShellTool.tsx:399-436`) therefore sends `stripEmptyLines` of the
/// merged text, and a failure throws `ShellError(merged, '', code)`
/// (`:583-585`) whose `formatError`/`getErrorParts`
/// (`src/utils/toolErrors.ts:5-42`) text is `Exit code N` followed by it. This
/// runner captures two pipes and concatenates them, the same named divergence
/// as [`bash_tool_result`]: a true cross-stream interleave is unrecoverable.
fn powershell_tool_result(
    command: &str,
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
) -> ShellContent {
    // `ShellCommand`'s null exit code becomes 1 (`ShellCommand.ts:195-203`);
    // this runner has no `interrupted` flag because cancellation is an error.
    let code = exit_code.unwrap_or(1);
    // A single merged descriptor never invents a separator between the streams.
    // The old `format!("{stdout}{stderr}")` fused the last stdout line with the
    // first stderr line whenever stdout had no trailing newline (`Build` +
    // `failed` -> `Buildfailed`), which then reached the model as a token the
    // shell never wrote. `merge_streams` is the rule the Bash arm already uses.
    let merged = merge_streams(stdout, stderr);
    let output = strip_empty_lines(&format!("{}\n", merged.trim_end()));
    let (is_error, message) = interpret_powershell_result(command, i64::from(code));
    if is_error {
        // `formatError` joins non-empty parts with `\n` and trims the result.
        let content = if output.is_empty() {
            format!("Exit code {code}")
        } else {
            format!("Exit code {code}\n{output}")
        };
        ShellContent {
            content,
            is_error: true,
            return_code_interpretation: None,
            no_output_expected: false,
        }
    } else {
        ShellContent {
            content: output,
            is_error: false,
            // PowerShell's `Out` has `returnCodeInterpretation` but no
            // `noOutputExpected` (`PowerShellTool.tsx:246-258`), and its UI
            // renders `(No output)` with no "Done" arm (`UI.tsx:112`).
            return_code_interpretation: message,
            no_output_expected: false,
        }
    }
}

/// `stdout.replace(/^(\s*\n)+/, '').trimEnd()` (`BashTool.tsx:585-586`): drop
/// leading lines that are entirely whitespace, then trailing whitespace. Only
/// used for the persisted preview.
fn trim_shell_output(text: &str) -> String {
    let mut rest = text;
    while let Some(index) = rest.find('\n') {
        if rest[..index].chars().all(char::is_whitespace) {
            rest = &rest[index + 1..];
        } else {
            break;
        }
    }
    rest.trim_end().to_owned()
}

// ---------------------------------------------------------------------------
// Shell completion — utils/bash/shellCompletion.ts
// ---------------------------------------------------------------------------

/// `MAX_SHELL_COMPLETIONS` (`shellCompletion.ts:12`): the number of rows the
/// typeahead receives (bash pipes through `head`, zsh uses `[1,15]`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_SHELL_COMPLETIONS: usize = 15;

/// `SHELL_COMPLETION_TIMEOUT_MS` (`shellCompletion.ts:13`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const SHELL_COMPLETION_TIMEOUT: Duration = Duration::from_millis(1000);

/// `ShellCompletionType` (`shellCompletion.ts:17`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ShellCompletionType {
    Command,
    Variable,
    File,
}

/// `InputContext` (`shellCompletion.ts:19-22`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ShellCompletionContext {
    pub prefix: String,
    pub completion_type: ShellCompletionType,
}

/// `SuggestionItem` after `getShellCompletions` adds the input snapshot
/// (`shellCompletion.ts:243-250`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ShellCompletionSuggestion {
    pub id: String,
    pub display_text: String,
    pub completion_type: ShellCompletionType,
    pub input_snapshot: String,
}

/// `COMMAND_OPERATORS` + `isCommandOperator` (`shellCompletion.ts:14,26-35`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_completion_command_operator(token: &ShellToken) -> bool {
    matches!(token, ShellToken::Op(op) if matches!(op.as_str(), "|" | "||" | "&&" | ";"))
}

/// `getCompletionTypeFromPrefix` (`shellCompletion.ts:40-52`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn completion_type_from_prefix(prefix: &str) -> ShellCompletionType {
    if prefix.starts_with('$') {
        return ShellCompletionType::Variable;
    }
    if prefix.contains('/') || prefix.starts_with('~') || prefix.starts_with('.') {
        return ShellCompletionType::File;
    }
    ShellCompletionType::Command
}

/// `/\$[a-zA-Z_][a-zA-Z0-9_]*$/` (`shellCompletion.ts:110`): the trailing
/// variable reference, checked before shell parsing so a `$` never reaches the
/// tokenizer as an unterminated quote.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn trailing_variable_prefix(text: &str) -> Option<String> {
    let trailing: String = text
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let first = trailing.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let rest = &text[..text.len() - trailing.len()];
    rest.ends_with('$').then(|| format!("${trailing}"))
}

/// `parseInputContext` (`shellCompletion.ts:105-181`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_input_context(input: &str, cursor_offset: usize) -> ShellCompletionContext {
    let before_cursor: String = input.chars().take(cursor_offset).collect();

    if let Some(prefix) = trailing_variable_prefix(&before_cursor) {
        return ShellCompletionContext {
            prefix,
            completion_type: ShellCompletionType::Variable,
        };
    }

    let tokens = match super::bash_semantics::parse_shell_tokens(&before_cursor, &|_| None) {
        Ok(tokens) => tokens,
        Err(_) => {
            let tokens: Vec<&str> = before_cursor.split(char::is_whitespace).collect();
            let prefix = tokens.last().copied().unwrap_or("").to_owned();
            let is_first_token = tokens.len() == 1 && !before_cursor.contains(' ');
            let completion_type = if is_first_token {
                ShellCompletionType::Command
            } else {
                completion_type_from_prefix(&prefix)
            };
            return ShellCompletionContext {
                prefix,
                completion_type,
            };
        }
    };

    let Some((last_token, last_index)) =
        tokens
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, token)| match token {
                ShellToken::Str(word) => Some((word.clone(), index)),
                _ => None,
            })
    else {
        return ShellCompletionContext {
            prefix: String::new(),
            completion_type: ShellCompletionType::Command,
        };
    };

    if before_cursor.ends_with(' ') {
        return ShellCompletionContext {
            prefix: String::new(),
            completion_type: ShellCompletionType::File,
        };
    }

    let base_type = completion_type_from_prefix(&last_token);
    if matches!(
        base_type,
        ShellCompletionType::Variable | ShellCompletionType::File
    ) {
        return ShellCompletionContext {
            prefix: last_token,
            completion_type: base_type,
        };
    }

    let new_command = last_index == 0
        || tokens
            .get(last_index - 1)
            .is_some_and(is_completion_command_operator);
    ShellCompletionContext {
        prefix: last_token,
        completion_type: if new_command {
            ShellCompletionType::Command
        } else {
            ShellCompletionType::File
        },
    }
}

/// `getBashCompletionCommand` (`shellCompletion.ts:186-203`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn bash_completion_command(prefix: &str, completion_type: ShellCompletionType) -> String {
    match completion_type {
        ShellCompletionType::Variable => format!(
            "compgen -v {} 2>/dev/null",
            shell_quote(prefix.get(1..).unwrap_or(""))
        ),
        ShellCompletionType::File => format!(
            "compgen -f {} 2>/dev/null | head -{MAX_SHELL_COMPLETIONS} | while IFS= read -r f; do [ -d \"$f\" ] && echo \"$f/\" || echo \"$f \"; done",
            shell_quote(prefix)
        ),
        ShellCompletionType::Command => {
            format!("compgen -c {} 2>/dev/null", shell_quote(prefix))
        }
    }
}

/// `getZshCompletionCommand` (`shellCompletion.ts:208-225`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn zsh_completion_command(prefix: &str, completion_type: ShellCompletionType) -> String {
    match completion_type {
        ShellCompletionType::Variable => format!(
            "print -rl -- ${{(k)parameters[(I){}*]}} 2>/dev/null",
            shell_quote(prefix.get(1..).unwrap_or(""))
        ),
        ShellCompletionType::File => format!(
            "for f in {}*(N[1,{MAX_SHELL_COMPLETIONS}]); do [[ -d \"$f\" ]] && echo \"$f/\" || echo \"$f \"; done",
            shell_quote(prefix)
        ),
        ShellCompletionType::Command => format!(
            "print -rl -- ${{(k)commands[(I){}*]}} 2>/dev/null",
            shell_quote(prefix)
        ),
    }
}

/// `getCompletionsForShell`'s command selection (`shellCompletion.ts:229-252`):
/// `None` for every shell type outside bash/zsh.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn shell_completion_command(
    shell_type: &str,
    prefix: &str,
    completion_type: ShellCompletionType,
) -> Option<String> {
    match shell_type {
        "bash" => Some(bash_completion_command(prefix, completion_type)),
        "zsh" => Some(zsh_completion_command(prefix, completion_type)),
        _ => None,
    }
}

/// `getShellType` (`localInstaller.ts:156-162`): `$SHELL` naming decides the
/// dialect; anything else is `unknown` and yields no completions.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn shell_type_from_shell_path(shell: Option<&str>) -> &'static str {
    let shell = shell.unwrap_or("");
    if shell.contains("zsh") {
        "zsh"
    } else if shell.contains("bash") {
        "bash"
    } else if shell.contains("fish") {
        "fish"
    } else {
        "unknown"
    }
}

/// Run one completion command through the configured POSIX shell with legacy's
/// one-second budget. Failures are silent (`shellCompletion.ts:253-255`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn run_completion_command(command: &str) -> Option<String> {
    let shell = find_suitable_shell()?;
    let mut process = Command::new(&shell);
    process.args(["-c", command]);
    process.env("GIT_EDITOR", "true");
    scrub_subprocess_environment(&mut process);
    let output = run_bounded(process, &|| false, SHELL_COMPLETION_TIMEOUT).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// [`shell_completions_with`]'s runner seam: production execs the shell, tests
/// hand back fixed output so no compgen call leaves the process.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn shell_completions_with(
    input: &str,
    cursor_offset: usize,
    shell_type: &str,
    runner: &dyn Fn(&str) -> Option<String>,
) -> Vec<ShellCompletionSuggestion> {
    let context = parse_input_context(input, cursor_offset);
    if context.prefix.is_empty() {
        return Vec::new();
    }
    let Some(command) =
        shell_completion_command(shell_type, &context.prefix, context.completion_type)
    else {
        return Vec::new();
    };
    let Some(stdout) = runner(&command) else {
        return Vec::new();
    };
    stdout
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .take(MAX_SHELL_COMPLETIONS)
        .map(|text| ShellCompletionSuggestion {
            id: text.to_owned(),
            display_text: text.to_owned(),
            completion_type: context.completion_type,
            input_snapshot: input.to_owned(),
        })
        .collect()
}

/// `getShellCompletions` (`shellCompletion.ts:260-275`), the TUI typeahead's
/// entry point: dialect from `$SHELL`, execution through the resolved shell,
/// and every failure swallowed into an empty list.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn shell_completions(input: &str, cursor_offset: usize) -> Vec<ShellCompletionSuggestion> {
    let shell_type = shell_type_from_shell_path(env::var("SHELL").ok().as_deref());
    if shell_type != "bash" && shell_type != "zsh" {
        return Vec::new();
    }
    shell_completions_with(input, cursor_offset, shell_type, &run_completion_command)
}

#[cfg(all(test, windows))]
mod process_tree_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn cancellation_terminates_shell_descendants_in_the_windows_job() {
        let directory = tempfile::tempdir().expect("create shell process fixture");
        let pid_path = directory.path().join("processes.txt");
        let error_path = directory.path().join("spawn-error.txt");
        let escaped_path = pid_path.to_string_lossy().replace('\'', "''");
        let escaped_error_path = error_path.to_string_lossy().replace('\'', "''");
        let script = format!(
            "[IO.File]::WriteAllText('{escaped_error_path}', 'STARTED'); try {{ $child = Start-Process -FilePath $env:ComSpec -ArgumentList '/c','ping -n 30 127.0.0.1 >nul' -PassThru -ErrorAction Stop }} catch {{ [IO.File]::WriteAllText('{escaped_error_path}', ('SPAWN ERROR: ' + $_.Exception.ToString())); exit 77 }}; [IO.File]::WriteAllText('{escaped_path}', [string]$PID + ',' + [string]$child.Id); Start-Sleep -Seconds 30"
        );
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);

        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker = thread::spawn(move || {
            run_bounded(
                command,
                &|| worker_cancelled.load(Ordering::Acquire),
                Duration::from_secs(60),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        let process_ids = loop {
            if let Ok(raw) = fs::read_to_string(&pid_path)
                && let Some((launcher, descendant)) = raw.trim().split_once(',')
                && let (Ok(launcher), Ok(descendant)) =
                    (launcher.parse::<u32>(), descendant.parse::<u32>())
            {
                break Some((launcher, descendant));
            }
            if Instant::now() >= deadline {
                cancelled.store(true, Ordering::Release);
                let worker_result = worker.join().expect("join shell runner");
                panic!(
                    "shell did not publish its descendant PID; runner result: status={:?}, stdout={:?}, stderr={:?}, error={}; startup/spawn marker: {}",
                    worker_result.as_ref().ok().map(|output| output.status),
                    worker_result
                        .as_ref()
                        .map(|output| String::from_utf8_lossy(&output.stdout))
                        .unwrap_or_default(),
                    worker_result
                        .as_ref()
                        .map(|output| String::from_utf8_lossy(&output.stderr))
                        .unwrap_or_default(),
                    worker_result
                        .as_ref()
                        .err()
                        .map(|error| format!("{error:#}"))
                        .unwrap_or_else(|| "<runner returned output>".to_owned()),
                    fs::read_to_string(&error_path)
                        .unwrap_or_else(|_| "<no spawn error file>".to_owned())
                );
            }
            thread::sleep(Duration::from_millis(5));
        };
        let (launcher_pid, descendant_pid) = process_ids.expect("PID pair was parsed");
        let descendant_alive = crate::lifecycle::windows_process::identity(descendant_pid)
            .expect("query descendant identity")
            .is_some();
        if !descendant_alive {
            cancelled.store(true, Ordering::Release);
            let _ = worker.join();
            panic!("descendant should be running before shell cancellation");
        }

        cancelled.store(true, Ordering::Release);
        let result = worker.join().expect("join shell runner");
        assert!(
            result.is_err(),
            "cancelled foreground shell should return an error"
        );
        let reap_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let launcher = crate::lifecycle::windows_process::presence(launcher_pid)
                .expect("query shell process presence");
            let descendant = crate::lifecycle::windows_process::presence(descendant_pid)
                .expect("query descendant process presence");
            if !launcher && !descendant {
                break;
            }
            assert!(
                Instant::now() < reap_deadline,
                "cancelled shell left a process alive: launcher={launcher}, descendant={descendant}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn pipe_timeout_preserves_output_when_descendant_keeps_pipes_open() {
        // Start a background child with both output handles inherited. A cold
        // PowerShell startup alone can consume the process deadline.
        let mut command = Command::new("cmd.exe");
        command.args([
            "/d",
            "/q",
            "/c",
            "start /b ping.exe -n 30 127.0.0.1 & echo partial stdout & echo partial stderr 1>&2",
        ]);

        let started = Instant::now();
        let error = match run_bounded(command, &|| false, Duration::from_secs(10)) {
            Ok(_) => panic!("inherited pipes should outlive the shell and time out"),
            Err(error) => error,
        };
        let elapsed = started.elapsed();
        let message = format!("{error:#}");

        assert!(
            elapsed < Duration::from_secs(14),
            "pipe timeout was not bounded: {elapsed:?}"
        );
        assert!(
            message.contains("timed out waiting for output pipes"),
            "{message}"
        );
        assert!(message.contains("partial stdout"), "{message}");
        assert!(message.contains("partial stderr"), "{message}");
    }

    #[test]
    fn pipe_timeout_marks_large_partial_output_as_truncated() {
        // Keep the command line short while writing more than STREAM_LIMIT per stream.
        let script = format!(
            "start /b ping.exe -n 30 127.0.0.1 & for /l %i in (1,1,{}) do @(echo {} & echo {} 1>&2)",
            (STREAM_LIMIT + 4096).div_ceil(1024),
            "x".repeat(1024),
            "y".repeat(1024),
        );
        let mut command = Command::new("cmd.exe");
        command.args(["/d", "/q", "/c", &script]);

        let error = match run_bounded(command, &|| false, Duration::from_secs(10)) {
            Ok(_) => panic!("inherited pipes should outlive the shell and time out"),
            Err(error) => error,
        };
        let message = format!("{error:#}");
        assert!(
            message.contains("timed out waiting for output pipes"),
            "{message}"
        );
        assert!(message.contains("stdout output truncated at"), "{message}");
        assert!(message.contains("stderr output truncated at"), "{message}");
    }

    #[test]
    fn process_timeout_marks_large_partial_output_as_truncated() {
        // Re-enter this test so a cold PowerShell startup cannot consume the deadline.
        const WORKER: &str = "CODENESS_PROCESS_TIMEOUT_OUTPUT_WORKER";
        if env::var_os(WORKER).is_some() {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&vec![b'x'; STREAM_LIMIT + 4096]).unwrap();
            stdout.flush().unwrap();
            let mut stderr = std::io::stderr().lock();
            stderr.write_all(&vec![b'y'; STREAM_LIMIT + 4096]).unwrap();
            stderr.flush().unwrap();
            thread::sleep(Duration::from_secs(30));
            return;
        }

        let prefix = module_path!().split_once("::").unwrap().1;
        let mut command = Command::new(env::current_exe().unwrap());
        command.env(WORKER, "1").args([
            "--exact",
            &format!("{prefix}::process_timeout_marks_large_partial_output_as_truncated"),
            "--test-threads=1",
            "--nocapture",
        ]);

        let error = match run_bounded(command, &|| false, Duration::from_secs(10)) {
            Ok(_) => panic!("sleeping process should time out"),
            Err(error) => error,
        };
        let message = format!("{error:#}");
        assert!(message.contains("tool process timed out"), "{message}");
        assert!(!message.contains("waiting for output pipes"), "{message}");
        assert!(message.contains("stdout output truncated at"), "{message}");
        assert!(message.contains("stderr output truncated at"), "{message}");
    }

    #[test]
    fn cancellation_marks_large_partial_output_as_truncated() {
        let directory = tempfile::tempdir().expect("create shell cancellation fixture");
        let ready_path = directory.path().join("ready.txt");
        let escaped_ready_path = ready_path.to_string_lossy().replace('\'', "''");
        let script = format!(
            "[Console]::Out.WriteLine(('x' * {})); [Console]::Out.Flush(); [Console]::Error.WriteLine(('y' * {})); [Console]::Error.Flush(); [IO.File]::WriteAllText('{escaped_ready_path}', 'ready'); Start-Sleep -Seconds 30",
            STREAM_LIMIT + 4096,
            STREAM_LIMIT + 4096,
        );
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);

        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker = thread::spawn(move || {
            run_bounded(
                command,
                &|| worker_cancelled.load(Ordering::Acquire),
                Duration::from_secs(30),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready_path.exists() {
            assert!(
                Instant::now() < deadline,
                "shell did not finish writing output"
            );
            thread::sleep(Duration::from_millis(5));
        }
        cancelled.store(true, Ordering::Release);
        let error = worker
            .join()
            .expect("join shell runner")
            .err()
            .expect("cancelled process should return an error");
        let message = format!("{error:#}");
        assert!(message.contains("tool execution cancelled"), "{message}");
        assert!(message.contains("stdout output truncated at"), "{message}");
        assert!(message.contains("stderr output truncated at"), "{message}");
    }
}

#[cfg(test)]
mod env_scrub_tests {
    use super::*;
    use std::ffi::OsString;

    struct ScopedEnvVar {
        key: &'static str,
        previous: Option<OsString>,
    }

    impl ScopedEnvVar {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = env::var_os(key);
            unsafe { env::set_var(key, value) };
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = env::var_os(key);
            unsafe { env::remove_var(key) };
            Self { key, previous }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            if let Some(value) = &self.previous {
                unsafe { env::set_var(self.key, value) };
            } else {
                unsafe { env::remove_var(self.key) };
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
            let path = env::temp_dir().join(format!(
                "codeness-shell-tools-{label}-{}-{stamp}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp test workspace");
            Self { path }
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn scrub_policy_matrix_preserves_opt_in_and_enables_default_on() {
        // Interactive shell contract (`EnvOptIn`): off unless explicitly truthy.
        assert!(!should_scrub_subprocess_env_for(
            SubprocessEnvScrubPolicy::EnvOptIn,
            None
        ));
        assert!(!should_scrub_subprocess_env_for(
            SubprocessEnvScrubPolicy::EnvOptIn,
            Some("")
        ));
        assert!(!should_scrub_subprocess_env_for(
            SubprocessEnvScrubPolicy::EnvOptIn,
            Some("unknown")
        ));
        assert!(!should_scrub_subprocess_env_for(
            SubprocessEnvScrubPolicy::EnvOptIn,
            Some("0")
        ));
        assert!(!should_scrub_subprocess_env_for(
            SubprocessEnvScrubPolicy::EnvOptIn,
            Some("false")
        ));
        for truthy in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(
                should_scrub_subprocess_env_for(SubprocessEnvScrubPolicy::EnvOptIn, Some(truthy)),
                "expected truthy override {truthy:?} to enable scrubbing under EnvOptIn"
            );
        }

        // Prompt/plugin shell contract (`DefaultOn`): on by default unless explicitly falsy.
        assert!(should_scrub_subprocess_env_for(
            SubprocessEnvScrubPolicy::DefaultOn,
            None
        ));
        assert!(should_scrub_subprocess_env_for(
            SubprocessEnvScrubPolicy::DefaultOn,
            Some("")
        ));
        assert!(should_scrub_subprocess_env_for(
            SubprocessEnvScrubPolicy::DefaultOn,
            Some("unknown")
        ));
        for truthy in ["1", "true", "yes", "on"] {
            assert!(
                should_scrub_subprocess_env_for(SubprocessEnvScrubPolicy::DefaultOn, Some(truthy)),
                "expected truthy override {truthy:?} to keep scrubbing enabled under DefaultOn"
            );
        }
        for falsy in ["0", "false", "FALSE", " no ", "Off"] {
            assert!(
                !should_scrub_subprocess_env_for(SubprocessEnvScrubPolicy::DefaultOn, Some(falsy)),
                "expected falsy override {falsy:?} to disable scrubbing under DefaultOn"
            );
        }
    }

    #[test]
    fn secret_env_classifier_catches_credentials_and_preserves_safe_vars() {
        for secret in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_ACCESS_KEY_ID",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "CODENESS_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "INPUT_ANTHROPIC_API_KEY",
            "INPUT_GH_TOKEN",
            "gh_token",
            "SYNTHETIC_CUSTOM_TOKEN",
            "CUSTOM_PROVIDER_API_KEY",
            "SERVICE_PASSWORD",
            "APP_CLIENT_SECRET",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "ALL_INPUTS",
        ] {
            assert!(
                is_subprocess_secret_env_name(secret),
                "expected {secret} to be classified as secret"
            );
        }

        for safe in [
            "PATH",
            "HOME",
            "USERPROFILE",
            "CODENESS_SHELL_TOOLS_SAFE_MARKER",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
            "SSH_AUTH_SOCK",
            "HTTP_PROXY",
            "NO_PROXY",
            "CLAUDE_PLUGIN_ROOT",
        ] {
            assert!(
                !is_subprocess_secret_env_name(safe),
                "expected {safe} to remain preserved"
            );
        }
    }

    #[test]
    fn scoped_policy_restores_on_nested_exit_and_panic() {
        assert_eq!(
            current_subprocess_env_scrub_policy(),
            SubprocessEnvScrubPolicy::EnvOptIn
        );
        with_subprocess_env_scrub_policy(SubprocessEnvScrubPolicy::DefaultOn, || {
            assert_eq!(
                current_subprocess_env_scrub_policy(),
                SubprocessEnvScrubPolicy::DefaultOn
            );
            with_subprocess_env_scrub_policy(SubprocessEnvScrubPolicy::EnvOptIn, || {
                assert_eq!(
                    current_subprocess_env_scrub_policy(),
                    SubprocessEnvScrubPolicy::EnvOptIn
                );
            });
            assert_eq!(
                current_subprocess_env_scrub_policy(),
                SubprocessEnvScrubPolicy::DefaultOn
            );
        });
        assert_eq!(
            current_subprocess_env_scrub_policy(),
            SubprocessEnvScrubPolicy::EnvOptIn
        );

        let panicked = std::panic::catch_unwind(|| {
            with_subprocess_env_scrub_policy(SubprocessEnvScrubPolicy::DefaultOn, || {
                panic!("synthetic panic inside scrub policy guard");
            });
        });
        assert!(panicked.is_err());
        assert_eq!(
            current_subprocess_env_scrub_policy(),
            SubprocessEnvScrubPolicy::EnvOptIn
        );
    }

    #[test]
    fn interactive_shell_preserves_env_by_default_and_scrubs_when_opted_in() {
        let _lock = crate::test_support::lock_test_env();
        let _unset_scrub = ScopedEnvVar::remove("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB");
        let _anthropic = ScopedEnvVar::set("ANTHROPIC_API_KEY", "synthetic-anthropic-key");
        let _openai = ScopedEnvVar::set("OPENAI_API_KEY", "synthetic-openai-key");
        let _aws = ScopedEnvVar::set("AWS_SECRET_ACCESS_KEY", "synthetic-aws-secret");
        let _gh = ScopedEnvVar::set("GH_TOKEN", "synthetic-gh-token");
        let _custom = ScopedEnvVar::set("SYNTHETIC_CUSTOM_TOKEN", "synthetic-custom-token");
        let _safe = ScopedEnvVar::set("CODENESS_SHELL_TOOLS_SAFE_MARKER", "synthetic-safe-val");

        let temp = TempTestDir::new("env-scrub");
        let mut workspace = Workspace::new(&temp.path, &[]).expect("open temp workspace");
        let probe = serde_json::json!({
            "command": "Write-Output \"$env:ANTHROPIC_API_KEY|$env:OPENAI_API_KEY|$env:AWS_SECRET_ACCESS_KEY|$env:GH_TOKEN|$env:SYNTHETIC_CUSTOM_TOKEN|$env:CODENESS_SHELL_TOOLS_SAFE_MARKER\""
        });

        // Default interactive `PowerShell` call keeps opt-in contract when env var is unset.
        let interactive_default = execute(&mut workspace, "PowerShell", &probe, &|| false)
            .expect("interactive default shell execution");
        assert_eq!(
            interactive_default.trim(),
            "synthetic-anthropic-key|synthetic-openai-key|synthetic-aws-secret|synthetic-gh-token|synthetic-custom-token|synthetic-safe-val"
        );

        // `DefaultOn` policy scrubs credentials even when `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB` is unset.
        let default_on_output =
            with_subprocess_env_scrub_policy(SubprocessEnvScrubPolicy::DefaultOn, || {
                execute(&mut workspace, "PowerShell", &probe, &|| false)
            })
            .expect("default-on scrubbed shell execution");
        assert_eq!(default_on_output.trim(), "|||||synthetic-safe-val");

        // Explicit opt-in (`CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1`) also scrubs interactive calls.
        let _opt_in = ScopedEnvVar::set("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1");
        let interactive_opt_in = execute(&mut workspace, "PowerShell", &probe, &|| false)
            .expect("interactive opt-in shell execution");
        assert_eq!(interactive_opt_in.trim(), "|||||synthetic-safe-val");
    }

    #[test]
    fn unified_scrubber_strips_cloud_profile_and_metadata_credential_vars() {
        let _lock = crate::test_support::lock_test_env();
        let _unset_scrub = ScopedEnvVar::remove("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB");

        // Cloud profile/file/endpoint credential vars closed by unifying with `crate::security`.
        let _aws_profile = ScopedEnvVar::set("AWS_PROFILE", "synthetic-aws-profile");
        let _aws_config = ScopedEnvVar::set("AWS_CONFIG_FILE", "synthetic-aws-config");
        let _aws_shared =
            ScopedEnvVar::set("AWS_SHARED_CREDENTIALS_FILE", "synthetic-aws-shared-creds");
        let _aws_web_id =
            ScopedEnvVar::set("AWS_WEB_IDENTITY_TOKEN_FILE", "synthetic-aws-web-id-token");
        let _aws_container_uri = ScopedEnvVar::set(
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "http://127.0.0.1/synthetic-container-creds",
        );
        let _cloudsdk_config = ScopedEnvVar::set("CLOUDSDK_CONFIG", "synthetic-gcloud-dir");
        let _azure_config = ScopedEnvVar::set("AZURE_CONFIG_DIR", "synthetic-azure-dir");
        let _identity_endpoint =
            ScopedEnvVar::set("IDENTITY_ENDPOINT", "http://127.0.0.1/synthetic-identity");
        let _msi_endpoint =
            ScopedEnvVar::set("MSI_ENDPOINT", "http://127.0.0.1/synthetic-msi-endpoint");
        let _msi_secret = ScopedEnvVar::set("MSI_SECRET", "synthetic-msi-secret");
        let _safe = ScopedEnvVar::set(
            "CODENESS_SHELL_TOOLS_SAFE_MARKER",
            "synthetic-cloud-safe-val",
        );

        for name in [
            "AWS_PROFILE",
            "AWS_CONFIG_FILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "CLOUDSDK_CONFIG",
            "AZURE_CONFIG_DIR",
            "IDENTITY_ENDPOINT",
            "MSI_ENDPOINT",
            "MSI_SECRET",
        ] {
            assert!(
                is_subprocess_secret_env_name(name),
                "expected unified classifier to scrub {name}"
            );
        }

        let temp = TempTestDir::new("env-scrub-cloud");
        let mut workspace = Workspace::new(&temp.path, &[]).expect("open temp workspace");
        let probe = serde_json::json!({
            "command": "Write-Output \"$env:AWS_PROFILE|$env:AWS_CONFIG_FILE|$env:AWS_SHARED_CREDENTIALS_FILE|$env:AWS_WEB_IDENTITY_TOKEN_FILE|$env:AWS_CONTAINER_CREDENTIALS_FULL_URI|$env:CLOUDSDK_CONFIG|$env:AZURE_CONFIG_DIR|$env:IDENTITY_ENDPOINT|$env:MSI_ENDPOINT|$env:MSI_SECRET|$env:CODENESS_SHELL_TOOLS_SAFE_MARKER\""
        });

        // Under `DefaultOn` (prompt/plugin shell expansion), all 10 cloud vars are scrubbed.
        let default_on_output =
            with_subprocess_env_scrub_policy(SubprocessEnvScrubPolicy::DefaultOn, || {
                execute(&mut workspace, "PowerShell", &probe, &|| false)
            })
            .expect("default-on cloud scrubbed shell execution");
        assert_eq!(
            default_on_output.trim(),
            "||||||||||synthetic-cloud-safe-val"
        );

        // Under opted-in interactive shell (`CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1`), all 10 are scrubbed.
        let _opt_in = ScopedEnvVar::set("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1");
        let opt_in_output = execute(&mut workspace, "PowerShell", &probe, &|| false)
            .expect("opt-in cloud scrubbed shell execution");
        assert_eq!(opt_in_output.trim(), "||||||||||synthetic-cloud-safe-val");
    }
}
