//! Section ordering and text from `src/constants/prompts.ts`.
//! Text assets are measured by `tests/system_prompt_oracle.ts`, not paraphrased.
//!
//! The legacy file's public surface is carried here under the same names in
//! snake case where Rust convention requires it. `compute_env_info`,
//! `compute_simple_env_info` and `get_uname_sr` delegate to
//! [`crate::prompt_environment`], which owns the input-capture split that
//! legacy keeps inside the async functions; the text itself is unchanged.

use std::{collections::HashSet, sync::LazyLock};

use serde_json::Value;

use crate::{output_styles::OutputStyle, prompt_environment::PromptEnvironmentInput};

/// `CLAUDE_CODE_DOCS_MAP_URL` from `src/constants/prompts.ts:102`.
///
/// `agents.rs` carries its own private copy for the guide agent. That module is
/// outside this lane's file scope, so the duplicate is recorded as a residual
/// rather than rewritten here.
#[allow(dead_code)]
pub const CLAUDE_CODE_DOCS_MAP_URL: &str =
    "https://code.claude.com/docs/en/claude_code_docs_map.md";

/// Boundary marker separating static (cross-org cacheable) content from dynamic
/// content. Everything before it can use `scope: 'global'`; everything after is
/// user/session-specific.
///
/// WARNING: Do not remove or reorder without updating the cache split in
/// `src/utils/api.ts` (`splitSysPromptPrefix`) and
/// `src/services/api/claude.ts` (`buildSystemPromptBlocks`).
pub const SYSTEM_PROMPT_DYNAMIC_BOUNDARY: &str = "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__";

/// Fallback system prompt for a subagent whose definition fails to resolve
/// (`src/constants/prompts.ts:758`).
#[allow(dead_code)]
pub const DEFAULT_AGENT_PROMPT: &str = "You are an agent for Claude Code, Anthropic's official CLI for Claude. Given the user's message, you should use the tools available to complete the task. Complete the task fully\u{2014}don't gold-plate, but don't leave it half-done. When you complete the task, respond with a concise report covering what was done and any key findings \u{2014} the caller will relay this to the user, so it only needs the essentials.";

/// Notes appended to every subagent prompt by
/// `enhanceSystemPromptWithEnvDetails` (`src/constants/prompts.ts:766`).
pub const ENHANCE_SYSTEM_PROMPT_NOTES: &str = "Notes:\n- Agent threads always have their cwd reset between bash calls, as a result please only use absolute file paths.\n- In your final response, share file paths (always absolute, never relative) that are relevant to the task. Include code snippets only when the exact text is load-bearing (e.g., a bug you found, a function signature the caller asked for) \u{2014} do not recap code you merely read.\n- For clear communication with the user the assistant MUST avoid using emojis.\n- Do not use a colon before tool calls. Text like \"Let me read the file:\" followed by a read tool call should just be \"Let me read the file.\" with a period.";

static SOURCE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("prompts/source_sections.json"))
        .expect("checked-in system prompt text must be valid JSON")
});

fn text(name: &str) -> String {
    SOURCE["assets"][name]
        .as_str()
        .expect("checked-in system prompt section must exist")
        .to_owned()
}

#[derive(Clone, Debug)]
pub struct PromptInput {
    pub bare: bool,
    /// Chat, Responses and Gemini receive the identity of the local client.
    pub compatible_provider: bool,
    pub cwd: String,
    pub date: String,
    pub internal_user: bool,
    /// `isUndercover()`: internal builds suppress all model-name references.
    pub undercover: bool,
    pub interactive: bool,
    pub tools: HashSet<String>,
    /// Tools the request advertises only after `ToolSearch` loads them.
    pub deferred_tools: HashSet<String>,
    pub has_skills: bool,
    pub repl: bool,
    pub embedded_search: bool,
    pub fork: bool,
    /// `isToolSearchEnabledOptimistic()` for this request.
    ///
    /// `None` keeps the caller-compatible inference from the advertised set
    /// (`tools.contains("ToolSearch")`), which is what a hand-built prompt and
    /// the source oracle mean. Production should pass `Some(registry
    /// .search_enabled)`: the tool table contains `ToolSearch` even when the
    /// request filter removes it (a third-party base URL without
    /// `ENABLE_TOOL_SEARCH`, or a model without tool-search support), and the
    /// prompt must describe the request that will actually be sent. Passing the
    /// raw table was what emitted "load it with ToolSearch" next to no
    /// `ToolSearch` tool, and suppressed the task-tool guidance for deferred
    /// task tools that the disabled path advertises directly.
    pub tool_search_enabled: Option<bool>,
    /// `areExplorePlanAgentsEnabled()`. Legacy reads this build-time gate inside
    /// `getSystemPrompt`; the Rust capture passes it as input, so the production
    /// seam is [`Default`]. It must follow
    /// [`crate::agents::BUILTIN_EXPLORE_PLAN_AGENTS_ENABLED`], or the prompt tells
    /// the model it has `Explore`/`Plan` agents in the Agent roster while omitting
    /// the session guidance that says when to delegate to them.
    pub explore: bool,
    pub global_cache: bool,
    pub environment: String,
    pub language: Option<String>,
    pub output_style: Option<OutputStyle>,
    pub memory: Option<String>,
    pub ant_suffix: Option<String>,
    pub scratchpad: Option<String>,
    pub mcp_delta: bool,
}

impl Default for PromptInput {
    fn default() -> Self {
        Self {
            bare: false,
            compatible_provider: false,
            cwd: String::new(),
            date: String::new(),
            internal_user: false,
            undercover: false,
            interactive: false,
            tools: HashSet::new(),
            deferred_tools: HashSet::new(),
            has_skills: false,
            repl: false,
            embedded_search: false,
            fork: false,
            tool_search_enabled: None,
            // The production capture builds its input with
            // `..PromptInput::default()` (`main.rs::capture_default_prompt`), so
            // this is where the legacy in-function gate belongs. Leaving it false
            // silently dropped the Explore/Plan delegation bullets from every
            // request even though both agents are advertised.
            explore: crate::agents::BUILTIN_EXPLORE_PLAN_AGENTS_ENABLED,
            global_cache: false,
            environment: String::new(),
            language: None,
            output_style: None,
            memory: None,
            ant_suffix: None,
            scratchpad: None,
            mcp_delta: false,
        }
    }
}

