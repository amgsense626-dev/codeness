//! Skill: load a skill (or slash command) from disk and expand its prompt.
//!
//! Ported from `src/tools/SkillTool/SkillTool.ts`,
//! `src/skills/loadSkillsDir.ts` and `src/utils/argumentSubstitution.ts`. Skills
//! live at `<dir>/<name>/SKILL.md` with YAML frontmatter; the expanded prompt is
//! returned to the caller, which is responsible for injecting it into the
//! conversation (the legacy tool relies on the main loop for that).
//!
//! Forked skills (`context: fork`) run in a sub-agent: legacy's
//! `executeForkedSkill` (`SkillTool.ts:122`) delegates to
//! `prepareForkedCommandContext` (`forkedAgent.ts:191`, agent type from
//! `command.agent ?? 'general-purpose'` with fallback to `'general-purpose'`
//! then the first roster entry, error if the roster is empty) + `runAgent` with
//! the skill's `allowedTools` granted to the child. Rust mirrors that through
//! the `crate::agents` request path: [`resolve_forked_agent`] picks the
//! definition, [`crate::agents::run_forked_subagent`] builds and runs the
//! request, and [`execute_with_fork`] renders the legacy forked text.
//!
//! The dispatcher honours legacy's `validateInput` gates that this module can
//! see: blank names are `Invalid skill format` (errorCode 1), unknown names
//! are `Unknown skill` (errorCode 2), `disable-model-invocation` skills are
//! refused through the Skill tool (errorCode 4), and non-prompt commands are
//! not reachable here (errorCode 5 — every discovered SKILL.md is prompt-type).
//! The ant-only remote-skill (`_canonical_*`, EXPLAINED in `validateInput`'s
//! legacy comment) and `checkPermissions` deny/allow/safe-property branches
//! live outside the tool layer, so they are deliberately not ported here.
use super::workspace::Workspace;
use crate::agents::{
    AgentDefinition, SubagentRunOptions, SubagentRunner, active_agents,
    run_forked_subagent_with_cancel,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

pub const SKILL_TOOL_NAME: &str = "Skill";
const MAX_DISCOVERED_SKILL_BYTES: u64 = 1024 * 1024;
/// Honor the user's preferences when selecting a skill for the current task.
pub const SKILL_DESCRIPTION: &str = concat!(
    "Use a listed skill when the user requests it or when its instructions fit the task. ",
    "If the user forbids skills, skip this tool and complete the task directly. ",
    "Available skills are listed in system-reminder messages. A request to run a listed ",
    "/skill-name selects that skill. Supply its name, including any plugin namespace, and optional arguments. ",
    "Skip skills that are already running. A <command-name> tag means the skill was already loaded ",
    "for this turn. Follow its instructions without calling this tool again. Built-in CLI commands ",
    "such as /help and /clear do not use this tool."
);

/// Where a skill's prompt is expanded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillContext {
    Inline,
    Fork,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillDefinition {
    pub name: String,
    pub display_name: Option<String>,
    pub description: String,
    pub allowed_tools: Vec<String>,
    /// The skill's `shell:` frontmatter: which tool the `!` blocks use.
    pub shell: Option<crate::hooks::HookShell>,
    /// Discovery-root provenance used by the prompt-shell trust gate.
    pub source: Option<crate::skills::SkillSource>,
    pub argument_names: Vec<String>,
    pub model: Option<String>,
    pub when_to_use: Option<String>,
    pub disable_model_invocation: bool,
    pub user_invocable: bool,
    pub context: SkillContext,
    pub agent: Option<String>,
    pub base_dir: PathBuf,
    /// The Markdown body with the frontmatter removed.
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillStatus {
    Inline,
    Forked,
}

/// The expanded skill invocation handed back to the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillInvocation {
    pub command_name: String,
    pub prompt: String,
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    pub status: SkillStatus,
    pub base_dir: PathBuf,
    /// `Forked` only: the sub-agent that ran the skill (legacy's `agentId`).
    pub agent_id: Option<String>,
    /// `Forked` only: the sub-agent's report (legacy's `result`).
    pub result: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillOutcome {
    pub invocation: SkillInvocation,
    /// The `tool_result` text.
    pub message: String,
}

impl SkillOutcome {
    /// The tool output the caller reports, matching legacy's two schemas.
    ///
    /// The forked arm is exactly `forkedOutputSchema`'s five members
    /// (`SkillTool.ts:315-323`) and the data `executeForkedSkill` returns
    /// (`:276-284`) — no `allowedTools`/`model`, which belong to the inline
    /// arm (`:768-773`). The inline arm is unchanged.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Value {
        if self.invocation.status == SkillStatus::Forked {
            return json!({
                "success": true,
                "commandName": self.invocation.command_name,
                "status": "forked",
                "agentId": self.invocation.agent_id.as_deref().unwrap_or_default(),
                "result": self.invocation.result.as_deref().unwrap_or_default(),
            });
        }
        json!({
            "success": true,
            "commandName": self.invocation.command_name,
            "allowedTools": self.invocation.allowed_tools,
            "model": self.invocation.model,
            "status": "inline",
        })
    }
}

/// The session facts a forked skill needs to run its child agent.
///
/// Legacy reads them off `ToolUseContext`: `executeForkedSkill` passes the
/// whole context to `prepareForkedCommandContext` and `runAgent`
/// (`SkillTool.ts:205-236`), which draw the agent roster, parent tool pool,
/// cwd and permission mode from it (`forkedAgent.ts:191-232`).
pub struct SkillForkContext<'a> {
    /// The injected model-call boundary. `None` keeps the honest refusal
    /// instead of reporting a run that never happened.
    pub runner: Option<&'a dyn SubagentRunner>,
    /// The parent tool turn's cancellation source. The forked child observes
    /// this through the same runner boundary as a foreground Agent call.
    pub cancel: Option<&'a crate::api::CancellationToken>,
    /// `context.options.agentDefinitions.activeAgents`. `None` resolves the
    /// default roster on first fork, so an inline `Skill` call never loads
    /// settings.
    pub definitions: Option<&'a [AgentDefinition]>,
    /// `context.options.tools`, the pool an agent's `tools:` resolves against.
    pub available_tools: &'a [String],
    pub cwd: PathBuf,
    pub parent_session_id: String,
    pub parent_transcript_path: String,
    /// The session's permission mode, which the child inherits.
    pub permission_mode: Option<String>,
    /// The parent's effective model, threaded to `getAgentModel`'s Bedrock
    /// region inheritance (`src/utils/model/agent.ts:51-68`) via
    /// [`SubagentRunOptions::parent_model`]. `None` keeps the spec as-is.
    pub parent_model: Option<String>,
    pub hooks: Option<&'a crate::hooks::ProcessHooks>,
}

