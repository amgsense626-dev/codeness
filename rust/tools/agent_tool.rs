//! The `Agent` tool — the entry point the model uses to delegate work to a
//! subagent. Mirrors `src/tools/AgentTool/AgentTool.tsx`.
//!
//! Schema, description and execution are three separate concerns here:
//!
//! * **Schema** — the measured legacy schema with separate model ID, model tier,
//!   and reasoning effort controls. See [`input_schema`].
//! * **Description** — [`AGENT_TOOL_DESCRIPTION`] is legacy's
//!   `AgentTool.description()` (`AgentTool.tsx:230-232`). The text legacy
//!   actually sends is `tool.prompt()` (`src/utils/api.ts:171`), the
//!   roster-dependent body in `src/tools/AgentTool/prompt.ts`; the API wiring
//!   injects it through [`agent_tool_definition_for`], and
//!   [`agent_prompt_roster`] produces the list it summarises.
//! * **Execution** — `src/tools/AgentTool/runAgent.ts` drives a full model
//!   query loop. `crate::agents` already assembles that request and defines the
//!   [`crate::agents::SubagentRunner`] boundary for the model-call domain to
//!   implement. This module joins the two, and refuses loudly — never with a
//!   quiet success — when no runner has been injected.
//!
//! Some items here are the cross-domain handoff surface rather than this
//! module's own use, and so read as dead code in the binary until their caller
//! lands: `agent_prompt_roster` and the description argument of
//! `agent_tool_definition_for` belong to the API wiring (legacy sends
//! `tool.prompt()`, not `description()`), `swarms_enabled_from_env` to the CLI
//! layer that also sees `--agent-teams`, `build_request`/`async_launched_json`
//! to a background-spawning caller, and `MAX_RESULT_SIZE_CHARS` to the
//! truncation path. They are covered by the tests below and deliberately left
//! warning-visible, matching how `super::` handles the same situation.

use crate::agents::{
    AgentDefinition, AgentSource, AgentToolInput, AgentToolResult, BackgroundAgentHandle,
    SubagentRunner, active_agents, build_subagent_request, filter_agents_by_mcp_requirements,
    has_required_mcp_servers, next_agent_id, parse_agent_tool_input, run_subagent_with_cancel,
};
use crate::api::CancellationToken;
// Re-exported as part of this module's handoff surface, so a caller outside
// `tools::` can name the tool without reaching into the agent domain.
pub use crate::agents::AGENT_TOOL_NAME;
use crate::api::subagent_runner::{AgentResumePlan, ResumeBudget};
use crate::tools::background_tasks::RunningTask;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::{path::PathBuf, sync::Arc};

use super::{ToolCall, ToolDefinition, ToolResult};

/// Why the Agent tool refused a call, carrying legacy's exact throw text.
///
/// Each variant reproduces a `throw new Error(...)` string from
/// `src/tools/AgentTool/AgentTool.tsx`, because that message is what reaches
/// the model in the `tool_result` and has to stay byte-comparable. The three
/// variants documented as Rust-side boundaries have no legacy text to copy.
#[derive(Debug)]
pub enum AgentRefusal {
    /// `AgentTool.tsx:263` — a `team_name` argument with swarms disabled.
    TeamsNotAvailable,
    /// `AgentTool.tsx:273` — a teammate passing `name` would nest.
    TeammateCannotNest,
    /// `AgentTool.tsx:279` / `:362`: one shared prefix, two different second
    /// sentences. `reason` carries the second sentence verbatim, including the
    /// interpolated agent type in the `:362` case.
    InProcessTeammateNoBackground { reason: String },
    /// `AgentTool.tsx:333`.
    ForkInsideFork,
    /// `AgentTool.tsx:351`.
    Denied {
        agent_type: String,
        rule_source: Option<String>,
    },
    /// `AgentTool.tsx:353`.
    NotFound {
        agent_type: String,
        available: Vec<String>,
    },
    /// `AgentTool.tsx:408`.
    MissingMcpServers {
        agent_type: String,
        missing: Vec<String>,
        servers_with_tools: Vec<String>,
    },
    /// The call is a teammate spawn: `resolveTeamName()` produced a team *and*
    /// `name` is set, so legacy runs `spawnTeammate` (`AgentTool.tsx:284-315`)
    /// and returns `teammate_spawned`, never a subagent report.
    ///
    /// A Rust-side boundary. `crate::agents` has no teammate-spawn entry point
    /// and the tmux/TeamFile lifecycle `src/tools/shared/spawnMultiAgent.ts`
    /// drives belongs to the team domain, so this cannot be completed here.
    /// Falling through to the plain subagent path is the alternative, and it is
    /// rejected on purpose: it would answer `completed` where legacy answers
    /// `teammate_spawned`, which is exactly the false success this migration
    /// has already ruled out once.
    TeammateSpawnNeedsTeamDomain,
    /// The input failed validation (including invalid or conflicting model selectors,
    /// unknown effort or isolation, mutually exclusive `cwd`/`isolation`, and missing fields).
    InvalidInput { message: String },
    /// No runner injected, so no subagent turn can be issued at all.
    ///
    /// A Rust-side boundary with no legacy equivalent — legacy always has a
    /// model client. The rule it encodes is that this is an error, not an empty
    /// run that looks like one.
    NoRunner,
    /// The runner reported a failure.
    Runner { message: String },
}

impl AgentRefusal {
    pub fn message(&self) -> String {
        match self {
            Self::TeamsNotAvailable => {
                "Agent Teams is not yet available on your plan.".to_owned()
            }
            Self::TeammateCannotNest => "Teammates cannot spawn other teammates — the team roster is flat. To spawn a subagent instead, omit the `name` parameter.".to_owned(),
            Self::InProcessTeammateNoBackground { reason } => {
                format!("In-process teammates cannot spawn background agents. {reason}")
            }
            Self::ForkInsideFork => "Fork is not available inside a forked worker. Complete your task directly using your tools.".to_owned(),
            Self::Denied { agent_type, rule_source } => format!(
                "Agent type '{agent_type}' has been denied by permission rule 'Agent({agent_type})' from {}.",
                rule_source.as_deref().unwrap_or("settings")
            ),
            Self::NotFound { agent_type, available } => format!(
                "Agent type '{agent_type}' not found. Available agents: {}",
                available.join(", ")
            ),
            Self::MissingMcpServers { agent_type, missing, servers_with_tools } => format!(
                "Agent type '{agent_type}' requires MCP servers matching: {}. MCP servers with tools: {}. Use /mcp to configure and authenticate the required MCP servers.",
                missing.join(", "),
                if servers_with_tools.is_empty() { "none".to_owned() } else { servers_with_tools.join(", ") },
            ),
            Self::TeammateSpawnNeedsTeamDomain => "Agent tool cannot complete a teammate spawn: the team domain must provide spawnTeammate. Omit `name` to run a plain subagent instead.".to_owned(),
            Self::InvalidInput { message } => message.clone(),
            Self::NoRunner => "Agent tool has no subagent runner installed: the model-call domain must inject one with LocalTools::set_subagent_runner".to_owned(),
            Self::Runner { message } => message.clone(),
        }
    }
}

/// `resolveTeamName` (`AgentTool.tsx:269-271`, defined at the bottom of that
/// file): `undefined` unless swarms are enabled, otherwise the `team_name`
/// argument falling back to the session's current team.
///
/// Every teammate-shaped guard in `call()` tests this *resolved* value while
/// the `:262` plan guard tests the raw *argument*, so the two are kept apart
/// here rather than collapsed into one field.
pub fn resolve_team_name(
    team_name_arg: Option<&str>,
    session_team_name: Option<&str>,
    swarms_enabled: bool,
) -> Option<String> {
    if !swarms_enabled {
        return None;
    }
    team_name_arg
        .filter(|value| !value.trim().is_empty())
        .or(session_team_name)
        .map(|value| value.to_owned())
}

/// The session state legacy's `AgentTool.call()` reads before it runs anything.
///
/// Each field is a legacy runtime condition, not a compile-time one, so the
/// caller (the orchestrator's query loop) supplies it per call:
///
/// * `session_team_name` — `appState.teamContext?.teamName`, resolved against
///   the input's `team_name` by [`resolve_team_name`].
/// * `is_teammate` / `in_process_teammate` — `isTeammate()` /
///   `isInProcessTeammate()` (`:272`, `:278`, `:361`). Legacy's
///   `TeamIdentity::is_teammate()` (env-driven) is the Rust sibling of the
///   first; the second is the AsyncLocalStorage context, which only the in
///   process teammate launcher can know.
/// * `fork_worker` — `isInForkChild()` (`:329`).
/// * `allowed_agent_types` — the roster cap an `Agent(x,y)` tool spec imposes
///   (`:340-344`); `crate::agents::ResolvedAgentTools::allowed_agent_types`
///   already parses it out of the spec.
/// * `denied_agent_types` — the `Agent(type)` deny-rule contents
///   (`src/utils/permissions/permissions.ts:325-341`), which is what separates
///   a "not found" from a "denied by rule" message.
/// * `mcp_servers_with_tools` — `appState.mcp.tools` reduced to server names
///   (`:206-215`, `:395-405`), the haystack `required_mcp_servers` patterns are
///   matched against.
/// * `available_tool_names` — what the parent advertises, which
///   `crate::agents::resolve_agent_tools` intersects a definition's `tools:`
///   list against.
/// * `swarms_enabled` — `isAgentSwarmsEnabled()`, the single runtime gate for
///   everything teammate-shaped. A `TaskToolsContext`-style data flag rather
///   than a fake `feature()` call, defaulting off like an external build
///   without `--agent-teams`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentRunContext {
    /// The caller's Agent tool_use id, for the TUI per-agent registry.
    pub tool_use_id: Option<String>,
    pub session_team_name: Option<String>,
    pub is_teammate: bool,
    pub in_process_teammate: bool,
    pub fork_worker: bool,
    pub allowed_agent_types: Option<Vec<String>>,
    pub denied_agent_types: Vec<String>,
    /// Permission provenance for a CLI `Agent(type)` deny, when known.
    pub denied_agent_rule_source: Option<String>,
    pub mcp_servers_with_tools: Vec<String>,
    pub available_tool_names: Vec<String>,
    pub cwd: PathBuf,
    pub parent_session_id: String,
    pub parent_transcript_path: String,
    pub permission_mode: Option<String>,
    pub swarms_enabled: bool,
}

/// One Agent-tool outcome.
#[derive(Debug)]
pub enum AgentRun {
    /// The subagent ran to completion. `AgentToolResult::tool_result_text()` is
    /// what the model sees; `to_json()` is the structured block the SDK stream
    /// reports.
    Completed(AgentToolResult),
    /// The run was handed to a background task instead of returning inline
    /// (`AgentTool.tsx:1332-1360` answers `async_launched`). The handle carries
    /// what the caller needs to spawn and register it, and
    /// [`async_launched_json`] builds the reported block.
    Background(BackgroundAgentHandle),
}

/// Run one Agent-tool call.
///
/// Guards follow `AgentTool.call()`'s order: the plan gate (`:262`), the team
/// guards (`:272`, `:278`), the teammate-spawn branch (`:284`), the fork route
/// (`:329`), the roster filter and lookup (`:338-355`), the definition-level
/// background guard (`:361`), `requiredMcpServers` (`:367-409`), then the run.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_agent_tool(
    input: &Value,
    context: &AgentRunContext,
    definitions: &[AgentDefinition],
    runner: Option<&dyn SubagentRunner>,
    hooks: Option<&crate::hooks::ProcessHooks>,
) -> Result<AgentRun, AgentRefusal> {
    run_agent_tool_with_cancel(input, context, definitions, runner, hooks, None)
}

pub fn run_agent_tool_with_cancel(
    input: &Value,
    context: &AgentRunContext,
    definitions: &[AgentDefinition],
    runner: Option<&dyn SubagentRunner>,
    hooks: Option<&crate::hooks::ProcessHooks>,
    cancel: Option<&CancellationToken>,
) -> Result<AgentRun, AgentRefusal> {
    let parsed = parse_agent_tool_input(input).map_err(|error| AgentRefusal::InvalidInput {
        message: error.to_string(),
    })?;
    let swarms_enabled = context.swarms_enabled;

    // `AgentTool.tsx:262` — the raw `team_name` argument against the plan gate.
    if !swarms_enabled && parsed.team_name.is_some() {
        return Err(AgentRefusal::TeamsNotAvailable);
    }
    let team_name = resolve_team_name(
        parsed.team_name.as_deref(),
        context.session_team_name.as_deref(),
        swarms_enabled,
    );
    let team_name = team_name.as_deref();
    // `AgentTool.tsx:272`.
    if context.is_teammate && team_name.is_some() && parsed.name.is_some() {
        return Err(AgentRefusal::TeammateCannotNest);
    }
    // `AgentTool.tsx:278` — the test is `run_in_background === true`, so an
    // explicit false or an omission passes.
    if context.in_process_teammate && team_name.is_some() && parsed.run_in_background {
        return Err(AgentRefusal::InProcessTeammateNoBackground {
            reason: "Use run_in_background=false for synchronous subagents.".to_owned(),
        });
    }
    // `AgentTool.tsx:284` — a resolved team plus `name` is a teammate spawn,
    // which is a different code path from the subagent run below.
    if team_name.is_some() && parsed.name.is_some() {
        return Err(AgentRefusal::TeammateSpawnNeedsTeamDomain);
    }
    // `AgentTool.tsx:329-333` — an omitted `subagent_type` inside a fork child
    // is the fork route.
    if context.fork_worker && parsed.subagent_type.is_none() {
        return Err(AgentRefusal::ForkInsideFork);
    }

    // `AgentTool.tsx:338-344`: `call()` caps the *active* roster by
    // `allowedAgentTypes` and then removes the `Agent(type)` deny-rule
    // contents. It does **not** apply `filterAgentsByMcpRequirements` — that
    // only shapes `prompt()` (`:217-219`) — so an agent whose required MCP
    // servers are missing stays findable here and reaches the explicit
    // `requires MCP servers matching:` throw below instead of a `not found`.
    let denied = &context.denied_agent_types;
    let roster: Vec<AgentDefinition> = active_agents(definitions)
        .into_iter()
        .filter(|definition| {
            context
                .allowed_agent_types
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&definition.agent_type))
        })
        .filter(|definition| !denied.contains(&definition.agent_type))
        .collect();

    // `AgentTool.tsx:345-355`.
    let wanted = parsed.resolved_agent_type().to_owned();
    if !roster
        .iter()
        .any(|definition| definition.agent_type == wanted)
    {
        // `:348-351`: in the unfiltered roster, but a rule took it away.
        let denied_by_rule = active_agents(definitions)
            .iter()
            .any(|definition| definition.agent_type == wanted)
            && denied.contains(&wanted);
        if denied_by_rule {
            return Err(AgentRefusal::Denied {
                agent_type: wanted,
                rule_source: context.denied_agent_rule_source.clone(),
            });
        }
        let available: Vec<String> = roster
            .iter()
            .map(|definition| definition.agent_type.clone())
            .collect();
        return Err(AgentRefusal::NotFound {
            agent_type: wanted,
            available,
        });
    }
    let Some(definition) = roster
        .into_iter()
        .find(|definition| definition.agent_type == wanted)
    else {
        return Err(AgentRefusal::NotFound {
            agent_type: wanted,
            available: Vec::new(),
        });
    };

    // `AgentTool.tsx:361-362` — the same lifecycle violation, caused by the
    // definition rather than the argument. Legacy's second sentence names the
    // agent type, so the message is built per-branch rather than shared.
    if context.in_process_teammate && team_name.is_some() && definition.background {
        return Err(AgentRefusal::InProcessTeammateNoBackground {
            reason: format!(
                "Agent '{}' has background: true in its definition.",
                definition.agent_type
            ),
        });
    }

    // `AgentTool.tsx:367-409`. Legacy first waits up to 30s for still-connecting
    // MCP servers and then matches patterns case-insensitively; the wait is the
    // MCP domain's concern, the match is `has_required_mcp_servers`, and the
    // `missing` list is the same predicate applied per pattern (`:407`).
    if !definition.required_mcp_servers.is_empty()
        && !has_required_mcp_servers(&definition, &context.mcp_servers_with_tools)
    {
        let missing: Vec<String> = definition
            .required_mcp_servers
            .iter()
            .filter(|pattern| {
                let pattern = pattern.to_lowercase();
                !context
                    .mcp_servers_with_tools
                    .iter()
                    .any(|server| server.to_lowercase().contains(&pattern))
            })
            .cloned()
            .collect();
        return Err(AgentRefusal::MissingMcpServers {
            agent_type: definition.agent_type.clone(),
            missing,
            servers_with_tools: context.mcp_servers_with_tools.clone(),
        });
    }

    // The run.
    let Some(runner) = runner else {
        return Err(AgentRefusal::NoRunner);
    };
    // `isolation: "worktree"` is created before the run for both paths and
    // cleaned when it settles: synchronously in `run_subagent`, asynchronously
    // in the background executor that owns the handle
    // (`SubagentRunnerImpl::spawn_background`, `AgentTool.tsx:976-1035`).
    let options = run_options(context, parsed.run_in_background);
    match run_subagent_with_cancel(&definition, &parsed, &options, runner, hooks, cancel) {
        Ok(Ok(result)) => Ok(AgentRun::Completed(result)),
        Ok(Err(handle)) => Ok(AgentRun::Background(handle)),
        Err(error) => Err(AgentRefusal::Runner {
            message: error.to_string(),
        }),
    }
}

