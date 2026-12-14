//! EnterPlanMode and ExitPlanMode: the plan-mode lifecycle tools.
//!
//! Ported from `src/tools/EnterPlanModeTool/EnterPlanModeTool.ts` and
//! `src/tools/ExitPlanModeTool/ExitPlanModeV2Tool.ts`. The mode transition
//! itself lives in [`crate::plan_mode_state::PlanModeState`]; these functions
//! validate the call, drive the transition, and produce the exact
//! `tool_result` text the legacy tools return.
use super::workspace::Workspace;
use crate::permission_mode::PermissionMode;
use crate::plan_mode_state::{PlanEntry, PlanModeState};
use anyhow::{Result, bail};
use serde_json::{Value, json};

pub const ENTER_PLAN_MODE_TOOL_NAME: &str = "EnterPlanMode";
pub const EXIT_PLAN_MODE_TOOL_NAME: &str = "ExitPlanMode";

/// Legacy's `EnterPlanModeTool.prompt()` output, verbatim: the whole
/// `## When to Use This Tool` policy — seven numbered trigger conditions, the
/// when-NOT-to-use list, the good/bad examples and the `## Important Notes` —
/// rendered by `src/tools/EnterPlanModeTool/prompt.ts` and put on the wire by
/// `toolToAPISchema` -> `await tool.prompt({...})` (`src/utils/api.ts:169-178`).
///
/// Measured, not transcribed: `tests/golden/tool_descriptions_legacy.txt` row
/// `EnterPlanMode`, **4022 bytes**, captured off the wire under bun from a clean
/// `src/` at `e9d4c49` (`git log e9d4c49..HEAD -- src/` is empty at this base, so
/// the row is still current). Pure ASCII; ends with a newline, as legacy sends it.
///
/// The text this replaces was a 89-byte hand-written abbreviation
/// ("Requests permission to enter plan mode for complex tasks requiring exploration
/// and design"), which is where legacy's own `description()` getter
/// (`src/tools/EnterPlanModeTool/EnterPlanModeTool.ts:41`) keeps ITS string — that
/// getter is not what reaches the model; `prompt()` is. So the Rust literal was
/// taken from the wrong field, and every one of the trigger rules above was
/// invisible to the model, i.e. Rust invited plan mode on legacy's own terms only
/// by accident. Pinned byte-equal by
/// `tests/tool_description_fixture.rs::advertised_descriptions_equal_the_legacy_capture`.
pub const ENTER_PLAN_MODE_DESCRIPTION: &str = r#"Use this tool proactively when you're about to start a non-trivial implementation task. Getting user sign-off on your approach before writing code prevents wasted effort and ensures alignment. This tool transitions you into plan mode where you can explore the codebase and design an implementation approach for user approval.

## When to Use This Tool

**Prefer using EnterPlanMode** for implementation tasks unless they're simple. Use it when ANY of these conditions apply:

1. **New Feature Implementation**: Adding meaningful new functionality
   - Example: "Add a logout button" - where should it go? What should happen on click?
   - Example: "Add form validation" - what rules? What error messages?

2. **Multiple Valid Approaches**: The task can be solved in several different ways
   - Example: "Add caching to the API" - could use Redis, in-memory, file-based, etc.
   - Example: "Improve performance" - many optimization strategies possible

3. **Code Modifications**: Changes that affect existing behavior or structure
   - Example: "Update the login flow" - what exactly should change?
   - Example: "Refactor this component" - what's the target architecture?

4. **Architectural Decisions**: The task requires choosing between patterns or technologies
   - Example: "Add real-time updates" - WebSockets vs SSE vs polling
   - Example: "Implement state management" - Redux vs Context vs custom solution

5. **Multi-File Changes**: The task will likely touch more than 2-3 files
   - Example: "Refactor the authentication system"
   - Example: "Add a new API endpoint with tests"

6. **Unclear Requirements**: You need to explore before understanding the full scope
   - Example: "Make the app faster" - need to profile and identify bottlenecks
   - Example: "Fix the bug in checkout" - need to investigate root cause

7. **User Preferences Matter**: The implementation could reasonably go multiple ways
   - If you would use AskUserQuestion to clarify the approach, use EnterPlanMode instead
   - Plan mode lets you explore first, then present options with context

## When NOT to Use This Tool

Only skip EnterPlanMode for simple tasks:
- Single-line or few-line fixes (typos, obvious bugs, small tweaks)
- Adding a single function with clear requirements
- Tasks where the user has given very specific, detailed instructions
- Pure research/exploration tasks (use the Agent tool with explore agent instead)

## What Happens in Plan Mode