impl PromptInput {
    /// Whether this request advertises `ToolSearch` and defers tool schemas.
    pub fn tool_search_active(&self) -> bool {
        self.tool_search_enabled
            .unwrap_or_else(|| self.tools.contains("ToolSearch"))
    }
}

/// A `prependBullets` item: a plain string becomes `" - item"`, while an array
/// becomes one `"  - subitem"` line per entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptBullet {
    Text(String),
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Subitems(Vec<String>),
}

/// `prependBullets` from `src/constants/prompts.ts:167`.
pub fn prepend_bullets(items: &[PromptBullet]) -> Vec<String> {
    let mut lines = Vec::new();
    for item in items {
        match item {
            PromptBullet::Text(text) => lines.push(format!(" - {text}")),
            PromptBullet::Subitems(subitems) => {
                lines.extend(subitems.iter().map(|subitem| format!("  - {subitem}")));
            }
        }
    }
    lines
}

fn bullets(items: impl IntoIterator<Item = String>) -> Vec<PromptBullet> {
    items.into_iter().map(PromptBullet::Text).collect()
}

/// `getSimpleIntroSection`.
pub fn simple_intro_section(output_style: Option<&OutputStyle>) -> String {
    text(if output_style.is_some() {
        "intro_style"
    } else {
        "intro"
    })
}

/// `getSimpleSystemSection`.
pub fn simple_system_section() -> String {
    text("system")
}

/// `getSimpleDoingTasksSection`; the `ant` asset additionally carries the
/// internal-only comment-policy, assertiveness and `/issue` bullets. The
/// verify-before-completion and truthful-reporting bullets are public in
/// both variants (see the `doing` asset in source_sections.json).
pub fn simple_doing_tasks_section(internal_user: bool) -> String {
    text(if internal_user { "doing_ant" } else { "doing" })
}

const ARTIFACT_GUIDANCE: &str = "When creating a file for someone to use, implement the behavior they will experience. For visual or interactive work, make the subject recognizable and the interactions work in the delivered file. When parts move together, derive their positions from a common state or geometry so their relationships hold throughout the motion. Follow the user's format, scope, and limits on tools or verification.";

/// `getActionsSection`.
pub fn actions_section() -> String {
    text("actions")
}

/// `getUsingYourToolsSection`: REPL mode hides the dedicated-tool guidance and
/// an empty REPL-without-task-tool section stays empty, exactly as legacy.
pub fn using_your_tools_section(input: &PromptInput) -> String {
    let search = input.tool_search_active();
    let directly_available =
        |name: &str| input.tools.contains(name) && !(search && input.deferred_tools.contains(name));
    let task = if directly_available("TaskCreate") {
        "TaskCreate"
    } else if directly_available("TodoWrite") {
        "TodoWrite"
    } else {
        "none"
    };
    text(&format!(
        "tools_{}_{}_{task}",
        u8::from(input.embedded_search),
        u8::from(input.repl)
    ))
}

/// `getAgentToolSection`.
pub fn agent_tool_section(fork: bool) -> String {
    text(if fork {
        "session_fork"
    } else {
        "session_agent"
    })
}

/// `getSessionSpecificGuidanceSection`; returns `None` when no bullet applies.
pub fn session_specific_guidance_section(input: &PromptInput) -> Option<String> {
    let has_agent_tool = input.tools.contains("Agent");
    let _search_tools = if input.embedded_search {
        "`find` or `grep` via the Bash tool"
    } else {
        "the Glob or Grep"
    };

    let mut items = Vec::new();
    if input.tools.contains("AskUserQuestion") {
        items.push(text("session_ask"));
    }
    if input.interactive {
        items.push(text("session_interactive"));
    }
    if has_agent_tool {
        items.push(agent_tool_section(input.fork));
        if input.explore && !input.fork {
            let suffix = u8::from(input.embedded_search);
            items.push(text(&format!("session_search_{suffix}")));
            items.push(text(&format!("session_explore_{suffix}")));
        }
    }
    if input.has_skills && input.tools.contains("Skill") {
        items.push(text("session_skills"));
    }
    if input.tool_search_active() {
        let deferred: Vec<&str> = ["TaskCreate", "TaskUpdate", "TodoWrite"]
            .into_iter()
            .filter(|name| input.tools.contains(*name) && input.deferred_tools.contains(*name))
            .collect();
        if !deferred.is_empty() {
            let names = deferred
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            items.push(format!(
                "The {names} tool schemas are deferred. Before using them for multi-step work, load the needed tool with ToolSearch (for example, query \"select:{}\"); do not call a deferred task tool before it is loaded.",
                deferred[0]
            ));
        }
    }
    if items.is_empty() {
        return None;
    }
    Some(format!(
        "# Session-specific guidance\n{}",
        prepend_bullets(&bullets(items)).join("\n")
    ))
}

/// `getSimpleToneAndStyleSection`.
pub fn tone_and_style_section(internal_user: bool) -> String {
    text(if internal_user { "tone_ant" } else { "tone" })
}

/// `getOutputEfficiencySection`; internal builds get the longer
/// "Communicating with the user" chapter.
pub fn output_efficiency_section(internal_user: bool) -> String {
    text(if internal_user {
        "efficiency_ant"
    } else {
        "efficiency"
    })
}

/// `getLanguageSection`.
pub fn language_section(language: Option<&str>) -> Option<String> {
    let language = language.filter(|value| !value.is_empty())?;
    Some(format!(
        "# Language\nAlways respond in {language}. Use {language} for all explanations, comments, and communications with the user. Technical terms and code identifiers should remain in their original form."
    ))
}

/// `getOutputStyleSection`.
pub fn output_style_section(style: Option<&OutputStyle>) -> Option<String> {
    style.map(|style| format!("# Output Style: {}\n{}", style.name, style.prompt))
}

/// `getMcpInstructions`. `delta` is legacy's `isMcpInstructionsDeltaEnabled()`:
/// instructions travel as persisted attachments instead of this section.
pub fn mcp_instructions_section(mcp: &[(String, String)], delta: bool) -> Option<String> {
    if delta {
        return None;
    }
    let instructions = mcp
        .iter()
        .filter(|(_, instruction)| !instruction.is_empty())
        .map(|(name, instruction)| format!("## {name}\n{instruction}"))
        .collect::<Vec<_>>();
    if instructions.is_empty() {
        return None;
    }
    Some(format!(
        "# MCP Server Instructions\n\nThe following MCP servers have provided instructions for how to use their tools and resources:\n\n{}",
        instructions.join("\n\n")
    ))
}