/// The session half of `SubagentRunOptions`, shared by the runner path and
/// [`build_request`].
fn run_options(context: &AgentRunContext, background: bool) -> crate::agents::SubagentRunOptions {
    crate::agents::SubagentRunOptions {
        parent_tool_use_id: context.tool_use_id.clone(),
        available_tools: context.available_tool_names.clone(),
        model_override: None,
        // The local runner knows the actual provider and parent model. Defer
        // Bedrock region inheritance until then, not from a process-wide flag.
        parent_model: None,
        cwd: context.cwd.clone(),
        parent_session_id: context.parent_session_id.clone(),
        parent_transcript_path: context.parent_transcript_path.clone(),
        permission_mode: context.permission_mode.clone(),
        background,
    }
}

/// The project and user instruction files a child of this definition receives.
///
/// Legacy assembles a child system prompt as `agent body + CLAUDE.md` and then
/// runs `enhanceSystemPromptWithEnvDetails` over it, so every agent except the
/// two that set `omitClaudeMd` (Explore/Plan) starts with the project rules the
/// parent already loaded. This returns the rendered memory block for that
/// append, or `None` when the definition opted out, the session suppresses
/// instructions (`--bare`/`CLAUDE_CODE_SIMPLE`), or there are no files.
///
/// The files are resolved against the SAME workspaces the parent `load_memory_files`
/// walks, so a project `CLAUDE.md` and the user's global one reach the child
/// verbatim; the environment notes and the captured environment are appended
/// separately by `enhance_subagent_system_prompt_with_instructions`.
pub fn child_instruction_block(
    definition: &AgentDefinition,
    cwd: &std::path::Path,
) -> Option<String> {
    if definition.omit_claude_md {
        return None;
    }
    if crate::config::env_truthy("CLAUDE_CODE_DISABLE_CLAUDE_MDS")
        || crate::config::env_truthy("CLAUDE_CODE_SIMPLE")
    {
        return None;
    }
    let mut paths = crate::config::SettingsPaths::resolve().ok()?;
    paths.cwd = cwd.to_path_buf();
    let enabled = crate::config::enabled_setting_sources();
    let files = crate::agents::load_memory_files_with_options(
        &paths,
        &enabled,
        &crate::agents::MemoryLoadOptions {
            include_external: true,
            ..crate::agents::MemoryLoadOptions::default()
        },
    );
    let rendered = crate::agents::render_memory_files(&files);
    // `render_memory_files` starts with `MEMORY_INSTRUCTION_PROMPT` and the
    // `Contents of …` entries target the PARENT conversation ("shown below"),
    // which reads wrong when embedded in a child's system prompt. Strip that
    // framing and re-frame the entries as the child's own instruction files.
    let instruction_prompt = crate::agents::MEMORY_INSTRUCTION_PROMPT;
    let entries = rendered
        .strip_prefix(instruction_prompt)
        .unwrap_or(&rendered)
        .trim();
    if entries.is_empty() {
        return None;
    }
    Some(format!(
        "Codebase and user instructions are shown below. These files were loaded for the          parent conversation and apply to your work as well; follow them as project rules.

{entries}"
    ))
}

/// The `SubagentRequest` [`run_agent_tool`] would hand the runner, with the
/// child's project instructions folded into its system prompt.
///
/// The instruction block is rendered HERE, in the parent, against the parent's
/// settings homes and the definition's `omitClaudeMd` gate, and appended to the
/// agent body. It is part of the system prompt rather than a separate request
/// field because the child loop builds its provider request from `messages`
/// only (`request_history` is called with `search_enabled`, never with the
/// instruction-attachment renderer the parent uses), so an attachment would be
/// silently dropped. See [`child_instruction_block`] for the selection rules.
pub fn build_request_with_instructions(
    definition: &AgentDefinition,
    input: &AgentToolInput,
    context: &AgentRunContext,
) -> crate::agents::SubagentRequest {
    let mut request = build_subagent_request(
        definition,
        input,
        &run_options(context, input.run_in_background),
        &next_agent_id(),
    );
    if let Some(instructions) = child_instruction_block(definition, &request.cwd) {
        request.system_prompt = format!(
            "{}

{instructions}",
            request.system_prompt
        );
    }
    request
}

/// The roster the Agent **prompt** advertises — what `AgentTool.prompt()`
/// (`AgentTool.tsx:206-224`) hands `getPrompt`: MCP-filtered, then
/// `allowedAgentTypes`-capped, then deny-filtered.
///
/// Deliberately *not* what [`run_agent_tool`] resolves against; see the comment
/// on that filter chain. Using it for the prompt keeps the model's view honest
/// about which agents it could actually satisfy.
pub fn agent_prompt_roster(
    definitions: &[AgentDefinition],
    mcp_servers_with_tools: &[String],
    allowed_agent_types: Option<&[String]>,
    denied_agent_types: &[String],
) -> Vec<AgentDefinition> {
    let filtered = filter_agents_by_mcp_requirements(definitions, mcp_servers_with_tools);
    let capped = match allowed_agent_types {
        Some(allowed) => filtered
            .into_iter()
            .filter(|definition| allowed.contains(&definition.agent_type))
            .collect(),
        None => filtered,
    };
    let mut roster = active_agents(&capped);
    roster.retain(|definition| !denied_agent_types.contains(&definition.agent_type));
    roster
}

/// The `SubagentRequest` [`run_agent_tool`] would hand the runner, for a caller
/// that wants to inspect or spawn it itself.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_request(
    definition: &AgentDefinition,
    input: &AgentToolInput,
    context: &AgentRunContext,
) -> crate::agents::SubagentRequest {
    build_subagent_request(
        definition,
        input,
        &run_options(context, input.run_in_background),
        &next_agent_id(),
    )
}

/// The `async_launched` block the parent sees for a backgrounded agent: the
/// `asyncOutputSchema` at `AgentTool.tsx:146-153`, projected by `:1327-1338`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn async_launched_json(handle: &BackgroundAgentHandle, can_read_output_file: bool) -> Value {
    let mut value = json!({
        "status": "async_launched",
        "agentId": handle.agent_id,
        "description": handle.description,
        "prompt": handle.prompt,
        "outputFile": handle.output_file.to_string_lossy(),
    });
    if can_read_output_file && let Some(object) = value.as_object_mut() {
        object.insert("canReadOutputFile".into(), Value::Bool(true));
    }
    value
}

/// Legacy `mapToolResultToToolResultBlockParam` (`AgentTool.tsx:1340-1373`):
/// completed agent content stays separate text blocks, and the resumability /
/// usage trailer is one additional block. The `LocalTools` executor attaches
/// this array through its existing `content_blocks` handoff; the flattened
/// `tool_result_text()` remains the truthful summary for transcript and UI
/// readers that cannot render structured blocks.
pub fn completed_tool_result_blocks(result: &AgentToolResult) -> Vec<Value> {
    debug_assert_eq!(result.status, crate::agents::AgentStatus::Completed);
    let mut blocks: Vec<Value> = if result.content.is_empty() {
        vec![json!({
            "type": "text",
            "text": "(Subagent completed but returned no output.)"
        })]
    } else {
        result
            .content
            .iter()
            .map(|block| json!({"type": "text", "text": block.text}))
            .collect()
    };
    let worktree_info = match (&result.worktree_path, &result.worktree_branch) {
        (Some(path), Some(branch)) => format!(
            "\nworktreePath: {}\nworktreeBranch: {branch}",
            path.display()
        ),
        _ => String::new(),
    };
    if crate::agents::ONE_SHOT_BUILTIN_AGENT_TYPES.contains(&result.agent_type.as_str())
        && worktree_info.is_empty()
    {
        return blocks;
    }
    blocks.push(json!({
        "type": "text",
        "text": format!(
            "agentId: {} (use SendMessage with to: '{}' to continue this agent){}\n<usage>total_tokens: {}\ntool_uses: {}\nduration_ms: {}</usage>",
            result.agent_id,
            result.agent_id,
            worktree_info,
            result.total_tokens,
            result.total_tool_use_count,
            result.total_duration_ms,
        )
    }));
    blocks
}

/// The `tool_result` text for a backgrounded agent, verbatim from
/// `AgentTool.tsx:1328-1330`.
///
/// `can_read_output_file` is legacy's `toolUseContext.options.tools.some(t =>
/// toolMatchesName(t, FILE_READ_TOOL_NAME) || toolMatchesName(t,
/// BASH_TOOL_NAME))` (`:753`, `:1040`) — whether the *caller* can tail the
/// output file — which picks between the two instruction sentences below.
pub fn async_launched_text(
    agent_id: &str,
    output_file: &str,
    can_read_output_file: bool,
) -> String {
    let prefix = format!(
        "Async agent launched successfully.\nagentId: {agent_id} (internal ID - do not mention to user. Use SendMessage with to: '{agent_id}' to continue this agent.)\nThe agent is working in the background. You will be notified automatically when it completes."
    );
    let instructions = if can_read_output_file {
        format!(
            "Do not duplicate this agent's work — avoid working with the same files or topics it is using. Work on non-overlapping tasks, or briefly tell the user what you launched and end your response.\noutput_file: {output_file}\nIf asked, you can check progress before completion by using {} or {} tail on the output file.",
            crate::agents::FILE_READ_TOOL_NAME,
            crate::agents::BASH_TOOL_NAME
        )
    } else {
        "Briefly tell the user what you launched and end your response. Do not generate any other text — agent results will arrive in a subsequent message.".to_owned()
    };
    format!("{prefix}\n{instructions}")
}

/// Whether the parent can tail a background agent's output file, i.e. legacy's
/// `canReadOutputFile` probe over the tool names it matches by
/// (`toolMatchesName` also resolves aliases, so the alias list is what the
/// caller passes).
pub fn can_read_output_file(available_tool_names: &[String]) -> bool {
    available_tool_names.iter().any(|name| {
        name == crate::agents::FILE_READ_TOOL_NAME || name == crate::agents::BASH_TOOL_NAME
    })
}

/// `isAgentSwarmsEnabled()`'s environment half
/// (`src/utils/agentSwarmsEnabled.ts`: `USER_TYPE === 'ant'`, or a truthy
/// `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS`). The `--agent-teams` half is read
/// from `process.argv`, which only the CLI layer sees, and the GrowthBook
/// killswitch belongs to the analytics domain — the orchestrator combines all
/// three and passes the result to [`AgentRunContext::swarms_enabled`].
pub fn swarms_enabled_from_env() -> bool {
    swarms_enabled_for(crate::skills::is_ant_user(), std::env::var(TEAMS_ENV).ok())
}

/// The environment variable carrying the external opt-in.
pub const TEAMS_ENV: &str = "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS";

/// [`swarms_enabled_from_env`]'s decision, with the two inputs named so it can
/// be tested without mutating process-wide state that other tests read.
pub fn swarms_enabled_for(is_ant: bool, teams_env: Option<String>) -> bool {
    is_ant || env_truthy(teams_env)
}

