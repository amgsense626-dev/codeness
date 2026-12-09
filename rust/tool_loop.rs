//! Provider-neutral tool dispatch: permission decisions, scheduling and result
//! normalization.
//!
//! This module owns call validation, ordering and the per-call permission /
//! execution decision. It deliberately does not parse CLI options, write
//! output, or persist sessions.
//!
//! Scheduling, as measured on the live tree:
//!
//! * The model's call order is always preserved in the result vector.
//! * Concurrency, exclusivity and arrival order are owned by
//!   [`crate::streaming_tool_executor`] (legacy
//!   `src/services/tools/StreamingToolExecutor.ts`) for BOTH a streamed and a
//!   non-streamed provider turn: `main.rs` enqueues every call of the
//!   authoritative turn and drives `next_action`. A call that is
//!   permission-`Allow` and [`crate::tools::is_parallel_batchable`] runs on a
//!   forked executor beside its safe siblings; every other call runs alone, so
//!   writes and shell commands never overlap. This module contributes the
//!   per-call decision ([`dispatch_call_with_approval`],
//!   [`dispatch_calls_with`], [`dispatch_call_with_permission_prompt`],
//!   [`dispatch_call_via_sdk_permission`]), which `main.rs`'s
//!   `run_executor_start` calls once per start.
//! * Cancellation is cooperative and checked before every call and inside
//!   long-running children.
//!
//! The whole-turn batch arm -- [`dispatch_batch`], [`DispatchOptions`],
//! `run_parallel_chunk`, `cancelled_result`/`timed_out_result` and
//! [`normalize_results`] -- plus [`result_message`] is RETAINED BUT
//! UNREACHABLE; each carries its own doc naming the superseding call site.
use crate::{
    mcp::McpRegistry,
    permission_prompt::{
        ABORTED_MESSAGE, CanUseToolAnswer, CanUseToolError, CanUseToolParams,
        can_use_tool_via_round_trip, can_use_tool_with_registry,
    },
    permissions::{
        ApprovalOutcome, DecisionReason, PermissionContext, PermissionDecision, PermissionOutcome,
        Permissions,
    },
    structured_io::{CanUseToolRequest, PermissionPromptResult, RequestFailure},
    tools::{LocalTools, ToolCall, ToolResult, is_parallel_batchable},
};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchStatus {
    Completed,
    /// Permission allowed the call, but the executor returned a tool error.
    ExecutionFailed,
    Denied,
    NeedsApproval,
    UnknownTool,
    /// The call exceeded its wall-clock budget.
    TimedOut,
    /// The call was cancelled before or during execution.
    Cancelled,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl DispatchStatus {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::ExecutionFailed => "execution_failed",
            Self::Denied => "denied",
            Self::NeedsApproval => "needs_approval",
            Self::UnknownTool => "unknown_tool",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
        }
    }

    /// True when the executor produced the result (as opposed to the dispatcher).
    pub fn was_executed(self) -> bool {
        matches!(self, Self::Completed | Self::ExecutionFailed)
    }
}

/// `Eq` is deliberately NOT derived: the inner `ToolResult` gained
/// `content_blocks: Option<Vec<serde_json::Value>>` (the array wire shape legacy's
/// `FileReadTool.ts:656-668` image arm needs) and `serde_json::Value` is only
/// `PartialEq` — a float `Number` can be `NaN`. Nothing in the tree needs `Eq` on
/// this type: no `HashSet`/`BTreeMap`/sort holds it, and the only comparison in
/// either direction is `==` against a literal (this module's tests), which
/// `PartialEq` covers. Dropping the derive is therefore the whole fix, not a
/// weakening of a used bound.
#[derive(Clone, Debug, PartialEq)]
pub struct DispatchResult {
    pub result: ToolResult,
    pub status: DispatchStatus,
    /// Validated host permission updates for the orchestrator to apply.
    pub permission_updates: Vec<Value>,
}