/// `getScratchpadInstructions`. The production gate is the GrowthBook flag
/// `tengu_scratch` (`src/utils/permissions/filesystem.ts:298`), which this build
/// has no cached evaluator for; [`PromptInput::scratchpad`] is the caller seam.
pub fn get_scratchpad_instructions(enabled: bool, directory: &str) -> Option<String> {
    enabled.then(|| text("scratchpad").replace("__DOGE_SCRATCHPAD_PATH__", directory))
}

/// `getAntModelOverrideSection`: internal builds only, never undercover, and an
/// empty suffix is falsy in the source (`|| null`).
pub fn ant_model_override_section(
    internal_user: bool,
    undercover: bool,
    suffix: Option<&str>,
) -> Option<String> {
    if !internal_user || undercover {
        return None;
    }
    suffix
        .filter(|suffix| !suffix.is_empty())
        .map(str::to_owned)
}

/// `getDiscoverSkillsGuidance`. `enabled` is the build-time
/// `EXPERIMENTAL_SKILL_SEARCH` flag, which is false in this external build; the
/// tool name is supplied by the caller when that gate is on.
#[allow(dead_code)]
pub fn discover_skills_guidance(enabled: bool, tool_name: Option<&str>) -> Option<String> {
    if !enabled {
        return None;
    }
    let tool_name = tool_name?;
    Some(format!(
        "Relevant skills are automatically surfaced each turn as \"Skills relevant to your task:\" reminders. If you're about to do something those don't cover \u{2014} a mid-task pivot, an unusual workflow, a multi-step plan \u{2014} call {tool_name} with a specific description of what you're doing. Skills already visible or loaded are filtered automatically. Skip this if the surfaced skills already cover your next action."
    ))
}

/// `SUMMARIZE_TOOL_RESULTS_SECTION`.
pub fn summarize_tool_results_section() -> String {
    text("summarize")
}

/// The ant-only numeric length anchors from `getSystemPrompt`'s dynamic list.
pub fn numeric_length_anchors_section() -> &'static str {
    "Length limits: keep text between tool calls to \u{2264}25 words. Keep final responses to \u{2264}100 words unless the task requires more detail."
}

/// `computeEnvInfo`, for subagent prompts. Legacy captures the environment
/// inside the async function; this port captures it through
/// [`PromptEnvironmentInput`] and keeps the exact text.
pub fn compute_env_info(input: &PromptEnvironmentInput) -> String {
    crate::prompt_environment::compute_env_info(input)
}

/// `computeSimpleEnvInfo`, the main-session environment section.
#[allow(dead_code)]
pub fn compute_simple_env_info(input: &PromptEnvironmentInput) -> String {
    crate::prompt_environment::compute_simple_env_info(input)
}

/// `getUnameSR`.
#[allow(dead_code)]
pub fn get_uname_sr(input: &PromptEnvironmentInput) -> String {
    crate::prompt_environment::get_uname_sr(input)
}

/// `enhanceSystemPromptWithEnvDetails`: append the agent notes, the optional
/// DiscoverSkills framing and the environment block.
///
/// Legacy decides the DiscoverSkills arm from the build feature plus the
/// enabled-tool set; the caller passes the already-gated guidance here.
pub fn enhance_system_prompt_with_env_details(
    existing_system_prompt: &[String],
    environment: &PromptEnvironmentInput,
    discover_skills_guidance: Option<&str>,
) -> Vec<String> {
    let mut result = existing_system_prompt.to_vec();
    result.push(ENHANCE_SYSTEM_PROMPT_NOTES.to_owned());
    if let Some(guidance) = discover_skills_guidance {
        result.push(guidance.to_owned());
    }
    result.push(compute_env_info(environment));
    result
}

/// The subagent prompt assembly legacy performs before its first model call:
/// the agent body, the cross-agent operating notes, and the captured
/// environment. The notes and environment are both load-bearing: without the
/// working directory a child guesses relative paths, and without the note that
/// its cwd resets between shell calls it treats a relative path as stable.
pub fn enhance_subagent_system_prompt(
    system_prompt: &str,
    environment: &PromptEnvironmentInput,
) -> String {
    enhance_subagent_system_prompt_with_instructions(system_prompt, environment, None)
}

/// [`enhance_subagent_system_prompt`] with the project instructions the child
/// definition did not opt out of (`omitClaudeMd`).
///
/// Legacy assembles a child prompt as `agent prompt + CLAUDE.md` and then runs
/// `enhanceSystemPromptWithEnvDetails` over it, which appends the operating
/// notes and the captured environment. Explore/Plan set `omitClaudeMd`, so they
/// pass `None`; every other agent passes the rendered memory files. Without
/// this the child starts with the agent body only and never learns the project
/// rules the parent conversation already loaded.
pub fn enhance_subagent_system_prompt_with_instructions(
    system_prompt: &str,
    environment: &PromptEnvironmentInput,
    instructions: Option<&str>,
) -> String {
    let mut existing = vec![system_prompt.to_owned()];
    if let Some(instructions) = instructions.filter(|text| !text.trim().is_empty()) {
        existing.push(instructions.to_owned());
    }
    enhance_system_prompt_with_env_details(&existing, environment, None).join("\n\n")
}