/// `isEnvTruthy` (`src/utils/envUtils.ts:1-6`): the value must normalise
/// (lowercase + trim) to one of `1|true|yes|on`. An allowlist, not a denylist — /// `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=maybe` is falsey in legacy.
fn env_truthy(raw: Option<String>) -> bool {
    raw.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Reduce a list of advertised tool names to the MCP **server** names that
/// contributed at least one tool — legacy's `serversWithTools` derivation
/// (`AgentTool.tsx:206-215`, `:395-405`), which splits `mcp__server__tool` on
/// `__` and takes the middle segment. Plugin servers are named
/// `plugin:{plugin}:{server}` on the wire but spelled
/// `mcp__plugin:{plugin}:{server}__{tool}` in the tool list under the lossy
/// naming contract, so the same split recovers them.
pub fn mcp_servers_with_tools(advertised_tool_names: &[String]) -> Vec<String> {
    let mut servers: Vec<String> = Vec::new();
    for name in advertised_tool_names {
        let Some(rest) = name.strip_prefix("mcp__") else {
            continue;
        };
        let Some(server) = rest.split("__").next() else {
            continue;
        };
        if !server.is_empty() && !servers.iter().any(|seen| seen == server) {
            servers.push(server.to_owned());
        }
    }
    servers
}

/// Load the roster `Agent` resolves `subagent_type` against, from the same
/// default setting sources `codeness agents` lists, plus installed plugin agents.
/// Plugin directories are resolved from the enabled-plugin state here rather
/// than taken from a session, so listing and resolution cannot disagree.
pub fn default_roster() -> Vec<AgentDefinition> {
    active_agents(
        &crate::agents::load_agents_with_default_plugins(&crate::agents::default_setting_sources())
            .all,
    )
}

/// The Agent tool's model-facing description: a port of `getPrompt()`
/// (`src/tools/AgentTool/prompt.ts:66-287`) — the text legacy actually SENDS, because
/// `toolToAPISchema` sets `description: await tool.prompt({...})`
/// (`src/utils/api.ts:171-176`). This is NOT [`AGENT_TOOL_DESCRIPTION`], which is the
/// 18-byte `description()` getter legacy uses for nothing on the wire
/// (`src/tools/AgentTool/AgentTool.tsx:230-232`).
///
/// ## Where these bytes come from
///
/// Every literal in this block was sliced out of a legacy capture, not retyped: the
/// driver runs `assembleToolPool(getEmptyToolPermissionContext(), [])` and
/// `toolToAPISchema(AgentTool, { agents: ROSTER, … })` under bun against `src/` at the
/// lane's base, and the three slices below are asserted here to rebuild the captured
/// string byte for byte. The capture harness is validated by a CONTROL cell: run the
/// same driver with `agents: []` and it reproduces the existing
/// `tests/golden/tool_descriptions_legacy.txt` `Agent` row (5244 bytes) identically, so
/// the tool-chain and the cell match the one that produced the golden other lanes cite.
///
///   * `tests/golden/tool_description_agent_roster.txt` — the roster arm, 5599 bytes.
///   * `tests/golden/tool_description_agent_attach.txt` — the attachment arm, 5131 bytes.
///   * `tests/golden/agent_roster_fixture.json` — the five-entry roster BOTH sides read,
///     chosen so all four branches of `getToolsDescription()` (`prompt.ts:15-37`) are
///     exercised: no restrictions, allowlist only, denylist only, both (non-empty and
///     empty intersection).
///
/// ## Which gates are ported, and which are pinned off
///
/// `getPrompt()` has eight inputs. Two are ported as data here: the roster
/// ([`agent_prompt_line`]) and the list-delivery gate
/// ([`should_inject_agent_list_in_messages`] / [`agent_prompt_description_for`]).
/// The remaining six are pinned to the value they hold in the measured cell, and the
/// pin is the honest limit of this port, not an oversight:
///
///   * `forkEnabled` — `isForkSubagentEnabled()` is a `bun:bundle` compile-time define
///     and measured `false` here; it also returns false for a non-interactive session
///     (`src/tools/AgentTool/forkSubagent.ts:31-40`). The fork arm swaps in ~2 KB of
///     `whenToForkSection` + `forkExamples` (`prompt.ts:80-154`) that is UNREACHABLE in
///     this build and therefore NOT ported; recording it as a silent boolean would be a
///     trap, so there is no boolean. See `.loop/r63-lanes/AGENTDESC-NOTES.md`.
///   * `isCoordinator` — `feature('COORDINATOR_MODE')` likewise false
///     (`AgentTool.tsx:225-226`); the coordinator arm returns `shared` early
///     (`prompt.ts:216-218`), which IS the subset of text ported here, so the pin costs
///     nothing: `agent_prompt_description_for(roster, _, true)` is the coordinator
///     prompt.
///   * `getSubscriptionType() !== 'pro'` — measured true (no OAuth tokens: `auth.ts:1666`
///     returns null with no tokens), so [`AGENT_PROMPT_CONCURRENCY_BULLET`] is present in
///     the inline arm. The pro arm is "omit the bullet", which the attachment arm already
///     exercises through the same slice, so the code path is real, not dead.
///   * `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS` unset, `isInProcessTeammate()` /
///     `isTeammate()` false, `USER_TYPE !== 'ant'`, `hasEmbeddedSearchTools()` false →
///     the background bullets, no teammate suffix, no `isolation: "remote"` line, and
///     `the Glob tool` in the search hints (`prompt.ts:236-237,273-283`).
///
/// Pinned arms are still byte-exact for the cell they claim; they are simply not every
/// cell legacy can reach.

/// Everything before the roster: `shared`'s first two paragraphs plus the inline list
/// heading (`prompt.ts:202-198`). Ends with the `\n` that puts entry 1 on its own line.
pub const AGENT_PROMPT_HEAD: &str = r#"Launch a new agent to handle complex, multi-step tasks autonomously.

The Agent tool launches specialized agents (subprocesses) that autonomously handle complex tasks. Each agent type has specific capabilities and tools available to it.

Available agent types and the tools they have access to:
"#;
/// The one-line replacement for the roster when the list travels as an
/// `agent_listing_delta` attachment instead (`prompt.ts:196-197`).
pub const AGENT_PROMPT_LIST_VIA_ATTACHMENT: &str =
    r#"Available agent types are listed in <system-reminder> messages in the conversation."#;
/// Tail up to (not including) the concurrency bullet.
pub const AGENT_PROMPT_TAIL_BEFORE_CONCURRENCY: &str = r#"

When using the Agent tool, specify a subagent_type parameter to select which agent type to use. If omitted, the general-purpose agent is used.

When NOT to use the Agent tool:
- If you want to read a specific file path, use the Read tool or the Glob tool instead of the Agent tool, to find the match more quickly
- If you are searching for a specific class definition like "class Foo", use the Glob tool instead, to find the match more quickly
- If you are searching for code within a specific file or set of 2-3 files, use the Read tool instead of the Agent tool, to find the match more quickly
- Other tasks that are not related to the agent descriptions above


Usage notes:
- Always include a short description (3-5 words) summarizing what the agent will do"#;
/// The "launch multiple agents concurrently" bullet, present when the list is inline
/// AND the subscription is not `pro` (`prompt.ts:245-249`).
pub const AGENT_PROMPT_CONCURRENCY_BULLET: &str = r#"
- Launch multiple agents concurrently whenever possible, to maximize performance; to do that, use a single message with multiple tool uses"#;
/// Tail after the concurrency bullet, through the closing `</example>`.
pub const AGENT_PROMPT_TAIL_AFTER_CONCURRENCY: &str = r#"
- When the agent is done, it will return a single message back to you. The result returned by the agent is not visible to the user. To show the user the result, you should send a text message back to the user with a concise summary of the result.
- You can optionally run agents in the background using the run_in_background parameter. When an agent runs in the background, you will be automatically notified when it completes — do NOT sleep, poll, or proactively check on its progress. Continue with other work or respond to the user instead.
- **Foreground vs background**: Use foreground (default) when you need the agent's results before you can proceed — e.g., research agents whose findings inform your next steps. Use background when you have genuinely independent work to do in parallel.
- To continue a previously spawned agent, use SendMessage with the agent's ID or name as the `to` field. The agent resumes with its full context preserved. Each Agent invocation starts fresh — provide a complete task description.
- The agent's outputs should generally be trusted
- Clearly tell the agent whether you expect it to write code or just to do research (search, file reads, web fetches, etc.), since it is not aware of the user's intent
- If the agent description mentions that it should be used proactively, then you should try your best to use it without the user having to ask for it first. Use your judgement.
- If the user specifies that they want you to run agents "in parallel", you MUST send a single message with multiple Agent tool use content blocks. For example, if you need to launch both a build-validator agent and a test-runner agent in parallel, send a single message with both tool calls.
- You can optionally set `isolation: "worktree"` to run the agent in a temporary git worktree, giving it an isolated copy of the repository. The worktree is automatically cleaned up if the agent makes no changes; if changes are made, the worktree path and branch are returned in the result.

## Writing the prompt

Brief the agent like a smart colleague who just walked into the room — it hasn't seen this conversation, doesn't know what you've tried, doesn't understand why this task matters.
- Explain what you're trying to accomplish and why.
- Describe what you've already learned or ruled out.
- Give enough context about the surrounding problem that the agent can make judgment calls rather than just following a narrow instruction.
- If you need a short response, say so ("report in under 200 words").
- Lookups: hand over the exact command. Investigations: hand over the question — prescribed steps become dead weight when the premise is wrong.

Terse command-style prompts produce shallow, generic work.

**Never delegate understanding.** Don't write "based on your findings, fix the bug" or "based on the research, implement it." Those phrases push synthesis onto the agent instead of doing it yourself. Write prompts that prove you understood: include file paths, line numbers, what specifically to change.


Example usage:

<example_agent_descriptions>
"test-runner": use this agent after you are done writing code to run tests
"greeting-responder": use this agent to respond to user greetings with a friendly joke
</example_agent_descriptions>

<example>
user: "Please write a function that checks if a number is prime"
assistant: I'm going to use the Write tool to write the following code:
<code>
function isPrime(n) {
  if (n <= 1) return false
  for (let i = 2; i * i <= n; i++) {
    if (n % i === 0) return false
  }
  return true
}
</code>
<commentary>
Since a significant piece of code was written and the task was completed, now use the test-runner agent to run the tests
</commentary>
assistant: Uses the Agent tool to launch the test-runner agent
</example>

<example>
user: "Hello"
<commentary>
Since the user is greeting, use the greeting-responder agent to respond with a friendly joke
</commentary>
assistant: "I'm going to use the Agent tool to launch the greeting-responder agent"
</example>
"#;

/// The env var that overrides the list-delivery gate
/// (`src/tools/AgentTool/prompt.ts:60-62`, `isEnvTruthy` / `isEnvDefinedFalsy` over at
/// `src/utils/envUtils.ts:32-47`).
pub const AGENT_LIST_IN_MESSAGES_ENV: &str = "CLAUDE_CODE_AGENT_LIST_IN_MESSAGES";

/// The GrowthBook flag that decides the gate when the env var is absent
/// (`prompt.ts:63`, `getFeatureValue_CACHED_MAY_BE_STALE('tengu_agent_list_attach',
/// false)`). Measured default: `false`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const AGENT_LIST_ATTACH_FLAG: &str = "tengu_agent_list_attach";

/// Legacy's `isEnvDefinedFalsy` (`:39-47`) — note it is *defined*, so an unset variable
/// is false here too, which is what lets the flag below be consulted at all.
fn env_defined_falsy(raw: Option<&str>) -> bool {
    match raw {
        None => false,
        Some(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
    }
}

/// [`should_inject_agent_list_in_messages`] with both inputs named, so the precedence is
/// testable without mutating process state other tests read.
pub fn should_inject_agent_list_for(env_raw: Option<&str>, flag_value: bool) -> bool {
    // Reuses the module's existing `isEnvTruthy` port (`env_truthy`) rather than
    // redefining it: the accept-list is one contract, not two.
    if env_truthy(env_raw.map(str::to_owned)) {
        return true;
    }
    if env_defined_falsy(env_raw) {
        return false;
    }
    flag_value
}

/// `shouldInjectAgentListInMessages()` (`prompt.ts:59-64`). The flag has no reachable
/// flagging service in this build, so it contributes its measured default (`false`);
/// the env override is live. When this returns true the roster is expected to travel as
/// an `agent_listing_delta` attachment — whose RENDERER is ported
/// (`rust/attachments.rs:7067`) but whose PRODUCER is not, see the lane NOTES — so the
/// description goes short while nothing carries the list.
pub fn should_inject_agent_list_in_messages() -> bool {
    should_inject_agent_list_for(
        std::env::var(AGENT_LIST_IN_MESSAGES_ENV).ok().as_deref(),
        false,
    )
}

/// `getToolsDescription()` (`prompt.ts:15-37`). The four branches are mutually
/// exclusive in exactly this order; an allowlist filtered to nothing renders `None`, not
/// `All tools`.
pub fn agent_tools_description(definition: &AgentDefinition) -> String {
    let allow = definition.tools.as_deref().unwrap_or(&[]);
    let deny = definition.disallowed_tools.as_deref().unwrap_or(&[]);
    let has_allow = !allow.is_empty();
    let has_deny = !deny.is_empty();
    if has_allow && has_deny {
        let effective: Vec<&String> = allow
            .iter()
            .filter(|tool| !deny.iter().any(|denied| denied == *tool))
            .collect();
        return if effective.is_empty() {
            "None".to_owned()
        } else {
            effective
                .iter()
                .map(|tool| tool.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
    }
    if has_allow {
        return allow
            .iter()
            .map(|tool| tool.as_str())
            .collect::<Vec<_>>()
            .join(", ");
    }
    if has_deny {
        return format!(
            "All tools except {}",
            deny.iter()
                .map(|tool| tool.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    "All tools".to_owned()
}

/// `formatAgentLine()` (`prompt.ts:43-46`). `when_to_use` is interpolated verbatim, so
/// an embedded newline in it (the fixture's `reviewer` entry has one) breaks the line —
/// that is legacy's behaviour and the reason the fixture carries it.
pub fn agent_prompt_line(definition: &AgentDefinition) -> String {
    format!(
        "- {}: {} (Tools: {})",
        definition.agent_type,
        definition.when_to_use,
        agent_tools_description(definition)
    )
}

/// The roster body: `effectiveAgents.map(formatAgentLine).join('\n')` (`prompt.ts:199`).
/// An empty roster renders to the empty string, which is the shape of the existing
/// empty-roster golden row.
pub fn agent_prompt_roster_lines(roster: &[AgentDefinition]) -> String {
    roster
        .iter()
        .map(agent_prompt_line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// `getPrompt()` for the cell documented on [`AGENT_PROMPT_HEAD`], with the
/// list-delivery gate stated explicitly.
pub fn agent_prompt_description_for(
    roster: &[AgentDefinition],
    list_via_attachment: bool,
) -> String {
    if list_via_attachment {
        // No roster inline, and the concurrency bullet moves to the attachment message
        // (`prompt.ts:196-197`, `:245-249`).
        format!(
            "{}{}{}{}",
            agent_prompt_head_without_list(),
            AGENT_PROMPT_LIST_VIA_ATTACHMENT,
            AGENT_PROMPT_TAIL_BEFORE_CONCURRENCY,
            AGENT_PROMPT_TAIL_AFTER_CONCURRENCY
        )
    } else {
        format!(
            "{}{}{}{}{}",
            AGENT_PROMPT_HEAD,
            agent_prompt_roster_lines(roster),
            AGENT_PROMPT_TAIL_BEFORE_CONCURRENCY,
            AGENT_PROMPT_CONCURRENCY_BULLET,
            AGENT_PROMPT_TAIL_AFTER_CONCURRENCY
        )
    }
}

/// [`AGENT_PROMPT_HEAD`] with its trailing list heading removed — the two arms share
/// everything before the list section, and re-slicing at call time would let the
/// heading and the body drift apart silently.
fn agent_prompt_head_without_list() -> &'static str {
    AGENT_PROMPT_HEAD
        .strip_suffix(AGENT_PROMPT_LIST_INLINE_HEADING)
        .unwrap_or(AGENT_PROMPT_HEAD)
}

/// The heading that introduces the inline roster, i.e. the tail of
/// [`AGENT_PROMPT_HEAD`].
pub const AGENT_PROMPT_LIST_INLINE_HEADING: &str =
    "Available agent types and the tools they have access to:\n";

/// [`agent_prompt_description_for`] with the gate read the way legacy reads it.
pub fn agent_prompt_description(roster: &[AgentDefinition]) -> String {
    agent_prompt_description_for(roster, should_inject_agent_list_in_messages())
}

/// Keep the advertised roster in both tool formats whenever the session replaces it.
pub(crate) fn set_agent_tool_roster(tool: &mut ToolDefinition, roster: &[AgentDefinition]) {
    tool.description = agent_prompt_description(roster);
    let mut brief = String::from(concat!(
        "Delegate a self-contained task that benefits from a specialized agent. Supply a short ",
        "description and a prompt covering the goal, relevant context, expected result and whether ",
        "changes are requested. Unspecified subagent_type selects general-purpose. Launch independent ",
        "assignments together. Foreground runs return their result, and background runs notify you ",
        "when complete. Each new run starts fresh. Use the reported result to answer the user.\n\n"
    ));
    // The function-calling providers do not emit agent_listing_delta attachments.
    brief.push_str(AGENT_PROMPT_LIST_INLINE_HEADING);
    brief.push_str(&agent_prompt_roster_lines(roster));
    tool.function_description = Some(brief.into());
}

pub(super) fn session_tool_definition(swarms_enabled: bool) -> ToolDefinition {
    let roster = agent_prompt_roster(&default_roster(), &[], None, &[]);
    let mut tool = agent_tool_definition_for(AGENT_TOOL_DESCRIPTION, swarms_enabled);
    set_agent_tool_roster(&mut tool, &roster);
    tool
}

/// The `Agent` tool's advertised prompt for the session's default roster — the caller
/// the API wiring needs.
///
/// Legacy hands `prompt()` the session's `agents` array (`src/utils/api.ts:174`) after
/// the MCP-requirement and deny-rule filters (`AgentTool.tsx:215-218`). At the
/// built-in-pool seam no MCP tools are known and the permission context is the empty
/// one, so the faithful projection is `agent_prompt_roster(defaults, [], None, [])`:
/// `mcpServersWithTools` is `[]`, `allowedAgentTypes` is undefined, and nothing is
/// denied yet. A caller that DOES have those three inputs should pass the roster to
/// [`agent_prompt_description_for`] instead of using this.
///
/// Routing through [`agent_prompt_roster`] rather than [`default_roster`] is also what
/// drops an agent whose `requiredMcpServers` are absent, so the description cannot
/// advertise a type the tool would then refuse to spawn.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn agent_prompt_description_default() -> String {
    let roster = agent_prompt_roster(&default_roster(), &[], None, &[]);
    agent_prompt_description(&roster)
}

/// Legacy `AgentTool.description()` (`AgentTool.tsx:230-232`). Named with the
/// tool prefix every other submodule of `tools::` uses for its constant.
pub const AGENT_TOOL_DESCRIPTION: &str = "Launch a new agent";

/// The advertised definition: short legacy description, swarm-filtered schema.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn agent_tool_definition() -> ToolDefinition {
    agent_tool_definition_for(AGENT_TOOL_DESCRIPTION, false)
}

/// The definition the API layer should advertise.
///
/// Both arguments are things legacy reads from outside this module:
///
/// * `description` — legacy sends `tool.prompt()` (`src/utils/api.ts:171`), the
///   roster-dependent body built by `src/tools/AgentTool/prompt.ts` from
///   [`agent_prompt_roster`]. Pass [`AGENT_TOOL_DESCRIPTION`] until that prompt
///   is wired.
/// * `swarms_enabled` — `filterSwarmFieldsFromSchema` (`src/utils/api.ts:163-167`)
///   deletes [`SWARM_FIELDS`] from `properties` when `isAgentSwarmsEnabled()` is
///   false. It rewrites `properties` only, never `required`, which is why those
///   three keys are absent from `required` in the measured schema either way.
pub fn agent_tool_definition_for(description: &str, swarms_enabled: bool) -> ToolDefinition {
    let schema = if swarms_enabled {
        input_schema()
    } else {
        input_schema_without_swarm_fields()
    };
    ToolDefinition::new(AGENT_TOOL_NAME, description, schema)
}

/// See [`agent_tool_definition_for`].
pub fn input_schema_without_swarm_fields() -> Value {
    let mut schema = input_schema();
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for field in SWARM_FIELDS {
            properties.remove(*field);
        }
    }
    schema
}

/// The Agent-schema fields hidden when `isAgentSwarmsEnabled()` is false
/// (`src/utils/api.ts:101` — `SWARM_FIELDS_BY_TOOL[AGENT_TOOL_NAME]`).
pub const SWARM_FIELDS: &[&str] = &["name", "team_name", "mode"];

/// The local Agent schema, based on the measured legacy schema.
///
/// For the unchanged fields, the expressions at `AgentTool.tsx:82-125` were
/// copied verbatim into a probe and run through `zod/v4`'s `toJSONSchema` — the
/// converter `src/utils/zodToJsonSchema.ts:20` applies to every tool schema — /// on this machine (bun 1.4.0, cached zod 4.3.6), with the tree's compile-time
/// constants measured rather than assumed:
///
/// * `KAIROS=false` → `.omit({cwd: true})` applies (`:111`), so `cwd` is gone.
/// * `FORK_SUBAGENT=false` and `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS` unset → ///   the second `.omit` at `:122` does not apply, so `run_in_background` stays.
/// * `"external" === 'ant'` is false → `isolation` is `z.enum(['worktree'])`,
///   without `remote` (`:99`).
/// * `permissionModeSchema()` (`src/utils/permissions/PermissionMode.ts:21`)
///   resolves through `src/types/permissions.ts:16-38`, where
///   `TRANSCRIPT_CLASSIFIER=false` drops `auto`, leaving the five external
///   modes in that file's order.
///
/// The local runner accepts an exact `model` or a configured `model_tier`,
/// and an optional `effort` level. The remaining fields follow the measured schema.
/// Key order is not carried through: `serde_json`'s default `Map` is a
/// `BTreeMap` (this crate does not turn on `preserve_order`), so an object's
/// keys come back sorted whatever order the literal had — the same is true of
/// every other tool schema in `rust/tools/`. Arrays *are* ordered, so
/// `required` and the enums keep the measured sequence.
///
/// The `$schema` key `toJSONSchema` emits is left out deliberately: it does
/// reach legacy's wire object (`src/utils/api.ts:157-177` copies it unchanged),
/// but every other definition in `rust/tools/` carries the bare JSON-Schema
/// body, the key does not affect validation, and dropping it keeps one
/// convention across the table.
pub fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "description": {
                "type": "string",
                "description": "A short (3-5 word) description of the task"
            },
            "prompt": {
                "type": "string",
                "description": "The task for the agent to perform"
            },
            "subagent_type": {
                "description": "The type of specialized agent to use for this task",
                "type": "string"
            },
            "model": {
                "description": "Optional exact model ID on the current provider, instead of model_tier. Use 'inherit' to select the parent explicitly. Use model_tier for a configured tier, even if a model ID has the same spelling.",
                "type": "string",
                "minLength": 1,
                "pattern": "^[^\\s\\u0000-\\u001f\\u007f-\\u009f]+$"
            },
            "model_tier": {
                "description": "Optional configured model tier on the current provider, instead of an exact model. Do not combine with model. Omit both to use the definition or parent selection.",
                "type": "string",
                "enum": crate::model_tiers::ModelTier::ALL.map(|tier| tier.as_str())
            },
            "effort": {
                "description": "Optional reasoning effort for this run. Omit to use the agent definition's effort or the parent's selection. Cannot enable thinking when the parent has turned it off.",
                "type": "string",
                "enum": ["none", "low", "medium", "high", "xhigh", "max"]
            },
            "run_in_background": {
                "description": "Set to true to run this agent in the background. You will be notified when it completes.",
                "type": "boolean"
            },
            "name": {
                "description": "Name for the spawned agent. Makes it addressable via SendMessage({to: name}) while running.",
                "type": "string"
            },
            "team_name": {
                "description": "Team name for spawning. Uses current team context if omitted.",
                "type": "string"
            },
            "mode": {
                "description": "Permission mode for spawned teammate (e.g., \"plan\" to require plan approval).",
                "type": "string",
                "enum": ["acceptEdits", "bypassPermissions", "default", "dontAsk", "plan"]
            },
            "isolation": {
                "description": "Isolation mode. \"worktree\" creates a temporary git worktree so the agent works on an isolated copy of the repo.",
                "type": "string",
                "enum": ["worktree"]
            }
        },
        "required": ["description", "prompt"],
        "not": {"required": ["model", "model_tier"]},
        "additionalProperties": false
    })
}

/// The schema keys in one place, so [`input_fields`] cannot drift from
/// [`input_schema`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const REQUIRED_FIELDS: &[&str] = &["description", "prompt"];
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OPTIONAL_FIELDS: &[&str] = &[
    "subagent_type",
    "model",
    "model_tier",
    "effort",
    "run_in_background",
    "name",
    "team_name",
    "mode",
    "isolation",
];

/// The `input_fields` entry for the Agent tool: always `None`.
///
/// Two reasons, and they have to be read together:
///
/// * `AgentTool` builds its schema with `z.object`, not `z.strictObject`
///   (`AgentTool.tsx:82`, `:93`). Zod v4's default object mode *strips* unknown
///   keys rather than rejecting them, so a field the model sends that is not in
///   the advertised schema is dropped, not an error. `additionalProperties:
///   false` in [`input_schema`] is what the *converter* emits for strip mode,
///   not a validation promise — so rejecting here would invent an error legacy
///   does not produce. `SendMessage` is a `z.object` too and returns `None` for
///   the same reason (`super::input_fields`).
/// * `cwd` is the concrete case. `inputSchema` `.omit`s it out under
///   `KAIROS=false` so the model never sees it, but `AgentToolInput` always
///   declares it (`:132-138`) and `call()` destructures and honours it. Rust's
///   [`parse_agent_tool_input`] does the same, so a `cwd` that arrives must be
///   accepted rather than rejected as undocumented.
///
/// Required-field enforcement therefore lives in
/// [`parse_agent_tool_input`], which rejects a missing or empty `description`/
/// `prompt` — i.e. the two [`REQUIRED_FIELDS`] are still required.
pub fn input_fields(name: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    // The Agent tool is the only name this module claims, and it claims no
    // strict key set. See the doc comment.
    let _ = name;
    None
}

/// The keys the local `AgentToolInput` accepts, whether or not the
/// advertised schema shows them: [`OPTIONAL_FIELDS`] plus `cwd`, which
/// `inputSchema` omits under `KAIROS=false` but `call()` still honours.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const ACCEPTED_FIELDS: &[&str] = &[
    "description",
    "prompt",
    "subagent_type",
    "model",
    "model_tier",
    "effort",
    "run_in_background",
    "name",
    "team_name",
    "mode",
    "isolation",
    "cwd",
];

