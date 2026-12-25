//! Hook configuration, matching, and execution.
//!
//! This module owns the whole hook pipeline that the legacy TypeScript
//! implementation spreads across `src/utils/hooks.ts`, `src/schemas/hooks.ts`
//! and `src/entrypoints/sdk/coreSchemas.ts`:
//!
//! * every legacy hook event name (`HOOK_EVENTS`) is represented,
//! * settings/plugin hook configuration is parsed from the legacy shape
//!   (`{ "<Event>": [ { matcher, hooks: [ ... ] } ] }`),
//! * matchers use the legacy semantics (exact, pipe-separated, or regex),
//! * `if` conditions use permission-rule syntax against tool input,
//! * command and HTTP hooks are executed for real, with the legacy timeout and
//!   exit-code contract (exit 2 blocks, any other non-zero is a non-blocking
//!   error, exit 0 parses the JSON decision document),
//! * `once` hooks fire a single time, and `async` / `asyncRewake` hooks run
//!   detached with blocking output delivered to a drainable notification queue.
//!
//! Hook types that need a language-model runner (`prompt`, `agent`) execute
//! through a runner installed on [`ProcessHooks`]; a configuration that names
//! one without a runner is an explicit non-blocking error instead of a silent
//! no-op. The prompt-hook contract — `$ARGUMENTS` substitution, the
//! `{ ok, reason? }` schema, and the legacy outcome mapping — lives in
//! [`execute_prompt_hook`] behind the [`PromptHookModelRunner`] transport seam;
//! [`execute_agent_hook`] owns the multi-turn agent loop behind
//! [`AgentHookModelRunner`]. Production runners are installed by `main.rs`.
//!
//! The two worktree events have a fourth source legacy carries: the SDK's
//! registered callbacks (`registerHookCallbacks`, `src/bootstrap/state.ts:1419-1434`),
//! which `hasWorktreeCreateHook()` and `executeWorktreeRemoveHook` count as
//! configured hooks (`src/utils/hooks.ts:4913-4919`, `:4971-4974`) and
//! `executeHooksOutsideREPL` runs for `hook.type === 'callback'`
//! (`:3086-3150`). A host installs them as
//! [`WorktreeCreateHookCallback`] / [`WorktreeRemoveHookCallback`]. Session-store
//! [`SessionHook::Function`] entries are not a substitute: legacy's
//! `executeHooksOutsideREPL` rejects `type: 'function'` outright
//! (`:3172-3186`), and `hasWorktreeCreateHook()` never reads that store.
//!
//! Legacy's tier order is snapshot, then registered callbacks, then the
//! per-session store (`src/utils/hooks.ts:1509-1545`). [`SessionHooks::apply_to`]
//! appends that last tier into the same per-event list this module holds, so
//! [`ProcessHooks::commands_before_registered`] records where the append began;
//! a caller that must interleave the callback (the worktree arms) splits on it.
use crate::tools::ToolCall;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Maximum bytes retained from either hook output stream (stdout or stderr).
/// A hook that writes more than this is terminated instead of allowing the
/// capture buffers to grow without bound.
pub const MAX_HOOK_STREAM_OUTPUT_BYTES: usize = 1024 * 1024;

const HOOK_OUTPUT_READ_CHUNK_BYTES: usize = 8192;
const MAX_HOOK_RAW_OUTPUT_BYTES: usize = MAX_HOOK_STREAM_OUTPUT_BYTES * 2;
/// Hook environment scripts are sourced into the next shell command. A 1 MiB
/// cap matches the bounded hook-output budget and keeps this persisted input
/// from turning session startup into an unbounded allocation.
const MAX_HOOK_ENV_SCRIPT_BYTES: u64 = 1024 * 1024;
/// Maximum bytes retained from an explicitly selected process-hook config.
/// Read the opened handle with cap+1 so growth after metadata inspection is
/// rejected before an unbounded allocation can occur.
const MAX_HOOK_CONFIG_BYTES: u64 = 1024 * 1024;

/// The stream that crossed its capture limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HookOutputStream {
    Stdout,
    Stderr,
}

impl HookOutputStream {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HookOutputOverflow {
    stream: HookOutputStream,
}

/// Every hook event the legacy CLI accepts, in `HOOK_EVENTS` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HookEvent {
    PreToolUse,
    PostToolUse,
    PostToolUseFailure,
    Notification,
    UserPromptSubmit,
    SessionStart,
    SessionEnd,
    Stop,
    StopFailure,
    SubagentStart,
    SubagentStop,
    PreCompact,
    PostCompact,
    PermissionRequest,
    PermissionDenied,
    Setup,
    TeammateIdle,
    TaskCreated,
    TaskCompleted,
    Elicitation,
    ElicitationResult,
    ConfigChange,
    WorktreeCreate,
    WorktreeRemove,
    InstructionsLoaded,
    CwdChanged,
    FileChanged,
}

impl HookEvent {
    /// All events, in the legacy `HOOK_EVENTS` order.
    pub const ALL: [HookEvent; 27] = [
        HookEvent::PreToolUse,
        HookEvent::PostToolUse,
        HookEvent::PostToolUseFailure,
        HookEvent::Notification,
        HookEvent::UserPromptSubmit,
        HookEvent::SessionStart,
        HookEvent::SessionEnd,
        HookEvent::Stop,
        HookEvent::StopFailure,
        HookEvent::SubagentStart,
        HookEvent::SubagentStop,
        HookEvent::PreCompact,
        HookEvent::PostCompact,
        HookEvent::PermissionRequest,
        HookEvent::PermissionDenied,
        HookEvent::Setup,
        HookEvent::TeammateIdle,
        HookEvent::TaskCreated,
        HookEvent::TaskCompleted,
        HookEvent::Elicitation,
        HookEvent::ElicitationResult,
        HookEvent::ConfigChange,
        HookEvent::WorktreeCreate,
        HookEvent::WorktreeRemove,
        HookEvent::InstructionsLoaded,
        HookEvent::CwdChanged,
        HookEvent::FileChanged,
    ];

    /// Legacy event name, as it appears in `settings.json` and hook input JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::PostToolUseFailure => "PostToolUseFailure",
            Self::Notification => "Notification",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::SessionStart => "SessionStart",
            Self::SessionEnd => "SessionEnd",
            Self::Stop => "Stop",
            Self::StopFailure => "StopFailure",
            Self::SubagentStart => "SubagentStart",
            Self::SubagentStop => "SubagentStop",
            Self::PreCompact => "PreCompact",
            Self::PostCompact => "PostCompact",
            Self::PermissionRequest => "PermissionRequest",
            Self::PermissionDenied => "PermissionDenied",
            Self::Setup => "Setup",
            Self::TeammateIdle => "TeammateIdle",
            Self::TaskCreated => "TaskCreated",
            Self::TaskCompleted => "TaskCompleted",
            Self::Elicitation => "Elicitation",
            Self::ElicitationResult => "ElicitationResult",
            Self::ConfigChange => "ConfigChange",
            Self::WorktreeCreate => "WorktreeCreate",
            Self::WorktreeRemove => "WorktreeRemove",
            Self::InstructionsLoaded => "InstructionsLoaded",
            Self::CwdChanged => "CwdChanged",
            Self::FileChanged => "FileChanged",
        }
    }

    /// Parse a legacy event name. Unknown names are `None` so callers can
    /// decide between rejecting the configuration and ignoring the key.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|event| event.as_str() == name)
    }

    /// Whether a hook `if` condition may be evaluated for this event. Mirrors
    /// `prepareIfConditionMatcher`, which only builds a matcher for tool events.
    pub const fn is_tool_event(self) -> bool {
        matches!(
            self,
            Self::PreToolUse
                | Self::PostToolUse
                | Self::PostToolUseFailure
                | Self::PermissionRequest
        )
    }

    /// Payload field the matcher is evaluated against, matching the
    /// `getMatchingHooks` switch. `None` means the event carries no match query
    /// and every matcher-less hook applies.
    pub const fn match_field(self) -> Option<&'static str> {
        match self {
            Self::PreToolUse
            | Self::PostToolUse
            | Self::PostToolUseFailure
            | Self::PermissionRequest
            | Self::PermissionDenied => Some("tool_name"),
            Self::SessionStart | Self::ConfigChange => Some("source"),
            Self::Setup | Self::PreCompact | Self::PostCompact => Some("trigger"),
            Self::Notification => Some("notification_type"),
            Self::SessionEnd => Some("reason"),
            Self::StopFailure => Some("error"),
            Self::SubagentStart | Self::SubagentStop => Some("agent_type"),
            Self::Elicitation | Self::ElicitationResult => Some("mcp_server_name"),
            Self::InstructionsLoaded => Some("load_reason"),
            // `FileChanged` matches the file's basename, not its path.
            Self::FileChanged => Some("file_path"),
            // These events carry no match query at all: legacy's
            // `getMatchingHooks` switch hits `default: break` for them.
            Self::UserPromptSubmit
            | Self::Stop
            | Self::TeammateIdle
            | Self::TaskCreated
            | Self::TaskCompleted
            | Self::WorktreeCreate
            | Self::WorktreeRemove
            | Self::CwdChanged => None,
        }
    }

    /// The value a matcher is compared against for this event payload, mirroring
    /// the `getMatchingHooks` switch.
    pub fn match_query(self, payload: &Value) -> String {
        let Some(field) = self.match_field() else {
            return String::new();
        };
        let raw = payload
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default();
        if self == Self::FileChanged {
            // Matchers name the file, not the directory: `.envrc` must match
            // `/home/x/project/.envrc`.
            return Path::new(raw)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(raw)
                .to_owned();
        }
        raw.to_owned()
    }

    /// Events that receive `CLAUDE_ENV_FILE`, matching `execCommandHook`.
    pub const fn uses_env_file(self) -> bool {
        matches!(
            self,
            Self::SessionStart | Self::Setup | Self::CwdChanged | Self::FileChanged
        )
    }
}

impl std::fmt::Display for HookEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Legacy `HOOK_EVENTS` order and names, for integrations that iterate them.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn hook_event_names() -> Vec<&'static str> {
    HookEvent::ALL.iter().map(|event| event.as_str()).collect()
}

/// The shell a command hook runs under (`hook.shell` in settings).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookShell {
    Bash,
    PowerShell,
}

impl HookShell {
    /// Legacy default: PowerShell on Windows, bash elsewhere.
    pub const fn default_for_platform() -> Self {
        if cfg!(windows) {
            Self::PowerShell
        } else {
            Self::Bash
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::PowerShell => "powershell",
        }
    }

    /// Program plus leading arguments that run one shell command line.
    pub fn wrap(self, command: &str) -> (String, Vec<String>) {
        match self {
            Self::Bash => ("sh".to_owned(), vec!["-c".to_owned(), command.to_owned()]),
            Self::PowerShell => {
                // An explicit cmd.exe invocation needs no second shell. Keeping it
                // direct also avoids losing batch side effects under concurrent startup.
                if let Some(script) = command.strip_prefix("cmd.exe /C ") {
                    (
                        "cmd.exe".to_owned(),
                        vec!["/C".to_owned(), script.to_owned()],
                    )
                } else {
                    (
                        "powershell".to_owned(),
                        vec![
                            "-NoLogo".to_owned(),
                            "-NoProfile".to_owned(),
                            "-NonInteractive".to_owned(),
                            "-Command".to_owned(),
                            command.to_owned(),
                        ],
                    )
                }
            }
        }
    }
}

/// Permission decision reported by a hook, with legacy precedence
/// `deny > ask > allow`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionBehavior {
    Allow,
    Deny,
    Ask,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Passthrough,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookBlockingError {
    pub blocking_error: String,
    pub command: String,
}

/// Aggregate outcome of running every matching hook for one event, mirroring
/// `AggregatedHookResult` in `src/types/hooks.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookRunOutcome {
    Success,
    Blocking,
    NonBlockingError,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HookRunResult {
    pub outcome: HookRunOutcome,
    pub prevent_continuation: bool,
    pub stop_reason: Option<String>,
    pub permission_behavior: Option<PermissionBehavior>,
    pub permission_decision_reason: Option<String>,
    pub additional_contexts: Vec<String>,
    pub initial_user_message: Option<String>,
    pub updated_input: Option<Value>,
    pub updated_mcp_tool_output: Option<Value>,
    pub watch_paths: Vec<String>,
    pub blocking_error: Option<HookBlockingError>,
    pub system_messages: Vec<String>,
    /// Plain-text stdout of a successful (exit 0) hook, matching the legacy
    /// `output` field.
    pub output: Option<String>,
    /// The hook's stdout verbatim. Legacy's streamed `hook_response` frame
    /// carries `stdout` separately from the parsed `output`
    /// (`src/cli/print.ts:657-660`).
    pub stdout: Option<String>,
    /// Stdout and stderr in arrival order: legacy's `output` variable appends
    /// chunks from both handlers (`src/utils/hooks.ts:1068-1070`,
    /// `:1167-1170`), and the frame's `output` field is that interleaving, not
    /// [`Self::output`]'s parsed text.
    pub raw_output: Option<String>,
    /// Captured stderr, when the hook wrote any. Legacy's `hook_response`
    /// frame carries `stderr` verbatim (`src/cli/print.ts:660`).
    pub stderr: Option<String>,
    pub retry: bool,
    /// `Elicitation` / `ElicitationResult` response action, matching
    /// `parseElicitationHookOutput`. `None` means the hook did not answer, so
    /// the interactive layer owns the decision.
    pub elicitation_response: Option<String>,
    /// The `content` field of an `Elicitation`/`ElicitationResult` hook answer,
    /// matching `ElicitationResponse.content` (`src/utils/hooks.ts:676-682`,
    /// `:4478-4483`). The action and its content travel together: legacy
    /// replaces the whole response when a later hook answers.
    pub elicitation_content: Option<Value>,
    /// The child's exit code for a command hook, when it exited.
    ///
    /// Legacy labels the streamed `hook_response` frame from the EXIT CODE, not
    /// from the decision: `outcome: result.status === 0 ? 'success' : 'error'`
    /// (`src/utils/hooks.ts:2606`, `:2657`, `:2680`), and `emitHookResponse`
    /// carries `exitCode` in the frame (`src/cli/print.ts:664-665`). A hook that
    /// exits 2 blocks, but its frame says `error` — the port reported `success`
    /// because it labelled the frame from `Result::is_ok` (`rust/main.rs:6898`),
    /// and a blocking hook is `Ok(Blocking)`. Carrying the code here lets the
    /// emitter use legacy's rule.
    pub exit_code: Option<i32>,
    /// Count of hooks that ran, for diagnostics.
    pub executed: usize,
    /// Count of matching hooks accepted for detached execution. A planned
    /// asynchronous PostToolUse hook can still mutate the workspace after the
    /// caller returns, so callers that track file verification should treat a
    /// nonzero value as a possible mutation.
    pub scheduled: usize,
}

impl Default for HookRunResult {
    fn default() -> Self {
        Self {
            outcome: HookRunOutcome::Success,
            prevent_continuation: false,
            stop_reason: None,
            permission_behavior: None,
            permission_decision_reason: None,
            additional_contexts: Vec::new(),
            initial_user_message: None,
            updated_input: None,
            updated_mcp_tool_output: None,
            watch_paths: Vec::new(),
            blocking_error: None,
            system_messages: Vec::new(),
            output: None,
            stdout: None,
            raw_output: None,
            stderr: None,
            retry: false,
            elicitation_response: None,
            elicitation_content: None,
            exit_code: None,
            executed: 0,
            scheduled: 0,
        }
    }
}

impl HookRunResult {
    /// The `PreToolUse` `PermissionResult` this aggregate reports
    /// (`src/types/hooks.ts` `hookPermissionResult`), or `None` when the hooks
    /// expressed no permission decision.
    ///
    /// Legacy hands this straight to `resolveHookPermissionDecision`
    /// (`src/services/tools/toolExecution.ts:921-929`). `Passthrough` is the
    /// absence of a decision, and the message is the hook's
    /// `permissionDecisionReason` — the text a hook `deny` renders to the model
    /// (`toolHooks.ts:408-411`).
    /// Wired: `main.rs`'s `run_tool_hook` stores it as the tool hook run's
    /// `permission`, which
    /// [`crate::permissions::resolve_hook_permission_for_call`] composes with the
    /// settings rules in the tool executor.
    pub fn permission_result(&self) -> Option<HookPermissionResult> {
        match self.permission_behavior? {
            PermissionBehavior::Passthrough => None,
            behavior => Some(HookPermissionResult {
                behavior,
                updated_input: self.updated_input.clone(),
                message: self.permission_decision_reason.clone(),
            }),
        }
    }
}

/// Format a `PreToolUse` hook's blocking error, matching
/// `getPreToolHookBlockingMessage` (`src/utils/hooks.ts:1882-1887`):
/// `"${hookName} hook error: ${blockingError.blockingError}"`. `hookName` is
/// `PreToolUse:${tool.name}` at the legacy call site
/// (`src/services/tools/toolHooks.ts:482`).
pub fn pre_tool_hook_blocking_message(hook_name: &str, error: &HookBlockingError) -> String {
    format!("{hook_name} hook error: {}", error.blocking_error)
}

/// Legacy `PermissionResult` (`src/types/permissions.ts`) as returned by a
/// `PreToolUse` hook: `{ behavior, updatedInput?, message? }`.
#[derive(Clone, Debug, PartialEq)]
pub struct HookPermissionResult {
    pub behavior: PermissionBehavior,
    pub updated_input: Option<Value>,
    pub message: Option<String>,
}

/// The deny/ask half of `checkRuleBasedPermissions`
/// (`src/utils/permissions/permissions.ts:1071-1145`). That function returns
/// `null` when no rule objects, so `None` here is its allow-to-the-hook path.
#[derive(Clone, Debug, PartialEq)]
pub enum HookRuleVerdict {
    Deny { message: String },
    Ask { message: String },
}

/// Legacy's `{ decision, input }` with the awaited `canUseTool` call kept as a
/// variant: `CanUseTool(force)` is the request to run it, carrying the
/// `forceDecision` the ask arm passes (`src/services/tools/toolHooks.ts:415-430`).
#[derive(Clone, Debug, PartialEq)]
pub enum HookPermissionDecision {
    Decided(HookPermissionResult),
    CanUseTool(Option<HookPermissionResult>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct HookPermissionPlan {
    pub decision: HookPermissionDecision,
    pub input: Value,
}

/// Legacy `resolveHookPermissionDecision`
/// (`src/services/tools/toolHooks.ts:332-433`), the PreToolUse permission
/// contract.
///
/// The invariant the legacy docstring names: a hook `allow` does NOT bypass
/// settings deny/ask rules. The arms, in source order:
///
/// 1. hook `allow`: an interactive tool counts as satisfied only when the hook
///    supplied `updatedInput`; an unsatisfied interaction or
///    `requireCanUseTool` defers to `canUseTool`. Otherwise `rule_check` runs:
///    `None` returns the hook allow, a deny becomes the decision, and an ask
///    defers to `canUseTool`. `updatedInput` is the input every arm uses.
/// 2. hook `deny`: the hook decision wins and the ORIGINAL input is returned —
///    legacy ignores `updatedInput` on deny.
/// 3. hook `ask`: `updatedInput` (when present) becomes the input and the hook
///    result is the `forceDecision` handed to `canUseTool`.
/// 4. no hook / passthrough: the original input goes to `canUseTool` with no
///    force.
///
/// `rule_check` is a closure because legacy calls it only after the guards
/// above, and it can run `tool.checkPermissions`; evaluating it eagerly would
/// change that contract.
/// Called by [`crate::permissions::resolve_hook_permission`], the composition
/// with the settings deny/ask rules that legacy performs at
/// `src/services/tools/toolExecution.ts:921`.
pub fn resolve_hook_permission_decision(
    hook_permission_result: Option<&HookPermissionResult>,
    input: &Value,
    requires_interaction: bool,
    require_can_use_tool: bool,
    rule_check: impl FnOnce() -> Option<HookRuleVerdict>,
) -> HookPermissionPlan {
    let Some(hook) = hook_permission_result else {
        return HookPermissionPlan {
            decision: HookPermissionDecision::CanUseTool(None),
            input: input.clone(),
        };
    };
    match hook.behavior {
        PermissionBehavior::Allow => {
            let hook_input = hook.updated_input.as_ref().unwrap_or(input).clone();
            let interaction_satisfied = requires_interaction && hook.updated_input.is_some();
            if (requires_interaction && !interaction_satisfied) || require_can_use_tool {
                return HookPermissionPlan {
                    decision: HookPermissionDecision::CanUseTool(None),
                    input: hook_input,
                };
            }
            match rule_check() {
                None => HookPermissionPlan {
                    decision: HookPermissionDecision::Decided(hook.clone()),
                    input: hook_input,
                },
                Some(HookRuleVerdict::Deny { message }) => HookPermissionPlan {
                    decision: HookPermissionDecision::Decided(HookPermissionResult {
                        behavior: PermissionBehavior::Deny,
                        updated_input: None,
                        message: Some(message),
                    }),
                    input: hook_input,
                },
                Some(HookRuleVerdict::Ask { .. }) => HookPermissionPlan {
                    decision: HookPermissionDecision::CanUseTool(None),
                    input: hook_input,
                },
            }
        }
        PermissionBehavior::Deny => HookPermissionPlan {
            decision: HookPermissionDecision::Decided(hook.clone()),
            input: input.clone(),
        },
        PermissionBehavior::Ask => HookPermissionPlan {
            decision: HookPermissionDecision::CanUseTool(Some(hook.clone())),
            input: hook.updated_input.as_ref().unwrap_or(input).clone(),
        },
        PermissionBehavior::Passthrough => HookPermissionPlan {
            decision: HookPermissionDecision::CanUseTool(None),
            input: input.clone(),
        },
    }
}

/// Format a Stop hook's blocking error, matching `getStopHookMessage`
/// (`src/utils/hooks.ts:1894-1896`).
pub fn stop_hook_message(error: &HookBlockingError) -> String {
    format!("Stop hook feedback:\n{}", error.blocking_error)
}

/// Format a TeammateIdle hook's blocking error, matching
/// `getTeammateIdleHookMessage` (`src/utils/hooks.ts:1903-1907`).
pub fn teammate_idle_hook_message(error: &HookBlockingError) -> String {
    format!("TeammateIdle hook feedback:\n{}", error.blocking_error)
}

/// Format a TaskCreated hook's blocking error, matching
/// `getTaskCreatedHookMessage` (`src/utils/hooks.ts:1914-1918`).
pub fn task_created_hook_message(error: &HookBlockingError) -> String {
    format!("TaskCreated hook feedback:\n{}", error.blocking_error)
}

/// Format a TaskCompleted hook's blocking error, matching
/// `getTaskCompletedHookMessage` (`src/utils/hooks.ts:1925-1929`).
pub fn task_completed_hook_message(error: &HookBlockingError) -> String {
    format!("TaskCompleted hook feedback:\n{}", error.blocking_error)
}

/// Format a UserPromptSubmit hook's blocking error, matching
/// `getUserPromptSubmitHookBlockingMessage`
/// (`src/utils/hooks.ts:1936-1940`).
pub fn user_prompt_submit_hook_blocking_message(error: &HookBlockingError) -> String {
    format!(
        "UserPromptSubmit operation blocked by hook:\n{}",
        error.blocking_error
    )
}

impl HookRunResult {
    /// Collapse the aggregate result into the compatibility outcome the tool
    /// loop already consumes.
    pub fn to_outcome(&self, event: HookEvent, payload: &Value) -> HookOutcome {
        match self.outcome {
            HookRunOutcome::Blocking => HookOutcome::Block {
                reason: self
                    .blocking_error
                    .as_ref()
                    .map(|error| match event {
                        HookEvent::PreToolUse => {
                            let tool_name = payload
                                .get("tool_name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            pre_tool_hook_blocking_message(
                                &format!("PreToolUse:{tool_name}"),
                                error,
                            )
                        }
                        HookEvent::Stop => stop_hook_message(error),
                        HookEvent::TeammateIdle => teammate_idle_hook_message(error),
                        HookEvent::TaskCreated => task_created_hook_message(error),
                        HookEvent::TaskCompleted => task_completed_hook_message(error),
                        HookEvent::UserPromptSubmit => {
                            user_prompt_submit_hook_blocking_message(error)
                        }
                        _ => error.blocking_error.clone(),
                    })
                    .or_else(|| self.stop_reason.clone())
                    .unwrap_or_else(|| "blocked by hook".to_owned()),
            },
            HookRunOutcome::Cancelled => HookOutcome::Allow,
            HookRunOutcome::NonBlockingError => {
                HookOutcome::Diagnostic {
                    message: self.system_messages.first().cloned().unwrap_or_else(|| {
                        "hook failed with a non-blocking status code".to_owned()
                    }),
                }
            }
            HookRunOutcome::Success => {
                if let Some(input) = &self.updated_input {
                    HookOutcome::Modified {
                        payload: input.clone(),
                    }
                } else if self.permission_behavior == Some(PermissionBehavior::Deny) {
                    HookOutcome::Block {
                        reason: self
                            .permission_decision_reason
                            .clone()
                            .unwrap_or_else(|| "blocked by hook".to_owned()),
                    }
                } else if let Some(context) = self.additional_contexts.first() {
                    HookOutcome::Diagnostic {
                        message: context.clone(),
                    }
                } else {
                    HookOutcome::Allow
                }
            }
        }
    }
}

/// Compatibility outcome retained for the existing tool-loop integration.
#[derive(Clone, Debug, PartialEq)]
pub enum HookOutcome {
    Allow,
    Block { reason: String },
    Modified { payload: Value },
    Diagnostic { message: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookErrorKind {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Unavailable,
    Cancelled,
    Timeout,
    Failed,
}

#[derive(Debug)]
pub struct HookError {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub kind: HookErrorKind,
    pub message: String,
}
impl std::fmt::Display for HookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for HookError {}

fn hook_error(kind: HookErrorKind, message: impl Into<String>) -> anyhow::Error {
    HookError {
        kind,
        message: message.into(),
    }
    .into()
}

pub struct HookContext<'a> {
    pub cancelled: &'a AtomicBool,
    pub timeout: Duration,
}

/// Default deadline for one hook execution, matching the legacy
/// `TOOL_HOOK_EXECUTION_TIMEOUT_MS` (10 minutes) used when a hook declares no
/// `timeout`.
pub const TOOL_HOOK_EXECUTION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// What legacy caps a `SessionEnd` hook batch at: `SESSION_END_HOOK_TIMEOUT_MS_DEFAULT`
/// (`src/utils/hooks.ts:175`).
///
/// Named `_LEGACY_` on purpose — it is NOT this CLI's default, and until wave 60
/// it was not in use at all. The constant used to be called
/// `SESSION_END_HOOK_TIMEOUT` with a doc claiming it matched legacy, while every
/// session-end hook actually ran under a different budget: a dead name that
/// asserted parity is worse than no name, because it makes the next reader stop
/// looking. The live value is `session_end_hook_timeout()`; the divergence and
/// the measurement behind it are in that function's doc.
///
/// Two things about legacy's scope ARE ported regardless of the number: the cap
/// applies to `SessionEnd` ONLY (legacy passes it as the per-event `timeoutMs` of
/// `executeSessionEndHooks`, `src/utils/gracefulShutdown.ts:473-477` and
/// `src/commands/clear/conversation.ts:68-73`; every other event keeps
/// `TOOL_HOOK_EXECUTION_TIMEOUT_MS`), and it is a cap, not a floor — a hook that
/// declares `timeout: 30` still dies at the batch budget
/// (`src/utils/hooks.ts:3280` resolves `hook.timeout*1000`, and the batch
/// `AbortSignal.timeout` wins over it).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SESSION_END_HOOK_TIMEOUT_LEGACY_DEFAULT: Duration = Duration::from_millis(1500);

/// This CLI's default `SessionEnd` hook budget: 10 s.
///
/// DIVERGENCE FROM LEGACY, deliberate and measured. Legacy's 1.5 s assumes a
/// teardown hook can start in well under a second, which is true of `sh -c` on
/// macOS/Linux and false of every PowerShell hook on Windows. Measured on this
/// box on 2026-10-26, three consecutive cold invocations of exactly the shape the
/// session-end fixture uses (`powershell -NoProfile -File script.ps1`):
///
/// ```text
/// run 1: 6829 ms   run 2: 4489 ms   run 3: 4325 ms
/// ```
///
/// so a 1.5 s default would kill a *healthy* PowerShell session-end hook before
/// it wrote anything, on the platform this CLI ships for — turning parity with a
/// number into a guaranteed failure of the feature. The precedent is
/// `tools::powershell_ast`'s `DEFAULT_PARSE_TIMEOUT_MS`, which was recalibrated
/// for the same reason (a value calibrated on a warm host made cold parses a
/// coin toss) and is pinned against its own measurement the same way
/// `SESSION_END_HOOK_TIMEOUT_FLOOR_TEST` below pins this one.
///
/// The legacy number stays reachable: `SESSION_END_HOOK_TIMEOUT_MS_ENV` accepts
/// `1500` and reproduces strict legacy behavior on a host fast enough for it.
pub const SESSION_END_HOOK_TIMEOUT_DEFAULT: Duration = Duration::from_secs(10);

/// Worst measured PowerShell hook start on this box, from the three runs above.
/// A test (`session_end_default_clears_the_measured_process_start_floor`) fails
/// if the shipped default ever drops below it, so this number cannot rot into a
/// lie the way the old doc comment did.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MEASURED_POWERSHELL_HOOK_START_P_MAX_MS: u64 = 6_829;

/// The env var legacy's `getSessionEndHookTimeoutMs` reads
/// (`src/utils/hooks.ts:176-182`). Same name, same semantics: the port is the
/// Rust CLI, but this knob is a runtime escape hatch for slow teardown hosts, so
/// inventing a `CODENESS_` alias would strand users who follow the documented
/// name.
pub const SESSION_END_HOOK_TIMEOUT_MS_ENV: &str = "CLAUDE_CODE_SESSIONEND_HOOKS_TIMEOUT_MS";

/// The live `SessionEnd` hook budget: `SESSION_END_HOOK_TIMEOUT_DEFAULT` unless
/// `SESSION_END_HOOK_TIMEOUT_MS_ENV` supplies a positive number of milliseconds.
///
/// The *mechanism* is ported from legacy's `getSessionEndHookTimeoutMs`
/// (`src/utils/hooks.ts:176-182`) including its `parseInt(raw, 10)` tolerance,
/// which decides the outcome for real inputs: a leading-integer read, so
/// `"1500abc"` is 1500 and `"1e3"` is 1, while `""`, `"abc"`, `"0"` and `"-5"`
/// are rejected and fall back to the default. A typo'd override must not
/// silently become "no timeout". Only the fallback number differs from legacy —
/// see `SESSION_END_HOOK_TIMEOUT_DEFAULT`.
pub fn session_end_hook_timeout() -> Duration {
    parse_session_end_timeout_ms(std::env::var_os(SESSION_END_HOOK_TIMEOUT_MS_ENV).as_deref())
}

/// The pure half of `session_end_hook_timeout`, split out so the parse
/// semantics — the part where a port silently diverges — can be tested across
/// every input shape without mutating a process-global that other tests in this
/// binary read.
fn parse_session_end_timeout_ms(raw: Option<&std::ffi::OsStr>) -> Duration {
    let raw = raw
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    // `parseInt` skips leading whitespace and an optional sign, then consumes
    // as many digits as it can; the sign case that survives the `> 0` check is
    // `+N`, so a '-' never needs to reach the digit scan to be rejected.
    let trimmed = raw.trim_start();
    let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
    let count = digits.bytes().take_while(u8::is_ascii_digit).count();
    // u128 then a clamp: a 30-digit override is a finite number of milliseconds
    // for `parseInt`, and legacy keeps it, so rejecting the overflow (a u64
    // `parse` error) would silently narrow the escape hatch. Clamping to
    // u64::MAX ms is the same "outlives the process" outcome legacy gets.
    match digits[..count].parse::<u128>() {
        Ok(0) | Err(_) => SESSION_END_HOOK_TIMEOUT_DEFAULT,
        Ok(ms) => Duration::from_millis(ms.min(u64::MAX as u128) as u64),
    }
}

/// `getClaudeConfigHomeDir()` for this CLI: `$CODENESS_CONFIG_DIR` or
/// `~/.codeness`. No former-brand configuration tree is used.
pub fn codeness_config_home() -> Option<PathBuf> {
    std::env::var_os("CODENESS_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| crate::config::home_dir().map(|home| home.join(".codeness")))
}

/// The `getHookEnvFilePath` file name for one hook execution:
/// `<event_lowercase>-hook-<hookIndex>.sh`. `None` for events that do not
/// receive `CLAUDE_ENV_FILE`, mirroring the `execCommandHook` gate.
pub fn hook_env_file_name(event: HookEvent, index: usize) -> Option<String> {
    // The event gate lives here so a caller cannot name an env file for an
    // event that never loads them back into the session environment.
    // `HookEvent::uses_env_file` is only defined for the four legacy events,
    // so this match is exhaustive over the accepting set.
    let prefix = match event {
        HookEvent::Setup => "setup",
        HookEvent::SessionStart => "sessionstart",
        HookEvent::CwdChanged => "cwdchanged",
        HookEvent::FileChanged => "filechanged",
        _ => return None,
    };
    Some(format!("{prefix}-hook-{index}.sh"))
}

/// Resolve `getHookEnvFilePath(hookEvent, hookIndex)` inside one session's
/// environment directory, matching `getSessionEnvDirPath`
/// (`src/utils/sessionEnvironment.ts:15-31`):
/// `<config_home>/session-env/<session_id>/<event>-hook-<index>.sh`.
///
/// The session directory is created lazily. Returns `None` for events without
/// an env file and for a session id that cannot be a single path segment.
pub fn hook_env_file_path_in(
    config_home: &Path,
    session_id: &str,
    event: HookEvent,
    index: usize,
) -> Option<PathBuf> {
    let name = hook_env_file_name(event, index)?;
    if !is_safe_session_env_segment(session_id) {
        return None;
    }
    let directory = config_home.join("session-env").join(session_id);
    if let Err(error) = std::fs::create_dir_all(&directory) {
        // A hook still runs when the directory cannot be created; it just has
        // no env file, matching the legacy best-effort mkdir.
        let _ = error;
        return None;
    }
    Some(directory.join(name))
}

/// [`hook_env_file_path_in`] against this CLI's config home.
pub fn hook_env_file_path(session_id: &str, event: HookEvent, index: usize) -> Option<PathBuf> {
    hook_env_file_path_in(&codeness_config_home()?, session_id, event, index)
}

/// Legacy `getSessionEnvDirPath` (`src/utils/sessionEnvironment.ts:15-23`):
/// `<config_home>/session-env/<session_id>`.
///
/// Unlike the legacy helper this does not create the directory: the read-back
/// must answer "no files" without touching the disk, and the write side
/// ([`hook_env_file_path_in`]) already creates it before handing a hook a path
/// to write into. `None` for a session id that cannot be one path segment.
pub fn session_env_dir_path_in(config_home: &Path, session_id: &str) -> Option<PathBuf> {
    if !is_safe_session_env_segment(session_id) {
        return None;
    }
    Some(config_home.join("session-env").join(session_id))
}

/// A session id is used as one directory name here. Reject everything that is
/// not in the same safe alphabet the session store requires, including `.`,
/// `..`, drive/ADS spellings, separators, and Windows device names. The old
/// check only rejected `/` and `\`, so `..` escaped the `session-env` directory
/// and `CON` could resolve to a device.
fn is_safe_session_env_segment(session_id: &str) -> bool {
    if session_id.is_empty()
        || session_id.len() > 128
        || !session_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return false;
    }
    let stem = session_id.to_ascii_uppercase();
    !(matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|digit| digit.len() == 1 && matches!(digit.as_bytes()[0], b'1'..=b'9')))
}

/// Legacy `HOOK_ENV_REGEX` (`src/utils/sessionEnvironment.ts:152-153`): exactly
/// `<setup|sessionstart|cwdchanged|filechanged>-hook-<digits>.sh`.
pub fn is_hook_env_file(name: &str) -> bool {
    let Some((prefix, index)) = name.split_once("-hook-") else {
        return false;
    };
    let Some(index) = index.strip_suffix(".sh") else {
        return false;
    };
    matches!(
        prefix,
        "setup" | "sessionstart" | "cwdchanged" | "filechanged"
    ) && !index.is_empty()
        && index.bytes().all(|byte| byte.is_ascii_digit())
}

/// `HOOK_ENV_PRIORITY` plus the numeric tail, as a sort key
/// (`src/utils/sessionEnvironment.ts:146-166`): setup, then sessionstart, then
/// cwdchanged, then filechanged; inside one event by ascending hook index.
///
/// This is what makes the concatenation deterministic across runs: legacy sorts
/// by the settings.json declaration index, never by directory enumeration
/// order. `None` for a name [`is_hook_env_file`] rejects.
pub fn hook_env_file_sort_key(name: &str) -> Option<(u8, usize)> {
    if !is_hook_env_file(name) {
        return None;
    }
    let (prefix, index) = name.split_once("-hook-")?;
    let priority = match prefix {
        "setup" => 0,
        "sessionstart" => 1,
        "cwdchanged" => 2,
        "filechanged" => 3,
        _ => 99,
    };
    let index = index.strip_suffix(".sh")?.parse().unwrap_or(0);
    Some((priority, index))
}

/// One read-back pass: the concatenated script plus the files that produced it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionEnvironment {
    /// The contributing scripts joined by `\n`, or `None` when nothing
    /// contributed — legacy returns `null` in exactly that case
    /// (`src/utils/sessionEnvironment.ts:133-137`).
    pub script: Option<String>,
    /// Every file that contributed non-empty content, in load order. A
    /// diagnostics surface can show the user which hook produced the env.
    pub sources: Vec<PathBuf>,
}

/// Legacy `getSessionEnvironmentScript()` (`src/utils/sessionEnvironment.ts:60-144`),
/// resolved against one config home.
///
/// Load order is exactly legacy's, because later entries override earlier ones
/// once the shell sources them in this order:
/// 1. `parent_env_file` — the `CLAUDE_ENV_FILE` this process *inherited*
///    (`:72-90`), which lets an outer runner's venv/conda activation persist
///    across shell commands;
/// 2. every `*-hook-N.sh` in the session directory, sorted by
///    [`hook_env_file_sort_key`] (`:92-131`).
///
/// The result is one string, and legacy injects it *inline* into the bash
/// command line (`src/utils/shell/bashProvider.ts:169-173` pushes the script
/// into `commandParts` before `eval <command>`) — it is not exported into the
/// child environment. So the consumer must splice the text into the shell
/// command, preserving the `\n` separation; that is what keeps a later file's
/// `export FOO=` overriding an earlier one.
///
/// Filtering rules, all from `:102-117`:
/// * a file whose trimmed content is empty contributes nothing — this is how a
///   hook that ran but wrote nothing, and a file truncated by
///   [`clear_cwd_env_files_at`], both drop out;
/// * a file that cannot be read is skipped, not fatal (legacy logs only
///   non-`ENOENT` failures); the remaining files still load;
/// * **no success filter**: content a failed hook wrote is still applied.
///   Legacy never asks whether the hook succeeded — the file *is* the protocol.
pub fn session_environment_at(
    config_home: &Path,
    session_id: &str,
    parent_env_file: Option<&Path>,
) -> SessionEnvironment {
    let mut scripts: Vec<String> = Vec::new();
    let mut sources: Vec<PathBuf> = Vec::new();

    if let Some(path) = parent_env_file
        && let Some(content) = read_env_script(path)
    {
        scripts.push(content);
        sources.push(path.to_path_buf());
    }

    if let Some(session_dir) = session_env_dir_path_in(config_home, session_id)
        && let Ok(entries) = std::fs::read_dir(&session_dir)
    {
        // Legacy: ENOENT on the directory is the normal "nothing wrote yet"
        // case (`:124-131`), so a missing directory is not an error.
        let mut files: Vec<(u8, usize, PathBuf)> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter_map(|path| {
                let name = path.file_name()?.to_str()?;
                hook_env_file_sort_key(name).map(|key| (key.0, key.1, path))
            })
            .collect();
        files.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        for (_, _, path) in files {
            if let Some(content) = read_env_script(&path) {
                scripts.push(content);
                sources.push(path);
            }
        }
    }

    SessionEnvironment {
        script: join_scripts(&scripts),
        sources,
    }
}

/// [`session_environment_at`] with a caller-supplied config home and the
/// inherited `CLAUDE_ENV_FILE`. `None` when there is no config home.
///
/// **The caller owns the platform gate.** This entry reads disk on every host,
/// but legacy returns `null` before reading anything on native Windows
/// (`src/utils/sessionEnvironment.ts:61-64`), because a bash hook writes
/// `export FOO=` and the hook shell there is PowerShell. [`session_environment`]
/// and [`Self::session_environment_script`] apply that gate themselves; the
/// shell provider applies its own `cfg!(windows)` first
/// (`rust/tools/shell_tools.rs`, `session_environment_text`). Reading through
/// here without the gate is exactly the bug a previous round fixed — an ambient
/// `CLAUDE_ENV_FILE` being sourced into commands on Windows — so a new caller
/// must apply it.
pub fn session_environment_in(
    config_home: Option<&Path>,
    session_id: &str,
) -> Option<SessionEnvironment> {
    Some(session_environment_at(
        config_home?,
        session_id,
        inherited_env_file().as_deref(),
    ))
}

/// The read-back against a resolved [`SessionEnvConfig`]: applies the platform
/// gate, then the inherited `CLAUDE_ENV_FILE` and the session directory scan.
/// Shared by the free [`session_environment`] and the `ProcessHooks` method so
/// both honor the gate identically.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn read_session_environment_with(
    session_id: &str,
    config: Option<&SessionEnvConfig>,
) -> SessionEnvironment {
    // Legacy `getSessionEnvironmentScript()` short-circuits to `null` on native
    // Windows (`src/utils/sessionEnvironment.ts:61-64`).
    let Some(config) = config.filter(|config| config.platform_supported) else {
        return SessionEnvironment::default();
    };
    session_environment_at(
        &config.config_home,
        session_id,
        inherited_env_file().as_deref(),
    )
}