impl DispatchResult {
    fn new(result: ToolResult, status: DispatchStatus) -> Self {
        Self {
            result,
            status,
            permission_updates: Vec::new(),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_success(&self) -> bool {
        self.status == DispatchStatus::Completed
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_anthropic_calls(blocks: &[Value]) -> Result<Vec<ToolCall>> {
    let mut ids = HashSet::new();
    let mut calls = Vec::new();
    for block in blocks {
        if block["type"] != "tool_use" {
            continue;
        }
        let id = block["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("tool_use id missing"))?;
        if !ids.insert(id) {
            bail!("duplicate tool_use id: {id}");
        }
        let name = block["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("tool_use name missing"))?;
        let input = block
            .get("input")
            .filter(|v| v.is_object())
            .ok_or_else(|| anyhow::anyhow!("tool_use input must be an object"))?;
        calls.push(ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            input: input.clone(),
        });
    }
    Ok(calls)
}

/// `toolExecution.ts:401`: the legacy model-facing tool_result for a call
/// whose tool does not exist — the `<tool_use_error>` wrapper with the raw,
/// model-supplied name (`toolUseResult` at `:406` repeats it unwrapped, and
/// the analytics event sanitises its own copy at `:374`, which the model
/// never sees).
pub fn unknown_tool_message(tool_name: &str) -> String {
    format!("<tool_use_error>Error: No such tool available: {tool_name}</tool_use_error>")
}

/// The model-facing result for a call the policy did not allow.
///
/// The text comes from the decision's message carrier
/// (`Permissions::decide_call`), so a rule denial, a don't-ask denial and a
/// prompt-less auto-reject each render their legacy text
/// (`permissions.ts:1087`, `:515`, `:950`), an ask renders the tool's own
/// ask message or the `createPermissionRequestMessage` text
/// (`permissions.ts:137-211`, `:1208-1236`), and an unknown tool renders the
/// legacy `No such tool available` wrapper (`toolExecution.ts:369-410`).
fn denied_result(call: &ToolCall, decision: PermissionDecision) -> (ToolResult, DispatchStatus) {
    let status = match decision.outcome() {
        PermissionOutcome::Allow => unreachable!("an allowed call is dispatched, not denied"),
        PermissionOutcome::Deny => DispatchStatus::Denied,
        PermissionOutcome::NeedsApproval => DispatchStatus::NeedsApproval,
        PermissionOutcome::Unknown => DispatchStatus::UnknownTool,
    };
    // An unknown tool has no permission text; the dispatcher owns its message.
    let message = decision
        .message_for_call(call)
        .unwrap_or_else(|| unknown_tool_message(&call.name));
    (ToolResult::failure(call.id.clone(), message), status)
}

/// Execute an allowed tool behind the dispatcher panic boundary.
///
/// Tool implementations are supplied by callers as closures, so the
/// dispatcher cannot require them to be `UnwindSafe`.  Treat a panic from the
/// actual execution closure as an ordinary tool failure instead of allowing it
/// to unwind the turn loop (or the TUI driver).
fn execute_safely(call: &ToolCall, execute: impl FnOnce(&ToolCall) -> ToolResult) -> ToolResult {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(call))) {
        Ok(result) => result,
        Err(_) => ToolResult::failure(call.id.clone(), "tool execution panicked"),
    }
}

/// Shared permission/error encoding for production registry and local-only
/// callers. The integration caller supplies its own execution closure for MCP.
/// Preserve model order; local writes are intentionally serial.
pub fn dispatch_one(
    call: &ToolCall,
    decision: PermissionDecision,
    execute: impl FnOnce(&ToolCall) -> ToolResult,
) -> DispatchResult {
    match decision.outcome() {
        PermissionOutcome::Allow => {
            let result = execute_safely(call, execute);
            let status = if result.is_error {
                DispatchStatus::ExecutionFailed
            } else {
                DispatchStatus::Completed
            };
            DispatchResult::new(result, status)
        }
        _ => {
            let (result, status) = denied_result(call, decision);
            DispatchResult::new(result, status)
        }
    }
}

/// Decide and dispatch one model call from the active registry. Integrators
/// validate active tool names first, then supply registry.execute as closure.
pub fn dispatch_call(
    call: &ToolCall,
    permissions: &Permissions,
    context: &PermissionContext,
    execute: impl FnOnce(&ToolCall) -> ToolResult,
) -> DispatchResult {
    dispatch_one(call, permissions.decide_call(call, context), execute)
}

/// Decide and dispatch one call, resolving an `Ask` through `approve`.
///
/// The approver is consulted only when the policy outcome is `NeedsApproval`;
/// an `Allow`, `Deny` or `Unknown` outcome is never re-opened.
///
/// When the approver reports that no prompt could be shown
/// ([`ApprovalOutcome::Unavailable`]), the legacy headless path auto-rejects
/// with `AUTO_REJECT_MESSAGE` (`permissions.ts:932-951`); the decision stays
/// `NeedsApproval` (its structured status is unchanged) but its carrier records
/// [`DecisionReason::PromptsUnavailable`] so the rendered text is the legacy
/// one.
pub fn dispatch_call_with_approval(
    call: &ToolCall,
    permissions: &Permissions,
    context: &PermissionContext,
    approve: impl FnOnce(&ToolCall) -> ApprovalOutcome,
    execute: impl FnOnce(&ToolCall) -> ToolResult,
) -> DispatchResult {
    let mut approval = None;
    let decision = permissions.decide_with_approval(call, context, |call| {
        let answer = approve(call);
        approval = Some(answer);
        answer
    });
    let decision = match approval {
        Some(ApprovalOutcome::Unavailable) => {
            decision.with_reason(DecisionReason::PromptsUnavailable)
        }
        _ => decision,
    };
    dispatch_one(call, decision, execute)
}

/// Dispatch a whole provider turn through the same permission boundary used by
/// the production loop. The closure is deliberately provider-neutral: callers
/// can route built-ins, MCP, or another registry without duplicating the
/// deny/approval/unknown encoding.
pub fn dispatch_calls_with(
    calls: &[ToolCall],
    permissions: &Permissions,
    context: &PermissionContext,
    mut execute: impl FnMut(&ToolCall) -> ToolResult,
) -> Vec<DispatchResult> {
    calls
        .iter()
        .map(|call| dispatch_call(call, permissions, context, |call| execute(call)))
        .collect()
}

/// As [`dispatch_calls_with`], but resolving `Ask` outcomes through `approve`
/// so a session with an interactive prompt never needs a second pass.
pub fn dispatch_calls_with_approval(
    calls: &[ToolCall],
    permissions: &Permissions,
    context: &PermissionContext,
    mut approve: impl FnMut(&ToolCall) -> ApprovalOutcome,
    mut execute: impl FnMut(&ToolCall) -> ToolResult,
) -> Vec<DispatchResult> {
    calls
        .iter()
        .map(|call| {
            dispatch_call_with_approval(
                call,
                permissions,
                context,
                |call| approve(call),
                |call| execute(call),
            )
        })
        .collect()
}

/// Decide and dispatch one call, resolving `Ask` through the
/// `--permission-prompt-tool` consumer.
///
/// This is the [`crate::permission_prompt`] consumer the turn loop was missing:
/// when `prompt_tool` is `Some`, an `Ask` is *not* left as
/// [`DispatchStatus::NeedsApproval`] — the would-ask call is routed to the named
/// MCP tool, and the tool's allow (optionally rewritten input) or deny answer is
/// what the dispatcher acts on. Everything the seam already covers applies: a
/// policy allow/deny is returned untouched, an aborted prompt denies with
/// [`crate::permission_prompt::ABORTED_MESSAGE`], and a malformed reply is
/// rejected rather than run.
///
/// It is the port of the wiring `src/cli/print.ts:4294-4324` (`getCanUseToolFn`,
/// the lazy MCP arm) performs through `createCanUseToolWithPermissionPrompt`
/// (`:4149-4263`), grafted onto the Rust `decide → dispatch` boundary:
///
/// 1. `find_tool` is legacy's lazy first-call `getMcpTools().find(t =>
///    toolMatchesName(t, name))`; `Err` carries the two fatal
///    [`CanUseToolError`] strings the caller must surface (legacy writes them to
///    stderr and `gracefulShutdownSync(1)`s, `print.ts:4311-4322`). It is only
///    consulted on the first would-ask call, and the resolved name is cached, so
///    a still-connecting MCP list is not re-read on every prompt.
/// 2. `check_permissions` is `hasPermissionsToUseTool`; it is only reached on
///    that first would-ask call, because a policy allow/deny and a
///    [`CanUseToolAnswer::Policy`] both short-circuit before the tool is
///    consulted.
/// 3. `is_aborted` is `toolUseContext.abortController.signal.aborted`
///    (`:4192-4203`, `:4225-4235`).
///
/// On a prompt-tool **allow** the answer's input rewrite
/// (`PermissionPromptToolResultSchema.ts:110-114`) replaces the call's input
/// before execution — the `updatedInput` legacy threads onto `processedInput`
/// (`toolExecution.ts:1130-1132`) — and is returned as [`DispatchResult::updated_input`]
/// so a caller can fold it back into its own call record.
///
/// When `prompt_tool` is `None` the call is the plain
/// [`dispatch_call_with_approval`] fast path: no registry is touched and the
/// `NeedsApproval` outcome survives unchanged.
pub fn dispatch_call_with_permission_prompt(
    call: &ToolCall,
    permissions: &Permissions,
    context: &PermissionContext,
    registry: Option<&Arc<Mutex<McpRegistry>>>,
    prompt_tool: Option<&str>,
    resolved_prompt_tool: &mut Option<String>,
    is_aborted: impl Fn() -> bool,
    find_tool: impl FnOnce() -> Result<(), CanUseToolError>,
    execute: impl FnOnce(&ToolCall) -> ToolResult,
) -> DispatchResult {
    let Some(prompt_tool) = prompt_tool else {
        return dispatch_call_with_approval(
            call,
            permissions,
            context,
            |_| ApprovalOutcome::Unavailable,
            execute,
        );
    };
    let registry = registry.expect("a prompt tool requires the MCP registry");
    let decision = permissions.decide_call(call, context);
    if decision.outcome() != PermissionOutcome::NeedsApproval {
        return dispatch_one(call, decision, execute);
    }
    // Lazy first-call resolution (`print.ts:4297-4324`): validate on the first
    // would-ask call, cache the name, never re-read the tool list after.
    if resolved_prompt_tool.is_none() {
        if let Err(error) = find_tool() {
            return DispatchResult {
                permission_updates: Vec::new(),
                result: ToolResult::failure(call.id.clone(), error.message()),
                status: DispatchStatus::Denied,
            };
        }
        *resolved_prompt_tool = Some(prompt_tool.to_string());
    }
    let name = resolved_prompt_tool
        .clone()
        .unwrap_or_else(|| prompt_tool.to_string());
    let params = CanUseToolParams {
        tool_name: &call.name,
        input: &call.input,
        tool_use_id: Some(&call.id),
        force_decision: None,
    };
    let answer =
        match can_use_tool_with_registry(registry, &name, &params, &mut || decision, is_aborted) {
            Ok(answer) => answer,
            Err(error) => {
                return DispatchResult {
                    permission_updates: Vec::new(),
                    result: ToolResult::failure(call.id.clone(), error.message()),
                    status: DispatchStatus::Denied,
                };
            }
        };
    match &answer {
        CanUseToolAnswer::Policy(policy) => dispatch_one(call, *policy, execute),
        CanUseToolAnswer::Allow { .. } => {
            // `PermissionPromptToolResultSchema.ts:110-114`: an `updatedInput`
            // the tool returned replaces the call input before execution; an
            // empty/absent one keeps the original. `toolExecution.ts:1130-1132`
            // is where legacy threads it onto `processedInput`.
            let rewritten = answer
                .updated_input()
                .and_then(Value::as_object)
                .map(|input| ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input: Value::Object(input.clone()),
                })
                .unwrap_or_else(|| call.clone());
            let result = execute_safely(&rewritten, execute);
            let status = if result.is_error {
                DispatchStatus::ExecutionFailed
            } else {
                DispatchStatus::Completed
            };
            DispatchResult {
                result,
                status,
                permission_updates: answer.updated_permissions().to_vec(),
            }
        }
        CanUseToolAnswer::Deny { .. } | CanUseToolAnswer::Aborted { .. } => DispatchResult {
            permission_updates: Vec::new(),
            result: ToolResult::failure(
                call.id.clone(),
                answer.message(&call.name, &call.input).unwrap_or_default(),
            ),
            status: DispatchStatus::Denied,
        },
    }
}

/// Decide and dispatch one call, resolving an `Ask` through the SDK socket.
///
/// This is the turn-loop caller [`crate::permission_prompt::can_use_tool_via_structured_io`]
/// was missing: `--sdk-url` forces the `'stdio'` strategy
/// (`src/cli/print.ts:801-806`), so a would-ask call must send a `can_use_tool`
/// control request to the SDK host and act on its answer
/// (`getCanUseToolFn`, `:4273-4275` → `StructuredIO.createCanUseTool`,
/// `src/cli/structuredIO.ts:533-657`).
///
/// * `round_trip` performs the socket exchange. It is a callback, not a
///   borrowed transport, so a caller that shares one `RemoteIo` behind a mutex
///   locks only for the exchange and releases the lock before the tool runs.
/// * `is_aborted` is `toolUseContext.abortController.signal.aborted`; it is
///   checked before the request and again after the answer, and an abort wins
///   over a host allow (`:4192-4203`, `:4225-4235`, with
///   [`ABORTED_MESSAGE`]).
/// * `abort_session` runs for a `deny` carrying `interrupt` — legacy aborts the
///   turn's controller (`PermissionPromptToolResultSchema.ts:117-122`).
///
/// A policy allow/deny never reaches the socket, and a request/schema failure
/// denies with legacy's catch text
/// (`Tool permission request failed: ${error}`).
#[allow(clippy::too_many_arguments)]
pub fn dispatch_call_via_sdk_permission(
    call: &ToolCall,
    permissions: &Permissions,
    context: &PermissionContext,
    mut round_trip: impl FnMut(
        &CanUseToolRequest,
        Option<&str>,
    ) -> Result<PermissionPromptResult, RequestFailure>,
    is_aborted: impl Fn() -> bool,
    abort_session: impl FnOnce(),
    execute: impl FnOnce(&ToolCall) -> ToolResult,
) -> DispatchResult {
    let (decision, ask_details) = permissions.decide_call_detailed(call, context);
    if decision.outcome() != PermissionOutcome::NeedsApproval {
        return dispatch_one(call, decision, execute);
    }
    if is_aborted() {
        return DispatchResult {
            permission_updates: Vec::new(),
            result: ToolResult::failure(call.id.clone(), ABORTED_MESSAGE),
            status: DispatchStatus::Denied,
        };
    }
    // The optional payload fields (`permission_suggestions`, `blocked_path`,
    // `decision_reason`) come from `hasPermissionsToUseTool` in legacy and are
    // carried out-of-band by `decide_call_detailed`; absent fields stay absent
    // (not `null`), exactly as `JSON.stringify` drops `undefined`. `agent_id`
    // still has no source in this port: the call has no subagent identity at
    // this seam, so it is omitted rather than invented.
    let mut request = CanUseToolRequest::new(&call.name, call.input.clone(), &call.id);
    if let Some(details) = ask_details.as_ref() {
        request.permission_suggestions = details.suggestions.clone();
        request.blocked_path = details.blocked_path.clone();
        request.decision_reason = details.decision_reason.clone();
    }
    let answer = match can_use_tool_via_round_trip(
        &mut round_trip,
        &request,
        Some(decision),
        &mut || decision,
        None,
    ) {
        Ok(answer) => answer,
        Err(error) => {
            let detail = match error {
                CanUseToolError::Stdio(failure) => failure.to_string(),
                other => other.message(),
            };
            return DispatchResult {
                permission_updates: Vec::new(),
                result: ToolResult::failure(
                    call.id.clone(),
                    format!("Tool permission request failed: {detail}"),
                ),
                status: DispatchStatus::Denied,
            };
        }
    };
    if is_aborted() {
        return DispatchResult {
            permission_updates: Vec::new(),
            result: ToolResult::failure(call.id.clone(), ABORTED_MESSAGE),
            status: DispatchStatus::Denied,
        };
    }
    match &answer {
        CanUseToolAnswer::Policy(policy) => dispatch_one(call, *policy, execute),
        CanUseToolAnswer::Allow { .. } => {
            let rewritten = answer
                .updated_input()
                .and_then(Value::as_object)
                .map(|input| ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input: Value::Object(input.clone()),
                })
                .unwrap_or_else(|| call.clone());
            let result = execute_safely(&rewritten, execute);
            let status = if result.is_error {
                DispatchStatus::ExecutionFailed
            } else {
                DispatchStatus::Completed
            };
            DispatchResult {
                result,
                status,
                permission_updates: answer.updated_permissions().to_vec(),
            }
        }
        CanUseToolAnswer::Deny { .. } | CanUseToolAnswer::Aborted { .. } => {
            if answer.aborts_session() {
                abort_session();
            }
            DispatchResult {
                permission_updates: Vec::new(),
                result: ToolResult::failure(
                    call.id.clone(),
                    answer.message(&call.name, &call.input).unwrap_or_default(),
                ),
                status: DispatchStatus::Denied,
            }
        }
    }
}

/// Compatibility helper for callers that own only the local tool set.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn dispatch_calls(
    calls: &[ToolCall],
    tools: &mut LocalTools,
    permissions: &Permissions,
    context: &PermissionContext,
) -> Vec<DispatchResult> {
    dispatch_calls_with(calls, permissions, context, |call| tools.execute(call))
}

