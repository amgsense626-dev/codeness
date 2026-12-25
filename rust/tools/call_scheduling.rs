use super::{
    AGENT_TOOL_NAME, canonical_tool_name, lsp_tool, remote_trigger, synthetic_output, tool_search,
};
use serde_json::Value;

/// Tools the batch dispatcher may actually run on worker threads.
///
/// This is narrower than [`is_concurrency_safe`]: `AskUserQuestion`,
/// `EnterPlanMode` and `ExitPlanMode` are declared concurrency-safe by the
/// legacy tools, but they mutate session state (plan mode, answer collection),
/// so running them on a fork would silently discard that mutation. They break a
/// parallel group and execute sequentially in model order instead.
///
/// The same reasoning excludes everything added for the task/team/worktree
/// waves, even where legacy marks the tool `isConcurrencySafe()`:
///
/// * `TaskCreate`/`TaskUpdate` allocate ids and rewrite files under a lock whose
///   safety depends on the caller ordering them, and `TaskUpdate` also reads
///   back the whole list for the verification nudge.
/// * `TeamCreate`/`TeamDelete` rebind the session's task list and team context.
/// * `Config` writes the settings file and reports the value it read first.
/// * `SendMessage`/`TaskStop` mutate the shared mailbox/registry, and a fork's
///   child handle could not be reaped by the owner.
/// * `EnterWorktree`/`ExitWorktree` move the workspace root.
///
/// `TaskGet`, `TaskList` and `Config` (read-only, i.e. no `value`) *are* pure
/// reads of on-disk state, but they read through the same `TaskStore`/
/// `ConfigStore` handles the writes use, so they stay sequential too: a batch
/// that mixes one of them with a write must not see the write half-applied.
pub fn is_parallel_batchable(name: &str) -> bool {
    matches!(name, "Read" | "Glob" | "Grep" | "WebFetch" | "WebSearch")
}

/// Whether an allowed call can be executed on a private `LocalTools` worker
/// fork. This is deliberately narrower than [`is_concurrency_safe_call`]: a
/// tool can overlap in the streaming scheduler while still requiring the owner
/// `ToolRegistry` for dispatch (for example `ToolSearch` and MCP resource reads).
/// `input` is the final post-hook input so a permission-affecting hook rewrite
/// cannot reuse the safety classification of the original model call.
pub fn can_execute_on_local_fork(name: &str, input: &Value, allowed: bool) -> bool {
    let name = canonical_tool_name(name);
    allowed && is_parallel_batchable(name) && is_concurrency_safe_call(name, input)
}

/// `isConcurrencySafe()` for each built-in tool: these may run in parallel with
/// one another inside a single assistant turn.
///
/// `buildTool` defaults this to `false` (`src/Tool.ts`), so only the tools that
/// declare `isConcurrencySafe() { return true }` — or derive it from
/// `isReadOnly`, like `TaskOutput` — belong here. `TeamCreate`, `TeamDelete`,
/// `SendMessage`, `EnterWorktree` and `ExitWorktree` do not declare it, so they
/// stay out even though they touch only on-disk state.
///
/// Whether the batch dispatcher may actually fork them is the narrower
/// [`is_parallel_batchable`] question.
///
/// `Agent` declares it (`AgentTool.tsx:1273-1275`): several subagents may run in
/// one turn. It is *not* in [`is_parallel_batchable`], because a run mutates
/// this executor (the background-task registry, the roster memo) and a fork's
/// child handle could not be reaped by the owner.
pub fn is_concurrency_safe(name: &str) -> bool {
    let name = canonical_tool_name(name);
    matches!(
        name,
        "Read"
            | "Glob"
            | "Grep"
            | "WebFetch"
            | "WebSearch"
            | "AskUserQuestion"
            | "EnterPlanMode"
            | "ExitPlanMode"
            | "TaskCreate"
            | "TaskGet"
            | "TaskList"
            | "TaskUpdate"
            | "TaskStop"
            | "TaskOutput"
            | "Config"
            | AGENT_TOOL_NAME
            | lsp_tool::LSP_TOOL_NAME
            | tool_search::TOOL_SEARCH_TOOL_NAME
            | synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME
            | "CronList"
            | remote_trigger::REMOTE_TRIGGER_TOOL_NAME
            | crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME
            | crate::mcp::READ_MCP_RESOURCE_TOOL_NAME
    )
}