/// The full legacy contract, platform gate included
/// (`src/utils/sessionEnvironment.ts:61-64` returns `null` on native Windows,
/// logging "Session environment not yet supported on Windows").
///
/// The gate is load-bearing: a bash hook writes `export FOO=bar`, which only
/// bash can parse, and legacy does not source it into a PowerShell shell.
/// WSL is *not* gated — legacy `getPlatform()` reports `'wsl'` there
/// (`src/utils/platform.ts:21-33`), and under WSL `cfg!(windows)` is false.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn session_environment(session_id: &str) -> SessionEnvironment {
    read_session_environment_with(session_id, SessionEnvConfig::current().as_ref())
}

/// Legacy `process.env.CLAUDE_ENV_FILE` read at `:74`. Distinct from the
/// variable a hook receives: the hook's names where to *write*, the process one
/// names an outer runner's env to *load*.
fn inherited_env_file() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_ENV_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// `readFile(path, 'utf8').trim()` kept only when non-empty
/// (`src/utils/sessionEnvironment.ts:77-79`, `:105-108`), and skipped on any
/// read failure (`:84-89`, `:109-116`). Non-UTF-8 bytes fail the decode in
/// legacy the same way they fail `read_to_string` here, so undecodable content
/// is not applied.
fn read_env_script(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let metadata_len = file.metadata().ok()?.len();
    read_env_script_from_reader(&mut file, metadata_len)
}

fn read_env_script_from_reader(mut reader: impl Read, metadata_len: u64) -> Option<String> {
    if metadata_len > MAX_HOOK_ENV_SCRIPT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(MAX_HOOK_ENV_SCRIPT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_HOOK_ENV_SCRIPT_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn join_scripts(scripts: &[String]) -> Option<String> {
    (!scripts.is_empty()).then(|| scripts.join("\n"))
}

/// Legacy `clearCwdEnvFiles()` (`src/utils/sessionEnvironment.ts:33-53`):
/// truncate — not delete — the `cwdchanged`/`filechanged` env files, so env a
/// per-directory hook wrote stops applying once the shell moves, while the path
/// stays stable for the next run. `src/utils/hooks/fileChangedWatcher.ts:147`
/// calls it before the new `CwdChanged` hooks write. Returns the count cleared.
pub fn clear_cwd_env_files_at(config_home: &Path, session_id: &str) -> usize {
    let Some(dir) = session_env_dir_path_in(config_home, session_id) else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut cleared = 0;
    for path in entries.filter_map(|entry| entry.ok().map(|entry| entry.path())) {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // The legacy filter (`:40-44`) is the prefix test AND `HOOK_ENV_REGEX`.
        if !is_hook_env_file(name)
            || (!name.starts_with("cwdchanged-hook-") && !name.starts_with("filechanged-hook-"))
        {
            continue;
        }
        if std::fs::write(&path, "").is_ok() {
            cleared += 1;
        }
    }
    cleared
}

/// The four hook shapes legacy's settings schema accepts
/// (`src/schemas/hooks.ts:31-159`). Command and HTTP hooks execute here;
/// prompt and agent hooks delegate to a model runner installed on
/// [`ProcessHooks`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HookKind {
    #[default]
    Command,
    Http,
    Prompt,
    Agent,
}

/// Provenance that decides whether a hook may execute in the current session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HookTrustScope {
    #[default]
    Trusted,
    Project,
    Extension,
}

/// Source filter shared by every direct and indirect `run_result` caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookExecutionPolicy {
    allow_project: bool,
    allow_extensions: bool,
}

impl HookExecutionPolicy {
    pub const fn compatible() -> Self {
        Self {
            allow_project: true,
            allow_extensions: true,
        }
    }

    pub const fn trusted_only() -> Self {
        Self {
            allow_project: false,
            allow_extensions: false,
        }
    }

    pub const fn allows(self, scope: HookTrustScope) -> bool {
        match scope {
            HookTrustScope::Trusted => true,
            HookTrustScope::Project => self.allow_project,
            HookTrustScope::Extension => self.allow_extensions,
        }
    }
}

impl Default for HookExecutionPolicy {
    fn default() -> Self {
        Self::compatible()
    }
}

/// A configured hook. Process hooks receive the event payload as one JSON
/// document on stdin; the first JSON document on stdout decides the outcome.
/// HTTP hooks POST the same payload and read the decision from the response.
/// Prompt and agent hooks hand the payload to the model runner.
#[derive(Clone, Debug)]
pub struct HookCommand {
    pub kind: HookKind,
    pub program: String,
    pub args: Vec<String>,
    pub timeout: Duration,
    pub matcher: Option<String>,
    pub cwd: Option<PathBuf>,
    pub http_url: Option<String>,
    pub http_headers: BTreeMap<String, String>,
    /// Names this HTTP hook may interpolate into its header values, matching
    /// `allowedEnvVars`. Names outside the list become empty strings.
    pub http_allowed_env_vars: std::collections::BTreeSet<String>,
    pub shell: HookShell,
    /// The configured command text before shell wrapping. Legacy keeps the raw
    /// `hook.command` and prints it in blocking/timeout messages
    /// (`src/utils/hooks.ts:2661`), so a shell-wrapped process must carry the
    /// unwrapped string rather than rendering `powershell ... -Command ...`.
    pub display_command: Option<String>,
    /// Permission-rule syntax (`Bash(git *)`) restricting when the hook runs.
    pub if_condition: Option<String>,
    pub status_message: Option<String>,
    /// Run at most once per process, matching `once: true`.
    pub once: bool,
    /// Run detached and do not block the caller, matching `async: true`.
    pub run_async: bool,
    /// Detached run that reports a blocking exit code through the notification
    /// queue, matching `asyncRewake: true`.
    pub async_rewake: bool,
    /// Source label used in messages (plugin id, "settings", ...).
    pub source: Option<String>,
    pub trust_scope: HookTrustScope,
    /// `CLAUDE_ENV_FILE`: the `.sh` file a bash hook writes env definitions into,
    /// matching `execCommandHook` (`src/utils/hooks.ts:917-926`). Only honored
    /// for `SessionStart` / `Setup` / `CwdChanged` / `FileChanged` and bash
    /// hooks; the interactive layer concatenates those files into the session
    /// environment (`src/utils/sessionEnvironment.ts`).
    pub env_file: Option<PathBuf>,
    /// `hook.prompt` for [`HookKind::Prompt`] / [`HookKind::Agent`].
    pub prompt: Option<String>,
    /// `hook.model ?? getSmallFastModel()`; resolved by the runner when absent.
    pub model: Option<String>,
    fired: Arc<AtomicBool>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl HookCommand {
    pub fn new(program: impl Into<String>, args: impl IntoIterator<Item = String>) -> Self {
        Self {
            kind: HookKind::Command,
            program: program.into(),
            args: args.into_iter().collect(),
            timeout: TOOL_HOOK_EXECUTION_TIMEOUT,
            matcher: None,
            cwd: None,
            http_url: None,
            http_headers: BTreeMap::new(),
            http_allowed_env_vars: std::collections::BTreeSet::new(),
            shell: HookShell::default_for_platform(),
            display_command: None,
            if_condition: None,
            status_message: None,
            once: false,
            run_async: false,
            async_rewake: false,
            source: None,
            trust_scope: HookTrustScope::Trusted,
            env_file: None,
            prompt: None,
            model: None,
            fired: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Point this hook at the `CLAUDE_ENV_FILE` its bash process may write to,
    /// matching the legacy `getHookEnvFilePath(hookEvent, hookIndex)` wiring.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn env_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.env_file = Some(path.into());
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn matcher(mut self, matcher: impl Into<String>) -> Self {
        self.matcher = Some(matcher.into());
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn shell(mut self, shell: HookShell) -> Self {
        self.shell = shell;
        self
    }

    pub fn if_condition(mut self, condition: impl Into<String>) -> Self {
        self.if_condition = Some(condition.into());
        self
    }

    pub fn once(mut self) -> Self {
        self.once = true;
        self
    }

    pub fn background(mut self, rewake: bool) -> Self {
        self.run_async = true;
        self.async_rewake = rewake;
        self
    }

    /// Run a shell command line through the configured shell.
    pub fn shell_command(command: impl Into<String>, shell: HookShell) -> Self {
        let raw = command.into();
        let (program, args) = shell.wrap(&raw);
        let mut hook = Self::new(program, args).shell(shell);
        hook.display_command = Some(raw);
        hook
    }

    pub fn http(
        url: impl Into<String>,
        headers: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        let mut command = Self::new("", Vec::<String>::new());
        command.kind = HookKind::Http;
        command.http_url = Some(url.into());
        command.http_headers = headers.into_iter().collect();
        command
    }

    /// A `type: "prompt"` hook (`execPromptHook.ts`): one model call, default
    /// timeout 30 s.
    pub fn prompt_hook(prompt: impl Into<String>) -> Self {
        let mut command = Self::new("", Vec::<String>::new());
        command.kind = HookKind::Prompt;
        command.timeout = DEFAULT_PROMPT_HOOK_TIMEOUT;
        command.prompt = Some(prompt.into());
        command
    }

    /// A `type: "agent"` hook (`execAgentHook.ts`): a multi-turn agent run,
    /// default timeout 60 s.
    pub fn agent_hook(prompt: impl Into<String>) -> Self {
        let mut command = Self::new("", Vec::<String>::new());
        command.kind = HookKind::Agent;
        command.timeout = DEFAULT_AGENT_HOOK_TIMEOUT;
        command.prompt = Some(prompt.into());
        command
    }

    fn same_definition(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.program == other.program
            && self.args == other.args
            && self.timeout == other.timeout
            && self.matcher == other.matcher
            && self.cwd == other.cwd
            && self.http_url == other.http_url
            && self.http_headers == other.http_headers
            && self.http_allowed_env_vars == other.http_allowed_env_vars
            && self.shell == other.shell
            && self.display_command == other.display_command
            && self.if_condition == other.if_condition
            && self.status_message == other.status_message
            && self.once == other.once
            && self.run_async == other.run_async
            && self.async_rewake == other.async_rewake
            && self.source == other.source
            && self.env_file == other.env_file
            && self.prompt == other.prompt
            && self.model == other.model
    }

    /// Whether the hook has already run and `once` forbids a second run.
    fn once_exhausted(&self) -> bool {
        self.once && self.fired.load(Ordering::Acquire)
    }

    fn mark_fired(&self) {
        self.fired.store(true, Ordering::Release);
    }

    /// Human-readable command text used in hook messages, matching the legacy
    /// `hook.command` string.
    pub fn command_text(&self) -> String {
        if let Some(prompt) = &self.prompt {
            return prompt.clone();
        }
        if let Some(url) = &self.http_url {
            return url.clone();
        }
        if let Some(raw) = &self.display_command {
            return raw.clone();
        }
        if self.args.is_empty() {
            return self.program.clone();
        }
        let mut text = self.program.clone();
        for arg in &self.args {
            text.push(' ');
            text.push_str(arg);
        }
        text
    }
}

/// Parse the legacy matcher pattern against a match query (usually a tool
/// name), mirroring `matchesPattern`:
///
/// * `""` or `"*"` match everything,
/// * a bare alphanumeric/`_`/`|` pattern is an exact match, or a
///   pipe-separated list of exact matches,
/// * anything else is a regular expression.
pub fn matches_pattern(match_query: &str, matcher: &str) -> bool {
    if matcher.is_empty() || matcher == "*" {
        return true;
    }
    let simple = matcher
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_' || character == '|');
    if simple {
        if matcher.contains('|') {
            return matcher
                .split('|')
                .map(|part| normalize_legacy_tool_name(part.trim()))
                .any(|part| part == match_query);
        }
        return match_query == normalize_legacy_tool_name(matcher);
    }
    let Ok(regex) = regex::Regex::new(matcher) else {
        return false;
    };
    if regex.is_match(match_query) {
        return true;
    }
    // Legacy patterns such as `^Task$` must still match the renamed tool.
    legacy_tool_names(match_query)
        .into_iter()
        .any(|legacy| regex.is_match(&legacy))
}

/// `normalizeLegacyToolName`: the Agent tool was renamed from `Task`.
pub fn normalize_legacy_tool_name(name: &str) -> String {
    if name == "Task" {
        "Agent".to_owned()
    } else {
        name.to_owned()
    }
}

/// Names a legacy permission rule may use for the current tool.
pub fn legacy_tool_names(name: &str) -> Vec<String> {
    if name == "Agent" {
        vec!["Task".to_owned()]
    } else {
        Vec::new()
    }
}

/// Split a permission rule (`Bash(git *)`) into its tool name and rule content.
pub fn permission_rule_value(value: &str) -> (String, Option<String>) {
    let trimmed = value.trim();
    match trimmed.split_once('(') {
        Some((name, rest)) => {
            let content = rest.strip_suffix(')').unwrap_or(rest);
            (name.trim().to_owned(), Some(content.trim().to_owned()))
        }
        None => (trimmed.to_owned(), None),
    }
}

/// Wildcard match used for hook `if` rule content (`git *`, `src/**`).
pub fn wildcard_match(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let parts = pattern.split('*').collect::<Vec<_>>();
    if parts.len() == 1 {
        return pattern == value;
    }
    let mut cursor = 0usize;
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        let Some(found) = value[cursor..].find(part) else {
            return false;
        };
        if index == 0 && found != 0 {
            return false;
        }
        cursor += found + part.len();
    }
    parts
        .last()
        .is_none_or(|part| part.is_empty() || value.ends_with(part))
}

/// String fields of a tool input that an `if` rule can be matched against,
/// in the order the per-tool legacy matchers inspect them.
const TOOL_INPUT_MATCH_FIELDS: [&str; 8] = [
    "command",
    "file_path",
    "path",
    "url",
    "pattern",
    "query",
    "notebook_path",
    "prompt",
];

fn tool_input_strings(payload: &Value) -> Vec<String> {
    let mut values = Vec::new();
    let input = payload
        .get("tool_input")
        .or_else(|| payload.get("payload"))
        .unwrap_or(payload);
    if let Some(text) = input.as_str() {
        values.push(text.to_owned());
    }
    for field in TOOL_INPUT_MATCH_FIELDS {
        if let Some(text) = input.get(field).and_then(Value::as_str) {
            values.push(text.to_owned());
        }
    }
    values
}

/// Evaluate a hook `if` condition against the event payload.
///
/// Mirrors `prepareIfConditionMatcher`: the tool name must match after legacy
/// renaming, and when the rule carries content it must match one of the tool
/// input's string fields. A rule with content never matches when no tool input
/// string is available, matching the legacy `patternMatcher ? ... : false`.
pub fn if_condition_matches(condition: &str, event: HookEvent, payload: &Value) -> bool {
    if !event.is_tool_event() {
        return false;
    }
    let tool = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (name, content) = permission_rule_value(condition);
    if normalize_legacy_tool_name(&name) != normalize_legacy_tool_name(tool) {
        return false;
    }
    let Some(content) = content else {
        return true;
    };
    if content.is_empty() {
        return true;
    }
    tool_input_strings(payload)
        .iter()
        .any(|value| wildcard_match(&content, value))
}

/// Whether a configured matcher applies to this event payload.
///
/// Legacy matchers are tool-name patterns evaluated by `matchesPattern`. The
/// `Tool(pattern)` permission-rule form is also accepted and evaluated against
/// the tool input, so a `matcher` written in `if` syntax keeps working.
fn matcher_applies(matcher: &str, event: HookEvent, payload: &Value) -> bool {
    // A matcher written in `if` syntax (`Bash(git *)`) names the tool before
    // its `(` and is evaluated against the tool input. A REGEX matcher may also
    // contain `(` — `^(Bash|Edit)$` is a valid legacy matcher — so only a rule
    // whose tool half names THIS tool is treated as `if` syntax; everything
    // else falls through to the regex path. Returning early on the mere
    // presence of `(` silently disabled every grouped-regex matcher.
    if matcher.contains('(') {
        let (rule_tool, content) = permission_rule_value(matcher);
        let tool = payload
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if content.is_some()
            && normalize_legacy_tool_name(&rule_tool) == normalize_legacy_tool_name(tool)
        {
            return if_condition_matches(matcher, event, payload);
        }
    }
    // Each event matches against its own payload field, mirroring the
    // `getMatchingHooks` switch: SessionStart against `source`, PreCompact
    // against `trigger`, FileChanged against the file's basename, and so on.
    let query = event.match_query(payload);
    matches_pattern(&query, matcher)
}

/// Whether HTTP hooks run for this event, mirroring the legacy guard in
/// `getMatchingHooks` (`src/utils/hooks.ts:1850-1864`): HTTP hooks are not
/// supported for `SessionStart` / `Setup`, because in headless mode the sandbox
/// ask callback deadlocks while the structuredInput consumer has not started
/// when those events fire. Legacy drops them before execution.
pub const fn http_hook_supported_for_event(event: HookEvent) -> bool {
    !matches!(event, HookEvent::SessionStart | HookEvent::Setup)
}

/// The hooks that apply to one event payload, after the legacy
/// `getMatchingHooks` filtering pipeline: matcher and `if` gates first, then
/// the SessionStart/Setup HTTP gate and trust-source filter, then deduplication.
fn matching_commands<'a>(
    configured: &'a [HookCommand],
    event: HookEvent,
    payload: &Value,
    execution_policy: HookExecutionPolicy,
) -> Vec<&'a HookCommand> {
    let applicable = configured
        .iter()
        .filter(|command| hook_applies(command, event, payload))
        .filter(|command| command.kind != HookKind::Http || http_hook_supported_for_event(event))
        .filter(|command| execution_policy.allows(command.trust_scope))
        .collect::<Vec<_>>();
    dedup_matching_commands(applicable)
}

/// Collapse duplicate hooks the way `getMatchingHooks` does
/// (`src/utils/hooks.ts:1712-1806` with the key builder at 1453-1455):
///
/// * identity is the source namespace (legacy `pluginRoot`/`skillRoot`; here
///   the plugin/skill root stamped on `cwd`), plus `shell + command + if` for
///   command hooks and `url + if` for HTTP hooks,
/// * the matcher is **not** part of the key, so two hooks whose matchers both
///   match the same query still collapse,
/// * on a collision the last definition wins and keeps the first occurrence's
///   position (`new Map(entries)` semantics) — this is what lets an identical
///   command defined in user/project/local settings collapse to one,
/// * command hooks run before HTTP hooks, matching the legacy `uniqueHooks`
///   concatenation order (`...uniqueCommandHooks, ...uniqueHttpHooks, ...`).
fn command_identity(command: &HookCommand) -> String {
    let namespace = command
        .cwd
        .as_deref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let condition = command.if_condition.as_deref().unwrap_or_default();
    match command.kind {
        HookKind::Http => format!(
            "http\0{namespace}\0{}\0{condition}",
            command.http_url.as_deref().unwrap_or_default()
        ),
        HookKind::Prompt => format!(
            "prompt\0{namespace}\0{}\0{condition}",
            command.prompt.as_deref().unwrap_or_default()
        ),
        HookKind::Agent => format!(
            "agent\0{namespace}\0{}\0{condition}",
            command.prompt.as_deref().unwrap_or_default()
        ),
        HookKind::Command => format!(
            "command\0{namespace}\0{}\0{}\0{condition}",
            command.shell.as_str(),
            command.command_text()
        ),
    }
}

fn dedup_matching_commands<'a>(commands: Vec<&'a HookCommand>) -> Vec<&'a HookCommand> {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: BTreeMap<String, &'a HookCommand> = BTreeMap::new();
    for command in commands {
        // Legacy namespaces the key by pluginRoot/skillRoot so cross-plugin
        // template collisions don't drop hooks (gh-29724). Settings hooks share
        // the empty namespace, so the same command in user/project/local
        // settings still collapses to one.
        let key = command_identity(command);
        if !by_key.contains_key(&key) {
            order.push(key.clone());
        }
        by_key.insert(key, command);
    }
    let mut result: Vec<&HookCommand> = order.iter().map(|key| by_key[key]).collect();
    // Stable sort: first-occurrence order is kept inside each kind.
    result.sort_by_key(|command| command.kind == HookKind::Http);
    result
}

/// Whether a configured hook applies to this event payload.
fn hook_applies(command: &HookCommand, event: HookEvent, payload: &Value) -> bool {
    if command.once_exhausted() {
        return false;
    }
    if let Some(matcher) = command.matcher.as_deref()
        && !matcher_applies(matcher, event, payload)
    {
        return false;
    }
    if let Some(condition) = command.if_condition.as_deref()
        && !if_condition_matches(condition, event, payload)
    {
        return false;
    }
    true
}

/// Base hook input shared by every event, matching `createBaseHookInput`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookBaseInput {
    pub session_id: String,
    pub transcript_path: String,
    pub cwd: String,
    pub permission_mode: Option<String>,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl HookBaseInput {
    /// Populate the fields the legacy CLI always provides.
    ///
    /// The process directory is only the fallback: this constructor has no
    /// session to ask for `getCwd()`. A caller that owns one passes it to
    /// [`Self::current_in`], and a builder that runs behind a
    /// [`ProcessHooks`] completes its base with [`ProcessHooks::session_base`].
    pub fn current(session_id: impl Into<String>) -> Self {
        Self::current_in(session_id, None)
    }

    /// [`Self::current`] with the SESSION's working directory.
    ///
    /// Legacy's `createBaseHookInput` sets `cwd: getCwd()`
    /// (`src/utils/hooks.ts:315-322`), and `getCwd()` is session state
    /// (`src/utils/cwd.ts:19-32`), not `process.cwd()`: a session that entered a
    /// worktree keeps reporting the worktree after a `process.chdir` back. An
    /// absent or empty session cwd keeps the process-directory fallback, so a
    /// host with no session behaves exactly as before.
    pub fn current_in(session_id: impl Into<String>, session_cwd: Option<&Path>) -> Self {
        let cwd = session_cwd
            .filter(|cwd| !cwd.as_os_str().is_empty())
            .map(|cwd| cwd.to_string_lossy().into_owned())
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|path| path.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        Self {
            session_id: session_id.into(),
            transcript_path: String::new(),
            cwd,
            permission_mode: None,
            agent_id: None,
            agent_type: None,
        }
    }

    pub fn transcript_path(mut self, path: impl Into<String>) -> Self {
        self.transcript_path = path.into();
        self
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn permission_mode(mut self, mode: impl Into<String>) -> Self {
        self.permission_mode = Some(mode.into());
        self
    }

    pub fn agent(mut self, id: impl Into<String>, agent_type: impl Into<String>) -> Self {
        self.agent_id = Some(id.into());
        self.agent_type = Some(agent_type.into());
        self
    }

    fn to_value(&self, event: HookEvent) -> serde_json::Map<String, Value> {
        let mut object = serde_json::Map::new();
        object.insert("session_id".into(), Value::String(self.session_id.clone()));
        object.insert(
            "transcript_path".into(),
            Value::String(self.transcript_path.clone()),
        );
        object.insert("cwd".into(), Value::String(self.cwd.clone()));
        object.insert(
            "hook_event_name".into(),
            Value::String(event.as_str().to_owned()),
        );
        if let Some(mode) = &self.permission_mode {
            object.insert("permission_mode".into(), Value::String(mode.clone()));
        }
        if let Some(id) = &self.agent_id {
            object.insert("agent_id".into(), Value::String(id.clone()));
        }
        if let Some(agent_type) = &self.agent_type {
            object.insert("agent_type".into(), Value::String(agent_type.clone()));
        }
        object
    }
}

/// Build the hook input document for one event, matching the per-event
/// `*HookInputSchema` shapes in `src/entrypoints/sdk/coreSchemas.ts`.
pub fn hook_input(event: HookEvent, base: &HookBaseInput, extra: Value) -> Value {
    let mut object = base.to_value(event);
    if let Some(extra) = extra.as_object() {
        for (key, value) in extra {
            object.insert(key.clone(), value.clone());
        }
    }
    Value::Object(object)
}

/// Legacy `payload` helper retained for the tool-loop integration: it builds
/// the payload for a tool event with the legacy `event`/`tool_name`/`call_id`
/// keys the existing match logic reads.
pub fn payload(event: HookEvent, tool_name: &str, call_id: &str, value: Value) -> Value {
    json!({"event": event.as_str(), "hook_event_name": event.as_str(), "tool_name": tool_name, "call_id": call_id, "tool_input": value, "payload": value})
}

/// Build the payload for a settled tool call, using the input the model sent
/// and the response produced by tool execution.
pub fn post_tool_payload(event: HookEvent, call: &ToolCall, response: Value) -> Value {
    json!({
        "event": event.as_str(),
        "hook_event_name": event.as_str(),
        "tool_name": call.name,
        "call_id": call.id,
        "tool_input": call.input,
        "payload": call.input,
        "tool_response": response,
    })
}

/// Build the `NotificationHookInput` document
/// (`src/entrypoints/sdk/coreSchemas.ts:473-483`).
///
/// `executeNotificationHooks` (`src/utils/hooks.ts:3570-3592`) is the only
/// builder of this shape: base fields, `message`, an optional `title`, and the
/// `notification_type` that the hook matcher selects on
/// (`HookEvent::Notification.match_field()`). Keeping the builder here means
/// every notification call site sends the same document, with no per-event keys
/// leaking in from the caller.
pub fn notification_input(
    base: &HookBaseInput,
    message: &str,
    title: Option<&str>,
    notification_type: &str,
) -> Value {
    let mut extra = serde_json::Map::new();
    extra.insert("message".to_owned(), Value::String(message.to_owned()));
    if let Some(title) = title {
        extra.insert("title".to_owned(), Value::String(title.to_owned()));
    }
    extra.insert(
        "notification_type".to_owned(),
        Value::String(notification_type.to_owned()),
    );
    hook_input(HookEvent::Notification, base, Value::Object(extra))
}

/// Stamp the legacy base field onto an event payload.
///
/// Legacy builds every hook input with `createBaseHookInput`, which always
/// sets `hook_event_name` (`src/utils/hooks.ts:900-930`). Several Rust
/// lifecycle call sites pass only the event-specific document, so a hook that
/// dispatches on `hook_event_name` (the documented contract) saw nothing for
/// `UserPromptSubmit`, `PreCompact`, `Stop`, `SessionStart`, `SessionEnd` or
/// `PostCompact`. Normalising here covers command and HTTP hooks alike, and
/// leaves an explicitly supplied value untouched.
fn with_hook_event_name(event: HookEvent, payload: &Value) -> Value {
    match payload {
        Value::Object(object) => {
            let mut object = object.clone();
            object
                .entry("hook_event_name")
                .or_insert_with(|| Value::String(event.as_str().to_owned()));
            Value::Object(object)
        }
        Value::Null => json!({"hook_event_name": event.as_str()}),
        other => other.clone(),
    }
}

/// Stamp the session cwd onto a payload that does not name one.
///
/// Legacy's base input always carries `cwd: getCwd()`
/// (`createBaseHookInput`, `src/utils/hooks.ts:315-322`). The tool-hook call
/// sites build their document with [`payload`], which has no `cwd`, so without
/// this a `PreToolUse`/`PostToolUse` hook received no `cwd` key at all while a
/// worktree hook received one. Only a missing or empty value is filled: a
/// payload that deliberately names a directory (`CwdChanged`, the worktree
/// inputs) keeps it.
fn stamp_session_cwd(payload: Value, session_cwd: Option<&Path>) -> Value {
    let Some(session_cwd) = session_cwd else {
        return payload;
    };
    match payload {
        Value::Object(mut object) => {
            let named = object
                .get("cwd")
                .and_then(Value::as_str)
                .is_some_and(|cwd| !cwd.is_empty());
            if !named {
                object.insert(
                    "cwd".into(),
                    Value::String(session_cwd.to_string_lossy().into_owned()),
                );
            }
            Value::Object(object)
        }
        other => other,
    }
}

/// A configured hook whose execution depends on a transport this process may
/// not have installed. Prompt and agent hooks are loaded for real and run once
/// a model runner is installed on [`ProcessHooks`]; this record keeps the
/// dependency visible (and is dropped when that runner is installed) instead of
/// leaving the hook silently inert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedHook {
    pub event: HookEvent,
    pub kind: String,
    pub reason: String,
}