In plan mode, you'll:
1. Thoroughly explore the codebase using Glob, Grep, and Read tools
2. Understand existing patterns and architecture
3. Design an implementation approach
4. Present your plan to the user for approval
5. Use AskUserQuestion if you need to clarify approaches
6. Exit plan mode with ExitPlanMode when ready to implement

## Examples

### GOOD - Use EnterPlanMode:
User: "Add user authentication to the app"
- Requires architectural decisions (session vs JWT, where to store tokens, middleware structure)

User: "Optimize the database queries"
- Multiple approaches possible, need to profile first, significant impact

User: "Implement dark mode"
- Architectural decision on theme system, affects many components

User: "Add a delete button to the user profile"
- Seems simple but involves: where to place it, confirmation dialog, API call, error handling, state updates

User: "Update the error handling in the API"
- Affects multiple files, user should approve the approach

### BAD - Don't use EnterPlanMode:
User: "Fix the typo in the README"
- Straightforward, no planning needed

User: "Add a console.log to debug this function"
- Simple, obvious implementation

User: "What files handle routing?"
- Research task, not implementation planning

## Important Notes

- This tool REQUIRES user approval - they must consent to entering plan mode
- If unsure whether to use it, err on the side of planning - it's better to get alignment upfront than to redo work
- Users appreciate being consulted before significant changes are made to their codebase
"#;
/// Legacy's `ExitPlanModeTool.prompt()` output, verbatim: the plan-approval protocol
/// (`src/tools/ExitPlanModeTool/prompt.ts:6`,
/// `EXIT_PLAN_MODE_V2_TOOL_PROMPT`, returned by `prompt()` at
/// `ExitPlanModeV2Tool.ts:154-155`), put on the wire by `toolToAPISchema` ->
/// `await tool.prompt({...})` (`src/utils/api.ts:169-178`) — the field Rust's
/// `providers.rs` `schema()` forwards as `&tool.description`.
///
/// Measured, not transcribed: `tests/golden/tool_descriptions_legacy.txt` row
/// `ExitPlanMode`, **1849 bytes**, captured off the wire under bun from a clean `src/` at
/// `e9d4c49` (`git log e9d4c49..HEAD -- src/` is empty at this base, so the row is still
/// current). No CR, no TAB, no `"#` sequence; ends with a newline, as legacy sends it.
///
/// The 51-byte string this replaces ("Prompts the user to exit plan mode and start
/// coding") is legacy's `description()` getter
/// (`src/tools/ExitPlanModeTool/ExitPlanModeV2Tool.ts:151-152`), which is not what reaches
/// the model. That mattered: the prompt text is behaviour-relevant — it tells the model to
/// write the plan to the plan file and NOT to pass plan content as a parameter, and it
/// forbids using `AskUserQuestion` to ask "Is this plan okay?". Pinned byte-equal by
/// `tests/tool_description_fixture.rs::advertised_descriptions_equal_the_legacy_capture`.
pub const EXIT_PLAN_MODE_DESCRIPTION: &str = r#"Use this tool when you are in plan mode and have finished writing your plan to the plan file and are ready for user approval.

## How This Tool Works
- You should have already written your plan to the plan file specified in the plan mode system message
- This tool does NOT take the plan content as a parameter - it will read the plan from the file you wrote
- This tool simply signals that you're done planning and ready for the user to review and approve
- The user will see the contents of your plan file when they review it

## When to Use This Tool
IMPORTANT: Only use this tool when the task requires planning the implementation steps of a task that requires writing code. For research tasks where you're gathering information, searching files, reading files or in general trying to understand the codebase - do NOT use this tool.

## Before Using This Tool
Ensure your plan is complete and unambiguous:
- If you have unresolved questions about requirements or approach, use AskUserQuestion first (in earlier phases)
- Once your plan is finalized, use THIS tool to request approval

**Important:** Do NOT use AskUserQuestion to ask "Is this plan okay?" or "Should I proceed?" - that's exactly what THIS tool does. ExitPlanMode inherently requests user approval of your plan.

## Examples

1. Initial task: "Search for and understand the implementation of vim mode in the codebase" - Do not use the exit plan mode tool because you are not planning the implementation steps of a task.
2. Initial task: "Help me implement yank mode for vim" - Use the exit plan mode tool after you have finished planning the implementation steps of the task.
3. Initial task: "Add a new feature to handle user authentication" - If unsure about auth method (OAuth, JWT, etc.), use AskUserQuestion first, then use exit plan mode tool after clarifying the approach.
"#;

const ENTER_MESSAGE: &str = "Entered plan mode. You should now focus on exploring the codebase and designing an implementation approach.";