impl SkillForkContext<'_> {
    /// The context a caller with no subagent infrastructure can supply.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn unavailable() -> Self {
        SkillForkContext {
            runner: None,
            cancel: None,
            definitions: None,
            available_tools: &[],
            cwd: PathBuf::new(),
            parent_session_id: String::new(),
            parent_transcript_path: String::new(),
            permission_mode: None,
            parent_model: None,
            hooks: None,
        }
    }
}

/// Discovered skills plus the directories they were loaded from.
#[derive(Clone, Debug, Default)]
pub struct SkillSources {
    dirs: Vec<PathBuf>,
    sources: Vec<Option<crate::skills::SkillSource>>,
    /// Roots supplied explicitly by the caller, kept separately from the
    /// workspace-derived defaults so a worktree switch can rebuild defaults
    /// without losing `--add-dir` or plugin roots.
    explicit_roots: Vec<(PathBuf, Option<crate::skills::SkillSource>)>,
    session_id: Option<String>,
    loaded: Option<Vec<SkillDefinition>>,
    /// The `clearSkillCaches()` half of legacy's skill reload. Legacy watches
    /// the skill directories with chokidar and clears its memoized list when a
    /// file settles (`skillChangeDetector.ts:255-278`); this cache polls the
    /// same roots on [`SkillSources::discover`] and drops itself when a
    /// signature moved. The detector is per-source because the roots are: a
    /// session plugin directory only invalidates the registry that includes it.
    detector: crate::skills::SkillChangeDetector,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SkillSources {
    pub fn new(dirs: Vec<PathBuf>) -> Self {
        let explicit_roots = dirs.iter().cloned().map(|dir| (dir, None)).collect();
        Self {
            detector: crate::skills::SkillChangeDetector::new(dirs.clone()),
            sources: vec![None; dirs.len()],
            explicit_roots,
            dirs,
            session_id: None,
            loaded: None,
        }
    }

    /// Default discovery roots — delegated to
    /// [`crate::skills::skill_roots_tagged`] so the `Skill` tool, `/` dispatch and the
    /// command catalog cannot disagree about which directory a skill lives in.
    /// Order matters: [`SkillSources::discover`] keeps the first match per name,
    /// which is legacy's first-wins over
    /// `[managed, user, ...project, ...additional]`
    /// (`src/skills/loadSkillsDir.ts:717-723`, `src/commands.ts:700`).
    pub fn default_for(root: &Path) -> Self {
        let roots = crate::skills::skill_roots_tagged(root);
        let dirs: Vec<PathBuf> = roots.iter().map(|root| root.path.clone()).collect();
        let mut sources = Self::new(dirs);
        sources.sources = roots
            .iter()
            .map(|root| root.provenance.map(|provenance| provenance.source))
            .collect();
        // The constructor treats its roots as explicit. Defaults created here
        // are workspace-derived and must be replaced, not carried forward, on
        // the next worktree switch.
        sources.explicit_roots.clear();
        sources
    }

    /// Rebuild the workspace-derived roots for a new root while retaining all
    /// caller-supplied roots and the session-id substitution context.
    ///
    /// Default roots are regenerated first to preserve legacy precedence.
    /// Explicit/plugin roots follow in their original order, with duplicates
    /// removed using the same first-root-wins rule as construction. The
    /// discovery cache and detector baseline are reset because both describe
    /// the previous workspace.
    pub fn rebuild_for_workspace(&mut self, root: &Path) {
        let explicit_roots = self.explicit_roots.clone();
        let session_id = self.session_id.clone();
        let mut rebuilt = Self::default_for(root);
        for (dir, source) in explicit_roots {
            rebuilt.add_explicit_root(dir, source);
        }
        rebuilt.session_id = session_id;
        *self = rebuilt;
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn dirs(&self) -> &[PathBuf] {
        &self.dirs
    }

    pub fn add_dir(&mut self, dir: PathBuf) {
        self.add_dir_with_source(dir, None);
    }

    pub(crate) fn add_plugin_dir(&mut self, dir: PathBuf) {
        self.add_dir_with_source(dir, Some(crate::skills::SkillSource::Plugin));
    }

    fn add_dir_with_source(&mut self, dir: PathBuf, source: Option<crate::skills::SkillSource>) {
        self.add_explicit_root(dir, source);
    }

    fn add_explicit_root(&mut self, dir: PathBuf, source: Option<crate::skills::SkillSource>) {
        if !self
            .explicit_roots
            .iter()
            .any(|(existing, existing_source)| existing == &dir && existing_source == &source)
        {
            self.explicit_roots.push((dir.clone(), source));
        }
        if !self.dirs.contains(&dir) {
            self.detector.add_root(dir.clone());
            self.dirs.push(dir);
            self.sources.push(source);
            self.loaded = None;
        }
    }

    pub fn set_session_id(&mut self, session_id: Option<String>) {
        self.session_id = session_id;
    }

    pub fn invalidate(&mut self) {
        self.loaded = None;
    }

    /// Scan the configured directories. Directories that do not exist are
    /// skipped; a malformed `SKILL.md` is skipped rather than aborting the scan.
    /// Canonical containment, the regular-file/exact-name checks and the 1 MiB
    /// ceiling match [`crate::skills::discover_tagged`].
    ///
    /// Before serving the memoized list, poll the skill-change detector and
    /// take a settled reload batch. A change on disk drops the cache, so a
    /// skill created or removed during a session is visible on the next call
    /// without a restart — legacy's subscriber chain (`main.tsx:424` ->
    /// `clearSkillCaches`) has the same observable effect.
    ///
    /// The `ConfigChange` hook veto is passed as "not blocked": this tree has
    /// no `executeConfigChangeHooks` executor, so there is no verdict to ask
    /// for. The parameter exists at the detector seam for the caller that
    /// ports it.
    pub fn discover(&mut self) -> Result<&[SkillDefinition]> {
        self.discover_at(Instant::now())
    }

    /// [`Self::discover`] with the detector clock supplied. Production always
    /// passes `Instant::now()`; a test uses it to prove the poll throttle, the
    /// 300 ms debounce and the invalidation without a sleep.
    pub fn discover_at(&mut self, now: Instant) -> Result<&[SkillDefinition]> {
        if crate::skills::skills_disabled() {
            return Ok(&[]);
        }
        if self.detector.take_reload(now, |_| false).is_some() {
            self.loaded = None;
        }
        if self.loaded.is_none() {
            let mut found: Vec<SkillDefinition> = Vec::new();
            for (index, dir) in self.dirs.iter().enumerate() {
                if !dir.is_dir() {
                    continue;
                }
                let Ok(canonical_root) = dir.canonicalize() else {
                    continue;
                };
                let entries = fs::read_dir(dir).with_context(|| {
                    format!("could not read skills directory {}", dir.display())
                })?;
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.is_dir() {
                        continue;
                    }
                    let manifest = path.join("SKILL.md");
                    if !manifest.is_file() {
                        continue;
                    }
                    let Ok(canonical) = manifest.canonicalize() else {
                        continue;
                    };
                    if !canonical.starts_with(&canonical_root)
                        || !canonical.is_file()
                        || canonical.file_name().and_then(|name| name.to_str()) != Some("SKILL.md")
                    {
                        continue;
                    }
                    let Ok(file) = fs::File::open(&canonical) else {
                        continue;
                    };
                    let Ok(metadata) = file.metadata() else {
                        continue;
                    };
                    if !metadata.is_file() {
                        continue;
                    }
                    let Ok(content) = read_bounded_discovered_skill(file, metadata.len()) else {
                        continue;
                    };
                    let Ok(definition) = parse_skill(&manifest, &content) else {
                        continue;
                    };
                    if !found
                        .iter()
                        .any(|existing| existing.name == definition.name)
                    {
                        let mut definition = definition;
                        definition.source = self.sources.get(index).copied().flatten();
                        found.push(definition);
                    }
                }
            }
            found.sort_by(|left, right| left.name.cmp(&right.name));
            self.loaded = Some(found);
        }
        Ok(self.loaded.as_deref().unwrap_or_default())
    }

    pub fn list(&mut self) -> Result<Vec<SkillDefinition>> {
        Ok(self.discover()?.to_vec())
    }

    /// Look up a skill by name. A `plugin:skill` name resolves on the part after
    /// the colon, and a leading `/` is accepted for slash-command compatibility.
    pub fn resolve(&mut self, name: &str) -> Result<Option<SkillDefinition>> {
        let wanted = name.trim().trim_start_matches('/');
        let wanted = wanted.rsplit(':').next().unwrap_or(wanted);
        Ok(self
            .discover()?
            .iter()
            .find(|skill| skill.name == wanted)
            .cloned())
    }

    /// `getPromptForCommand`: base-directory header, argument substitution and
    /// placeholder replacement.
    pub fn expand(&self, skill: &SkillDefinition, args: Option<&str>) -> String {
        let mut content = format!(
            "Base directory for this skill: {}\n\n{}",
            skill.base_dir.display(),
            skill.content
        );
        content = substitute_arguments(&content, args, true, &skill.argument_names);
        let skill_dir = if cfg!(windows) {
            skill.base_dir.to_string_lossy().replace('\\', "/")
        } else {
            skill.base_dir.to_string_lossy().into_owned()
        };
        content = content.replace("${CLAUDE_SKILL_DIR}", &skill_dir);
        if let Some(session_id) = &self.session_id {
            content = content.replace("${CLAUDE_SESSION_ID}", session_id);
        }
        content
    }
}

// Keep the metadata and bounded read on the opened file; a concurrent growth
// must not turn the discovery ceiling into a post-allocation check.
fn read_bounded_discovered_skill(mut file: impl std::io::Read, initial_len: u64) -> Result<String> {
    use std::io::Read as _;

    if initial_len > MAX_DISCOVERED_SKILL_BYTES {
        bail!("SKILL.md exceeds 1 MiB");
    }
    let mut bytes = Vec::with_capacity(initial_len as usize);
    file.by_ref()
        .take(MAX_DISCOVERED_SKILL_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("could not read SKILL.md")?;
    if bytes.len() as u64 > MAX_DISCOVERED_SKILL_BYTES {
        bail!("SKILL.md exceeds 1 MiB");
    }
    String::from_utf8(bytes).context("SKILL.md must be UTF-8 text")
}

/// Split a frontmatter block from a Markdown document.
///
/// Returns `(frontmatter, body)`; without a leading `---` fence the whole
/// document is the body and the frontmatter is empty.
pub fn split_frontmatter(document: &str) -> (&str, &str) {
    let trimmed = document.strip_prefix('\u{feff}').unwrap_or(document);
    let rest = match trimmed.strip_prefix("---\n") {
        Some(rest) => rest,
        None => match trimmed.strip_prefix("---\r\n") {
            Some(rest) => rest,
            None => return ("", document),
        },
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']).trim_end() == "---" {
            let frontmatter = &rest[..offset];
            let body = &rest[offset + line.len()..];
            return (frontmatter, body);
        }
        offset += line.len();
    }
    ("", document)
}

/// Parse a minimal YAML subset: `key: value`, inline `[a, b]` lists and block
/// `- item` lists. Unknown structures are ignored.
pub fn parse_frontmatter(frontmatter: &str) -> Vec<(String, Value)> {
    let mut entries: Vec<(String, Value)> = Vec::new();
    let mut pending_list: Option<String> = None;
    for raw_line in frontmatter.lines() {
        let line = raw_line.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        let trimmed = line.trim_start();
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(key) = &pending_list {
                if let Some((_, Value::Array(items))) =
                    entries.iter_mut().find(|(name, _)| name == key)
                {
                    items.push(Value::String(unquote(item.trim())));
                }
                continue;
            }
        }
        if indented {
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim().to_owned();
        let value = value.trim();
        if value.is_empty() {
            pending_list = Some(key.clone());
            entries.push((key, Value::Array(Vec::new())));
            continue;
        }
        pending_list = None;
        if value.starts_with('[') && value.ends_with(']') {
            let items = value[1..value.len() - 1]
                .split(',')
                .map(|item| Value::String(unquote(item.trim())))
                .filter(|item| item.as_str().is_some_and(|text| !text.is_empty()))
                .collect();
            entries.push((key, Value::Array(items)));
            continue;
        }
        if let Some((_, existing)) = entries.iter_mut().find(|(name, _)| *name == key) {
            *existing = Value::String(unquote(value));
        } else {
            entries.push((key, Value::String(unquote(value))));
        }
    }
    entries
}

fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        return value[1..value.len() - 1].to_owned();
    }
    value.to_owned()
}