/// Legacy's `registerHookCallbacks` source for `WorktreeCreate`
/// (`src/bootstrap/state.ts:1419-1434`): an in-process callback the host
/// installs, receiving the same JSON document a command hook reads on stdin and
/// returning the callback's JSON output.
///
/// `Err` is a callback that threw; legacy turns it into `succeeded: false` with
/// the thrown message as the hook's output (`src/utils/hooks.ts:3134-3148`).
/// The document is read exactly as legacy's `WorktreeCreate` arm reads it:
/// `hookSpecificOutput.worktreePath` when the specific output names
/// `WorktreeCreate`, otherwise `systemMessage` (`:3117-3122`).
pub type WorktreeCreateHookCallback = Arc<dyn Fn(&Value) -> Result<Value> + Send + Sync>;

/// Legacy's `registerHookCallbacks` source for `WorktreeRemove`
/// (`src/bootstrap/state.ts:1419-1434`).
///
/// Legacy runs the callback and reads only success/failure: the output never
/// participates in `executeWorktreeRemoveHook`'s answer, and a failure is logged
/// rather than raised (`src/utils/hooks.ts:4993-5002`). The `Result` therefore
/// carries the callback's status, not a document.
pub type WorktreeRemoveHookCallback = Arc<dyn Fn(&Value) -> Result<()> + Send + Sync>;

#[derive(Clone)]
pub struct ProcessHooks {
    commands: BTreeMap<HookEvent, Vec<HookCommand>>,
    notifications: Arc<Mutex<Vec<String>>>,
    unsupported: Vec<UnsupportedHook>,
    /// `allowedHttpHookUrls` policy. `None` means unrestricted.
    http_hook_allowed_urls: Option<Vec<String>>,
    /// `httpHookAllowedEnvVars` policy. `None` means the hook's own list wins.
    http_hook_allowed_env_vars: Option<Vec<String>>,
    /// Applied to every clone and detached runner, independent of the caller.
    execution_policy: HookExecutionPolicy,
    /// Current session id. When set, hooks for the four env-file events are
    /// given the legacy `getHookEnvFilePath` path for their execution index.
    session_id: Option<String>,
    /// The SESSION's working directory — legacy `getCwd()`
    /// (`src/utils/cwd.ts:19-32`), which is state, not `process.cwd()`.
    /// Installed with [`ProcessHooks::set_session_cwd`]; `None` keeps the
    /// historical process-directory fallback documented on
    /// `ProcessHooks::hook_working_dir`.
    session_cwd: Option<PathBuf>,
    /// Legacy module-global `sessionEnvScript`
    /// (`src/utils/sessionEnvironment.ts:9-13`), shared by clones so a detached
    /// `async` hook run invalidates what the shell layer reads.
    session_env: Arc<Mutex<CachedSessionEnv>>,
    /// Where the read-back looks and whether it is allowed to look at all.
    /// `None` resolves both from the process environment at read time
    /// ([`session_environment`]); a test or an embedding host sets it explicitly.
    session_env_config: Option<SessionEnvConfig>,
    /// The plain-`async` hook registry (`AsyncHookRegistry.ts:28`). Shared by
    /// clones so a detached worker can complete an entry the owner registered.
    /// `asyncRewake` hooks bypass it, matching legacy's two background paths
    /// (`src/utils/hooks.ts:184-265`).
    async_registry: Arc<Mutex<AsyncHookRegistry>>,
    /// Transport half of `execPromptHook.ts`. `None` makes a configured prompt
    /// hook an explicit non-blocking error rather than a silent no-op.
    prompt_runner: Option<Arc<dyn PromptHookModelRunner>>,
    /// Transport half of `execAgentHook.ts`, same contract.
    agent_runner: Option<Arc<dyn AgentHookModelRunner>>,
    /// The live file-watch service built from the `watchPaths` a hook returned.
    /// `None` until a hook reports a path; shared by clones so one watcher
    /// serves the whole session, mirroring `fileChangedWatcher.ts`'s
    /// module-global `watcher`.
    file_watch: Arc<Mutex<Option<FileWatchService>>>,
    /// Whether a run may start/retarget the watch service. False on the
    /// detached copy a `FileChanged` hook runs through, so the event handler
    /// owns the retarget instead of recursively installing a second watcher.
    watch_enabled: bool,
    /// The host's registered `WorktreeCreate` callback — legacy's
    /// `getRegisteredHooks()` half of `hasWorktreeCreateHook()`
    /// (`src/utils/hooks.ts:4913-4919`). One optional value, not a registry:
    /// nothing accumulates and nothing can be enumerated.
    worktree_create_callback: Option<WorktreeCreateHookCallback>,
    /// The host's registered `WorktreeRemove` callback, the same source
    /// (`:4971-4974`).
    worktree_remove_callback: Option<WorktreeRemoveHookCallback>,
    /// Per event, the index where [`SessionHooks::apply_to`] began appending
    /// legacy's per-session tier. Legacy's `getHooksConfig` builds one list per
    /// event in three tiers — settings snapshot, registered matchers, then
    /// session hooks (`src/utils/hooks.ts:1509-1545`) — but this port keeps one
    /// flat per-event list and appends the session store to a runner that
    /// already holds the first tier. Recording the boundary lets a call site
    /// that must interleave the registered tier (the worktree arms, whose
    /// callback sits between them) split the list without a second store. An
    /// event with no entry has no session tier: every configured command
    /// precedes the registered hooks.
    session_tier_start: BTreeMap<HookEvent, usize>,
}

/// The two inputs the session-environment read-back needs that a process-global
/// helper would otherwise have to reach into the environment for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionEnvConfig {
    pub config_home: PathBuf,
    /// Legacy's `getPlatform() === 'windows'` gate on the read-back
    /// (`src/utils/sessionEnvironment.ts:61-64`): the session environment is
    /// "not yet supported on Windows", because a bash hook writes `export FOO=`
    /// and the hook shell on native Windows is PowerShell
    /// ([`HookShell::default_for_platform`]), which cannot parse it. False on
    /// native Windows, true elsewhere — WSL included, where legacy
    /// `getPlatform()` reports `'wsl'` (`src/utils/platform.ts:21-33`) and the
    /// read-back is live.
    pub platform_supported: bool,
}

impl SessionEnvConfig {
    /// Resolve against this process: this CLI's config home and the compile-time
    /// platform gate.
    pub fn current() -> Option<Self> {
        Some(Self {
            config_home: codeness_config_home()?,
            platform_supported: !cfg!(windows),
        })
    }
}

/// The tri-state of legacy's session-environment cache variable, whose shape is
/// documented verbatim at `src/utils/sessionEnvironment.ts:9-13`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum CachedSessionEnv {
    /// Legacy `undefined` — not yet loaded, so the disk has to be checked.
    #[default]
    Unloaded,
    /// Legacy `null` — the disk was checked and no file contributed; do not
    /// check again until something invalidates it.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Empty,
    /// Legacy `string` — loaded and cached.
    Loaded(SessionEnvironment),
}

impl CachedSessionEnv {
    /// The cached script, when one is loaded. `Empty` deliberately reports
    /// "known to be nothing" rather than "unknown", which is the whole point of
    /// the third state: it keeps a hook-less session from re-reading the
    /// directory before every single shell command.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn loaded(&self) -> Option<SessionEnvironment> {
        match self {
            Self::Unloaded => None,
            Self::Empty => Some(SessionEnvironment::default()),
            Self::Loaded(env) => Some(env.clone()),
        }
    }
}

/// Live bytes a command hook has written so far, for `hook_progress`.
/// `raw` is the arrival-order interleaving legacy's `output` variable keeps.
#[derive(Default)]
struct LiveHookOutput {
    stdout: String,
    stderr: String,
    raw: String,
    stdout_seen_bytes: usize,
    stderr_seen_bytes: usize,
    overflow: Option<HookOutputOverflow>,
}

fn append_bounded(target: &mut String, text: &str, limit: usize) {
    if target.len() >= limit {
        return;
    }
    let remaining = limit - target.len();
    if text.len() <= remaining {
        target.push_str(text);
        return;
    }
    let mut end = remaining;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    target.push_str(&text[..end]);
}

fn append_live(
    live: &Mutex<LiveHookOutput>,
    stream: HookOutputStream,
    text: &str,
    source_bytes: usize,
) {
    let Ok(mut live) = live.lock() else {
        return;
    };
    let seen = match stream {
        HookOutputStream::Stdout => &mut live.stdout_seen_bytes,
        HookOutputStream::Stderr => &mut live.stderr_seen_bytes,
    };
    *seen = seen.saturating_add(source_bytes);
    let exceeds_limit = *seen > MAX_HOOK_STREAM_OUTPUT_BYTES;
    match stream {
        HookOutputStream::Stdout => {
            append_bounded(&mut live.stdout, text, MAX_HOOK_STREAM_OUTPUT_BYTES);
        }
        HookOutputStream::Stderr => {
            append_bounded(&mut live.stderr, text, MAX_HOOK_STREAM_OUTPUT_BYTES);
        }
    }
    if exceeds_limit && live.overflow.is_none() {
        live.overflow = Some(HookOutputOverflow { stream });
    }
    append_bounded(&mut live.raw, text, MAX_HOOK_RAW_OUTPUT_BYTES);
}

fn live_output_overflow(live: &Mutex<LiveHookOutput>) -> Option<HookOutputOverflow> {
    match live.lock() {
        Ok(live) => live.overflow,
        Err(poisoned) => poisoned.into_inner().overflow,
    }
}

fn hook_output_limit_error(command: &HookCommand, overflow: HookOutputOverflow) -> anyhow::Error {
    hook_error(
        HookErrorKind::Failed,
        format!(
            "hook {} {} exceeded the {} MiB output limit; process tree terminated",
            command.command_text(),
            overflow.stream.as_str(),
            MAX_HOOK_STREAM_OUTPUT_BYTES / (1024 * 1024)
        ),
    )
}

/// Windows job-object ownership for one hook child. When a job is available,
/// the child is created suspended, assigned, and only then resumed; this closes
/// the window where a hook could start a descendant before assignment.
/// `job == None` means the platform could not provide a job and the caller uses
/// the portable/taskkill fallback.
struct HookProcessTree {
    #[cfg(windows)]
    job: Option<crate::lifecycle::windows_process::JobHandle>,
}

