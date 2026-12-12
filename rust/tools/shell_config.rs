//! `src/utils/shellConfig.ts`: shell startup-file discovery and the
//! installer-created `claude` alias bookkeeping.
//!
//! The legacy module has two halves. The path half answers "where would this
//! host's zsh/bash/fish config live", honouring `ZDOTDIR` for zsh. The alias
//! half finds, filters, rewrites and validates the `alias claude=...` line the
//! local installer writes into those files, while preserving aliases the user
//! wrote against another target.
//!
//! Every entry point takes its environment (home, `ZDOTDIR`, installer path)
//! as a parameter, so the tests below run against real temporary files and
//! never mutate process state. [`shell_config_paths_from_environment`] and
//! [`local_claude_path_from_environment`] are the two thin adapters production
//! would use; the current consumer is the doctor/install UI port, so this
//! module is exposed but not yet called (see the lane report).
//!
//! Deliberate differences from the source, both measured by the tests:
//!  * JavaScript compares the alias target to the installer path as strings;
//!    so does this port (`to_string_lossy`), because the installer's spelling
//!    is what the file contains.
//!  * `readFileLines` rethrows non-`isFsInaccessible` errors; this port folds
//!    every read failure to `None`, which is the readable-file contract callers
//!    rely on and the one the tests pin.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// `getShellConfigPaths` (`shellConfig.ts:26-37`): the three startup files,
/// zsh first, because [`find_claude_alias`] iterates them in insertion order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ShellConfigPaths {
    pub zsh: PathBuf,
    pub bash: PathBuf,
    pub fish: PathBuf,
}

/// `getShellConfigPaths` with its two inputs explicit. `zdotdir` is
/// `process.env.ZDOTDIR`: an empty value falls back to `home`, as JS `||`
/// does.
pub(crate) fn shell_config_paths(zdotdir: Option<&Path>, home: &Path) -> ShellConfigPaths {
    let zsh_dir = match zdotdir {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => home,
    };
    ShellConfigPaths {
        zsh: zsh_dir.join(".zshrc"),
        bash: home.join(".bashrc"),
        fish: home.join(".config").join("fish").join("config.fish"),
    }
}

/// The production adapter: `$ZDOTDIR` (when non-empty) and `home_dir()`.
pub(crate) fn shell_config_paths_from_environment() -> Option<ShellConfigPaths> {
    let home = crate::config::home_dir()?;
    let zdotdir = std::env::var_os("ZDOTDIR").map(PathBuf::from);
    Some(shell_config_paths(zdotdir.as_deref(), &home))
}

/// `getLocalClaudePath` (`src/utils/localInstaller.ts:22-24`):
/// `<legacy config home>/local/claude`, where the legacy config home is
/// `$CLAUDE_CONFIG_DIR` else `~/.codeness` (`envUtils.ts:7-14`).
pub(crate) fn local_claude_path(legacy_config_home: &Path) -> PathBuf {
    legacy_config_home.join("local").join("claude")
}

/// Production adapter for [`local_claude_path`], reading the legacy home the
/// settings resolver already computes.
pub(crate) fn local_claude_path_from_environment() -> Option<PathBuf> {
    crate::config::SettingsPaths::resolve()
        .ok()
        .map(|paths| local_claude_path(&paths.legacy_home))
}

/// `CLAUDE_ALIAS_REGEX` = `/^\s*alias\s+claude\s*=/` (`shellConfig.ts:12`),
/// including the two whitespace requirements: at least one after `alias`,
/// none required around `=`.
pub(crate) fn is_claude_alias(line: &str) -> bool {
    after_alias_keyword(line).is_some_and(|rest| rest.trim_start().starts_with('='))
}

/// `alias` (with the `\s+` that must follow it) then the literal `claude`.
/// Returns the remainder after `claude`, or `None` when the line is not an
/// alias of that name.
fn after_alias_keyword(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("alias")?;
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    rest.trim_start().strip_prefix("claude")
}

/// `alias\s+claude\s*=\s*["']([^"']+)["']` (`shellConfig.ts:55`): the
/// single- or double-quoted target. At least one character is required, and
/// either quote closes the capture, exactly as the character class does.
fn quoted_alias_target(line: &str) -> Option<&str> {
    let rest = after_alias_keyword(line)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let body = &rest[quote.len_utf8()..];
    let end = body.find(['"', '\''])?;
    (end > 0).then(|| &body[..end])
}

/// `alias\s+claude\s*=\s*([^#\n]+)` followed by `.trim()` (`shellConfig.ts:58`):
/// the unquoted target, stopping at a comment.
fn bare_alias_target(line: &str) -> Option<&str> {
    let rest = after_alias_keyword(line)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let end = rest.find('#').unwrap_or(rest.len());
    let target = rest[..end].trim();
    (!target.is_empty()).then_some(target)
}

