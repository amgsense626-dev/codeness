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
/// Compatibility path for external runners that do not own an instruction
/// surface. This uses the shared context loader (exclusions and external-include
/// approval included), but only has ambient settings homes. The production local
/// host instead loads once with the parent's pinned --settings and its canonical
/// child workspace. Environment notes are appended separately by the runner.
/// This legacy Option surface suppresses errors; internal ownership decisions
/// must use `try_child_instruction_block` to distinguish failure from empty.
pub fn child_instruction_block(
    definition: &AgentDefinition,
    cwd: &std::path::Path,
) -> Option<String> {
    try_child_instruction_block(definition, cwd).ok().flatten()
}

/// A successful empty load is authoritative; a failed load must stay retryable.
pub(crate) fn try_child_instruction_block(
    definition: &AgentDefinition,
    cwd: &std::path::Path,
) -> anyhow::Result<Option<String>> {
    if definition.omit_claude_md {
        return Ok(None);
    }
    if crate::config::env_truthy("CLAUDE_CODE_DISABLE_CLAUDE_MDS")
        || crate::config::env_truthy("CLAUDE_CODE_SIMPLE")
    {
        return Ok(None);
    }
    let mut paths = crate::config::SettingsPaths::resolve()?;
    paths.cwd = cwd.to_path_buf();
    let context = crate::context::ConversationContext::load_at(
        &paths,
        &[],
        false,
        true,
        &|| false,
    )?;
    let rendered = crate::agents::render_memory_files(&context.files);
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
        return Ok(None);
    }
    Ok(Some(format!(
        "Codebase and user instructions are shown below. These files were loaded for the          parent conversation and apply to your work as well; follow them as project rules.

{entries}"
    )))
}

/// A compatibility request with the child's project instructions explicitly
/// folded into its system prompt.
///
/// Explicit compatibility helper for a caller that needs embedded instructions.
/// Marks only a successful load authoritative, including an empty one. A failure
/// leaves Load so an authoritative host can retry with its settings and report
/// errors instead of silently dropping instructions. For the production runner
/// use [`build_request`] and let its host load the context.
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
    if let Ok(instructions) = try_child_instruction_block(definition, &request.cwd) {
        if let Some(instructions) = instructions {
            request.system_prompt = format!(
                "{}

{instructions}",
                request.system_prompt
            );
        }
        if !definition.omit_claude_md {
            request.initial_instructions = crate::agents::SubagentInitialInstructions::Embedded;
        }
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



























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
// --------------------------------------------------------------------------------
// the prompt renderer (getPrompt port)
// --------------------------------------------------------------------------------












































































































































































































































































































































































































 





























































































































































































































































































































 