impl HookProcessTree {
    fn new() -> Self {
        #[cfg(windows)]
        {
            Self {
                job: crate::lifecycle::windows_process::JobHandle::kill_on_close().ok(),
            }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }

    fn spawn(&self, command: &mut Command) -> std::io::Result<Child> {
        #[cfg(windows)]
        {
            if let Some(job) = &self.job {
                // `spawn_helper` starts the child suspended, joins it to the
                // kill-on-close job, and resumes it only after assignment. If
                // assignment fails it kills/reaps the child and returns the
                // error; do not fall back to an uncontained running process.
                return job.spawn_helper(command, 0);
            }
        }
        command.spawn()
    }

    #[cfg(windows)]
    fn terminate(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| job.terminate(1).is_ok())
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ProcessHooks {
    pub fn new() -> Self {
        Self {
            commands: BTreeMap::new(),
            notifications: Arc::new(Mutex::new(Vec::new())),
            unsupported: Vec::new(),
            http_hook_allowed_urls: None,
            http_hook_allowed_env_vars: None,
            execution_policy: HookExecutionPolicy::compatible(),
            session_id: None,
            session_cwd: None,
            session_env: Arc::new(Mutex::new(CachedSessionEnv::Unloaded)),
            session_env_config: None,
            async_registry: Arc::new(Mutex::new(AsyncHookRegistry::new())),
            prompt_runner: None,
            agent_runner: None,
            file_watch: Arc::new(Mutex::new(None)),
            watch_enabled: true,
            worktree_create_callback: None,
            worktree_remove_callback: None,
            session_tier_start: BTreeMap::new(),
        }
    }

    pub fn execution_policy(&self) -> HookExecutionPolicy {
        self.execution_policy
    }

    pub fn set_execution_policy(&mut self, policy: HookExecutionPolicy) {
        self.execution_policy = policy;
    }

    /// The shared async-hook registry. A caller polls
    /// [`AsyncHookRegistry::check_for_responses`] to turn completed detached
    /// hooks into `async_hook_response` payloads, and
    /// [`AsyncHookRegistry::finalize_pending`] at shutdown.
    pub fn async_hook_registry(&self) -> Arc<Mutex<AsyncHookRegistry>> {
        Arc::clone(&self.async_registry)
    }

    /// Install the session id used to compute `CLAUDE_ENV_FILE` paths,
    /// mirroring the legacy `getSessionId()` read inside `execCommandHook`.
    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        self.session_id = Some(session_id.into());
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Install the session working directory hook children inherit.
    ///
    /// Legacy never spawns a hook in `process.cwd()`: `execCommandHook` spawns
    /// with `cwd: safeCwd`, where `safeCwd` is `getCwd()` unless that path no
    /// longer exists (`src/utils/hooks.ts:929-980`), and `CLAUDE_PROJECT_DIR`
    /// is the project root the same session resolved (`:813-816`, `:884`).
    /// `getCwd()` is session state (`src/utils/cwd.ts:19-32`) — a mid-session
    /// `process.chdir` does not move it — so a host installs it here instead of
    /// relying on the directory the CLI happens to be started in.
    ///
    /// Optional on purpose. A runner that never receives one (an embedding
    /// host, a unit test, a process that has not opened a session) keeps the
    /// process-directory behaviour, so no existing call site has to change;
    /// the exact fallback is documented on `hook_working_dir`.
    pub fn set_session_cwd(&mut self, cwd: impl Into<PathBuf>) {
        self.session_cwd = Some(cwd.into());
    }

    /// Builder form of [`Self::set_session_cwd`].
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_session_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.set_session_cwd(cwd);
        self
    }

    /// The installed session working directory, if any.
    pub fn session_cwd(&self) -> Option<&Path> {
        self.session_cwd.as_deref()
    }

    /// Complete a hook base from this runner's session state — the three fields
    /// `createBaseHookInput` resolves from the session rather than the caller.
    ///
    /// Legacy fills `session_id` from `getSessionId()`, `transcript_path` from
    /// `getTranscriptPathForSession(session_id)` and `cwd` from `getCwd()`
    /// (`src/utils/hooks.ts:300-325`), so a payload builder never has to own
    /// that state. Several Rust builders do not: a notification base, the
    /// subagent lifecycle bases and the MCP elicitation base are built from the
    /// session id alone, and the [`Self::session_id`] / [`Self::session_cwd`]
    /// this runner carries are exactly the legacy reads. Filling here keeps one
    /// rule instead of one per call site.
    ///
    /// Nothing explicit is overwritten:
    ///
    /// * `session_id` is filled only when the base has none.
    /// * `transcript_path` is filled only when the base has none, with
    ///   [`crate::git_operation::session_transcript_path`] — the layout
    ///   `worktree_hook_base` uses. An unresolvable data home leaves the field
    ///   empty rather than guessing a path.
    /// * `cwd` is replaced only while it is empty or still the process
    ///   directory the [`HookBaseInput::current`] constructor took; a directory
    ///   the caller chose survives. An event payload that names a directory
    ///   (`CwdChanged`, the worktree inputs) is not this function's business —
    ///   [`stamp_session_cwd`] leaves those alone at emit time.
    pub fn session_base(&self, base: &HookBaseInput) -> HookBaseInput {
        let mut base = base.clone();
        if base.session_id.is_empty()
            && let Some(session_id) = &self.session_id
        {
            base.session_id = session_id.clone();
        }
        let process_cwd = std::env::current_dir().ok();
        let cwd_is_derived = base.cwd.is_empty()
            || process_cwd
                .as_deref()
                .is_some_and(|process| Path::new(&base.cwd) == process);
        if cwd_is_derived && let Some(session_cwd) = self.session_cwd() {
            base.cwd = session_cwd.to_string_lossy().into_owned();
        }
        if base.transcript_path.is_empty()
            && !base.session_id.is_empty()
            && !base.cwd.is_empty()
            && let Ok(paths) = crate::bootstrap::LifecyclePaths::resolve()
        {
            base.transcript_path = crate::git_operation::session_transcript_path(
                &paths.data_dir,
                Path::new(&base.cwd),
                &base.session_id,
            )
            .to_string_lossy()
            .into_owned();
        }
        base
    }

    /// Where a hook child runs and what `CLAUDE_PROJECT_DIR` names.
    ///
    /// Legacy resolves the spawn cwd as
    /// `pathExists(getCwd()) ? getCwd() : getOriginalCwd()`
    /// (`src/utils/hooks.ts:929-932`), so a session cwd that a removed
    /// worktree deleted still lets the hook spawn — in the launch directory.
    /// In this port the launch directory is the process cwd (the worktree
    /// arms chdir back to `original_cwd` before their hooks run), which makes
    /// the process directory the fallback for both "no session cwd installed"
    /// and "the installed path is gone". Callers that can supply the session
    /// cwd should: the fallback is a compatibility floor, not the parity
    /// behaviour.
    fn hook_working_dir(&self) -> Option<PathBuf> {
        if let Some(cwd) = &self.session_cwd
            && cwd.is_dir()
        {
            return Some(cwd.clone());
        }
        std::env::current_dir().ok()
    }

    /// Legacy `invalidateSessionEnvCache()`
    /// (`src/utils/sessionEnvironment.ts:55-58`): the next read re-checks disk.
    pub fn invalidate_session_env_cache(&self) {
        self.set_cached_session_env(CachedSessionEnv::Unloaded);
    }

    /// Legacy `clearCwdEnvFiles()` (`src/utils/sessionEnvironment.ts:33-53`),
    /// resolved against this set's own session id and config, plus the cache
    /// invalidation that makes the truncation visible.
    ///
    /// The free [`clear_cwd_env_files_at`] truncates the `cwdchanged-hook-*` /
    /// `filechanged-hook-*` files in one session directory and returns how many
    /// it cleared. Truncation alone is not enough: an entry point that calls it
    /// must also invalidate the cache, or `session_environment_script` keeps
    /// serving the pre-move script from memory until some unrelated hook run
    /// invalidates it. Legacy makes the pair atomic by construction — the cache
    /// is read fresh (`sessionEnvironment.ts:60-144`) and `clearCwdEnvFiles`
    /// truncates on disk, so the next read sees empty files drop out — and
    /// `fileChangedWatcher.ts:133-148` calls `clearCwdEnvFiles()` before the new
    /// `CwdChanged` hooks write, over the same session directory.
    ///
    /// Resolves the config the same way [`read_session_environment`] does
    /// (explicit [`with_session_env_config`], else the process environment),
    /// and deliberately does NOT apply the native-Windows platform gate: the
    /// gate is on the read-back (`session_environment`), not on the truncation,
    /// and truncating a stale file on Windows is harmless. A set with no
    /// session id or no resolvable config home clears nothing, matching the
    /// read-back's "no id means no directory to scan" shape. Returns the count
    /// of files truncated; a file that is already empty is still counted (and
    /// still invalidates), which is the same conservative answer legacy's
    /// write-it-anyway loop gives.
    pub fn clear_cwd_env_files(&self) -> usize {
        let Some(session_id) = self.session_id.as_deref() else {
            return 0;
        };
        let Some(config) = self
            .session_env_config
            .clone()
            .or_else(SessionEnvConfig::current)
        else {
            return 0;
        };
        let cleared = clear_cwd_env_files_at(&config.config_home, session_id);
        // Only a truncation that actually removed content can stale the cache;
        // an empty batch leaves it alone, the same discipline the hook-run
        // invalidation uses (`run_result`).
        if cleared > 0 {
            self.invalidate_session_env_cache();
        }
        cleared
    }

    fn set_cached_session_env(&self, cache: CachedSessionEnv) {
        match self.session_env.lock() {
            Ok(mut guard) => *guard = cache,
            Err(poisoned) => *poisoned.into_inner() = cache,
        }
    }

    fn cached_session_env(&self) -> CachedSessionEnv {
        match self.session_env.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// The session-environment script the shell layer must inject into the next
    /// command — legacy `getSessionEnvironmentScript()`, cache included.
    ///
    /// On a cold cache this scans disk; on a warm one it answers from memory.
    /// Every hook run for an env-file event invalidates the cache before and
    /// after executing, matching `executeEnvHooks`
    /// (`src/utils/hooks.ts:4249-4252`), so content a hook just wrote is picked
    /// up by the very next shell command.
    ///
    /// `None` is legacy's `null`: no file contributed anything (or, on native
    /// Windows, the read-back is unsupported — see [`session_environment`]).
    /// Callers must treat `None` and "empty script" the same way: inject
    /// nothing.
    pub fn session_environment_script(&self) -> Option<SessionEnvironment> {
        if let Some(cached) = self.cached_session_env().loaded() {
            return (cached.script.is_some()).then_some(cached);
        }
        let loaded = self.read_session_environment();
        self.set_cached_session_env(match &loaded {
            env if env.script.is_some() => CachedSessionEnv::Loaded(loaded.clone()),
            _ => CachedSessionEnv::Empty,
        });
        loaded.script.is_some().then_some(loaded)
    }

    /// The files the last [`Self::session_environment_script`] load applied, in
    /// order. Empty when nothing was cached yet; a diagnostics surface calls the
    /// accessor first.
    pub fn session_environment_sources(&self) -> Vec<PathBuf> {
        self.cached_session_env()
            .loaded()
            .map(|env| env.sources)
            .unwrap_or_default()
    }

    /// Read-back without the cache, resolving this set's own session id and
    /// config. A set with no session id has no session directory to scan, so it
    /// reports an empty result — same shape as "session with no env files",
    /// which is why [`Self::session_environment_script`] is the accessor the
    /// shell layer should use. Honors the Windows platform gate.
    pub fn read_session_environment(&self) -> SessionEnvironment {
        let Some(session_id) = self.session_id.as_deref() else {
            return SessionEnvironment::default();
        };
        let config = self
            .session_env_config
            .clone()
            .or_else(|| SessionEnvConfig::current());
        read_session_environment_with(session_id, config.as_ref())
    }

    /// Override where/how the read-back resolves the session env directory, for
    /// an embedding host or a test with a temp config home.
    pub fn with_session_env_config(mut self, config: SessionEnvConfig) -> Self {
        self.session_env_config = Some(config);
        self
    }

    /// Install the HTTP hook policy allowlists, matching
    /// `allowedHttpHookUrls` / `httpHookAllowedEnvVars` in settings.
    pub fn with_http_hook_policy(
        mut self,
        allowed_urls: Option<Vec<String>>,
        allowed_env_vars: Option<Vec<String>>,
    ) -> Self {
        self.http_hook_allowed_urls = allowed_urls;
        self.http_hook_allowed_env_vars = allowed_env_vars;
        self
    }

    /// Install the HTTP hook policy in place.
    pub fn set_http_hook_policy(
        &mut self,
        allowed_urls: Option<Vec<String>>,
        allowed_env_vars: Option<Vec<String>>,
    ) {
        self.http_hook_allowed_urls = allowed_urls;
        self.http_hook_allowed_env_vars = allowed_env_vars;
    }

    pub fn http_hook_allowed_urls(&self) -> Option<&[String]> {
        self.http_hook_allowed_urls.as_deref()
    }

    pub fn http_hook_allowed_env_vars(&self) -> Option<&[String]> {
        self.http_hook_allowed_env_vars.as_deref()
    }

    pub fn with_command(mut self, event: HookEvent, command: HookCommand) -> Self {
        self.set_command(event, command);
        self
    }

    /// Install the model transport prompt hooks run through.
    pub fn with_prompt_hook_runner(mut self, runner: Arc<dyn PromptHookModelRunner>) -> Self {
        self.set_prompt_hook_runner(runner);
        self
    }

    pub fn set_prompt_hook_runner(&mut self, runner: Arc<dyn PromptHookModelRunner>) {
        self.prompt_runner = Some(runner);
        self.unsupported.retain(|hook| hook.kind != "prompt");
    }

    /// Install the multi-turn agent transport agent hooks run through.
    pub fn with_agent_hook_runner(mut self, runner: Arc<dyn AgentHookModelRunner>) -> Self {
        self.set_agent_hook_runner(runner);
        self
    }

    pub fn set_agent_hook_runner(&mut self, runner: Arc<dyn AgentHookModelRunner>) {
        self.agent_runner = Some(runner);
        self.unsupported.retain(|hook| hook.kind != "agent");
    }

    /// Install the host's registered `WorktreeCreate` callback — the in-process
    /// counterpart of legacy's `registerHookCallbacks`
    /// (`src/bootstrap/state.ts:1419-1434`). One slot, replaced whole.
    pub fn with_worktree_create_callback(mut self, callback: WorktreeCreateHookCallback) -> Self {
        self.set_worktree_create_callback(callback);
        self
    }

    pub fn set_worktree_create_callback(&mut self, callback: WorktreeCreateHookCallback) {
        self.worktree_create_callback = Some(callback);
    }

    pub fn worktree_create_callback(&self) -> Option<WorktreeCreateHookCallback> {
        self.worktree_create_callback.clone()
    }

    /// Install the host's registered `WorktreeRemove` callback, same source.
    pub fn with_worktree_remove_callback(mut self, callback: WorktreeRemoveHookCallback) -> Self {
        self.set_worktree_remove_callback(callback);
        self
    }

    pub fn set_worktree_remove_callback(&mut self, callback: WorktreeRemoveHookCallback) {
        self.worktree_remove_callback = Some(callback);
    }

    pub fn worktree_remove_callback(&self) -> Option<WorktreeRemoveHookCallback> {
        self.worktree_remove_callback.clone()
    }

    pub fn prompt_hook_runner(&self) -> Option<Arc<dyn PromptHookModelRunner>> {
        self.prompt_runner.clone()
    }

    pub fn agent_hook_runner(&self) -> Option<Arc<dyn AgentHookModelRunner>> {
        self.agent_runner.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.commands.values().all(Vec::is_empty)
    }

    /// Hook kinds whose model transport is not installed yet, for diagnostics.
    pub fn unsupported(&self) -> &[UnsupportedHook] {
        &self.unsupported
    }

    /// Whether a real watch service is running for this hook set.
    pub fn file_watch_active(&self) -> bool {
        match self.file_watch.lock() {
            Ok(slot) => slot.is_some(),
            Err(poisoned) => poisoned.into_inner().is_some(),
        }
    }

    /// Paths the live watch service is polling.
    pub fn watched_paths(&self) -> Vec<String> {
        match self.file_watch.lock() {
            Ok(slot) => slot
                .as_ref()
                .map(FileWatchService::watched_paths)
                .unwrap_or_default(),
            Err(poisoned) => poisoned
                .into_inner()
                .as_ref()
                .map(FileWatchService::watched_paths)
                .unwrap_or_default(),
        }
    }

    /// Start (or retarget) the file watcher from a hook's `watchPaths`, the
    /// caller of `startWatching`/`restartWatching` (`fileChangedWatcher.ts:67`,
    /// `:122-129`). The service runs `FileChanged` hooks for every event it
    /// observes (`handleFileEvent`, `:82-105`), matching on the file's basename
    /// through [`HookEvent::FileChanged`]'s match field.
    fn install_file_watch(&self, paths: &[String]) {
        let mut slot = match self.file_watch.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(service) = slot.as_ref() {
            service.set_paths(paths.to_vec());
            return;
        }
        // The callback owns a detached copy: its own watch slot is empty, so a
        // `FileChanged` hook that returns more paths cannot reach back into the
        // service that is running it (which would keep the service and its
        // thread alive through an `Arc` cycle).
        let mut runner = self.clone();
        runner.file_watch = Arc::new(Mutex::new(None));
        runner.watch_enabled = false;
        let live = Arc::downgrade(&self.file_watch);
        let handler = move |event: FileWatchEvent| {
            let payload = json!({"file_path": event.path, "event": event.kind.as_str()});
            let cancelled = AtomicBool::new(false);
            let context = HookContext {
                cancelled: &cancelled,
                timeout: TOOL_HOOK_EXECUTION_TIMEOUT,
            };
            let Ok(result) = runner.run_result(HookEvent::FileChanged, &payload, &context) else {
                return;
            };
            // `handleFileEvent` retargets the same watcher from a `FileChanged`
            // hook's `watchPaths` (`fileChangedWatcher.ts:88-91`).
            if result.watch_paths.is_empty() {
                return;
            }
            if let Some(slot) = live.upgrade() {
                if let Ok(slot) = slot.lock() {
                    if let Some(service) = slot.as_ref() {
                        service.set_paths(result.watch_paths);
                    }
                }
            }
        };
        *slot = Some(FileWatchService::start(
            paths.to_vec(),
            FILE_WATCH_POLL_INTERVAL,
            handler,
        ));
    }

    pub fn set_command(&mut self, event: HookEvent, command: HookCommand) {
        // The caller supplied the whole list, so any recorded session-tier
        // boundary describes a list that no longer exists.
        self.session_tier_start.remove(&event);
        self.commands.entry(event).or_default().clear();
        self.commands.entry(event).or_default().push(command);
    }

    /// Replace every command hook of `event` with `commands`.
    ///
    /// Like [`Self::set_command`], the caller owns the whole list, so a
    /// recorded session-tier boundary is forgotten: every supplied command is
    /// pre-registered.
    pub fn set_commands(&mut self, event: HookEvent, commands: Vec<HookCommand>) {
        self.session_tier_start.remove(&event);
        self.commands.insert(event, commands);
    }

    pub fn add_command(&mut self, event: HookEvent, command: HookCommand) {
        self.commands.entry(event).or_default().push(command);
    }

    /// Merge every hook from `other` into this set, preserving order.
    ///
    /// `other` was parsed without this set's runners, so its `unsupported`
    /// records describe a missing transport at PARSE time. A kind whose runner
    /// this set has installed is accepted, not unsupported
    /// (`src/utils/hooks.ts:4580-4594`: the registry keeps no such list once
    /// `execPromptHook`/`execAgentHook` are available), so those records are
    /// dropped here instead of being carried over.
    ///
    /// Registered worktree callbacks are deliberately NOT merged: they are
    /// installed on a runner by the host that owns them, never parsed from a
    /// hook set, so `other` cannot be their source.
    ///
    /// `other` is another settings-tier source, so its hooks join this set's
    /// pre-registered tier: at the recorded session-tier boundary when one
    /// exists, at the end otherwise. A caller therefore never ends up with a
    /// session hook ahead of a settings hook.
    pub fn extend(&mut self, other: &ProcessHooks) {
        for (event, commands) in &other.commands {
            let mut at = self.commands_before_registered(*event);
            for command in commands {
                self.commands
                    .entry(*event)
                    .or_default()
                    .insert(at, command.clone());
                at += 1;
            }
            if let Some(start) = self.session_tier_start.get_mut(event) {
                *start += commands.len();
            }
        }
        let carried = other
            .unsupported
            .iter()
            .filter(|hook| !self.kind_has_runner(&hook.kind))
            .cloned()
            .collect::<Vec<_>>();
        self.unsupported.extend(carried);
    }

    /// Assign provenance to definitions also present in `other`, using the same
    /// identity that execution-time deduplication uses. Extra occurrences in the
    /// merged set prove a cross-source collision, so their Trusted entries keep
    /// their provenance instead of being suppressed by the project duplicate.
    pub fn mark_commands_from(&mut self, other: &ProcessHooks, scope: HookTrustScope) {
        for (event, definitions) in &other.commands {
            let identities: Vec<String> = definitions.iter().map(command_identity).collect();
            if let Some(commands) = self.commands.get_mut(event) {
                let trusted_collisions: BTreeSet<String> = if scope == HookTrustScope::Project {
                    commands
                        .iter()
                        .filter(|command| command.trust_scope == HookTrustScope::Trusted)
                        .map(command_identity)
                        .filter(|identity| {
                            let merged_count = commands
                                .iter()
                                .filter(|command| command_identity(command) == *identity)
                                .count();
                            let project_count = definitions
                                .iter()
                                .filter(|command| command_identity(command) == *identity)
                                .count();
                            merged_count > project_count
                        })
                        .collect()
                } else {
                    BTreeSet::new()
                };
                for command in commands {
                    let identity = command_identity(command);
                    if identities.contains(&identity)
                        && !(command.trust_scope == HookTrustScope::Trusted
                            && trusted_collisions.contains(&identity))
                    {
                        command.trust_scope = scope;
                    }
                }
            }
        }
    }

    /// Restore definitions that occur in both trusted and project settings after
    /// settings-array coalescing. Full-definition matching avoids promoting a
    /// project-only variant that merely shares a command identity.
    pub fn restore_trusted_commands_from(&mut self, trusted: &ProcessHooks) {
        for (event, definitions) in &trusted.commands {
            if let Some(commands) = self.commands.get_mut(event) {
                for command in commands {
                    if definitions
                        .iter()
                        .any(|definition| command.same_definition(definition))
                    {
                        command.trust_scope = HookTrustScope::Trusted;
                    }
                }
            }
        }
    }

    /// Whether a model transport for `kind` is installed.
    fn kind_has_runner(&self, kind: &str) -> bool {
        match kind {
            "prompt" => self.prompt_runner.is_some(),
            "agent" => self.agent_runner.is_some(),
            _ => false,
        }
    }

    pub fn commands_for(&self, event: HookEvent) -> &[HookCommand] {
        self.commands.get(&event).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn has_child_tool_execution_hooks(&self) -> bool {
        [
            HookEvent::PreToolUse,
            HookEvent::PostToolUse,
            HookEvent::PostToolUseFailure,
        ]
        .into_iter()
        .any(|event| !self.commands_for(event).is_empty())
    }

    /// How many leading command hooks of `event` precede the registered tier —
    /// legacy's settings snapshot (`src/utils/hooks.ts:1513`).
    ///
    /// [`SessionHooks::apply_to`] records where it started appending
    /// legacy's per-session tier (`:1541-1545`), so a caller that must run the
    /// registered hooks between the two tiers can split the list:
    /// `commands_for(event)[..n]` is the settings/plugin tier and `[n..]` the
    /// session tier. The worktree arms are that caller, because legacy places an
    /// SDK callback between them (`:1519-1545`) while this port's session store
    /// appends into the same per-event list.
    ///
    /// `n == commands_for(event).len()` when the event has no session tier. That
    /// is the case for a runner a test or an embedding host assembled by hand,
    /// and it keeps the old behaviour there: every configured command precedes
    /// the registered callback.
    pub fn commands_before_registered(&self, event: HookEvent) -> usize {
        let configured = self.commands_for(event).len();
        self.session_tier_start
            .get(&event)
            .copied()
            .unwrap_or(configured)
            .min(configured)
    }

    /// Events that currently have at least one hook configured.
    pub fn configured_events(&self) -> Vec<HookEvent> {
        self.commands
            .iter()
            .filter(|(_, commands)| !commands.is_empty())
            .map(|(event, _)| *event)
            .collect()
    }

    /// Rewrite every configured hook in place. Plugin loading uses this to
    /// stamp the plugin root and expand `${CLAUDE_PLUGIN_ROOT}`.
    pub fn map_commands<F>(&mut self, mut map: F)
    where
        F: FnMut(HookEvent, &mut HookCommand),
    {
        for (event, commands) in &mut self.commands {
            for command in commands.iter_mut() {
                map(*event, command);
            }
        }
    }

    fn command(&self, event: HookEvent) -> Option<&HookCommand> {
        self.commands_for(event).first()
    }

    /// Whether a payload-write error is the benign closed-pipe race, NOT a failure.
    ///
    /// Both forms must be checked, because the platform is not uniform here: the
    /// measured Windows failure is `os error 232` (`ERROR_NO_DATA`, "the pipe is
    /// being closed") reported on `write_all`, and whether `std` maps that raw code
    /// to `ErrorKind::BrokenPipe` is a `sys` implementation detail this file cannot
    /// assert from its own source. Matching the raw codes alongside the kind means
    /// the parity fix cannot silently degrade to a no-op on Windows while every
    /// unit test still passes — the exact fail-open shape this project has already
    /// been bitten by on path handling.
    ///
    /// Windows codes: 109 `ERROR_BROKEN_PIPE`, 230 `ERROR_PIPE_LOCAL`,
    /// 231 `ERROR_PIPE_BUSY`, 232 `ERROR_NO_DATA` (the measured one),
    /// 233 `ERROR_PIPE_NOT_CONNECTED`. On unix the equivalent is `EPIPE` (32),
    /// covered by `ErrorKind::BrokenPipe` directly.
    fn payload_write_race_error(error: &std::io::Error) -> bool {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            return true;
        }
        matches!(error.raw_os_error(), Some(109 | 230 | 231 | 232 | 233))
    }

    /// Blocking messages produced by `asyncRewake` hooks since the last drain.
    pub fn drain_async_notifications(&self) -> Vec<String> {
        match self.notifications.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        }
    }

    fn push_async_notification(&self, message: String) {
        match self.notifications.lock() {
            Ok(mut queue) => queue.push(message),
            Err(poisoned) => poisoned.into_inner().push(message),
        }
    }

    fn reap_child(child: &mut Child, tree: &HookProcessTree, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            if Instant::now() >= deadline {
                kill_child_tree(child, tree);
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Run every matching hook for `event` and aggregate the results.
    pub fn run_result(
        &self,
        event: HookEvent,
        event_payload: &Value,
        context: &HookContext<'_>,
    ) -> Result<HookRunResult> {
        self.run_result_with_progress(event, event_payload, context, None)
    }

    /// [`Self::run_result`] plus legacy's 1s `hook_progress` polling
    /// (`hookEvents.ts:124-151`). The callback receives the live
    /// `(stdout, stderr, raw)` snapshot; dedup and framing belong to the
    /// caller, which owns the output transaction.
    pub fn run_result_with_progress(
        &self,
        event: HookEvent,
        event_payload: &Value,
        context: &HookContext<'_>,
        progress: Option<Arc<Mutex<Vec<(String, String, String)>>>>,
    ) -> Result<HookRunResult> {
        // Legacy's base input always carries `hook_event_name`
        // (`createBaseHookInput`, src/utils/hooks.ts:900-930). Normalise once
        // here so matching, command stdin and HTTP bodies all agree.
        let event_payload = with_hook_event_name(event, event_payload);
        // Legacy's base input always names the session directory
        // (`createBaseHookInput`, src/utils/hooks.ts:315-322); see
        // [`stamp_session_cwd`] for why the tool-hook documents need it filled.
        let event_payload = stamp_session_cwd(event_payload, self.session_cwd());
        let event_payload = &event_payload;
        let mut aggregate = HookRunResult::default();
        let configured = self.commands_for(event);
        if configured.is_empty() {
            return Ok(aggregate);
        }
        if context.cancelled.load(Ordering::Acquire) {
            return Err(hook_error(
                HookErrorKind::Cancelled,
                "hook execution cancelled",
            ));
        }
        // Legacy `onCwdChangedForHooks` (`src/utils/hooks/fileChangedWatcher.ts:147`)
        // clears the per-directory env files before `executeCwdChangedHooks`
        // (`:148`, `src/utils/hooks.ts:4260-4276`) runs the new hooks that write
        // them. The truncate + its cache invalidation stay paired inside
        // [`Self::clear_cwd_env_files`], so a stale `cwdchanged-hook-*` file
        // from the old directory cannot leak into the new one — and an env file
        // that the just-run hooks write is never truncated after the fact.
        if event == HookEvent::CwdChanged {
            self.clear_cwd_env_files();
        }
        for (index, command) in
            matching_commands(configured, event, event_payload, self.execution_policy)
                .into_iter()
                .enumerate()
        {
            if context.cancelled.load(Ordering::Acquire) {
                return Err(hook_error(
                    HookErrorKind::Cancelled,
                    "hook execution cancelled",
                ));
            }
            // Legacy computes `CLAUDE_ENV_FILE` per execution from the hook's
            // index in the matching list (hooks.ts:3085 `hookIndex`), so the
            // stamping belongs here rather than in the configuration.
            let prepared = self.prepare_env_file(command, event, index);
            let command = prepared.as_ref().unwrap_or(command);
            if command.run_async {
                self.spawn_background(command.clone(), event, event_payload.clone());
                aggregate.scheduled += 1;
                continue;
            }
            let mut result = match command.kind {
                HookKind::Prompt => {
                    self.execute_prompt_hook(command, event, event_payload, context)
                }
                HookKind::Agent => self.execute_agent_hook(command, event, event_payload, context),
                HookKind::Command | HookKind::Http => {
                    self.execute_command(command, event, event_payload, context, progress.clone())
                }
            }?;
            // A `once` hook is consumed only by a successful run, matching the
            // legacy `onHookSuccess` gate (`result.outcome === 'success'`,
            // src/utils/hooks.ts:2918-2921): a failing or blocking one-shot
            // stays registered and may fire again.
            if result.outcome == HookRunOutcome::Success {
                command.mark_fired();
            }
            // Each per-hook result reports the one hook it ran; `merge_hook_result`
            // sums them into the aggregate.
            result.executed = 1;
            merge_hook_result(&mut aggregate, result);
        }
        // Legacy invalidates the cached session environment after an env-hook
        // batch actually ran something (`src/utils/hooks.ts:4249-4252`:
        // `if (results.length > 0) invalidateSessionEnvCache()`), so the next
        // shell command re-reads what those hooks just wrote. An empty batch
        // leaves the cache alone — a hook-less session stays cached.
        if aggregate.executed > 0 && event.uses_env_file() {
            self.invalidate_session_env_cache();
        }
        // `fileChangedWatcher.ts:68-80`: the watcher is (re)started from the
        // `watchPaths` a hook returned. Until this call the paths were dropped
        // on the floor with the result, so no OS watcher ever existed.
        if self.watch_enabled && !aggregate.watch_paths.is_empty() {
            self.install_file_watch(&aggregate.watch_paths);
        }
        Ok(aggregate)
    }

    /// Run the configured `Notification` hooks for one notification.
    ///
    /// Legacy's `executeNotificationHooks` (`src/utils/hooks.ts:3570-3592`) is
    /// the outside-REPL entry point every notifier calls: it builds the
    /// `NotificationHookInput` document, selects hooks by matching the
    /// `notification_type` (`getMatchingHooks` → matcher), and runs them under
    /// the ordinary command-hook contract. Emission is fire-and-forget in
    /// legacy (`void executeNotificationHooks(...)`), so callers that only
    /// report a notification may ignore the result; an `Err` here means the
    /// batch could not run at all, never that the notification failed.
    ///
    /// The base is completed from this runner's session state
    /// ([`Self::session_base`]): legacy's `NotificationHookInput` comes from
    /// `createBaseHookInput`, so its `session_id`, `transcript_path` and `cwd`
    /// are the session's even when the notifier only had an id to hand.
    pub fn run_notification(
        &self,
        base: &HookBaseInput,
        message: &str,
        title: Option<&str>,
        notification_type: &str,
    ) -> Result<HookRunResult> {
        let payload =
            notification_input(&self.session_base(base), message, title, notification_type);
        let cancelled = AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: TOOL_HOOK_EXECUTION_TIMEOUT,
        };
        self.run_result(HookEvent::Notification, &payload, &context)
    }

    /// Run one prompt hook through the installed model runner.
    fn execute_prompt_hook(
        &self,
        command: &HookCommand,
        event: HookEvent,
        payload: &Value,
        context: &HookContext<'_>,
    ) -> Result<HookRunResult> {
        if context.cancelled.load(Ordering::Acquire) {
            return Err(hook_error(
                HookErrorKind::Cancelled,
                "hook execution cancelled",
            ));
        }
        let Some(runner) = self.prompt_runner.as_deref() else {
            return Ok(HookRunResult {
                outcome: HookRunOutcome::NonBlockingError,
                system_messages: vec![
                    "Error executing prompt hook: no model runner is installed".to_owned(),
                ],
                ..HookRunResult::default()
            });
        };
        let json_input = serde_json::to_string(payload).unwrap_or_default();
        Ok(execute_prompt_hook(
            runner,
            command.prompt.as_deref().unwrap_or_default(),
            event.as_str(),
            event,
            &json_input,
            command.model.as_deref(),
            Some(effective_timeout(command, context)),
            None,
            &[],
        ))
    }

    /// Run one agent hook through the installed multi-turn agent runner.
    fn execute_agent_hook(
        &self,
        command: &HookCommand,
        event: HookEvent,
        payload: &Value,
        context: &HookContext<'_>,
    ) -> Result<HookRunResult> {
        if context.cancelled.load(Ordering::Acquire) {
            return Err(hook_error(
                HookErrorKind::Cancelled,
                "hook execution cancelled",
            ));
        }
        let Some(runner) = self.agent_runner.as_deref() else {
            return Ok(HookRunResult {
                outcome: HookRunOutcome::NonBlockingError,
                system_messages: vec![
                    "Error executing agent hook: no model runner is installed".to_owned(),
                ],
                ..HookRunResult::default()
            });
        };
        let json_input = serde_json::to_string(payload).unwrap_or_default();
        let transcript_path = payload
            .get("transcript_path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(execute_agent_hook(
            runner,
            command.prompt.as_deref().unwrap_or_default(),
            event.as_str(),
            event,
            &json_input,
            command.model.as_deref(),
            Some(effective_timeout(command, context)),
            None,
            transcript_path,
        ))
    }

    /// Run an `async` / `asyncRewake` hook detached from the caller.
    ///
    /// **This is not legacy's async-hook registry, and the difference is load
    /// bearing.** Legacy has two distinct background paths
    /// (`src/utils/hooks.ts:184-265`, the function spanning `executeInBackground`):
    ///
    /// * `asyncRewake` — bypasses the registry, and on exit code 2 enqueues a
    ///   task notification. [`Self::push_async_notification`] reproduces that;
    /// * plain `async` — `registerPendingAsyncHook` (`hooks.ts:253`) files the
    ///   process in a module-global `pendingHooks` Map
    ///   (`AsyncHookRegistry.ts:28`). `checkForAsyncHookResponses` (`:113`)
    ///   later drains it, parses the hook's stdout into a
    ///   `SyncHookJSONOutput`, and `getAsyncHookResponseAttachments`
    ///   (`attachments.ts:3462`) turns each into an `async_hook_response`
    ///   attachment.
    ///
    /// Both paths exist here now:
    ///
    /// * `asyncRewake` — bypasses the registry, and on exit code 2 enqueues a
    ///   task notification;
    /// * plain `async` — registers a [`PendingAsyncHook`] before the worker
    ///   starts and completes it with the process's stdout/stderr/exit code, so
    ///   [`AsyncHookRegistry::check_for_responses`] can drain the
    ///   `SyncHookJSONOutput` payload legacy turns into an
    ///   `async_hook_response` attachment (`attachments.ts:3462`).
    ///
    /// The attachment producer lives in `attachments.rs` and is wired into the
    /// turn pipeline there (`get_async_hook_response_attachments`, called from
    /// `prompt_turn_attachments_with_state` when the caller installs this
    /// registry on the state). The remaining orchestrator step is that
    /// installation: `ask_rich` must set `PromptTurnState::async_hook_registry`
    /// from `registry.hooks.async_hook_registry()`.
    fn spawn_background(&self, command: HookCommand, event: HookEvent, event_payload: Value) {
        let notifications = Arc::clone(&self.notifications);
        let http_hook_allowed_urls = self.http_hook_allowed_urls.clone();
        let http_hook_allowed_env_vars = self.http_hook_allowed_env_vars.clone();
        let execution_policy = self.execution_policy;
        let session_id = self.session_id.clone();
        // A detached hook is still the same session's hook: the worker must
        // spawn in the same directory as the synchronous path
        // (`src/utils/hooks.ts:929-980`), so the cwd travels with the id.
        let session_cwd = self.session_cwd().map(Path::to_path_buf);
        // The detached run shares the parent's env cache so that what it writes
        // invalidates what the shell layer reads, matching
        // `AsyncHookRegistry.checkForNewResponses`
        // (`src/utils/hooks/AsyncHookRegistry.ts:257-262`).
        let session_env = Arc::clone(&self.session_env);
        let session_env_config = self.session_env_config.clone();
        let async_registry = Arc::clone(&self.async_registry);
        // Only plain `async` is filed in the registry; `asyncRewake` is the
        // other background path and deliberately bypasses it.
        let process_id = if command.async_rewake {
            None
        } else {
            let process_id = format!("async-hook-{}", crate::api::new_uuid());
            if let Ok(mut registry) = async_registry.lock() {
                registry.register(PendingAsyncHook {
                    process_id: process_id.clone(),
                    hook_id: format!("hook-{}", crate::api::new_uuid()),
                    hook_name: event.as_str().to_owned(),
                    hook_event: event.as_str().to_owned(),
                    tool_name: event_payload
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    plugin_id: command.source.clone(),
                    start_time_ms: now_millis(),
                    timeout_ms: DEFAULT_ASYNC_HOOK_TIMEOUT_MS,
                    command: command.command_text(),
                    response_attachment_sent: false,
                    status: AsyncHookStatus::Running,
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: None,
                });
            }
            Some(process_id)
        };
        thread::spawn(move || {
            let cancelled = AtomicBool::new(false);
            let context = HookContext {
                cancelled: &cancelled,
                timeout: Duration::ZERO,
            };
            let runner = ProcessHooks {
                commands: BTreeMap::new(),
                notifications: Arc::clone(&notifications),
                unsupported: Vec::new(),
                http_hook_allowed_urls: http_hook_allowed_urls.clone(),
                http_hook_allowed_env_vars: http_hook_allowed_env_vars.clone(),
                execution_policy,
                session_id: session_id.clone(),
                session_cwd: session_cwd.clone(),
                session_env,
                session_env_config,
                async_registry: Arc::clone(&async_registry),
                prompt_runner: None,
                agent_runner: None,
                file_watch: Arc::new(Mutex::new(None)),
                watch_enabled: true,
                // A detached `async` worktree hook is not a thing: both worktree
                // events run through `run_result`/`execute_command` only, so the
                // registered callbacks are not carried onto this worker.
                worktree_create_callback: None,
                worktree_remove_callback: None,
                session_tier_start: BTreeMap::new(),
            };
            match runner.execute_command(&command, event, &event_payload, &context, None) {
                Ok(result) => {
                    // File the plain-`async` result for the registry drain. The
                    // runner parses stdout as the hook conversation does, so
                    // `output` is the stdout text; stderr is only retained for
                    // blocking outcomes, which do not reach the registry path.
                    if let Some(process_id) = &process_id {
                        let stdout = result.output.clone().unwrap_or_default();
                        if let Ok(mut registry) = async_registry.lock() {
                            registry.complete(
                                process_id,
                                AsyncHookStatus::Completed,
                                &stdout,
                                "",
                                result.exit_code,
                            );
                        }
                    }
                    // A detached env-file hook that ran to completion has to
                    // invalidate the shared cache, or its writes are invisible
                    // until something else does (AsyncHookRegistry.ts:257-262).
                    if event.uses_env_file() {
                        runner.invalidate_session_env_cache();
                    }
                    // `once` is consumed by a successful detached run too.
                    if result.outcome == HookRunOutcome::Success {
                        command.mark_fired();
                    }
                    if command.async_rewake
                        && result.outcome == HookRunOutcome::Blocking
                        && let Some(blocking) = &result.blocking_error
                    {
                        runner.push_async_notification(format!(
                            "Stop hook blocking error from command \"{}\": {}",
                            blocking.command, blocking.blocking_error
                        ));
                    }
                }
                Err(error) => {
                    if let Some(process_id) = &process_id {
                        if let Ok(mut registry) = async_registry.lock() {
                            registry.kill(process_id);
                        }
                    }
                    runner.push_async_notification(format!(
                        "Hook {} failed to run: {error}",
                        command.command_text()
                    ));
                }
            }
        });
    }

    /// Clone a hook with its `CLAUDE_ENV_FILE` path stamped in, when the event
    /// receives env files, the hook is a bash hook, the caller did not already
    /// name a path, and a session id is installed. Mirrors `execCommandHook`
    /// (`src/utils/hooks.ts:917-926`): PowerShell hooks are skipped because a PS
    /// hook would write PS syntax that bash cannot parse.
    fn prepare_env_file(
        &self,
        command: &HookCommand,
        event: HookEvent,
        index: usize,
    ) -> Option<HookCommand> {
        if command.env_file.is_some()
            || !event.uses_env_file()
            || command.shell != HookShell::Bash
            || command.kind != HookKind::Command
        {
            return None;
        }
        let session_id = self.session_id.as_deref()?;
        let path = hook_env_file_path(session_id, event, index)?;
        let mut prepared = command.clone();
        prepared.env_file = Some(path);
        Some(prepared)
    }

    fn execute_command(
        &self,
        command: &HookCommand,
        event: HookEvent,
        event_payload: &Value,
        context: &HookContext<'_>,
        progress: Option<Arc<Mutex<Vec<(String, String, String)>>>>,
    ) -> Result<HookRunResult> {
        if command.http_url.is_some() {
            return self.execute_http(command, event, event_payload, context);
        }
        if command.program.trim().is_empty() {
            return Err(hook_error(HookErrorKind::Failed, "hook command is empty"));
        }
        if context.cancelled.load(Ordering::Acquire) {
            return Err(hook_error(
                HookErrorKind::Cancelled,
                "hook execution cancelled",
            ));
        }
        let timeout = effective_timeout(command, context);
        let mut process = Command::new(&command.program);
        process
            .args(&command.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Legacy spawns every hook with `cwd: safeCwd`, the SESSION cwd
        // (`src/utils/hooks.ts:929-980`), so a `process.chdir` cannot move a
        // hook out of the session. `CLAUDE_PROJECT_DIR` names the project root
        // the session resolved (`:813-816`, `:884`), which for a session that
        // never entered a worktree is the same directory. The process
        // directory is the fallback only — see [`Self::hook_working_dir`].
        if let Some(cwd) = self.hook_working_dir() {
            process.current_dir(&cwd).env("CLAUDE_PROJECT_DIR", &cwd);
        }
        // `HookCommand::cwd` is the plugin-root override: it wins for the
        // child's directory (with `CLAUDE_PLUGIN_ROOT`), while
        // `CLAUDE_PROJECT_DIR` keeps naming the session.
        if let Some(cwd) = &command.cwd {
            process.current_dir(cwd).env("CLAUDE_PLUGIN_ROOT", cwd);
        }
        scrub_hook_environment(&mut process);
        // `subprocessEnv()` (`src/utils/subprocessEnv.ts:84-88`) spreads the
        // upstreamproxy map into every child, and shell hooks are one of the
        // five spawn sites it names (`:8-11`). Applied here, before any
        // hook-specific `env` below, so an explicit entry still wins.
        for (key, value) in crate::upstream_proxy::get_upstream_proxy_env() {
            process.env(key, value);
        }
        // A bash hook writes env definitions into this file; the session
        // environment concatenates it into later bash commands. The event and
        // shell gates mirror `execCommandHook` exactly.
        if let Some(env_file) = &command.env_file
            && event.uses_env_file()
            && command.shell == HookShell::Bash
        {
            process.env("CLAUDE_ENV_FILE", env_file);
        }
        let tree = HookProcessTree::new();
        let mut child = tree.spawn(&mut process).map_err(|error| {
            hook_error(
                HookErrorKind::Failed,
                format!(
                    "Failed to run: could not start hook {}: {error}",
                    command.program
                ),
            )
        })?;
        let mut stdin = child.stdin.take().context("hook stdin was not captured")?;
        let input = serde_json::to_vec(event_payload)?;
        // A pipe writer may block when a hook never reads stdin. Keep the
        // supervising thread free to observe cancellation and deadlines.
        let (input_sender, input_receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = stdin.write_all(&input);
            drop(stdin);
            let _ = input_sender.send(result);
        });

        let stdout = child
            .stdout
            .take()
            .context("hook stdout was not captured")?;
        let stderr = child
            .stderr
            .take()
            .context("hook stderr was not captured")?;
        // The contract is based on the first JSON document, not on the process
        // exiting: a hook may write its decision and keep a child alive.
        let (line_sender, line_receiver) = mpsc::channel();
        let (done_sender, done_receiver) = mpsc::channel();
        let live = Arc::new(Mutex::new(LiveHookOutput::default()));
        let live_stdout = Arc::clone(&live);
        let live_stderr = Arc::clone(&live);
        let live_done = Arc::clone(&live);
        thread::spawn(move || {
            let stderr_handle = thread::spawn(move || {
                let mut stderr_reader = BufReader::new(stderr);
                let mut chunk = [0u8; HOOK_OUTPUT_READ_CHUNK_BYTES];
                loop {
                    match stderr_reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            let text = String::from_utf8_lossy(&chunk[..read]);
                            append_live(&live_stderr, HookOutputStream::Stderr, &text, read);
                        }
                        Err(_) => break,
                    }
                }
            });
            let mut reader = BufReader::new(stdout);
            let mut stdout_text = String::new();
            let mut first_line_sent = false;
            let mut read_error = None;
            let mut chunk = [0u8; HOOK_OUTPUT_READ_CHUNK_BYTES];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        let text = String::from_utf8_lossy(&chunk[..read]);
                        append_live(&live_stdout, HookOutputStream::Stdout, &text, read);
                        append_bounded(&mut stdout_text, &text, MAX_HOOK_STREAM_OUTPUT_BYTES);
                        if !first_line_sent && let Some(end) = stdout_text.find('\n') {
                            first_line_sent = true;
                            let _ = line_sender.send(Ok(stdout_text[..=end].to_owned()));
                        }
                    }
                    Err(error) => {
                        read_error = Some(error);
                        break;
                    }
                }
            }
            if let Some(error) = read_error {
                let _ = line_sender.send(Err(error));
            } else if !first_line_sent {
                // Deliver the first line at EOF too, including the empty
                // stdout case: a decision printed without a trailing newline
                // must reach the supervisor before exit processing.
                let _ = line_sender.send(Ok(stdout_text.clone()));
            }
            let stderr_text = match stderr_handle.join() {
                Ok(()) => live_done
                    .lock()
                    .map(|live| live.stderr.clone())
                    .unwrap_or_default(),
                Err(_) => String::new(),
            };
            let _ = done_sender.send((stdout_text, stderr_text));
        });

        let deadline = Instant::now() + timeout;
        let mut next_progress = Instant::now() + Duration::from_millis(1000);
        loop {
            if let Some(sink) = &progress
                && Instant::now() >= next_progress
            {
                let snapshot = live
                    .lock()
                    .ok()
                    .map(|live| (live.stdout.clone(), live.stderr.clone(), live.raw.clone()));
                if let Some(snapshot) = snapshot
                    && let Ok(mut frames) = sink.lock()
                    && frames.last().map(|frame| &frame.2) != Some(&snapshot.2)
                {
                    frames.push(snapshot);
                }
                // Fixed phase, like `setInterval` (`hookEvents.ts:147`).
                next_progress += Duration::from_millis(1000);
            }
            if context.cancelled.load(Ordering::Acquire) {
                Self::reap_child(&mut child, &tree, Duration::from_millis(100));
                return Err(hook_error(
                    HookErrorKind::Cancelled,
                    "hook execution cancelled",
                ));
            }
            if let Some(overflow) = live_output_overflow(&live) {
                Self::reap_child(&mut child, &tree, Duration::from_millis(100));
                return Err(hook_output_limit_error(command, overflow));
            }
            match line_receiver.try_recv() {
                Ok(Ok(line)) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && trimmed.starts_with('{') {
                        // A COMPLETE decision document on the first line still
                        // decides before the child exits. A first line that
                        // merely STARTS with `{` is NOT an error: legacy parses
                        // the whole stdout after exit, where a `JSON.parse`
                        // throw is plain text with no validation error
                        // (`parseHookOutput`, src/utils/hooks.ts:447-450), and
                        // the caller then takes the `status === 0` success
                        // branch. Falling through lets the exit branch decide.
                        if let Ok(json) = serde_json::from_str::<Value>(trimmed) {
                            // A parsed-but-rejected document does not block
                            // either; legacy turns it into a
                            // `hook_non_blocking_error` (:2504-2531, :2698-2728).
                            let document = match outcome_from_json(&json, command, event) {
                                Ok(result) => result,
                                Err(error) => schema_rejection_result(&error.to_string()),
                            };
                            // A decision document completes the hook. Wait
                            // briefly for the writer to exit so the frame can
                            // carry the real `exit_code` (legacy emits
                            // `hook_response` after the process closes), then
                            // reap it as before without blocking the tool loop.
                            let deadline = Instant::now() + Duration::from_millis(500);
                            let mut exit_code = None;
                            while Instant::now() < deadline {
                                if let Some(overflow) = live_output_overflow(&live) {
                                    Self::reap_child(&mut child, &tree, Duration::from_millis(100));
                                    return Err(hook_output_limit_error(command, overflow));
                                }
                                match child.try_wait() {
                                    Ok(Some(status)) => {
                                        exit_code = status.code();
                                        break;
                                    }
                                    Ok(None) => thread::sleep(Duration::from_millis(5)),
                                    Err(_) => break,
                                }
                            }
                            Self::reap_child(&mut child, &tree, Duration::ZERO);
                            // The reader threads keep draining after the
                            // decision line; take their snapshot so the frame
                            // carries the bytes written before the return
                            // (`hookEvents.ts:153-177` reports `result.stdout`
                            // / `result.stderr`). Legacy waits for both streams
                            // to close before resolving, so a short fixed grace
                            // is enough here.
                            let (stdout_text, stderr_text) = done_receiver
                                .recv_timeout(Duration::from_millis(500))
                                .unwrap_or_default();
                            if let Some(overflow) = live_output_overflow(&live) {
                                return Err(hook_output_limit_error(command, overflow));
                            }
                            return Ok(HookRunResult {
                                exit_code,
                                stdout: Some(stdout_text.clone()),
                                raw_output: Some(format!("{stdout_text}{stderr_text}")),
                                stderr: (!stderr_text.trim().is_empty()).then_some(stderr_text),
                                ..document
                            });
                        }
                    }
                }
                Ok(Err(read_error)) => {
                    Self::reap_child(&mut child, &tree, Duration::ZERO);
                    return Err(hook_error(
                        HookErrorKind::Failed,
                        format!("hook stdout read failed: {read_error}"),
                    ));
                }
                Err(mpsc::TryRecvError::Empty) => {}
                // The reader only closes after the first line has been
                // delivered (or after a read error was reported), so a closed
                // channel means "no more lines", not a failure. The exit-code
                // branch below still decides the outcome.
                Err(mpsc::TryRecvError::Disconnected) => {}
            }

            let child_status = match child.try_wait() {
                Ok(status) => status,
                Err(error) => {
                    kill_child_tree(&mut child, &tree);
                    return Err(error).context("hook wait failed");
                }
            };
            if let Some(status) = child_status {
                // Observe the writer's result with a BOUNDED WAIT rather than a
                // single `try_recv`. Once the child has exited, its read end is
                // closed, so a parked `write_all` must complete or fail shortly:
                // waiting is what makes the outcome deterministic. `try_recv`
                // observed the error only when the writer happened to have
                // reported it first, which is why the same bug surfaced as a
                // load-dependent suite flake (red inside the full-target run,
                // green alone) instead of a consistent red. Legacy's execa is
                // also wait-based here: `wait-stream.js` awaits the input
                // streams as part of exit collection and ignores EPIPEs on
                // writable ("those can happen normally"), leaving the EXIT CODE
                // to decide. The bound keeps a wedged writer from holding the
                // caller past the child's death; a timeout means "no reported
                // error", the same answer the old `try_recv` gave in that case.
                let write_result =
                    match input_receiver.recv_timeout(std::time::Duration::from_secs(2)) {
                        Ok(result) => Some(result),
                        Err(mpsc::RecvTimeoutError::Timeout)
                        | Err(mpsc::RecvTimeoutError::Disconnected) => None,
                    };
                if let Some(Err(write_error)) = write_result {
                    if !Self::payload_write_race_error(&write_error) {
                        return Err(hook_error(
                            HookErrorKind::Failed,
                            format!("hook payload write failed: {write_error}"),
                        ));
                    }
                }
                // The child has exited, so its write ends are closed and the
                // reader observes EOF momentarily. Wait for the reader to
                // REPORT that instead of sampling a fixed slice. The old fixed
                // 500 ms was a load-dependent flake: on a busy box the reader
                // thread had not finished its `read_to_string` yet,
                // `unwrap_or_default()` handed the exit branch an EMPTY stdout,
                // and a document followed by exit 0 was decided as plain text
                // (measured: red inside the full `--all-targets` run, green
                // alone). Legacy's execa awaits the streams as part of exit
                // collection.
                //
                // The bound is a FIXED grace, not the hook deadline: a hook that
                // leaves a grandchild holding the pipe never reaches EOF, and
                // waiting out a 600 s default there would hang the caller. Two
                // seconds covers reader scheduling on a loaded box while staying
                // the same order as the write-side wait above.
                let (stdout_text, stderr_text) = done_receiver
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap_or_default();
                if let Some(overflow) = live_output_overflow(&live) {
                    return Err(hook_output_limit_error(command, overflow));
                }
                return exit_code_result(command, event, &stdout_text, &stderr_text, status.code());
            }
            if Instant::now() >= deadline {
                Self::reap_child(&mut child, &tree, Duration::from_millis(100));
                return Err(hook_error(
                    HookErrorKind::Timeout,
                    format!("hook {} timed out", command.command_text()),
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn execute_http(
        &self,
        command: &HookCommand,
        event: HookEvent,
        event_payload: &Value,
        context: &HookContext<'_>,
    ) -> Result<HookRunResult> {
        let url = command
            .http_url
            .as_deref()
            .context("HTTP hook URL is missing")?;
        // Legacy reports every one of these as a non-blocking error, never as a
        // fatal one: `execHttpHook` returns `{ ok: false, error }` for a bad URL,
        // a connection failure or a non-2xx status, and `executeHooks` yields
        // `hook_non_blocking_error` for it (`src/utils/hooks.ts:2334-2360`).
        // Returning `Err` here made `rust/main.rs:8726-8729` fail the tool call.
        let parsed = match reqwest::Url::parse(url) {
            Ok(parsed) => parsed,
            Err(_) => return Ok(non_blocking_http_error("Invalid URL")),
        };
        if !matches!(parsed.scheme(), "http" | "https") || !parsed.username().is_empty() {
            return Ok(non_blocking_http_error(&format!(
                "Protocol \"{}:\" not supported. Expected \"http:\" or \"https:\"",
                parsed.scheme()
            )));
        }
        // Policy allowlist is enforced before any I/O, matching `execHttpHook`.
        if !http_hook_url_allowed(url, self.http_hook_allowed_urls.as_deref()) {
            return Ok(non_blocking_http_error(&format!(
                "HTTP hook blocked: {url} does not match any pattern in allowedHttpHookUrls"
            )));
        }
        if context.cancelled.load(Ordering::Acquire) {
            return Err(hook_error(
                HookErrorKind::Cancelled,
                "hook execution cancelled",
            ));
        }
        let timeout = effective_timeout(command, context);
        let url = url.to_owned();
        // Header values interpolate only the hook's allowlisted env vars,
        // intersected with the policy allowlist, then CR/LF/NUL are stripped.
        let allowed_env_vars = effective_http_hook_env_vars(
            &command
                .http_allowed_env_vars
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            self.http_hook_allowed_env_vars.as_deref(),
        );
        let headers: BTreeMap<String, String> = command
            .http_headers
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    interpolate_http_header_env_vars(value, &allowed_env_vars),
                )
            })
            .collect();
        let body = event_payload.clone();
        let command_text = command.command_text();
        let url_for_message = url.clone();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            // Everything in here is legacy's `{ ok: false, error }` arm
            // (`execHttpHook`), which `executeHooks` turns into a
            // `hook_non_blocking_error` (`src/utils/hooks.ts:2334-2360`), so the
            // worker reports a RESULT rather than an error. Measured against a
            // real legacy process: a refused connection, an invalid URL, a
            // non-2xx status and a non-JSON body all yield
            // `hook_non_blocking_error` and the tool call proceeds.
            let result = (|| -> Result<HookRunResult> {
                // The SSRF guard validates the address the socket connects to,
                // so a project-configured hook cannot reach cloud metadata or
                // internal infrastructure. Loopback stays allowed. A blocked
                // address is a lookup failure for legacy's axios `lookup`
                // callback, which surfaces as `{ ok: false, error }` — the
                // request is still never made.
                let Some(host) = parsed.host_str().map(str::to_owned) else {
                    return Ok(non_blocking_http_error(&format!(
                        "HTTP hook URL has no host: {url_for_message}"
                    )));
                };
                let address = match resolve_ssrf_guarded(&host) {
                    Ok(address) => address,
                    Err(error) => return Ok(non_blocking_http_error(&error.to_string())),
                };
                // Only the configured URL passed the allowlist and SSRF guard.
                // Following a redirect would open a second destination without
                // validating or pinning its address (and 307/308 can forward the
                // hook payload and headers). Surface 3xx as an HTTP hook error.
                let mut builder = reqwest::blocking::Client::builder()
                    .timeout(timeout)
                    .redirect(reqwest::redirect::Policy::none());
                // Pin the validated address so there is no rebinding window.
                builder = builder.resolve(&host, (address, 0).into());
                let client = match builder.build() {
                    Ok(client) => client,
                    Err(error) => {
                        return Ok(non_blocking_http_error(&format!(
                            "could not create HTTP hook client: {error}"
                        )));
                    }
                };
                let mut request = client.post(url).json(&body);
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                let response = match request.send() {
                    Ok(response) => response,
                    Err(error) => return Ok(non_blocking_http_error(&error.to_string())),
                };
                let bytes = match read_http_hook_response(response, &url_for_message) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        return Ok(non_blocking_http_error(&error.to_string()));
                    }
                };
                let text = String::from_utf8_lossy(&bytes).into_owned();
                // HTTP hooks must answer with JSON; an empty body is an empty
                // JSON object, matching `parseHttpHookOutput`.
                if text.trim().is_empty() {
                    return Ok(HookRunResult::default());
                }
                if !text.trim_start().starts_with('{') {
                    return Ok(non_blocking_http_error(&format!(
                        "JSON validation failed: HTTP hook must return JSON, but got non-JSON response body: {}",
                        truncate_for_message(&text)
                    )));
                }
                let value: Value = match serde_json::from_str(text.trim()) {
                    Ok(value) => value,
                    Err(error) => {
                        return Ok(non_blocking_http_error(&format!(
                            "JSON validation failed: HTTP hook must return valid JSON, but parsing failed: {error}"
                        )));
                    }
                };
                Ok(
                    match outcome_from_json_value(&value, &command_text, event) {
                        Ok(result) => result,
                        Err(error) => schema_rejection_result(&error.to_string()),
                    },
                )
            })();
            let _ = sender.send(result);
        });
        let deadline = Instant::now() + timeout;
        loop {
            if context.cancelled.load(Ordering::Acquire) {
                return Err(hook_error(
                    HookErrorKind::Cancelled,
                    "hook execution cancelled",
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(hook_error(HookErrorKind::Timeout, "HTTP hook timed out"));
            }
            match receiver.recv_timeout(remaining.min(Duration::from_millis(25))) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(hook_error(
                        HookErrorKind::Failed,
                        "HTTP hook worker stopped",
                    ));
                }
            }
        }
    }
}