/// Scheduling options for [`dispatch_batch`], and dead with it: nothing outside
/// this module's tests constructs one. See [`dispatch_batch`] for the
/// superseding path.
#[derive(Clone)]
#[allow(dead_code)]
pub struct DispatchOptions {
    /// Wall-clock budget for each parallel group. `None` waits indefinitely.
    pub timeout: Option<Duration>,
    /// Upper bound on worker threads started for one group.
    pub max_parallel: usize,
    /// Cooperative cancellation, shared with the workers.
    pub cancel: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl Default for DispatchOptions {
    fn default() -> Self {
        Self {
            timeout: Some(Duration::from_secs(60)),
            max_parallel: 4,
            cancel: None,
        }
    }
}

/// Builders for the retained-but-dead [`DispatchOptions`]. No caller needs them:
/// the live scheduler takes cancellation through
/// `StreamingToolExecutor::with_cancel` (`main.rs:16776-16779`) and its
/// parallelism from the executor's own exclusivity rule.
#[allow(dead_code)]
impl DispatchOptions {
    pub fn with_cancel(mut self, cancel: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_max_parallel(mut self, max_parallel: usize) -> Self {
        self.max_parallel = max_parallel.max(1);
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|cancel| cancel())
    }
}

fn cancelled_result(call: &ToolCall) -> DispatchResult {
    DispatchResult {
        permission_updates: Vec::new(),
        result: ToolResult::failure(&call.id, "tool execution cancelled"),
        status: DispatchStatus::Cancelled,
    }
}

fn timed_out_result(call: &ToolCall, timeout: Option<Duration>) -> DispatchResult {
    let message = match timeout {
        Some(timeout) => format!(
            "tool {} timed out after {} ms",
            call.name,
            timeout.as_millis()
        ),
        None => format!("tool {} timed out", call.name),
    };
    DispatchResult {
        permission_updates: Vec::new(),
        result: ToolResult::failure(&call.id, message),
        status: DispatchStatus::TimedOut,
    }
}

/// Run one parallel chunk of batchable calls.
///
/// Returns results in chunk order plus the forks that finished, so the caller
/// can fold their read snapshots back into the owning executor. A worker that
/// exceeds the budget (or whose thread panics) yields a
/// [`DispatchStatus::TimedOut`] entry and no fork: an unfinished call must not
/// look like it succeeded, and its snapshot must not be adopted.
fn run_parallel_chunk(
    calls: &[ToolCall],
    tools: &LocalTools,
    options: &DispatchOptions,
) -> (Vec<DispatchResult>, Vec<Option<LocalTools>>) {
    if options.is_cancelled() {
        let results = calls.iter().map(cancelled_result).collect();
        return (results, (0..calls.len()).map(|_| None).collect());
    }
    let (tx, rx) = mpsc::channel::<(usize, DispatchResult, LocalTools)>();
    for (index, call) in calls.iter().enumerate() {
        let mut fork = tools.fork();
        let call = call.clone();
        let tx = tx.clone();
        let cancel = options.cancel.clone();
        thread::spawn(move || {
            let result =
                fork.execute_with_cancel(&call, || cancel.as_ref().is_some_and(|cancel| cancel()));
            let status = if result.is_error {
                DispatchStatus::ExecutionFailed
            } else {
                DispatchStatus::Completed
            };
            let _ = tx.send((index, DispatchResult::new(result, status), fork));
        });
    }
    drop(tx);

    let deadline = options.timeout.map(|timeout| Instant::now() + timeout);
    let mut slots: Vec<Option<DispatchResult>> = (0..calls.len()).map(|_| None).collect();
    let mut forks: Vec<Option<LocalTools>> = (0..calls.len()).map(|_| None).collect();
    let mut received = 0usize;
    while received < calls.len() {
        let waited = match deadline {
            Some(deadline) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                rx.recv_timeout(remaining)
            }
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match waited {
            Ok((index, result, fork)) => {
                slots[index] = Some(result);
                forks[index] = Some(fork);
                received += 1;
            }
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let mut out = Vec::with_capacity(calls.len());
    for (index, slot) in slots.into_iter().enumerate() {
        out.push(slot.unwrap_or_else(|| timed_out_result(&calls[index], options.timeout)));
    }
    (out, forks)
}

/// **RETAINED BUT UNREACHABLE (lane TOOLLOOP-DISPOSE).** This is the
/// non-streaming half of the legacy turn loop -- `runTools`
/// (`src/services/tools/toolOrchestration.ts:19`) and its
/// `partitionToolCalls` batch arm (`:91-116`) -- and
/// [`crate::streaming_tool_executor`] supersedes it for BOTH of legacy's
/// branches: `main.rs` builds one `StreamingToolExecutor` per turn
/// (`main.rs:16773-16779`), queues every call of the authoritative turn into it
/// -- streamed blocks at `main.rs:16805-16814`, a non-streamed turn's calls at
/// `main.rs:17235-17252` -- and drives `next_action` at `main.rs:17262-17425`.
/// Concurrency, exclusivity and arrival order are decided there
/// (`start.concurrency_safe` + `Allow`, `main.rs:15872-15910`, over the same
/// [`crate::tools::is_parallel_batchable`] rule this arm applies), so the batch
/// arm has no case the live path cannot cover -- with one exception that is not
/// a legacy rule: the wall-clock group budget ([`DispatchOptions::timeout`] ->
/// [`DispatchStatus::TimedOut`]). Legacy's concurrent arm is
/// `all(..., getMaxToolUseConcurrency())` and has no deadline
/// (`toolOrchestration.ts:152-177`), so that budget is a Rust-only extra with
/// no anchor to restore.
///
/// Nothing in the crate calls this outside this module's tests. Retained rather
/// than deleted, but deliberately NOT mounted: running it beside the executor
/// would decide the same calls twice.
#[allow(dead_code)]
pub fn dispatch_batch(
    calls: &[ToolCall],
    tools: &mut LocalTools,
    permissions: &Permissions,
    context: &PermissionContext,
    options: &DispatchOptions,
) -> Vec<DispatchResult> {
    let mut results: Vec<DispatchResult> = Vec::with_capacity(calls.len());
    let mut index = 0;
    while index < calls.len() {
        if options.is_cancelled() {
            results.push(cancelled_result(&calls[index]));
            index += 1;
            continue;
        }
        let call = &calls[index];
        let decision = permissions.decide_call(call, context);
        let parallel = decision == PermissionDecision::Allow
            && is_parallel_batchable(&call.name)
            && calls.len() > 1;
        if !parallel {
            results.push(dispatch_one(call, decision, |call| {
                tools.execute_with_cancel(call, || {
                    options.cancel.as_ref().is_some_and(|cancel| cancel())
                })
            }));
            index += 1;
            continue;
        }
        // Collect the maximal run of batchable, allowed calls.
        let mut end = index;
        while end < calls.len() {
            let candidate = &calls[end];
            if !is_parallel_batchable(&candidate.name)
                || permissions.decide_call(candidate, context) != PermissionDecision::Allow
            {
                break;
            }
            end += 1;
        }
        let run = &calls[index..end];
        if run.len() == 1 {
            results.push(dispatch_one(&run[0], PermissionDecision::Allow, |call| {
                tools.execute_with_cancel(call, || {
                    options.cancel.as_ref().is_some_and(|cancel| cancel())
                })
            }));
        } else {
            let width = options.max_parallel.max(1);
            for chunk in run.chunks(width) {
                let (chunk_results, forks) = run_parallel_chunk(chunk, tools, options);
                for fork in forks.into_iter().flatten() {
                    tools.merge_from(&fork);
                }
                results.extend(chunk_results);
            }
        }
        index = end;
    }
    normalize_results(calls, results)
}

/// Guarantee exactly one result per call, in model order.
///
/// Extra results are dropped and missing ones become explicit failures, so a
/// dispatcher bug can never silently shift results onto the wrong call.
pub fn normalize_results(calls: &[ToolCall], results: Vec<DispatchResult>) -> Vec<DispatchResult> {
    let mut slots: Vec<Option<DispatchResult>> = (0..calls.len()).map(|_| None).collect();
    for entry in results {
        if let Some(position) = calls.iter().position(|call| call.id == entry.result.id) {
            if slots[position].is_none() {
                slots[position] = Some(entry);
            }
        }
    }
    slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.unwrap_or_else(|| DispatchResult {
                permission_updates: Vec::new(),
                result: ToolResult::failure(
                    &calls[index].id,
                    format!("no result was produced for tool {}", calls[index].name),
                ),
                status: DispatchStatus::ExecutionFailed,
            })
        })
        .collect()
}

/// **RETAINED BUT UNREACHABLE (lane TOOLLOOP-DISPOSE).** Nothing in the crate
/// calls this: the live turn builds the user tool-result message as an
/// [`crate::api::RichMessage`] instead -- `main.rs:17390-17397` pushes one
/// `api::ContentBlock::ToolResult` per yielded result and `main.rs:17504-17508`
/// wraps them as `role: "user"`, which is byte-for-byte the
/// `{"role":"user","content":[…]}` object this helper returns.
///
/// The legacy anchor for that arm is `src/services/tools/toolExecution.ts`
/// returning the `tool_result` blocks that `src/query.ts` appends as a user
/// message; there is no separate "encode the batch" step to port. Kept rather
/// than deleted because it is the documented provider-neutral shape of
/// [`ToolResult::anthropic_block`], and `#[allow(dead_code)]` is the honest
/// marker (`docs/rust-rewrite/UNWIRED_FUNCTIONS.md`).
#[allow(dead_code)]
pub fn result_message(results: &[ToolResult]) -> Value {
    json!({
        "role": "user",
        "content": results.iter().map(ToolResult::anthropic_block).collect::<Vec<_>>()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, name: &str, input: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            input,
        }
    }

    #[test]
    fn calls_and_errors_pair_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = vec![
            json!({"type":"tool_use","id":"one","name":"Read","input":{"file_path":"missing"}}),
            json!({"type":"tool_use","id":"two","name":"Bash","input":{"command":"npm install"}}),
        ];
        let calls = parse_anthropic_calls(&blocks).unwrap();
        assert!(parse_anthropic_calls(&[blocks[0].clone(), blocks[0].clone()]).is_err());
        let dispatched = dispatch_calls(
            &calls,
            &mut LocalTools::new(dir.path()).unwrap(),
            &Permissions::default(),
            &PermissionContext::default(),
        );
        assert_eq!(dispatched.len(), 2);
        assert_eq!(dispatched[0].status, DispatchStatus::ExecutionFailed);
        assert_eq!(dispatched[1].status, DispatchStatus::NeedsApproval);
        assert!(dispatched.iter().all(|item| item.result.is_error));
        let message = result_message(
            &dispatched
                .iter()
                .map(|item| item.result.clone())
                .collect::<Vec<_>>(),
        );
        assert_eq!(message["content"][0]["tool_use_id"], "one");
        assert_eq!(message["content"][1]["tool_use_id"], "two");
    }

