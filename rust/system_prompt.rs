//! Section ordering and text from `src/constants/prompts.ts`.
//! Text assets are loaded from `prompts/source_sections.json`; focused tests
//! below cover conditional section inclusion and transport-boundary behavior.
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
    enabled.then(|| text("scratchpad").replace("__CODENESS_SCRATCHPAD_PATH__", directory))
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
    use super::*;

    fn input_with_tools(names: &[&str]) -> PromptInput {
        PromptInput {
            tools: names.iter().map(|name| (*name).to_owned()).collect(),
            ..PromptInput::default()
        }
    }

    #[test]
    fn bare_prompt_uses_only_identity_and_request_context() {
        let input = PromptInput {
            bare: true,
            compatible_provider: true,
            cwd: r"E:\work".to_owned(),
            date: "2026-12-16".to_owned(),
            ..PromptInput::default()
        };

        let rendered = sections(&input, &[("server".into(), "must not appear".into())]);

        assert_eq!(rendered.len(), 1);
        assert!(rendered[0].starts_with(CODENESS_IDENTITY));
        assert!(rendered[0].contains(r"CWD: E:\work"));
        assert!(rendered[0].contains("Date: 2026-12-16"));
        assert!(!wire_text(&rendered, None).contains("must not appear"));
    }

    #[test]
    fn compatible_provider_identity_and_issue_guidance_are_rebranded() {
        let input = PromptInput {
            compatible_provider: true,
            tools: ["Write".to_owned()].into_iter().collect(),
            ..PromptInput::default()
        };

        let rendered = sections(&input, &[]).join("\n");

        assert!(rendered.contains(CODENESS_IDENTITY));
        assert!(rendered.contains("Get help with using CodeNess"));
        assert!(rendered.contains("https://github.com/amgsense626-dev/codeness/issues"));
        assert!(!rendered.contains("anthropics/claude-code/issues"));
        assert!(rendered.contains(ARTIFACT_GUIDANCE));
    }

    #[test]
    fn deferred_task_tools_get_search_guidance_only_when_search_is_active() {
        let mut input = input_with_tools(&["ToolSearch", "TaskCreate", "TaskUpdate"]);
        input.deferred_tools = ["TaskCreate".to_owned(), "TaskUpdate".to_owned()]
            .into_iter()
            .collect();

        let rendered = sections(&input, &[]).join("\n");
        assert!(rendered.contains("`TaskCreate`, `TaskUpdate` tool schemas are deferred"));
        assert!(rendered.contains("do not call a deferred task tool before it is loaded"));

        input.tool_search_enabled = Some(false);
        let disabled = sections(&input, &[]).join("\n");
        assert!(!disabled.contains("tool schemas are deferred"));
    }

    #[test]
    fn explore_guidance_requires_agent_tool_and_non_fork_session() {
        let mut input = input_with_tools(&["Agent"]);
        input.explore = true;
        let normal = sections(&input, &[]).join("\n");
        assert!(normal.contains("subagent_type=Explore"));
        assert!(normal.contains("# Session-specific guidance"));

        input.fork = true;
        let fork = sections(&input, &[]).join("\n");
        assert!(!fork.contains("subagent_type=Explore"));

        input.tools.clear();
        input.fork = false;
        assert!(
            !sections(&input, &[])
                .join("\n")
                .contains("subagent_type=Explore")
        );
    }

    #[test]
    fn output_style_can_suppress_coding_guidance_and_mcp_delta_suppresses_instructions() {
        let style = OutputStyle {
            name: "Concise".to_owned(),
            prompt: "Use concise answers.".to_owned(),
            keep_coding_instructions: false,
        };
        let input = PromptInput {
            output_style: Some(style),
            ..PromptInput::default()
        };
        let mcp = [("docs".to_owned(), "Read the docs server.".to_owned())];

        let ordinary = sections(&input, &mcp).join("\n");
        assert!(!ordinary.contains("# Doing tasks"));
        assert!(ordinary.contains("# Output Style: Concise"));
        assert!(ordinary.contains("# MCP Server Instructions"));

        let delta_input = PromptInput {
            mcp_delta: true,
            ..input
        };
        let delta = sections(&delta_input, &mcp).join("\n");
        assert!(!delta.contains("# MCP Server Instructions"));
    }

    #[test]
    fn cache_boundary_is_transport_metadata_and_empty_sections_are_filtered() {
        let input = PromptInput {
            global_cache: true,
            ..PromptInput::default()
        };
        let rendered = sections(&input, &[]);
        assert!(rendered.contains(&SYSTEM_PROMPT_DYNAMIC_BOUNDARY.to_owned()));
        assert!(!wire_text(&rendered, None).contains(SYSTEM_PROMPT_DYNAMIC_BOUNDARY));
        assert!(wire_text_with_boundary(&rendered, None).contains(SYSTEM_PROMPT_DYNAMIC_BOUNDARY));

        let values = vec![
            String::new(),
            "first".into(),
            String::new(),
            "second".into(),
        ];
        assert_eq!(wire_text(&values, Some("")), "first\n\nsecond");
        assert_eq!(
            wire_text_with_boundary(&values, Some("tail")),
            "first\n\nsecond\n\ntail"
        );
    }

    #[test]
    fn rich_wire_round_trips_cache_boundary_into_static_and_dynamic_blocks() {
        let prefix = cli_sysprompt_prefix(false, false).to_owned();
        let sections = vec![
            prefix.clone(),
            "static section one".to_owned(),
            "static section two".to_owned(),
            SYSTEM_PROMPT_DYNAMIC_BOUNDARY.to_owned(),
            "dynamic section one".to_owned(),
            "dynamic section two".to_owned(),
        ];
        let wire = wire_text_with_boundary(&sections, Some("request append"));

        let expanded = crate::api::expand_system_prompt_text(&wire);
        assert_eq!(
            expanded,
            [
                prefix,
                "static section one\n\nstatic section two".to_owned(),
                SYSTEM_PROMPT_DYNAMIC_BOUNDARY.to_owned(),
                "dynamic section one\n\ndynamic section two\n\nrequest append".to_owned(),
            ]
        );

        let blocks = crate::api::split_sys_prompt_prefix(&expanded, false, true);
        assert_eq!(
            blocks,
            [
                crate::api::SystemPromptBlock {
                    text: cli_sysprompt_prefix(false, false).to_owned(),
                    cache_scope: None,
                },
                crate::api::SystemPromptBlock {
                    text: "static section one\n\nstatic section two".to_owned(),
                    cache_scope: Some(crate::api::CacheScope::Global),
                },
                crate::api::SystemPromptBlock {
                    text: "dynamic section one\n\ndynamic section two\n\nrequest append".to_owned(),
                    cache_scope: None,
                },
            ]
        );
    }
}
