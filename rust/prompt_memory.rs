//! Default external auto-memory from `src/memdir/{paths,memdir,memoryTypes}.ts`,
//! plus the private+team combined prompt from `src/memdir/teamMemPrompts.ts`.
//! Native defaults are writable; a distinct legacy home remains a read-only
//! compatibility source. NFC conversion, Bun's long-path hash, and lone UTF-16 surrogates are
//! not silently approximated as full source parity.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::LazyLock,
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    agents,
    config::{self, PolicySources, SettingSource, SettingsPaths},
    sandbox::{host_is_absolute, host_join, host_normalize, host_resolve},
    session::sanitize_path,
};

pub const ENTRYPOINT_NAME: &str = "MEMORY.md";
pub const MAX_ENTRYPOINT_LINES: usize = 200;
/// Maximum JavaScript UTF-16 code units retained from a memory index.
pub const MAX_ENTRYPOINT_UTF16_UNITS: usize = 25_000;
/// Byte ceiling applied before parsing frontmatter, comments, or truncating the
/// index. The much smaller semantic limits above still decide what is retained.
pub const MAX_ENTRYPOINT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryIndex {
    pub path: PathBuf,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptMemory {
    pub prompt: String,
    pub index: Option<MemoryIndex>,
    /// Caller may print this on stderr; never insert it into protocol stdout.
    pub migration_warning: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct MemoryEnvironment {
    pub disable_auto_memory: Option<String>,
    pub simple: Option<String>,
    pub remote: Option<String>,
    pub remote_memory_dir: Option<String>,
    pub path_override: Option<String>,
    pub extra_guidelines: Option<String>,
}

impl MemoryEnvironment {
    fn capture() -> Self {
        let read = |name| std::env::var(name).ok();
        Self {
            disable_auto_memory: read("CLAUDE_CODE_DISABLE_AUTO_MEMORY"),
            simple: read("CLAUDE_CODE_SIMPLE"),
            remote: read("CLAUDE_CODE_REMOTE"),
            remote_memory_dir: read("CLAUDE_CODE_REMOTE_MEMORY_DIR"),
            path_override: read("CLAUDE_COWORK_MEMORY_PATH_OVERRIDE"),
            extra_guidelines: read("CLAUDE_COWORK_MEMORY_EXTRA_GUIDELINES"),
        }
    }
}

pub fn is_auto_memory_enabled(environment: &MemoryEnvironment, merged: &Value) -> bool {
    if env_truthy(environment.disable_auto_memory.as_deref()) {
        return false;
    }
    if environment
        .disable_auto_memory
        .as_deref()
        .is_some_and(|value| {
            matches!(
                js_trim(value).to_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
    {
        return true;
    }
    if env_truthy(environment.simple.as_deref())
        || (env_truthy(environment.remote.as_deref())
            && environment
                .remote_memory_dir
                .as_deref()
                .is_none_or(str::is_empty))
    {
        return false;
    }
    merged["autoMemoryEnabled"].as_bool().unwrap_or(true)
}

/// The two auto-memory directories one session resolves, and why they differ.
///
/// Split out of [`load_with`] so [`team_mem_directory`] can reach the same
/// resolution the memory prompt uses — a second copy of that math is the
/// duplicate-with-drift failure this repo has already caught twice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryDirectories {
    /// The directory `getAutoMemPath()` names: an env/settings override, or
    /// `<memoryBase>/projects/<sanitized-git-root>/memory`.
    pub source: PathBuf,
    /// Where this build actually writes memory. Equal to [`Self::source`]
    /// unless the source lands in a distinct, read-only legacy home, in which case
    /// writes are redirected to the native `~/.codeness` tree.
    pub write: PathBuf,
    /// True when [`Self::source`] sits inside a distinct read-only legacy home, so the
    /// caller should warn that reads and writes use different trees.
    pub legacy_override: bool,
}

/// The directory math of `getAutoMemPath()`, without the auto-memory enabled-gate.
/// Source overrides honor the process's enabled-source selection.
///
/// Deliberately does NOT consult [`is_auto_memory_enabled`]: legacy's
/// `getTeamMemPath()` (`src/memdir/teamMemPaths.ts:84-86`) resolves the path
/// unconditionally, and the secret guard's own condition is `isTeamMemPath`
/// alone (`src/services/teamMemorySync/teamMemSecretGuard.ts:27`) — never
/// `isTeamMemoryEnabled`. Folding the enabled-gate in here would make the guard
/// skip a directory the writer is still writing to, which is the leak direction.
pub fn resolve_memory_directories(
    paths: &SettingsPaths,
    environment: &MemoryEnvironment,
    home: Option<&Path>,
    policy: &PolicySources,
) -> MemoryDirectories {
    resolve_memory_directories_with_sources(
        paths,
        environment,
        home,
        policy,
        &config::enabled_setting_sources(),
    )
}

fn resolve_memory_directories_with_sources(
    paths: &SettingsPaths,
    environment: &MemoryEnvironment,
    home: Option<&Path>,
    policy: &PolicySources,
    enabled: &[SettingSource],
) -> MemoryDirectories {
    let root = canonical_git_root(&paths.cwd);
    let slug = sanitize_path(&root.to_string_lossy());
    let native = paths
        .codeness_home
        .join("projects")
        .join(&slug)
        .join("memory");
    let setting = [
        SettingSource::Policy,
        SettingSource::Flag,
        SettingSource::Local,
        SettingSource::User,
    ]
    .into_iter()
    .filter(|source| enabled.contains(source))
    .find_map(|source| {
        config::settings_for_source(paths, source, policy)
            .and_then(|settings| settings.get("autoMemoryDirectory").cloned())
            .filter(|value| !value.is_null())
    });
    // Validate after selecting the first defined setting, not each candidate:
    // an invalid policy value does not expose a lower-priority directory.
    let explicit = validate_memory_path(
        environment.path_override.as_deref(),
        false,
        home,
        cfg!(windows),
    )
    .or_else(|| {
        validate_memory_path(
            setting.as_ref().and_then(Value::as_str),
            true,
            home,
            cfg!(windows),
        )
    });
    let source = explicit.as_ref().map(PathBuf::from).unwrap_or_else(|| {
        let base = environment
            .remote_memory_dir
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| paths.legacy_home.clone());
        base.join("projects").join(&slug).join("memory")
    });
    let read_only_legacy_home = read_only_legacy_home(paths);
    let legacy_override = explicit.is_some()
        && read_only_legacy_home.is_some_and(|legacy_home| directory_within(&source, legacy_home));
    let write = if explicit.is_some() && !legacy_override {
        source.clone()
    } else {
        native
    };
    MemoryDirectories {
        source,
        write,
        legacy_override,
    }
}

/// `getTeamMemPath()` (`src/memdir/teamMemPaths.ts:84-86`):
/// `join(getAutoMemPath(), 'team')`.
///
/// Two faithful differences, both of which point the same way. Legacy appends
/// `sep` to the result, which its `startsWith` containment relies on to reject
/// a `…/team-evil` sibling; [`crate::tools::team::is_team_mem_path`] is
/// per-component and strict instead, so the separator is not needed and a
/// trailing one would only add a normalization question. Legacy joins onto the
/// *source* directory; this joins onto [`MemoryDirectories::write`], the tree
/// this build actually writes, because a guard aimed at a directory the writer
/// never touches protects nothing.
pub fn team_mem_directory(directories: &MemoryDirectories) -> PathBuf {
    directories.write.join("team")
}

/// The team-memory root the secret guard compares against, from the same
/// precedence [`resolve_memory_directories`] uses, or `None` when the guard
/// stays inert.
///
/// `CODENESS_TEAM_MEMORY_DIR` (`tools/team.rs`'s `TEAM_MEMORY_DIR_ENV`) is the
/// opt-in, standing in for the bundle-time `feature('TEAMMEM')` that compiles
/// false in this restore. Three branches, all tested:
///
/// * unset or blank ⇒ `None`. Byte-identical to today for every user.
/// * a valid absolute directory ⇒ that directory, honouring the operator's
///   literal path.
/// * a bare truthy marker (`1|true|yes|on`, the spelling
///   `CODENESS_CRON_ENABLED` uses) ⇒ the ported `getTeamMemPath()`, i.e. the
///   project-scoped `<home>/projects/<slug>/memory/team`. That is safe as a
///   default exactly because it always ends in `projects/<slug>/memory/team` —
///   it can never widen to `$HOME` or a drive root, which is the over-broad
///   match this function must not invent.
///
/// A *non-empty but invalid* path (relative, `/`, `C:\`, UNC) is NOT a marker:
/// it reads as a directory the operator meant, and [`validate_memory_path`]
/// rejects it, so the result is `None` — inert rather than relocated. This
/// mirrors the rule the settings chain already follows
/// (`selected_invalid_policy_does_not_fall_back_to_user_setting`): an unusable
/// explicit value never silently falls back to something broader.
pub fn team_mem_root_for_opt_in(
    raw: Option<&str>,
    home: Option<&Path>,
) -> Option<OptedInTeamMemRoot> {
    let value = raw.map(str::trim).filter(|value| !value.is_empty())?;
    if is_env_marker(value) {
        return Some(OptedInTeamMemRoot::Resolve);
    }
    validate_memory_path(Some(value), true, home, cfg!(windows))
        .map(|path| OptedInTeamMemRoot::Directory(PathBuf::from(path)))
}

/// Whether the opt-in value is a switch rather than a path: the
/// `isEnvTruthy` allowlist (`src/utils/envUtils.ts`), case- and space-insensitive.
fn is_env_marker(value: &str) -> bool {
    matches!(
        js_trim(value).to_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OptedInTeamMemRoot {
    /// An explicit directory, already validated absolute/non-root/non-UNC.
    Directory(PathBuf),
    /// A bare truthy marker: resolve the directory the way `getTeamMemPath()`
    /// does, from the session's own settings and project root.
    Resolve,
}

/// The ported `getTeamMemPath()` for one session's settings — the marker branch
/// of the opt-in, with nothing read from the process beyond `paths`.
///
/// Every input is a parameter (not an ambient read) so a test can pin the whole
/// resolution to a tempdir: on Windows `local_policy_sources` queries the
/// registry, and `MemoryEnvironment::capture` reads the Cowork variables, so a
/// signature that hid them would make any assertion here machine-dependent.
pub fn team_mem_root_from(
    paths: &SettingsPaths,
    environment: &MemoryEnvironment,
    home: Option<&Path>,
    policy: &PolicySources,
    raw: Option<&str>,
) -> Option<PathBuf> {
    match team_mem_root_for_opt_in(raw, home)? {
        OptedInTeamMemRoot::Directory(directory) => Some(directory),
        OptedInTeamMemRoot::Resolve => Some(team_mem_directory(&resolve_memory_directories(
            paths,
            environment,
            home,
            policy,
        ))),
    }
}

/// The accessor the file tools call: the opt-in value against the session's own
/// settings tree, re-keyed onto the project root the write is happening in.
///
/// `project_root` is legacy's `getProjectRoot()`, the memoize key of
/// `getAutoMemPath()` (`src/memdir/paths.ts:234`). Passing it explicitly rather
/// than reading `env::current_dir()` keeps the resolution tied to the directory
/// the tool is working in, which survives `EnterWorktree`/`ExitWorktree` and a
/// subagent's cwd change.
///
/// Cost follows correctness: an unset opt-in and the literal-directory branch
/// both return without touching settings, disk or the registry, so the default
/// (inert) path adds no filesystem probing to a write. Only the marker branch
/// resolves, and only to read.
pub fn team_mem_root_for_session(project_root: &Path, raw: Option<&str>) -> Option<PathBuf> {
    let home = crate::config::home_dir();
    let opted_in = team_mem_root_for_opt_in(raw, home.as_deref())?;
    if let OptedInTeamMemRoot::Directory(directory) = opted_in {
        // The literal branch is the whole answer: no settings I/O, no registry.
        return Some(directory);
    }
    // An unresolvable settings tree (no home directory) cannot name a team
    // directory, so the guard stays inert rather than guessing one.
    let mut paths = SettingsPaths::resolve().ok()?;
    paths.cwd = project_root.to_path_buf();
    team_mem_root_from(
        &paths,
        &MemoryEnvironment::capture(),
        home.as_deref(),
        &config::local_policy_sources(&paths),
        raw,
    )
}

pub fn load(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    merged: &Value,
) -> Result<Option<PromptMemory>> {
    let environment = MemoryEnvironment::capture();
    if !is_auto_memory_enabled(&environment, merged) {
        return Ok(None);
    }
    // Preserve direct per-source reads, but only for enabled sources. Strict
    // workspace filtering therefore precedes both directory creation and reads.
    let policy = config::local_policy_sources(paths);
    load_with(
        paths,
        enabled,
        merged,
        &environment,
        crate::config::home_dir().as_deref(),
        &policy,
    )
}

fn load_with(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    merged: &Value,
    environment: &MemoryEnvironment,
    home: Option<&Path>,
    policy: &PolicySources,
) -> Result<Option<PromptMemory>> {
    if !is_auto_memory_enabled(environment, merged) {
        return Ok(None);
    }
    let directories =
        resolve_memory_directories_with_sources(paths, environment, home, policy, enabled);
    let source_directory = directories.source;
    let write_directory = directories.write;
    let legacy_override = directories.legacy_override;
    // Legacy's ensureMemoryDirExists (`memdir.ts:129-148`) is best-effort:
    // a mkdir failure is logged and prompt building continues — the model's
    // Write surfaces the real error. Rust propagates instead, returning
    // None (auto memory silently off, no prompt, no index) on e.g. a
    // read-only filesystem. Swallowing the error to continue with the
    // prompt/index read attempt keeps legacy's never-block-prompt contract:
    // ensure_memory_directory already refuses unsafe paths (bails before
    // mkdir), so only genuine fs failures reach the catch.
    if let Err(error) = ensure_memory_directory(&write_directory, read_only_legacy_home(paths)) {
        if error.to_string().contains("unsafe auto-memory directory")
            || error
                .to_string()
                .contains("resolves inside the read-only legacy home")
        {
            return Err(error);
        }
        // Best-effort: continue; the index read below will surface a
        // still-missing directory as no index rather than blocking.
    }
    let mut index = None;
    for directory in [&source_directory, &write_directory] {
        let path = absolute_path(&directory.join(ENTRYPOINT_NAME));
        // Do not probe a Windows network share from config-home compatibility.
        let text = path.to_string_lossy();
        if text.starts_with("\\\\") || text.starts_with("//") {
            continue;
        }
        if let Ok(raw) = read_entrypoint_file_bounded(&path, MAX_ENTRYPOINT_BYTES) {
            let raw = String::from_utf8_lossy(&raw);
            let (_, body) = agents::parse_memory_frontmatter(&raw);
            let (body, _) = agents::strip_html_comments(&body);
            index = Some(MemoryIndex {
                path,
                content: truncate_entrypoint_content(&body)?.content,
            });
            break;
        }
    }
    let extra = environment
        .extra_guidelines
        .as_deref()
        .filter(|text| !js_trim(text).is_empty())
        .map(|text| vec![text.to_owned()])
        .unwrap_or_default();
    let display_directory = trailing_separator(&write_directory);
    let prompt = if index
        .as_ref()
        .is_some_and(|entry| !entry.content.is_empty())
    {
        build_memory_lines("auto memory", &display_directory, &extra, false).join("\n")
    } else {
        let mut prompt = format!(
            "# auto memory\nA persistent project memory directory is available at `{display_directory}`. \
             Read relevant notes for earlier work or on request. Honor requests to ignore memory or forget a note. Verify recalled details that may have changed.\n\n\
             Save durable user preferences, feedback, project decisions and references, including when the user asks you to remember them. Keep temporary task state in the conversation. \
             Omit secrets, Git history, code details and instructions already available in project files. \
             Update an existing note when possible. Each note is a Markdown file with YAML frontmatter containing `name`, `description` and `type` \
             (`user`, `feedback`, `project` or `reference`). For feedback and project notes, include the reason and when it applies. \
             Add a short link to each note in `MEMORY.md`, keeping the index within {MAX_ENTRYPOINT_LINES} lines and {MAX_ENTRYPOINT_UTF16_UNITS} UTF-16 code units."
        );
        for guideline in &extra {
            prompt.push('\n');
            prompt.push_str(guideline);
        }
        prompt
    };
    Ok(Some(PromptMemory {
        prompt,
        index,
        migration_warning: legacy_override.then(|| {
            format!(
                "Auto-memory override {} is in the read-only legacy home; existing memory is read there, and new memory is written to {}.",
                source_directory.display(),
                write_directory.display()
            )
        }),
    }))
}

pub(crate) fn read_entrypoint_file_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "auto-memory entrypoint is not a regular file",
        ));
    }
    read_entrypoint_reader_bounded(&mut file, metadata.len(), max_bytes)
}

fn read_entrypoint_reader_bounded(
    mut reader: impl Read,
    metadata_len: u64,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    if metadata_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "auto-memory entrypoint exceeds its byte limit",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata_len).unwrap_or(0));
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "auto-memory entrypoint grew beyond its byte limit",
        ));
    }
    Ok(bytes)
}