/// Input-aware concurrency safety for the streaming executor's scheduling:
/// the legacy declaration ([`is_concurrency_safe`]) minus the mutating
/// task-list writers this port keeps sequential (they allocate ids and
/// rewrite shared on-disk state under caller-ordered locks, and a read-back
/// must never observe a half-applied write), and minus a `Config` write
/// (`value` present). This widens *scheduling* overlap (Agent fan-out, LSP,
/// `ToolSearch`, task/MCP reads) without touching fork-execution safety, which
/// stays gated by [`is_parallel_batchable`].
pub fn is_concurrency_safe_call(name: &str, input: &Value) -> bool {
    if !is_concurrency_safe(name) {
        return false;
    }
    match canonical_tool_name(name) {
        "TaskCreate" | "TaskUpdate" | "TaskStop" => false,
        "Config" => input.get("value").is_none(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fork_safe_set_is_exactly_the_stateless_local_tools() {
        for name in ["Read", "Glob", "Grep", "WebFetch", "WebSearch"] {
            assert!(is_parallel_batchable(name), "{name} should be fork-safe");
        }
        for name in [
            "Edit",
            "Write",
            "Bash",
            "PowerShell",
            "NotebookEdit",
            "AskUserQuestion",
            "EnterPlanMode",
            "ExitPlanMode",
            "TaskCreate",
            "TaskGet",
            "TaskList",
            "TaskUpdate",
            "TaskStop",
            "TaskOutput",
            "Config",
            AGENT_TOOL_NAME,
            lsp_tool::LSP_TOOL_NAME,
            tool_search::TOOL_SEARCH_TOOL_NAME,
            synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME,
            "CronList",
            remote_trigger::REMOTE_TRIGGER_TOOL_NAME,
            crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME,
            crate::mcp::READ_MCP_RESOURCE_TOOL_NAME,
            "TeamCreate",
            "SendMessage",
            "EnterWorktree",
            "UnknownTool",
        ] {
            assert!(!is_parallel_batchable(name), "{name} must stay off forks");
        }
    }

    #[test]
    fn concurrency_safe_set_matches_legacy_declarations() {
        for name in [
            "Read",
            "Glob",
            "Grep",
            "WebFetch",
            "WebSearch",
            "AskUserQuestion",
            "EnterPlanMode",
            "ExitPlanMode",
            "TaskCreate",
            "TaskGet",
            "TaskList",
            "TaskUpdate",
            "TaskStop",
            "TaskOutput",
            "Config",
            AGENT_TOOL_NAME,
            lsp_tool::LSP_TOOL_NAME,
            tool_search::TOOL_SEARCH_TOOL_NAME,
            synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME,
            "CronList",
            remote_trigger::REMOTE_TRIGGER_TOOL_NAME,
            crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME,
            crate::mcp::READ_MCP_RESOURCE_TOOL_NAME,
        ] {
            assert!(
                is_concurrency_safe(name),
                "{name} should be concurrency-safe"
            );
        }
        for name in [
            "Edit",
            "Write",
            "Bash",
            "PowerShell",
            "NotebookEdit",
            "TeamCreate",
            "TeamDelete",
            "SendMessage",
            "EnterWorktree",
            "ExitWorktree",
            "CronCreate",
            "CronDelete",
            "TodoWrite",
            "Skill",
            "UnknownTool",
        ] {
            assert!(
                !is_concurrency_safe(name),
                "{name} must not be concurrency-safe"
            );
        }
    }

    #[test]
    fn input_aware_safety_excludes_mutating_calls_and_config_writes() {
        let empty = json!({});
        for name in [
            "TaskCreate",
            "TaskUpdate",
            "TaskStop",
            "Bash",
            "Edit",
            "Write",
        ] {
            assert!(!is_concurrency_safe_call(name, &empty));
        }
        assert!(is_concurrency_safe_call("Config", &empty));
        assert!(!is_concurrency_safe_call("Config", &json!({"value": null})));
        assert!(!is_concurrency_safe_call(
            "Config",
            &json!({"value": "dark"})
        ));
        for name in [
            "TaskGet",
            "TaskList",
            "TaskOutput",
            AGENT_TOOL_NAME,
            lsp_tool::LSP_TOOL_NAME,
            tool_search::TOOL_SEARCH_TOOL_NAME,
            synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME,
            "CronList",
            remote_trigger::REMOTE_TRIGGER_TOOL_NAME,
            crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME,
            crate::mcp::READ_MCP_RESOURCE_TOOL_NAME,
        ] {
            assert!(
                is_concurrency_safe_call(name, &empty),
                "{name} should be concurrency-safe per call"
            );
        }
    }

    #[test]
    fn aliases_use_the_same_canonical_concurrency_gates() {
        assert!(is_concurrency_safe("Task"));
        assert!(is_concurrency_safe("AgentOutputTool"));
        assert!(is_concurrency_safe("BashOutputTool"));
        assert!(is_concurrency_safe("KillShell"));
        assert!(is_concurrency_safe_call("Task", &json!({})));
        assert!(is_concurrency_safe_call("AgentOutputTool", &json!({})));
        assert!(is_concurrency_safe_call("BashOutputTool", &json!({})));
        assert!(!is_concurrency_safe_call("KillShell", &json!({})));
        assert!(!is_parallel_batchable("Task"));
        assert!(!is_parallel_batchable("AgentOutputTool"));
        assert!(!is_parallel_batchable("BashOutputTool"));
        assert!(!is_parallel_batchable("KillShell"));
        assert!(!can_execute_on_local_fork("Task", &json!({}), true));
        assert!(!can_execute_on_local_fork("KillShell", &json!({}), true));
    }

    #[test]
    fn local_fork_execution_composes_allow_batch_and_input_safety() {
        let empty = json!({});
        for name in ["Read", "Glob", "Grep", "WebFetch", "WebSearch"] {
            assert!(can_execute_on_local_fork(name, &empty, true));
            assert!(!can_execute_on_local_fork(name, &empty, false));
        }
        for name in [
            AGENT_TOOL_NAME,
            "Config",
            "TaskGet",
            tool_search::TOOL_SEARCH_TOOL_NAME,
            crate::mcp::READ_MCP_RESOURCE_TOOL_NAME,
            "Bash",
            "Edit",
        ] {
            assert!(!can_execute_on_local_fork(name, &empty, true));
        }
        assert!(!can_execute_on_local_fork(
            "WebSearch",
            &json!({"value": "irrelevant"}),
            false
        ));
    }
}