const ENTER_INSTRUCTIONS: &str = "In plan mode, you should:\n1. Thoroughly explore the codebase to understand existing patterns\n2. Identify similar features and architectural approaches\n3. Consider multiple approaches and their trade-offs\n4. Use AskUserQuestion if you need to clarify the approach\n5. Design a concrete implementation strategy\n6. When ready, use ExitPlanMode to present your plan for approval\n\nRemember: DO NOT write or edit any files yet. This is a read-only exploration and planning phase.";

const ENTER_INSTRUCTIONS_INTERVIEW: &str = "DO NOT write or edit any files except the plan file. Detailed workflow instructions will follow.";

const NOT_IN_PLAN_MODE: &str = "You are not in plan mode. This tool is only for exiting plan mode after writing a plan. If your plan was already approved, continue with implementation.";

/// Result of a successful EnterPlanMode call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnterPlanOutcome {
    pub entry: PlanEntry,
    pub mode: PermissionMode,
    /// The `tool_result` text.
    pub message: String,
}

/// Result of a successful ExitPlanMode call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitPlanOutcome {
    pub plan: Option<String>,
    pub is_agent: bool,
    pub file_path: Option<String>,
    pub plan_was_edited: bool,
    pub restored_mode: PermissionMode,
    pub first_exit: bool,
    /// The `tool_result` text.
    pub message: String,
}

/// Execute an `EnterPlanMode` call.
///
/// `interview_phase` selects the interview-phase instruction block, matching
/// `isPlanModeInterviewPhaseEnabled()`.
pub fn enter(
    state: &mut PlanModeState,
    interview_phase: bool,
    input: &Value,
) -> Result<EnterPlanOutcome> {
    let map = input
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("tool input must be an object"))?;
    if !map.is_empty() {
        bail!("tool input must contain only the empty object");
    }
    let entry = state.enter()?;
    let instructions = if interview_phase {
        ENTER_INSTRUCTIONS_INTERVIEW
    } else {
        ENTER_INSTRUCTIONS
    };
    Ok(EnterPlanOutcome {
        entry,
        mode: state.mode(),
        message: format!("{ENTER_MESSAGE}\n\n{instructions}"),
    })
}

/// Execute an `ExitPlanMode` call.
///
/// `has_task_tool` mirrors the legacy `hasTaskTool` gate on the team hint.
pub fn exit(
    state: &mut PlanModeState,
    has_task_tool: bool,
    input: &Value,
) -> Result<ExitPlanOutcome> {
    let map = Workspace::validate_input_allow_extra(input, &[])?;
    if let Some(prompts) = map.get("allowedPrompts") {
        validate_allowed_prompts(prompts)?;
    }
    if state.mode() != PermissionMode::Plan {
        bail!("{NOT_IN_PLAN_MODE}");
    }
    let input_plan = map.get("plan").and_then(Value::as_str).map(str::to_owned);
    // Sync disk so a later Read sees the edited plan. The path/format owner is
    // `crate::plans`; `PlanModeState` supplies the live slug/directory.
    if let Some(plan) = &input_plan
        && let Some(path) = state.plan_file_path()
    {
        crate::plans::write_plan_file(&path, plan)?;
        // Re-snapshot AFTER the write: legacy's only other
        // `persistFileSnapshotIfRemote` call (`api.ts:578`, normalizeToolInput)
        // ran pre-permission and captured the OLD plan
        // (`ExitPlanModeV2Tool.ts:255-261`). Fire-and-forget, as legacy's
        // `void persistFileSnapshotIfRemote()`; the remote gate lives inside
        // the callee, so local sessions queue nothing.
        crate::plans::persist_file_snapshot_if_remote(Some(&path));
    }
    let plan = input_plan.or_else(|| {
        state
            .plan_file_path()
            .as_deref()
            .and_then(crate::plans::read_plan_file)
    });
    let transition = state.exit();
    let file_path = state
        .plan_file_path()
        .map(|path| path.to_string_lossy().into_owned());
    let is_agent = state.in_agent_context();
    let plan_was_edited = map.contains_key("plan");
    let message = render_exit_message(
        plan.as_deref(),
        file_path.as_deref(),
        is_agent,
        plan_was_edited,
        has_task_tool,
    );
    Ok(ExitPlanOutcome {
        plan,
        is_agent,
        file_path,
        plan_was_edited,
        restored_mode: transition.restored,
        first_exit: transition.first_exit,
        message,
    })
}