fn frontmatter_str(entries: &[(String, Value)], key: &str) -> Option<String> {
    entries
        .iter()
        .find(|(name, _)| name == key)
        .and_then(|(_, value)| value.as_str())
        .map(str::to_owned)
}

fn frontmatter_bool(entries: &[(String, Value)], key: &str) -> Option<bool> {
    match frontmatter_str(entries, key)?.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// `parseSlashCommandToolsFromFrontmatter`.
pub fn parse_allowed_tools(value: Option<&Value>) -> Vec<String> {
    match value {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .flat_map(|item| item.split(','))
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect(),
        Some(Value::String(text)) => text
            .split([',', ' '])
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect(),
        Some(_) => Vec::new(),
    }
}

/// `parseArgumentNames`.
pub fn parse_argument_names(value: Option<&Value>) -> Vec<String> {
    let valid = |name: &str| !name.trim().is_empty() && !name.chars().all(|ch| ch.is_ascii_digit());
    match value {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| valid(name))
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) => text
            .split_whitespace()
            .filter(|name| valid(name))
            .map(str::to_owned)
            .collect(),
        Some(_) => Vec::new(),
    }
}

/// Parse a `SKILL.md` file into a skill definition.
pub fn parse_skill(manifest: &Path, document: &str) -> Result<SkillDefinition> {
    let base_dir = manifest
        .parent()
        .context("SKILL.md must have a parent directory")?
        .to_path_buf();
    let directory_name = base_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let (frontmatter, body) = split_frontmatter(document);
    let entries = parse_frontmatter(frontmatter);
    // Identity is the directory, matching `src/skills/loadSkillsDir.ts:452` ->
    // `Command.name` at :319. Frontmatter `name:` is `displayName` only
    // (:238-239) and is never a lookup or permission key; the model-facing
    // listing prints `cmd.name` (`src/tools/SkillTool/prompt.ts:65`). This site
    // used to prefer the frontmatter label, which made it a second, divergent
    // implementation of the same rule -- `Skill(skill: "foo")` could resolve to a
    // different skill than the `Skill(foo)` permission rule matched.
    let name = directory_name;
    if name.is_empty() {
        bail!("skill has no name");
    }
    let description = frontmatter_str(&entries, "description").unwrap_or_else(|| {
        body.lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))
            .unwrap_or_default()
            .to_owned()
    });
    let context = match frontmatter_str(&entries, "context").as_deref() {
        Some("fork") => SkillContext::Fork,
        _ => SkillContext::Inline,
    };
    Ok(SkillDefinition {
        display_name: frontmatter_str(&entries, "name"),
        name,
        description,
        allowed_tools: parse_allowed_tools(
            entries
                .iter()
                .find(|(key, _)| key == "allowed-tools")
                .map(|(_, value)| value),
        ),
        argument_names: parse_argument_names(
            entries
                .iter()
                .find(|(key, _)| key == "arguments")
                .map(|(_, value)| value),
        ),
        shell: frontmatter_str(&entries, "shell")
            .as_deref()
            .and_then(crate::skills::parse_shell_frontmatter),
        source: None,
        model: frontmatter_str(&entries, "model"),
        when_to_use: frontmatter_str(&entries, "when_to_use"),
        disable_model_invocation: frontmatter_bool(&entries, "disable-model-invocation")
            .unwrap_or(false),
        user_invocable: frontmatter_bool(&entries, "user-invocable").unwrap_or(true),
        context,
        agent: frontmatter_str(&entries, "agent"),
        base_dir,
        content: body.trim_start_matches(['\r', '\n']).to_owned(),
    })
}