/// `getSystemPrompt`'s section assembly. The legacy name is kept for parity;
/// [`sections`] is the live alias used by the session registry.
pub fn get_system_prompt(input: &PromptInput, mcp: &[(String, String)]) -> Vec<String> {
    if input.bare {
        let identity = if input.compatible_provider {
            CODENESS_IDENTITY
        } else {
            cli_sysprompt_prefix(true, false)
        };
        return vec![format!(
            "{identity}\n\nCWD: {}\nDate: {}",
            input.cwd, input.date
        )];
    }

    let mut result = Vec::new();
    if input.compatible_provider {
        result.push(CODENESS_IDENTITY.to_owned());
    }
    result.push(simple_intro_section(input.output_style.as_ref()));
    result.push(simple_system_section());
    if input
        .output_style
        .as_ref()
        .is_none_or(|style| style.keep_coding_instructions)
    {
        let mut tasks = simple_doing_tasks_section(input.internal_user);
        if input.compatible_provider {
            tasks = tasks
                .replace(
                    "Get help with using Claude Code",
                    "Get help with using CodeNess",
                )
                .replace(
                    "https://github.com/anthropics/claude-code/issues",
                    "https://github.com/amgsense626-dev/codeness/issues",
                );
        }
        if input.tools.contains("Write") || input.tools.contains("Edit") {
            tasks.push_str("\n - ");
            tasks.push_str(ARTIFACT_GUIDANCE);
        }
        result.push(tasks);
    }
    result.push(actions_section());
    result.push(using_your_tools_section(input));
    result.push(tone_and_style_section(input.internal_user));
    result.push(output_efficiency_section(input.internal_user));
    if input.global_cache {
        result.push(SYSTEM_PROMPT_DYNAMIC_BOUNDARY.into());
    }
    if let Some(guidance) = session_specific_guidance_section(input) {
        result.push(guidance);
    }
    if let Some(memory) = &input.memory {
        result.push(memory.clone());
    }
    if let Some(suffix) = ant_model_override_section(
        input.internal_user,
        input.undercover,
        input.ant_suffix.as_deref(),
    ) {
        result.push(suffix);
    }
    result.push(input.environment.clone());
    if let Some(language) = language_section(input.language.as_deref()) {
        result.push(language);
    }
    if let Some(style) = output_style_section(input.output_style.as_ref()) {
        result.push(style);
    }
    if let Some(instructions) = mcp_instructions_section(mcp, input.mcp_delta) {
        result.push(instructions);
    }
    if let Some(path) = &input.scratchpad {
        if let Some(section) = get_scratchpad_instructions(true, path) {
            result.push(section);
        }
    }
    result.push(summarize_tool_results_section());
    if input.internal_user {
        result.push(numeric_length_anchors_section().into());
    }
    result
}

/// The live entry point used by the registry and `--dump-system-prompt`.
pub fn sections(input: &PromptInput, mcp: &[(String, String)]) -> Vec<String> {
    get_system_prompt(input, mcp)
}

/// The boundary is cache metadata, never model-facing content. Default
/// transport joins nonempty sections with two newlines; dump uses one newline.
pub fn wire_text(sections: &[String], append: Option<&str>) -> String {
    sections
        .iter()
        .map(String::as_str)
        .chain(append)
        .filter(|section| !section.is_empty() && *section != SYSTEM_PROMPT_DYNAMIC_BOUNDARY)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `getCLISyspromptPrefix` (`src/constants/system.ts:30-44`).
///
/// The prefix is a STANDALONE element of legacy's `SystemPrompt` array: the
/// attribution header and it are prepended in `claude.ts:1364-1378`, before any
/// section and before the dynamic boundary, and `splitSysPromptPrefix`
/// recognises it by full equality. Interactive sessions get the CLI line;
/// non-interactive (`-p`/SDK) sessions get the Agent SDK line, with the preset
/// variant when an append prompt is present. The `vertex` arm
/// (`DEFAULT_PREFIX` unconditionally) needs provider knowledge this module does
/// not have; callers on the cloud wires keep the SDK spelling.
pub fn cli_sysprompt_prefix(interactive: bool, has_append: bool) -> &'static str {
    if interactive {
        "You are Claude Code, Anthropic's official CLI for Claude."
    } else if has_append {
        "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK."
    } else {
        "You are a Claude agent, built on Anthropic's Claude Agent SDK."
    }
}

const CODENESS_IDENTITY: &str = "You are the coding agent in CodeNess, a terminal client connected to the user's selected model.";