/// Shared-handle form the executor stores, so a forked executor can run an
/// Agent call without `SubagentRunner` having to be `Clone`.
pub type RunnerHandle = Arc<dyn SubagentRunner + Send + Sync>;

/// `aliases: [LEGACY_AGENT_TOOL_NAME]` (`AgentTool.tsx:228`): a call named
/// `Task` routes here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TOOL_ALIASES: &[&str] = &[crate::agents::LEGACY_AGENT_TOOL_NAME];

/// `maxResultSizeChars: 100_000` (`AgentTool.tsx:229`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_RESULT_SIZE_CHARS: usize = 100_000;

// ---------------------------------------------------------------------------
// `SendMessage`'s in-process resume branch (`SendMessageTool.ts:790-885`)
// ---------------------------------------------------------------------------

/// `toAgentId` (`src/types/ids.ts:42-44`) for the id shapes this port can have
/// produced. Legacy validates `a` + optional `<label>-` + 16 hex; this port's
/// `agents::create_agent_id` returns `agent-<32 hex>`, and a resumed transcript
/// from the legacy CLI may still carry the older shape.
fn looks_like_agent_id(value: &str) -> bool {
    fn hex(value: &str, len: usize) -> bool {
        value.len() == len && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    }
    if let Some(rest) = value.strip_prefix("agent-") {
        return hex(rest, 32);
    }
    let Some(rest) = value.strip_prefix('a') else {
        return false;
    };
    if hex(rest, 16) {
        return true;
    }
    // The legacy CLI's labelled form is `a-<label>-<16 hex>`; a transcript
    // written by it must still route to the resume branch, or SendMessage
    // silently falls through to the teammate mailbox and the agent never sees
    // the message. The separator is required, and the label between it and
    // the hex suffix cannot be empty (`a--<hex>` is not an id).
    let Some(rest) = rest.strip_prefix('-') else {
        return false;
    };
    match rest.rsplit_once('-') {
        Some((label, suffix)) => {
            // The label is model-controlled (SendMessage `to`) and reaches
            // path construction, so keep it to the legacy alphabet: letters,
            // digits, '_' and '-'. No dots or separators.
            !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
                && hex(suffix, 16)
        }
        None => false,
    }
}

/// The parent thread's replacement map, read from the Rust-native session file
/// main.rs bound as `agent_parent_transcript`.
///
/// Legacy passes the LIVE `toolUseContext.contentReplacementState`. This port's
/// live state lives on `ToolRegistry`, one layer above the tool executor, while
/// the records it was provisioned from are persisted in the session file
/// (`SessionState::record_content_replacements` on every budget pass). The map
/// is the same one: `Session::content_replacement_records` returns the exact
/// string each result was replaced with, which is all
/// `reconstructForSubagentResume` reads from the parent state. `None` means the
/// session file is unreadable/absent (no persistence, so no parent state);
/// `Some(empty)` is a readable session that recorded no replacement — the
/// feature was on but nothing needed replacing.
fn parent_replacement_map(session_path: &str) -> Option<BTreeMap<String, String>> {
    if session_path.trim().is_empty() {
        return None;
    }
    let contents = std::fs::read_to_string(session_path).ok()?;
    let stripped = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
    let session: crate::session::Session = serde_json::from_str(stripped).ok()?;
    Some(
        session
            .content_replacement_records()
            .into_iter()
            .filter(|record| !record.tool_use_id.is_empty())
            .map(|record| (record.tool_use_id, record.replacement))
            .collect(),
    )
}

/// `SendMessageTool.ts:790-885`'s in-process branch, executed at the point the
/// `SendMessage` tool itself runs.
///
/// The route is taken only when `to` names an existing `local_agent` task or is
/// shaped like an agent id; a plain teammate name keeps the mailbox path
/// untouched. A task still `running` is deliberately NOT queued: this port has
/// no in-process teammate turn loop to deliver a pending message to
/// (`swarm/runner.rs` records that gap), so the call falls through to the
/// mailbox exactly as it did before — a queued message that nobody drains would
/// be a false success.
///
/// The returned JSON is legacy's `mapToolResultToToolResultBlockParam`
/// (`JSON.stringify({success, message})`). A failed resume is `success: false`
/// in a *successful* tool result, because legacy catches the throw and returns
/// data rather than an error.
impl super::LocalTools {
    /// Refresh the installed runner before dispatching a new local child.
    pub fn set_subagent_parent_turn(&mut self, model: String, options: &crate::api::RichOptions) {
        if let Some(runner) = &self.subagent_runner {
            runner.set_parent_turn(model.clone(), options);
        }
        self.set_team_lead_model(model);
    }