/// Reject failed responses without consuming their body, and cap successful
/// responses while reading so a missing or misleading Content-Length cannot
/// make the hook allocate an unbounded buffer.
fn read_http_hook_response(response: reqwest::blocking::Response, url: &str) -> Result<Vec<u8>> {
    let status = response.status();
    if !status.is_success() {
        bail!("HTTP {} from {url}", status.as_u16());
    }
    let limit = MAX_HOOK_STREAM_OUTPUT_BYTES as u64;
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        bail!("HTTP hook response exceeds 1 MiB");
    }
    let mut bytes = Vec::new();
    response
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .context("HTTP hook response read failed")?;
    if bytes.len() as u64 > limit {
        bail!("HTTP hook response exceeds 1 MiB");
    }
    Ok(bytes)
}

fn effective_timeout(command: &HookCommand, context: &HookContext<'_>) -> Duration {
    if context.timeout.is_zero() {
        command.timeout
    } else {
        context.timeout.min(command.timeout)
    }
}

/// Model and provider credentials are never needed by a shell hook. Project
/// settings and third-party plugins both contribute hooks, so inheriting these
/// values hands repository-controlled code a credential it was never granted.
fn scrub_hook_environment(command: &mut Command) {
    use crate::lifecycle::windows_process::subprocess_env::{self, SubprocessEnvMode};
    match subprocess_env::current_subprocess_env_policy().mode {
        SubprocessEnvMode::Compatibility => {
            crate::security::scrub_command_credential_env(command);
        }
        SubprocessEnvMode::StrictAutomation => {
            subprocess_env::apply_hook_environment(command);
        }
    }
}

/// Kill a hook's whole process tree. On Windows the job object is the primary
/// mechanism: it reclaims descendants even when they detach from the shell.
/// `taskkill /T /F` remains the fallback when job creation/assignment was not
/// available, and a direct `Child::kill` is the portable last resort.
fn kill_child_tree(child: &mut Child, tree: &HookProcessTree) {
    #[cfg(windows)]
    {
        if tree.terminate() {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let taskkill = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .map(|root| root.join("System32").join("taskkill.exe"))
            .filter(|path| path.is_file())
            .unwrap_or_else(|| PathBuf::from("taskkill.exe"));
        let _ = Command::new(taskkill)
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = tree;
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn truncate_for_message(text: &str) -> String {
    if text.chars().count() <= 200 {
        return text.to_owned();
    }
    let truncated: String = text.chars().take(200).collect();
    format!("{truncated}\u{2026}")
}

/// The result legacy produces for a hook whose stdout IS JSON but fails the
/// output schema (`validateHookJson` at `src/utils/hooks.ts:382-397`).
///
/// It is a **non-blocking error**, not a failure: `executeHooks` yields
/// `hook_non_blocking_error` with `outcome: 'non_blocking_error'`
/// (`src/utils/hooks.ts:2504-2531`), and that outcome never blocks a tool call
/// (`src/services/tools/toolHooks.ts:473-497` only denies on `blockingError`).
/// `src/utils/messages.ts:4262` normalises the attachment to `[]` for the model.
///
/// This is deliberately NOT the same arm as malformed JSON: there the parse
/// throw is caught (`:447-450`) and the hook takes the exit-code path, which for
/// exit 0 is a plain success carrying the stdout as content.
fn schema_rejection_result(message: &str) -> HookRunResult {
    HookRunResult {
        outcome: HookRunOutcome::NonBlockingError,
        system_messages: vec![format!("JSON validation failed: {message}")],
        ..HookRunResult::default()
    }
}

/// A failed HTTP hook, in legacy's non-blocking shape.
///
/// `execHttpHook` never throws for an operational failure — it returns
/// `{ ok: false, error }` (`src/utils/hooks/execHttpHook.ts:130-140`, `:232-243`)
/// and `executeHooks` yields `hook_non_blocking_error` for it
/// (`src/utils/hooks.ts:2334-2360`). That outcome does not block a tool call;
/// `src/utils/messages.ts:4262` normalises the attachment to `[]`.
fn non_blocking_http_error(message: &str) -> HookRunResult {
    HookRunResult {
        outcome: HookRunOutcome::NonBlockingError,
        system_messages: vec![message.to_owned()],
        ..HookRunResult::default()
    }
}

/// Exit-code contract from `executeHooks` (`src/utils/hooks.ts:2499-2697`).
///
/// The order matters and is not the order the exit code suggests: legacy parses
/// and validates stdout FIRST, exactly as `parseHookOutput` (`:399-451`) then
/// the `validationError` / `json` / plain-text ladder does. Measured with a real
/// child on 2026-10-28:
///
/// | stdout | exit | legacy outcome |
/// | --- | --- | --- |
/// | `{}` / `{"decision":"approve"}` | 2 or 3 | success — the document wins |
/// | `{"decision":"nope"}` (schema-invalid) | 2 | `hook_non_blocking_error` |
/// | `{build starting` (malformed) | 0 | `hook_success`, content = stdout |
/// | `{oops` (malformed) | 2 | blocking, reason = stderr |
/// | plain text | 0 | `hook_success`, content = stdout |
/// | plain text | 2 | blocking, reason = stderr |
/// | plain text | other | `hook_non_blocking_error` |
fn exit_code_result(
    command: &HookCommand,
    event: HookEvent,
    stdout: &str,
    stderr: &str,
    status: Option<i32>,
) -> Result<HookRunResult> {
    let command_text = command.command_text();
    // Legacy's frame carries `stderr` verbatim (`src/cli/print.ts:660`);
    // whitespace-only stderr is still "empty" for the frame's purposes.
    let captured_stderr = (!stderr.trim().is_empty()).then(|| stderr.to_owned());
    // Frame fields: `stdout` is verbatim and `raw_output` is the interleaving
    // legacy's `output` variable carries (`src/cli/print.ts:657-660`).
    let captured_stdout = Some(stdout.to_owned());
    let captured_raw_output = Some(format!("{stdout}{stderr}"));
    // `parseHookOutput` trims once and branches on the first character. Only a
    // document that BOTH starts with `{` and parses is a decision document; a
    // parse failure is caught and treated as plain text.
    let trimmed = stdout.trim();
    if trimmed.starts_with('{')
        && let Ok(value) = serde_json::from_str::<Value>(trimmed)
    {
        let document = match outcome_from_json_value(&value, &command_text, event) {
            Ok(result) => result,
            Err(error) => schema_rejection_result(&error.to_string()),
        };
        return Ok(HookRunResult {
            exit_code: status,
            stdout: captured_stdout,
            raw_output: captured_raw_output,
            stderr: captured_stderr,
            ..document
        });
    }
    match status {
        Some(0) => Ok(HookRunResult {
            output: if stdout.trim().is_empty() {
                None
            } else {
                Some(stdout.to_owned())
            },
            exit_code: status,
            stdout: captured_stdout.clone(),
            raw_output: captured_raw_output.clone(),
            stderr: captured_stderr.clone(),
            ..HookRunResult::default()
        }),
        Some(2) => Ok(HookRunResult {
            outcome: HookRunOutcome::Blocking,
            blocking_error: Some(HookBlockingError {
                blocking_error: format!(
                    "[{command_text}]: {}",
                    // `${result.stderr || '…'}` (`src/utils/hooks.ts:2661`) is JS
                    // truthiness: only an empty string falls back, whitespace is
                    // kept as the reason.
                    if stderr.is_empty() {
                        "No stderr output".to_owned()
                    } else {
                        stderr.to_owned()
                    }
                ),
                command: command_text,
            }),
            exit_code: status,
            stdout: captured_stdout.clone(),
            raw_output: captured_raw_output.clone(),
            stderr: captured_stderr.clone(),
            ..HookRunResult::default()
        }),
        other => {
            let code = other.map_or_else(|| "signal".to_owned(), |code| code.to_string());
            Ok(HookRunResult {
                outcome: HookRunOutcome::NonBlockingError,
                exit_code: other,
                stdout: captured_stdout,
                raw_output: captured_raw_output,
                stderr: captured_stderr,
                system_messages: vec![format!(
                    "Failed with non-blocking status code: {} (exit {code})",
                    if stderr.trim().is_empty() {
                        "No stderr output".to_owned()
                    } else {
                        stderr.trim().to_owned()
                    }
                )],
                ..HookRunResult::default()
            })
        }
    }
}

fn outcome_from_json(
    value: &Value,
    command: &HookCommand,
    event: HookEvent,
) -> Result<HookRunResult> {
    outcome_from_json_value(value, &command.command_text(), event)
}

/// Interpret one JSON hook decision document, mirroring
/// `processHookJSONOutput`.
///
/// The legacy schema accepts `decision` values `approve` and `block`. This
/// implementation additionally accepts the `modify` and `diagnostic`
/// extensions the Rust tool loop already emits, so a hook can rewrite tool
/// input or surface a message without a permission decision. Any other value
/// is rejected with the legacy error text.
pub fn outcome_from_json_value(
    value: &Value,
    command_text: &str,
    event: HookEvent,
) -> Result<HookRunResult> {
    // `{"async": true}` marks a fire-and-forget response.
    if value.get("async").and_then(Value::as_bool) == Some(true) {
        return Ok(HookRunResult {
            output: Some(serde_json::to_string(value).unwrap_or_default()),
            ..HookRunResult::default()
        });
    }
    let mut result = HookRunResult::default();
    if value.get("continue").and_then(Value::as_bool) == Some(false) {
        result.prevent_continuation = true;
        if let Some(reason) = value.get("stopReason").and_then(Value::as_str) {
            result.stop_reason = Some(reason.to_owned());
        }
    }
    if let Some(system_message) = value.get("systemMessage").and_then(Value::as_str) {
        result.system_messages.push(system_message.to_owned());
    }
    if let Some(decision) = value.get("decision").and_then(Value::as_str) {
        match decision {
            // `allow`/`deny` are Rust tool-loop extensions alongside the
            // legacy `approve`/`block` pair.
            "approve" | "allow" => result.permission_behavior = Some(PermissionBehavior::Allow),
            "block" | "deny" => {
                result.outcome = HookRunOutcome::Blocking;
                result.permission_behavior = Some(PermissionBehavior::Deny);
                result.blocking_error = Some(HookBlockingError {
                    blocking_error: value
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("Blocked by hook")
                        .to_owned(),
                    command: command_text.to_owned(),
                });
            }
            // Rust tool-loop extension: rewrite tool input.
            "modify" => {
                result.updated_input = value
                    .get("payload")
                    .or_else(|| value.get("updatedInput"))
                    .cloned();
            }
            // Rust tool-loop extension: surface a message without deciding.
            "diagnostic" => {
                result.outcome = HookRunOutcome::NonBlockingError;
                result.system_messages.push(
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("hook diagnostic")
                        .to_owned(),
                );
            }
            other => {
                bail!("Unknown hook decision type: {other}. Valid types are: approve, block");
            }
        }
    }

    let specific = value.get("hookSpecificOutput");
    if let Some(specific) = specific {
        let expected = specific.get("hookEventName").and_then(Value::as_str);
        if let Some(expected) = expected
            && expected != event.as_str()
        {
            bail!(
                "Hook returned incorrect event name: expected '{}' but got '{expected}'. Full stdout: {}",
                event.as_str(),
                value
            );
        }
        let additional_context = specific.get("additionalContext").and_then(Value::as_str);
        match expected.unwrap_or_default() {
            "PreToolUse" => {
                if let Some(decision) = specific.get("permissionDecision").and_then(Value::as_str) {
                    match decision {
                        "allow" => result.permission_behavior = Some(PermissionBehavior::Allow),
                        "deny" => {
                            result.permission_behavior = Some(PermissionBehavior::Deny);
                            result.outcome = HookRunOutcome::Blocking;
                            result.blocking_error = Some(HookBlockingError {
                                blocking_error: specific
                                    .get("permissionDecisionReason")
                                    .and_then(Value::as_str)
                                    .or_else(|| value.get("reason").and_then(Value::as_str))
                                    .unwrap_or("Blocked by hook")
                                    .to_owned(),
                                command: command_text.to_owned(),
                            });
                        }
                        "ask" => result.permission_behavior = Some(PermissionBehavior::Ask),
                        other => bail!(
                            "Unknown hook permissionDecision type: {other}. Valid types are: allow, deny, ask"
                        ),
                    }
                }
                result.permission_decision_reason = specific
                    .get("permissionDecisionReason")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        value
                            .get("reason")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    });
                if let Some(input) = specific.get("updatedInput") {
                    result.updated_input = Some(input.clone());
                }
                if let Some(context) = additional_context {
                    result.additional_contexts.push(context.to_owned());
                }
            }
            "UserPromptSubmit" | "Setup" | "SubagentStart" | "PostToolUseFailure" => {
                if let Some(context) = additional_context {
                    result.additional_contexts.push(context.to_owned());
                }
            }
            "SessionStart" => {
                if let Some(context) = additional_context {
                    result.additional_contexts.push(context.to_owned());
                }
                if let Some(message) = specific.get("initialUserMessage").and_then(Value::as_str) {
                    result.initial_user_message = Some(message.to_owned());
                }
                if let Some(paths) = specific.get("watchPaths").and_then(Value::as_array) {
                    result.watch_paths = paths
                        .iter()
                        .filter_map(|path| path.as_str().map(str::to_owned))
                        .collect();
                }
            }
            "PostToolUse" => {
                if let Some(context) = additional_context {
                    result.additional_contexts.push(context.to_owned());
                }
                if let Some(output) = specific.get("updatedMCPToolOutput") {
                    result.updated_mcp_tool_output = Some(output.clone());
                }
            }
            "PermissionDenied" => {
                result.retry = specific
                    .get("retry")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
            "PermissionRequest" => {
                if let Some(decision) = specific.get("decision") {
                    let behavior = decision.get("behavior").and_then(Value::as_str);
                    match behavior {
                        Some("allow") => {
                            result.permission_behavior = Some(PermissionBehavior::Allow);
                            if let Some(input) = decision.get("updatedInput") {
                                result.updated_input = Some(input.clone());
                            }
                        }
                        Some("deny") => {
                            result.permission_behavior = Some(PermissionBehavior::Deny);
                            result.outcome = HookRunOutcome::Blocking;
                            result.blocking_error = Some(HookBlockingError {
                                blocking_error: decision
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .or_else(|| value.get("reason").and_then(Value::as_str))
                                    .unwrap_or("Blocked by hook")
                                    .to_owned(),
                                command: command_text.to_owned(),
                            });
                        }
                        other => bail!("Unknown PermissionRequest behavior: {other:?}"),
                    }
                }
            }
            "Elicitation" | "ElicitationResult" => {
                if let Some(action) = specific.get("action").and_then(Value::as_str) {
                    if !matches!(action, "accept" | "decline" | "cancel") {
                        bail!(
                            "Unknown elicitation action: {action}. Valid actions are: accept, decline, cancel"
                        );
                    }
                    result.elicitation_response = Some(action.to_owned());
                    result.elicitation_content = specific.get("content").cloned();
                    if action == "decline" {
                        result.outcome = HookRunOutcome::Blocking;
                        result.blocking_error = Some(HookBlockingError {
                            blocking_error: value
                                .get("reason")
                                .and_then(Value::as_str)
                                .unwrap_or(if expected == Some("Elicitation") {
                                    "Elicitation denied by hook"
                                } else {
                                    "Elicitation result blocked by hook"
                                })
                                .to_owned(),
                            command: command_text.to_owned(),
                        });
                    }
                }
            }
            "CwdChanged" | "FileChanged" => {
                if let Some(paths) = specific.get("watchPaths").and_then(Value::as_array) {
                    result.watch_paths = paths
                        .iter()
                        .filter_map(|path| path.as_str().map(str::to_owned))
                        .collect();
                }
            }
            "WorktreeCreate" => {
                if specific
                    .get("worktreePath")
                    .and_then(Value::as_str)
                    .is_none()
                {
                    bail!("WorktreeCreate hook output requires worktreePath");
                }
            }
            _ => {}
        }
    }
    if result.outcome == HookRunOutcome::Success
        && result.blocking_error.is_none()
        && result.permission_behavior == Some(PermissionBehavior::Deny)
    {
        result.outcome = HookRunOutcome::Blocking;
    }
    Ok(result)
}

/// Merge one hook's result into the aggregate, mirroring the precedence rules
/// in `executeHooks`: permission behavior is `deny > ask > allow`, the first
/// blocking error wins, contexts accumulate, and `updatedInput` is only applied
/// by hooks that allowed, asked, or made no permission decision at all.
pub fn merge_hook_result(aggregate: &mut HookRunResult, result: HookRunResult) {
    aggregate.executed += result.executed;
    aggregate.scheduled += result.scheduled;
    // The aggregate is one batch; the last hook that supplied a code wins, the
    // same way `output` and `stop_reason` do below.
    if result.exit_code.is_some() {
        aggregate.exit_code = result.exit_code;
    }
    if result.prevent_continuation {
        aggregate.prevent_continuation = true;
    }
    if result.stop_reason.is_some() {
        aggregate.stop_reason = result.stop_reason;
    }
    aggregate
        .additional_contexts
        .extend(result.additional_contexts);
    aggregate.system_messages.extend(result.system_messages);
    if result.initial_user_message.is_some() {
        aggregate.initial_user_message = result.initial_user_message;
    }
    if !result.watch_paths.is_empty() {
        aggregate.watch_paths = result.watch_paths;
    }
    if result.updated_mcp_tool_output.is_some() {
        aggregate.updated_mcp_tool_output = result.updated_mcp_tool_output;
    }
    if result.retry {
        aggregate.retry = true;
    }
    if result.output.is_some() {
        aggregate.output = result.output;
    }
    // The frame fields travel with the per-hook result; dropping them here
    // reintroduced the empty `stdout` the early-return drain just fixed.
    if result.stdout.is_some() {
        aggregate.stdout = result.stdout;
    }
    if result.raw_output.is_some() {
        aggregate.raw_output = result.raw_output;
    }
    if result.stderr.is_some() {
        aggregate.stderr = result.stderr;
    }
    if result.elicitation_response.is_some() {
        aggregate.elicitation_response = result.elicitation_response;
        aggregate.elicitation_content = result.elicitation_content;
    }
    if result.outcome == HookRunOutcome::Blocking {
        aggregate.outcome = HookRunOutcome::Blocking;
        if aggregate.blocking_error.is_none() {
            aggregate.blocking_error = result.blocking_error;
        }
    } else if result.outcome == HookRunOutcome::NonBlockingError
        && aggregate.outcome == HookRunOutcome::Success
    {
        aggregate.outcome = HookRunOutcome::NonBlockingError;
    }
    match result.permission_behavior {
        Some(PermissionBehavior::Deny) => {
            aggregate.permission_behavior = Some(PermissionBehavior::Deny);
        }
        Some(PermissionBehavior::Ask) => {
            if aggregate.permission_behavior != Some(PermissionBehavior::Deny) {
                aggregate.permission_behavior = Some(PermissionBehavior::Ask);
            }
        }
        Some(PermissionBehavior::Allow) => {
            if aggregate.permission_behavior.is_none() {
                aggregate.permission_behavior = Some(PermissionBehavior::Allow);
            }
        }
        Some(PermissionBehavior::Passthrough) | None => {}
    }
    let decided = matches!(
        result.permission_behavior,
        Some(PermissionBehavior::Allow | PermissionBehavior::Ask)
    );
    if result.updated_input.is_some() && (decided || result.permission_behavior.is_none()) {
        aggregate.updated_input = result.updated_input;
    }
    if result.permission_decision_reason.is_some() {
        aggregate.permission_decision_reason = result.permission_decision_reason;
    }
}

impl Default for ProcessHooks {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ProcessHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessHooks")
            .field("commands", &self.commands)
            .field("unsupported", &self.unsupported)
            .field("session_id", &self.session_id)
            .field("session_cwd", &self.session_cwd)
            .finish_non_exhaustive()
    }
}

/// Caller budget for the two context-free `Hooks` entry points below:
/// `Duration::ZERO`, i.e. "the caller supplied no cap, so each hook runs under its own
/// resolved `timeout`".
///
/// Reachability, measured at this base: `Hooks::run` and `Hooks::run_outcome` on
/// `ProcessHooks` have NO non-test caller. The live paths go through
/// `run_with_context` / `run_result_with_context`, which receive their budget from the
/// caller — `Duration::ZERO` for tool hooks (`rust/main.rs` `run_tool_hook`) and
/// `lifecycle_hook_budget()` for lifecycle hooks, which is
/// `session_end_hook_timeout()` for `SessionEnd` and ZERO otherwise;
/// `rust/agents.rs` passes ZERO for `SubagentStart`. So this constant fixes a latent
/// shape, not a live 60-second wall. What WAS live is the parse-time default these
/// impls read (`command(event).map_or(10 s, …)` → `HookCommand.timeout`), now handled
/// by `hook_timeout_setting` leaving the 600 s `TOOL_HOOK_EXECUTION_TIMEOUT` default in
/// place.
///
/// The shape being avoided: `effective_timeout` treats a non-zero `context.timeout` as a
/// batch cap and MINs it against every command. Seeding it from the FIRST matching hook
/// (`command(event)` is `.first()`) would therefore make hook #1's `timeout` the ceiling
/// for every sibling of that event. Legacy never does that — it keeps the caller's
/// `timeoutMs` as the fallback and resolves each hook individually as
/// `hook.timeout ? hook.timeout * 1000 : timeoutMs` (`src/utils/hooks.ts:2148`, `:2195`,
/// `:3088`, `:3280`), so a 600 s hook must not die because a 5 s hook is configured
/// alongside it. A caller that genuinely owns a batch budget (SessionEnd) passes it
/// explicitly via `run_with_context`; if a production caller is ever added to these two
/// impls, it must take the event's real budget from the same place `main.rs` does.
const NO_CALLER_BUDGET: Duration = Duration::ZERO;

impl Hooks for ProcessHooks {
    fn run(&self, event: HookEvent, payload: &Value) -> Result<Value> {
        let cancelled = AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: NO_CALLER_BUDGET,
        };
        match self.run_result(event, payload, &context)? {
            HookRunResult {
                outcome: HookRunOutcome::Blocking,
                blocking_error: Some(error),
                ..
            } => Ok(json!({"decision":"block","reason":error.blocking_error})),
            HookRunResult {
                outcome: HookRunOutcome::NonBlockingError,
                system_messages,
                ..
            } => Ok(json!({
                "decision": "diagnostic",
                "message": system_messages.first().cloned().unwrap_or_default()
            })),
            result => match result.updated_input {
                Some(payload) => Ok(payload),
                None => Ok(json!({"decision":"allow"})),
            },
        }
    }

    fn run_outcome(&self, event: HookEvent, payload: &Value) -> Result<HookOutcome> {
        let cancelled = AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: NO_CALLER_BUDGET,
        };
        Ok(self
            .run_result(event, payload, &context)?
            .to_outcome(event, payload))
    }

    fn run_with_context(
        &self,
        event: HookEvent,
        payload: &Value,
        context: &HookContext<'_>,
    ) -> Result<HookOutcome> {
        Ok(self
            .run_result(event, payload, context)?
            .to_outcome(event, payload))
    }

    fn run_result_with_context(
        &self,
        event: HookEvent,
        payload: &Value,
        context: &HookContext<'_>,
    ) -> Result<HookRunResult> {
        self.run_result(event, payload, context)
    }
}

pub trait Hooks {
    /// Compatibility entry point. New integrations should use `run_result`.
    fn run(&self, event: HookEvent, payload: &Value) -> Result<Value>;

    fn run_outcome(&self, event: HookEvent, payload: &Value) -> Result<HookOutcome> {
        let value = self.run(event, payload)?;
        Ok(outcome_from_value(value))
    }

    fn run_with_context(
        &self,
        event: HookEvent,
        payload: &Value,
        context: &HookContext<'_>,
    ) -> Result<HookOutcome> {
        if context.cancelled.load(Ordering::Relaxed) {
            return Err(HookError {
                kind: HookErrorKind::Cancelled,
                message: "hook execution cancelled".into(),
            }
            .into());
        }
        let _ = context.timeout; // Runners enforce the deadline around their blocking work.
        self.run_outcome(event, payload)
    }

    /// Full aggregate result, including contexts, permission decisions and
    /// usage of the richer hook JSON output.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn run_result_with_context(
        &self,
        event: HookEvent,
        payload: &Value,
        context: &HookContext<'_>,
    ) -> Result<HookRunResult> {
        let outcome = self.run_with_context(event, payload, context)?;
        let mut result = HookRunResult::default();
        match outcome {
            HookOutcome::Allow => {}
            HookOutcome::Block { reason } => {
                result.outcome = HookRunOutcome::Blocking;
                result.blocking_error = Some(HookBlockingError {
                    blocking_error: reason.clone(),
                    command: String::new(),
                });
                result.permission_behavior = Some(PermissionBehavior::Deny);
                result.permission_decision_reason = Some(reason);
            }
            HookOutcome::Modified { payload } => result.updated_input = Some(payload),
            HookOutcome::Diagnostic { message } => {
                result.outcome = HookRunOutcome::NonBlockingError;
                result.system_messages.push(message);
            }
        }
        Ok(result)
    }
}

fn outcome_from_value(value: Value) -> HookOutcome {
    match value.get("decision").and_then(Value::as_str) {
        Some("block" | "deny") => HookOutcome::Block {
            reason: value
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("blocked by hook")
                .to_owned(),
        },
        Some("modify") => HookOutcome::Modified {
            payload: value.get("payload").cloned().unwrap_or(value),
        },
        Some("diagnostic") => HookOutcome::Diagnostic {
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("hook diagnostic")
                .to_owned(),
        },
        _ => HookOutcome::Allow,
    }
}

/// Used only when the caller has established that no hooks are configured.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct NoConfiguredHooks;
impl Hooks for NoConfiguredHooks {
    fn run(&self, _event: HookEvent, payload: &Value) -> Result<Value> {
        Ok(payload.clone())
    }
    fn run_outcome(&self, _event: HookEvent, _payload: &Value) -> Result<HookOutcome> {
        Ok(HookOutcome::Allow)
    }
}

/// Explicit failure for a configuration that names hooks without installing a
/// runner. It must not be silently replaced by `NoConfiguredHooks`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ConfiguredHooksUnavailable;
impl Hooks for ConfiguredHooksUnavailable {
    fn run(&self, _event: HookEvent, _payload: &Value) -> Result<Value> {
        bail!("hooks unavailable: configured hook executor is not installed")
    }
}

/// Kept as the old public type for callers that intentionally request the
/// unavailable/configured state. It is not the default no-op implementation.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct NoHooks;
impl Hooks for NoHooks {
    fn run(&self, _event: HookEvent, _payload: &Value) -> Result<Value> {
        bail!("hooks unavailable: configured hook executor is not installed")
    }
}

// ---------------------------------------------------------------------------
// configuration loading
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookEntry {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default = "default_hook_timeout_ms")]
    timeout_ms: u64,
}

fn default_hook_timeout_ms() -> u64 {
    10_000
}

/// Load an explicitly selected, local JSON hook file. This format deliberately
/// accepts only one process hook per tool event and never grants tool access.
/// Example: {"PreToolUse":{"command":"hook-bin","args":[],"timeout_ms":500}}.
pub fn load_process_hooks(path: &Path) -> Result<ProcessHooks> {
    let bytes = read_hook_config_bytes(path)?;
    let entries: BTreeMap<String, HookEntry> = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid hook config {}", path.display()))?;
    let mut hooks = ProcessHooks::new();
    for (event, entry) in entries {
        let event =
            HookEvent::from_name(&event).with_context(|| format!("unknown hook event: {event}"))?;
        if entry.command.trim().is_empty() || entry.timeout_ms == 0 || entry.timeout_ms > 300_000 {
            bail!("hook command and timeout_ms (1..=300000) are required");
        }
        hooks.set_command(
            event,
            HookCommand::new(entry.command, entry.args)
                .timeout(Duration::from_millis(entry.timeout_ms)),
        );
    }
    Ok(hooks)
}

fn read_hook_config_bytes(path: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(path)
        .with_context(|| format!("could not read hook config {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("could not read hook config {}", path.display()))?;
    if !metadata.is_file() {
        bail!(
            "could not read hook config {}: path is not a regular file",
            path.display()
        );
    }
    read_hook_config_bytes_from_reader(file, metadata.len(), path)
}

fn read_hook_config_bytes_from_reader(
    mut reader: impl Read,
    metadata_len: u64,
    path: &Path,
) -> Result<Vec<u8>> {
    if metadata_len > MAX_HOOK_CONFIG_BYTES {
        bail!("hook config exceeds 1 MiB");
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata_len).unwrap_or(0));
    reader
        .by_ref()
        .take(MAX_HOOK_CONFIG_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read hook config {}", path.display()))?;
    if bytes.len() as u64 > MAX_HOOK_CONFIG_BYTES {
        bail!("hook config exceeds 1 MiB");
    }
    Ok(bytes)
}

/// Parse one hook's `timeout` field, returning `None` when it is absent.
///
/// Legacy's schema is `timeout: z.number().positive().optional()` — no `.max()` — for
/// all four hook members: `src/schemas/hooks.ts:42` (command), `:75` (prompt), `:101`
/// (http), `:144` (agent). A search of `src/schemas/` and `src/utils/hooks.ts` for a
/// timeout upper bound returns nothing, so the `MAX_HOOK_TIMEOUT_SECS: f64 = 300.0` this
/// function replaces was an invented bound sitting under a doc comment that claimed a
/// "legacy schema bound of 300 seconds": a config with `timeout: 600` was rejected here
/// and honoured by legacy.
///
/// What legacy accepts and rejects, measured by running that field spec through the real
/// `zod/v4` under bun 1.4.0 (`.tmp-vim-probe` was removed, so the probe lived in
/// `/tmp/r62-hookspar/probe.mjs`; zod's resolved version was not printed and is NOT
/// claimed here) rather than reasoned from source:
///
/// ```text
/// absent          OK      -> undefined (the executor's own default applies)
/// 0 / -1          REJECT  -> too_small
/// 0.5 / 1.5       OK      -> honoured exactly (fractions are legal)
/// 300 / 600       OK      -> no upper bound
/// 1e400           REJECT  -> invalid_type (JSON parses it to Infinity)
/// NaN             REJECT  -> invalid_type
/// Infinity        REJECT  -> invalid_type
/// null            REJECT  -> invalid_type
/// "5" / true / {} REJECT  -> invalid_type
/// ```
///
/// So: a missing key means "no per-hook timeout"; any other present value must be a
/// finite, strictly positive number. An explicit `null` is a REJECTION, not an absent
/// field — the old `.and_then(Value::as_f64).unwrap_or(10.0)` read it as the default and
/// silently accepted a config legacy refuses.
fn hook_timeout_setting(entry: &serde_json::Map<String, Value>) -> Result<Option<f64>> {
    let Some(value) = entry.get("timeout") else {
        return Ok(None);
    };
    let timeout = value.as_f64().context(
        "hook timeout must be a number of seconds: a positive, finite value, or omitted \
         entirely to use the executor default",
    )?;
    // A guard, not today's gate. Measured in
    // `an_out_of_range_timeout_exponent_cannot_be_parsed_and_a_non_finite_cannot_be_built`:
    // serde_json refuses an out-of-range exponent (`1e400`) at the parser and cannot
    // build a non-finite `Value::Number` in memory (`json!(f64::INFINITY)` is `Null`,
    // which the `.context(...)` above already rejects), so no caller reaches this line
    // and deleting it turns no test red. It stays because `as_f64` is the seam a future
    // non-finite number could arrive through, and legacy rejects Infinity/NaN outright
    // (zod `invalid_type`, measured).
    if !timeout.is_finite() {
        bail!("hook timeout must be a finite number of seconds, not {timeout}");
    }
    if timeout <= 0.0 {
        bail!("hook timeout must be greater than 0 seconds");
    }
    Ok(Some(timeout))
}

/// Convert a validated `timeout` in seconds into a [`Duration`].
///
/// `Duration::from_secs_f64` PANICS when the value is too large to represent, so a
/// config that passed schema validation could abort the process; `try_from_secs_f64`
/// returns `Err` there and the clamp degrades to `Duration::MAX` instead. Pinned by
/// `a_timeout_too_large_for_a_duration_clamps_instead_of_panicking`.
///
/// What legacy does with such a value is NOT fully measured and is NOT claimed to match.
/// Measured (same bun probe): `hook.timeout * 1000` overflows to `+∞`, and
/// `AbortSignal.timeout(+∞)` throws `TypeError: Value Infinity is outside the range
/// [0, 9007199254740991]` — so legacy cannot schedule it either. Unmeasured: a finite
/// seconds value whose milliseconds exceed `2^53-1` but still fit in an `f64`, and
/// whether the clamp's `Duration::MAX` (≈5.8e20 s) is reachable at all through
/// `Duration::try_from_secs_f64` for a specific input. Both are far past any real hook,
/// and "keeps running with an effectively unbounded deadline" was chosen over
/// "panic"/"error at load" deliberately: legacy's schema accepts the number.
fn hook_timeout_duration(secs: f64) -> Duration {
    Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX)
}

/// Read an optional array of strings, rejecting a non-array or a non-string
/// entry rather than silently ignoring the setting.
fn string_list(value: Option<&Value>) -> Result<Option<Vec<String>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let items = value
        .as_array()
        .context("hook policy allowlists must be arrays of strings")?;
    let mut strings = Vec::with_capacity(items.len());
    for item in items {
        strings.push(
            item.as_str()
                .context("hook policy allowlists must be arrays of strings")?
                .to_owned(),
        );
    }
    Ok(Some(strings))
}