    #[test]
    fn shared_dispatcher_routes_external_registry_without_bypassing_policy() {
        let calls = vec![call("read", "Read", json!({"file_path":"x"}))];
        let mut executed = Vec::new();
        let results = dispatch_calls_with(
            &calls,
            &Permissions::default(),
            &PermissionContext::default(),
            |call| {
                executed.push(call.id.clone());
                ToolResult::success(&call.id, "external registry result")
            },
        );
        assert_eq!(executed, ["read"]);
        assert_eq!(results[0].status, DispatchStatus::Completed);
        assert_eq!(results[0].result.content, "external registry result");

        let denied = dispatch_calls_with(
            &[call(
                "write",
                "Write",
                json!({"file_path":"x", "content":"x"}),
            )],
            &Permissions::default(),
            &PermissionContext::default(),
            |_| panic!("denied calls must not reach registry"),
        );
        assert_eq!(denied[0].status, DispatchStatus::NeedsApproval);
        assert!(denied[0].result.is_error);
    }

    #[test]
    fn dispatch_one_keeps_denial_out_of_execution() {
        let blocked = call("blocked", "Bash", json!({"command":"pwd"}));
        let denied = dispatch_one(&blocked, PermissionDecision::NeedsApproval, |_| {
            panic!("executed denied call")
        });
        assert_eq!(denied.status, DispatchStatus::NeedsApproval);
        assert!(denied.result.is_error);
        assert_eq!(denied.result.id, "blocked");
    }