    /// Attach legacy's completed-Agent block array to the executor's existing
    /// structured-result handoff. The caller in `tools::mod` invokes this after
    /// `run_agent_tool`, keeping the generic `Result<String>` dispatch intact.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn set_agent_result_blocks(&mut self, result: &AgentToolResult) {
        self.pending_content_blocks = Some(completed_tool_result_blocks(result));
    }

    pub fn try_resume_in_process_agent(&mut self, call: &ToolCall) -> Option<ToolResult> {
        let to = call.input.get("to")?.as_str()?;
        let message = call.input.get("message")?.as_str()?.to_owned();
        if to == "*" || to.contains('@') {
            return None;
        }
        // This port has no `agentNameRegistry`; an in-process agent is only
        // addressable by the id `TaskOutput` reports. Returning before
        // `background_tasks()` keeps a plain teammate message from creating the
        // task directory as a side effect.
        if !looks_like_agent_id(to) {
            return None;
        }
        let tasks = self.background_tasks().ok()?;
        let task = tasks.get(to);
        if let Some(task) = &task
            && (task.task_type != "local_agent" || task.status == "running")
        {
            // Running agents have no pending-message queue in this tree; any
            // other task type is not an agent.
            return None;
        }
        let spawner = self.background_spawner.clone()?;
        let roster = match &self.agent_roster {
            Some(roster) => roster.clone(),
            None => {
                let roster = default_roster();
                self.agent_roster = Some(roster.clone());
                roster
            }
        };
        let description = task
            .as_ref()
            .map(|task| task.description.clone())
            .unwrap_or_else(|| "(resumed)".to_owned());
        let output_file = tasks.output_path(to);
        let plan = AgentResumePlan {
            agent_id: to.to_owned(),
            parent_tool_use_id: crate::tty::agent_tool_use_id_for_agent(to),
            prompt: message.clone(),
            description: Some(description.clone()),
            roster,
            available_tools: self.advertised_tool_names(),
            cwd: self.workspace.root().to_path_buf(),
            permission_mode: Some(self.plan_mode().as_str().to_owned()),
            parent_session_id: self.session_id.clone().unwrap_or_default(),
            parent_transcript_path: self.agent_parent_transcript.clone(),
            parent_replacements: parent_replacement_map(&self.agent_parent_transcript),
            budget: ResumeBudget {
                limit: crate::tools::tool_result_budget::get_per_message_budget_limit(None),
                skip_tool_names: crate::tools::tool_result_budget::skip_tool_names(&["Read"]),
                tool_results_dir: self.tool_results_directory(),
            },
            output_file: output_file.clone(),
        };
        // `registerAsyncAgent` (`LocalToolsTask`): the task entry exists before
        // the worker starts, and a relaunch replaces the terminal entry.
        let mut running = RunningTask::new(to.to_owned(), "local_agent", &description, &message);
        running.prompt = Some(message);
        running.output_file = Some(output_file.clone());
        let reservation = match tasks.reserve_agent_resume(running) {
            Ok(reservation) => reservation,
            Err(error) => {
                return Some(ToolResult::success(
                    call.id.clone(),
                    send_message_json(
                        false,
                        &format!("Agent \"{to}\" is stopped and could not be resumed: {error}"),
                    ),
                ));
            }
        };
        match spawner
            .resume_background(&plan, &tasks)
            .and_then(|_| reservation.commit())
        {
            Ok(()) => Some(ToolResult::success(
                call.id.clone(),
                send_message_json(
                    true,
                    &if task.is_some() {
                        format!(
                            "Agent \"{to}\" was stopped ({}); resumed it in the background with your message. You'll be notified when it finishes. Output: {}",
                            task.as_ref()
                                .map(|task| task.status.as_str())
                                .unwrap_or("stopped"),
                            output_file.display()
                        )
                    } else {
                        format!(
                            "Agent \"{to}\" had no active task; resumed from transcript in the background with your message. You'll be notified when it finishes. Output: {}",
                            output_file.display()
                        )
                    },
                ),
            )),
            Err(error) => {
                let message = if let Some(task) = &task {
                    format!(
                        "Agent \"{to}\" is stopped ({}) and could not be resumed: {error}",
                        task.status
                    )
                } else {
                    format!(
                        "Agent \"{to}\" is registered but has no transcript to resume. It may have been cleaned up. ({error})"
                    )
                };
                Some(ToolResult::success(
                    call.id.clone(),
                    send_message_json(false, &message),
                ))
            }
        }
    }
}