/// Parse the legacy hooks configuration shape:
///
/// ```json
/// { "hooks": { "PreToolUse": [ { "matcher": "Bash", "hooks": [
///     { "type": "command", "command": "lint.sh", "timeout": 5 } ] } ] } }
/// ```
///
/// The `hooks` wrapper is optional, so a bare event map is accepted too.
/// `command`, `http`, `prompt` and `agent` hooks all load; the two model-backed
/// kinds keep their `prompt`/`model` fields and execute once a runner is
/// installed on [`ProcessHooks`]. `async`/`asyncRewake`/`once` are honored for
/// command and HTTP hooks; the model-backed kinds run synchronously.
///
/// When the document is a full settings object, `allowedHttpHookUrls` and
/// `httpHookAllowedEnvVars` install the HTTP hook policy. An empty
/// `allowedHttpHookUrls` blocks every HTTP hook, matching `execHttpHook`.
pub fn load_hooks_settings(value: &Value) -> Result<ProcessHooks> {
    let spec = value.get("hooks").unwrap_or(value);
    // Settings documents always arrive with the `hooks` wrapper
    // (`settings_hooks` re-wraps the selected value); plugin manifests and
    // skill frontmatter hand over a bare event map. Plugin/skill prompt and
    // agent hooks stay recorded as unsupported, matching the pre-existing
    // plugin contract, while settings-declared ones load for the session
    // runner the turn loop installs.
    let wrapped = value.get("hooks").is_some();
    let object = spec
        .as_object()
        .context("hooks configuration must be an object keyed by event name")?;
    let mut hooks = ProcessHooks::new();
    hooks.set_http_hook_policy(
        string_list(value.get("allowedHttpHookUrls"))?,
        string_list(value.get("httpHookAllowedEnvVars"))?,
    );
    for (event_name, matchers) in object {
        let Some(event) = HookEvent::from_name(event_name) else {
            bail!("unknown hook event: {event_name}");
        };
        let matchers = matchers
            .as_array()
            .with_context(|| format!("hook event {event_name} must be an array of matchers"))?;
        for matcher in matchers {
            let matcher_object = matcher
                .as_object()
                .context("hook matcher must be an object")?;
            let matcher_text = matcher_object
                .get("matcher")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let entries = matcher_object
                .get("hooks")
                .and_then(Value::as_array)
                .context("hook matcher requires a hooks array")?;
            for entry in entries {
                let entry = entry.as_object().context("hook entry must be an object")?;
                let kind = entry
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("command");
                let timeout = hook_timeout_setting(entry)?;
                let condition = entry.get("if").and_then(Value::as_str).map(str::to_owned);
                if entry.get("if").is_some() && matcher_text.is_some() {
                    bail!("hook cannot combine matcher and if conditions");
                }
                let matcher_value = condition.clone().or_else(|| matcher_text.clone());
                let status_message = entry
                    .get("statusMessage")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let once = entry.get("once").and_then(Value::as_bool).unwrap_or(false);
                let run_async = entry.get("async").and_then(Value::as_bool).unwrap_or(false);
                let async_rewake = entry
                    .get("asyncRewake")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                let mut hook = match kind {
                    "command" => {
                        let command = entry
                            .get("command")
                            .and_then(Value::as_str)
                            .filter(|value| !value.trim().is_empty())
                            .context("command hook requires a command")?;
                        let shell = match entry.get("shell").and_then(Value::as_str) {
                            Some("bash") => HookShell::Bash,
                            Some("powershell") => HookShell::PowerShell,
                            Some(other) => bail!("unknown hook shell: {other}"),
                            None => HookShell::default_for_platform(),
                        };
                        HookCommand::shell_command(command, shell)
                    }
                    "http" => {
                        if entry.get("shell").is_some() {
                            bail!("HTTP hooks cannot specify a shell");
                        }
                        let url = entry
                            .get("url")
                            .and_then(Value::as_str)
                            .filter(|value| !value.trim().is_empty())
                            .context("HTTP hook requires a URL")?;
                        let allowed = entry
                            .get("allowedEnvVars")
                            .and_then(Value::as_array)
                            .map(|values| {
                                values
                                    .iter()
                                    .map(|value| {
                                        value
                                            .as_str()
                                            .context("allowedEnvVars values must be strings")
                                            .map(str::to_owned)
                                    })
                                    .collect::<Result<std::collections::BTreeSet<_>>>()
                            })
                            .transpose()?
                            .unwrap_or_default();
                        // Header values keep their `$VAR` templates here; the
                        // interpolation happens at request time against the
                        // hook's allowlist, matching `execHttpHook`.
                        let headers = entry
                            .get("headers")
                            .map(|value| {
                                value
                                    .as_object()
                                    .context("HTTP hook headers must be an object")?
                                    .iter()
                                    .map(|(name, value)| {
                                        let value = value
                                            .as_str()
                                            .context("HTTP hook header values must be strings")?;
                                        Ok((name.clone(), value.to_owned()))
                                    })
                                    .collect::<Result<BTreeMap<_, _>>>()
                            })
                            .transpose()?
                            .unwrap_or_default();
                        let mut hook = HookCommand::http(url, headers);
                        hook.http_allowed_env_vars = allowed;
                        hook
                    }
                    "prompt" | "agent" => {
                        if !wrapped {
                            hooks.unsupported.push(UnsupportedHook {
                                event,
                                kind: kind.to_owned(),
                                reason: format!(
                                    "{kind} hooks require a model runner that is not installed"
                                ),
                            });
                            continue;
                        }
                        let prompt = entry
                            .get("prompt")
                            .and_then(Value::as_str)
                            .filter(|value| !value.trim().is_empty())
                            .with_context(|| format!("{kind} hook requires a prompt"))?;
                        if entry.get("command").is_some()
                            || entry.get("url").is_some()
                            || entry.get("shell").is_some()
                        {
                            bail!("{kind} hooks cannot specify command, url or shell");
                        }
                        if entry.get("async").and_then(Value::as_bool).unwrap_or(false)
                            || entry
                                .get("asyncRewake")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                        {
                            bail!("{kind} hooks cannot run in the background");
                        }
                        let mut hook = if kind == "agent" {
                            HookCommand::agent_hook(prompt)
                        } else {
                            HookCommand::prompt_hook(prompt)
                        };
                        hook.model = entry
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        hooks.unsupported.push(UnsupportedHook {
                            event,
                            kind: kind.to_owned(),
                            reason: format!("{kind} hooks require a model runner"),
                        });
                        hook
                    }
                    other => bail!("unknown hook type: {other}"),
                };
                // An absent `timeout` leaves the hook at `HookCommand`'s own default,
                // which is `TOOL_HOOK_EXECUTION_TIMEOUT` (600 s) — legacy's
                // `TOOL_HOOK_EXECUTION_TIMEOUT_MS` (`src/utils/hooks.ts:166`), applied
                // when a command hook declares no timeout at `src/utils/hooks.ts:877-879`
                // and matched for HTTP hooks by `DEFAULT_HTTP_HOOK_TIMEOUT_MS`
                // (`src/utils/hooks/execHttpHook.ts:12`, used at `:147-149`). The port
                // used to bake 10 SECONDS in at parse time, 60x too small; that WAS
                // reachable from the CLI, because the live tool-hook call site passes
                // `HookContext { timeout: Duration::ZERO }`, which
                // `effective_timeout` reads as "use the command's own timeout".
                // SessionEnd is the one event with a tighter bound, and it is the
                // CALLER's batch budget, not a parse-time default
                // (`src/utils/hooks.ts:175` + `getSessionEndHookTimeoutMs` at
                // `:176-182`, and `src/utils/gracefulShutdown.ts:470-480` passes it as
                // BOTH the per-hook default and the overall cap) — enforced here through
                // `effective_timeout`'s MIN.
                if let Some(timeout) = timeout {
                    hook = hook.timeout(hook_timeout_duration(timeout));
                }
                // `once: true` is carried on the hook definition itself. Agent
                // frontmatter never sets it (`registerFrontmatterHooks.ts` mentions
                // `once` zero times), while skill frontmatter does
                // (`registerSkillHooks.ts` three times), so the flag has to survive
                // parsing for the skill registrar's removal path to work.
                if entry.get("once").and_then(Value::as_bool).unwrap_or(false) {
                    hook = hook.once();
                }
                if let Some(matcher) = &matcher_value {
                    hook = if condition.is_some() {
                        hook.if_condition(matcher.clone())
                    } else {
                        hook.matcher(matcher.clone())
                    };
                }
                if once {
                    hook = hook.once();
                }
                if run_async || async_rewake {
                    hook = hook.background(async_rewake);
                }
                hook.status_message = status_message;
                hooks.add_command(event, hook);
            }
        }
    }
    Ok(hooks)
}

/// Build the session's settings-defined hooks from an already-merged settings
/// document (the output of `config::load_settings_with_errors`, or the
/// policy-only document when `allowManagedHooksOnly` is set).
///
/// The whole `hooks` object is handed to [`load_hooks_settings`], not just one
/// event. Legacy's `captureHooksConfigSnapshot` snapshots every source's
/// hooks into `appState` once at startup (`src/utils/hooks.ts:2190-2240`) and
/// all `execute*Hooks` entry points read that one snapshot, so restricting the
/// loader to `InstructionsLoaded` silently disabled settings hooks for every
/// other event whose runtime call site already existed.
///
/// `allowlists_from` supplies the HTTP-hook policy. It is the full merged
/// document rather than `selected`, because policy-only mode (`managed_only`)
/// still honours the operator's `allowedHttpHookUrls` / `httpHookAllowedEnvVars`
/// while selecting the hooks themselves from the policy document.
pub fn settings_hooks(selected: &Value, allowlists_from: &Value) -> Result<ProcessHooks> {
    let Some(hooks_value) = selected.get("hooks") else {
        return Ok(ProcessHooks::new());
    };
    if !hooks_value.is_object() {
        bail!("settings hooks must be an object keyed by event name");
    }
    let mut input = json!({"hooks": hooks_value.clone()});
    for key in ["allowedHttpHookUrls", "httpHookAllowedEnvVars"] {
        if let Some(value) = allowlists_from.get(key) {
            input[key] = value.clone();
        }
    }
    load_hooks_settings(&input)
}

/// Expand `$VAR` / `${VAR}` using only the explicitly allowed names, matching
/// `expandHookEnvVars`. Anything not allowlisted expands to the empty string.
pub fn expand_env_vars(value: &str, allowed: &std::collections::BTreeSet<String>) -> String {
    // Legacy's regex is `\$\{([A-Z_][A-Z0-9_]*)\}|\$([A-Z_][A-Z0-9_]*)`
    // (`execHttpHook.ts:93-94`), so anything that is not a well-formed,
    // uppercase env name is NOT a reference and stays verbatim — `${lower}`
    // and `$lower` are literal text upstream, not empty substitutions.
    // Iterating chars (not bytes) also keeps non-ASCII header values intact;
    // the previous byte-wise cast mangled every multi-byte character.
    let chars: Vec<char> = value.chars().collect();
    let mut result = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '$' {
            result.push(chars[index]);
            index += 1;
            continue;
        }
        if chars.get(index + 1) == Some(&'{') {
            // `Iterator::find` passes `&Item`, so the pattern dereferences the
            // usize index before indexing the char vector.
            let close = (index + 2..chars.len()).find(|&cursor| chars[cursor] == '}');
            if let Some(close) = close {
                let name: String = chars[index + 2..close].iter().collect();
                if is_env_var_name(&name) {
                    if allowed.contains(&name) {
                        result.push_str(&std::env::var(&name).unwrap_or_default());
                    }
                    index = close + 1;
                    continue;
                }
            }
            // No well-formed `${NAME}`: the regex does not match, so `$` is
            // literal and the rest is copied on the next iterations.
            result.push('$');
            index += 1;
            continue;
        }
        let starts_name = chars
            .get(index + 1)
            .is_some_and(|character| character.is_ascii_uppercase() || *character == '_');
        if starts_name {
            let mut end = index + 2;
            while end < chars.len()
                && (chars[end].is_ascii_uppercase()
                    || chars[end].is_ascii_digit()
                    || chars[end] == '_')
            {
                end += 1;
            }
            let name: String = chars[index + 1..end].iter().collect();
            if allowed.contains(&name) {
                result.push_str(&std::env::var(&name).unwrap_or_default());
            }
            index = end;
            continue;
        }
        result.push('$');
        index += 1;
    }
    result
}

/// `[A-Z_][A-Z0-9_]*`, the name syntax both interpolation regexes share.
fn is_env_var_name(name: &str) -> bool {
    let mut characters = name.chars();
    match characters.next() {
        Some(character) if character.is_ascii_uppercase() || character == '_' => {}
        _ => return false,
    }
    characters.all(|character| {
        character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_'
    })
}

/// Interpolate `$VAR` / `${VAR}` in an HTTP hook header value, matching
/// `interpolateEnvVars`.
///
/// Only names in `allowed` resolve; everything else becomes an empty string so
/// a project-configured hook cannot exfiltrate a secret it was not granted. The
/// result has CR, LF and NUL stripped, which prevents CRLF header injection via
/// an environment variable or a header template.
pub fn interpolate_http_header_env_vars(
    value: &str,
    allowed: &std::collections::BTreeSet<String>,
) -> String {
    let expanded = expand_env_vars(value, allowed);
    expanded
        .chars()
        .filter(|character| !matches!(character, '\r' | '\n' | '\0'))
        .collect()
}

/// `urlMatchesPattern` from `execHttpHook`: `*` matches any run of characters
/// and the whole URL must match.
pub fn url_matches_pattern(url: &str, pattern: &str) -> bool {
    let mut regex = String::with_capacity(pattern.len() + 2);
    regex.push('^');
    for character in pattern.chars() {
        match character {
            '*' => regex.push_str(".*"),
            other => {
                if "\\.+?^${}()|[]".contains(other) {
                    regex.push('\\');
                }
                regex.push(other);
            }
        }
    }
    regex.push('$');
    regex::Regex::new(&regex).is_ok_and(|regex| regex.is_match(url))
}

/// Whether an HTTP hook URL passes `allowedHttpHookUrls`, matching the legacy
/// policy semantics: `None` means no restriction, an empty list blocks every
/// URL, and a non-empty list requires one match.
pub fn http_hook_url_allowed(url: &str, allowed_urls: Option<&[String]>) -> bool {
    match allowed_urls {
        None => true,
        Some(patterns) => patterns
            .iter()
            .any(|pattern| url_matches_pattern(url, pattern)),
    }
}

/// Intersect a hook's `allowedEnvVars` with the policy allowlist, matching
/// `execHttpHook`. The policy list wins when set.
pub fn effective_http_hook_env_vars(
    hook_vars: &[String],
    policy_vars: Option<&[String]>,
) -> std::collections::BTreeSet<String> {
    match policy_vars {
        None => hook_vars.iter().cloned().collect(),
        Some(policy) => hook_vars
            .iter()
            .filter(|name| policy.contains(name))
            .cloned()
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// SSRF guard for HTTP hooks
// ---------------------------------------------------------------------------

/// Address ranges an HTTP hook must not reach, matching `isBlockedAddress`.
///
/// Loopback (`127.0.0.0/8`, `::1`) is deliberately allowed: local dev policy
/// servers are a primary HTTP hook use case. Everything private, link-local, or
/// otherwise non-routable is blocked so a project-configured hook cannot reach
/// cloud metadata endpoints (`169.254.169.254`) or internal infrastructure.
pub fn is_blocked_address(address: &str) -> bool {
    if address.contains(':') {
        return is_blocked_v6(address);
    }
    is_blocked_v4(address)
}

fn is_blocked_v4(address: &str) -> bool {
    let parts: Vec<Option<u32>> = address
        .split('.')
        .map(|part| part.trim().parse::<u32>().ok())
        .collect();
    if parts.len() != 4 {
        return false;
    }
    let (Some(a), Some(b)) = (parts[0], parts[1]) else {
        return false;
    };
    if parts.iter().any(Option::is_none) {
        return false;
    }
    // Loopback is explicitly allowed.
    if a == 127 {
        return false;
    }
    // 0.0.0.0/8, 10.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12,
    // 100.64.0.0/10 (CGNAT, some cloud metadata), 192.168.0.0/16.
    a == 0
        || a == 10
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 168)
}

fn is_blocked_v6(address: &str) -> bool {
    let lower = address.to_ascii_lowercase();
    let lower = lower.trim_start_matches('[').trim_end_matches(']');
    // `::1` loopback is explicitly allowed.
    if lower == "::1" {
        return false;
    }
    if lower == "::" {
        return true;
    }
    // IPv4-mapped IPv6 in any representation must not bypass the v4 check
    // (e.g. `::ffff:a9fe:a9fe` is 169.254.169.254).
    if let Some(mapped) = extract_mapped_ipv4(lower) {
        return is_blocked_v4(&mapped);
    }
    // fc00::/7 unique local, fe80::/10 link-local.
    if lower.starts_with("fc") || lower.starts_with("fd") {
        return true;
    }
    match lower.split(':').next() {
        Some(first) if first.len() == 4 => first >= "fe80" && first <= "febf",
        _ => false,
    }
}

/// Expand an IPv6 address into exactly 8 hextets, then return the embedded IPv4
/// address when the address is IPv4-mapped (`::ffff:X:Y`). Returns `None` for
/// anything that is not a well-formed mapped address.
fn extract_mapped_ipv4(address: &str) -> Option<String> {
    let mut address = address.to_owned();
    let mut tail: Vec<u32> = Vec::new();
    if address.contains('.') {
        let last_colon = address.rfind(':')?;
        let v4 = address[last_colon + 1..].to_owned();
        address.truncate(last_colon);
        let octets: Vec<u32> = v4
            .split('.')
            .map(|octet| octet.parse::<u32>().ok())
            .collect::<Option<Vec<u32>>>()?;
        if octets.len() != 4 || octets.iter().any(|octet| *octet > 255) {
            return None;
        }
        tail = vec![(octets[0] << 8) | octets[1], (octets[2] << 8) | octets[3]];
    }
    let (head, rest) = match address.split_once("::") {
        Some((head, rest)) => (head, Some(rest)),
        None => (address.as_str(), None),
    };
    let head: Vec<&str> = if head.is_empty() {
        Vec::new()
    } else {
        head.split(':').collect()
    };
    let rest: Vec<&str> = match rest {
        Some(rest) if !rest.is_empty() => rest.split(':').collect(),
        _ => Vec::new(),
    };
    let target = 8usize.checked_sub(tail.len())?;
    if head.len() + rest.len() > target {
        return None;
    }
    let fill = target - head.len() - rest.len();
    let mut groups: Vec<u32> = Vec::with_capacity(8);
    for group in head {
        groups.push(u32::from_str_radix(group, 16).ok()?);
    }
    groups.extend(std::iter::repeat_n(0, fill));
    for group in rest {
        groups.push(u32::from_str_radix(group, 16).ok()?);
    }
    groups.extend(tail);
    if groups.len() != 8 || groups.iter().any(|group| *group > 0xffff) {
        return None;
    }
    if groups[..6] == [0, 0, 0, 0, 0, 0xffff] {
        let hi = groups[6];
        let lo = groups[7];
        return Some(format!(
            "{}.{}.{}.{}",
            hi >> 8,
            hi & 0xff,
            lo >> 8,
            lo & 0xff
        ));
    }
    None
}

/// Resolve a hostname and reject it when any resolved address is blocked,
/// matching `ssrfGuardedLookup`. IP literals are validated directly without DNS.
///
/// The resolved address is what the caller must connect to, so there is no
/// rebinding window between validation and connection.
pub fn resolve_ssrf_guarded(host: &str) -> Result<std::net::IpAddr> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if is_blocked_address(&ip.to_string()) {
            bail!(
                "HTTP hook blocked: {host} resolves to {ip} (private/link-local address). Loopback (127.0.0.1, ::1) is allowed for local dev."
            );
        }
        return Ok(ip);
    }
    use std::net::ToSocketAddrs;
    let addresses: Vec<std::net::SocketAddr> = (host, 0u16)
        .to_socket_addrs()
        .with_context(|| format!("could not resolve HTTP hook host {host}"))?
        .collect();
    for address in &addresses {
        if is_blocked_address(&address.ip().to_string()) {
            bail!(
                "HTTP hook blocked: {host} resolves to {} (private/link-local address). Loopback (127.0.0.1, ::1) is allowed for local dev.",
                address.ip()
            );
        }
    }
    addresses
        .first()
        .map(|address| address.ip())
        .with_context(|| format!("HTTP hook host {host} resolved to no addresses"))
}

// ---------------------------------------------------------------------------
// hook execution events (SDK `includeHookEvents`)
// ---------------------------------------------------------------------------

/// Low-noise lifecycle events emitted regardless of `includeHookEvents`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const ALWAYS_EMITTED_HOOK_EVENTS: [&str; 2] = ["SessionStart", "Setup"];

/// Bounded backlog of hook events produced before a handler registers.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_PENDING_HOOK_EVENTS: usize = 100;

/// One hook execution event, matching `HookExecutionEvent`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum HookExecutionEvent {
    Started {
        #[serde(rename = "hookId")]
        hook_id: String,
        #[serde(rename = "hookName")]
        hook_name: String,
        #[serde(rename = "hookEvent")]
        hook_event: String,
    },
    Progress {
        #[serde(rename = "hookId")]
        hook_id: String,
        #[serde(rename = "hookName")]
        hook_name: String,
        #[serde(rename = "hookEvent")]
        hook_event: String,
        stdout: String,
        stderr: String,
        output: String,
    },
    Response {
        #[serde(rename = "hookId")]
        hook_id: String,
        #[serde(rename = "hookName")]
        hook_name: String,
        #[serde(rename = "hookEvent")]
        hook_event: String,
        output: String,
        stdout: String,
        stderr: String,
        #[serde(rename = "exitCode", skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        outcome: String,
    },
}

/// `startHookProgressInterval`'s dedup half (`hookEvents.ts:124-151`).
///
/// Legacy polls a running hook's output on an interval and emits a `progress`
/// frame only when the concatenated `stdout + stderr` differs from the last
/// one. The timer itself belongs to the executor that owns the process; this
/// type owns the comparison, which is the part with behaviour.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HookProgressTracker {
    last_emitted_output: String,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl HookProgressTracker {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the progress frame when the output changed, else `None`. The
    /// caller still passes it through [`HookEventBroadcaster::emit`], which
    /// applies the `includeHookEvents` gate exactly as `emitHookProgress`
    /// does (`hookEvents.ts:108-122`).
    pub fn poll(
        &mut self,
        hook_id: &str,
        hook_name: &str,
        hook_event: &str,
        stdout: &str,
        stderr: &str,
    ) -> Option<HookExecutionEvent> {
        let output = format!("{stdout}{stderr}");
        if output == self.last_emitted_output {
            return None;
        }
        self.last_emitted_output = output.clone();
        Some(HookExecutionEvent::Progress {
            hook_id: hook_id.to_owned(),
            hook_name: hook_name.to_owned(),
            hook_event: hook_event.to_owned(),
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
            output,
        })
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl HookExecutionEvent {
    /// The event name this execution event belongs to.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn hook_event(&self) -> &str {
        match self {
            Self::Started { hook_event, .. }
            | Self::Progress { hook_event, .. }
            | Self::Response { hook_event, .. } => hook_event,
        }
    }

    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Started { .. } => "started",
            Self::Progress { .. } => "progress",
            Self::Response { .. } => "response",
        }
    }
}

/// Hook event broadcast state, mirroring `hookEvents.ts`.
///
/// Events for `SessionStart` and `Setup` are always emitted; every other event
/// is emitted only once `set_all_hook_events_enabled(true)` has been called.
/// Events produced before a handler registers are queued, capped at
/// [`MAX_PENDING_HOOK_EVENTS`].
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HookEventBroadcaster {
    handler_registered: bool,
    all_events_enabled: bool,
    pending: Vec<HookExecutionEvent>,
    delivered: Vec<HookExecutionEvent>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl HookEventBroadcaster {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    /// Register (or clear) the handler. Registering drains the pending backlog
    /// in order, matching `registerHookEventHandler`.
    pub fn register_handler(&mut self, registered: bool) {
        self.handler_registered = registered;
        if registered {
            self.delivered.append(&mut self.pending);
        }
    }

    pub fn set_all_hook_events_enabled(&mut self, enabled: bool) {
        self.all_events_enabled = enabled;
    }

    /// Whether an event passes the emission gate.
    pub fn should_emit(&self, hook_event: &str) -> bool {
        ALWAYS_EMITTED_HOOK_EVENTS.contains(&hook_event)
            || (self.all_events_enabled && HookEvent::from_name(hook_event).is_some())
    }

    /// Publish one event. Returns whether it was accepted.
    pub fn emit(&mut self, event: HookExecutionEvent) -> bool {
        if !self.should_emit(event.hook_event()) {
            return false;
        }
        if self.handler_registered {
            self.delivered.push(event);
        } else {
            self.pending.push(event);
            if self.pending.len() > MAX_PENDING_HOOK_EVENTS {
                self.pending.remove(0);
            }
        }
        true
    }

    /// Events handed to the handler so far.
    pub fn delivered(&self) -> &[HookExecutionEvent] {
        &self.delivered
    }

    /// Take the delivered events, leaving the broadcaster registered.
    pub fn take_delivered(&mut self) -> Vec<HookExecutionEvent> {
        std::mem::take(&mut self.delivered)
    }

    /// Events still waiting for a handler.
    pub fn pending(&self) -> &[HookExecutionEvent] {
        &self.pending
    }

    pub fn clear(&mut self) {
        self.handler_registered = false;
        self.all_events_enabled = false;
        self.pending.clear();
        self.delivered.clear();
    }
}

/// Build a `started` execution event.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn hook_started_event(hook_id: &str, hook_name: &str, hook_event: &str) -> HookExecutionEvent {
    HookExecutionEvent::Started {
        hook_id: hook_id.to_owned(),
        hook_name: hook_name.to_owned(),
        hook_event: hook_event.to_owned(),
    }
}

/// Build a `response` execution event, deriving `outcome` from the exit code
/// the way `finalizeHook` does.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn hook_response_event(
    hook_id: &str,
    hook_name: &str,
    hook_event: &str,
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    outcome: &str,
) -> HookExecutionEvent {
    HookExecutionEvent::Response {
        hook_id: hook_id.to_owned(),
        hook_name: hook_name.to_owned(),
        hook_event: hook_event.to_owned(),
        output: format!("{stdout}{stderr}"),
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
        exit_code,
        outcome: outcome.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Prompt hooks — `execPromptHook.ts`
// ---------------------------------------------------------------------------

/// `hook.timeout ? hook.timeout * 1000 : 30000`
/// (`src/utils/hooks/execPromptHook.ts:55`).
pub const DEFAULT_PROMPT_HOOK_TIMEOUT: Duration = Duration::from_secs(30);

/// `hook.timeout ? hook.timeout * 1000 : 60000`
/// (`src/utils/hooks/execAgentHook.ts:83`).
pub const DEFAULT_AGENT_HOOK_TIMEOUT: Duration = Duration::from_secs(60);

/// `MAX_AGENT_TURNS` (`execAgentHook.ts:111`): a hook agent that has not
/// produced structured output in this many assistant turns is cancelled.
pub const MAX_AGENT_HOOK_TURNS: usize = 50;

/// The agent-hook system prompt (`execAgentHook.ts:92-104`), with the
/// transcript path substituted by the caller.
pub const AGENT_HOOK_SYSTEM_PROMPT: &str = "You are verifying a stop condition in Claude Code. Your task is to verify that the agent completed the given plan. The conversation transcript is available at: {transcript_path}\nYou can read this file to analyze the conversation history if needed.\n\nUse the available tools to inspect the codebase and verify the condition.\nUse as few steps as possible - be efficient and direct.\n\nWhen done, return your result using the StructuredOutput tool with:\n- ok: true if the condition is met\n- ok: false with reason if the condition is not met";

/// The system prompt verbatim from `execPromptHook.ts:64-70`.
pub const PROMPT_HOOK_SYSTEM_PROMPT: &str = "You are evaluating a hook in Claude Code.\n\nYour response must be a JSON object matching one of the following schemas:\n1. If the condition is met, return: {\"ok\": true}\n2. If the condition is not met, return: {\"ok\": false, \"reason\": \"Reason for why it is not met\"}";

/// One prompt-hook model call.
///
/// The executor below owns the hook *contract* — argument substitution, the
/// response schema, outcome mapping, cancellation. The transport/auth half
/// lives behind [`PromptHookModelRunner`]: legacy calls
/// `queryModelWithoutStreaming` (`execPromptHook.ts:62-100`), which is the
/// API stack's seam, not this module's. Splitting there keeps the executor
/// testable without a network and makes the missing production runner an
/// explicit dependency rather than a silent no-op.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptHookRequest {
    pub hook_name: String,
    pub hook_event: HookEvent,
    pub tool_use_id: String,
    /// `hook.model ?? getSmallFastModel()`, resolved by the caller because the
    /// model registry lives in `model_runtime.rs`.
    pub model: Option<String>,
    /// `addArgumentsToPrompt(hook.prompt, jsonInput)`: `$ARGUMENTS` (and the
    /// indexed/named forms) substituted with the hook input JSON.
    pub prompt: String,
    pub system_prompt: String,
    /// The caller's conversation prefix, already serialized. Legacy appends the
    /// processed prompt as a user message after these (`:45-48`).
    pub conversation: Vec<Value>,
    /// `createCombinedAbortSignal(signal, { timeoutMs: hookTimeoutMs })`.
    pub timeout: Duration,
}

/// Why a [`PromptHookModelRunner`] returned no text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptHookModelError {
    /// The combined abort signal fired (timeout or parent cancellation).
    /// Legacy maps this to `outcome: 'cancelled'` (`execPromptHook.ts:186-190`).
    Cancelled,
    /// Any other failure; legacy wraps it in a `hook_non_blocking_error`
    /// attachment with `Error executing prompt hook: ${errorMsg}` (`:194-209`).
    Failed(String),
}

pub trait PromptHookModelRunner: Send + Sync {
    /// Send [`PromptHookRequest`] to a model and return its text content.
    fn run_prompt_hook(&self, request: &PromptHookRequest) -> Result<String, PromptHookModelError>;
}

/// The `{ ok, reason? }` object `hookResponseSchema()` accepts
/// (`src/utils/hooks/hookHelpers.ts:16-24`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookResponse {
    pub ok: bool,
    pub reason: Option<String>,
}

/// Result of validating model text against `hookResponseSchema()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookResponseParse {
    Valid(HookResponse),
    /// `safeParseJSON` returned null: empty text or invalid JSON. Legacy's
    /// `hook_non_blocking_error` carries `stderr: 'JSON validation failed'`.
    NotJson,
    /// Valid JSON that fails the zod schema. The string is zod's
    /// `parsed.error.message` — a pretty-printed JSON issues array — so the
    /// attachment text stays byte-compatible.
    InvalidSchema(String),
}

/// JS `typeof` names zod uses in `Invalid input: expected X, received Y`.
fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// One zod issue, in zod's field order. The order is load-bearing:
/// `serde_json`'s default map is a `BTreeMap`, so serializing a `Value` would
/// emit `code, expected, message, path` — NOT the string zod produces.
struct ZodIssue {
    expected: &'static str,
    path: Option<&'static str>,
    message: String,
}

/// Reproduce zod v4's `error.message` formatting: `JSON.stringify(issues,
/// null, 2)`. Measured against the real `zod/v4` + `hookResponseSchema()` under
/// bun on 2026-11-13; the issue field order (`expected`, `code`, `path`,
/// `message`) and two-space indentation are part of that string. The values are
/// all fixed tokens (type names, `ok`, `reason`), and `serde_json::to_string`
/// still quotes them.
fn zod_message(issues: &[ZodIssue]) -> String {
    let mut out = String::from("[");
    for (index, issue) in issues.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str("\n  {\n");
        out.push_str(&format!(
            "    \"expected\": {},\n",
            serde_json::to_string(issue.expected).unwrap_or_default()
        ));
        out.push_str("    \"code\": \"invalid_type\",\n");
        match issue.path {
            None => out.push_str("    \"path\": [],\n"),
            Some(part) => {
                out.push_str("    \"path\": [\n      ");
                out.push_str(&serde_json::to_string(part).unwrap_or_default());
                out.push_str("\n    ],\n");
            }
        }
        out.push_str(&format!(
            "    \"message\": {}\n",
            serde_json::to_string(&issue.message).unwrap_or_default()
        ));
        out.push_str("  }");
    }
    out.push_str("\n]");
    out
}