    #[test]
    fn dispatch_one_converts_executor_panic_to_execution_failure() {
        let allowed = call("panic", "Read", json!({"file_path":"x"}));
        let result = dispatch_one(&allowed, PermissionDecision::Allow, |_| {
            panic!("simulated tool panic")
        });

        assert_eq!(result.status, DispatchStatus::ExecutionFailed);
        assert_eq!(result.result.id, "panic");
        assert_eq!(result.result.content, "tool execution panicked");
        assert!(result.result.is_error);
    }

    #[test]
    fn approval_resolves_only_ask_outcomes() {
        let permissions = Permissions::default();
        let context = PermissionContext::default();
        let write = call("w", "Write", json!({"file_path":"x","content":"y"}));
        let approved = dispatch_call_with_approval(
            &write,
            &permissions,
            &context,
            |_| ApprovalOutcome::Approved,
            |call| ToolResult::success(&call.id, "wrote"),
        );
        assert_eq!(approved.status, DispatchStatus::Completed);

        let rejected = dispatch_call_with_approval(
            &write,
            &permissions,
            &context,
            |_| ApprovalOutcome::Rejected,
            |_| panic!("a rejected call must not execute"),
        );
        assert_eq!(rejected.status, DispatchStatus::Denied);

        let unavailable = dispatch_call_with_approval(
            &write,
            &permissions,
            &context,
            |_| ApprovalOutcome::Unavailable,
            |_| panic!("an unavailable prompt must not execute"),
        );
        assert_eq!(unavailable.status, DispatchStatus::NeedsApproval);

        // An allow outcome never consults the approver.
        let read = call("r", "Read", json!({"file_path":"x"}));
        let allowed = dispatch_call_with_approval(
            &read,
            &permissions,
            &context,
            |_| panic!("allow must not prompt"),
            |call| ToolResult::success(&call.id, "content"),
        );
        assert_eq!(allowed.status, DispatchStatus::Completed);
    }

    #[test]
    fn approval_and_unknown_are_structured_without_execution() {
        let dir = tempfile::tempdir().unwrap();
        let calls = vec![
            call("write", "Write", json!({"file_path":"x", "content":"x"})),
            call("unknown", "NotARealTool", json!({})),
        ];
        let results = dispatch_calls(
            &calls,
            &mut LocalTools::new(dir.path()).unwrap(),
            &Permissions::default(),
            &PermissionContext::default(),
        );
        assert_eq!(results[0].status, DispatchStatus::NeedsApproval);
        assert_eq!(results[1].status, DispatchStatus::UnknownTool);
        assert!(!dir.path().join("x").exists());
    }

    #[test]
    fn normalize_results_keeps_one_result_per_call_in_order() {
        let calls = vec![
            call("a", "Read", json!({"file_path":"a"})),
            call("b", "Read", json!({"file_path":"b"})),
        ];
        // Out of order and missing one entry.
        let normalized = normalize_results(
            &calls,
            vec![DispatchResult {
                permission_updates: Vec::new(),
                result: ToolResult::success("b", "second"),
                status: DispatchStatus::Completed,
            }],
        );
        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized[0].result.id, "a");
        assert!(normalized[0].result.is_error);
        assert!(
            normalized[0]
                .result
                .content
                .contains("no result was produced for tool Read")
        );
        assert_eq!(normalized[1].result.content, "second");