/// `parseArguments`: split an argument string into shell-style tokens.
pub fn parse_arguments(args: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut chars = args.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' | '\n' | '\r' if !has_token => {}
            ' ' | '\t' | '\n' | '\r' => {
                tokens.push(std::mem::take(&mut current));
                has_token = false;
            }
            '\'' | '"' => {
                has_token = true;
                let quote = ch;
                for inner in chars.by_ref() {
                    if inner == quote {
                        break;
                    }
                    current.push(inner);
                }
            }
            '\\' => {
                has_token = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            _ => {
                has_token = true;
                current.push(ch);
            }
        }
    }
    if has_token {
        tokens.push(current);
    }
    tokens
}

/// `substituteArguments`.
///
/// The legacy implementation uses four sequential regular-expression passes
/// with negative lookahead. Rust's `regex` crate has no look-around, so the
/// same four passes are implemented with explicit scanning; the substitution
/// order and the "not followed by a word character" rules are unchanged.
pub fn substitute_arguments(
    content: &str,
    args: Option<&str>,
    append_if_no_placeholder: bool,
    argument_names: &[String],
) -> String {
    let Some(args) = args else {
        return content.to_owned();
    };
    let parsed = parse_arguments(args);
    let original = content.to_owned();
    let mut content = replace_named(content, argument_names, &parsed);
    content = replace_arguments_index(&content, &parsed);
    content = replace_shorthand_index(&content, &parsed);
    content = content.replace("$ARGUMENTS", args);
    if content == original && append_if_no_placeholder && !args.is_empty() {
        content = format!("{content}\n\nARGUMENTS: {args}");
    }
    content
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Replace `$name` for each declared argument name.
fn replace_named(content: &str, names: &[String], parsed: &[String]) -> String {
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let mut matched = None;
        for (index, name) in names.iter().enumerate() {
            if name.is_empty() || !after.starts_with(name.as_str()) {
                continue;
            }
            let following = after[name.len()..].chars().next();
            let blocked = following == Some('[') || following.is_some_and(is_word_char);
            if !blocked {
                matched = Some((index, name.len()));
                break;
            }
        }
        match matched {
            Some((index, length)) => {
                out.push_str(parsed.get(index).map(String::as_str).unwrap_or(""));
                rest = &after[length..];
            }
            None => {
                out.push('$');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Replace `$ARGUMENTS[n]`.
fn replace_arguments_index(content: &str, parsed: &[String]) -> String {
    const PREFIX: &str = "$ARGUMENTS[";
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(at) = rest.find(PREFIX) {
        out.push_str(&rest[..at]);
        let after = &rest[at + PREFIX.len()..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        let tail = &after[digits.len()..];
        match (digits.is_empty(), tail.strip_prefix(']')) {
            (false, Some(tail)) => {
                let index: usize = digits.parse().unwrap_or(usize::MAX);
                out.push_str(parsed.get(index).map(String::as_str).unwrap_or(""));
                rest = tail;
            }
            _ => {
                out.push_str(PREFIX);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Replace `$0`, `$1`, ... when not followed by a word character.
fn replace_shorthand_index(content: &str, parsed: &[String]) -> String {
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        let tail = &after[digits.len()..];
        let blocked = tail.chars().next().is_some_and(is_word_char);
        if digits.is_empty() || blocked {
            out.push('$');
            rest = after;
            continue;
        }
        let index: usize = digits.parse().unwrap_or(usize::MAX);
        out.push_str(parsed.get(index).map(String::as_str).unwrap_or(""));
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// Execute a `Skill` call.
///
/// Legacy `validateInput` order (`SkillTool.ts:356-431`): blank trimmed name
/// is `Invalid skill format` (errorCode 1), an unknown name is `Unknown skill`
/// (errorCode 2), a `disableModelInvocation` skill is refused through the
/// Skill tool (errorCode 4). Non-prompt commands (errorCode 5) cannot occur
/// here: every discovered SKILL.md is prompt-type. The ant-only
/// `_canonical_*` remote-skill arm and `checkPermissions` live outside this
/// layer and are not ported.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn execute(sources: &mut SkillSources, input: &Value) -> Result<SkillOutcome> {
    execute_with_fork(sources, input, &SkillForkContext::unavailable())
}

/// Execute a `Skill` call with the session facts a `context: fork` skill needs.
///
/// The gates and the inline arm are identical to [`execute`]. The forked arm is
/// `executeForkedSkill` (`SkillTool.ts:122-289`): expand the skill with
/// [`SkillSources::expand`] (legacy `getPromptForCommand`), resolve the child
/// agent (`command.agent ?? 'general-purpose'`, then the roster's
/// `general-purpose`, then its first entry — `forkedAgent.ts:211-221`), run it
/// synchronously through [`run_forked_subagent`], and report
/// `{status: "forked", agentId, result}` with the legacy tool_result text
/// (`SkillTool.ts:843-862`).
pub fn execute_with_fork(
    sources: &mut SkillSources,
    input: &Value,
    fork: &SkillForkContext<'_>,
) -> Result<SkillOutcome> {
    if crate::skills::skills_disabled() {
        bail!("Skills are disabled by --disable-slash-commands");
    }
    Workspace::validate_input(input, &["skill"], &["args"])?;
    let requested = Workspace::input_str(input, "skill")?;
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        bail!("Invalid skill format: {requested}");
    }
    let args = input.get("args").and_then(Value::as_str);
    // The listing gives bundled skills precedence over disk skills. Resolve
    // the same name/aliases here before consulting the disk-only cache.
    if let Some(skill) = crate::skills::bundled_skill(trimmed.trim_start_matches('/'))
        .filter(crate::skills::BundledSkill::is_enabled_now)
    {
        let invocation = skill.invoke_for_model(args.unwrap_or_default())?;
        return Ok(SkillOutcome {
            message: format!("Launching skill: {}", invocation.name),
            invocation: SkillInvocation {
                command_name: invocation.name,
                prompt: invocation.prompt,
                allowed_tools: invocation.allowed_tools,
                model: None,
                status: SkillStatus::Inline,
                base_dir: invocation.skill_root.unwrap_or_default(),
                agent_id: None,
                result: None,
            },
        });
    }
    let Some(skill) = sources.resolve(trimmed)? else {
        bail!("Unknown skill: {trimmed}");
    };
    if skill.disable_model_invocation {
        bail!(
            "Skill {} cannot be used with {} tool due to disable-model-invocation",
            skill.name,
            SKILL_TOOL_NAME
        );
    }
    let prompt = sources.expand(&skill, args);
    let shell = match skill.shell {
        Some(crate::hooks::HookShell::PowerShell) => crate::prompt_shell::PromptShell::PowerShell,
        _ => crate::prompt_shell::PromptShell::Bash,
    };
    let prompt = crate::prompt_shell::expand_skill_shell_blocks_with(
        &prompt,
        &skill.allowed_tools,
        &fork.cwd,
        shell,
        crate::tools::powershell_tool_enabled_from_process(),
        skill.source,
        crate::skills::skill_shell_allowed,
    )
    .map_err(|error| anyhow::anyhow!(error.message))?;
    if skill.context == SkillContext::Fork {
        let Some(runner) = fork.runner else {
            bail!(
                "Skill \"{}\" requires forked execution, which is not available in this session.",
                skill.name
            );
        };
        let default_roster;
        let definitions = match fork.definitions {
            Some(definitions) => definitions,
            None => {
                default_roster = super::agent_tool::default_roster();
                &default_roster
            }
        };
        let definition = resolve_forked_agent(definitions, &skill)?;
        let options = SubagentRunOptions {
            parent_tool_use_id: None,
            available_tools: fork.available_tools.to_vec(),
            model_override: None,
            parent_model: fork.parent_model.clone(),
            cwd: fork.cwd.clone(),
            parent_session_id: fork.parent_session_id.clone(),
            parent_transcript_path: fork.parent_transcript_path.clone(),
            permission_mode: fork.permission_mode.clone(),
            // `executeForkedSkill` always passes `isAsync: false`
            // (`SkillTool.ts:231`).
            background: false,
        };
        let forked = run_forked_subagent_with_cancel(
            &definition,
            &format!("Execute skill: {}", skill.name),
            &prompt,
            skill.model.clone(),
            &skill.allowed_tools,
            &options,
            runner,
            fork.hooks,
            fork.cancel,
        )?;
        let message = format!(
            "Skill \"{}\" completed (forked execution).\n\nResult:\n{}",
            skill.name, forked.result
        );
        let invocation = SkillInvocation {
            command_name: skill.name.clone(),
            prompt,
            allowed_tools: skill.allowed_tools.clone(),
            model: skill.model.clone(),
            status: SkillStatus::Forked,
            base_dir: skill.base_dir.clone(),
            agent_id: Some(forked.agent_id),
            result: Some(forked.result),
        };
        return Ok(SkillOutcome {
            invocation,
            message,
        });
    }
    let invocation = SkillInvocation {
        command_name: skill.name.clone(),
        prompt,
        allowed_tools: skill.allowed_tools.clone(),
        model: skill.model.clone(),
        status: SkillStatus::Inline,
        base_dir: skill.base_dir.clone(),
        agent_id: None,
        result: None,
    };
    let message = format!("Launching skill: {}", invocation.command_name);
    Ok(SkillOutcome {
        invocation,
        message,
    })
}

/// `prepareForkedCommandContext`'s agent lookup (`forkedAgent.ts:211-221`).
///
/// The requested agent wins; a missing one falls back to `general-purpose`,
/// then to the roster's first entry. An empty roster is legacy's
/// `throw new Error('No agent available for forked execution')`.
fn resolve_forked_agent(
    definitions: &[AgentDefinition],
    skill: &SkillDefinition,
) -> Result<AgentDefinition> {
    let agents = active_agents(definitions);
    let wanted = skill.agent.as_deref().unwrap_or("general-purpose");
    agents
        .iter()
        .find(|agent| agent.agent_type == wanted)
        .or_else(|| {
            agents
                .iter()
                .find(|agent| agent.agent_type == "general-purpose")
        })
        .or_else(|| agents.first())
        .cloned()
        .context("No agent available for forked execution")
}

/// The prompt shown for the Skill tool.
pub fn prompt() -> String {
    SKILL_DESCRIPTION.to_owned()
}

pub(crate) fn definition() -> super::ToolDefinition {
    super::ToolDefinition::new(
        SKILL_TOOL_NAME,
        prompt(),
        json!({
            "type": "object",
            "properties": {
                "skill": {"type": "string", "description": "The skill name. E.g., \"commit\", \"review-pr\", or \"pdf\""},
                "args": {"type": "string", "description": "Optional arguments for the skill"}
            },
            "required": ["skill"],
            "additionalProperties": false
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[derive(Default)]
    struct RecordingRunner {
        grants: std::sync::Mutex<Vec<String>>,
        observed_cancel: std::sync::atomic::AtomicBool,
    }

    impl SubagentRunner for RecordingRunner {
        fn run(
            &self,
            _request: &crate::agents::SubagentRequest,
        ) -> Result<crate::agents::SubagentOutcome> {
            bail!("forked skill bypassed its cancellation-aware runner boundary")
        }

        fn run_with_grants(
            &self,
            _request: &crate::agents::SubagentRequest,
            _granted_tools: &[String],
        ) -> Result<crate::agents::SubagentOutcome> {
            bail!("forked skill bypassed its cancellation-aware runner boundary")
        }

        fn run_with_grants_and_cancel(
            &self,
            _request: &crate::agents::SubagentRequest,
            granted_tools: &[String],
            cancel: &crate::api::CancellationToken,
        ) -> Result<crate::agents::SubagentOutcome> {
            *self
                .grants
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = granted_tools.to_vec();
            self.observed_cancel
                .store(cancel.is_cancelled(), std::sync::atomic::Ordering::SeqCst);
            cancel.cancel();
            bail!("fake child cancelled")
        }
    }

    #[test]
    fn forked_skill_passes_turn_cancellation_without_dropping_grants() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("skills");
        fs::create_dir_all(&root).unwrap();
        write_skill(
            &root,
            "cancelled",
            concat!(
                "---\n",
                "name: cancelled\n",
                "description: test cancellation propagation\n",
                "context: fork\n",
                "allowed-tools: [Read]\n",
                "---\n",
                "Run this forked skill.\n",
            ),
        );
        let mut sources = SkillSources::new(vec![root]);
        let runner = RecordingRunner::default();
        let cancel = crate::api::CancellationToken::new();
        let definitions = [crate::agents::built_in_agents()
            .into_iter()
            .find(|definition| definition.agent_type == "general-purpose")
            .expect("general-purpose test agent")];
        let available_tools = ["Read".to_owned()];
        let context = SkillForkContext {
            runner: Some(&runner),
            cancel: Some(&cancel),
            definitions: Some(&definitions),
            available_tools: &available_tools,
            cwd: temp.path().to_path_buf(),
            parent_session_id: "session-test".to_owned(),
            parent_transcript_path: String::new(),
            permission_mode: None,
            parent_model: None,
            hooks: None,
        };

        let result = execute_with_fork(&mut sources, &json!({"skill": "cancelled"}), &context);

        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("fake child cancelled")
        );
        assert_eq!(
            *runner
                .grants
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ["Read"]
        );
        assert!(
            !runner
                .observed_cancel
                .load(std::sync::atomic::Ordering::SeqCst)
        );
        assert!(cancel.is_cancelled());
    }

    const MAX_SKILL_BYTES: usize = 1024 * 1024;

    fn skill_document(name: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: Description for {name}\n---\n{body}\n")
    }

    fn write_skill(root: &Path, name: &str, document: &str) -> PathBuf {
        let directory = root.join(name);
        fs::create_dir_all(&directory).unwrap();
        let manifest = directory.join("SKILL.md");
        fs::write(&manifest, document).unwrap();
        manifest
    }

    #[test]
    fn workspace_root_rebuild_keeps_explicit_and_plugin_roots_and_session_id() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let explicit = temp.path().join("explicit");
        let plugin = temp.path().join("plugin");
        for root in [&first, &second, &explicit, &plugin] {
            fs::create_dir_all(root).unwrap();
        }
        write_skill(
            &first.join(".codeness").join("skills"),
            "old-workspace-only",
            &skill_document("old-workspace-only", "Old workspace skill."),
        );
        write_skill(
            &explicit,
            "explicit-skill",
            &skill_document("explicit-skill", "Explicit skill."),
        );
        write_skill(
            &plugin,
            "plugin-skill",
            &skill_document("plugin-skill", "Plugin skill."),
        );
        let second_default = crate::skills::skill_roots_tagged(&second);
        let mut sources = SkillSources::default_for(&first);
        sources.add_dir(explicit.clone());
        sources.add_plugin_dir(plugin.clone());
        sources.set_session_id(Some("session-preserved".to_owned()));
        sources.list().unwrap();
        assert!(sources.loaded.is_some());

        sources.rebuild_for_workspace(&second);

        let mut expected = second_default
            .iter()
            .map(|root| root.path.clone())
            .collect::<Vec<_>>();
        for path in [explicit, plugin] {
            if !expected.contains(&path) {
                expected.push(path);
            }
        }
        assert_eq!(sources.dirs(), expected);
        assert_eq!(sources.session_id.as_deref(), Some("session-preserved"));
        assert!(sources.loaded.is_none());
        assert_eq!(sources.detector.roots(), sources.dirs());
        let discovered = sources.list().unwrap();
        assert!(
            discovered
                .iter()
                .all(|skill| skill.name != "old-workspace-only")
        );
        assert_eq!(
            discovered
                .iter()
                .find(|skill| skill.name == "explicit-skill")
                .and_then(|skill| skill.source),
            None
        );
        assert_eq!(
            discovered
                .iter()
                .find(|skill| skill.name == "plugin-skill")
                .and_then(|skill| skill.source),
            Some(crate::skills::SkillSource::Plugin)
        );
    }

    fn skill_file_bytes(body_size: usize) -> Vec<u8> {
        let header = b"---\nname: boundary\ndescription: size boundary\n---\n";
        let mut bytes = header.to_vec();
        bytes.resize(header.len() + body_size, b'x');
        bytes
    }

    #[test]
    fn discovery_accepts_exact_size_limit_and_skips_one_byte_over() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("skills");
        let skill_dir = root.join("boundary");
        fs::create_dir_all(&skill_dir).unwrap();
        let manifest = skill_dir.join("SKILL.md");
        let header = b"---\nname: boundary\ndescription: size boundary\n---\n";

        fs::write(&manifest, skill_file_bytes(MAX_SKILL_BYTES - header.len())).unwrap();
        let mut sources = SkillSources::new(vec![root]);
        let discovered = sources.discover().unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "boundary");
        assert_eq!(discovered[0].content.len(), MAX_SKILL_BYTES - header.len());

        fs::write(
            &manifest,
            skill_file_bytes(MAX_SKILL_BYTES + 1 - header.len()),
        )
        .unwrap();
        sources.invalidate();
        assert!(sources.discover().unwrap().is_empty());
    }

    #[test]
    fn discovery_reader_rejects_growth_without_reading_beyond_limit_plus_one() {
        #[derive(Default)]
        struct CountingReader {
            bytes_read: u64,
        }

        impl std::io::Read for CountingReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                buffer.fill(b'x');
                self.bytes_read += buffer.len() as u64;
                Ok(buffer.len())
            }
        }

        let mut growing = CountingReader::default();
        let error = read_bounded_discovered_skill(&mut growing, 16).unwrap_err();
        assert!(error.to_string().contains("exceeds 1 MiB"));
        assert_eq!(growing.bytes_read, MAX_DISCOVERED_SKILL_BYTES + 1);

        let mut already_oversized = CountingReader::default();
        let error =
            read_bounded_discovered_skill(&mut already_oversized, MAX_DISCOVERED_SKILL_BYTES + 1)
                .unwrap_err();
        assert!(error.to_string().contains("exceeds 1 MiB"));
        assert_eq!(already_oversized.bytes_read, 0);
    }

    #[test]
    fn document_loader_accepts_exact_size_limit_and_rejects_one_byte_over() {
        let temp = tempfile::tempdir().unwrap();
        let skill_dir = temp.path().join("boundary");
        fs::create_dir_all(&skill_dir).unwrap();
        let manifest = skill_dir.join("SKILL.md");
        let header = b"---\nname: boundary\ndescription: size boundary\n---\n";

        fs::write(&manifest, skill_file_bytes(MAX_SKILL_BYTES - header.len())).unwrap();
        let loaded = crate::skills::load_document_with_provenance(&manifest, None).unwrap();
        assert_eq!(loaded.prompt.len(), MAX_SKILL_BYTES - header.len());

        fs::write(
            &manifest,
            skill_file_bytes(MAX_SKILL_BYTES + 1 - header.len()),
        )
        .unwrap();
        let error = crate::skills::load_document_with_provenance(&manifest, None).unwrap_err();
        assert!(error.to_string().contains("exceeds 1 MiB"));
    }

    #[test]
    fn document_loader_rejects_non_utf8_content_and_non_skill_filename() {
        let temp = tempfile::tempdir().unwrap();
        let skill_dir = temp.path().join("invalid");
        fs::create_dir_all(&skill_dir).unwrap();
        let header = b"---\nname: invalid\ndescription: invalid bytes\n---\n";
        let manifest = skill_dir.join("SKILL.md");
        let mut invalid_utf8 = header.to_vec();
        invalid_utf8.push(0xff);
        fs::write(&manifest, invalid_utf8).unwrap();
        let error = crate::skills::load_document_with_provenance(&manifest, None).unwrap_err();
        assert!(error.to_string().contains("must be UTF-8 text"));

        let other_file = skill_dir.join("README.md");
        fs::write(&other_file, header).unwrap();
        let error = crate::skills::load_document_with_provenance(&other_file, None).unwrap_err();
        assert!(error.to_string().contains("must point to SKILL.md"));
    }

    #[test]
    fn frontmatter_identity_and_expansion_follow_skill_directory() {
        let temp = tempfile::tempdir().unwrap();
        let skill_dir = temp.path().join("triage");
        fs::create_dir_all(&skill_dir).unwrap();
        let manifest = skill_dir.join("SKILL.md");
        let document = concat!(
            "\u{feff}---\r\n",
            "name: Support Triage\r\n",
            "description: Triage one support issue\r\n",
            "allowed-tools: [Read, Grep]\r\n",
            "arguments: [issue, severity, 2]\r\n",
            "context: fork\r\n",
            "agent: plan\r\n",
            "model: haiku\r\n",
            "disable-model-invocation: true\r\n",
            "user-invocable: false\r\n",
            "---\r\n",
            "Triage $issue at severity $1; raw=$ARGUMENTS; files=${CLAUDE_SKILL_DIR}; session=${CLAUDE_SESSION_ID}\r\n",
        );
        let skill = parse_skill(&manifest, document).unwrap();

        assert_eq!(skill.name, "triage");
        assert_eq!(skill.display_name.as_deref(), Some("Support Triage"));
        assert_eq!(skill.description, "Triage one support issue");
        assert_eq!(skill.allowed_tools, ["Read", "Grep"]);
        assert_eq!(skill.argument_names, ["issue", "severity"]);
        assert_eq!(skill.context, SkillContext::Fork);
        assert_eq!(skill.agent.as_deref(), Some("plan"));
        assert_eq!(skill.model.as_deref(), Some("haiku"));
        assert!(skill.disable_model_invocation);
        assert!(!skill.user_invocable);

        let mut sources = SkillSources::new(vec![]);
        sources.set_session_id(Some("session-17".to_owned()));
        let prompt = sources.expand(&skill, Some("network high"));
        assert!(prompt.contains("Triage network at severity high"));
        assert!(prompt.contains("raw=network high"));
        let skill_dir = if cfg!(windows) {
            skill_dir.to_string_lossy().replace('\\', "/")
        } else {
            skill_dir.to_string_lossy().into_owned()
        };
        assert!(prompt.contains(&format!("files={skill_dir}")));
        assert!(prompt.contains("session=session-17"));
    }

    #[test]
    fn discovery_skips_malformed_skills_and_keeps_first_root_for_duplicate_names() {
        let temp = tempfile::tempdir().unwrap();
        let first_root = temp.path().join("managed");
        let second_root = temp.path().join("user");
        fs::create_dir_all(&first_root).unwrap();
        fs::create_dir_all(&second_root).unwrap();
        write_skill(
            &first_root,
            "shared",
            &skill_document("Managed label", "Managed body"),
        );
        write_skill(
            &second_root,
            "shared",
            &skill_document("User label", "User body"),
        );
        let broken_dir = second_root.join("broken");
        fs::create_dir_all(&broken_dir).unwrap();
        fs::write(
            broken_dir.join("SKILL.md"),
            b"---\nname: invalid utf8\n---\n\xff",
        )
        .unwrap();
        write_skill(
            &second_root,
            "unique",
            &skill_document("Unique", "Unique body"),
        );

        let mut sources = SkillSources::new(vec![first_root.clone(), second_root]);
        let start = Instant::now();
        let discovered = sources.discover_at(start).unwrap();

        assert_eq!(
            discovered
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            ["shared", "unique"]
        );
        let shared = sources.resolve("/plugin:shared").unwrap().unwrap();
        assert_eq!(shared.base_dir, first_root.join("shared"));
        assert_eq!(shared.display_name.as_deref(), Some("Managed label"));
        assert_eq!(shared.content, "Managed body\n");
    }

    #[test]
    fn a_settled_manifest_change_invalidates_the_discovery_cache() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("skills");
        fs::create_dir_all(&root).unwrap();
        let manifest = write_skill(&root, "refreshable", &skill_document("First", "Before"));

        let mut sources = SkillSources::new(vec![root]);
        sources
            .detector
            .reset_for_testing(Some(crate::skills::SkillWatchTimings {
                poll_interval: Duration::ZERO,
                reload_debounce: Duration::ZERO,
            }));
        let start = Instant::now();
        let initial = sources.discover_at(start).unwrap();
        assert_eq!(initial[0].content, "Before\n");

        fs::write(&manifest, skill_document("Updated", "After a longer edit")).unwrap();
        let refreshed = sources
            .discover_at(start + Duration::from_millis(1))
            .unwrap();
        assert_eq!(refreshed.len(), 1);
        assert_eq!(refreshed[0].display_name.as_deref(), Some("Updated"));
        assert_eq!(refreshed[0].content, "After a longer edit\n");
    }

    #[test]
    fn tagged_discovery_rejects_skill_directory_symlinks_outside_the_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("skills");
        let external_root = temp.path().join("external");
        fs::create_dir_all(&root).unwrap();
        let external_skill = write_skill(
            &external_root,
            "escaped",
            &skill_document("Escaped", "This skill is outside the configured root."),
        )
        .parent()
        .unwrap()
        .to_path_buf();
        let link = root.join("escaped");
        let link_result = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&external_skill, &link)
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(&external_skill, &link)
            }
            #[cfg(not(any(unix, windows)))]
            {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "directory symlinks are unsupported on this platform",
                ))
            }
        };
        if let Err(error) = link_result {
            #[cfg(windows)]
            if error.kind() == std::io::ErrorKind::PermissionDenied
                || error.raw_os_error() == Some(1314)
            {
                return;
            }
            panic!("could not create test skill directory symlink: {error}");
        }

        let roots = [crate::skills::SkillRoot {
            path: root,
            provenance: Some(crate::skills::SkillProvenance {
                loaded_from: crate::skills::SkillLoadedFrom::Skills,
                source: crate::skills::SkillSource::UserSettings,
            }),
        }];
        let discovered = crate::skills::discover_tagged(&roots);

        assert!(
            discovered
                .iter()
                .all(|skill| skill.metadata.name != "escaped"),
            "tagged discovery must not follow a skill directory symlink outside its root"
        );
    }
}