/// `filterClaudeAliases` (`shellConfig.ts:45-75`): drop only the lines whose
/// target is the installer's own binary; keep custom aliases. Returns the kept
/// lines and whether the installer alias was found.
pub(crate) fn filter_claude_aliases(lines: &[String], installer: &Path) -> (Vec<String>, bool) {
    let installer = installer.to_string_lossy();
    let mut filtered = Vec::with_capacity(lines.len());
    let mut had_alias = false;
    for line in lines {
        if is_claude_alias(line) {
            if let Some(target) = quoted_alias_target(line).or_else(|| bare_alias_target(line)) {
                if target.trim() == installer {
                    had_alias = true;
                    continue;
                }
            }
        }
        filtered.push(line.clone());
    }
    (filtered, had_alias)
}

/// `readFileLines` (`shellConfig.ts:81-91`): `content.split('\n')`, so a file
/// ends with an empty element when it ends with a newline, and `None` when the
/// file cannot be read.
pub(crate) fn read_file_lines(path: &Path) -> Option<Vec<String>> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Some(text.split('\n').map(str::to_owned).collect())
}

/// `writeFileLines` (`shellConfig.ts:96-107`): truncate, join with `\n`,
/// `datasync`, close.
pub(crate) fn write_file_lines(path: &Path, lines: &[String]) -> std::io::Result<()> {
    let mut file = fs::File::create(path)?;
    file.write_all(lines.join("\n").as_bytes())?;
    file.sync_all()
}

/// `findClaudeAlias` (`shellConfig.ts:114-135`): first alias in zsh, bash,
/// fish order. The extraction regex is
/// `/alias\s+claude=["']?([^"'\s]+)/` — note the missing `\s*` before `=`,
/// which the source has and this port keeps: `alias claude = x` is an alias
/// line by [`is_claude_alias`] but not a match here.
pub(crate) fn find_claude_alias(paths: &ShellConfigPaths) -> Option<String> {
    for path in [&paths.zsh, &paths.bash, &paths.fish] {
        let Some(lines) = read_file_lines(path) else {
            continue;
        };
        for line in &lines {
            if is_claude_alias(line) {
                if let Some(target) = find_alias_target(line) {
                    return Some(target.to_owned());
                }
            }
        }
    }
    None
}

/// `/alias\s+claude=["']?([^"'\s]+)/` (`shellConfig.ts:126`).
fn find_alias_target(line: &str) -> Option<&str> {
    let rest = after_alias_keyword(line)?.strip_prefix('=')?;
    let rest = rest
        .strip_prefix('"')
        .or_else(|| rest.strip_prefix('\''))
        .unwrap_or(rest);
    let end = rest
        .find(|c: char| c == '"' || c == '\'' || c.is_whitespace())
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// `findValidClaudeAlias` (`shellConfig.ts:142-167`): the alias target, after
/// `~` expansion, must name an existing file. `fs::metadata` follows
/// symlinks, which is what legacy's `stat` does (`isSymbolicLink()` on a stat
/// result is always false).
pub(crate) fn find_valid_claude_alias(paths: &ShellConfigPaths, home: &Path) -> Option<String> {
    let alias_target = find_claude_alias(paths)?;
    let expanded = match alias_target.strip_prefix('~') {
        Some(rest) => format!("{}{}", home.display(), rest),
        None => alias_target.clone(),
    };
    fs::metadata(&expanded)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
        .then_some(alias_target)
}

/// `getDoctorDiagnostic`'s alias facts (`doctorDiagnostic.ts:457-458`, `:473-489`):
/// the first `alias claude=…` target, whether it names an existing file, and —
/// when the installer path is known — whether the alias the installer wrote is
/// still present in a startup file. Those are the facts the Doctor screen turns
/// into its "Local installation not accessible" warning.
pub(crate) fn alias_report_lines(
    paths: &ShellConfigPaths,
    home: &Path,
    installer: Option<&Path>,
) -> Vec<String> {
    let alias = find_claude_alias(paths);
    let valid = find_valid_claude_alias(paths, home);
    let mut lines = Vec::new();
    match (&alias, &valid) {
        (Some(target), Some(_)) => {
            lines.push(format!("claude alias: {target} (target exists)"));
        }
        (Some(target), None) => {
            lines.push(format!(
                "claude alias: {target} (target is not an existing file)"
            ));
            lines.push("Fix: alias claude=\"~/.codeness/local/claude\"".to_owned());
        }
        (None, _) => {
            lines.push("claude alias: none in zsh, bash or fish startup files".to_owned());
        }
    }
    if let Some(installer) = installer {
        let files = installer_alias_files(paths, installer);
        if files.is_empty() {
            lines.push("installer alias: none".to_owned());
        } else {
            let names: Vec<String> = files
                .iter()
                .map(|path| path.display().to_string())
                .collect();
            lines.push(format!(
                "installer alias: present in {} (run: unalias claude)",
                names.join(", ")
            ));
        }
    }
    lines
}

/// The startup files `cleanupShellAliases` (`nativeInstaller/installer.ts:1489-1519`)
/// would rewrite: those whose lines still contain the installer's own alias.
pub(crate) fn installer_alias_files(paths: &ShellConfigPaths, installer: &Path) -> Vec<PathBuf> {
    [&paths.zsh, &paths.bash, &paths.fish]
        .iter()
        .filter_map(|path| {
            let lines = read_file_lines(path)?;
            let (_, had_alias) = filter_claude_aliases(&lines, installer);
            had_alias.then(|| (*path).clone())
        })
        .collect()
}



























































































































































































































































 