/// [`wire_text`] for the RICH transport: keeps the dynamic boundary marker as
/// its own element so the adapter can recover legacy's static/dynamic cache
/// split (`api::expand_system_prompt_text`). The marker is metadata, so only
/// the adapter may see it; `wire_text` remains the model-facing join.
pub fn wire_text_with_boundary(sections: &[String], append: Option<&str>) -> String {
    sections
        .iter()
        .map(String::as_str)
        .chain(append)
        .filter(|section| !section.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::prompt_environment::{PromptModelInfo, PromptOsInfo};

    static CASES: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(include_str!("prompts/source_cases.json"))
            .expect("development system prompt cases must be valid JSON")
    });

    fn fixture_input() -> PromptInput {
        PromptInput {
            cwd: "/fixture/project".into(),
            date: "2026-10-12".into(),
            environment: "# Environment\n - Primary working directory: /fixture/project".into(),
            ..PromptInput::default()
        }
    }

    #[test]
    fn artifact_guidance_follows_write_tools_and_the_selected_output_style() {
        let mut input = fixture_input();
        input.compatible_provider = true;
        let prompt = |input: &PromptInput| wire_text(&get_system_prompt(input, &[]), None);
        input.tools.insert("Read".into());
        assert!(!prompt(&input).contains(ARTIFACT_GUIDANCE));
        for tool in ["Write", "Edit"] {
            input.tools.insert(tool.into());
            let rendered = prompt(&input);
            assert_eq!(rendered.matches(ARTIFACT_GUIDANCE).count(), 1);
            assert!(rendered.contains("https://github.com/amgsense626-dev/codeness/issues"));
            input.tools.remove(tool);
        }
        input.tools.insert("Write".into());
        input.output_style = Some(OutputStyle {
            name: "Custom".into(),
            prompt: "Use the supplied format.".into(),
            keep_coding_instructions: false,
        });
        assert!(!prompt(&input).contains(ARTIFACT_GUIDANCE));
        input.output_style = None;
        input.bare = true;
        assert!(!prompt(&input).contains(ARTIFACT_GUIDANCE));
    }

    fn environment() -> PromptEnvironmentInput {
        PromptEnvironmentInput {
            cwd: "/fixture/project".into(),
            additional_working_directories: Vec::new(),
            is_git: true,
            is_worktree: false,
            git_branch: None,
            git_status_summary: None,
            platform: "linux".into(),
            shell: Some("/bin/bash".into()),
            os: PromptOsInfo {
                type_name: "Linux".into(),
                version: String::new(),
                release: "6.6.4".into(),
            },
            model_id: "claude-sonnet-4-6".into(),
            model: PromptModelInfo::default(),
        }
    }

    fn prefixed(result: &[String]) -> Vec<&str> {
        result
            .iter()
            .map(|section| section.trim_start().lines().next().unwrap_or("").trim())
            .collect()
    }

    fn wire_sha256(name: &str) -> String {
        let case = CASES
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == name)
            .unwrap();
        let mut input = fixture_input();
        let values = &case["input"];
        input.bare = values["simple"].as_bool().unwrap();
        input.internal_user = values["ant"].as_bool().unwrap();
        input.interactive = values["interactive"].as_bool().unwrap();
        input.tools = values["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool.as_str().unwrap().to_owned())
            .collect();
        input.has_skills = values["skills"].as_bool().unwrap();
        input.repl = values["repl"].as_bool().unwrap();
        input.embedded_search = values["embedded"].as_bool().unwrap();
        input.fork = values["fork"].as_bool().unwrap();
        input.explore = values["explore"].as_bool().unwrap();
        input.global_cache = values["boundary"].as_bool().unwrap();
        input.language = values["language"].as_str().map(str::to_owned);
        input.output_style = values["outputStyle"].as_object().map(|style| OutputStyle {
            name: style["name"].as_str().unwrap().into(),
            prompt: style["prompt"].as_str().unwrap().into(),
            keep_coding_instructions: style
                .get("keepCodingInstructions")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
        input.memory = values["memory"].as_str().map(str::to_owned);
        input.scratchpad = values["scratchpad"].as_str().map(str::to_owned);
        input.mcp_delta = values["mcpDelta"].as_bool().unwrap();
        let mcp = values["mcp"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|server| server["type"] == "connected")
            .map(|server| {
                (
                    server["name"].as_str().unwrap().to_owned(),
                    server["instructions"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<Vec<_>>();
        let wire = wire_text(&get_system_prompt(&input, &mcp), None);
        let digest = Sha256::digest(wire.as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn complete_sections_match_actual_source_oracle() {
        for case in CASES.as_array().unwrap() {
            let fixture = &case["input"];
            let input = PromptInput {
                bare: fixture["simple"].as_bool().unwrap(),
                cwd: "/fixture/project".into(),
                date: "2026-10-12".into(),
                internal_user: fixture["ant"].as_bool().unwrap(),
                interactive: fixture["interactive"].as_bool().unwrap(),
                tools: fixture["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tool| tool.as_str().unwrap().to_owned())
                    .collect(),
                has_skills: fixture["skills"].as_bool().unwrap(),
                repl: fixture["repl"].as_bool().unwrap(),
                embedded_search: fixture["embedded"].as_bool().unwrap(),
                fork: fixture["fork"].as_bool().unwrap(),
                explore: fixture["explore"].as_bool().unwrap(),
                global_cache: fixture["boundary"].as_bool().unwrap(),
                environment: "# Environment\n - Primary working directory: /fixture/project".into(),
                language: fixture["language"].as_str().map(str::to_owned),
                output_style: fixture["outputStyle"].as_object().map(|style| OutputStyle {
                    name: style["name"].as_str().unwrap().into(),
                    prompt: style["prompt"].as_str().unwrap().into(),
                    keep_coding_instructions: style
                        .get("keepCodingInstructions")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }),
                memory: fixture["memory"].as_str().map(str::to_owned),
                scratchpad: fixture["scratchpad"].as_str().map(str::to_owned),
                mcp_delta: fixture["mcpDelta"].as_bool().unwrap(),
                ..PromptInput::default()
            };
            let mcp = fixture["mcp"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|server| server["type"] == "connected")
                .map(|server| {
                    (
                        server["name"].as_str().unwrap().to_owned(),
                        server["instructions"].as_str().unwrap().to_owned(),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                serde_json::json!(sections(&input, &mcp)),
                case["sections"],
                "{}",
                case["name"]
            );
        }
    }

    /// Byte-level pins for the assembled wire text. The digests are the source
    /// oracle's 12 cases after `wire_text` removes empty and boundary sections;
    /// the section-array oracle above cannot catch a join/filter regression.
    #[test]
    fn legacy_wire_hashes_match_captured_source_cases() {
        for (name, expected) in [
            (
                "normal",
                "33b84f98af5bfec9601ca2807ea1db3809b45076d037921e17239ff3fc255d3c",
            ),
            (
                "all-session-guidance",
                "04cc87672e2cd2898440b49f21c2c27f0df66dcd2dfdcdedf47448f22650c9af",
            ),
            (
                "no-tools",
                "52e9370a65176b99195ad68c4fbcbf72f7eadc3285e2607d6fed2b632efa7742",
            ),
            (
                "bare",
                "b71ec81d4ed466faedb44449e841ff5ad9c7e0f1150779ec899f9ac8d49ce502",
            ),
            (
                "noncoding-style",
                "efecad83f7f26de1a16250e92779782333afcbe0241eb7b95e3531f708d84112",
            ),
            (
                "coding-style",
                "4d0fd67c79dfbdb3e757bb030734bf946469058082433f4ca5e25836b566012f",
            ),
            (
                "memory-scratchpad-mcp",
                "79740e539fa5fdb911a07180551c5554a0069dcf0a6604ce440b356ddc992a89",
            ),
            (
                "mcp-delta",
                "52e9370a65176b99195ad68c4fbcbf72f7eadc3285e2607d6fed2b632efa7742",
            ),
            (
                "repl",
                "6706ebf92b5c52328046bd01e03d07b753cab18089281a0303e3061de789e15b",
            ),
            (
                "embedded",
                "dfde79481ca5c815fd8675823930dcdc208ff103f3a87ea6c16139655cca3058",
            ),
            (
                "fork",
                "482f0d14326ecf3767146c120342045d5f471fb8621594f8da0bacdc2742f47d",
            ),
            (
                "ant",
                "ef8b037d1ada425aae19b91e3070b1d198a1ca0662650b30605abb3bc4a11e9b",
            ),
        ] {
            assert_eq!(wire_sha256(name), expected, "{name}");
        }
    }

    #[test]
    fn section_order_and_dynamic_boundary_position_match_source() {
        let mut input = PromptInput {
            internal_user: true,
            interactive: true,
            tools: HashSet::from([
                "TaskCreate".into(),
                "AskUserQuestion".into(),
                "Skill".into(),
                "Agent".into(),
            ]),
            has_skills: true,
            explore: true,
            global_cache: true,
            language: Some("French".into()),
            output_style: Some(OutputStyle {
                name: "Fixture".into(),
                prompt: "Explain.".into(),
                keep_coding_instructions: true,
            }),
            memory: Some("# auto memory\nfixture".into()),
            ant_suffix: Some("ANT-SUFFIX".into()),
            scratchpad: Some("/fixture/scratchpad".into()),
            ..fixture_input()
        };
        let result = get_system_prompt(
            &input,
            &[
                ("alpha".into(), "First.".into()),
                ("gamma".into(), "Third.".into()),
            ],
        );
        let prefixes = prefixed(&result);
        assert!(
            prefixes[0].starts_with(
                "You are an interactive agent that helps users according to your \"Output Style\""
            ),
            "{}",
            prefixes[0]
        );
        assert_eq!(
            &prefixes[1..],
            vec![
                "# System",
                "# Doing tasks",
                "# Executing actions with care",
                "# Using your tools",
                "# Tone and style",
                "# Communicating with the user",
                SYSTEM_PROMPT_DYNAMIC_BOUNDARY,
                "# Session-specific guidance",
                "# auto memory",
                "ANT-SUFFIX",
                "# Environment",
                "# Language",
                "# Output Style: Fixture",
                "# MCP Server Instructions",
                "# Scratchpad Directory",
                "When working with tool results, write down any important information you might need later in your response, as the original tool result may be cleared later.",
                "Length limits: keep text between tool calls to \u{2264}25 words. Keep final responses to \u{2264}100 words unless the task requires more detail.",
            ]
        );
        let boundary = result
            .iter()
            .position(|section| section == SYSTEM_PROMPT_DYNAMIC_BOUNDARY)
            .unwrap();
        assert_eq!(boundary, 7);
        assert!(
            result[..boundary]
                .iter()
                .all(|section| !section.starts_with("# Session-specific guidance"))
        );

        // The fully-populated dynamic tail must not survive a boundary-off
        // build, and the boundary itself is cache metadata.
        input.global_cache = false;
        let without_boundary = get_system_prompt(&input, &[]);
        assert!(
            !without_boundary
                .iter()
                .any(|section| section == SYSTEM_PROMPT_DYNAMIC_BOUNDARY)
        );
        assert!(wire_text(&without_boundary, None).contains("# Session-specific guidance"));
    }

    #[test]
    fn dynamic_boundary_is_filtered_from_the_wire_for_every_case() {
        for case in CASES.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let input = PromptInput {
                bare: case["input"]["simple"].as_bool().unwrap(),
                global_cache: case["input"]["boundary"].as_bool().unwrap(),
                ..fixture_input()
            };
            let sections = get_system_prompt(&input, &[]);
            let wire = wire_text(&sections, Some("append"));
            assert!(
                !wire.contains(SYSTEM_PROMPT_DYNAMIC_BOUNDARY),
                "{name} leaked the boundary"
            );
            assert!(wire.ends_with("append"), "{name}");
            if input.bare {
                assert_eq!(sections.len(), 1);
            }
        }
    }

    #[test]
    fn memory_skill_agent_and_scratchpad_injections_follow_source_order() {
        let input = PromptInput {
            tools: HashSet::from(["AskUserQuestion".into(), "Skill".into(), "Agent".into()]),
            has_skills: true,
            interactive: true,
            explore: true,
            memory: Some("# memory\nfixture".into()),
            scratchpad: Some("/fixture/scratchpad".into()),
            ..fixture_input()
        };
        let result = get_system_prompt(&input, &[("alpha".into(), "First.".into())]);
        let guidance = result
            .iter()
            .find(|section| section.starts_with("# Session-specific guidance"))
            .unwrap();
        for bullet in [
            " - If you do not understand why the user has denied a tool call, use the AskUserQuestion to ask them.",
            " - If you need the user to run a shell command themselves",
            " - Use the Agent tool with specialized agents when the task at hand matches the agent's description.",
            " - For simple, directed codebase searches",
            " - For broader codebase exploration and deep research",
            " - /<skill-name> (e.g., /commit) is shorthand for users to invoke a user-invocable skill.",
        ] {
            assert!(guidance.contains(bullet), "missing bullet {bullet}");
        }
        let position = |needle: &str| {
            result
                .iter()
                .position(|section| section.starts_with(needle))
                .unwrap()
        };
        assert!(position("# Session-specific guidance") < position("# memory"));
        assert!(position("# memory") < position("# Environment"));
        assert!(position("# Environment") < position("# MCP Server Instructions"));
        assert!(position("# MCP Server Instructions") < position("# Scratchpad Directory"));
        assert!(position("# Scratchpad Directory") < position("When working with tool results"));
    }

    #[test]
    fn ant_text_and_suffix_follow_the_source_gates() {
        let external = get_system_prompt(&fixture_input(), &[]);
        assert_eq!(
            external
                .iter()
                .find(|section| section.starts_with("# Doing tasks"))
                .unwrap(),
            &simple_doing_tasks_section(false)
        );
        assert_eq!(
            external
                .iter()
                .find(|section| section.starts_with("# Tone and style"))
                .unwrap(),
            &tone_and_style_section(false)
        );
        assert_eq!(
            external
                .iter()
                .find(|section| section.starts_with("# Output efficiency"))
                .unwrap(),
            &output_efficiency_section(false)
        );
        assert!(
            !external
                .iter()
                .any(|section| section.starts_with("# Communicating"))
        );
        assert!(
            !external
                .iter()
                .any(|section| section.starts_with("Length limits:"))
        );

        let internal = PromptInput {
            internal_user: true,
            ant_suffix: Some("ANT-SUFFIX".into()),
            ..fixture_input()
        };
        let result = get_system_prompt(&internal, &[]);
        assert_eq!(
            result
                .iter()
                .find(|section| section.starts_with("# Doing tasks"))
                .unwrap(),
            &simple_doing_tasks_section(true)
        );
        assert_eq!(
            result
                .iter()
                .find(|section| section.starts_with("# Communicating"))
                .unwrap(),
            &output_efficiency_section(true)
        );
        assert!(result.iter().any(|section| section == "ANT-SUFFIX"));
        assert!(
            result
                .iter()
                .any(|section| section.starts_with("Length limits:"))
        );

        assert_eq!(
            ant_model_override_section(false, false, Some("suffix")),
            None
        );
        assert_eq!(ant_model_override_section(true, true, Some("suffix")), None);
        assert_eq!(ant_model_override_section(true, false, Some("")), None);
        assert_eq!(
            ant_model_override_section(true, false, Some("suffix")),
            Some("suffix".into())
        );
    }

    #[test]
    fn prepend_bullets_matches_legacy_flat_and_nested_shapes() {
        assert_eq!(
            prepend_bullets(&[
                PromptBullet::Text("first".into()),
                PromptBullet::Subitems(vec!["one".into(), "two".into()]),
                PromptBullet::Text("last".into()),
            ]),
            vec![" - first", "  - one", "  - two", " - last"]
        );
        assert_eq!(prepend_bullets(&[]), Vec::<String>::new());
    }

    #[test]
    fn scratchpad_instructions_match_legacy_exact_text() {
        assert_eq!(
            get_scratchpad_instructions(false, "/fixture/scratchpad"),
            None
        );
        let expected = r#"# Scratchpad Directory

IMPORTANT: Always use this scratchpad directory for temporary files instead of `/tmp` or other system temp directories:
`/fixture/scratchpad`

Use this directory for ALL temporary file needs:
- Storing intermediate results or data during multi-step tasks
- Writing temporary scripts or configuration files
- Saving outputs that don't belong in the user's project
- Creating working files during analysis or processing
- Any file that would otherwise go to `/tmp`

Only use `/tmp` if the user explicitly requests it.

The scratchpad directory is session-specific, isolated from the user's project, and can be used freely without permission prompts."#;
        assert_eq!(
            get_scratchpad_instructions(true, "/fixture/scratchpad").unwrap(),
            expected
        );
    }

    #[test]
    fn enhanced_agent_prompt_appends_notes_guidance_and_env() {
        let environment = environment();
        let result = enhance_system_prompt_with_env_details(
            &["agent body".into()],
            &environment,
            Some("DISCOVER-SKILLS-GUIDANCE"),
        );
        assert_eq!(result.len(), 4);
        assert_eq!(result[0], "agent body");
        assert_eq!(result[1], ENHANCE_SYSTEM_PROMPT_NOTES);
        assert_eq!(result[2], "DISCOVER-SKILLS-GUIDANCE");
        assert_eq!(result[3], compute_env_info(&environment));
        assert_eq!(
            result[3],
            "Here is useful information about the environment you are running in:\n<env>\nWorking directory: /fixture/project\nIs directory a git repo: Yes\nPlatform: linux\nShell: bash\nOS Version: Linux 6.6.4\n</env>\nYou are powered by the model named Sonnet 4.6. The exact model ID is claude-sonnet-4-6.\n\nAssistant knowledge cutoff is August 2025."
        );
        assert!(result[1].starts_with("Notes:\n- Agent threads always have their cwd reset"));
        assert!(result[1].contains("MUST avoid using emojis"));

        let without_guidance =
            enhance_system_prompt_with_env_details(&["agent body".into()], &environment, None);
        assert_eq!(without_guidance.len(), 3);
        assert_eq!(without_guidance[2], compute_env_info(&environment));
    }

    #[test]
    fn a_subagent_prompt_carries_both_the_environment_and_the_agent_notes() {
        let environment = environment();
        let prompt = enhance_subagent_system_prompt("agent body", &environment);
        assert!(prompt.starts_with("agent body\n\nNotes:\n"));
        assert!(prompt.contains("only use absolute file paths"));
        assert!(prompt.contains("Working directory: /fixture/project"));
        assert!(prompt.contains("OS Version: Linux 6.6.4"));
    }

    #[test]
    fn subagent_instructions_sit_between_the_agent_body_and_the_notes() {
        let environment = environment();
        let prompt = enhance_subagent_system_prompt_with_instructions(
            "agent body",
            &environment,
            Some("Contents of CLAUDE.md: PROJECT-RULE"),
        );
        let body = prompt.find("agent body").unwrap();
        let instructions = prompt.find("PROJECT-RULE").unwrap();
        let notes = prompt.find("Notes:\n").unwrap();
        let env = prompt.find("Working directory:").unwrap();
        assert!(
            body < instructions && instructions < notes && notes < env,
            "{prompt}"
        );
        // An omitted (or blank) instruction file must not leave an empty section.
        let plain = enhance_subagent_system_prompt_with_instructions(
            "agent body",
            &environment,
            Some("  \n"),
        );
        assert_eq!(
            plain,
            enhance_subagent_system_prompt("agent body", &environment)
        );
    }

    /// The production capture relies on `PromptInput::default()` for the
    /// build-time `areExplorePlanAgentsEnabled()` gate; without it the Agent
    /// roster advertises `Explore`/`Plan` while the session guidance never says
    /// when to use them.
    #[test]
    fn default_input_keeps_the_built_in_explore_plan_guidance() {
        assert_eq!(
            PromptInput::default().explore,
            crate::agents::BUILTIN_EXPLORE_PLAN_AGENTS_ENABLED
        );
        let mut input = fixture_input();
        input.tools.insert("Agent".into());
        let guidance = session_specific_guidance_section(&input).expect("agent guidance");
        assert!(
            guidance.contains("use the Glob or Grep directly"),
            "{guidance}"
        );
        assert!(guidance.contains("subagent_type=Explore"), "{guidance}");
        // The gate is still an input: a caller that models the feature-off cell
        // must get the legacy prompt for that cell.
        input.explore = false;
        let gated = session_specific_guidance_section(&input).expect("agent guidance");
        assert!(!gated.contains("subagent_type=Explore"), "{gated}");
    }

    #[test]
    fn environment_helpers_delegate_to_prompt_environment() {
        let environment = environment();
        assert_eq!(
            get_uname_sr(&environment),
            crate::prompt_environment::get_uname_sr(&environment)
        );
        assert_eq!(
            compute_simple_env_info(&environment),
            crate::prompt_environment::compute_simple_env_info(&environment)
        );
        assert_eq!(
            compute_env_info(&environment),
            crate::prompt_environment::compute_env_info(&environment)
        );
    }

    #[test]
    fn agent_constants_match_legacy_bytes() {
        assert_eq!(
            CLAUDE_CODE_DOCS_MAP_URL,
            "https://code.claude.com/docs/en/claude_code_docs_map.md"
        );
        assert_eq!(
            DEFAULT_AGENT_PROMPT,
            "You are an agent for Claude Code, Anthropic's official CLI for Claude. Given the user's message, you should use the tools available to complete the task. Complete the task fully\u{2014}don't gold-plate, but don't leave it half-done. When you complete the task, respond with a concise report covering what was done and any key findings \u{2014} the caller will relay this to the user, so it only needs the essentials."
        );
        assert!(DEFAULT_AGENT_PROMPT.contains("concise report"));
    }

    #[test]
    fn discover_skills_guidance_is_feature_gated() {
        assert_eq!(
            discover_skills_guidance(false, Some("DiscoverSkills")),
            None
        );
        assert_eq!(discover_skills_guidance(true, None), None);
        assert_eq!(
            discover_skills_guidance(true, Some("DiscoverSkills")).unwrap(),
            "Relevant skills are automatically surfaced each turn as \"Skills relevant to your task:\" reminders. If you're about to do something those don't cover \u{2014} a mid-task pivot, an unusual workflow, a multi-step plan \u{2014} call DiscoverSkills with a specific description of what you're doing. Skills already visible or loaded are filtered automatically. Skip this if the surfaced skills already cover your next action."
        );
    }

    #[test]
    fn cache_delimiter_is_not_sent_to_the_model() {
        assert_eq!(
            wire_text(
                &[
                    "first".into(),
                    "".into(),
                    SYSTEM_PROMPT_DYNAMIC_BOUNDARY.into(),
                    "last".into()
                ],
                Some("append")
            ),
            "first\n\nlast\n\nappend"
        );
        assert_eq!(wire_text(&["base".into()], Some("")), "base");
    }

    #[test]
    fn taskcreate_wins_over_todowrite() {
        let input = PromptInput {
            tools: HashSet::from(["TaskCreate".into(), "TodoWrite".into()]),
            ..PromptInput::default()
        };
        let result = sections(&input, &[]);
        let tools = result
            .iter()
            .find(|section| section.starts_with("# Using your tools"))
            .unwrap();
        assert!(tools.contains("with the TaskCreate tool"));
        assert!(!tools.contains("with the TodoWrite tool"));
    }

    #[test]
    fn a_deferred_task_tool_is_not_advertised_as_directly_available() {
        let input = PromptInput {
            tools: HashSet::from([
                "TaskCreate".into(),
                "TaskUpdate".into(),
                "ToolSearch".into(),
            ]),
            deferred_tools: HashSet::from(["TaskCreate".into(), "TaskUpdate".into()]),
            ..PromptInput::default()
        };
        let result = sections(&input, &[]);
        let tools = result
            .iter()
            .find(|section| section.starts_with("# Using your tools"))
            .unwrap();
        assert!(
            !tools.contains("with the TaskCreate tool"),
            "a deferred tool must not be presented as directly callable: {tools}"
        );
        let guidance = result
            .iter()
            .find(|section| section.starts_with("# Session-specific guidance"))
            .expect("deferred task guidance");
        assert!(guidance.contains("`TaskCreate`"));
        assert!(guidance.contains("`TaskUpdate`"));
        assert!(guidance.contains("query \"select:TaskCreate\""));
        assert!(guidance.contains("before it is loaded"));
    }

    #[test]
    fn a_deferred_task_tool_is_direct_when_tool_search_is_not_advertised() {
        let input = PromptInput {
            tools: HashSet::from(["TaskCreate".into()]),
            deferred_tools: HashSet::from(["TaskCreate".into()]),
            ..PromptInput::default()
        };
        let tools = sections(&input, &[])
            .into_iter()
            .find(|section| section.starts_with("# Using your tools"))
            .unwrap();
        assert!(
            tools.contains("with the TaskCreate tool"),
            "without ToolSearch the request sends the deferred tool directly: {tools}"
        );
    }

    /// The production tool table contains `ToolSearch` even when the request
    /// filter removes it. The prompt must describe the request, not the table:
    /// with search off the deferred task tool is sent directly (so its guidance
    /// must be present) and no `ToolSearch` instruction may be emitted.
    #[test]
    fn the_request_tool_search_gate_overrides_the_raw_table() {
        let input = PromptInput {
            tools: HashSet::from(["ToolSearch".into(), "TaskCreate".into(), "TodoWrite".into()]),
            deferred_tools: HashSet::from(["TaskCreate".into(), "TodoWrite".into()]),
            tool_search_enabled: Some(false),
            ..PromptInput::default()
        };
        let result = sections(&input, &[]);
        let tools = result
            .iter()
            .find(|section| section.starts_with("# Using your tools"))
            .unwrap();
        assert!(
            tools.contains("with the TaskCreate tool"),
            "search-off advertises TaskCreate directly: {tools}"
        );
        assert!(
            !result
                .iter()
                .any(|section| section.contains("tool schemas are deferred")),
            "{result:?}"
        );

        let mut enabled = input.clone();
        enabled.tool_search_enabled = Some(true);
        let result = sections(&enabled, &[]);
        let tools = result
            .iter()
            .find(|section| section.starts_with("# Using your tools"))
            .unwrap();
        assert!(
            !tools.contains("with the TaskCreate tool"),
            "search-on defers the task tool: {tools}"
        );
        let guidance = result
            .iter()
            .find(|section| section.starts_with("# Session-specific guidance"))
            .expect("deferred guidance");
        assert!(
            guidance.contains("query \"select:TaskCreate\""),
            "{guidance}"
        );
    }

    #[test]
    fn repl_without_a_task_tool_has_no_tool_guidance() {
        let input = PromptInput {
            repl: true,
            tools: HashSet::from(["Bash".into()]),
            ..PromptInput::default()
        };
        let result = sections(&input, &[]);
        assert!(
            !result
                .iter()
                .any(|section| section.starts_with("# Using your tools"))
        );
        assert!(result.iter().any(|section| section.is_empty()));
    }
}