/// `safeParseJSON(fullResponse)` then `hookResponseSchema().safeParse(json)`
/// (`execPromptHook.ts:110-151`).
///
/// `safeParseJSON` strips a BOM before `JSON.parse` (`src/utils/json.ts:35-41`),
/// so a BOM-prefixed object is still valid. Zod object schemas strip unknown
/// keys, so extras are accepted and ignored.
pub fn parse_hook_response(content: &str) -> HookResponseParse {
    let trimmed = content.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return HookResponseParse::NotJson;
    }
    let value: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => return HookResponseParse::NotJson,
    };
    let Value::Object(object) = &value else {
        return HookResponseParse::InvalidSchema(zod_message(&[ZodIssue {
            expected: "object",
            path: None,
            message: format!(
                "Invalid input: expected object, received {}",
                json_type_name(&value)
            ),
        }]));
    };

    let mut issues = Vec::new();
    let ok = match object.get("ok") {
        Some(Value::Bool(ok)) => Some(*ok),
        Some(other) => {
            issues.push(ZodIssue {
                expected: "boolean",
                path: Some("ok"),
                message: format!(
                    "Invalid input: expected boolean, received {}",
                    json_type_name(other)
                ),
            });
            None
        }
        None => {
            issues.push(ZodIssue {
                expected: "boolean",
                path: Some("ok"),
                message: "Invalid input: expected boolean, received undefined".to_owned(),
            });
            None
        }
    };
    // `.optional()` accepts a missing key or a string, and rejects `null`.
    if let Some(reason) = object.get("reason")
        && !reason.is_string()
    {
        issues.push(ZodIssue {
            expected: "string",
            path: Some("reason"),
            message: format!(
                "Invalid input: expected string, received {}",
                json_type_name(reason)
            ),
        });
    }
    if !issues.is_empty() {
        return HookResponseParse::InvalidSchema(zod_message(&issues));
    }
    HookResponseParse::Valid(HookResponse {
        ok: ok.unwrap_or(false),
        reason: object
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// `execPromptHook` (`src/utils/hooks/execPromptHook.ts:21-211`), minus the
/// model transport.
///
/// Outcome mapping, in legacy's order:
/// * runner error → `non_blocking_error` with `Error executing prompt hook: …`
/// * cancellation → `cancelled`
/// * not JSON → `non_blocking_error`, `JSON validation failed`
/// * schema failure → `non_blocking_error`, `Schema validation failed: …`
/// * `ok: false` → `blocking`, `preventContinuation: true`,
///   `blockingError: "Prompt hook condition was not met: <reason>"` and
///   `stopReason: <reason>`; `reason` absent stringifies as `undefined`
/// * `ok: true` → `success`
#[allow(clippy::too_many_arguments)]
pub fn execute_prompt_hook(
    runner: &dyn PromptHookModelRunner,
    hook_prompt: &str,
    hook_name: &str,
    hook_event: HookEvent,
    json_input: &str,
    model: Option<&str>,
    timeout: Option<Duration>,
    tool_use_id: Option<&str>,
    conversation: &[Value],
) -> HookRunResult {
    let tool_use_id = tool_use_id
        .map(str::to_owned)
        .unwrap_or_else(|| format!("hook-{}", crate::api::new_uuid()));
    // `addArgumentsToPrompt(hook.prompt, jsonInput)` — no named arguments for
    // hooks, and `substituteArguments` defaults appendIfNoPlaceholder to true.
    let processed_prompt =
        crate::skills::substitute_arguments(hook_prompt, Some(json_input), true, &[]);
    let request = PromptHookRequest {
        hook_name: hook_name.to_owned(),
        hook_event,
        tool_use_id,
        model: model.map(str::to_owned),
        prompt: processed_prompt,
        system_prompt: PROMPT_HOOK_SYSTEM_PROMPT.to_owned(),
        conversation: conversation.to_vec(),
        timeout: timeout.unwrap_or(DEFAULT_PROMPT_HOOK_TIMEOUT),
    };
    let response_text = match runner.run_prompt_hook(&request) {
        Ok(text) => text,
        Err(PromptHookModelError::Cancelled) => {
            return HookRunResult {
                outcome: HookRunOutcome::Cancelled,
                ..HookRunResult::default()
            };
        }
        Err(PromptHookModelError::Failed(error)) => {
            return HookRunResult {
                outcome: HookRunOutcome::NonBlockingError,
                system_messages: vec![format!("Error executing prompt hook: {error}")],
                ..HookRunResult::default()
            };
        }
    };
    match parse_hook_response(&response_text) {
        HookResponseParse::NotJson => HookRunResult {
            outcome: HookRunOutcome::NonBlockingError,
            system_messages: vec!["JSON validation failed".to_owned()],
            ..HookRunResult::default()
        },
        HookResponseParse::InvalidSchema(message) => HookRunResult {
            outcome: HookRunOutcome::NonBlockingError,
            system_messages: vec![format!("Schema validation failed: {message}")],
            ..HookRunResult::default()
        },
        HookResponseParse::Valid(response) if !response.ok => HookRunResult {
            outcome: HookRunOutcome::Blocking,
            prevent_continuation: true,
            stop_reason: response.reason.clone(),
            blocking_error: Some(HookBlockingError {
                blocking_error: format!(
                    "Prompt hook condition was not met: {}",
                    // JS template interpolation of `undefined`.
                    response.reason.as_deref().unwrap_or("undefined")
                ),
                command: hook_prompt.to_owned(),
            }),
            ..HookRunResult::default()
        },
        HookResponseParse::Valid(_) => HookRunResult {
            outcome: HookRunOutcome::Success,
            ..HookRunResult::default()
        },
    }
}

// ---------------------------------------------------------------------------
// Agent hooks — `execAgentHook.ts`
// ---------------------------------------------------------------------------

/// One turn of a hook agent's multi-turn query.
///
/// The executor below owns the turn loop, the 50-turn ceiling and the outcome
/// mapping. A [`AgentHookModelRunner`] owns one model turn plus the tools that
/// turn may use, so a production runner can execute tool calls while the
/// contract here stays testable without a network.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentHookRequest {
    pub hook_name: String,
    pub hook_event: HookEvent,
    pub tool_use_id: String,
    /// `hook.model ?? getSmallFastModel()`, resolved by the runner when absent.
    pub model: Option<String>,
    /// `addArgumentsToPrompt(hook.prompt, jsonInput)`.
    pub prompt: String,
    pub system_prompt: String,
    /// `getTranscriptPath()` / `getAgentTranscriptPath(agentId)`.
    pub transcript_path: String,
    /// 1-based turn number, capped at [`MAX_AGENT_HOOK_TURNS`].
    pub turn: usize,
    pub max_turns: usize,
    /// Prior assistant turns, as `{"role":"assistant","content":"…"}`.
    pub conversation: Vec<Value>,
    /// `createCombinedAbortSignal(signal, { timeoutMs: hookTimeoutMs })`.
    pub timeout: Duration,
}

/// What one agent turn produced.
#[derive(Clone, Debug, PartialEq)]
pub enum AgentHookTurn {
    /// No verdict yet; the executor asks for another turn.
    Continue { assistant: String },
    /// The model called the structured-output tool with a valid document.
    Complete(HookResponse),
    /// The turn could not run because a tool permission was denied.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    PermissionDenied(String),
}

/// Why a [`AgentHookModelRunner`] produced no turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentHookModelError {
    /// The combined abort signal fired (timeout or parent cancellation).
    Cancelled,
    /// Any other failure; legacy wraps it in `Error executing agent hook: …`.
    Failed(String),
}

pub trait AgentHookModelRunner: Send + Sync {
    fn run_agent_hook_turn(
        &self,
        request: &AgentHookRequest,
    ) -> Result<AgentHookTurn, AgentHookModelError>;
}

/// `execAgentHook` (`src/utils/hooks/execAgentHook.ts:36-309`), minus the model
/// transport and tool execution.
///
/// Outcome mapping, in legacy's order:
/// * runner error → `non_blocking_error`, `Error executing agent hook: …`
/// * cancellation (timeout or parent abort) → `cancelled`
/// * permission denied → `non_blocking_error`, `Error executing agent hook: …`
/// * `ok: false` → `blocking`, `preventContinuation: true`,
///   `blockingError: "Agent hook condition was not met: <reason>"` and
///   `stopReason: <reason>`; an absent reason stringifies as `undefined`
/// * `ok: true` → `success`
/// * no structured output within [`MAX_AGENT_HOOK_TURNS`] → `cancelled`
#[allow(clippy::too_many_arguments)]
pub fn execute_agent_hook(
    runner: &dyn AgentHookModelRunner,
    hook_prompt: &str,
    hook_name: &str,
    hook_event: HookEvent,
    json_input: &str,
    model: Option<&str>,
    timeout: Option<Duration>,
    tool_use_id: Option<&str>,
    transcript_path: &str,
) -> HookRunResult {
    let tool_use_id = tool_use_id
        .map(str::to_owned)
        .unwrap_or_else(|| format!("hook-{}", crate::api::new_uuid()));
    let processed_prompt =
        crate::skills::substitute_arguments(hook_prompt, Some(json_input), true, &[]);
    let system_prompt = AGENT_HOOK_SYSTEM_PROMPT.replace("{transcript_path}", transcript_path);
    let timeout = timeout.unwrap_or(DEFAULT_AGENT_HOOK_TIMEOUT);
    let mut conversation = Vec::new();
    for turn in 1..=MAX_AGENT_HOOK_TURNS {
        let request = AgentHookRequest {
            hook_name: hook_name.to_owned(),
            hook_event,
            tool_use_id: tool_use_id.clone(),
            model: model.map(str::to_owned),
            prompt: processed_prompt.clone(),
            system_prompt: system_prompt.clone(),
            transcript_path: transcript_path.to_owned(),
            turn,
            max_turns: MAX_AGENT_HOOK_TURNS,
            conversation: conversation.clone(),
            timeout,
        };
        match runner.run_agent_hook_turn(&request) {
            Ok(AgentHookTurn::Continue { assistant }) => {
                conversation.push(json!({"role": "assistant", "content": assistant}));
            }
            Ok(AgentHookTurn::Complete(response)) if !response.ok => {
                return HookRunResult {
                    outcome: HookRunOutcome::Blocking,
                    prevent_continuation: true,
                    stop_reason: response.reason.clone(),
                    blocking_error: Some(HookBlockingError {
                        blocking_error: format!(
                            "Agent hook condition was not met: {}",
                            response.reason.as_deref().unwrap_or("undefined")
                        ),
                        command: hook_prompt.to_owned(),
                    }),
                    ..HookRunResult::default()
                };
            }
            Ok(AgentHookTurn::Complete(_)) => {
                return HookRunResult {
                    outcome: HookRunOutcome::Success,
                    ..HookRunResult::default()
                };
            }
            Ok(AgentHookTurn::PermissionDenied(reason)) => {
                return HookRunResult {
                    outcome: HookRunOutcome::NonBlockingError,
                    system_messages: vec![format!("Error executing agent hook: {reason}")],
                    ..HookRunResult::default()
                };
            }
            Err(AgentHookModelError::Cancelled) => {
                return HookRunResult {
                    outcome: HookRunOutcome::Cancelled,
                    ..HookRunResult::default()
                };
            }
            Err(AgentHookModelError::Failed(error)) => {
                return HookRunResult {
                    outcome: HookRunOutcome::NonBlockingError,
                    system_messages: vec![format!("Error executing agent hook: {error}")],
                    ..HookRunResult::default()
                };
            }
        }
    }
    // Legacy logs the max-turns case and returns `cancelled` with no UI
    // message (`execAgentHook.ts:196-206`).
    HookRunResult {
        outcome: HookRunOutcome::Cancelled,
        ..HookRunResult::default()
    }
}

// ---------------------------------------------------------------------------
// Session hooks — `sessionHooks.ts`, `registerFrontmatterHooks.ts`,
// `registerSkillHooks.ts`
// ---------------------------------------------------------------------------

/// `FunctionHook` (`sessionHooks.ts:24-31`): an in-memory callback hook. The
/// callback itself is the caller's (e.g. structured-output enforcement); this
/// store keeps the identity, timeout and failure text the hook machinery needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionHook {
    pub id: String,
    pub timeout: Duration,
    pub error_message: String,
}

/// The two hook shapes a session can hold. Command hooks are executable by
/// [`ProcessHooks`]; function hooks are checked in-process by their owner.
///
/// A `Function` entry is not a worktree hook source: legacy's
/// `hasWorktreeCreateHook()` never reads `AppState.sessionHooks` and
/// `executeHooksOutsideREPL` rejects `type: 'function'` outside the REPL
/// (`src/utils/hooks.ts:4910-4920`, `:3172-3186`). The registered worktree
/// callbacks are [`ProcessHooks::worktree_create_callback`] /
/// [`ProcessHooks::worktree_remove_callback`] instead.
#[derive(Clone, Debug)]
pub enum SessionHook {
    Command(HookCommand),
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Function(FunctionHook),
}

#[derive(Clone, Debug)]
pub struct SessionHookEntry {
    pub hook: SessionHook,
    /// Legacy `onHookSuccess` for a `once: true` skill hook: the entry is
    /// removed after its first successful run (`registerSkillHooks.ts:35-43`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub remove_on_success: bool,
}

#[derive(Clone, Debug)]
pub struct SessionHookMatcher {
    pub matcher: String,
    pub skill_root: Option<String>,
    pub hooks: Vec<SessionHookEntry>,
}

/// `SessionDerivedHookMatcher` (`sessionHooks.ts:271-275`) — function hooks are
/// filtered out because they cannot be represented as [`HookCommand`].
#[derive(Clone, Debug)]
pub struct SessionDerivedHookMatcher {
    pub matcher: String,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub skill_root: Option<String>,
    pub hooks: Vec<SessionHook>,
}

#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FunctionHookMatcher {
    pub matcher: String,
    pub hooks: Vec<FunctionHook>,
}

/// `isHookEqual` (`hooksSettings.ts:33-65`), on this module's hook model.
///
/// Identity is the hook type, then the content field, shell and `if`
/// condition; **timeout is not part of identity**. For command hooks legacy
/// compares the raw `command` text and `shell ?? DEFAULT_HOOK_SHELL`; this
/// port compares [`HookCommand::command_text`] (the unwrapped command) and the
/// resolved shell. HTTP hooks compare their URL; prompt/agent hooks are not
/// representable as [`HookCommand`] here (see the agent-hook gap in
/// `R1214`) and are not stored. Function hooks have **no** stable identity, so
/// two function hooks never compare equal (`:61-63`).
pub fn session_hook_equal(a: &SessionHook, b: &SessionHook) -> bool {
    match (a, b) {
        (SessionHook::Command(a), SessionHook::Command(b)) => {
            if a.kind != b.kind {
                return false;
            }
            match a.kind {
                HookKind::Http => a.http_url == b.http_url && a.if_condition == b.if_condition,
                HookKind::Prompt | HookKind::Agent => {
                    a.prompt == b.prompt && a.model == b.model && a.if_condition == b.if_condition
                }
                HookKind::Command => {
                    a.command_text() == b.command_text()
                        && a.shell == b.shell
                        && a.if_condition == b.if_condition
                }
            }
        }
        _ => false,
    }
}

/// Milliseconds since the Unix epoch, for the `Date.now()` values in
/// `addFunctionHook`'s generated id and `PendingAsyncHook.startTime`.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Session-scoped hook store, mirroring `AppState.sessionHooks`
/// (`sessionHooks.ts:62`). Legacy keeps a `Map` so `.set`/`.delete` keep the
/// container identity; Rust callers mutably borrow the store, which is the
/// same "no listener fires" property.
#[derive(Clone, Debug, Default)]
pub struct SessionHooks {
    sessions: BTreeMap<String, BTreeMap<HookEvent, Vec<SessionHookMatcher>>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionHooks {
    pub fn new() -> Self {
        Self::default()
    }

    /// `addHookToSession` (`sessionHooks.ts:167-216`): append to the existing
    /// matcher with the same `(matcher, skillRoot)` pair, else create one.
    pub fn add_session_hook(
        &mut self,
        session_id: &str,
        event: HookEvent,
        matcher: &str,
        hook: SessionHook,
        skill_root: Option<&str>,
        remove_on_success: bool,
    ) {
        let events = self.sessions.entry(session_id.to_owned()).or_default();
        let matchers = events.entry(event).or_default();
        let entry = SessionHookEntry {
            hook,
            remove_on_success,
        };
        if let Some(existing) = matchers.iter_mut().find(|existing| {
            existing.matcher == matcher && existing.skill_root.as_deref() == skill_root
        }) {
            existing.hooks.push(entry);
        } else {
            matchers.push(SessionHookMatcher {
                matcher: matcher.to_owned(),
                skill_root: skill_root.map(str::to_owned),
                hooks: vec![entry],
            });
        }
    }

    /// `addFunctionHook` (`sessionHooks.ts:93-115`) — id and 5000 ms default
    /// included. The generated id matches legacy's `function-hook-<ts>-<rand>`
    /// shape (the random half is a UUID here).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn add_function_hook(
        &mut self,
        session_id: &str,
        event: HookEvent,
        matcher: &str,
        error_message: &str,
        timeout: Option<Duration>,
        id: Option<&str>,
    ) -> String {
        let id = id.map(str::to_owned).unwrap_or_else(|| {
            format!("function-hook-{}-{}", now_millis(), crate::api::new_uuid())
        });
        let hook = SessionHook::Function(FunctionHook {
            id: id.clone(),
            // `options?.timeout || 5000`: a zero timeout is falsy in JS, so it
            // falls back to the same default as an absent one.
            timeout: timeout
                .filter(|timeout| !timeout.is_zero())
                .unwrap_or(Duration::from_millis(5000)),
            error_message: error_message.to_owned(),
        });
        self.add_session_hook(session_id, event, matcher, hook, None, false);
        id
    }

    /// `removeFunctionHook` (`sessionHooks.ts:120-162`).
    pub fn remove_function_hook(&mut self, session_id: &str, event: HookEvent, hook_id: &str) {
        let Some(events) = self.sessions.get_mut(session_id) else {
            return;
        };
        let Some(matchers) = events.get_mut(&event) else {
            return;
        };
        for matcher in matchers.iter_mut() {
            matcher.hooks.retain(|entry| match &entry.hook {
                SessionHook::Function(function) => function.id != hook_id,
                SessionHook::Command(_) => true,
            });
        }
        matchers.retain(|matcher| !matcher.hooks.is_empty());
        if matchers.is_empty() {
            events.remove(&event);
        }
    }

    /// `removeSessionHook` (`sessionHooks.ts:225-268`).
    pub fn remove_session_hook(&mut self, session_id: &str, event: HookEvent, hook: &SessionHook) {
        let Some(events) = self.sessions.get_mut(session_id) else {
            return;
        };
        let Some(matchers) = events.get_mut(&event) else {
            return;
        };
        for matcher in matchers.iter_mut() {
            matcher
                .hooks
                .retain(|entry| !session_hook_equal(&entry.hook, hook));
        }
        matchers.retain(|matcher| !matcher.hooks.is_empty());
        if matchers.is_empty() {
            events.remove(&event);
        }
    }

    /// `getSessionHooks` (`sessionHooks.ts:302-330`): function hooks excluded.
    pub fn get_session_hooks(
        &self,
        session_id: &str,
        event: Option<HookEvent>,
    ) -> BTreeMap<HookEvent, Vec<SessionDerivedHookMatcher>> {
        let mut result = BTreeMap::new();
        let Some(by_event) = self.sessions.get(session_id) else {
            return result;
        };
        let events: Vec<HookEvent> = match event {
            Some(event) => vec![event],
            None => HookEvent::ALL.to_vec(),
        };
        for event in events {
            let Some(matchers) = by_event.get(&event) else {
                continue;
            };
            let derived: Vec<SessionDerivedHookMatcher> = matchers
                .iter()
                .map(|matcher| SessionDerivedHookMatcher {
                    matcher: matcher.matcher.clone(),
                    skill_root: matcher.skill_root.clone(),
                    hooks: matcher
                        .hooks
                        .iter()
                        .filter(|entry| matches!(entry.hook, SessionHook::Command(_)))
                        .map(|entry| entry.hook.clone())
                        .collect(),
                })
                .collect();
            if !derived.is_empty() {
                result.insert(event, derived);
            }
        }
        result
    }

    /// `getSessionFunctionHooks` (`sessionHooks.ts:345-392`).
    pub fn get_session_function_hooks(
        &self,
        session_id: &str,
        event: Option<HookEvent>,
    ) -> BTreeMap<HookEvent, Vec<FunctionHookMatcher>> {
        let mut result = BTreeMap::new();
        let Some(by_event) = self.sessions.get(session_id) else {
            return result;
        };
        let events: Vec<HookEvent> = match event {
            Some(event) => vec![event],
            None => HookEvent::ALL.to_vec(),
        };
        for event in events {
            let Some(matchers) = by_event.get(&event) else {
                continue;
            };
            let derived: Vec<FunctionHookMatcher> = matchers
                .iter()
                .map(|matcher| FunctionHookMatcher {
                    matcher: matcher.matcher.clone(),
                    hooks: matcher
                        .hooks
                        .iter()
                        .filter_map(|entry| match &entry.hook {
                            SessionHook::Function(function) => Some(function.clone()),
                            SessionHook::Command(_) => None,
                        })
                        .collect(),
                })
                .filter(|matcher| !matcher.hooks.is_empty())
                .collect();
            if !derived.is_empty() {
                result.insert(event, derived);
            }
        }
        result
    }

    /// `getSessionHookCallback` (`sessionHooks.ts:397-430`): the full entry,
    /// including `remove_on_success`. An empty `matcher` argument skips the
    /// matcher check (`matcherEntry.matcher === matcher || matcher === ''`).
    pub fn get_session_hook_callback(
        &self,
        session_id: &str,
        event: HookEvent,
        matcher: &str,
        hook: &SessionHook,
    ) -> Option<&SessionHookEntry> {
        let matchers = self.sessions.get(session_id)?.get(&event)?;
        for matcher_entry in matchers {
            if matcher_entry.matcher == matcher || matcher.is_empty() {
                if let Some(entry) = matcher_entry
                    .hooks
                    .iter()
                    .find(|entry| session_hook_equal(&entry.hook, hook))
                {
                    return Some(entry);
                }
            }
        }
        None
    }

    /// Invoke legacy's `onHookSuccess` for one hook: a `once: true` entry is
    /// removed after a successful run (`registerSkillHooks.ts:35-43`).
    /// Returns whether the hook was removed.
    pub fn on_hook_success(
        &mut self,
        session_id: &str,
        event: HookEvent,
        matcher: &str,
        hook: &SessionHook,
    ) -> bool {
        let Some(entry) = self.get_session_hook_callback(session_id, event, matcher, hook) else {
            return false;
        };
        if !entry.remove_on_success {
            return false;
        }
        self.remove_session_hook(session_id, event, hook);
        true
    }

    /// Whether `hook` is already registered under `session_id`'s
    /// `(event, matcher, skill_root)` entry.
    ///
    /// Legacy has no such predicate: `addHookToSession`
    /// (`sessionHooks.ts:167-216`) appends unconditionally. This is the lookup
    /// [`register_session_hooks`] uses to make a repeated registration
    /// idempotent instead of running the same hook twice; the matcher and
    /// skill-root pair is the same key `addHookToSession` groups on
    /// (`:181-183`).
    pub fn contains_session_hook(
        &self,
        session_id: &str,
        event: HookEvent,
        matcher: &str,
        hook: &SessionHook,
        skill_root: Option<&str>,
    ) -> bool {
        let Some(matchers) = self
            .sessions
            .get(session_id)
            .and_then(|events| events.get(&event))
        else {
            return false;
        };
        matchers.iter().any(|entry| {
            entry.matcher == matcher
                && entry.skill_root.as_deref() == skill_root
                && entry
                    .hooks
                    .iter()
                    .any(|existing| session_hook_equal(&existing.hook, hook))
        })
    }

    /// Push one session's registered command hooks into the runner that actually
    /// executes hooks, and report how many were added.
    ///
    /// Legacy merges `getSessionHooks(...)` into the hook set at every
    /// `execute*Hooks` call site (`src/utils/hooks.ts`); [`ProcessHooks`] holds
    /// its hooks as one flat per-event list, so this is the bridge that makes a
    /// registered session hook fire. The matcher text sits on the matcher entry
    /// here and on the hook there, so a hook with no matcher of its own inherits
    /// its entry's text; a hook carrying an `if` condition keeps it (legacy's
    /// `if` and matcher are mutually exclusive and [`load_hooks_settings`]
    /// rejects the combination).
    ///
    /// Applying also records where this session tier starts
    /// ([`ProcessHooks::commands_before_registered`]) for every event that
    /// receives at least one command: legacy appends that tier after the
    /// snapshot and the registered matchers (`src/utils/hooks.ts:1541-1545`),
    /// and a call site that must run registered hooks in between needs the
    /// boundary.
    pub fn apply_to(&self, session_id: &str, target: &mut ProcessHooks) -> usize {
        let mut applied = 0;
        for (event, matchers) in self.get_session_hooks(session_id, None) {
            // Legacy appends the session tier after the snapshot and registered
            // tiers (`src/utils/hooks.ts:1541-1545`); record where that append
            // starts so a caller that interleaves the registered hooks can keep
            // the order. `or_insert` keeps the first boundary when another
            // session appends a second time.
            let start = target.commands_for(event).len();
            let mut appended = false;
            for matcher in matchers {
                for hook in matcher.hooks {
                    let SessionHook::Command(mut command) = hook else {
                        continue;
                    };
                    if command.matcher.is_none()
                        && command.if_condition.is_none()
                        && !matcher.matcher.is_empty()
                    {
                        command = command.matcher(matcher.matcher.clone());
                    }
                    target.add_command(event, command);
                    applied += 1;
                    appended = true;
                }
            }
            if appended {
                target.session_tier_start.entry(event).or_insert(start);
            }
        }
        applied
    }

    /// `clearSessionHooks` (`sessionHooks.ts:437-447`).
    pub fn clear_session_hooks(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }
}

/// The process-level home of the session-hook store.
///
/// Legacy keeps one store per app: `AppState.sessionHooks`
/// (`src/state/AppStateStore.ts:231`, initialised to `new Map()` at `:541`,
/// typed `SessionHooksState` = `Map<string, SessionStore>` at
/// `src/utils/hooks/sessionHooks.ts:62`). Every `execute*Hooks` call site reads
/// it out of the app state, and it lives exactly as long as the process does.
///
/// This CLI has the same one-store-per-process shape but threads the store
/// explicitly, so a registrar that builds its own [`SessionHooks`] registers
/// into a container nothing reads. This static IS that container: register
/// through [`with_session_hooks`] and the entry outlives the call.
///
/// `None` is legacy's "nothing registered on this store yet" — every access
/// creates the store on demand — and [`clear_session_hooks_process`] puts it
/// back.
static SESSION_HOOKS: Mutex<Option<SessionHooks>> = Mutex::new(None);

/// Legacy's `registerHookCallbacks` store for the two worktree events
/// (`src/bootstrap/state.ts:1419-1434`): process-level, written by the SDK
/// `initialize` request (`print.ts:4435-4448`) and read by every worktree
/// hook arm. [`ProcessHooks`] carries one slot per event, so the store does
/// too; a second registration replaces the first, as legacy's merge does for
/// a re-sent `initialize`.
static REGISTERED_WORKTREE_CALLBACKS: Mutex<(
    Option<WorktreeCreateHookCallback>,
    Option<WorktreeRemoveHookCallback>,
)> = Mutex::new((None, None));

/// Install the process's registered `WorktreeCreate` / `WorktreeRemove`
/// callbacks. `None` leaves that event's slot unchanged.
pub fn register_worktree_hook_callbacks(
    create: Option<WorktreeCreateHookCallback>,
    remove: Option<WorktreeRemoveHookCallback>,
) {
    let mut guard = REGISTERED_WORKTREE_CALLBACKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if create.is_some() {
        guard.0 = create;
    }
    if remove.is_some() {
        guard.1 = remove;
    }
}

/// Copy the registered worktree callbacks onto `runner`, the
/// `getRegisteredHooks()` read the worktree arms make (`hooks.ts:4913`,
/// `:4970-4976`).
pub fn apply_registered_worktree_callbacks(runner: &mut ProcessHooks) {
    let guard = REGISTERED_WORKTREE_CALLBACKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(create) = guard.0.clone() {
        runner.set_worktree_create_callback(create);
    }
    if let Some(remove) = guard.1.clone() {
        runner.set_worktree_remove_callback(remove);
    }
}

/// Drop both registered worktree callbacks (test teardown).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_registered_worktree_callbacks() {
    *REGISTERED_WORKTREE_CALLBACKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = (None, None);
}

/// Run `f` against the process-level [`SessionHooks`] store, creating it on
/// first use: the Rust stand-in for legacy's `setAppState(prev => ...)` access
/// to `AppState.sessionHooks` (`src/state/AppStateStore.ts:231`).
///
/// This is the only way to reach the store, so no caller holds the guard past
/// the closure. A poisoned lock is recovered rather than propagated: the store
/// is one plain value with no cross-entry invariant, and a panic in an
/// unrelated test must not turn every later hook registration in this process
/// into a panic.
pub fn with_session_hooks<R>(f: impl FnOnce(&mut SessionHooks) -> R) -> R {
    let mut guard = match SESSION_HOOKS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    f(guard.get_or_insert_with(SessionHooks::new))
}

/// Drop every session's hooks from the process-level store — the teardown
/// legacy gets for free when its `AppState` goes away.
///
/// Not the same thing as `clearSessionHooks(setAppState, sessionId)`
/// (`src/utils/hooks/sessionHooks.ts:437-447`), which clears ONE session and is
/// modelled by [`SessionHooks::clear_session_hooks`]; call that through
/// [`with_session_hooks`] to scope a clear to a single id.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_session_hooks_process() {
    let mut guard = match SESSION_HOOKS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    *guard = None;
}

/// One matcher handed to the session store from frontmatter/skill loading.
#[derive(Clone, Debug)]
pub struct FrontmatterHookMatcher {
    pub event: HookEvent,
    pub matcher: Option<String>,
    pub hooks: Vec<HookCommand>,
}

/// `registerFrontmatterHooks` (`registerFrontmatterHooks.ts:18-67`).
///
/// For agents, `Stop` becomes `SubagentStop` because subagents trigger
/// `SubagentStop`, not `Stop` (`:37-45`). Returns the number of registered
/// hooks, which is what the legacy debug log reports (`:62-66`).
pub fn register_frontmatter_hooks(
    store: &mut SessionHooks,
    session_id: &str,
    matchers: &[FrontmatterHookMatcher],
    is_agent: bool,
) -> usize {
    let mut count = 0;
    for entry in matchers {
        let target = if is_agent && entry.event == HookEvent::Stop {
            HookEvent::SubagentStop
        } else {
            entry.event
        };
        let matcher = entry.matcher.as_deref().unwrap_or("");
        for hook in &entry.hooks {
            store.add_session_hook(
                session_id,
                target,
                matcher,
                SessionHook::Command(hook.clone()),
                None,
                false,
            );
            count += 1;
        }
    }
    count
}

/// `registerSkillHooks` (`registerSkillHooks.ts:20-64`).
///
/// `skillRoot` is preserved so the executor can expose `CLAUDE_PLUGIN_ROOT`;
/// a `once: true` hook is removed through [`SessionHooks::on_hook_success`]
/// after its first successful execution.
pub fn register_skill_hooks(
    store: &mut SessionHooks,
    session_id: &str,
    matchers: &[FrontmatterHookMatcher],
    skill_root: Option<&str>,
) -> usize {
    let mut count = 0;
    for entry in matchers {
        let matcher = entry.matcher.as_deref().unwrap_or("");
        for hook in &entry.hooks {
            store.add_session_hook(
                session_id,
                entry.event,
                matcher,
                SessionHook::Command(hook.clone()),
                skill_root,
                hook.once,
            );
            count += 1;
        }
    }
    count
}

/// Group a frontmatter `hooks:` document into the matcher entries the
/// registrars consume.
///
/// This is the missing production link between the frontmatter pipeline and
/// [`register_session_hooks`]: `skills.rs` hands over the parsed
/// `hooks:` value (`SkillInvocation::hooks`), and legacy's
/// `parseHooksFromFrontmatter` → `registerSkillHooks` path registers exactly
/// these entries. [`load_hooks_settings`] is the shared parser, so the schema
/// rules (matcher, `if`, `once`, shell, HTTP policy) are the same ones settings
/// hooks use; it flattens the matcher text onto each hook, and this function
/// folds it back into legacy's `(event, matcher)` entries.
///
/// Two legacy properties are preserved. Entries come back in `HOOK_EVENTS`
/// order, then declaration order (`registerFrontmatterHooks.ts:31-59`,
/// `registerSkillHooks.ts:29-57`). And two matcher configs that name the same
/// matcher text land in ONE entry, which is what `addHookToSession`'s
/// `findIndex(m => m.matcher === matcher && m.skillRoot === skillRoot)` does
/// (`sessionHooks.ts:181-183`).
///
/// A `prompt` / `agent` hook in *bare* frontmatter stays unregistered, exactly
/// as [`load_hooks_settings`] already reports it for plugin and skill
/// frontmatter (`UnsupportedHook`): this CLI has no model runner for them at
/// parse time. An invalid document is an `Err`, and callers that want legacy's
/// "drop the block, keep the skill" behavior treat that as "no hooks".
pub fn frontmatter_matchers(value: &Value) -> Result<Vec<FrontmatterHookMatcher>> {
    let hooks = load_hooks_settings(value)?;
    let mut matchers: Vec<FrontmatterHookMatcher> = Vec::new();
    for event in HookEvent::ALL {
        for hook in hooks.commands_for(event) {
            let matcher = hook.matcher.clone().unwrap_or_default();
            match matchers.iter_mut().find(|existing| {
                existing.event == event
                    && existing.matcher.as_deref().unwrap_or_default() == matcher
            }) {
                Some(existing) => existing.hooks.push(hook.clone()),
                None => matchers.push(FrontmatterHookMatcher {
                    event,
                    matcher: hook.matcher.clone(),
                    hooks: vec![hook.clone()],
                }),
            }
        }
    }
    Ok(matchers)
}

/// One frontmatter hook source: legacy
/// `registerFrontmatterHooks(setAppState, sessionId, hooks, sourceName, isAgent)`
/// (`registerFrontmatterHooks.ts:18-24`) or
/// `registerSkillHooks(setAppState, sessionId, hooks, skillName, skillRoot)`
/// (`registerSkillHooks.ts:20-26`).
///
/// The difference between the two legacy registrars is this struct rather than
/// a flag each call site has to remember: [`FrontmatterHookSource::agent`]
/// scopes the hooks to the AGENT id and converts `Stop` to `SubagentStop`,
/// while [`FrontmatterHookSource::skill`] scopes them to the SESSION id and
/// keeps the skill root so the executor can expose `CLAUDE_PLUGIN_ROOT`.
#[derive(Clone, Copy, Debug)]
pub struct FrontmatterHookSource<'a> {
    pub session_id: &'a str,
    pub matchers: &'a [FrontmatterHookMatcher],
    /// `skillRoot`. Always `None` for agents: legacy's agent call site passes
    /// no skill root (`runAgent.ts:568-575`).
    pub skill_root: Option<&'a str>,
    /// Legacy `isAgent`: converts `Stop` hooks to `SubagentStop`.
    pub is_agent: bool,
}

impl<'a> FrontmatterHookSource<'a> {
    pub fn agent(session_id: &'a str, matchers: &'a [FrontmatterHookMatcher]) -> Self {
        Self {
            session_id,
            matchers,
            skill_root: None,
            is_agent: true,
        }
    }

    pub fn skill(
        session_id: &'a str,
        matchers: &'a [FrontmatterHookMatcher],
        skill_root: Option<&'a str>,
    ) -> Self {
        Self {
            session_id,
            matchers,
            skill_root,
            is_agent: false,
        }
    }
}

/// What [`register_session_hooks`] did, so a host can emit legacy's
/// "Registered N hook(s)" debug line (`registerFrontmatterHooks.ts:62-66`,
/// `registerSkillHooks.ts:59-63`) without re-deriving the count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionHookRegistration {
    /// Hooks written into the session container.
    pub registered: usize,
    /// Hooks the container already held and skipped — see
    /// [`register_session_hooks`].
    pub already_present: usize,
}

/// The matcher entries of `source` the store does not hold yet.
///
/// The `Stop` → `SubagentStop` conversion is applied here as well as in
/// [`register_frontmatter_hooks`], so the identity lookup sees the event the
/// hook would actually be stored under.
fn absent_matchers(
    store: &SessionHooks,
    source: &FrontmatterHookSource<'_>,
    registration: &mut SessionHookRegistration,
) -> Vec<FrontmatterHookMatcher> {
    let mut pending = Vec::new();
    for entry in source.matchers {
        let event = if source.is_agent && entry.event == HookEvent::Stop {
            HookEvent::SubagentStop
        } else {
            entry.event
        };
        let matcher = entry.matcher.as_deref().unwrap_or("");
        let mut hooks = Vec::new();
        for hook in &entry.hooks {
            if store.contains_session_hook(
                source.session_id,
                event,
                matcher,
                &SessionHook::Command(hook.clone()),
                source.skill_root,
            ) {
                registration.already_present += 1;
            } else {
                hooks.push(hook.clone());
            }
        }
        if !hooks.is_empty() {
            pending.push(FrontmatterHookMatcher {
                event: entry.event,
                matcher: entry.matcher.clone(),
                hooks,
            });
        }
    }
    pending
}