#[derive(Deserialize)]
struct MemorySections {
    default_lines: Vec<String>,
    skip_index_how_to_save: Vec<String>,
}

const EXTRA_GUIDELINES_MARKER: &str = "__CODENESS_MEMORY_EXTRA_GUIDELINES__";

pub fn build_memory_lines(
    display_name: &str,
    memory_directory: &str,
    extra_guidelines: &[String],
    skip_index: bool,
) -> Vec<String> {
    static SECTIONS: LazyLock<MemorySections> = LazyLock::new(|| {
        serde_json::from_str(include_str!("prompts/memory_sections.json"))
            .expect("source-extracted memory sections are valid")
    });
    let mut lines = SECTIONS.default_lines.clone();
    if skip_index {
        let start = lines
            .iter()
            .position(|line| line == "## How to save memories")
            .unwrap();
        let end = lines
            .iter()
            .position(|line| line == "## When to access memories")
            .unwrap();
        lines.splice(start..end, SECTIONS.skip_index_how_to_save.clone());
    }
    lines
        .into_iter()
        .flat_map(|line| {
            if line == EXTRA_GUIDELINES_MARKER {
                extra_guidelines.to_vec()
            } else {
                vec![
                    line.replace("__CODENESS_MEMORY_DISPLAY_NAME__", display_name)
                        .replace("__CODENESS_MEMORY_DIRECTORY__", memory_directory),
                ]
            }
        })
        .collect()
}