        // Extra entries for unknown ids are dropped.
        let normalized = normalize_results(
            &calls,
            vec![
                DispatchResult {
                    permission_updates: Vec::new(),
                    result: ToolResult::success("zz", "extra"),
                    status: DispatchStatus::Completed,
                },
                DispatchResult {
                    permission_updates: Vec::new(),
                    result: ToolResult::success("a", "first"),
                    status: DispatchStatus::Completed,
                },
            ],
        );
        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized[0].result.content, "first");
        assert!(normalized[1].result.is_error);
    }

    #[test]
    fn status_labels_are_stable() {
        assert_eq!(DispatchStatus::Completed.as_str(), "completed");
        assert_eq!(DispatchStatus::TimedOut.as_str(), "timed_out");
        assert_eq!(DispatchStatus::Cancelled.as_str(), "cancelled");
        assert!(DispatchStatus::Completed.was_executed());
        assert!(!DispatchStatus::Denied.was_executed());
        assert!(!DispatchStatus::TimedOut.was_executed());
    }

    /// The dispatcher's denial results carry the legacy permission texts
    /// (`permissions.ts:1087`, `:515`, `:137-211`) instead of a dispatcher
    /// phrase, chosen by the decision's carrier.
    #[test]
    fn denial_texts_reproduce_the_legacy_permission_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(dir.path()).unwrap();
        let context = PermissionContext::default();
        let bash = call("b", "Bash", json!({"command":"npm install"}));
        let write = call("w", "Write", json!({"file_path":"x", "content":"y"}));

        // A rule denial renders the deny-rule text.
        let denied = Permissions::with_tool_filters(None::<[&str; 0]>, ["Bash"]);
        let results = dispatch_calls(std::slice::from_ref(&bash), &mut tools, &denied, &context);
        assert_eq!(results[0].status, DispatchStatus::Denied);
        assert_eq!(
            results[0].result.content,
            crate::permissions::tool_denied_message("Bash")
        );

        // don't-ask mode renders its own denial text.
        let dont_ask = Permissions::for_mode(crate::permissions::PermissionMode::DontAsk);
        let results = dispatch_calls(std::slice::from_ref(&bash), &mut tools, &dont_ask, &context);
        assert_eq!(results[0].status, DispatchStatus::Denied);
        assert_eq!(
            results[0].result.content,
            crate::permissions::dont_ask_reject_message("Bash")
        );

        // An unresolved ask renders the createPermissionRequestMessage text.
        let results = dispatch_calls(
            std::slice::from_ref(&write),
            &mut tools,
            &Permissions::default(),
            &context,
        );
        assert_eq!(results[0].status, DispatchStatus::NeedsApproval);
        assert_eq!(
            results[0].result.content,
            "Claude requested permissions to use Write, but you haven't granted it yet."
        );

        // An MCP tool's ask keeps that same legacy ask text (the passthrough
        // message is only the carrier; step 3 replaces it, `permissions.ts:1299-1310`).
        let mut mcp = Permissions::default();
        mcp.register_tools(["mcp__fixture__list"]);
        let results = dispatch_calls(
            &[call("m", "mcp__fixture__list", json!({}))],
            &mut tools,
            &mcp,
            &context,
        );
        assert_eq!(results[0].status, DispatchStatus::NeedsApproval);
        assert_eq!(
            results[0].result.content,
            crate::permissions::create_permission_request_message("mcp__fixture__list", None)
        );
    }

    /// The auto-mode classifier's denial reaches the model-facing tool_result
    /// verbatim.
    ///
    /// Legacy returns the classifier's text as `PermissionResult.message`
    /// (`permissions.ts:903-911`, `:845-868`) and `toolExecution.ts:1023-1036`
    /// puts that exact string on the wire as the `tool_result.content` with
    /// `is_error: true`. The Rust policy used to collapse every Bash deny into
    /// `DecisionReason::ProcessCheck`, so the classifier bytes stopped at
    /// `PermissionResult.message` and the model received the generic deny-rule
    /// text instead. These are the literals from the legacy builders (also
    /// pinned in `rust/messages.rs` and `rust/tools/mod.rs`), asserted at the
    /// `dispatch_call` seam so the whole chain — policy → decision carrier →
    /// `denied_result` — is exercised.
    #[test]
    fn auto_mode_classifier_denials_reach_the_model_verbatim() {
        /// `buildYoloRejectionMessage('rm -rf /')`, `BASH_CLASSIFIER` off.
        const LEGACY_YOLO_REJECTION: &str = "Permission for this action has been denied. Reason: rm -rf /. If you have other tasks that don't depend on this action, continue working on those. IMPORTANT: You *may* attempt to accomplish this action using other tools that might naturally be used to accomplish this goal, e.g. using head instead of cat. But you *should not* attempt to work around this denial in malicious ways, e.g. do not use your ability to run tests to execute non-test actions. You should only try to work around this restriction in reasonable ways that do not attempt to bypass the intent behind this denial. If you believe this capability is essential to complete the user's request, STOP and explain to the user what you were trying to do and why you need this permission. Let the user decide how to proceed. To allow this type of action in the future, the user can add a Bash permission rule to their settings.";
        /// `buildClassifierUnavailableMessage('Bash', 'claude-haiku-4-5')`.
        const LEGACY_CLASSIFIER_UNAVAILABLE: &str = "claude-haiku-4-5 is temporarily unavailable, so auto mode cannot determine the safety of Bash right now. Wait briefly and then try this action again. If it keeps failing, continue with other tasks that don't require this action and come back to it later. Note: reading files, searching code, and other read-only operations do not require the classifier and can still be used.";

        let context = PermissionContext::default();
        let bash = call("classifier", "Bash", json!({"command":"rm -rf /"}));

        let blocked = Permissions::for_mode(crate::permissions::PermissionMode::Auto)
            .with_auto_mode_verdict(crate::tools::AutoModeVerdict::Blocked { reason: "rm -rf /" });
        let dispatches = dispatch_calls(
            std::slice::from_ref(&bash),
            &mut LocalTools::new(std::env::temp_dir().as_path()).unwrap(),
            &blocked,
            &context,
        );
        assert_eq!(dispatches[0].status, DispatchStatus::Denied);
        assert!(dispatches[0].result.is_error);
        assert_eq!(dispatches[0].result.content, LEGACY_YOLO_REJECTION);
        assert_eq!(dispatches[0].result.content.len(), 888);

        let unavailable = Permissions::for_mode(crate::permissions::PermissionMode::Auto)
            .with_auto_mode_verdict(crate::tools::AutoModeVerdict::Unavailable {
                model: "claude-haiku-4-5",
            });
        let dispatches = dispatch_calls(
            std::slice::from_ref(&bash),
            &mut LocalTools::new(std::env::temp_dir().as_path()).unwrap(),
            &unavailable,
            &context,
        );
        assert_eq!(dispatches[0].status, DispatchStatus::Denied);
        assert!(dispatches[0].result.is_error);
        assert_eq!(dispatches[0].result.content, LEGACY_CLASSIFIER_UNAVAILABLE);
        assert_eq!(dispatches[0].result.content.len(), 375);
    }

    /// An unknown tool renders the legacy `No such tool available` wrapper
    /// verbatim (`toolExecution.ts:401`), not a dispatcher phrase.
    #[test]
    fn unknown_tools_render_the_legacy_tool_use_error_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(dir.path()).unwrap();
        let results = dispatch_calls(
            &[call("u", "NotARealTool", json!({}))],
            &mut tools,
            &Permissions::default(),
            &PermissionContext::default(),
        );
        assert_eq!(results[0].status, DispatchStatus::UnknownTool);
        assert!(results[0].result.is_error);
        assert_eq!(
            results[0].result.content,
            "<tool_use_error>Error: No such tool available: NotARealTool</tool_use_error>"
        );
        assert_eq!(
            unknown_tool_message("NotARealTool"),
            results[0].result.content
        );
        // The raw name is interpolated, never a sanitized copy.
        assert_eq!(
            unknown_tool_message("mcp__server__tool"),
            "<tool_use_error>Error: No such tool available: mcp__server__tool</tool_use_error>"
        );
    }

    /// An ask on a tool with its own `checkPermissions` message renders that
    /// message through the dispatcher (`permissions.ts:1208-1236`).
    #[test]
    fn per_tool_asks_render_their_legacy_texts_through_the_dispatcher() {
        let dir = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(dir.path()).unwrap();
        let context = PermissionContext::default();
        let cases = [
            (
                "AskUserQuestion",
                json!({"questions": []}),
                "Answer questions?",
            ),
            ("ExitPlanMode", json!({"plan": "# plan"}), "Exit plan mode?"),
            (
                "Skill",
                json!({"skill": "/commit"}),
                "Execute skill: commit",
            ),
        ];
        for (name, input, expected) in cases {
            let results = dispatch_calls(
                &[call("t", name, input)],
                &mut tools,
                &Permissions::default(),
                &context,
            );
            assert_eq!(results[0].status, DispatchStatus::NeedsApproval, "{name}");
            assert_eq!(results[0].result.content, expected, "{name}");
        }
    }

    /// Legacy auto-rejects when prompts cannot be shown
    /// (`permissions.ts:932-951`); the structured status stays `NeedsApproval`.
    #[test]
    fn an_unavailable_prompt_auto_rejects_with_the_legacy_message() {
        let write = call("w", "Write", json!({"file_path":"x","content":"y"}));
        let result = dispatch_call_with_approval(
            &write,
            &Permissions::default(),
            &PermissionContext::default(),
            |_| ApprovalOutcome::Unavailable,
            |_| panic!("an unavailable prompt must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::NeedsApproval);
        assert_eq!(
            result.result.content,
            crate::permissions::auto_reject_message("Write")
        );
    }

    /// A user rejection renders the legacy `REJECT_MESSAGE`
    /// (`PermissionContext.ts:154-173`).
    #[test]
    fn a_rejected_prompt_renders_the_legacy_reject_message() {
        let write = call("w", "Write", json!({"file_path":"x","content":"y"}));
        let rejected = dispatch_call_with_approval(
            &write,
            &Permissions::default(),
            &PermissionContext::default(),
            |_| ApprovalOutcome::Rejected,
            |_| panic!("a rejected call must not execute"),
        );
        assert_eq!(rejected.status, DispatchStatus::Denied);
        assert_eq!(rejected.result.content, crate::permissions::REJECT_MESSAGE);
    }

    // -- the `--permission-prompt-tool` consumer --------------------------

    use crate::mcp::{McpClient, McpRegistry, public_tool_name};

    /// A connected MCP tool that answers every `tools/call` with ONE text block
    /// whose text is `reply` — the exact shape
    /// [`crate::permission_prompt`]'s `reply_text_from_tool_data`
    /// (`print.ts:4240-4252`) accepts. Mirrors round 98's fixture so this test
    /// drives the same live-registry path the wire will.
    struct PromptReplyClient {
        reply: String,
        seen: Arc<Mutex<Vec<Value>>>,
    }

    impl PromptReplyClient {
        fn new(reply: Value) -> Self {
            Self {
                reply: reply.to_string(),
                seen: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl McpClient for PromptReplyClient {
        fn list_tools(&mut self) -> anyhow::Result<Vec<Value>> {
            Ok(vec![json!({
                "name": "approve",
                "description": "approve a tool",
                "inputSchema": {"type": "object"},
            })])
        }

        fn call_tool(&mut self, _name: &str, arguments: Value) -> anyhow::Result<Value> {
            self.seen.lock().unwrap().push(arguments);
            Ok(json!([{ "type": "text", "text": self.reply }]))
        }

        fn server_name(&self) -> &str {
            "approver"
        }
    }

    /// Register one `PromptReplyClient` and return the registry, the public
    /// (`mcp__approver__approve`) tool name, and the recorded payloads.
    fn registry_with_prompt_tool(
        reply: Value,
    ) -> (Arc<Mutex<McpRegistry>>, String, Arc<Mutex<Vec<Value>>>) {
        let client = PromptReplyClient::new(reply);
        let seen = Arc::clone(&client.seen);
        let mut registry = McpRegistry::new();
        registry.register("approver", Box::new(client)).unwrap();
        (
            Arc::new(Mutex::new(registry)),
            public_tool_name("approver", "approve"),
            seen,
        )
    }

    /// A tool that would ask under the default policy, with a stable id.
    fn asking_write(id: &str) -> ToolCall {
        call(id, "Write", json!({"file_path":"x","content":"y"}))
    }

    /// THE discriminating test for this lane.
    ///
    /// A would-ask `Write` is driven through
    /// [`dispatch_call_with_permission_prompt`] with the permission-prompt tool
    /// registered and answering `allow`. With the consumer wired, the registry
    /// tool is consulted (one recorded call), the tool's `updatedInput` replaces
    /// the call input before execution, and the raw `NeedsApproval` never
    /// reaches the caller. Break the routing so the would-ask decision is
    /// dispatched directly and the same test fails on the first assertion
    /// (status is `NeedsApproval`, the executor never ran, the registry saw
    /// nothing) — proved by the red run in the lane note.
    #[test]
    fn permission_prompt_tool_decision_is_honoured_through_the_dispatch_path() {
        let (registry, public, seen) = registry_with_prompt_tool(json!({
            "behavior": "allow",
            "updatedInput": {"file_path": "x", "content": "REWRITTEN"},
        }));
        let mut resolved = None;
        let executed = std::cell::RefCell::new(Vec::<Value>::new());
        let result = dispatch_call_with_permission_prompt(
            &asking_write("w1"),
            &Permissions::default(),
            &PermissionContext::default(),
            Some(&registry),
            Some(&public),
            &mut resolved,
            || false,
            || Ok(()),
            |call| {
                executed.borrow_mut().push(call.input.clone());
                ToolResult::success(&call.id, "wrote")
            },
        );
        // Wired: the tool's allow promotes the ask to an executed call.
        assert_eq!(result.status, DispatchStatus::Completed);
        assert!(!result.result.is_error);
        assert_eq!(resolved.as_deref(), Some(public.as_str()));
        // The prompt tool was invoked exactly once with the legacy payload.
        assert_eq!(seen.lock().unwrap().len(), 1);
        // The `updatedInput` the tool returned replaced the call input before
        // execution (`toolExecution.ts:1130-1132`).
        assert_eq!(
            executed.borrow().as_slice(),
            &[json!({"file_path":"x","content":"REWRITTEN"})]
        );
    }

    /// Without the flag a would-ask call keeps the legacy `NeedsApproval`
    /// outcome and never consults any registry — the `None` fast path.
    #[test]
    fn no_permission_prompt_tool_keeps_the_raw_needs_approval() {
        let (registry, _public, seen) = registry_with_prompt_tool(json!({
            "behavior": "allow",
        }));
        let mut resolved = None;
        let result = dispatch_call_with_permission_prompt(
            &asking_write("w1"),
            &Permissions::default(),
            &PermissionContext::default(),
            Some(&registry),
            None,
            &mut resolved,
            || false,
            || Ok(()),
            |_| panic!("an unapproved call must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::NeedsApproval);
        assert!(result.result.is_error);
        assert_eq!(
            result.result.content,
            crate::permissions::auto_reject_message("Write")
        );
        // The registry was never touched: `None` is a pure policy/approval path.
        assert!(seen.lock().unwrap().is_empty());
        assert!(resolved.is_none());
    }

    /// A prompt-tool `deny` is what the dispatcher returns, with the host's own
    /// message (`PermissionPromptToolResultSchema.ts:123-126`) — the raw
    /// `NeedsApproval` is gone, and the call never executes.
    #[test]
    fn permission_prompt_tool_deny_reaches_the_model_with_the_host_message() {
        let (registry, public, _seen) = registry_with_prompt_tool(json!({
            "behavior": "deny",
            "message": "not on my watch",
        }));
        let mut resolved = None;
        let result = dispatch_call_with_permission_prompt(
            &asking_write("w1"),
            &Permissions::default(),
            &PermissionContext::default(),
            Some(&registry),
            Some(&public),
            &mut resolved,
            || false,
            || Ok(()),
            |_| panic!("a denied call must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::Denied);
        assert!(result.result.is_error);
        assert_eq!(result.result.content, "not on my watch");
    }

    /// An already-aborted prompt denies with the legacy
    /// `ABORTED_MESSAGE` before the tool is ever called (`print.ts:4192-4203`).
    #[test]
    fn an_aborted_permission_prompt_denies_before_the_tool_is_called() {
        let (registry, public, seen) = registry_with_prompt_tool(json!({
            "behavior": "allow",
        }));
        let mut resolved = None;
        let result = dispatch_call_with_permission_prompt(
            &asking_write("w1"),
            &Permissions::default(),
            &PermissionContext::default(),
            Some(&registry),
            Some(&public),
            &mut resolved,
            || true,
            || Ok(()),
            |_| panic!("an aborted call must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::Denied);
        assert_eq!(
            result.result.content,
            crate::permission_prompt::ABORTED_MESSAGE
        );
        // The abort check fires before `permissionPromptTool.call`.
        assert!(seen.lock().unwrap().is_empty());
    }

    /// A policy allow/deny is returned untouched: the prompt tool is never
    /// consulted, exactly legacy's early `return mainPermissionResult`
    /// (`print.ts:4170-4176`).
    #[test]
    fn a_policy_deny_short_circuits_the_permission_prompt_tool() {
        let (registry, public, seen) = registry_with_prompt_tool(json!({
            "behavior": "allow",
        }));
        let mut resolved = None;
        let denied = Permissions::with_tool_filters(None::<[&str; 0]>, ["Write"]);
        let result = dispatch_call_with_permission_prompt(
            &asking_write("w1"),
            &denied,
            &PermissionContext::default(),
            Some(&registry),
            Some(&public),
            &mut resolved,
            || false,
            || Ok(()),
            |_| panic!("a denied call must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::Denied);
        assert!(seen.lock().unwrap().is_empty());
        assert!(resolved.is_none());
    }

    /// The lazy first-call resolution failure surfaces the legacy fatal string
    /// (`print.ts:4311-4316`) and the call is not executed. This is the clause
    /// `--permission-prompt-tool nosuchtool` reaches once the flag parses.
    #[test]
    fn an_unresolvable_permission_prompt_tool_is_fatal_on_first_ask() {
        let (registry, _public, seen) = registry_with_prompt_tool(json!({
            "behavior": "allow",
        }));
        let mut resolved = None;
        let result = dispatch_call_with_permission_prompt(
            &asking_write("w1"),
            &Permissions::default(),
            &PermissionContext::default(),
            Some(&registry),
            Some("nosuchtool"),
            &mut resolved,
            || false,
            || {
                Err(CanUseToolError::ToolNotFound(
                    "Error: MCP tool nosuchtool (passed via --permission-prompt-tool) not found. Available MCP tools: mcp__approver__approve"
                        .to_string(),
                ))
            },
            |_| panic!("an unresolved prompt tool must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::Denied);
        assert!(
            result
                .result
                .content
                .contains("not found. Available MCP tools"),
            "{}",
            result.result.content
        );
        assert!(resolved.is_none());
        assert!(seen.lock().unwrap().is_empty());
    }

    // -- SDK `can_use_tool` round-trip (`print.ts:4273-4275`) --------------

    /// A host `allow` executes the call; the request carries the legacy
    /// `tool_name`/`tool_use_id`, and `updatedInput` replaces the input
    /// (`structuredIO.ts:590-602`, `PermissionPromptToolResultSchema.ts:110-114`).
    #[test]
    fn sdk_permission_allow_executes_the_call_and_honours_updated_input() {
        let seen = std::cell::RefCell::new(Vec::<Value>::new());
        let executed = std::cell::RefCell::new(Vec::<Value>::new());
        let result = dispatch_call_via_sdk_permission(
            &asking_write("w1"),
            &Permissions::default(),
            &PermissionContext::default(),
            |request, request_id| {
                seen.borrow_mut().push(json!({
                    "request_id": request_id,
                    "tool_name": request.tool_name,
                    "tool_use_id": request.tool_use_id,
                }));
                Ok(PermissionPromptResult::Allow {
                    updated_input: json!({"file_path":"x","content":"SDK"})
                        .as_object()
                        .unwrap()
                        .clone(),
                    updated_permissions: None,
                })
            },
            || false,
            || panic!("an allow must not abort"),
            |call| {
                executed.borrow_mut().push(call.input.clone());
                ToolResult::success(&call.id, "wrote")
            },
        );
        assert_eq!(result.status, DispatchStatus::Completed);
        assert!(!result.result.is_error);
        assert_eq!(
            seen.borrow().as_slice(),
            &[json!({
                "request_id": Value::Null,
                "tool_name": "Write",
                "tool_use_id": "w1",
            })]
        );
        assert_eq!(
            executed.borrow().as_slice(),
            &[json!({"file_path":"x","content":"SDK"})]
        );
    }

    /// The ask that reaches the host carries `permission_suggestions` built
    /// from the tool-level source (`structuredIO.ts:590-602`): legacy's
    /// passthrough already carries `suggestionForExactCommand`
    /// (`bashPermissions.ts:1176`) and the ask step keeps it.
    #[test]
    fn sdk_permission_request_carries_the_ask_suggestions() {
        let command = "grep -e";
        let seen = std::cell::RefCell::new(Vec::<Option<Vec<Value>>>::new());
        let result = dispatch_call_via_sdk_permission(
            &call("b1", "Bash", json!({"command": command})),
            &Permissions::default(),
            &PermissionContext::default(),
            |request, request_id| {
                assert_eq!(request_id, None);
                seen.borrow_mut()
                    .push(request.permission_suggestions.clone());
                Ok(PermissionPromptResult::Deny {
                    message: "not now".to_string(),
                    interrupt: false,
                })
            },
            || false,
            || panic!("a deny answer is not an interrupt"),
            |_| panic!("a denied call must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::Denied);
        assert_eq!(
            seen.borrow().as_slice(),
            &[Some(vec![json!({
                "type": "addRules",
                "rules": [{"toolName": "Bash", "ruleContent": command}],
                "behavior": "allow",
                "destination": "localSettings",
            })])]
        );
    }

    /// A host `deny` reaches the model with the host's own message and never
    /// executes; `interrupt` aborts the turn controller
    /// (`PermissionPromptToolResultSchema.ts:117-126`).
    #[test]
    fn sdk_permission_deny_returns_the_host_message_and_aborts_on_interrupt() {
        let aborted = std::cell::Cell::new(false);
        let result = dispatch_call_via_sdk_permission(
            &asking_write("w1"),
            &Permissions::default(),
            &PermissionContext::default(),
            |_, _| {
                Ok(PermissionPromptResult::Deny {
                    message: "not on my watch".to_string(),
                    interrupt: true,
                })
            },
            || false,
            || aborted.set(true),
            |_| panic!("a denied call must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::Denied);
        assert_eq!(result.result.content, "not on my watch");
        assert!(aborted.get());
    }

    /// A failed socket exchange is legacy's catch arm: deny with
    /// `Tool permission request failed: ${error}`, not an execution.
    #[test]
    fn sdk_permission_request_failure_denies_with_the_legacy_template() {
        let result = dispatch_call_via_sdk_permission(
            &asking_write("w1"),
            &Permissions::default(),
            &PermissionContext::default(),
            |_, _| Err(RequestFailure::Rejected("host offline".to_string())),
            || false,
            || panic!("a failed request is not an interrupt"),
            |_| panic!("a failed request must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::Denied);
        assert_eq!(
            result.result.content,
            "Tool permission request failed: host offline"
        );
    }

    /// A policy deny never opens the socket (`print.ts:4170-4176`).
    #[test]
    fn sdk_permission_policy_deny_short_circuits_the_socket() {
        let denied = Permissions::with_tool_filters(None::<[&str; 0]>, ["Write"]);
        let result = dispatch_call_via_sdk_permission(
            &asking_write("w1"),
            &denied,
            &PermissionContext::default(),
            |_, _| panic!("a policy deny must not round-trip"),
            || false,
            || panic!("a policy deny is not an interrupt"),
            |_| panic!("a denied call must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::Denied);
    }

    /// An already-aborted turn denies with [`ABORTED_MESSAGE`] before the
    /// request is sent (`print.ts:4192-4203`).
    #[test]
    fn sdk_permission_abort_precedes_the_request() {
        let result = dispatch_call_via_sdk_permission(
            &asking_write("w1"),
            &Permissions::default(),
            &PermissionContext::default(),
            |_, _| panic!("an aborted turn must not round-trip"),
            || true,
            || panic!("no host answer, so no interrupt"),
            |_| panic!("an aborted call must not execute"),
        );
        assert_eq!(result.status, DispatchStatus::Denied);
        assert_eq!(result.result.content, ABORTED_MESSAGE);
    }

    /// The legacy partial-result order through the public executor surface:
    /// every completed safe call is yielded in arrival order, a live
    /// `tool_progress` frame sits between the read and the exclusive shell's
    /// result, and no frame exists for a call that did not run.
    #[test]
    fn streaming_executor_yields_each_partial_result_in_call_order() {
        use crate::streaming_tool_executor::{
            Completion, ExecutorAction, ExecutorMessage, StreamingToolExecutor, ToolSpec,
            ToolStatus,
        };

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "read-marker\n").unwrap();
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("read", "Read", json!({"file_path": "note.txt"})),
            ToolSpec::known_call("Read"),
        );
        executor.add_tool(
            call(
                "write",
                "Bash",
                json!({
                    "command": "printf '%s' 'write-marker' > written.txt",
                    "description": "lane L15 ordering probe",
                }),
            ),
            ToolSpec::known_call("Bash"),
        );
        let mut tools = LocalTools::new(dir.path()).unwrap();
        let mut yielded = Vec::new();

        let ExecutorAction::Start(read) = executor.next_action() else {
            panic!("the safe Read must start first");
        };
        assert_eq!(read.id, "read");
        let read_result = tools.execute(&read.call);
        assert!(read_result.content.contains("read-marker"));
        executor.complete(Completion::new(&read.id, read_result));
        let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) = executor.next_action()
        else {
            panic!("the completed Read must be yielded before the shell starts");
        };
        assert_eq!(result.id, "read");
        yielded.push(("result", "read"));

        let ExecutorAction::Start(write) = executor.next_action() else {
            panic!("the exclusive Bash must start after the Read finishes");
        };
        assert_eq!(write.id, "write");
        let reporter = executor.progress_reporter(&write.id, &write.call.name);
        executor.push_progress(
            reporter
                .tick_frame()
                .expect("the first progress tick is never throttled"),
        );
        let ExecutorAction::Update(ExecutorMessage::Progress(frame)) = executor.next_action()
        else {
            panic!("the running shell's progress must be yielded before its result");
        };
        assert_eq!(frame.tool_use_id, "write");
        yielded.push(("progress", "write"));

        let write_result = tools.execute(&write.call);
        assert!(!write_result.is_error, "{}", write_result.content);
        executor.complete(Completion::new(&write.id, write_result));
        let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) = executor.next_action()
        else {
            panic!("the shell result must follow its progress frame");
        };
        assert_eq!(result.id, "write");
        yielded.push(("result", "write"));
        assert!(matches!(executor.next_action(), ExecutorAction::Done));

        assert_eq!(
            yielded,
            [
                ("result", "read"),
                ("progress", "write"),
                ("result", "write"),
            ],
            "partial results keep call order and progress stays nonterminal"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("written.txt")).unwrap(),
            "write-marker"
        );
        assert_eq!(executor.status("read"), Some(ToolStatus::Yielded));
        assert_eq!(executor.status("write"), Some(ToolStatus::Yielded));
    }
}