/// `JSON.stringify({success, message})` in legacy's insertion order. serde_json's
/// default map sorts keys, which would put `message` before `success`; the
/// result block is model-facing text, so the order is kept.
fn send_message_json(success: bool, message: &str) -> String {
    let quoted = serde_json::to_string(message).unwrap_or_else(|_| "\"\"".to_owned());
    format!("{{\"success\":{success},\"message\":{quoted}}}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{
        AgentSource, SubagentOutcome, SubagentRequest, built_in_agents, parse_agent_tool_input,
        run_subagent,
    };
    use anyhow::bail;
    use serde_json::json;
    use std::io::Write as _;

    #[test]
    fn agent_schema_advertises_model_tier_separately_from_raw_model() {
        let measured = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": "A short (3-5 word) description of the task"
                },
                "prompt": {
                    "type": "string",
                    "description": "The task for the agent to perform"
                },
                "subagent_type": {
                    "description": "The type of specialized agent to use for this task",
                    "type": "string"
                },
                "model": {
                    "description": "Optional model override for this agent. Takes precedence over the agent definition's model frontmatter. If omitted, uses the agent definition's model, or inherits from the parent.",
                    "type": "string",
                    "enum": ["sonnet", "opus", "haiku"]
                },
                "run_in_background": {
                    "description": "Set to true to run this agent in the background. You will be notified when it completes.",
                    "type": "boolean"
                },
                "name": {
                    "description": "Name for the spawned agent. Makes it addressable via SendMessage({to: name}) while running.",
                    "type": "string"
                },
                "team_name": {
                    "description": "Team name for spawning. Uses current team context if omitted.",
                    "type": "string"
                },
                "mode": {
                    "description": "Permission mode for spawned teammate (e.g., \"plan\" to require plan approval).",
                    "type": "string",
                    "enum": ["acceptEdits", "bypassPermissions", "default", "dontAsk", "plan"]
                },
                "isolation": {
                    "description": "Isolation mode. \"worktree\" creates a temporary git worktree so the agent works on an isolated copy of the repo.",
                    "type": "string",
                    "enum": ["worktree"]
                }
            },
            "required": ["description", "prompt"],
            "additionalProperties": false
        });
        let mut expected = measured;
        expected.as_object_mut().unwrap().remove("$schema");
        expected["properties"]
            .as_object_mut()
            .unwrap()
            .remove("model");
        let mut actual = input_schema();
        assert_eq!(
            actual.as_object_mut().unwrap().remove("not"),
            Some(json!({"required":["model","model_tier"]}))
        );
        let fields = actual["properties"].as_object_mut().unwrap();
        let tier = fields.remove("model_tier").unwrap();
        assert_eq!(tier["type"], "string");
        assert_eq!(tier["enum"], json!(["fast", "balance", "quality"]));
        let model = fields.remove("model").unwrap();
        assert_eq!(model["type"], "string");
        assert!(model.get("enum").is_none());
        let effort = fields.remove("effort").unwrap();
        assert_eq!(
            effort["enum"],
            json!(["none", "low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(actual, expected);
        // Arrays keep their order, so these pin the measured sequence.
        assert_eq!(input_schema()["required"], json!(["description", "prompt"]));
        assert_eq!(
            input_schema()["properties"]["mode"]["enum"],
            json!([
                "acceptEdits",
                "bypassPermissions",
                "default",
                "dontAsk",
                "plan"
            ])
        );
        // `cwd` is `.omit`-ed under KAIROS=false; `remote` is ant-only.
        assert!(input_schema()["properties"].get("cwd").is_none());
        assert_eq!(
            input_schema()["properties"]["isolation"]["enum"],
            json!(["worktree"])
        );
        assert!(input_schema().get("$schema").is_none());
    }

    /// Agent claims no strict key set (it is a `z.object`), and the fields the
    /// parser accepts are exactly the advertised ones plus `cwd`.
    #[test]
    fn input_fields_declines_a_closed_key_set() {
        assert_eq!(input_fields(AGENT_TOOL_NAME), None);
        assert_eq!(input_fields("Read"), None);
        let mut expected = input_schema()["properties"]
            .as_object()
            .expect("properties")
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        expected.push("cwd".to_owned());
        expected.sort();
        let mut accepted = ACCEPTED_FIELDS
            .iter()
            .map(|key| (*key).to_owned())
            .collect::<Vec<_>>();
        accepted.sort();
        assert_eq!(
            accepted, expected,
            "ACCEPTED_FIELDS must be exactly the advertised keys plus cwd"
        );
        assert_eq!(REQUIRED_FIELDS, ["description", "prompt"]);
        assert!(!OPTIONAL_FIELDS.contains(&"cwd"));
    }

    #[test]
    fn swarm_filter_drops_exactly_the_three_swarm_properties() {
        let full = agent_tool_definition_for(AGENT_TOOL_DESCRIPTION, true);
        let filtered = agent_tool_definition_for(AGENT_TOOL_DESCRIPTION, false);
        assert_eq!(full.name, AGENT_TOOL_NAME);
        assert_eq!(filtered.name, AGENT_TOOL_NAME);
        assert_eq!(full.description, "Launch a new agent");
        for field in SWARM_FIELDS {
            assert!(
                full.input_schema["properties"].get(*field).is_some(),
                "swarm build should keep {field}"
            );
            assert!(
                filtered.input_schema["properties"].get(*field).is_none(),
                "filtered build should drop {field}"
            );
        }
        // `filterSwarmFieldsFromSchema` rewrites `properties` only.
        assert_eq!(
            filtered.input_schema["required"],
            full.input_schema["required"]
        );
        assert_eq!(
            filtered.input_schema["additionalProperties"],
            full.input_schema["additionalProperties"]
        );
        // And the default advertisement is the filtered form: swarms are off
        // unless the session opts in.
        assert_eq!(
            agent_tool_definition().input_schema,
            filtered.input_schema,
            "the default advertisement must not leak swarm fields"
        );
    }

    #[test]
    fn resolves_mcp_server_names_from_the_lossy_spelling() {
        let names = [
            "Read".to_owned(),
            "mcp__github__get_issue".to_owned(),
            "mcp__plugin:demo:fixture__fixture_echo".to_owned(),
            "mcp__github__list_prs".to_owned(),
            "mcp____odd".to_owned(),
        ];
        assert_eq!(
            mcp_servers_with_tools(&names.map(String::from)),
            ["github", "plugin:demo:fixture"]
        );
        assert!(mcp_servers_with_tools(&["Read".to_owned(), "Bash".to_owned()]).is_empty());
    }

    /// `resolveTeamName`: undefined unless swarms are on; argument wins over the
    /// session team; a blank argument does not count.
    #[test]
    fn team_name_resolution_follows_resolveTeamName() {
        assert_eq!(
            resolve_team_name(Some("t"), Some("s"), false),
            None,
            "gate off means no team at all"
        );
        assert_eq!(
            resolve_team_name(Some("t"), Some("s"), true).as_deref(),
            Some("t")
        );
        assert_eq!(
            resolve_team_name(None, Some("s"), true).as_deref(),
            Some("s")
        );
        assert_eq!(
            resolve_team_name(Some("   "), Some("s"), true).as_deref(),
            Some("s"),
            "blank argument falls through to the session team"
        );
        assert_eq!(resolve_team_name(None, None, true), None);
    }

    fn context() -> AgentRunContext {
        AgentRunContext {
            cwd: PathBuf::from("."),
            parent_session_id: "parent".to_owned(),
            ..AgentRunContext::default()
        }
    }

    /// `isEnvTruthy` is an allowlist, so anything but 1/true/yes/on is falsey.
    #[test]
    fn env_truthy_matches_legacy_isEnvTruthy() {
        for truthy in ["1", "true", "yes", "on", " TRUE ", "Yes"] {
            assert!(
                env_truthy(Some(truthy.to_owned())),
                "{truthy:?} must be truthy"
            );
        }
        for falsey in ["0", "false", "no", "off", "", "  ", "maybe", "banana"] {
            assert!(
                !env_truthy(Some(falsey.to_owned())),
                "{falsey:?} must be falsey"
            );
        }
        assert!(!env_truthy(None));
    }

    struct Echo;

    impl SubagentRunner for Echo {
        fn run(&self, _request: &SubagentRequest) -> anyhow::Result<SubagentOutcome> {
            Ok(SubagentOutcome {
                content: vec![crate::agents::SubagentTextBlock {
                    text: "done".to_owned(),
                }],
                total_tool_use_count: 2,
                total_duration_ms: 5,
                ..SubagentOutcome::default()
            })
        }
    }

    struct Boom;

    impl SubagentRunner for Boom {
        fn run(&self, _request: &SubagentRequest) -> anyhow::Result<SubagentOutcome> {
            bail!("provider exploded")
        }
    }

    fn input(extra: Value) -> Value {
        let mut base = json!({"description": "do it", "prompt": "the work"});
        if let (Some(map), Some(add)) = (base.as_object_mut(), extra.as_object()) {
            for (key, value) in add {
                map.insert(key.clone(), value.clone());
            }
        }
        base
    }

    /// The refusal texts are the legacy throw strings, byte for byte.
    #[test]
    fn refusals_carry_the_legacy_throw_text() {
        assert_eq!(
            AgentRefusal::TeamsNotAvailable.message(),
            "Agent Teams is not yet available on your plan."
        );
        assert_eq!(
            AgentRefusal::TeammateCannotNest.message(),
            "Teammates cannot spawn other teammates — the team roster is flat. To spawn a subagent instead, omit the `name` parameter."
        );
        assert_eq!(
            AgentRefusal::InProcessTeammateNoBackground {
                reason: "Use run_in_background=false for synchronous subagents.".to_owned(),
            }
            .message(),
            "In-process teammates cannot spawn background agents. Use run_in_background=false for synchronous subagents."
        );
        assert_eq!(
            AgentRefusal::ForkInsideFork.message(),
            "Fork is not available inside a forked worker. Complete your task directly using your tools."
        );
        assert_eq!(
            AgentRefusal::Denied {
                agent_type: "Explore".into(),
                rule_source: None
            }
            .message(),
            "Agent type 'Explore' has been denied by permission rule 'Agent(Explore)' from settings."
        );
        assert_eq!(
            AgentRefusal::NotFound {
                agent_type: "nope".into(),
                available: vec!["Explore".into(), "Plan".into()],
            }
            .message(),
            "Agent type 'nope' not found. Available agents: Explore, Plan"
        );
        assert_eq!(
            AgentRefusal::MissingMcpServers {
                agent_type: "db".into(),
                missing: vec!["pg".into()],
                servers_with_tools: vec![],
            }
            .message(),
            "Agent type 'db' requires MCP servers matching: pg. MCP servers with tools: none. Use /mcp to configure and authenticate the required MCP servers."
        );
    }

    /// No runner must never look like a run that happened.
    #[test]
    fn missing_runner_is_a_failure_not_an_empty_success() {
        let error = run_agent_tool(
            &input(json!({})),
            &context(),
            &built_in_agents(),
            None,
            None,
        )
        .expect_err("no runner must refuse");
        match error {
            AgentRefusal::NoRunner => {}
            other => panic!("expected NoRunner, got {}", other.message()),
        }
        assert!(error.message().contains("set_subagent_runner"));
    }

    #[test]
    fn a_plain_subagent_run_completes_through_the_runner() {
        let run = run_agent_tool(
            &input(json!({"subagent_type": "general-purpose"})),
            &context(),
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect("general-purpose must run");
        let AgentRun::Completed(result) = run else {
            panic!("expected a completed run");
        };
        assert_eq!(result.agent_type, "general-purpose");
        assert_eq!(result.total_tool_use_count, 2);
        let text = result.tool_result_text();
        assert!(text.contains("done"), "{text}");
        // The default type is general-purpose, exactly like `resolved_agent_type`.
        let defaulted = run_agent_tool(
            &input(json!({})),
            &context(),
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect("default type must run");
        match defaulted {
            AgentRun::Completed(result) => assert_eq!(result.agent_type, "general-purpose"),
            AgentRun::Background(_) => panic!("not a background run"),
        }
    }

    #[test]
    fn completed_result_mapper_preserves_legacy_text_blocks() {
        let result = AgentToolResult {
            agent_id: "a0123456789abcdef".to_owned(),
            agent_type: "general-purpose".to_owned(),
            status: crate::agents::AgentStatus::Completed,
            prompt: "the work".to_owned(),
            content: vec![
                crate::agents::SubagentTextBlock {
                    text: "first".to_owned(),
                },
                crate::agents::SubagentTextBlock {
                    text: "second".to_owned(),
                },
            ],
            total_tool_use_count: 3,
            total_duration_ms: 42,
            total_tokens: 120,
            usage: crate::agents::SubagentUsage::default(),
            worktree_path: None,
            worktree_branch: None,
            output_file: None,
            can_read_output_file: false,
        };
        let blocks = completed_tool_result_blocks(&result);
        assert_eq!(blocks.len(), 3, "two reports plus one trailer: {blocks:?}");
        assert_eq!(blocks[0], json!({"type": "text", "text": "first"}));
        assert_eq!(blocks[1], json!({"type": "text", "text": "second"}));
        assert_eq!(
            blocks[2]["text"].as_str().expect("trailer"),
            "agentId: a0123456789abcdef (use SendMessage with to: 'a0123456789abcdef' to continue this agent)\n<usage>total_tokens: 120\ntool_uses: 3\nduration_ms: 42</usage>"
        );
        assert_eq!(
            result.tool_result_text(),
            "first\nsecond\nagentId: a0123456789abcdef (use SendMessage with to: 'a0123456789abcdef' to continue this agent)\n<usage>total_tokens: 120\ntool_uses: 3\nduration_ms: 42</usage>"
        );
    }

    #[test]
    fn one_shot_and_empty_result_blocks_match_the_legacy_mapper() {
        let result = AgentToolResult {
            agent_id: String::new(),
            agent_type: "Explore".to_owned(),
            status: crate::agents::AgentStatus::Completed,
            prompt: String::new(),
            content: Vec::new(),
            total_tool_use_count: 0,
            total_duration_ms: 0,
            total_tokens: 0,
            usage: crate::agents::SubagentUsage::default(),
            worktree_path: None,
            worktree_branch: None,
            output_file: None,
            can_read_output_file: false,
        };
        assert_eq!(
            completed_tool_result_blocks(&result),
            vec![json!({
                "type": "text",
                "text": "(Subagent completed but returned no output.)"
            })]
        );
    }

    #[test]
    fn runner_failures_surface_verbatim() {
        let error = run_agent_tool(
            &input(json!({"subagent_type": "Explore"})),
            &context(),
            &built_in_agents(),
            Some(&Boom),
            None,
        )
        .expect_err("runner error must propagate");
        assert_eq!(error.message(), "provider exploded");
    }

    #[test]
    fn unknown_agent_type_lists_the_roster_it_searched() {
        let error = run_agent_tool(
            &input(json!({"subagent_type": "nope"})),
            &context(),
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect_err("unknown type must refuse");
        let message = error.message();
        assert!(
            message.starts_with("Agent type 'nope' not found."),
            "{message}"
        );
        assert!(message.contains("Explore"), "{message}");
    }

    /// `AgentTool.tsx:348-351`: a deny rule turns "not found" into "denied".
    #[test]
    fn deny_rule_reports_denial_rather_than_absence() {
        let mut context = context();
        context.denied_agent_types = vec!["Explore".to_owned()];
        let error = run_agent_tool(
            &input(json!({"subagent_type": "Explore"})),
            &context,
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect_err("denied type must refuse");
        assert_eq!(
            error.message(),
            "Agent type 'Explore' has been denied by permission rule 'Agent(Explore)' from settings."
        );
    }

    /// `AgentTool.tsx:340-344`: the `Agent(x,y)` cap.
    #[test]
    fn allowed_agent_types_caps_the_roster() {
        let mut context = context();
        context.allowed_agent_types = Some(vec!["Plan".to_owned()]);
        assert!(
            run_agent_tool(
                &input(json!({"subagent_type": "Explore"})),
                &context,
                &built_in_agents(),
                Some(&Echo),
                None,
            )
            .is_err(),
            "Explore is outside the cap"
        );
        assert!(
            run_agent_tool(
                &input(json!({"subagent_type": "Plan"})),
                &context,
                &built_in_agents(),
                Some(&Echo),
                None,
            )
            .is_ok()
        );
    }

    /// `AgentTool.tsx:262`: the raw `team_name` argument against the gate.
    #[test]
    fn team_name_without_swarms_is_the_plan_error() {
        let error = run_agent_tool(
            &input(json!({"team_name": "core"})),
            &context(),
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect_err("team_name without swarms must refuse");
        assert_eq!(
            error.message(),
            "Agent Teams is not yet available on your plan."
        );
        // With swarms on but no `name`, it is a plain subagent run.
        let mut enabled = context();
        enabled.swarms_enabled = true;
        assert!(
            run_agent_tool(
                &input(json!({"team_name": "core", "subagent_type": "Explore"})),
                &enabled,
                &built_in_agents(),
                Some(&Echo),
                None,
            )
            .is_ok()
        );
    }

    #[test]
    fn teammate_guards_match_their_line_numbers() {
        // `:272` — a teammate with a team passing `name`.
        let mut nesting = context();
        nesting.is_teammate = true;
        nesting.swarms_enabled = true;
        nesting.session_team_name = Some("core".to_owned());
        let error = run_agent_tool(
            &input(json!({"name": "worker"})),
            &nesting,
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect_err("nested teammate must refuse");
        assert!(
            error
                .message()
                .starts_with("Teammates cannot spawn other teammates"),
            "{}",
            error.message()
        );

        // `:278` — an in-process teammate may not background.
        let mut backgrounded = context();
        backgrounded.in_process_teammate = true;
        backgrounded.swarms_enabled = true;
        backgrounded.session_team_name = Some("core".to_owned());
        let error = run_agent_tool(
            &input(json!({"run_in_background": true, "subagent_type": "Explore"})),
            &backgrounded,
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect_err("in-process background must refuse");
        assert_eq!(
            error.message(),
            "In-process teammates cannot spawn background agents. Use run_in_background=false for synchronous subagents."
        );

        // `:361-362` — same prefix, but the cause is the definition, and legacy
        // names the agent type in the second sentence.
        let mut force_background = built_in_agents()
            .into_iter()
            .find(|agent| agent.agent_type == "Explore")
            .expect("Explore");
        force_background.background = true;
        let error = run_agent_tool(
            &input(json!({"subagent_type": "Explore"})),
            &backgrounded,
            &[force_background],
            Some(&Echo),
            None,
        )
        .expect_err("definition-forced background must refuse");
        assert_eq!(
            error.message(),
            "In-process teammates cannot spawn background agents. Agent 'Explore' has background: true in its definition."
        );
    }

    /// `AgentTool.tsx:284`: a resolved team plus `name` is a spawn, which the
    /// agent lane cannot complete. It must refuse, not report a `completed`.
    #[test]
    fn teammate_spawn_refuses_instead_of_faking_a_report() {
        let mut spawn = context();
        spawn.swarms_enabled = true;
        spawn.session_team_name = Some("core".to_owned());
        let error = run_agent_tool(
            &input(json!({"name": "worker", "subagent_type": "Explore"})),
            &spawn,
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect_err("spawn must refuse here");
        assert!(
            matches!(error, AgentRefusal::TeammateSpawnNeedsTeamDomain),
            "{}",
            error.message()
        );
        assert!(!error.message().is_empty());
    }

    #[test]
    fn fork_child_must_not_take_the_fork_route() {
        let mut fork = context();
        fork.fork_worker = true;
        // Omitting `subagent_type` is the fork route (`:329`).
        let error = run_agent_tool(
            &input(json!({})),
            &fork,
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect_err("fork route must refuse");
        assert_eq!(
            error.message(),
            "Fork is not available inside a forked worker. Complete your task directly using your tools."
        );
        // An explicit type is a normal run.
        assert!(
            run_agent_tool(
                &input(json!({"subagent_type": "Explore"})),
                &fork,
                &built_in_agents(),
                Some(&Echo),
                None,
            )
            .is_ok()
        );
    }

    /// Legacy accepts `isolation: "worktree"` for background runs because the
    /// async task runner owns cleanup (`AgentTool.tsx:976-1035`). The handle
    /// now carries the tree to that runner, so the run is accepted instead of
    /// refused; the sync path is unchanged.
    #[test]
    fn background_worktree_runs_are_accepted_and_carry_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.test")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.test")
                .status()
                .expect("git is on PATH");
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);

        let definition = built_in_agents()
            .into_iter()
            .find(|agent| agent.agent_type == "Explore")
            .expect("Explore");
        let input = parse_agent_tool_input(&json!({
            "subagent_type": "Explore",
            "description": "bg worktree",
            "prompt": "run",
            "isolation": "worktree",
            "run_in_background": true
        }))
        .expect("valid input");
        let options = crate::agents::SubagentRunOptions {
            cwd: repo.to_path_buf(),
            parent_session_id: "parent".to_owned(),
            ..crate::agents::SubagentRunOptions::default()
        };
        let outcome = run_subagent(&definition, &input, &options, &Echo, None)
            .expect("the run is accepted, not refused");
        let handle = outcome.expect_err("a background run returns a handle");
        let worktree = handle
            .worktree
            .expect("the handle carries the tree the executor must clean");
        assert!(
            worktree.path.starts_with(repo),
            "the tree lives under the repository: {}",
            worktree.path.display()
        );
        assert!(
            worktree
                .branch
                .as_deref()
                .is_some_and(|branch| branch.starts_with("worktree-")),
            "legacy's branch name: {:?}",
            worktree.branch
        );
        crate::agents::remove_agent_worktree(&worktree);
    }

    /// `AgentTool.tsx:367-409`. Note the roster lookup happens *before* the MCP
    /// check, so a missing server is reported as such rather than "not found".
    #[test]
    fn required_mcp_servers_are_checked_after_the_lookup() {
        let mut definition = built_in_agents()
            .into_iter()
            .find(|agent| agent.agent_type == "general-purpose")
            .expect("general-purpose");
        definition.agent_type = "needs-pg".to_owned();
        definition.required_mcp_servers = vec!["pg".to_owned()];
        let roster = vec![definition];

        let error = run_agent_tool(
            &input(json!({"subagent_type": "needs-pg"})),
            &context(),
            &roster,
            Some(&Echo),
            None,
        )
        .expect_err("missing server must refuse");
        assert_eq!(
            error.message(),
            "Agent type 'needs-pg' requires MCP servers matching: pg. MCP servers with tools: none. Use /mcp to configure and authenticate the required MCP servers."
        );

        let mut satisfied = context();
        satisfied.mcp_servers_with_tools = vec!["my-pg-server".to_owned()];
        assert!(
            run_agent_tool(
                &input(json!({"subagent_type": "needs-pg"})),
                &satisfied,
                &roster,
                Some(&Echo),
                None,
            )
            .is_ok(),
            "pattern matching is case-insensitive substring, like hasRequiredMcpServers"
        );
    }

    /// The prompt roster applies the MCP filter `call()` does not.
    #[test]
    fn prompt_roster_filters_mcp_requirements_call_does_not() {
        let mut gated = built_in_agents()
            .into_iter()
            .find(|agent| agent.agent_type == "general-purpose")
            .expect("general-purpose");
        gated.agent_type = "gated".to_owned();
        gated.required_mcp_servers = vec!["absent".to_owned()];
        let mut open = built_in_agents()
            .into_iter()
            .find(|agent| agent.agent_type == "Explore")
            .expect("Explore");
        open.agent_type = "open".to_owned();
        let roster = vec![gated, open];

        let prompt = agent_prompt_roster(&roster, &["other".to_owned()], None, &[]);
        let types: Vec<&str> = prompt
            .iter()
            .map(|agent| agent.agent_type.as_str())
            .collect();
        assert_eq!(types, ["open"], "prompt() hides agents it cannot satisfy");

        // `call()` still finds `gated` and reports the MCP requirement instead.
        let error = run_agent_tool(
            &input(json!({"subagent_type": "gated"})),
            &context(),
            &roster,
            Some(&Echo),
            None,
        )
        .expect_err("must report the server requirement");
        assert!(
            error.message().contains("requires MCP servers matching"),
            "{}",
            error.message()
        );
    }

    /// The async branch: `run_in_background` yields a handle, never a report.
    #[test]
    fn background_run_returns_a_handle_and_the_launch_text() {
        let run = run_agent_tool(
            &input(json!({"subagent_type": "Explore", "run_in_background": true})),
            &context(),
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect("background run must succeed");
        let AgentRun::Background(handle) = run else {
            panic!("expected a background handle");
        };
        assert_eq!(handle.agent_type, "Explore");
        let payload = async_launched_json(&handle, true);
        assert_eq!(payload["status"], "async_launched");
        assert_eq!(payload["agentId"], handle.agent_id.as_str());
        assert_eq!(payload["canReadOutputFile"], true);
        let hidden = async_launched_json(&handle, false);
        assert!(
            hidden.get("canReadOutputFile").is_none(),
            "optional field is dropped, not set false"
        );

        let readable = async_launched_text(&handle.agent_id, "/tmp/x.output", true);
        assert!(
            readable.starts_with("Async agent launched successfully."),
            "{readable}"
        );
        assert!(readable.contains(&format!("agentId: {} (internal ID", handle.agent_id)));
        assert!(readable.contains("output_file: /tmp/x.output"));
        assert!(readable.contains("using Read or Bash tail on the output file"));
        let unreadable = async_launched_text(&handle.agent_id, "/tmp/x.output", false);
        assert!(unreadable.contains("Do not generate any other text"));
        assert!(!unreadable.contains("output_file:"));
    }

    #[test]
    fn can_read_output_file_needs_read_or_bash() {
        assert!(can_read_output_file(&["Read".to_owned()]));
        assert!(can_read_output_file(&["Bash".to_owned()]));
        assert!(!can_read_output_file(&[
            "Glob".to_owned(),
            "Grep".to_owned()
        ]));
        assert!(!can_read_output_file(&[]));
    }

    /// Legacy's agent ids may carry a label before the hex suffix
    /// (`a<label>-<16 hex>`). Those transcripts must still be resumable; only
    /// exact id shapes reach the in-process resume branch, so rejecting the
    /// labelled form silently downgrades SendMessage to the mailbox path.
    #[test]
    fn labelled_legacy_agent_ids_route_to_the_resume_branch() {
        assert!(looks_like_agent_id("a0123456789abcdef"));
        assert!(looks_like_agent_id("a-worker-0123456789abcdef"));
        assert!(looks_like_agent_id("a-api-tester-0123456789abcdef"));
        assert!(looks_like_agent_id(&format!("agent-{}", "a".repeat(32))));
        assert!(!looks_like_agent_id("a-worker"));
        assert!(!looks_like_agent_id("a-0123456789abcde"));
        assert!(!looks_like_agent_id("a--0123456789abcdef"));
        assert!(!looks_like_agent_id("worker-0123456789abcdef"));
        assert!(!looks_like_agent_id("agent-not-hex"));
    }

    /// Input validation is the agent domain's parser, whose text reaches the
    /// model unchanged.
    #[test]
    fn invalid_input_reports_the_parser_message() {
        let error = run_agent_tool(
            &input(json!({"model": "bad id"})),
            &context(),
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect_err("bad model must refuse");
        assert_eq!(
            error.message(),
            "Agent model must be a non-empty ID without whitespace or control characters"
        );

        let missing = run_agent_tool(
            &json!({"description": "only"}),
            &context(),
            &built_in_agents(),
            Some(&Echo),
            None,
        )
        .expect_err("missing prompt must refuse");
        assert!(
            missing.message().contains("non-empty prompt"),
            "{}",
            missing.message()
        );
    }

    #[test]
    fn build_request_uses_the_context_and_input() {
        let definition = built_in_agents()
            .into_iter()
            .find(|agent| agent.agent_type == "Explore")
            .expect("Explore");
        let input = parse_agent_tool_input(&input(json!({
            "subagent_type": "Explore",
            "model": "Lab/Scout:v2",
        })))
        .expect("valid input");
        let mut context = context();
        context.tool_use_id = Some("toolu-parent".to_owned());
        context.available_tool_names = vec!["Read".to_owned(), "Grep".to_owned()];
        context.cwd = PathBuf::from("/work");
        let request = build_request(&definition, &input, &context);
        assert_eq!(request.agent_type, "Explore");
        assert_eq!(request.prompt, "the work");
        assert_eq!(request.model.as_deref(), Some("Lab/Scout:v2"));
        assert_eq!(request.model_tier, None);
        assert_eq!(request.cwd, PathBuf::from("/work"));
        assert_eq!(
            request.parent_tool_use_id.as_deref(),
            Some("toolu-parent"),
            "the parent Agent tool_use id must reach the subagent request"
        );
        assert!(!request.is_async);
        assert!(!request.agent_id.is_empty());
    }

    /// A hand-built definition is used by the deny/cap tests above; this pins the
    /// literal so those tests cannot silently stop exercising what they claim.
    #[test]
    fn hand_built_definitions_are_valid_fixtures() {
        let definition = AgentDefinition {
            agent_type: "custom".to_owned(),
            when_to_use: "testing".to_owned(),
            system_prompt: "sp".to_owned(),
            tools: Some(vec!["Read".to_owned()]),
            disallowed_tools: None,
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            model: None,
            model_tier: None,
            effort: None,
            permission_mode: None,
            max_turns: None,
            background: false,
            memory: None,
            isolation: None,
            initial_prompt: None,
            color: None,
            required_mcp_servers: Vec::new(),
            omit_claude_md: false,
            critical_system_reminder: None,
            source: AgentSource::Project,
            filename: None,
            base_dir: None,
            hooks: None,
        };
        let roster = vec![definition];
        assert!(
            run_agent_tool(
                &input(json!({"subagent_type": "custom"})),
                &context(),
                &roster,
                Some(&Echo),
                None,
            )
            .is_ok()
        );
    }

    #[test]
    fn aliases_and_limits_match_the_tool_definition() {
        assert_eq!(TOOL_ALIASES, ["Task"]);
        assert_eq!(MAX_RESULT_SIZE_CHARS, 100_000);
        assert_eq!(
            crate::agents::LEGACY_AGENT_TOOL_NAME,
            "Task",
            "the alias is legacy's wire name for this tool"
        );
    }

    /// The env half of `isAgentSwarmsEnabled`, through the pure decision
    /// function so no process-wide state is touched.
    #[test]
    fn swarms_env_probe_reads_the_legacy_variables() {
        assert!(
            !swarms_enabled_for(false, None),
            "external build, no opt-in"
        );
        assert!(
            swarms_enabled_for(false, Some("1".to_owned())),
            "opt-in turns it on"
        );
        assert!(
            !swarms_enabled_for(false, Some("banana".to_owned())),
            "isEnvTruthy is an allowlist, so garbage stays off"
        );
        assert!(swarms_enabled_for(true, None), "ant builds are always on");
        assert_eq!(
            TEAMS_ENV, "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS",
            "the wrapper reads this variable, so its name is the contract"
        );
        // An ant process is enabled whatever the opt-in var says.
        if crate::skills::is_ant_user() {
            assert!(swarms_enabled_from_env());
        }
    }

    #[test]
    fn async_output_file_directory_is_created_by_the_caller() {
        // The handle's output path lives under a directory the registry owns;
        // writing it must not fail because the directory is missing.
        let root = tempfile::tempdir().expect("tempdir");
        let nested = root.path().join("agents-out").join("a123.json");
        std::fs::create_dir_all(nested.parent().expect("parent")).expect("mkdir");
        std::fs::File::create(&nested)
            .expect("create")
            .write_all(b"{}")
            .expect("write");
        assert!(nested.exists());
    }
}
// --------------------------------------------------------------------------------
// the prompt renderer (getPrompt port)
// --------------------------------------------------------------------------------

#[cfg(test)]
mod prompt_tests {
    use super::*;
    use crate::agents::{AgentDefinition, AgentSource};

    /// One fixture entry -> the `AgentDefinition` the renderer consumes. Field names
    /// mirror `tests/golden/agent_roster_fixture.json`, the file the legacy capture read.
    fn fixture(
        agent_type: &str,
        when_to_use: &str,
        tools: Option<&[&str]>,
        disallowed: Option<&[&str]>,
    ) -> AgentDefinition {
        // Full struct literal: `AgentDefinition::new` is private to `agents`, and every
        // field the renderer does not read is set to the value the built-in agents use,
        // so no default can be mistaken for a ported one.
        AgentDefinition {
            agent_type: agent_type.to_owned(),
            when_to_use: when_to_use.to_owned(),
            system_prompt: "not read by the prompt renderer".to_owned(),
            tools: tools.map(|v| v.iter().map(|s| (*s).to_owned()).collect()),
            disallowed_tools: disallowed.map(|v| v.iter().map(|s| (*s).to_owned()).collect()),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            model: None,
            model_tier: None,
            effort: None,
            permission_mode: None,
            max_turns: None,
            background: false,
            memory: None,
            isolation: None,
            initial_prompt: None,
            color: None,
            required_mcp_servers: Vec::new(),
            omit_claude_md: false,
            critical_system_reminder: None,
            source: AgentSource::User,
            filename: None,
            base_dir: None,
            hooks: None,
        }
    }

    /// The five-entry roster, spelled here as data so the branch table is reviewable
    /// next to `getToolsDescription` (`src/tools/AgentTool/prompt.ts:15-37`). Kept
    /// consistent with the JSON by [`fixture_json_and_this_list_agree`], which reads the
    /// JSON rather than trusting this comment.
    fn fixture_roster() -> Vec<AgentDefinition> {
        vec![
            fixture(
                "general-purpose",
                "General research and multi-step work",
                None,
                None,
            ),
            fixture(
                "reviewer",
                "Review a diff for correctness\nand report findings, including a second line",
                Some(&["Read", "Grep", "Bash"]),
                None,
            ),
            fixture("reader", "Read files only", None, Some(&["Edit", "Write"])),
            fixture(
                "both",
                "Allowlist filtered by denylist",
                Some(&["Read", "Edit", "Grep"]),
                Some(&["Edit"]),
            ),
            fixture(
                "empty",
                "Everything disallowed",
                Some(&["Read"]),
                Some(&["Read"]),
            ),
        ]
    }

    fn fixture_json() -> Vec<serde_json::Value> {
        serde_json::from_str(include_str!("../../tests/golden/agent_roster_fixture.json"))
            .expect("roster fixture JSON must parse")
    }

    /// The roster is otherwise shared between the legacy capture and this port only by
    /// convention, so this makes it shared by assertion: if the JSON and the Rust list
    /// ever disagree, the byte oracle is comparing two different rosters and the equality
    /// test would be meaningless.
    #[test]
    fn fixture_json_and_this_list_agree() {
        let json = fixture_json();
        let rust = fixture_roster();
        assert_eq!(json.len(), rust.len(), "entry count");
        for (entry, definition) in json.iter().zip(rust.iter()) {
            assert_eq!(
                entry["agentType"].as_str(),
                Some(definition.agent_type.as_str())
            );
            assert_eq!(
                entry["whenToUse"].as_str(),
                Some(definition.when_to_use.as_str())
            );
            let list = |key: &str| -> Option<Vec<String>> {
                entry.get(key).map(|v| {
                    v.as_array()
                        .unwrap()
                        .iter()
                        .map(|t| t.as_str().unwrap().to_owned())
                        .collect()
                })
            };
            assert_eq!(
                list("tools"),
                definition.tools,
                "{} tools",
                definition.agent_type
            );
            assert_eq!(
                list("disallowedTools"),
                definition.disallowed_tools,
                "{} disallowedTools",
                definition.agent_type
            );
        }
    }

    /// `getToolsDescription`, one assertion per branch, in the order the source tests
    /// them (`:20` both, `:28` allow-only, `:32` deny-only, `:36` neither).
    #[test]
    fn tools_description_covers_all_four_branches() {
        let roster = fixture_roster();
        assert_eq!(
            agent_tools_description(&roster[0]),
            "All tools",
            "no restrictions"
        );
        assert_eq!(
            agent_tools_description(&roster[1]),
            "Read, Grep, Bash",
            "allowlist only, declaration order preserved"
        );
        assert_eq!(
            agent_tools_description(&roster[2]),
            "All tools except Edit, Write",
            "denylist only"
        );
        assert_eq!(
            agent_tools_description(&roster[3]),
            "Read, Grep",
            "both: allowlist filtered by denylist"
        );
        assert_eq!(
            agent_tools_description(&roster[4]),
            "None",
            "both, empty intersection: `None`, NOT `All tools` (prompt.ts:24-26)"
        );
    }

    /// `formatAgentLine` (`prompt.ts:43-46`), including the fact that a `whenToUse`
    /// containing a newline is interpolated raw and therefore breaks the line.
    #[test]
    fn format_agent_line_matches_legacy_shape() {
        let roster = fixture_roster();
        assert_eq!(
            agent_prompt_line(&roster[0]),
            "- general-purpose: General research and multi-step work (Tools: All tools)"
        );
        assert!(
            agent_prompt_line(&roster[1]).contains("correctness\nand report"),
            "an embedded newline in whenToUse must survive verbatim"
        );
        assert_eq!(
            agent_prompt_roster_lines(&[]),
            "",
            "an empty roster renders to the empty string — the exact damage in the \
             5244-byte empty-roster golden row"
        );
    }

    /// `shouldInjectAgentListInMessages` (`prompt.ts:59-64`) — the env var wins in both
    /// directions, and only a value that is neither truthy nor defined-falsy falls
    /// through to the flag.
    #[test]
    fn list_delivery_gate_precedence() {
        for raw in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(
                should_inject_agent_list_for(Some(raw), false),
                "{raw} must be truthy"
            );
        }
        for raw in ["0", "false", "NO", "off"] {
            assert!(
                !should_inject_agent_list_for(Some(raw), true),
                "{raw} must be a falsy override, flag true notwithstanding"
            );
        }
        assert!(
            should_inject_agent_list_for(Some("banana"), true),
            "garbage is neither truthy nor defined-falsy, so the flag decides"
        );
        assert!(
            !should_inject_agent_list_for(Some("banana"), false),
            "garbage falls through to a false flag"
        );
        assert!(
            should_inject_agent_list_for(None, true),
            "unset falls through to the flag"
        );
        assert!(
            !should_inject_agent_list_for(None, false),
            "the measured default cell"
        );
        assert_eq!(
            AGENT_LIST_IN_MESSAGES_ENV, "CLAUDE_CODE_AGENT_LIST_IN_MESSAGES",
            "the wrapper reads this variable, so its name is the contract"
        );
    }

    /// The gate is consulted for real on the process env; the value is environment
    /// state, so assert the two paths agree rather than hardcoding one answer.
    #[test]
    fn process_gate_agrees_with_the_pure_predicate() {
        let raw = std::env::var(AGENT_LIST_IN_MESSAGES_ENV).ok();
        assert_eq!(
            should_inject_agent_list_in_messages(),
            should_inject_agent_list_for(raw.as_deref(), false),
            "the flag's measured default is false (no GrowthBook service reachable)"
        );
    }

    /// The renderer's own shape contract, independent of any golden: the two arms share
    /// everything except the list section and the concurrency bullet.
    #[test]
    fn the_two_arms_differ_only_where_the_gate_says() {
        let roster = fixture_roster();
        let inline = agent_prompt_description_for(&roster, false);
        let attach = agent_prompt_description_for(&roster, true);
        assert!(inline.contains(
            "Available agent types and the tools they have access to:\n- general-purpose:"
        ));
        assert!(inline.contains("(Tools: None)\n\nWhen using the Agent tool"));
        assert!(
            !attach.contains("- general-purpose:"),
            "the attachment arm must not carry the roster inline"
        );
        assert!(attach.contains(
            "Available agent types are listed in <system-reminder> messages in the conversation."
        ));
        assert!(
            !attach.contains("- Launch multiple agents concurrently"),
            "when the list travels as an attachment the concurrency note belongs to the \
             attachment instead (prompt.ts:243-249), so it must be gone from the tool \
             description"
        );
        for text in [&inline, &attach] {
            assert!(text.starts_with(
                "Launch a new agent to handle complex, multi-step tasks autonomously.\n\nThe Agent tool launches"
            ));
            assert!(text.ends_with("launch the greeting-responder agent\"\n</example>\n"));
        }
    }

    /// Decode one `NAME<TAB>bytes<TAB>JSON-quoted` row out of a golden body.
    fn parse_golden_row(raw: &str, want: &str) -> String {
        let line = raw
            .lines()
            .map(|l| l.trim_end_matches('\r'))
            .find(|l| l.starts_with(&format!("{want}\t")))
            .unwrap_or_else(|| panic!("the golden must still carry a {want} row"));
        let mut fields = line.splitn(3, '\t');
        let name = fields.next().unwrap();
        let size: usize = fields.next().unwrap().parse().unwrap();
        let text: String =
            serde_json::from_str(fields.next().expect("golden row missing description"))
                .expect("golden row description is JSON");
        assert_eq!(name, want);
        assert_eq!(
            text.as_bytes().len(),
            size,
            "the golden {want} row's own byte count disagrees with its text"
        );
        text
    }

    /// The `Agent` row of `tests/golden/tool_descriptions_legacy.txt` — the EMPTY-roster
    /// capture other lanes cite, which this lane did NOT make.
    fn empty_roster_golden_row() -> String {
        parse_golden_row(
            include_str!("../../tests/golden/tool_descriptions_legacy.txt"),
            "Agent",
        )
    }

    /// The two new captures, both made through `toolToAPISchema` with the roster in
    /// `tests/golden/agent_roster_fixture.json`.
    fn roster_golden_row() -> String {
        parse_golden_row(
            include_str!("../../tests/golden/tool_description_agent_roster.txt"),
            "Agent",
        )
    }

    fn attach_golden_row() -> String {
        parse_golden_row(
            include_str!("../../tests/golden/tool_description_agent_attach.txt"),
            "Agent",
        )
    }

    /// THE landing-bar assertion: both arms of the port, fed the fixture roster, are
    /// byte-equal to legacy's wire capture for that same roster. The roster comes from
    /// the JSON the capture read, and [`fixture_json_and_this_list_agree`] pins this
    /// Rust list to that file, so the two sides are provably comparing the same input.
    ///
    /// Failure mode worth naming: if the roster files diverge from
    /// `fixture_roster()` this goes red on a LENGTH, which is the point — an equality
    /// test that compares the port against a roster legacy never saw is worth nothing.
    #[test]
    fn both_arms_are_byte_equal_to_legacy_on_the_wire() {
        let roster = fixture_roster();
        let inline = agent_prompt_description_for(&roster, false);
        let attach = agent_prompt_description_for(&roster, true);
        let want_inline = roster_golden_row();
        let want_attach = attach_golden_row();
        assert_eq!(
            inline.len(),
            want_inline.len(),
            "inline arm byte length differs from legacy's capture"
        );
        assert_eq!(inline, want_inline, "inline arm is not legacy's bytes");
        assert_eq!(attach, want_attach, "attachment arm is not legacy's bytes");
        // Lengths are recorded in the golden headers; re-asserting them here means a
        // re-capture that changed the text cannot pass by also rewriting the assertion.
        assert_eq!(inline.as_bytes().len(), 5599, "inline arm length drifted");
        assert_eq!(
            attach.as_bytes().len(),
            5131,
            "attachment arm length drifted"
        );
    }

    /// Both arms must rebuild from the slices, and the empty-roster degenerate case must
    /// produce the shape the old golden row carries — which is what makes the slice
    /// split trustworthy without re-running the capture.
    #[test]
    fn the_slice_decomposition_is_exact() {
        let roster = fixture_roster();
        let inline = agent_prompt_description_for(&roster, false);
        let attach = agent_prompt_description_for(&roster, true);
        assert!(inline.ends_with(AGENT_PROMPT_TAIL_AFTER_CONCURRENCY));
        assert!(inline.contains(AGENT_PROMPT_CONCURRENCY_BULLET));
        assert!(AGENT_PROMPT_HEAD.ends_with(AGENT_PROMPT_LIST_INLINE_HEADING));
        assert_eq!(
            attach,
            format!(
                "{}{}{}{}",
                agent_prompt_head_without_list(),
                AGENT_PROMPT_LIST_VIA_ATTACHMENT,
                AGENT_PROMPT_TAIL_BEFORE_CONCURRENCY,
                AGENT_PROMPT_TAIL_AFTER_CONCURRENCY
            )
        );
        // The CONTROL: with an EMPTY roster the port must reproduce, byte for byte, the
        // `Agent` row of the pre-existing golden — the row other lanes cite, which was
        // captured with `agents: []`. That one equality proves three things at once: the
        // slice decomposition loses nothing, this is the same function legacy ran, and
        // the old row's damage (`access to:` + nothing + blank line = THREE newlines,
        // not two) is legacy's real output rather than a transcription artifact. Read
        // from the golden rather than hardcoded, so the golden stays the source.
        let empty_arm = agent_prompt_description_for(&[], false);
        assert_eq!(
            empty_arm,
            empty_roster_golden_row(),
            "the port's empty-roster rendering must equal the existing golden's Agent row"
        );
        assert!(
            empty_arm.contains("have access to:\n\n\nWhen using the Agent tool"),
            "an empty roster renders heading + `` + a blank line, i.e. THREE newlines — \
             the damage the 5244-byte golden row carries"
        );
        assert!(empty_arm.len() < inline.len());
    }

    /// The production seam must not regress to the getter string.
    #[test]
    fn the_default_description_is_a_rendered_prompt_not_the_getter() {
        let text = agent_prompt_description_default();
        assert!(
            text.len() > 1_000,
            "the default roster produced {} bytes — that is an abbreviation, not a prompt",
            text.len()
        );
        assert_ne!(text, AGENT_TOOL_DESCRIPTION);
        assert!(text.starts_with("Launch a new agent to handle complex"));
        assert!(text.contains("(Tools: "));
    }
}

#[cfg(test)]
mod resume_dispatch_tests {
    use crate::agents::{AgentDefinition, AgentSource, BackgroundAgentHandle};
    use crate::api::subagent_runner::{
        AgentResumePlan, BackgroundAgentRun, BackgroundAgentSpawner,
    };
    use crate::tools::ToolCall;
    use crate::tools::background_tasks::{BackgroundTasks, RunningTask};
    use serde_json::{Value, json};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeSpawner {
        plans: Mutex<Vec<AgentResumePlan>>,
        fail: bool,
    }

    impl BackgroundAgentSpawner for FakeSpawner {
        fn spawn_background(
            &self,
            _handle: &BackgroundAgentHandle,
            _tasks: &BackgroundTasks,
        ) -> anyhow::Result<BackgroundAgentRun> {
            anyhow::bail!("unexpected background spawn")
        }

        fn resume_background(
            &self,
            plan: &AgentResumePlan,
            _tasks: &BackgroundTasks,
        ) -> anyhow::Result<BackgroundAgentRun> {
            self.plans
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(plan.clone());
            if self.fail {
                anyhow::bail!("synthetic resume failure");
            }
            Ok(BackgroundAgentRun::completed_for_test(
                plan.agent_id.clone(),
                plan.output_file.clone(),
            ))
        }
    }

    fn fixture_agent(agent_type: &str) -> AgentDefinition {
        AgentDefinition {
            agent_type: agent_type.to_owned(),
            when_to_use: "fixture".to_owned(),
            system_prompt: "fixture prompt".to_owned(),
            tools: None,
            disallowed_tools: None,
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            model: None,
            model_tier: None,
            effort: None,
            permission_mode: None,
            max_turns: None,
            background: false,
            memory: None,
            isolation: None,
            initial_prompt: None,
            color: None,
            critical_system_reminder: None,
            required_mcp_servers: Vec::new(),
            omit_claude_md: false,
            source: AgentSource::BuiltIn,
            filename: None,
            base_dir: None,
            hooks: None,
        }
    }

    fn fixture_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "codeness-send-resume-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        root
    }

    /// A parent session whose transcript carries one persisted replacement.
    fn parent_session(root: &std::path::Path) -> PathBuf {
        let mut session = crate::session::Session::default();
        session.id = "session-parent".to_owned();
        session.record_content_replacements(&[
            crate::tools::tool_result_budget::ToolResultReplacementRecord {
                tool_use_id: "toolu_parent".to_owned(),
                replacement: "<persisted-output>parent preview</persisted-output>".to_owned(),
            },
        ]);
        let path = root.join("session-parent.json");
        std::fs::write(&path, serde_json::to_vec(&session).unwrap()).expect("session fixture");
        path
    }

    fn local_with_fake(
        root: &std::path::Path,
        spawner: Arc<FakeSpawner>,
    ) -> super::super::LocalTools {
        let config_home = root.join("home");
        std::fs::create_dir_all(&config_home).expect("config home");
        let mut local = super::super::LocalTools::new_with_config_home(root, &[], &config_home)
            .expect("executor");
        local.set_session_id("session-parent");
        local.set_agent_roster(vec![
            fixture_agent("general-purpose"),
            fixture_agent("explore"),
        ]);
        local.set_agent_parent_transcript(parent_session(root).to_string_lossy().into_owned());
        local.set_background_spawner(spawner);
        local
    }

    fn agent_id() -> String {
        format!("agent-{}", "a".repeat(32))
    }

    fn send_call(to: &str) -> ToolCall {
        ToolCall {
            id: "call-1".to_owned(),
            name: "SendMessage".to_owned(),
            input: json!({"to": to, "message": "keep going", "summary": "keep going"}),
        }
    }

    #[test]
    fn send_message_to_a_stopped_in_process_agent_resumes_it() {
        let root = fixture_root("stopped");
        let spawner = Arc::new(FakeSpawner::default());
        let mut local = local_with_fake(&root, spawner.clone());
        {
            let tasks = local.background_tasks().expect("tasks");
            tasks
                .attach(RunningTask::new(
                    agent_id(),
                    "local_agent",
                    "the original task",
                    "the original prompt",
                ))
                .expect("attach");
            tasks
                .set_status(&agent_id(), "completed", None)
                .expect("status");
        }
        let result = local.execute(&send_call(&agent_id()));
        assert!(result.is_success(), "{}", result.content);
        let value: Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(value["success"], true, "{}", result.content);
        assert!(
            value["message"]
                .as_str()
                .unwrap()
                .contains("was stopped (completed); resumed it in the background"),
            "{}",
            result.content
        );
        let plans = spawner
            .plans
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(plans.len(), 1, "the resume branch must be the only path");
        let plan = &plans[0];
        assert_eq!(plan.agent_id, agent_id());
        assert_eq!(plan.prompt, "keep going");
        assert_eq!(plan.description.as_deref(), Some("the original task"));
        assert_eq!(
            plan.parent_replacements
                .as_ref()
                .and_then(|map| map.get("toolu_parent"))
                .map(String::as_str),
            Some("<persisted-output>parent preview</persisted-output>"),
            "the parent's persisted replacement records must reach the resume"
        );
        assert!(
            plan.roster
                .iter()
                .any(|agent| agent.agent_type == "general-purpose"),
            "the plan carries the roster the resumed definition resolves against"
        );
    }

    #[test]
    fn send_message_to_an_evicted_agent_resumes_from_its_transcript() {
        let root = fixture_root("evicted");
        let spawner = Arc::new(FakeSpawner::default());
        let mut local = local_with_fake(&root, spawner.clone());
        let result = local.execute(&send_call(&agent_id()));
        let value: Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(value["success"], true, "{}", result.content);
        assert!(
            value["message"]
                .as_str()
                .unwrap()
                .contains("had no active task; resumed from transcript"),
            "{}",
            result.content
        );
        assert_eq!(
            spawner
                .plans
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            1
        );
    }

    #[test]
    fn a_failed_resume_restores_the_previous_task_result() {
        let root = fixture_root("failed");
        let spawner = Arc::new(FakeSpawner {
            fail: true,
            ..FakeSpawner::default()
        });
        let mut local = local_with_fake(&root, spawner);
        {
            let tasks = local.background_tasks().expect("tasks");
            let mut prior = RunningTask::new(
                agent_id(),
                "local_agent",
                "the original task",
                "the original prompt",
            );
            prior.status = "failed".to_owned();
            prior.result = Some("previous result".to_owned());
            prior.error = Some("previous error".to_owned());
            prior.output_file = Some(root.join("prior.output"));
            prior.output_offset = 11;
            tasks.attach(prior).expect("attach");
        }
        let result = local.execute(&send_call(&agent_id()));
        let value: Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(value["success"], false, "{}", result.content);
        assert!(
            value["message"]
                .as_str()
                .unwrap()
                .contains("is stopped (failed) and could not be resumed: synthetic resume failure"),
            "{}",
            result.content
        );
        let tasks = local.background_tasks().expect("tasks");
        let restored = tasks.get(&agent_id()).expect("previous task is restored");
        assert_eq!(restored.status, "failed");
        assert_eq!(tasks.output_text(&restored), "previous result");
        assert_eq!(restored.error.as_deref(), Some("previous error"));
        assert_eq!(restored.output_file, Some(root.join("prior.output")));
        assert_eq!(restored.output_offset, 11);

        let evicted_id = format!("agent-{}", "b".repeat(32));
        let result = local.execute(&send_call(&evicted_id));
        let value: Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(value["success"], false);
        assert!(tasks.get(&evicted_id).is_none());
    }

    #[test]
    fn send_message_to_a_running_agent_stays_on_the_mailbox() {
        let root = fixture_root("running");
        let spawner = Arc::new(FakeSpawner::default());
        let mut local = local_with_fake(&root, spawner.clone());
        {
            let tasks = local.background_tasks().expect("tasks");
            tasks
                .attach(RunningTask::new(
                    agent_id(),
                    "local_agent",
                    "still working",
                    "prompt",
                ))
                .expect("attach");
        }
        let result = local.execute(&send_call(&agent_id()));
        assert!(
            result.content.contains("Message sent to"),
            "the running-agent arm has no pending queue in this tree: {}",
            result.content
        );
        assert!(
            spawner
                .plans
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "a running agent must not be resumed"
        );
    }

    #[test]
    fn a_plain_teammate_name_stays_on_the_mailbox() {
        let root = fixture_root("teammate");
        let spawner = Arc::new(FakeSpawner::default());
        let mut local = local_with_fake(&root, spawner.clone());
        let result = local.execute(&send_call("researcher"));
        assert!(
            result.content.contains("Message sent to"),
            "{}",
            result.content
        );
        assert!(
            spawner
                .plans
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty()
        );
    }
}