/// Register the frontmatter hooks of an agent run and/or a skill invocation into
/// one session container, and report what was written.
///
/// This is the single production entry point for both registrars: it is the
/// composition of `registerFrontmatterHooks` (`runAgent.ts:557-575`) and
/// `registerSkillHooks` (`processSlashCommand.tsx:871-878`), which legacy calls
/// from two unrelated places, and it forwards to
/// [`register_frontmatter_hooks`] / [`register_skill_hooks`] so those keep their
/// legacy semantics — `Stop` → `SubagentStop` for agents, skill root and
/// `once`-removal for skills, and matcher grouping by
/// `(matcher, skillRoot)`.
///
/// DEDUPE (deliberate divergence): legacy's `addHookToSession`
/// (`sessionHooks.ts:167-216`) appends unconditionally, so invoking the same
/// skill twice in one session registers its hooks twice and runs each of them
/// twice. A registration that is already present is skipped here instead —
/// identity is [`session_hook_equal`] inside the same `(event, matcher,
/// skill_root)` entry — and counted in
/// [`SessionHookRegistration::already_present`]. A host that wants legacy's
/// duplicate behavior calls the two low-level registrars directly.
///
/// Lifecycle: the container is in-memory only and `session_id`-scoped. Legacy
/// clears an agent's hooks when the run ends (`clearSessionHooks(rootSetAppState,
/// agentId)`, `runAgent.ts:816-822`) via [`SessionHooks::clear_session_hooks`];
/// a skill's hooks live for the whole session that registered them.
pub fn register_session_hooks(
    store: &mut SessionHooks,
    agent_frontmatter: Option<&FrontmatterHookSource<'_>>,
    skill_frontmatter: Option<&FrontmatterHookSource<'_>>,
) -> SessionHookRegistration {
    let mut registration = SessionHookRegistration::default();
    if let Some(source) = agent_frontmatter {
        let pending = absent_matchers(store, source, &mut registration);
        registration.registered +=
            register_frontmatter_hooks(store, source.session_id, &pending, source.is_agent);
    }
    if let Some(source) = skill_frontmatter {
        let pending = absent_matchers(store, source, &mut registration);
        registration.registered +=
            register_skill_hooks(store, source.session_id, &pending, source.skill_root);
    }
    registration
}

// ---------------------------------------------------------------------------
// fileChangedWatcher.ts — the pure watch-set half
// ---------------------------------------------------------------------------

/// `resolveWatchPaths` (`fileChangedWatcher.ts:48-65`): split each
/// `FileChanged` matcher on `|`, trim, drop empties, resolve relative names
/// against the cwd, then append the dynamic paths. The order is legacy's —
/// static matcher order, then dynamic order — because that is the array
/// `chokidar.watch` receives.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_file_watch_paths(
    file_changed_matchers: &[Option<String>],
    cwd: &Path,
    dynamic_paths: &[String],
) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for matcher in file_changed_matchers.iter().flatten() {
        for name in matcher.split('|').map(str::trim) {
            if name.is_empty() {
                continue;
            }
            let name_path = Path::new(name);
            let resolved = if name_path.is_absolute() {
                name_path.to_path_buf()
            } else {
                cwd.join(name_path)
            };
            let text = resolved.to_string_lossy().into_owned();
            if !paths.contains(&text) {
                paths.push(text);
            }
        }
    }
    for path in dynamic_paths {
        if !paths.contains(path) {
            paths.push(path.clone());
        }
    }
    paths
}

/// `updateWatchPaths`'s equality gate (`fileChangedWatcher.ts:108-120`):
/// restart only when the SORTED set differs. Legacy sorts before comparing but
/// keeps the original order for the watcher.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn watch_paths_require_restart(current_sorted: &[String], next: &[String]) -> bool {
    let mut sorted = next.to_vec();
    sorted.sort();
    sorted != current_sorted
}

/// `initializeFileChangedWatcher`'s / `onCwdChangedForHooks`'s gate
/// (`fileChangedWatcher.ts:33-36`, `:140-144`): env hooks exist only when
/// `CwdChanged` or `FileChanged` has at least one matcher.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn config_has_env_hooks(has_cwd_changed: bool, has_file_changed: bool) -> bool {
    has_cwd_changed || has_file_changed
}

// ---------------------------------------------------------------------------
// fileChangedWatcher.ts — the live watch service
// ---------------------------------------------------------------------------

/// Poll cadence of [`FileWatchService`]. Legacy's chokidar options are
/// `pollInterval: 200, stabilityThreshold: 500`
/// (`fileChangedWatcher.ts:70-74`); this service polls metadata instead of
/// holding directory handles, so 250 ms keeps both edges of that window in
/// order without a per-change settle timer.
pub const FILE_WATCH_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileWatchEventKind {
    Add,
    Change,
    Unlink,
}

impl FileWatchEventKind {
    /// The `event` field of `FileChangedHookInput` (`hooks.ts:4278-4292`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Change => "change",
            Self::Unlink => "unlink",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileWatchEvent {
    pub path: String,
    pub kind: FileWatchEventKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileSignature {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

fn file_signature(path: &Path) -> Option<FileSignature> {
    fs::metadata(path).ok().map(|metadata| FileSignature {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

#[derive(Default)]
struct WatchState {
    paths: Vec<String>,
    signatures: BTreeMap<String, Option<FileSignature>>,
}

impl WatchState {
    /// Adopt `paths`, capturing the current signature of every newly watched
    /// path so pre-existing content is not reported as an `add` — chokidar's
    /// `ignoreInitial: true` (`fileChangedWatcher.ts:71`).
    fn set_paths(&mut self, paths: Vec<String>) -> bool {
        if self.paths == paths {
            return false;
        }
        self.paths = paths;
        self.signatures
            .retain(|path, _| self.paths.iter().any(|watched| watched == path));
        for path in &self.paths {
            self.signatures
                .entry(path.clone())
                .or_insert_with(|| file_signature(Path::new(path)));
        }
        true
    }

    /// Diff every watched path against the previous poll. A missing path keeps
    /// a `None` signature, so its first appearance is an `add` and its
    /// disappearance is an `unlink`, exactly the three events
    /// `fileChangedWatcher.ts:76-78` subscribes to.
    fn poll(&mut self) -> Vec<FileWatchEvent> {
        let mut events = Vec::new();
        for path in &self.paths {
            let current = file_signature(Path::new(path));
            let previous = self
                .signatures
                .insert(path.clone(), current.clone())
                .unwrap_or(None);
            let kind = match (&previous, &current) {
                (None, Some(_)) => Some(FileWatchEventKind::Add),
                (Some(_), None) => Some(FileWatchEventKind::Unlink),
                (Some(before), Some(after)) if before != after => Some(FileWatchEventKind::Change),
                _ => None,
            };
            if let Some(kind) = kind {
                events.push(FileWatchEvent {
                    path: path.clone(),
                    kind,
                });
            }
        }
        events
    }
}

/// A real filesystem watcher for the `FileChanged` watch set.
///
/// `fileChangedWatcher.ts:66-80` uses chokidar; this build has no watcher
/// dependency, so the service polls `std::fs::metadata` on a background thread.
/// It is an OS-level observation of the real tree (a `notify`-style watch is
/// only an optimization of the same metadata), it starts on the first
/// `watchPaths` a hook reports, and it stays alive for the session instead of
/// being dropped with the result.
pub struct FileWatchService {
    state: Arc<Mutex<WatchState>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FileWatchService {
    pub fn start<F>(paths: Vec<String>, poll_interval: Duration, mut on_event: F) -> Self
    where
        F: FnMut(FileWatchEvent) + Send + 'static,
    {
        let mut state = WatchState::default();
        state.set_paths(paths);
        let state = Arc::new(Mutex::new(state));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                thread::sleep(poll_interval);
                if thread_stop.load(Ordering::Acquire) {
                    break;
                }
                let events = match thread_state.lock() {
                    Ok(mut state) => state.poll(),
                    Err(poisoned) => poisoned.into_inner().poll(),
                };
                for event in events {
                    on_event(event);
                }
            }
        });
        Self {
            state,
            stop,
            thread: Some(thread),
        }
    }

    /// Replace the watched set. Returns false when the set is unchanged, the
    /// gate `updateWatchPaths` applies (`fileChangedWatcher.ts:108-120`).
    pub fn set_paths(&self, paths: Vec<String>) -> bool {
        match self.state.lock() {
            Ok(mut state) => state.set_paths(paths),
            Err(poisoned) => poisoned.into_inner().set_paths(paths),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn watched_paths(&self) -> Vec<String> {
        match self.state.lock() {
            Ok(state) => state.paths.clone(),
            Err(poisoned) => poisoned.into_inner().paths.clone(),
        }
    }
}

impl Drop for FileWatchService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ---------------------------------------------------------------------------
// AsyncHookRegistry.ts — the plain `async` hook registry
// ---------------------------------------------------------------------------

/// `asyncResponse.asyncTimeout || 15000` (`AsyncHookRegistry.ts:51`).
pub const DEFAULT_ASYNC_HOOK_TIMEOUT_MS: u64 = 15_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsyncHookStatus {
    Running,
    Completed,
    Killed,
}

/// `PendingAsyncHook` (`AsyncHookRegistry.ts:12-25`), without the live
/// `ShellCommand` handle: the background runner owns the process, and this
/// registry owns the drainable result legacy reads through `taskOutput`.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingAsyncHook {
    pub process_id: String,
    pub hook_id: String,
    pub hook_name: String,
    pub hook_event: String,
    pub tool_name: Option<String>,
    pub plugin_id: Option<String>,
    pub start_time_ms: u64,
    pub timeout_ms: u64,
    pub command: String,
    pub response_attachment_sent: bool,
    pub status: AsyncHookStatus,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
}

/// One drained `SyncHookJSONOutput`, the payload
/// `getAsyncHookResponseAttachments` turns into an `async_hook_response`
/// attachment (`attachments.ts:3462`).
#[derive(Clone, Debug, PartialEq)]
pub struct AsyncHookResponse {
    pub process_id: String,
    pub response: Value,
    pub hook_name: String,
    pub hook_event: String,
    pub tool_name: Option<String>,
    pub plugin_id: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
}

/// Mirror of `checkForAsyncHookResponses`'s two effects
/// (`AsyncHookRegistry.ts:113-268`): the drained responses plus the
/// SessionStart flag that makes the caller invalidate the session env cache.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AsyncHookCheck {
    pub responses: Vec<AsyncHookResponse>,
    pub session_start_completed: bool,
}

/// Module-global `pendingHooks` (`AsyncHookRegistry.ts:28`), keyed by process
/// id with insertion order preserved like a JS `Map`.
#[derive(Debug, Default)]
pub struct AsyncHookRegistry {
    pending: BTreeMap<String, PendingAsyncHook>,
    order: Vec<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AsyncHookRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// `registerPendingAsyncHook` (`AsyncHookRegistry.ts:30-83`).
    pub fn register(&mut self, hook: PendingAsyncHook) {
        if !self.pending.contains_key(&hook.process_id) {
            self.order.push(hook.process_id.clone());
        }
        self.pending.insert(hook.process_id.clone(), hook);
    }

    /// `getPendingAsyncHooks` (`:85-89`): not-yet-delivered entries only.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn get_pending(&self) -> Vec<PendingAsyncHook> {
        self.order
            .iter()
            .filter_map(|id| self.pending.get(id))
            .filter(|hook| !hook.response_attachment_sent)
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// The background runner's completion callback. `status` distinguishes a
    /// normal exit from a killed process (`shellCommand.status === 'killed'`).
    pub fn complete(
        &mut self,
        process_id: &str,
        status: AsyncHookStatus,
        stdout: &str,
        stderr: &str,
        exit_code: Option<i32>,
    ) {
        if let Some(hook) = self.pending.get_mut(process_id) {
            hook.status = status;
            hook.stdout = stdout.to_owned();
            hook.stderr = stderr.to_owned();
            hook.exit_code = exit_code;
        }
    }

    pub fn kill(&mut self, process_id: &str) {
        if let Some(hook) = self.pending.get_mut(process_id) {
            hook.status = AsyncHookStatus::Killed;
        }
    }

    /// `checkForAsyncHookResponses` (`:113-268`).
    ///
    /// * a killed or stdout-less completed hook is removed without a response;
    /// * a completed hook whose stdout holds a non-`async` JSON document yields
    ///   one response and is removed (`finalizeHook` runs before removal in
    ///   legacy; the caller emits the response frame);
    /// * a running hook stays pending.
    ///
    /// `session_start_completed` is legacy's post-loop cache invalidation
    /// trigger (`:257-262`).
    pub fn check_for_responses(&mut self) -> AsyncHookCheck {
        let mut check = AsyncHookCheck::default();
        let ids: Vec<String> = self.order.clone();
        for process_id in ids {
            let Some(hook) = self.pending.get(&process_id) else {
                continue;
            };
            // `shellCommand.status === 'killed'` removes the entry without a
            // response, and a still-running hook stays pending
            // (`AsyncHookRegistry.ts:162-181`).
            match hook.status {
                AsyncHookStatus::Killed => {
                    self.remove(&process_id);
                    continue;
                }
                AsyncHookStatus::Running => continue,
                AsyncHookStatus::Completed => {}
            }
            if hook.response_attachment_sent || hook.stdout.trim().is_empty() {
                self.remove(&process_id);
                continue;
            }
            let response = parse_sync_hook_response(&hook.stdout);
            let is_session_start = hook.hook_event == HookEvent::SessionStart.as_str();
            check.responses.push(AsyncHookResponse {
                process_id: process_id.clone(),
                response,
                hook_name: hook.hook_name.clone(),
                hook_event: hook.hook_event.clone(),
                tool_name: hook.tool_name.clone(),
                plugin_id: hook.plugin_id.clone(),
                stdout: hook.stdout.clone(),
                stderr: hook.stderr.clone(),
                exit_code: hook.exit_code,
            });
            check.session_start_completed |= is_session_start;
            self.remove(&process_id);
        }
        check
    }

    /// `removeDeliveredAsyncHooks` (`:270-279`): only already-delivered
    /// entries are removed.
    pub fn remove_delivered(&mut self, process_ids: &[String]) {
        for process_id in process_ids {
            if self
                .pending
                .get(process_id)
                .is_some_and(|hook| hook.response_attachment_sent)
            {
                self.remove(process_id);
            }
        }
    }

    /// `finalizePendingAsyncHooks` (`:281-301`): completed hooks report their
    /// exit code, everything else is killed and reported as `cancelled`
    /// (exit code 1) before the registry is cleared.
    pub fn finalize_pending(&mut self) -> Vec<AsyncHookResponse> {
        let mut responses = Vec::new();
        let ids: Vec<String> = self.order.clone();
        for process_id in ids {
            let Some(hook) = self.pending.get(&process_id).cloned() else {
                continue;
            };
            // Completed hooks finalize with their own code; everything else is
            // killed first and finalized as `cancelled` with exit code 1
            // (`AsyncHookRegistry.ts:285-297`). The response frame's
            // `outcome` is derived from this code by the caller:
            // `exitCode === 0 ? 'success' : 'error'`, and the cancelled arm is
            // the `kill()` + exit-1 path.
            let exit_code = if hook.status == AsyncHookStatus::Completed {
                hook.exit_code.unwrap_or(0)
            } else {
                1
            };
            responses.push(AsyncHookResponse {
                process_id: process_id.clone(),
                response: Value::Object(Default::default()),
                hook_name: hook.hook_name.clone(),
                hook_event: hook.hook_event.clone(),
                tool_name: hook.tool_name.clone(),
                plugin_id: hook.plugin_id.clone(),
                stdout: hook.stdout.clone(),
                stderr: hook.stderr.clone(),
                exit_code: Some(exit_code),
            });
        }
        self.clear();
        responses
    }

    /// `clearAllAsyncHooks` (`:304-309`).
    pub fn clear(&mut self) {
        self.pending.clear();
        self.order.clear();
    }

    fn remove(&mut self, process_id: &str) {
        self.pending.remove(process_id);
        self.order.retain(|id| id != process_id);
    }
}

/// `checkForAsyncHookResponses`'s line scan (`AsyncHookRegistry.ts:191-212`):
/// the first line whose trimmed text parses as a JSON **object without an
/// `async` key** wins; anything else is ignored and the response is `{}`.
///
/// Legacy wraps `jsonParse` plus the `'async' in parsed` test in one
/// try/catch, so a JSON line that is not an object throws and is skipped.
pub fn parse_sync_hook_response(stdout: &str) -> Value {
    for line in stdout.split('\n') {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(trimmed) {
            if !object.contains_key("async") {
                return Value::Object(object);
            }
        }
    }
    Value::Object(Default::default())
}

// ---------------------------------------------------------------------------
// postSamplingHooks.ts
// ---------------------------------------------------------------------------

/// `REPLHookContext` (`postSamplingHooks.ts:11-18`), reduced to the fields a
/// hook can inspect without borrowing the live tool context.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PostSamplingContext {
    pub messages: Vec<Value>,
    pub system_prompt: String,
    pub user_context: BTreeMap<String, String>,
    pub system_context: BTreeMap<String, String>,
    pub query_source: Option<String>,
}

/// `PostSamplingHook` (`:20-22`). Legacy awaits a promise; this trait is the
/// synchronous equivalent, and an implementation that needs I/O owns its own
/// runtime — the registry must not block the query loop.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait PostSamplingHook: Send + Sync {
    fn run(&self, context: &PostSamplingContext) -> Result<(), String>;
}

/// The module registry (`:25`) with legacy's error isolation:
/// `executePostSamplingHooks` logs a failing hook and continues (`:62-69`).
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PostSamplingHooks {
    hooks: Vec<Arc<dyn PostSamplingHook>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PostSamplingHooks {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    /// `registerPostSamplingHook` (`:31-33`).
    pub fn register(&mut self, hook: Arc<dyn PostSamplingHook>) {
        self.hooks.push(hook);
    }

    /// `clearPostSamplingHooks` (`:38-40`).
    pub fn clear(&mut self) {
        self.hooks.clear();
    }

    pub fn len(&self) -> usize {
        self.hooks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// `executePostSamplingHooks` (`:45-70`): run every hook in registration
    /// order and return the errors instead of failing the caller.
    pub fn execute(&self, context: &PostSamplingContext) -> Vec<String> {
        let mut errors = Vec::new();
        for hook in &self.hooks {
            if let Err(error) = hook.run(context) {
                errors.push(error);
            }
        }
        errors
    }
}

/// `initSkillImprovement`'s gate (`skillImprovement.ts:175-182`): the
/// build-time `feature('SKILL_IMPROVEMENT')` flag AND the cached
/// `tengu_copper_panda` GrowthBook gate. The build flag measures **FALSE** in
/// this restore (`.tmp-vim-probe/feature-all-gates.json:73`), so the
/// registration is dead by build gate regardless of the remote value; the
/// function is kept so a future flag flip is a data change, not a re-port.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn skill_improvement_enabled(
    feature_skill_improvement: bool,
    growthbook_copper_panda: bool,
) -> bool {
    feature_skill_improvement && growthbook_copper_panda
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{SocketAddr, TcpListener, TcpStream};

    #[test]
    fn post_tool_payload_uses_call_input_and_response_for_success() {
        let call = ToolCall {
            id: "call-success".to_owned(),
            name: "Read".to_owned(),
            input: json!({"file_path": "src/lib.rs"}),
        };
        let response = json!({"content": "file contents", "is_error": false});

        let payload = post_tool_payload(HookEvent::PostToolUse, &call, response.clone());

        assert_eq!(payload["event"], "PostToolUse");
        assert_eq!(payload["hook_event_name"], "PostToolUse");
        assert_eq!(payload["tool_name"], "Read");
        assert_eq!(payload["call_id"], "call-success");
        assert_eq!(payload["tool_input"], call.input);
        assert_eq!(payload["payload"], call.input);
        assert_eq!(payload["tool_response"], response);
    }

    #[test]
    fn post_tool_payload_uses_call_input_and_response_for_failure() {
        let call = ToolCall {
            id: "call-failure".to_owned(),
            name: "Write".to_owned(),
            input: json!({"file_path": "src/lib.rs", "content": "new contents"}),
        };
        let response = json!({"content": "permission denied", "is_error": true});

        let payload = post_tool_payload(HookEvent::PostToolUseFailure, &call, response.clone());

        assert_eq!(payload["event"], "PostToolUseFailure");
        assert_eq!(payload["hook_event_name"], "PostToolUseFailure");
        assert_eq!(payload["tool_name"], "Write");
        assert_eq!(payload["call_id"], "call-failure");
        assert_eq!(payload["tool_input"], call.input);
        assert_eq!(payload["payload"], call.input);
        assert_eq!(payload["tool_response"], response);
    }

    #[test]
    fn post_tool_async_hook_is_reported_as_scheduled() {
        let hooks = ProcessHooks::new().with_command(
            HookEvent::PostToolUse,
            HookCommand::new("cmd.exe", [String::from("/C"), String::from("exit 0")])
                .matcher("Bash")
                .background(false),
        );
        let cancelled = AtomicBool::new(false);
        let result = hooks
            .run_result(
                HookEvent::PostToolUse,
                &json!({"tool_name": "Bash", "tool_input": {"command": "true"}}),
                &HookContext {
                    cancelled: &cancelled,
                    timeout: Duration::from_secs(1),
                },
            )
            .expect("async hooks are scheduled without blocking the result");

        assert_eq!(result.executed, 0);
        assert_eq!(result.scheduled, 1);
    }

    mod process_hook_config_read_bounds_regressions {
        use super::*;

        #[test]
        fn process_hook_config_reader_accepts_exact_limit_and_rejects_one_extra_byte() {
            let exact = vec![b'x'; MAX_HOOK_CONFIG_BYTES as usize];
            let bytes = read_hook_config_bytes_from_reader(
                exact.as_slice(),
                MAX_HOOK_CONFIG_BYTES,
                Path::new("hooks.json"),
            )
            .expect("content at the cap should be accepted");
            assert_eq!(bytes.len() as u64, MAX_HOOK_CONFIG_BYTES);

            let oversized = vec![b'x'; MAX_HOOK_CONFIG_BYTES as usize + 1];
            assert!(
                read_hook_config_bytes_from_reader(
                    oversized.as_slice(),
                    MAX_HOOK_CONFIG_BYTES,
                    Path::new("hooks.json")
                )
                .is_err(),
                "content that grows past the cap must be rejected"
            );
        }

        #[test]
        fn process_hook_config_reader_stops_at_cap_plus_one_after_metadata_growth() {
            struct GrowingReader {
                remaining: u64,
                bytes_read: u64,
            }

            impl Read for GrowingReader {
                fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                    let count = self.remaining.min(buffer.len() as u64) as usize;
                    buffer[..count].fill(b'x');
                    self.remaining -= count as u64;
                    self.bytes_read += count as u64;
                    Ok(count)
                }
            }

            let mut reader = GrowingReader {
                remaining: MAX_HOOK_CONFIG_BYTES + 4096,
                bytes_read: 0,
            };
            assert!(
                read_hook_config_bytes_from_reader(&mut reader, 1, Path::new("hooks.json"))
                    .is_err(),
                "content that grew after metadata must be rejected"
            );
            assert_eq!(
                reader.bytes_read,
                MAX_HOOK_CONFIG_BYTES + 1,
                "the reader must consume no more than cap plus one byte"
            );
        }

        #[test]
        fn process_hook_config_reader_rejects_oversized_metadata_before_reading() {
            struct MustNotRead;
            impl Read for MustNotRead {
                fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                    panic!("oversized metadata must be rejected before reading");
                }
            }

            let error = read_hook_config_bytes_from_reader(
                MustNotRead,
                MAX_HOOK_CONFIG_BYTES + 1,
                Path::new("hooks.json"),
            )
            .expect_err("oversized metadata must fail before reading");
            assert_eq!(error.to_string(), "hook config exceeds 1 MiB");
        }
    }

    mod env_script_read_bounds_regressions {
        use super::*;

        #[test]
        fn env_script_reader_accepts_a_real_file_at_the_exact_limit() {
            let directory = tempfile::tempdir().expect("create env script fixture");
            let path = directory.path().join("session-hook-1.sh");
            let exact_limit = vec![b'x'; MAX_HOOK_ENV_SCRIPT_BYTES as usize];
            fs::write(&path, &exact_limit).expect("write exact-limit env script");
            let text = read_env_script(&path).expect("content at the cap should be accepted");
            assert_eq!(text.len(), MAX_HOOK_ENV_SCRIPT_BYTES as usize);
        }

        #[test]
        fn env_script_reader_stops_at_cap_plus_one_when_file_grows_after_metadata() {
            struct GrowingReader {
                remaining: u64,
                bytes_read: u64,
            }

            impl Read for GrowingReader {
                fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                    let count = self.remaining.min(buffer.len() as u64) as usize;
                    buffer[..count].fill(b'x');
                    self.remaining -= count as u64;
                    self.bytes_read += count as u64;
                    Ok(count)
                }
            }

            // The open handle's metadata reported a small file. More bytes
            // appeared before the read loop consumed it; the bounded reader
            // must detect that growth without draining the rest of the input.
            let mut reader = GrowingReader {
                remaining: MAX_HOOK_ENV_SCRIPT_BYTES + 4096,
                bytes_read: 0,
            };
            assert!(
                read_env_script_from_reader(&mut reader, 1).is_none(),
                "content that grew after metadata must be rejected"
            );
            assert_eq!(
                reader.bytes_read,
                MAX_HOOK_ENV_SCRIPT_BYTES + 1,
                "the reader must consume no more than the cap plus one byte"
            );
        }

        #[test]
        fn env_script_reader_rejects_oversized_metadata_before_reading() {
            struct MustNotRead;
            impl Read for MustNotRead {
                fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                    panic!("oversized metadata must be rejected before reading");
                }
            }

            assert!(
                read_env_script_from_reader(MustNotRead, MAX_HOOK_ENV_SCRIPT_BYTES + 1).is_none()
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn hook_job_owns_descendants_before_the_hook_can_start_them() {
        let directory = tempfile::tempdir().expect("create hook process fixture");
        let child_pid_path = directory.path().join("descendant.pid");
        let error_path = directory.path().join("spawn-error.txt");
        let started_path = directory.path().join("started.txt");
        let escaped_path = child_pid_path.to_string_lossy().replace('\'', "''");
        let escaped_error_path = error_path.to_string_lossy().replace('\'', "''");
        let escaped_started_path = started_path.to_string_lossy().replace('\'', "''");
        let script = format!(
            "[IO.File]::WriteAllText('{escaped_started_path}', 'started'); try {{ $child = Start-Process -FilePath $env:ComSpec -ArgumentList '/c','ping -n 30 127.0.0.1 >nul' -PassThru -ErrorAction Stop }} catch {{ [IO.File]::WriteAllText('{escaped_error_path}', $_.Exception.ToString()); exit 77 }}; [IO.File]::WriteAllText('{escaped_path}', [string]$child.Id); Start-Sleep -Seconds 30"
        );
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let tree = HookProcessTree::new();
        let mut hook = tree.spawn(&mut command).expect("spawn hook in owned job");
        let deadline = Instant::now() + Duration::from_secs(20);
        let descendant_pid = loop {
            if let Ok(raw) = fs::read_to_string(&child_pid_path)
                && let Ok(pid) = raw.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "hook did not publish descendant pid; started={}, spawn error: {}",
                started_path.exists(),
                fs::read_to_string(&error_path).unwrap_or_else(|_| "<no error file>".to_owned())
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert!(
            crate::lifecycle::windows_process::identity(descendant_pid)
                .expect("query descendant identity")
                .is_some(),
            "descendant should still be running before job termination"
        );

        assert!(tree.terminate(), "hook kill-on-close job should terminate");
        let reap_deadline = Instant::now() + Duration::from_secs(5);
        while hook.try_wait().expect("poll hook exit").is_none() && Instant::now() < reap_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            hook.try_wait().expect("confirm hook exit").is_some(),
            "job termination should stop the hook process"
        );
        assert_eq!(
            crate::lifecycle::windows_process::identity(descendant_pid)
                .expect("query descendant after job termination"),
            None,
            "hook descendants should be inside the job before first instruction"
        );
    }

    #[test]
    fn execution_policy_filters_provenance_before_command_deduplication() {
        let scopes = [
            HookTrustScope::Trusted,
            HookTrustScope::Project,
            HookTrustScope::Extension,
        ];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let configured: Vec<_> = order
                .iter()
                .map(|index| {
                    let mut command = HookCommand::new("synthetic-hook", Vec::<String>::new());
                    command.trust_scope = scopes[*index];
                    command
                })
                .collect();
            let payload = json!({"tool_name": "Read"});
            let trusted = matching_commands(
                &configured,
                HookEvent::PreToolUse,
                &payload,
                HookExecutionPolicy::trusted_only(),
            );
            assert_eq!(trusted.len(), 1, "{order:?}");
            assert_eq!(trusted[0].trust_scope, HookTrustScope::Trusted, "{order:?}");
            let compatible = matching_commands(
                &configured,
                HookEvent::PreToolUse,
                &payload,
                HookExecutionPolicy::compatible(),
            );
            assert_eq!(compatible.len(), 1, "{order:?}");
        }
        for scope in [HookTrustScope::Project, HookTrustScope::Extension] {
            let mut command = HookCommand::new("synthetic-hook", Vec::<String>::new());
            command.trust_scope = scope;
            assert!(
                matching_commands(
                    &[command],
                    HookEvent::PreToolUse,
                    &json!({"tool_name": "Read"}),
                    HookExecutionPolicy::trusted_only(),
                )
                .is_empty()
            );
        }
    }

    const SYNTHETIC_HEADER: &str = "synthetic-hook-header-not-a-credential";
    const SYNTHETIC_BODY: &str = "synthetic-hook-body-marker";

    struct LocalHttpServer {
        address: SocketAddr,
        requests: Arc<Mutex<Vec<Vec<u8>>>>,
        stopping: Arc<AtomicBool>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl LocalHttpServer {
        fn spawn(response: String) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind local HTTP server");
            listener
                .set_nonblocking(true)
                .expect("make local HTTP listener nonblocking");
            let address = listener.local_addr().expect("local HTTP server address");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stopping = Arc::new(AtomicBool::new(false));
            let worker_requests = Arc::clone(&requests);
            let worker_stopping = Arc::clone(&stopping);
            let worker = thread::spawn(move || {
                while !worker_stopping.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if worker_stopping.load(Ordering::Acquire) {
                                break;
                            }
                            stream
                                .set_nonblocking(false)
                                .expect("make accepted local HTTP stream blocking");
                            stream
                                .set_read_timeout(Some(Duration::from_secs(2)))
                                .expect("set local HTTP read timeout");
                            let request = read_request(&stream);
                            worker_requests
                                .lock()
                                .expect("record local HTTP request")
                                .push(request);
                            stream
                                .write_all(response.as_bytes())
                                .expect("write local HTTP response");
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("local HTTP accept failed: {error}"),
                    }
                }
            });
            Self {
                address,
                requests,
                stopping,
                worker: Some(worker),
            }
        }

        fn redirect(location: &str) -> Self {
            Self::spawn(format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ))
        }

        fn ok() -> Self {
            Self::spawn(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                    .to_owned(),
            )
        }

        fn url(&self) -> String {
            format!("http://{}/hook", self.address)
        }

        fn requests(&self) -> Vec<Vec<u8>> {
            self.requests
                .lock()
                .expect("read local HTTP requests")
                .clone()
        }
    }

    impl Drop for LocalHttpServer {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.address);
            if let Some(worker) = self.worker.take() {
                worker.join().expect("join local HTTP server");
            }
        }
    }

    fn read_request(mut stream: &TcpStream) -> Vec<u8> {
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut expected_len = None;
        loop {
            let read = stream.read(&mut chunk).expect("read local HTTP request");
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
            assert!(
                request.len() <= 64 * 1024,
                "local HTTP request grew unexpectedly"
            );
            if expected_len.is_none()
                && let Some(header_end) = request.windows(4).position(|part| part == b"\r\n\r\n")
            {
                let body_start = header_end + 4;
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length").then(|| {
                            value
                                .trim()
                                .parse::<usize>()
                                .expect("request content length")
                        })
                    })
                    .unwrap_or(0);
                expected_len = Some(body_start + content_length);
            }
            if expected_len.is_some_and(|expected| request.len() >= expected) {
                break;
            }
        }
        request
    }

    fn execute_synthetic_hook(url: &str) -> Result<HookRunResult> {
        let command = HookCommand::http(
            url,
            [
                (
                    "Authorization".to_owned(),
                    format!("Bearer {SYNTHETIC_HEADER}"),
                ),
                ("X-Hook-Synthetic".to_owned(), SYNTHETIC_HEADER.to_owned()),
            ],
        )
        .timeout(Duration::from_secs(2));
        let cancelled = AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: Duration::from_secs(2),
        };
        ProcessHooks::new().execute_http(
            &command,
            HookEvent::PreToolUse,
            &json!({"tool_input": {"synthetic": SYNTHETIC_BODY}}),
            &context,
        )
    }

    fn assert_synthetic_request(request: &[u8]) {
        let request = String::from_utf8_lossy(request);
        assert!(request.starts_with("POST /hook HTTP/1.1\r\n"), "{request}");
        assert!(request.contains(SYNTHETIC_HEADER), "{request}");
        assert!(request.contains(SYNTHETIC_BODY), "{request}");
    }

    #[test]
    fn http_hook_redirect_matrix_stops_before_forwarding_sensitive_data() {
        let loopback_target = LocalHttpServer::ok();
        let destinations = [
            "http://169.254.169.254:9/latest/meta-data".to_owned(),
            "http://10.255.255.1:9/private".to_owned(),
            "http://172.16.0.1:9/private".to_owned(),
            "http://192.168.255.1:9/private".to_owned(),
            loopback_target.url(),
        ];
        for destination in destinations {
            let origin = LocalHttpServer::redirect(&destination);
            let result = execute_synthetic_hook(&origin.url()).expect("redirect is a hook result");
            assert_eq!(
                result.outcome,
                HookRunOutcome::NonBlockingError,
                "{destination}"
            );
            assert!(
                result
                    .system_messages
                    .iter()
                    .any(|message| message.contains("HTTP 307")),
                "{destination}: {:?}",
                result.system_messages
            );
            let origin_requests = origin.requests();
            assert_eq!(origin_requests.len(), 1, "{destination}");
            assert_synthetic_request(&origin_requests[0]);
            assert!(
                loopback_target.requests().is_empty(),
                "redirect target received sensitive data: {destination}"
            );
        }
    }

    #[test]
    fn http_hook_private_literals_are_rejected_before_connect() {
        for host in [
            "169.254.169.254",
            "10.255.255.1",
            "172.16.0.1",
            "192.168.255.1",
        ] {
            assert!(is_blocked_address(host), "{host}");
            let result = execute_synthetic_hook(&format!("http://{host}:9/hook"))
                .expect("private address is a hook result");
            assert_eq!(result.outcome, HookRunOutcome::NonBlockingError, "{host}");
            assert!(
                result
                    .system_messages
                    .iter()
                    .any(|message| message.contains("HTTP hook blocked")),
                "{host}: {:?}",
                result.system_messages
            );
        }
        for host in ["127.0.0.1", "127.0.0.2", "::1"] {
            assert!(!is_blocked_address(host), "{host}");
        }
    }

    #[test]
    fn http_hook_direct_loopback_post_still_delivers_headers_and_body() {
        let target = LocalHttpServer::ok();
        let result = execute_synthetic_hook(&target.url()).expect("loopback hook succeeds");
        assert_eq!(result.outcome, HookRunOutcome::Success);
        let requests = target.requests();
        assert_eq!(requests.len(), 1);
        assert_synthetic_request(&requests[0]);
    }
}