fn validate_allowed_prompts(value: &Value) -> Result<()> {
    let prompts = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("allowedPrompts must be an array"))?;
    for (index, prompt) in prompts.iter().enumerate() {
        let map = prompt
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("allowedPrompts[{index}] must be an object"))?;
        match map.get("tool").and_then(Value::as_str) {
            Some("Bash") => {}
            _ => bail!("allowedPrompts[{index}].tool must be Bash"),
        }
        if map.get("prompt").and_then(Value::as_str).is_none() {
            bail!("allowedPrompts[{index}].prompt must be a string");
        }
    }
    Ok(())
}

/// `mapToolResultToToolResultBlockParam` for ExitPlanMode.
pub fn render_exit_message(
    plan: Option<&str>,
    file_path: Option<&str>,
    is_agent: bool,
    plan_was_edited: bool,
    has_task_tool: bool,
) -> String {
    if is_agent {
        return "User has approved the plan. There is nothing else needed from you now. Please respond with \"ok\""
            .to_owned();
    }
    let Some(plan) = plan.filter(|plan| !plan.trim().is_empty()) else {
        return "User has approved exiting plan mode. You can now proceed.".to_owned();
    };
    let team_hint = if has_task_tool {
        "\n\nIf this plan can be broken down into multiple independent tasks, consider using the TeamCreate tool to create a team and parallelize the work."
    } else {
        ""
    };
    let plan_label = if plan_was_edited {
        "Approved Plan (edited by user)"
    } else {
        "Approved Plan"
    };
    format!(
        "User has approved your plan. You can now start coding. Start with updating your todo list if applicable\n\nYour plan has been saved to: {}\nYou can refer back to it if needed during implementation.{team_hint}\n\n## {plan_label}:\n{plan}",
        file_path.unwrap_or("")
    )
}

/// Structured output for callers that need the ExitPlanMode output object.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn exit_outcome_json(outcome: &ExitPlanOutcome) -> Value {
    json!({
        "plan": outcome.plan,
        "isAgent": outcome.is_agent,
        "filePath": outcome.file_path,
        "planWasEdited": outcome.plan_was_edited,
    })
}

pub(crate) fn enter_definition() -> super::ToolDefinition {
    super::ToolDefinition::new(
        ENTER_PLAN_MODE_TOOL_NAME,
        ENTER_PLAN_MODE_DESCRIPTION,
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
    )
    .with_function_description("Request the user's approval to enter plan mode for implementation work with unresolved requirements, architectural choices or substantial changes. Direct, well-specified tasks can proceed without a separate plan. In plan mode, explore the project and write the plan to the designated plan file. Wait for approval before implementation.")
}

pub(crate) fn exit_definition() -> super::ToolDefinition {
    super::ToolDefinition::new(
        EXIT_PLAN_MODE_TOOL_NAME,
        EXIT_PLAN_MODE_DESCRIPTION,
        json!({
            "type": "object",
            "properties": {
                "allowedPrompts": {
                    "type": "array",
                    "description": "Prompt-based permissions needed to implement the plan. These describe categories of actions rather than specific commands.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "tool": {"type": "string", "enum": ["Bash"], "description": "The tool this prompt applies to"},
                            "prompt": {"type": "string", "description": "Semantic description of the action, e.g. \"run tests\", \"install dependencies\""}
                        },
                        "required": ["tool", "prompt"],
                        "additionalProperties": false
                    }
                },
                // `plan` and `planFilePath` are deliberately NOT advertised.
                // Legacy's wire schema is `zodToJsonSchema(tool.inputSchema)`
                // (`src/utils/api.ts:160`), and `inputSchema`
                // (`ExitPlanModeV2Tool.ts:77-89`) declares only
                // `allowedPrompts`; the two extra fields belong to
                // `_sdkInputSchema` (`:97-108`), which is the *SDK/hook-facing*
                // view after `normalizeToolInput` injects them from disk.
                // Captured in `.tmp-r50l1-schema.json`: the advertised
                // `properties` for ExitPlanMode is `[allowedPrompts]`.
                // They still arrive at runtime — `.passthrough()` keeps them
                // accepted, and `exit()` reads `plan` from the input map
                // regardless, matching `ExitPlanModeV2Tool.ts:249-253`.
            },
            // zod's `toJSONSchema` renders `.passthrough()` as the empty
            // schema `{}`, not `true` — measured on the wire
            // (`.tmp-r89-wire.json`, `ExitPlanMode.additionalProperties === {}`).
            // `true` accepts the same inputs but is a different contract to the
            // model, so the empty object is what ships.
            "additionalProperties": {}
        }),
    )
    .with_function_description("In plan mode, submit the implementation plan for the user's approval. Write it to the plan file named by the session before calling this tool. Include allowedPrompts only for permissions the implementation needs. Use AskUserQuestion for unresolved requirements and ExitPlanMode for plan approval.")
}






































































































































































































































































 