#[derive(Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct CombinedMemorySections {
    default_lines: Vec<String>,
    skip_index_how_to_save: Vec<String>,
}

/// Directory placeholders in `prompts/team_memory_sections.json`.
///
/// NUL-delimited deliberately: a Windows path cannot contain U+0000, so the
/// substituted value can never look like a placeholder and be rewritten a
/// second time. The marker-directory golden fixture pins that.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const AUTO_DIRECTORY_PLACEHOLDER: &str = "\u{0}__CODENESS_MEMORY_AUTO_DIRECTORY__\u{0}";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const TEAM_DIRECTORY_PLACEHOLDER: &str = "\u{0}__CODENESS_MEMORY_TEAM_DIRECTORY__\u{0}";

/// Source `buildCombinedMemoryPrompt` (`src/memdir/teamMemPrompts.ts:22-100`):
/// the closed four-type taxonomy with per-type `<scope>` guidance, emitted for
/// the private + team pair of memory directories.
///
/// The template is the legacy function's own line list, extracted byte for
/// byte by `.tmp-vim-probe/team-mem-probe.mjs` (which imports the TS source and
/// prints the prompt under a pinned `CLAUDE_COWORK_MEMORY_PATH_OVERRIDE`).
/// `prompts/team_memory_prompt_*.txt` are that probe's exact bytes.
///
/// `auto_dir` / `team_dir` are substituted verbatim. Callers pass the legacy
/// display form — `getAutoMemPath()` and `getTeamMemPath()` each end with a
/// separator — because the prompt's backticked paths carry it.
///
/// Legacy appends `buildSearchingPastContextSection(autoDir)`
/// (`src/memdir/memdir.ts:375-407`), but that section is gated on the
/// GrowthBook flag `tengu_coral_fern`, and no GrowthBook client exists in this
/// tree (the offline default documented throughout `api.rs`). The probe run
/// renders the gate-off branch — the same branch the existing
/// [`build_memory_lines`] port composes — so this function has no searching
/// tail and ends with the blank line before it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_combined_memory_prompt(
    auto_dir: &str,
    team_dir: &str,
    extra_guidelines: &[String],
    skip_index: bool,
) -> String {
    static SECTIONS: LazyLock<CombinedMemorySections> = LazyLock::new(|| {
        serde_json::from_str(include_str!("prompts/team_memory_sections.json"))
            .expect("source-extracted combined memory sections are valid")
    });
    let mut lines = SECTIONS.default_lines.clone();
    if skip_index {
        let start = lines
            .iter()
            .position(|line| line == "## How to save memories")
            .unwrap();
        let end = lines
            .iter()
            .position(|line| line == "## When to access memories")
            .unwrap();
        lines.splice(start..end, SECTIONS.skip_index_how_to_save.clone());
    }
    lines
        .into_iter()
        .flat_map(|line| {
            if line == EXTRA_GUIDELINES_MARKER {
                extra_guidelines.to_vec()
            } else {
                vec![substitute_memory_directories(&line, auto_dir, team_dir)]
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replace both directory placeholders in one left-to-right pass.
///
/// One pass matters: the value inserted for `auto_dir` is never rescanned for
/// the team placeholder, so a directory whose name spells the other token is
/// reproduced verbatim instead of being substituted twice.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn substitute_memory_directories(line: &str, auto_dir: &str, team_dir: &str) -> String {
    let mut result = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        let next = [
            rest.find(AUTO_DIRECTORY_PLACEHOLDER)
                .map(|position| (position, AUTO_DIRECTORY_PLACEHOLDER, auto_dir)),
            rest.find(TEAM_DIRECTORY_PLACEHOLDER)
                .map(|position| (position, TEAM_DIRECTORY_PLACEHOLDER, team_dir)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(position, _, _)| *position);
        let Some((position, placeholder, value)) = next else {
            result.push_str(rest);
            return result;
        };
        result.push_str(&rest[..position]);
        result.push_str(value);
        rest = &rest[position + placeholder.len()..];
    }
}

pub fn validate_memory_path(
    raw: Option<&str>,
    expand_tilde: bool,
    home: Option<&Path>,
    windows: bool,
) -> Option<String> {
    let mut candidate = raw.filter(|value| !value.is_empty())?.to_owned();
    if expand_tilde && (candidate.starts_with("~/") || candidate.starts_with("~\\")) {
        let rest = &candidate[2..];
        let normalized = host_normalize(if rest.is_empty() { "." } else { rest }, windows);
        if normalized == "." || normalized == ".." {
            return None;
        }
        candidate = host_join(&[&home?.to_string_lossy(), rest], windows);
    }
    let normalized = host_normalize(&candidate, windows);
    let normalized = normalized.trim_end_matches(['/', '\\']);
    let drive_root = normalized.len() == 2
        && normalized.as_bytes()[0].is_ascii_alphabetic()
        && normalized.as_bytes()[1] == b':';
    if !host_is_absolute(normalized, windows)
        || normalized.encode_utf16().count() < 3
        || drive_root
        || normalized.starts_with("\\\\")
        || normalized.starts_with("//")
        || normalized.contains('\0')
    {
        return None;
    }
    Some(format!("{normalized}{}", if windows { '\\' } else { '/' }))
}

/// `findCanonicalGitRoot` (`src/utils/git.ts:195-210`), falling back to the
/// input root when there is no repository — legacy callers write
/// `findCanonicalGitRoot(x) ?? x` (`src/memdir/paths.ts:204`,
/// `src/tools/AgentTool/agentMemory.ts:31`). The worktree resolution and its
/// structural validation live in [`crate::git_state::find_canonical_git_root`].
pub fn canonical_git_root(project_root: &Path) -> PathBuf {
    crate::git_state::find_canonical_git_root(project_root)
        .unwrap_or_else(|| project_root.to_owned())
}

fn resolve_from(root: &Path, value: &str) -> PathBuf {
    PathBuf::from(host_resolve(
        &[&root.to_string_lossy(), value],
        &root.to_string_lossy(),
        cfg!(windows),
    ))
}

fn absolute_path(path: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    resolve_from(&cwd, &display_path(path.to_owned()).to_string_lossy())
}

fn display_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn path_key(path: &Path) -> String {
    let path = absolute_path(path);
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.into_owned()
    }
}

fn directory_within(directory: &Path, root: &Path) -> bool {
    let directory = path_key(directory);
    let root = path_key(root);
    directory == root
        || directory
            .strip_prefix(&root)
            .is_some_and(|tail| tail.starts_with(std::path::MAIN_SEPARATOR))
}

/// Return the legacy root only when it is a distinct read-only store.
///
/// With no CLAUDE_CONFIG_DIR, both roots intentionally default to ~/.codeness.
/// In that case the shared root is native writable state, not a read-only
/// compatibility tree.
fn read_only_legacy_home(paths: &SettingsPaths) -> Option<&Path> {
    let native = &paths.codeness_home;
    let legacy = &paths.legacy_home;
    let same_lexical_path = path_key(native) == path_key(legacy);
    let same_resolved_path = fs::canonicalize(native)
        .ok()
        .zip(fs::canonicalize(legacy).ok())
        .is_some_and(|(native, legacy)| path_key(&native) == path_key(&legacy));
    (!same_lexical_path && !same_resolved_path).then_some(legacy.as_path())
}

fn ensure_memory_directory(directory: &Path, legacy_home: Option<&Path>) -> Result<()> {
    let directory = absolute_path(directory);
    if validate_memory_path(
        Some(&directory.to_string_lossy()),
        false,
        None,
        cfg!(windows),
    )
    .is_none()
    {
        bail!("unsafe auto-memory directory");
    }
    let legacy_real = legacy_home.and_then(|home| fs::canonicalize(home).ok().map(display_path));
    // Check each existing ancestor before mkdir, so a symlink into the
    // read-only legacy store cannot redirect a directory-creation operation.
    for ancestor in directory.ancestors() {
        if legacy_home.is_some_and(|home| directory_within(ancestor, home))
            || legacy_real.as_ref().is_some_and(|legacy| {
                fs::canonicalize(ancestor)
                    .ok()
                    .map(display_path)
                    .is_some_and(|actual| directory_within(&actual, legacy))
            })
        {
            bail!("auto-memory directory resolves inside the read-only legacy home");
        }
    }
    fs::create_dir_all(&directory).with_context(|| {
        format!(
            "could not create auto-memory directory {}",
            directory.display()
        )
    })?;
    if !directory.is_dir() {
        bail!("auto-memory directory does not exist after creation");
    }
    Ok(())
}

fn trailing_separator(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!(
        "{}{}",
        text.trim_end_matches(['/', '\\']),
        std::path::MAIN_SEPARATOR
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntrypointTruncation {
    pub content: String,
    pub line_count: usize,
    pub utf16_unit_count: usize,
    pub was_line_truncated: bool,
    pub was_utf16_truncated: bool,
}

pub fn truncate_entrypoint_content(raw: &str) -> Result<EntrypointTruncation> {
    let trimmed = js_trim(raw);
    let mut line_count = 1;
    let mut utf16_unit_count = 0;
    let mut last_newline = None;
    let mut cut = None;
    // Remember the first limit reached, then count the rest for the warning.
    // UTF-8 byte offsets keep a long first line on a complete scalar boundary.
    for (offset, character) in trimmed.char_indices() {
        if character == '\n' {
            last_newline = Some(offset);
            line_count += 1;
        }
        utf16_unit_count += character.len_utf16();
        if cut.is_none()
            && (line_count > MAX_ENTRYPOINT_LINES || utf16_unit_count > MAX_ENTRYPOINT_UTF16_UNITS)
        {
            cut = Some(last_newline.unwrap_or(offset));
        }
    }
    let was_line_truncated = line_count > MAX_ENTRYPOINT_LINES;
    let was_utf16_truncated = utf16_unit_count > MAX_ENTRYPOINT_UTF16_UNITS;
    let mut content = trimmed[..cut.unwrap_or(trimmed.len())].to_owned();
    if was_line_truncated || was_utf16_truncated {
        let reason = match (was_line_truncated, was_utf16_truncated) {
            (false, true) => format!(
                "{utf16_unit_count} UTF-16 code units (limit: {MAX_ENTRYPOINT_UTF16_UNITS}) \u{2014} index entries are too long"
            ),
            (true, false) => format!("{line_count} lines (limit: {MAX_ENTRYPOINT_LINES})"),
            _ => format!("{line_count} lines and {utf16_unit_count} UTF-16 code units"),
        };
        content.push_str(&format!(
            "\n\n> WARNING: {ENTRYPOINT_NAME} is {reason}. Only part of it was loaded. Keep index entries to one line under ~150 characters; move detail into topic files."
        ));
    }
    Ok(EntrypointTruncation {
        content,
        line_count,
        utf16_unit_count,
        was_line_truncated,
        was_utf16_truncated,
    })
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|character| {
        matches!(
            character,
            '\u{0009}'..='\u{000d}' | '\u{0020}' | '\u{00a0}' | '\u{1680}'
                | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}'
                | '\u{205f}' | '\u{3000}' | '\u{feff}'
        )
    })
}

fn env_truthy(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            js_trim(value).to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTO_DIR: &str = r#"E:\agent\tmp\r153-laneE\probe-auto\"#;
    const TEAM_DIR: &str = r#"E:\agent\tmp\r153-laneE\probe-auto\team\"#;
    const UNUSUAL_AUTO_DIR: &str =
        r#"E:\agent\tmp\r153-laneE\probe weird dir (v2) — mémoire 记忆\"#;
    const UNUSUAL_TEAM_DIR: &str =
        r#"E:\agent\tmp\r153-laneE\probe weird dir (v2) — mémoire 记忆\team\"#;
    const EXTRA_ONE: &str = "Extra guideline one: always cite the file you edited.";
    const EXTRA_TWO: &str = "Extra guideline two: when unsure, ask.";

    fn memory_paths(codeness_home: &Path, legacy_home: &Path, project: &Path) -> SettingsPaths {
        SettingsPaths::from_parts(codeness_home, legacy_home, project, project.join("managed"))
    }

    #[test]
    fn shared_default_home_is_writable_for_auto_memory() {
        let temporary = tempfile::tempdir().expect("temporary root");
        let home = temporary.path().join(".codeness");
        let project = temporary.path().join("project");
        std::fs::create_dir_all(&project).expect("project root");
        std::fs::create_dir_all(&home).expect("config home");
        let paths = memory_paths(&home, &home, &project);

        let directories = resolve_memory_directories_with_sources(
            &paths,
            &MemoryEnvironment::default(),
            None,
            &PolicySources::default(),
            &[],
        );

        assert!(!directories.legacy_override);
        assert_eq!(directories.write, directories.source);
        assert!(read_only_legacy_home(&paths).is_none());
        ensure_memory_directory(&directories.write, read_only_legacy_home(&paths))
            .expect("shared native default home remains writable");
        assert!(directories.write.is_dir());
    }

    #[test]
    fn distinct_legacy_home_stays_read_only_and_overrides_redirect() {
        let temporary = tempfile::tempdir().expect("temporary root");
        let native = temporary.path().join("native");
        let legacy = temporary.path().join("legacy");
        let project = temporary.path().join("project");
        std::fs::create_dir_all(&native).expect("native home");
        std::fs::create_dir_all(&legacy).expect("legacy home");
        std::fs::create_dir_all(&project).expect("project root");
        let paths = memory_paths(&native, &legacy, &project);
        let read_only_legacy = read_only_legacy_home(&paths);
        assert_eq!(read_only_legacy, Some(legacy.as_path()));

        let directories = resolve_memory_directories_with_sources(
            &paths,
            &MemoryEnvironment::default(),
            None,
            &PolicySources::default(),
            &[],
        );
        assert!(!directories.legacy_override);
        assert!(directory_within(&directories.source, &legacy));
        assert!(directory_within(&directories.write, &native));
        ensure_memory_directory(&directories.write, read_only_legacy)
            .expect("native directory is outside the legacy read-only root");
        assert!(ensure_memory_directory(&directories.source, read_only_legacy).is_err());

        let explicit = MemoryEnvironment {
            path_override: Some(legacy.join("custom-memory").to_string_lossy().into_owned()),
            ..MemoryEnvironment::default()
        };
        let redirected = resolve_memory_directories_with_sources(
            &paths,
            &explicit,
            None,
            &PolicySources::default(),
            &[],
        );
        assert!(redirected.legacy_override);
        assert_eq!(redirected.source, legacy.join("custom-memory"));
        assert!(directory_within(&redirected.write, &native));
        ensure_memory_directory(&redirected.write, read_only_legacy)
            .expect("legacy override redirects writes to the native root");
    }

    fn retained_content(truncation: &EntrypointTruncation) -> &str {
        truncation
            .content
            .split_once("\n\n> WARNING:")
            .map_or(truncation.content.as_str(), |(content, _)| content)
    }

    #[test]
    fn memory_entrypoint_line_limit_is_exact() {
        for (line_count, expected_truncated) in [(199, false), (200, false), (201, true)] {
            let raw = vec!["x"; line_count].join("\n");
            let result = truncate_entrypoint_content(&raw).expect("memory truncation succeeds");
            assert_eq!(result.line_count, line_count);
            assert_eq!(
                result.was_line_truncated, expected_truncated,
                "lines={line_count}"
            );
            assert_eq!(
                retained_content(&result).split('\n').count(),
                line_count.min(MAX_ENTRYPOINT_LINES),
                "lines={line_count}"
            );
        }
    }

    #[test]
    fn memory_entrypoint_utf16_limit_is_exact() {
        for (unit_count, expected_truncated) in [
            (MAX_ENTRYPOINT_UTF16_UNITS - 1, false),
            (MAX_ENTRYPOINT_UTF16_UNITS, false),
            (MAX_ENTRYPOINT_UTF16_UNITS + 1, true),
        ] {
            let raw = "a".repeat(unit_count);
            let result = truncate_entrypoint_content(&raw).expect("memory truncation succeeds");
            assert_eq!(result.utf16_unit_count, unit_count);
            assert_eq!(
                result.was_utf16_truncated, expected_truncated,
                "units={unit_count}"
            );
            assert_eq!(
                retained_content(&result).encode_utf16().count(),
                unit_count.min(MAX_ENTRYPOINT_UTF16_UNITS),
                "units={unit_count}"
            );
        }
    }

    #[test]
    fn memory_entrypoint_utf16_limit_never_splits_an_astral_scalar() {
        let raw = format!("{}😀", "a".repeat(MAX_ENTRYPOINT_UTF16_UNITS - 1));
        let result = truncate_entrypoint_content(&raw).expect("memory truncation succeeds");
        let retained = retained_content(&result);

        assert!(result.was_utf16_truncated);
        assert_eq!(retained, "a".repeat(MAX_ENTRYPOINT_UTF16_UNITS - 1));
        assert!(retained.is_char_boundary(retained.len()));
        assert!(result.content.contains("limit: 25000"));
        assert!(!retained.contains('😀'));
    }

    #[test]
    fn memory_entrypoint_keeps_whole_lines_at_the_first_limit_and_counts_the_tail() {
        let lines = vec!["x"; MAX_ENTRYPOINT_LINES].join("\n");
        let long_line = "😀".repeat(MAX_ENTRYPOINT_UTF16_UNITS / 2);
        for (raw, retained) in [
            (format!("{lines}\n{long_line}"), lines.as_str()),
            (format!("x\n{long_line}\n{lines}"), "x"),
            (format!("{long_line}\n{lines}"), long_line.as_str()),
        ] {
            let result = truncate_entrypoint_content(&raw).unwrap();
            assert_eq!(retained_content(&result), retained);
            assert_eq!(result.line_count, raw.split('\n').count());
            assert_eq!(result.utf16_unit_count, raw.encode_utf16().count());
            assert!(result.was_line_truncated && result.was_utf16_truncated);
        }
    }

    #[test]
    fn memory_entrypoint_reader_accepts_exact_file_limit_and_rejects_one_byte_over() {
        let directory = tempfile::tempdir().expect("temporary memory root");
        let path = directory.path().join(ENTRYPOINT_NAME);

        std::fs::write(&path, b"four").expect("write exact-limit memory index");
        assert_eq!(
            read_entrypoint_file_bounded(&path, 4).expect("exact byte limit is accepted"),
            b"four"
        );

        std::fs::write(&path, b"fives").expect("write over-limit memory index");
        let error = read_entrypoint_file_bounded(&path, 4)
            .expect_err("one byte over the limit is rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn memory_entrypoint_reader_stops_at_limit_plus_one_after_growth() {
        struct CountingReader {
            bytes: Vec<u8>,
            position: usize,
            bytes_read: usize,
        }

        impl Read for CountingReader {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                let count = output.len().min(self.bytes.len() - self.position);
                output[..count].copy_from_slice(&self.bytes[self.position..self.position + count]);
                self.position += count;
                self.bytes_read += count;
                Ok(count)
            }
        }

        let mut exact = CountingReader {
            bytes: b"four".to_vec(),
            position: 0,
            bytes_read: 0,
        };
        assert_eq!(
            read_entrypoint_reader_bounded(&mut exact, 4, 4).unwrap(),
            b"four"
        );
        assert_eq!(exact.bytes_read, 4);

        let mut grown = CountingReader {
            bytes: b"five!".to_vec(),
            position: 0,
            bytes_read: 0,
        };
        let error = read_entrypoint_reader_bounded(&mut grown, 1, 4)
            .expect_err("growth beyond the read budget is rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(grown.bytes_read, 5, "read at most cap plus one byte");

        let mut already_oversized = CountingReader {
            bytes: b"five!".to_vec(),
            position: 0,
            bytes_read: 0,
        };
        assert!(read_entrypoint_reader_bounded(&mut already_oversized, 5, 4).is_err());
        assert_eq!(already_oversized.bytes_read, 0);
    }

    #[test]
    fn active_memory_prompt_describes_the_enforced_index_bounds() {
        let rendered = build_memory_lines("auto memory", "C:\\memory\\", &[], false).join("\n");
        assert!(rendered.contains("truncated after 200 lines or 25,000 UTF-16 code units"));
        assert!(rendered.contains("under ~150 characters"));
        assert!(!rendered.contains("lines after 200 will be truncated"));
    }

    fn render(
        auto_dir: &str,
        team_dir: &str,
        extra_guidelines: &[&str],
        skip_index: bool,
    ) -> String {
        let extra_guidelines = extra_guidelines
            .iter()
            .map(|guideline| (*guideline).to_owned())
            .collect::<Vec<_>>();
        build_combined_memory_prompt(auto_dir, team_dir, &extra_guidelines, skip_index)
    }

    #[test]
    fn team_memory_golden_fixtures_match_byte_for_byte() {
        let marker_auto_dir = r#"E:\agent\tmp\r153-laneE\__CODENESS_MEMORY_TEAM_DIRECTORY__\"#;
        let marker_team_dir = r#"E:\agent\tmp\r153-laneE\__CODENESS_MEMORY_TEAM_DIRECTORY__\team\"#;
        let cases = [
            (
                "default",
                AUTO_DIR,
                TEAM_DIR,
                &[][..],
                false,
                &include_bytes!("prompts/team_memory_prompt_default.txt")[..],
            ),
            (
                "extra_guidelines",
                AUTO_DIR,
                TEAM_DIR,
                &[EXTRA_ONE, EXTRA_TWO][..],
                false,
                &include_bytes!("prompts/team_memory_prompt_extra_guidelines.txt")[..],
            ),
            (
                "marker_directory",
                marker_auto_dir,
                marker_team_dir,
                &[][..],
                false,
                &include_bytes!("prompts/team_memory_prompt_marker_directory.txt")[..],
            ),
            (
                "skip_index",
                AUTO_DIR,
                TEAM_DIR,
                &[][..],
                true,
                &include_bytes!("prompts/team_memory_prompt_skip_index.txt")[..],
            ),
            (
                "unusual_directories",
                UNUSUAL_AUTO_DIR,
                UNUSUAL_TEAM_DIR,
                &[][..],
                false,
                &include_bytes!("prompts/team_memory_prompt_unusual_directories.txt")[..],
            ),
        ];

        for (name, auto_dir, team_dir, extra_guidelines, skip_index, golden) in cases {
            let actual = render(auto_dir, team_dir, extra_guidelines, skip_index);
            assert_eq!(actual.as_bytes(), golden, "{name}");
        }
    }

    #[test]
    fn team_memory_directory_substitution_does_not_rescan_inserted_paths() {
        let auto_dir = format!(r#"E:\auto\{TEAM_DIRECTORY_PLACEHOLDER}\"#);
        let team_dir = r#"E:\team\"#;
        let line = format!("{AUTO_DIRECTORY_PLACEHOLDER}|{TEAM_DIRECTORY_PLACEHOLDER}");

        assert_eq!(
            substitute_memory_directories(&line, &auto_dir, team_dir),
            format!("{auto_dir}|{team_dir}")
        );
    }

    #[test]
    fn team_memory_utf8_directories_are_preserved() {
        let prompt = render(UNUSUAL_AUTO_DIR, UNUSUAL_TEAM_DIR, &[], false);

        assert!(prompt.contains(&format!("private directory at `{UNUSUAL_AUTO_DIR}`")));
        assert!(prompt.contains(&format!("shared team directory at `{UNUSUAL_TEAM_DIR}`")));
    }

    #[test]
    fn team_memory_skip_index_preserves_frontmatter() {
        let prompt = render(AUTO_DIR, TEAM_DIR, &[], true);

        assert!(prompt.contains(
            "```markdown\n---\nname: {{memory name}}\ndescription: {{one-line description — used to decide relevance in future conversations, so be specific}}\ntype: {{user, feedback, project, reference}}\n---\n\n{{memory content — for feedback/project types, structure as: rule/fact, then **Why:** and **How to apply:** lines}}\n```"
        ));
        assert!(!prompt.contains("**Step 2**"));
    }

    #[test]
    fn team_memory_extra_guidelines_are_appended_once() {
        let prompt = render(AUTO_DIR, TEAM_DIR, &[EXTRA_ONE, EXTRA_TWO], false);

        assert_eq!(prompt.matches(EXTRA_ONE).count(), 1);
        assert_eq!(prompt.matches(EXTRA_TWO).count(), 1);
        assert!(prompt.ends_with(&format!("{EXTRA_ONE}\n{EXTRA_TWO}\n")));
        assert!(!prompt.contains(EXTRA_GUIDELINES_MARKER));
    }
}
