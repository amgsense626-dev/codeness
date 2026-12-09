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
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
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
            Self::SessionStart => Some("source"),
            Self::Setup => Some("trigger"),
            Self::PreCompact | Self::PostCompact => Some("trigger"),
            Self::Notification => Some("notification_type"),
            Self::SessionEnd => Some("reason"),
            Self::StopFailure => Some("error"),
            Self::SubagentStart | Self::SubagentStop => Some("agent_type"),
            Self::Elicitation | Self::ElicitationResult => Some("mcp_server_name"),
            Self::ConfigChange => Some("source"),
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
            Self::PowerShell => (
                "powershell".to_owned(),
                vec![
                    "-NoLogo".to_owned(),
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-Command".to_owned(),
                    command.to_owned(),
                ],
            ),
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
        }
    }
}

impl HookRunResult {
    /// The PreToolUse `PermissionResult` this aggregate reports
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

/// Format a PreToolUse hook's blocking error, matching
/// `getPreToolHookBlockingMessage` (`src/utils/hooks.ts:1882-1887`):
/// `"${hookName} hook error: ${blockingError.blockingError}"`. `hookName` is
/// `PreToolUse:${tool.name}` at the legacy call site
/// (`src/services/tools/toolHooks.ts:482`).
pub fn pre_tool_hook_blocking_message(hook_name: &str, error: &HookBlockingError) -> String {
    format!("{hook_name} hook error: {}", error.blocking_error)
}

/// Legacy `PermissionResult` (`src/types/permissions.ts`) as returned by a
/// PreToolUse hook: `{ behavior, updatedInput?, message? }`.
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

/// Classify an error produced by this module. Hook failures are surfaced as
/// messages, so this is only needed by callers that branch on the kind.
#[cfg(test)]
fn hook_error_kind(error: &anyhow::Error) -> Option<HookErrorKind> {
    error.downcast_ref::<HookError>().map(|error| error.kind)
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

/// Serialises the tests in this binary that set
/// `SESSION_END_HOOK_TIMEOUT_MS_ENV`. They live in two modules (`hooks` here,
/// and `main`'s lifecycle tests, which exercise the budget through the real call
/// site), and cargo runs them on threads of ONE process — so without a shared
/// lock one test's `set_var` is another's `remove_var`, which is a flake with two
/// green parents. Poisoned is fine: the only invariant held here is exclusivity.
#[cfg(test)]
pub(crate) static SESSION_END_ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn lock_session_end_env() -> std::sync::MutexGuard<'static, ()> {
    // The shared process-environment lock, not a hooks-local one: several
    // modules mutate `CODENESS_CONFIG_DIR`, and a per-module mutex only serialises
    // a module against itself.
    crate::test_support::process_env_guard()
}

/// `getClaudeConfigHomeDir()` for this CLI: `$CODENESS_CONFIG_DIR` or
/// `~/.codeness`. The Rust CLI never writes into the legacy `~/.doge` tree.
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
    let text = std::fs::read_to_string(path).ok()?;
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
/// the SessionStart/Setup HTTP gate, then deduplication.
fn matching_commands<'a>(
    configured: &'a [HookCommand],
    event: HookEvent,
    payload: &Value,
) -> Vec<&'a HookCommand> {
    let applicable = configured
        .iter()
        .filter(|command| hook_applies(command, event, payload))
        .filter(|command| command.kind != HookKind::Http || http_hook_supported_for_event(event))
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
fn dedup_matching_commands<'a>(commands: Vec<&'a HookCommand>) -> Vec<&'a HookCommand> {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: BTreeMap<String, &'a HookCommand> = BTreeMap::new();
    for command in commands {
        // Legacy namespaces the key by pluginRoot/skillRoot so cross-plugin
        // template collisions don't drop hooks (gh-29724). Settings hooks share
        // the empty namespace, so the same command in user/project/local
        // settings still collapses to one.
        let namespace = command
            .cwd
            .as_deref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let condition = command.if_condition.as_deref().unwrap_or_default();
        let key = match command.kind {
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
        };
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

/// Windows job-object membership for one hook child. Assignment happens
/// immediately after spawn; when it succeeds, terminating or closing the job
/// reaps descendants even if they detach from the shell that started them.
/// `job == None` means the platform could not provide a job and the caller must
/// use the portable/taskkill fallback.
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

    fn assign(&mut self, child: &Child) {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            if let Some(job) = self.job.take()
                && job.assign(child.as_raw_handle().cast()).is_ok()
            {
                self.job = Some(job);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
        }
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
        for (index, command) in matching_commands(configured, event, event_payload)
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
        let mut tree = HookProcessTree::new();
        let mut child = process.spawn().map_err(|error| {
            hook_error(
                HookErrorKind::Failed,
                format!(
                    "Failed to run: could not start hook {}: {error}",
                    command.program
                ),
            )
        })?;
        tree.assign(&child);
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
                let status = response.status();
                let bytes = match response.bytes() {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        return Ok(non_blocking_http_error(&format!(
                            "HTTP hook response read failed: {error}"
                        )));
                    }
                };
                // Legacy checks the status BEFORE parsing the body
                // (`src/utils/hooks.ts:2334` precedes `:2354`), so a 500 whose
                // body happens to be a valid decision document is still a
                // non-blocking "HTTP 500 from <url>".
                if !status.is_success() {
                    return Ok(non_blocking_http_error(&format!(
                        "HTTP {} from {url_for_message}",
                        status.as_u16()
                    )));
                }
                if bytes.len() > 1024 * 1024 {
                    return Ok(non_blocking_http_error("HTTP hook response exceeds 1 MiB"));
                }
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
const HOOK_SECRET_ENV_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_RUNTIME_URL",
    "ALL_INPUTS",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_CLIENT_CERTIFICATE_PATH",
    "AZURE_CLIENT_SECRET",
    "CODENESS_API_KEY",
    "CODENESS_VERTEX_ACCESS_TOKEN",
    "DOCKER_AUTH_CONFIG",
    "DOGE_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_BRIDGE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_TOKEN_URL",
];

/// Whether an inherited environment variable names or carries a credential.
///
/// The explicit list covers names that do not contain a credential-looking
/// word (`ANTHROPIC_CUSTOM_HEADERS`, `ALL_INPUTS`); the token rules make the
/// scrub fail closed for future providers and cloud SDKs. An `INPUT_` prefix
/// is a GitHub Actions convention that duplicates every `with:` input.
fn is_hook_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let normalized = upper.strip_prefix("INPUT_").unwrap_or(&upper);
    if HOOK_SECRET_ENV_VARS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(normalized))
    {
        return true;
    }
    let parts: Vec<&str> = normalized
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.iter().any(|part| {
        matches!(
            *part,
            "TOKEN"
                | "SECRET"
                | "SECRETS"
                | "PASSWORD"
                | "PASSWD"
                | "PASSPHRASE"
                | "APIKEY"
                | "ACCESSKEY"
                | "PRIVATEKEY"
                | "SECRETKEY"
                | "SIGNINGKEY"
                | "ENCRYPTIONKEY"
                | "CREDENTIAL"
                | "CREDENTIALS"
                | "AUTHORIZATION"
                | "BEARER"
                | "COOKIE"
                | "COOKIES"
        )
    }) {
        return true;
    }
    parts.windows(2).any(|pair| {
        matches!(
            pair,
            ["API", "KEY"]
                | ["ACCESS", "KEY"]
                | ["PRIVATE", "KEY"]
                | ["SIGNING", "KEY"]
                | ["ENCRYPTION", "KEY"]
                | ["CLIENT", "SECRET"]
                | ["CLIENT", "CERTIFICATE"]
        )
    }) || ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"]
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
}

fn scrub_hook_environment(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if is_hook_secret_env_name(&name.to_string_lossy()) {
            command.env_remove(&name);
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
        Some(PermissionBehavior::Allow) | Some(PermissionBehavior::Ask)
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
        Some("block") | Some("deny") => HookOutcome::Block {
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
    let bytes = std::fs::read(path)
        .with_context(|| format!("could not read hook config {}", path.display()))?;
    if bytes.len() > 1024 * 1024 {
        bail!("hook config exceeds 1 MiB");
    }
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

/// Serialises the tests in this binary that reach [`SESSION_HOOKS`].
///
/// The store is a process global and two modules write it — `hooks::tests` and
/// `slash::tests`, because `slash::register_skill_session_hooks` registers into
/// it — so without a shared lock one test's [`clear_session_hooks_process`] is
/// another test's empty store. Poisoned is fine: the only invariant held here
/// is exclusivity.
#[cfg(test)]
pub(crate) static SESSION_HOOKS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn lock_session_hooks_store() -> std::sync::MutexGuard<'static, ()> {
    SESSION_HOOKS_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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

    #[test]
    fn no_configured_hooks_is_a_real_noop() {
        assert_eq!(
            NoConfiguredHooks
                .run_outcome(HookEvent::PreToolUse, &Value::Null)
                .unwrap(),
            HookOutcome::Allow
        );
    }
    #[test]
    fn configured_hook_chain_is_not_silently_skipped() {
        assert!(
            ConfiguredHooksUnavailable
                .run(HookEvent::PreToolUse, &Value::Null)
                .is_err()
        );
    }
    #[test]
    fn decisions_and_cancellation_are_structured() {
        let blocked = outcome_from_value(json!({"decision":"block","reason":"policy"}));
        assert_eq!(
            blocked,
            HookOutcome::Block {
                reason: "policy".into()
            }
        );
        let cancelled = AtomicBool::new(true);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: Duration::from_secs(1),
        };
        assert!(
            matches!(NoConfiguredHooks.run_with_context(HookEvent::PreToolUse, &Value::Null, &context), Err(error) if error.to_string().contains("cancelled"))
        );
    }

    #[test]
    fn every_legacy_event_name_round_trips() {
        assert_eq!(HookEvent::ALL.len(), 27);
        for event in HookEvent::ALL {
            assert_eq!(HookEvent::from_name(event.as_str()), Some(event));
        }
        assert_eq!(HookEvent::from_name("NotAnEvent"), None);
        assert!(hook_event_names().contains(&"SubagentStop"));
        assert!(hook_event_names().contains(&"FileChanged"));
    }

    #[test]
    fn process_hook_returns_a_block_decision() {
        // cmd.exe's `echo` preserves backslashes before quotes, producing
        // invalid JSON. Use a shell that can print the JSON document exactly.
        let command = if cfg!(windows) {
            // Use the installed Python launcher instead of cmd/PowerShell
            // quoting rules; the hook contract is the JSON response, not a
            // shell-specific escaping behavior.
            HookCommand::new(
                "python",
                [
                    "-c".into(),
                    "print('{\"decision\":\"block\",\"reason\":\"no\"}', flush=True)".into(),
                ],
            )
        } else {
            HookCommand::new(
                "sh",
                [
                    "-c".into(),
                    "printf '%s' '{\"decision\":\"block\",\"reason\":\"no\"}'".into(),
                ],
            )
        };
        let hooks = ProcessHooks::new().with_command(HookEvent::PreToolUse, command);
        assert_eq!(
            hooks
                .run_outcome(HookEvent::PreToolUse, &json!({"tool":"Write"}))
                .unwrap(),
            HookOutcome::Block {
                reason: "PreToolUse: hook error: no".into()
            }
        );
    }

    #[test]
    fn process_hook_matcher_skips_nonmatching_tool_inputs() {
        let command = if cfg!(windows) {
            HookCommand::new(
                "python",
                [
                    "-c".into(),
                    "print('{\"decision\":\"block\",\"reason\":\"matched\"}', flush=True)".into(),
                ],
            )
        } else {
            HookCommand::new(
                "sh",
                [
                    "-c".into(),
                    "printf '%s\\n' '{\"decision\":\"block\",\"reason\":\"matched\"}'".into(),
                ],
            )
        }
        .matcher("Bash(git *)")
        .timeout(Duration::from_secs(2));
        let hooks = ProcessHooks::new().with_command(HookEvent::PreToolUse, command);
        let matched = hooks
            .run_outcome(
                HookEvent::PreToolUse,
                &payload(
                    HookEvent::PreToolUse,
                    "Bash",
                    "matched",
                    json!({"command":"git status"}),
                ),
            )
            .unwrap();
        assert_eq!(
            matched,
            HookOutcome::Block {
                reason: "PreToolUse:Bash hook error: matched".into()
            }
        );
        let skipped = hooks
            .run_outcome(
                HookEvent::PreToolUse,
                &payload(
                    HookEvent::PreToolUse,
                    "Bash",
                    "skipped",
                    json!({"command":"npm test"}),
                ),
            )
            .unwrap();
        assert_eq!(skipped, HookOutcome::Allow);
    }

    #[test]
    fn matcher_semantics_follow_legacy_matches_pattern() {
        assert!(matches_pattern("Bash", "*"));
        assert!(matches_pattern("Bash", ""));
        assert!(matches_pattern("Bash", "Bash"));
        assert!(!matches_pattern("Bash", "Read"));
        assert!(matches_pattern("Bash", "Write|Bash|Read"));
        assert!(!matches_pattern("Bash", "Write|Read"));
        assert!(matches_pattern("Bash", "^B.*$"));
        assert!(!matches_pattern("Bash", "^R.*$"));
        // The Agent tool was renamed from Task; both spellings match.
        assert!(matches_pattern("Agent", "Task"));
        assert!(matches_pattern("Agent", "^Task$"));
        assert!(matches_pattern("Agent", "Task|Explore"));
    }

    /// `matcher_applies` accepts both an `if`-syntax rule and a regex. The
    /// presence of `(` is not enough to decide which one it is: a grouped
    /// regex (`^(Bash|Edit)$`) must still run through `matches_pattern`, while
    /// `Bash(git *)` must keep matching on the tool input.
    #[test]
    fn matcher_applies_accepts_grouped_regexes_and_if_rules() {
        let bash = payload(
            HookEvent::PreToolUse,
            "Bash",
            "c",
            json!({"command":"git status"}),
        );
        assert!(matcher_applies(
            "^(Bash|Edit)$",
            HookEvent::PreToolUse,
            &bash
        ));
        assert!(matcher_applies("(Bash|Edit)", HookEvent::PreToolUse, &bash));
        assert!(!matcher_applies(
            "^(Read|Write)$",
            HookEvent::PreToolUse,
            &bash
        ));
        // The `if` form keeps working, and a miss in that form does not turn
        // into a match just because the fallback regex compiles.
        assert!(matcher_applies("Bash(git *)", HookEvent::PreToolUse, &bash));
        assert!(!matcher_applies(
            "Bash(npm *)",
            HookEvent::PreToolUse,
            &bash
        ));
        // A rule that names the tool is judged by the `if` matcher only; it
        // must not be reinterpreted as a regex that happens to compile.
        assert!(!matcher_applies("Bash(.*)", HookEvent::PreToolUse, &bash));
    }

    #[test]
    fn if_conditions_use_permission_rule_syntax() {
        let bash = payload(
            HookEvent::PreToolUse,
            "Bash",
            "c",
            json!({"command":"git status"}),
        );
        assert!(if_condition_matches(
            "Bash(git *)",
            HookEvent::PreToolUse,
            &bash
        ));
        assert!(!if_condition_matches(
            "Bash(npm *)",
            HookEvent::PreToolUse,
            &bash
        ));
        assert!(if_condition_matches("Bash", HookEvent::PreToolUse, &bash));
        assert!(!if_condition_matches("Read", HookEvent::PreToolUse, &bash));
        // Rules with content never match when the tool has no string input.
        assert!(!if_condition_matches(
            "Read(*.ts)",
            HookEvent::PreToolUse,
            &payload(HookEvent::PreToolUse, "Read", "c", json!({}))
        ));
        assert!(if_condition_matches(
            "Read(*.ts)",
            HookEvent::PreToolUse,
            &payload(
                HookEvent::PreToolUse,
                "Read",
                "c",
                json!({"file_path":"src/a.ts"})
            )
        ));
        // `if` is only meaningful for tool events.
        assert!(!if_condition_matches(
            "Bash",
            HookEvent::Stop,
            &json!({"tool_name":"Bash"})
        ));
    }

    #[test]
    fn user_prompt_hook_can_modify_prompt_text() {
        let command = if cfg!(windows) {
            HookCommand::new(
                "python",
                [
                    "-c".into(),
                    "print('{\"decision\":\"modify\",\"payload\":{\"prompt\":\"rewritten\"}}', flush=True)"
                        .into(),
                ],
            )
        } else {
            HookCommand::new(
                "sh",
                [
                    "-c".into(),
                    "printf '%s\\n' '{\"decision\":\"modify\",\"payload\":{\"prompt\":\"rewritten\"}}'"
                        .into(),
                ],
            )
        };
        let hooks = ProcessHooks::new().with_command(HookEvent::UserPromptSubmit, command);
        let outcome = hooks
            .run_outcome(
                HookEvent::UserPromptSubmit,
                &json!({"event":"UserPromptSubmit","prompt":"original"}),
            )
            .unwrap();
        assert_eq!(
            outcome,
            HookOutcome::Modified {
                payload: json!({"prompt":"rewritten"})
            }
        );
    }

    #[test]
    fn http_hook_posts_json_and_parses_decision() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut bytes = [0u8; 1024];
            loop {
                let size = stream.read(&mut bytes).unwrap();
                if size == 0 {
                    break;
                }
                request.extend_from_slice(&bytes[..size]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let header_end = request
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .unwrap()
                + 4;
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower
                        .strip_prefix("content-length:")
                        .map(str::trim)
                        .map(str::to_owned)
                })
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() < header_end + content_length {
                let size = stream.read(&mut bytes).unwrap();
                if size == 0 {
                    break;
                }
                request.extend_from_slice(&bytes[..size]);
            }
            let request = String::from_utf8_lossy(&request);
            assert!(request.contains("\"tool_name\":\"Read\""));
            let body = r#"{"decision":"block","reason":"HTTP policy"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let hooks = ProcessHooks::new().with_command(
            HookEvent::PreToolUse,
            HookCommand::http(
                format!("http://{address}/hook"),
                [("X-Test".into(), "yes".into())],
            )
            .timeout(Duration::from_secs(3)),
        );
        let result = hooks
            .run_outcome(
                HookEvent::PreToolUse,
                &payload(
                    HookEvent::PreToolUse,
                    "Read",
                    "http-1",
                    json!({"file_path":"README.md"}),
                ),
            )
            .unwrap();
        server.join().unwrap();
        assert_eq!(
            result,
            HookOutcome::Block {
                reason: "PreToolUse:Read hook error: HTTP policy".into()
            }
        );
    }

    #[test]
    fn process_hook_returns_before_child_exits() {
        let command = if cfg!(windows) {
            HookCommand::new(
                "python",
                [
                    "-c".into(),
                    "import sys,time; print('{\"decision\":\"block\",\"reason\":\"early\"}', flush=True); time.sleep(2)".into(),
                ],
            )
            .timeout(Duration::from_secs(2))
        } else {
            HookCommand::new(
                "sh",
                [
                    "-c".into(),
                    "printf '%s\\n' '{\"decision\":\"block\",\"reason\":\"early\"}'; sleep 2"
                        .into(),
                ],
            )
            .timeout(Duration::from_secs(2))
        };
        let hooks = ProcessHooks::new().with_command(HookEvent::PreToolUse, command);
        assert_eq!(
            hooks
                .run_outcome(HookEvent::PreToolUse, &Value::Null)
                .unwrap(),
            HookOutcome::Block {
                reason: "PreToolUse: hook error: early".into()
            }
        );
    }

    #[test]
    fn configured_hook_json_loads_all_tool_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        std::fs::write(&path, r#"{"PreToolUse":{"command":"hook","timeout_ms":200},"PostToolUse":{"command":"hook"},"PostToolUseFailure":{"command":"hook"}}"#).unwrap();
        let hooks = load_process_hooks(&path).unwrap();
        assert!(!hooks.is_empty());
        assert_eq!(
            hooks.command(HookEvent::PreToolUse).unwrap().timeout,
            Duration::from_millis(200)
        );
        assert!(hooks.command(HookEvent::PostToolUse).is_some());
        assert!(hooks.command(HookEvent::PostToolUseFailure).is_some());
        std::fs::write(&path, r#"{"Other":{"command":"hook"}}"#).unwrap();
        assert!(load_process_hooks(&path).is_err());
    }
    #[test]
    fn process_hook_honors_pre_cancel() {
        let hooks = ProcessHooks::new().with_command(
            HookEvent::PreToolUse,
            HookCommand::new("missing-codeness-hook", Vec::<String>::new()),
        );
        let cancelled = AtomicBool::new(true);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: Duration::from_secs(1),
        };
        let result = hooks.run_with_context(HookEvent::PreToolUse, &Value::Null, &context);
        let error = result.unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(hook_error_kind(&error), Some(HookErrorKind::Cancelled));
    }

    #[test]
    fn settings_shape_loads_every_event_including_prompt_and_agent_hooks() {
        let settings = json!({"hooks": {
            "PreToolUse": [
                {"matcher": "Bash", "hooks": [
                    {"type": "command", "command": "lint.sh", "timeout": 5}
                ]},
                {"matcher": "Write", "hooks": [
                    {"type": "http", "url": "https://example.test/hook",
                     "headers": {"Authorization": "Bearer $TOKEN"},
                     "allowedEnvVars": ["TOKEN"]}
                ]}
            ],
            "Stop": [{"hooks": [{"type": "command", "command": "cleanup.sh"}]}],
            "SessionStart": [{"hooks": [{"type": "command", "command": "init.sh"}]}],
            "SubagentStop": [{"hooks": [{"type": "command", "command": "sub.sh"}]}],
            "PostCompact": [{"hooks": [{"type": "command", "command": "compact.sh"}]}],
            "Notification": [{"hooks": [{"type": "command", "command": "notify.sh"}]}]
        }});
        let hooks = load_hooks_settings(&settings).unwrap();
        assert_eq!(hooks.commands_for(HookEvent::PreToolUse).len(), 2);
        assert_eq!(hooks.commands_for(HookEvent::Stop).len(), 1);
        assert_eq!(hooks.commands_for(HookEvent::SubagentStop).len(), 1);
        assert_eq!(hooks.commands_for(HookEvent::PostCompact).len(), 1);
        assert_eq!(hooks.commands_for(HookEvent::Notification).len(), 1);
        assert_eq!(
            hooks.commands_for(HookEvent::PreToolUse)[0]
                .matcher
                .as_deref(),
            Some("Bash")
        );
        assert_eq!(
            hooks.commands_for(HookEvent::PreToolUse)[0].timeout,
            Duration::from_secs(5)
        );
        // Header env expansion is limited to the allowlist.
        let headers = &hooks.commands_for(HookEvent::PreToolUse)[1].http_headers;
        assert!(headers.contains_key("Authorization"));
        assert!(hooks.configured_events().contains(&HookEvent::SubagentStop));
        // Unknown event names and unknown hook types are errors.
        assert!(load_hooks_settings(&json!({"NotAnEvent": []})).is_err());
        assert!(load_hooks_settings(&json!({"Stop": [{"hooks": [{"type": "weird"}]}]})).is_err());
        // Prompt and agent hooks load with their prompt/model and the legacy
        // default timeouts (30 s / 60 s).
        let with_prompt = load_hooks_settings(&json!({"hooks": {
            "Stop": [{"hooks": [
                {"type": "prompt", "prompt": "verify $ARGUMENTS", "model": "m"},
                {"type": "agent", "prompt": "check the plan"}
            ]}]
        }}))
        .unwrap();
        assert_eq!(with_prompt.unsupported().len(), 2);
        assert_eq!(with_prompt.unsupported()[0].kind, "prompt");
        assert_eq!(with_prompt.unsupported()[1].kind, "agent");
        assert!(!with_prompt.is_empty());
        let stop = with_prompt.commands_for(HookEvent::Stop);
        assert_eq!(stop[0].kind, HookKind::Prompt);
        assert_eq!(stop[0].prompt.as_deref(), Some("verify $ARGUMENTS"));
        assert_eq!(stop[0].model.as_deref(), Some("m"));
        assert_eq!(stop[0].timeout, DEFAULT_PROMPT_HOOK_TIMEOUT);
        assert_eq!(stop[1].kind, HookKind::Agent);
        assert_eq!(stop[1].timeout, DEFAULT_AGENT_HOOK_TIMEOUT);
        // A prompt hook without a prompt or with a command is rejected.
        assert!(
            load_hooks_settings(&json!({"hooks": {
                "Stop": [{"hooks": [{"type": "prompt"}]}]
            }}))
            .is_err()
        );
        assert!(
            load_hooks_settings(&json!({"hooks": {
                "Stop": [{"hooks": [{"type": "agent", "prompt": "p", "command": "c"}]}]
            }}))
            .is_err()
        );
    }

    #[test]
    fn hook_input_carries_the_legacy_field_names() {
        let base = HookBaseInput::current("session-1")
            .transcript_path("/tmp/t.jsonl")
            .permission_mode("default")
            .agent("agent-7", "Explore");
        let value = hook_input(
            HookEvent::PreToolUse,
            &base,
            json!({"tool_name": "Read", "tool_input": {"file_path": "a.rs"}, "tool_use_id": "t1"}),
        );
        assert_eq!(value["session_id"], "session-1");
        assert_eq!(value["transcript_path"], "/tmp/t.jsonl");
        assert_eq!(value["hook_event_name"], "PreToolUse");
        assert_eq!(value["permission_mode"], "default");
        assert_eq!(value["agent_id"], "agent-7");
        assert_eq!(value["agent_type"], "Explore");
        assert_eq!(value["tool_name"], "Read");
        assert_eq!(value["tool_input"]["file_path"], "a.rs");
    }

    /// One hook entry under one event, as a settings document.
    fn single_hook_settings(event: &str, hook: Value) -> Value {
        json!({ "hooks": { event: [{ "hooks": [hook] }] } })
    }

    #[test]
    fn a_positive_hook_timeout_above_the_invented_300_second_bound_is_honoured() {
        // The port used to bail with "hook timeout must be between 0 and 300 seconds"
        // behind a doc comment claiming a legacy schema bound of 300 s. No such bound
        // exists: `timeout: z.number().positive().optional()` at src/schemas/hooks.ts:42
        // (command), :75 (prompt), :101 (http), :144 (agent), with no `.max()` anywhere in
        // src/schemas/ or src/utils/hooks.ts. Running that field spec through zod shows
        // 300 and 600 parse and are handed back unchanged. Restore the MAX_HOOK_TIMEOUT_SECS
        // gate and every assertion here goes red at load, not just the 600 one.
        for (secs, expected) in [
            (600.0, Duration::from_secs(600)),
            (301.0, Duration::from_secs(301)),
            (300.0, Duration::from_secs(300)),
            (86_400.0, Duration::from_secs(86_400)),
        ] {
            let hooks = load_hooks_settings(&single_hook_settings(
                "PreToolUse",
                json!({"type": "command", "command": "lint.sh", "timeout": secs}),
            ))
            .unwrap_or_else(|error| panic!("a timeout of {secs} s must load, error was {error:#}"));
            assert_eq!(
                hooks.commands_for(HookEvent::PreToolUse)[0].timeout,
                expected,
                "a config timeout of {secs} s must reach the resolved hook unchanged"
            );
        }
    }

    #[test]
    fn an_absent_hook_timeout_keeps_the_legacy_six_hundred_second_default() {
        // Legacy leaves `hook.timeout` undefined and lets the EXECUTOR apply its default:
        // TOOL_HOOK_EXECUTION_TIMEOUT_MS = 10 * 60 * 1000 (src/utils/hooks.ts:166, used at
        // :877-879) for command hooks, matched for HTTP hooks by
        // DEFAULT_HTTP_HOOK_TIMEOUT_MS (src/utils/hooks/execHttpHook.ts:12, used :147-149).
        // The port baked 10 SECONDS in at parse time instead, 60x too small — and unlike
        // most of this file's fixes that gap WAS reachable from the CLI, because main.rs's
        // tool-hook call site passes `HookContext { timeout: Duration::ZERO }`, which
        // `effective_timeout` reads as "use the command's own timeout". Restore
        // `.unwrap_or(10.0)` and both assertions go red.
        let command_hooks = load_hooks_settings(&single_hook_settings(
            "PreToolUse",
            json!({"type": "command", "command": "lint.sh"}),
        ))
        .unwrap();
        assert_eq!(
            command_hooks.commands_for(HookEvent::PreToolUse)[0].timeout,
            TOOL_HOOK_EXECUTION_TIMEOUT,
            "an unspecified timeout must be the legacy 10 minutes, not a parse-time guess"
        );
        assert_eq!(TOOL_HOOK_EXECUTION_TIMEOUT, Duration::from_secs(600));

        let http_hooks = load_hooks_settings(&single_hook_settings(
            "PreToolUse",
            json!({"type": "http", "url": "https://hook.invalid/timing-test"}),
        ))
        .unwrap();
        assert_eq!(
            http_hooks.commands_for(HookEvent::PreToolUse)[0].timeout,
            TOOL_HOOK_EXECUTION_TIMEOUT,
            "HTTP hooks share the 10-minute default in legacy (execHttpHook.ts:12)"
        );
    }

    #[test]
    fn a_fractional_hook_timeout_is_honoured_while_zero_negative_and_wrong_type_are_not() {
        // `positive()` means 0 is INVALID (zod reports too_small) while fractions are legal
        // and honoured exactly — measured: 0.5 -> 0.5, 1.5 -> 1.5.
        let half = load_hooks_settings(&single_hook_settings(
            "PreToolUse",
            json!({"type": "command", "command": "lint.sh", "timeout": 0.5}),
        ))
        .unwrap();
        assert_eq!(
            half.commands_for(HookEvent::PreToolUse)[0].timeout,
            Duration::from_millis(500)
        );
        let and_a_half = load_hooks_settings(&single_hook_settings(
            "PreToolUse",
            json!({"type": "command", "command": "lint.sh", "timeout": 1.5}),
        ))
        .unwrap();
        assert_eq!(
            and_a_half.commands_for(HookEvent::PreToolUse)[0].timeout,
            Duration::from_millis(1500)
        );

        for rejected in [
            json!(0),
            json!(-1),
            json!(-0.5),
            json!(null),
            json!("5"),
            json!(true),
            json!({}),
            json!([]),
        ] {
            let error = load_hooks_settings(&single_hook_settings(
                "PreToolUse",
                json!({"type": "command", "command": "lint.sh", "timeout": rejected}),
            ))
            .err()
            .unwrap_or_else(|| {
                panic!("timeout {rejected} must be rejected: legacy's schema refuses it")
            });
            let message = error.to_string();
            assert!(
                message.contains("timeout"),
                "the rejection must name the field it rejected, got: {message}"
            );
        }
    }

    #[test]
    fn an_out_of_range_timeout_exponent_cannot_be_parsed_and_a_non_finite_cannot_be_built() {
        // Legacy rejects a non-finite `timeout` at the SCHEMA (`invalid_type`,
        // received=Infinity/NaN — measured through zod). This port rejects it one layer
        // earlier, at the JSON parser, and the two facts are pinned here because they are
        // what makes the finiteness gate in `hook_timeout_setting` unreachable from a
        // settings file:
        let overflow = concat!(
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"lint.sh","#,
            r#""timeout":1e400}]}]}}"#,
        );
        let parse_error = serde_json::from_str::<Value>(overflow)
            .err()
            .expect("serde_json must refuse an out-of-range exponent, not hand back +inf");
        println!("1e400 rejected by the JSON parser: {parse_error}");
        // And there is no in-memory route either: a non-finite `f64` cannot become a
        // `Value::Number` at all, so it arrives as `null` — which
        // `a_fractional_hook_timeout_is_honoured_while_zero_negative_and_wrong_type_are_not`
        // already shows is rejected. `as_f64()` therefore can never report `inf`/`NaN`.
        assert_eq!(json!(f64::INFINITY), Value::Null);
        assert_eq!(json!(f64::NEG_INFINITY), Value::Null);
        assert_eq!(json!(f64::NAN), Value::Null);
        // Recorded honestly: because both doors above are shut, deleting the
        // `!timeout.is_finite()` gate in `hook_timeout_setting` does NOT turn any test in
        // this file red — mutation-proved by running it. The gate is a guard for a `Value`
        // assembled by a path that does not exist yet, not the thing that rejects a
        // settings file today.
        assert_eq!(hook_timeout_duration(f64::MAX), Duration::MAX);
    }

    #[test]
    fn a_timeout_too_large_for_a_duration_clamps_instead_of_panicking() {
        // `Duration::from_secs_f64` PANICS past `Duration::MAX` (u64::MAX seconds,
        // ~5.8e20 s), so a huge-but-finite timeout aborted the process during config
        // load. Legacy has no working value there either, measured: `1e300 * 1000` is
        // `+∞` and `AbortSignal.timeout(+∞)` throws `TypeError: Value Infinity is
        // outside the range [0, 9007199254740991]`. So this pins "no panic, value kept
        // as large as representable", NOT parity with legacy's throw.
        assert_eq!(hook_timeout_duration(1e300), Duration::MAX);
        assert_eq!(hook_timeout_duration(1e21), Duration::MAX);
        assert_eq!(hook_timeout_duration(600.0), Duration::from_secs(600));
        assert_eq!(hook_timeout_duration(0.5), Duration::from_millis(500));
        assert_eq!(hook_timeout_duration(f64::MAX), Duration::MAX);
    }

    #[test]
    fn sibling_hooks_resolve_their_own_deadline_and_only_the_caller_can_cap_a_batch() {
        // The shape `NO_CALLER_BUDGET` protects. `effective_timeout` IS the resolution
        // rule, so it is checked directly rather than on a wall clock: a ZERO caller
        // budget means "no cap" and each command contributes its OWN timeout. Seeding the
        // batch budget from `command(event)` (which is `.commands_for(event).first()`)
        // makes hook #1's timeout the ceiling for every sibling, so a 600 s hook would die
        // alongside a 5 s one. Legacy resolves per hook instead:
        // `hook.timeout ? hook.timeout * 1000 : timeoutMs` (src/utils/hooks.ts:2148,
        // :2195, :3088, :3280), where the caller's `timeoutMs` defaults to
        // TOOL_HOOK_EXECUTION_TIMEOUT_MS (:1957, :3008, and ~30 further signatures).
        let quick = HookCommand::new("true", ["true".to_owned()]).timeout(Duration::from_secs(5));
        let slow = HookCommand::new("true", ["true".to_owned()]).timeout(Duration::from_secs(600));
        let uncapped = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: NO_CALLER_BUDGET,
        };
        assert_eq!(effective_timeout(&quick, &uncapped), Duration::from_secs(5));
        assert_eq!(
            effective_timeout(&slow, &uncapped),
            Duration::from_secs(600),
            "a later sibling must keep its own 600 s budget even though an earlier hook \
             of the same event declared 5 s — that is the whole point of NO_CALLER_BUDGET"
        );
        // A caller that DOES own a batch budget caps the hook that outruns it and leaves
        // one that already fits alone — which is wave 60's MIN semantics, unchanged by
        // this lane. (A 1500 ms budget here would cap BOTH, since 1500 ms < 5 s; that is
        // `a_session_end_budget_under_the_hook_kills_it_and_reports_timeout`'s job.)
        let batch = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::from_secs(10),
        };
        assert_eq!(
            effective_timeout(&slow, &batch),
            Duration::from_secs(10),
            "a real batch budget must cap the 600 s hook"
        );
        assert_eq!(
            effective_timeout(&quick, &batch),
            Duration::from_secs(5),
            "a batch budget must never EXTEND a hook that asked for less"
        );
    }

    /// The RUNTIME half of the test above, which only proved the arithmetic.
    /// `utils/hooks.ts` (`:4516` here, row `:929`) records this lane's debt in
    /// its own words: "the sibling-deadline fix has no runtime black-box proof
    /// (no probe here executed a hook and timed it)". Two real processes, an
    /// uncapped caller, and a 400 ms wall clock: hook #1 declares 60 s and
    /// finishes at once; hook #2 declares 60 s and intentionally sleeps past
    /// 400 ms. Both must therefore COMPLETE. Seed the batch budget from
    /// `command(event)` — hook #1's own 60 s — and nothing changes here; seed it
    /// from a short sibling instead and #2 is killed, which is exactly the
    /// regression this pins.
    ///
    /// The mutation that turns this red: make `effective_timeout` ignore a hook's
    /// own timeout when the caller passes ZERO (e.g. `NO_CALLER_BUDGET` →
    /// `TOOL_HOOK_EXECUTION_TIMEOUT`), or have `run_result` compute one budget
    /// and pass it to every sibling.
    #[test]
    fn two_siblings_under_an_uncapped_caller_each_run_to_completion() {
        let quick = fast_shell("exit 0").timeout(Duration::from_secs(60));
        // Long enough that a sibling-derived budget would have to kill it, short
        // enough that an uncapped run still finishes inside the test budget.
        let slow = fast_shell(&if cfg!(windows) {
            "ping -n 2 127.0.0.1 > NUL".to_owned()
        } else {
            "sleep 0.4".to_owned()
        })
        .timeout(Duration::from_secs(60));
        // `add_command`, NOT `with_command`: the latter routes through
        // `set_command` (`:1737`), which CLEARS the event's list first, so two
        // `with_command` calls leave one hook and this test would silently stop
        // being about siblings.
        let mut hooks = ProcessHooks::new();
        hooks.add_command(HookEvent::PreToolUse, quick);
        hooks.add_command(HookEvent::PreToolUse, slow);
        assert_eq!(
            hooks.commands_for(HookEvent::PreToolUse).len(),
            2,
            "both siblings must be registered, or this proves nothing about siblings"
        );
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: NO_CALLER_BUDGET,
        };
        let started = Instant::now();
        let result = hooks
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &context,
            )
            .expect("an uncapped caller must not kill either sibling");
        let elapsed = started.elapsed();
        // Both ran: `executed` is the count `run_result` accumulates per hook.
        assert_eq!(result.executed, 2, "both siblings ran: {result:?}");
        assert!(
            elapsed >= Duration::from_millis(200),
            "the slow sibling's duration is the witness that it actually ran \
             instead of being skipped: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(20),
            "a 40x margin over the sibling's own 60 s timeout means the caller's \
             ZERO budget stayed ZERO rather than becoming a short cap: {elapsed:?}"
        );
    }

    /// The negative control for the test above: a caller budget that IS short
    /// must still kill a long sibling, so "both completed" cannot be produced by
    /// a scheduler that simply ignores every deadline. Same two hooks, a 200 ms
    /// caller budget, and the result must be a `Timeout`.
    #[test]
    fn a_short_caller_budget_kills_the_same_sibling_that_runs_uncapped() {
        let slow = fast_shell(&if cfg!(windows) {
            "ping -n 30 127.0.0.1 > NUL".to_owned()
        } else {
            "sleep 30".to_owned()
        })
        .timeout(Duration::from_secs(60));
        let hooks = ProcessHooks::new().with_command(HookEvent::PreToolUse, slow);
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::from_millis(200),
        };
        let started = Instant::now();
        let error = hooks
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &context,
            )
            .expect_err("the same hook must die under a short caller budget");
        assert_eq!(hook_error_kind(&error), Some(HookErrorKind::Timeout));
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the caller budget, not the hook's own 60 s, must decide: {:?}",
            started.elapsed()
        );
    }

    /// A minimal shell invocation used by execution tests. PowerShell startup
    /// can take seconds on a loaded machine, so the exit-code contract is
    /// exercised through cmd/sh while `shell_selection_wraps_commands_like_the_legacy_cli`
    /// covers the PowerShell wrapper itself.
    fn fast_shell(command: &str) -> HookCommand {
        if cfg!(windows) {
            HookCommand::new("cmd", ["/c".to_owned(), command.to_owned()])
        } else {
            HookCommand::new("sh", ["-c".to_owned(), command.to_owned()])
        }
    }

    /// The millisecond regime the row left UNMEASURED: the deadline arithmetic
    /// above is checked at second granularity elsewhere; here real child
    /// processes prove a short budget is honored and still resolved per sibling.
    ///
    /// Every bound here is one-sided and deliberately loose. The deadlines
    /// themselves (400 ms, 3 s) are what separate an honored budget from
    /// "rounded up to a second or replaced by the 10 minute default", and a
    /// 20-thread `cargo test` run cannot move them; what load DOES move is
    /// process spawn and poll wakeup on both sides of them. A 150 ms deadline
    /// left no room for that: hooks run SEQUENTIALLY (`run_result` loops over
    /// `execute_command` and `?`s its error), so `cmd /c exit 0` needing 150 ms
    /// to start turns the second phase into a `Timeout` and fails its `expect`.
    #[test]
    fn sub_second_sibling_deadlines_are_honoured_per_hook_on_real_processes() {
        let long_sleep = if cfg!(windows) {
            "ping -n 30 127.0.0.1 > NUL".to_owned()
        } else {
            "sleep 30".to_owned()
        };
        let short_sleep = if cfg!(windows) {
            "ping -n 6 127.0.0.1 > NUL".to_owned()
        } else {
            "sleep 5".to_owned()
        };
        // 400 ms is a real sub-second deadline, not a rounding token: a 30 s
        // child dies. The deadline starts after the spawn, so this bound holds
        // by construction rather than by luck.
        let killer = fast_shell(&long_sleep).timeout(Duration::from_millis(400));
        let started = Instant::now();
        let error = ProcessHooks::new()
            .with_command(HookEvent::PreToolUse, killer)
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &HookContext {
                    cancelled: &AtomicBool::new(false),
                    timeout: NO_CALLER_BUDGET,
                },
            )
            .expect_err("400 ms must kill a 30 s child");
        let killed_at = started.elapsed();
        assert_eq!(hook_error_kind(&error), Some(HookErrorKind::Timeout));
        assert!(
            killed_at >= Duration::from_millis(400),
            "a 400 ms deadline must not fire before it elapses: {killed_at:?}"
        );
        assert!(
            killed_at < Duration::from_secs(10),
            "a 400 ms deadline must stay in the sub-second regime, not be \
             rounded up to a second or replaced by the 10 minute default: {killed_at:?}"
        );

        // The same short sibling, ordered FIRST, must not cap the sibling that
        // follows it: the second child outlives the first's deadline, so a
        // sibling-derived batch budget kills it.
        //
        // The 3 s deadline is the margin that matters. The deadline is enforced
        // by the SAME thread that runs the batch, so a starved caller reports a
        // fast hook as timed out: with a 1 s deadline, `cmd /c exit 0` was
        // already judged `Timeout` on a box running a concurrent build, and the
        // `expect` below failed. 3 s puts that starvation noise well under the
        // deadline while the 5 s sibling still clears it.
        let mut hooks = ProcessHooks::new();
        hooks.add_command(
            HookEvent::PreToolUse,
            fast_shell("exit 0").timeout(Duration::from_secs(3)),
        );
        hooks.add_command(
            HookEvent::PreToolUse,
            fast_shell(&short_sleep).timeout(Duration::from_secs(30)),
        );
        let started = Instant::now();
        let result = hooks
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &HookContext {
                    cancelled: &AtomicBool::new(false),
                    timeout: NO_CALLER_BUDGET,
                },
            )
            .expect("the 5 s sibling must outlive the 3 s sibling's deadline");
        let elapsed = started.elapsed();
        assert_eq!(result.executed, 2, "both siblings ran: {result:?}");
        assert!(
            elapsed >= Duration::from_millis(4000),
            "the second sibling actually slept past the first's 3 s deadline \
             (a sibling-derived batch budget would have stopped at ~3 s): {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(30),
            "its own 30 s budget, not the sibling's 3 s, decided: {elapsed:?}"
        );
    }

    // ------------------------------------------------------------------
    // The session working directory (getCwd, src/utils/cwd.ts:19-32)
    // ------------------------------------------------------------------
    //
    // Legacy spawns `execCommandHook`'s child with `cwd: safeCwd` and sets
    // `CLAUDE_PROJECT_DIR` from the same session (`src/utils/hooks.ts:884`,
    // `:929-980`). `process.cwd()` is never the source, so a hook that prints
    // either one must land in the session directory, not the directory the CLI
    // happened to start in.

    /// A command that prints its own working directory, then
    /// `CLAUDE_PROJECT_DIR`, one value per line.
    ///
    /// `cmd` on Windows and `sh` elsewhere — the same explicit wrappers
    /// [`fast_shell`] uses — so the assertion covers the argv shape the runner
    /// really spawns, without depending on a platform default shell.
    fn print_cwd_command() -> HookCommand {
        if cfg!(windows) {
            HookCommand::new(
                "cmd",
                ["/c".to_owned(), "cd & echo %CLAUDE_PROJECT_DIR%".to_owned()],
            )
        } else {
            HookCommand::new(
                "sh",
                [
                    "-c".to_owned(),
                    "pwd; echo \"$CLAUDE_PROJECT_DIR\"".to_owned(),
                ],
            )
        }
    }

    fn printed_cwd_and_project_dir(result: &HookRunResult) -> (String, String) {
        let stdout = result.stdout.clone().unwrap_or_default();
        let mut lines = stdout.lines().filter(|line| !line.trim().is_empty());
        let cwd = lines.next().unwrap_or_default().trim().to_owned();
        let project_dir = lines.next().unwrap_or_default().trim().to_owned();
        (cwd, project_dir)
    }

    /// Compare a path a child printed with the path the test handed the runner.
    ///
    /// Windows can report the same directory with different casing or an 8.3
    /// spelling (`cmd`'s `cd` echoes what `SetCurrentDirectory` stored), so the
    /// canonical forms are accepted as well. Both paths exist in every caller,
    /// which is what makes the canonicalize arm usable.
    fn same_dir(printed: &str, expected: &Path) -> bool {
        let printed = Path::new(printed);
        printed == expected
            || matches!(
                (std::fs::canonicalize(printed), std::fs::canonicalize(expected)),
                (Ok(a), Ok(b)) if a == b
            )
    }

    #[test]
    fn a_hook_spawns_in_the_session_cwd_and_names_it_as_claude_project_dir() {
        let session = tempfile::tempdir().unwrap();
        let process_cwd = std::env::current_dir().unwrap();
        assert!(
            !same_dir(&session.path().to_string_lossy(), &process_cwd),
            "the premise needs a session directory that is not the process \
             directory: {:?}",
            session.path()
        );
        let hooks = ProcessHooks::new()
            .with_session_cwd(session.path())
            .with_command(
                HookEvent::PreToolUse,
                print_cwd_command().timeout(Duration::from_secs(30)),
            );
        assert_eq!(hooks.session_cwd(), Some(session.path()));
        let result = hooks
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &HookContext {
                    cancelled: &AtomicBool::new(false),
                    timeout: NO_CALLER_BUDGET,
                },
            )
            .unwrap();
        assert_eq!(result.outcome, HookRunOutcome::Success, "{result:?}");
        assert_eq!(result.executed, 1);
        let (cwd, project_dir) = printed_cwd_and_project_dir(&result);
        assert!(
            same_dir(&cwd, session.path()),
            "the hook must run in the session cwd {:?}, not {cwd:?}",
            session.path()
        );
        assert!(
            same_dir(&project_dir, session.path()),
            "CLAUDE_PROJECT_DIR must name the session cwd {:?}, not {project_dir:?}",
            session.path()
        );
        assert!(
            !same_dir(&cwd, &process_cwd),
            "the process directory must not decide the hook's cwd: {cwd:?}"
        );
    }

    #[test]
    fn without_a_session_cwd_a_hook_falls_back_to_the_process_directory() {
        // The documented fallback: a runner that never received a session cwd
        // (an embedding host, a unit test) keeps the behaviour every existing
        // call site had — both the child's directory and CLAUDE_PROJECT_DIR are
        // the process directory. This is what makes the setter optional.
        let process_cwd = std::env::current_dir().unwrap();
        let hooks = ProcessHooks::new().with_command(
            HookEvent::PreToolUse,
            print_cwd_command().timeout(Duration::from_secs(30)),
        );
        let result = hooks
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &HookContext {
                    cancelled: &AtomicBool::new(false),
                    timeout: NO_CALLER_BUDGET,
                },
            )
            .unwrap();
        assert_eq!(result.outcome, HookRunOutcome::Success, "{result:?}");
        let (cwd, project_dir) = printed_cwd_and_project_dir(&result);
        assert!(
            same_dir(&cwd, &process_cwd),
            "an unset session cwd must fall back to the process directory \
             {process_cwd:?}, not {cwd:?}"
        );
        assert!(
            same_dir(&project_dir, &process_cwd),
            "CLAUDE_PROJECT_DIR must fall back with it, not {project_dir:?}"
        );
    }

    #[test]
    fn a_payload_without_a_cwd_is_stamped_with_the_session_cwd() {
        // `createBaseHookInput` always sets `cwd: getCwd()`
        // (`src/utils/hooks.ts:315-322`). The tool-hook call sites build their
        // document with `payload(...)`, which has none, so the runner fills it
        // in — unless the caller named a directory deliberately.
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session");
        let explicit = dir.path().join("explicit");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&explicit).unwrap();
        let marker = dir.path().join("payloads.jsonl");
        let hooks = ProcessHooks::new().with_session_cwd(&session).with_command(
            HookEvent::PreToolUse,
            HookCommand::shell_command(
                append_payload_command(&marker),
                HookShell::default_for_platform(),
            ),
        );
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: NO_CALLER_BUDGET,
        };

        hooks
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &context,
            )
            .unwrap();
        // A payload that names its own directory (`CwdChanged`, the worktree
        // inputs) keeps it: the stamping is a default, not an override.
        let requested = explicit.to_string_lossy().into_owned();
        hooks
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}, "cwd": requested}),
                &context,
            )
            .unwrap();

        let recorded: Vec<Value> = std::fs::read_to_string(&marker)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(recorded.len(), 2, "both runs delivered a payload");
        let stamped = recorded[0]["cwd"]
            .as_str()
            .expect("the session cwd is stamped onto a payload that omits it");
        assert!(
            same_dir(stamped, &session),
            "the stamp must be the session cwd {session:?}, not {stamped:?}"
        );
        assert_eq!(
            recorded[1]["cwd"].as_str(),
            Some(requested.as_str()),
            "an explicit payload cwd is never overwritten"
        );
    }

    /// `createBaseHookInput` sets `cwd: getCwd()` — session state
    /// (`src/utils/cwd.ts:19-32`), which a `process.chdir` does not move. So a
    /// constructor that is offered the session directory must take it, and only
    /// a caller with no session may fall back to the process directory.
    #[test]
    fn a_hook_base_takes_the_session_cwd_and_only_falls_back_to_the_process_one() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session");
        std::fs::create_dir_all(&session).unwrap();
        let process = std::env::current_dir().unwrap();

        let with_session = HookBaseInput::current_in("session-1", Some(&session));
        assert!(
            same_dir(&with_session.cwd, &session),
            "the session cwd is the legacy value, not {process:?}"
        );
        assert_eq!(with_session.session_id, "session-1");

        // No session to ask (an embedding host, a unit test): the process
        // directory is the documented compatibility floor, unchanged.
        assert!(same_dir(&HookBaseInput::current("session-1").cwd, &process));
        assert!(same_dir(
            &HookBaseInput::current_in("session-1", Some(Path::new(""))).cwd,
            &process
        ));
    }

    /// The transcript `createBaseHookInput` resolves for a session id, in the
    /// layout both live writers use (`session_transcript_path`). `None` when the
    /// data home does not resolve — the field then honestly stays empty.
    fn expected_transcript(cwd: &Path, session_id: &str) -> Option<String> {
        let paths = crate::bootstrap::LifecyclePaths::resolve().ok()?;
        Some(
            crate::git_operation::session_transcript_path(&paths.data_dir, cwd, session_id)
                .to_string_lossy()
                .into_owned(),
        )
    }

    /// A builder that only knows the message hands its base to the runner,
    /// which owns the session state legacy's `createBaseHookInput` reads. Each
    /// field is filled only when the base left it empty; a directory the caller
    /// chose is not a choice the runner may overrule.
    #[test]
    fn session_base_fills_the_session_fields_without_overwriting_the_callers() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session");
        let chosen = dir.path().join("chosen");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&chosen).unwrap();
        let mut hooks = ProcessHooks::new().with_session_cwd(&session);
        hooks.set_session_id("session-from-runner");

        // Empty base: the shape a notifier with nothing but a message builds.
        let filled = hooks.session_base(&HookBaseInput::default());
        assert_eq!(filled.session_id, "session-from-runner");
        assert!(same_dir(&filled.cwd, &session));
        assert_eq!(
            filled.transcript_path,
            expected_transcript(&session, "session-from-runner").unwrap_or_default(),
            "an unresolvable data home leaves the field empty instead of guessing"
        );

        // Everything the caller supplied survives untouched.
        let explicit = HookBaseInput::current_in("caller-session", Some(&chosen))
            .transcript_path("/tmp/caller.jsonl");
        assert_eq!(hooks.session_base(&explicit), explicit);

        // `current`'s process-directory cwd is a default, not a decision: the
        // session cwd replaces it, while the caller's session id stands.
        let derived = hooks.session_base(&HookBaseInput::current("caller-session"));
        assert_eq!(derived.session_id, "caller-session");
        assert!(same_dir(&derived.cwd, &session));
        assert_eq!(
            derived.transcript_path,
            expected_transcript(&session, "caller-session").unwrap_or_default()
        );
    }

    #[test]
    fn exit_code_two_blocks_with_stderr_and_other_codes_are_non_blocking() {
        let blocking = fast_shell("exit 2").timeout(Duration::from_secs(30));
        let hooks = ProcessHooks::new().with_command(HookEvent::PreToolUse, blocking);
        let result = hooks
            .run_result_with_context(
                HookEvent::PreToolUse,
                &json!({"tool_name":"Bash"}),
                &HookContext {
                    cancelled: &AtomicBool::new(false),
                    timeout: Duration::ZERO,
                },
            )
            .unwrap();
        assert_eq!(result.outcome, HookRunOutcome::Blocking);
        let blocking = result.blocking_error.expect("exit 2 must block");
        assert!(blocking.blocking_error.contains("No stderr output"));
        assert!(blocking.command.contains("exit 2"));

        let failing = fast_shell("exit 3").timeout(Duration::from_secs(30));
        let hooks = ProcessHooks::new().with_command(HookEvent::PreToolUse, failing);
        let result = hooks
            .run_result_with_context(
                HookEvent::PreToolUse,
                &json!({"tool_name":"Bash"}),
                &HookContext {
                    cancelled: &AtomicBool::new(false),
                    timeout: Duration::ZERO,
                },
            )
            .unwrap();
        assert_eq!(result.outcome, HookRunOutcome::NonBlockingError);
        assert!(result.system_messages[0].contains("non-blocking status code"));
        assert!(result.system_messages[0].contains("exit 3"));
    }

    #[test]
    fn json_decision_documents_cover_context_and_permission_fields() {
        let result = outcome_from_json_value(
            &json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": "no writes",
                    "updatedInput": {"file_path": "safe.rs"},
                    "additionalContext": "remember this"
                }
            }),
            "guard.sh",
            HookEvent::PreToolUse,
        )
        .unwrap();
        assert_eq!(result.outcome, HookRunOutcome::Blocking);
        assert_eq!(result.permission_behavior, Some(PermissionBehavior::Deny));
        assert_eq!(
            result.blocking_error.as_ref().unwrap().blocking_error,
            "no writes"
        );
        assert_eq!(result.additional_contexts, vec!["remember this"]);
        // A deny decision never rewrites tool input.
        let mut aggregate = HookRunResult::default();
        merge_hook_result(&mut aggregate, result);
        assert!(aggregate.updated_input.is_none());
        assert_eq!(aggregate.outcome, HookRunOutcome::Blocking);

        let session = outcome_from_json_value(
            &json!({"hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": "ctx",
                "initialUserMessage": "hello",
                "watchPaths": ["/tmp"]
            }}),
            "init.sh",
            HookEvent::SessionStart,
        )
        .unwrap();
        assert_eq!(session.initial_user_message.as_deref(), Some("hello"));
        assert_eq!(session.watch_paths, vec!["/tmp"]);
        assert_eq!(session.additional_contexts, vec!["ctx"]);

        let post = outcome_from_json_value(
            &json!({"hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "updatedMCPToolOutput": {"content": []}
            }}),
            "post.sh",
            HookEvent::PostToolUse,
        )
        .unwrap();
        assert!(post.updated_mcp_tool_output.is_some());

        let stop = outcome_from_json_value(
            &json!({"continue": false, "stopReason": "halt", "systemMessage": "warn"}),
            "stop.sh",
            HookEvent::Stop,
        )
        .unwrap();
        assert!(stop.prevent_continuation);
        assert_eq!(stop.stop_reason.as_deref(), Some("halt"));
        assert_eq!(stop.system_messages, vec!["warn"]);

        // A mismatched event name is an error, as in the legacy parser.
        assert!(
            outcome_from_json_value(
                &json!({"hookSpecificOutput": {"hookEventName": "Stop"}}),
                "x.sh",
                HookEvent::PreToolUse,
            )
            .is_err()
        );
    }

    #[test]
    fn permission_precedence_is_deny_then_ask_then_allow() {
        let mut aggregate = HookRunResult::default();
        merge_hook_result(
            &mut aggregate,
            HookRunResult {
                permission_behavior: Some(PermissionBehavior::Allow),
                ..HookRunResult::default()
            },
        );
        assert_eq!(
            aggregate.permission_behavior,
            Some(PermissionBehavior::Allow)
        );
        merge_hook_result(
            &mut aggregate,
            HookRunResult {
                permission_behavior: Some(PermissionBehavior::Ask),
                ..HookRunResult::default()
            },
        );
        assert_eq!(aggregate.permission_behavior, Some(PermissionBehavior::Ask));
        merge_hook_result(
            &mut aggregate,
            HookRunResult {
                permission_behavior: Some(PermissionBehavior::Deny),
                outcome: HookRunOutcome::Blocking,
                blocking_error: Some(HookBlockingError {
                    blocking_error: "denied".into(),
                    command: "guard".into(),
                }),
                ..HookRunResult::default()
            },
        );
        assert_eq!(
            aggregate.permission_behavior,
            Some(PermissionBehavior::Deny)
        );
        // ask must not downgrade an existing deny
        merge_hook_result(
            &mut aggregate,
            HookRunResult {
                permission_behavior: Some(PermissionBehavior::Ask),
                ..HookRunResult::default()
            },
        );
        assert_eq!(
            aggregate.permission_behavior,
            Some(PermissionBehavior::Deny)
        );
        // updatedInput applies when the hook made no permission decision.
        merge_hook_result(
            &mut aggregate,
            HookRunResult {
                updated_input: Some(json!({"file_path":"x"})),
                ..HookRunResult::default()
            },
        );
        assert_eq!(aggregate.updated_input, Some(json!({"file_path":"x"})));
    }

    #[test]
    fn once_hooks_run_a_single_time() {
        let command = if cfg!(windows) {
            HookCommand::new(
                "python",
                [
                    "-c".into(),
                    "print('{\"hookSpecificOutput\":{\"hookEventName\":\"SessionStart\",\"additionalContext\":\"ran\"}}', flush=True)".into(),
                ],
            )
        } else {
            HookCommand::new(
                "sh",
                [
                    "-c".into(),
                    "printf '%s\\n' '{\"hookSpecificOutput\":{\"hookEventName\":\"SessionStart\",\"additionalContext\":\"ran\"}}'".into(),
                ],
            )
        }
        .once()
        .timeout(Duration::from_secs(5));
        let hooks = ProcessHooks::new().with_command(HookEvent::SessionStart, command);
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::ZERO,
        };
        let first = hooks
            .run_result(HookEvent::SessionStart, &Value::Null, &context)
            .unwrap();
        assert_eq!(first.executed, 1);
        assert_eq!(first.additional_contexts, vec!["ran"]);
        let second = hooks
            .run_result(HookEvent::SessionStart, &Value::Null, &context)
            .unwrap();
        assert_eq!(second.executed, 0);
    }

    #[test]
    fn http_hooks_are_skipped_for_session_start_and_setup() {
        // Evidence: src/utils/hooks.ts:1850-1864 — legacy drops HTTP hooks for
        // these two events before execution.
        assert!(http_hook_supported_for_event(HookEvent::PreToolUse));
        assert!(!http_hook_supported_for_event(HookEvent::SessionStart));
        assert!(!http_hook_supported_for_event(HookEvent::Setup));
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::from_secs(5),
        };
        // The URL is unreachable: if the gate leaked, this would try to connect
        // and fail instead of returning an empty aggregate.
        let hooks = ProcessHooks::new().with_command(
            HookEvent::SessionStart,
            HookCommand::http("http://127.0.0.1:9/hook", []),
        );
        let result = hooks
            .run_result(HookEvent::SessionStart, &Value::Null, &context)
            .unwrap();
        assert_eq!(result.executed, 0);
        // Command hooks on the same event still run.
        let hooks = ProcessHooks::new().with_command(
            HookEvent::Setup,
            fast_shell("exit 0").timeout(Duration::from_secs(30)),
        );
        let result = hooks
            .run_result(HookEvent::Setup, &Value::Null, &context)
            .unwrap();
        assert_eq!(result.executed, 1);
    }

    #[test]
    fn identical_hooks_collapse_and_namespaces_keep_hooks_separate() {
        // Evidence: src/utils/hooks.ts:1712-1806 (dedup) + 1453-1455 (key).
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::ZERO,
        };
        let mut hooks = ProcessHooks::new();
        hooks.add_command(
            HookEvent::Stop,
            fast_shell("exit 0").timeout(Duration::from_secs(30)),
        );
        // Same identity (namespace + shell + command + if): collapses even
        // though the matcher differs (`*` vs no matcher), because the matcher
        // is not part of the key.
        hooks.add_command(
            HookEvent::Stop,
            fast_shell("exit 0")
                .matcher("*")
                .timeout(Duration::from_secs(30)),
        );
        let result = hooks
            .run_result(HookEvent::Stop, &Value::Null, &context)
            .unwrap();
        assert_eq!(result.executed, 1, "duplicate hooks must collapse");

        // A different source namespace (plugin/skill root stamped on `cwd`)
        // keeps hooks separate, matching the gh-29724 namespacing rule.
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        let mut namespaced = ProcessHooks::new();
        namespaced.add_command(
            HookEvent::Stop,
            fast_shell("exit 0")
                .cwd(left.path())
                .timeout(Duration::from_secs(30)),
        );
        namespaced.add_command(
            HookEvent::Stop,
            fast_shell("exit 0")
                .cwd(right.path())
                .timeout(Duration::from_secs(30)),
        );
        let result = namespaced
            .run_result(HookEvent::Stop, &Value::Null, &context)
            .unwrap();
        assert_eq!(
            result.executed, 2,
            "distinct source roots must not collapse"
        );
    }

    #[test]
    fn failing_once_hooks_stay_registered_until_a_successful_run() {
        // Evidence: src/utils/hooks.ts:2918-2921 invokes `onHookSuccess` only
        // when `result.outcome === 'success'`; registerSkillHooks.ts:35-43
        // removes the one-shot hook from there.
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::ZERO,
        };
        let hooks = ProcessHooks::new().with_command(
            HookEvent::PreToolUse,
            fast_shell("exit 3").once().timeout(Duration::from_secs(30)),
        );
        let first = hooks
            .run_result(HookEvent::PreToolUse, &Value::Null, &context)
            .unwrap();
        assert_eq!(first.outcome, HookRunOutcome::NonBlockingError);
        assert_eq!(first.executed, 1);
        // The failure did not consume the one-shot hook: it runs again.
        let second = hooks
            .run_result(HookEvent::PreToolUse, &Value::Null, &context)
            .unwrap();
        assert_eq!(second.executed, 1, "a failed once hook stays registered");

        // A successful run does consume it.
        let hooks = ProcessHooks::new().with_command(
            HookEvent::PreToolUse,
            fast_shell("exit 0").once().timeout(Duration::from_secs(30)),
        );
        assert_eq!(
            hooks
                .run_result(HookEvent::PreToolUse, &Value::Null, &context)
                .unwrap()
                .executed,
            1
        );
        assert_eq!(
            hooks
                .run_result(HookEvent::PreToolUse, &Value::Null, &context)
                .unwrap()
                .executed,
            0,
            "a successful once hook is consumed"
        );
    }

    #[test]
    fn async_hooks_do_not_block_and_rewake_notifications_are_drainable() {
        let command = fast_shell("exit 2")
            .background(true)
            .timeout(Duration::from_secs(30));
        let hooks = ProcessHooks::new().with_command(HookEvent::Stop, command);
        let started = Instant::now();
        let result = hooks
            .run_result(
                HookEvent::Stop,
                &Value::Null,
                &HookContext {
                    cancelled: &AtomicBool::new(false),
                    timeout: Duration::ZERO,
                },
            )
            .unwrap();
        assert_eq!(result.executed, 0);
        assert!(started.elapsed() < Duration::from_secs(2));
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut notifications = Vec::new();
        while Instant::now() < deadline && notifications.is_empty() {
            notifications = hooks.drain_async_notifications();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(notifications.len(), 1);
        assert!(
            notifications[0].contains("blocking error"),
            "unexpected notification: {}",
            notifications[0]
        );
        assert!(hooks.drain_async_notifications().is_empty());
    }

    #[test]
    fn agent_hooks_load_alongside_command_hooks() {
        let hooks = load_hooks_settings(&json!({"hooks": {
            "PreToolUse": [{"hooks": [
                {"type": "agent", "prompt": "verify the edit"},
                {"type": "command", "command": "ok.sh"}
            ]}]
        }}))
        .unwrap();
        assert_eq!(hooks.unsupported().len(), 1);
        assert_eq!(hooks.unsupported()[0].event, HookEvent::PreToolUse);
        assert_eq!(hooks.unsupported()[0].kind, "agent");
        let commands = hooks.commands_for(HookEvent::PreToolUse);
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].kind, HookKind::Agent);
        assert_eq!(commands[0].prompt.as_deref(), Some("verify the edit"));
        assert_eq!(commands[1].kind, HookKind::Command);
        assert!(!hooks.is_empty());

        // A bare map (plugin manifest / skill frontmatter) keeps the
        // pre-existing residual: the hook is reported, not loaded.
        let bare = load_hooks_settings(&json!({
            "PreToolUse": [{"hooks": [{"type": "agent", "prompt": "verify"}]}]
        }))
        .unwrap();
        assert_eq!(bare.unsupported().len(), 1);
        assert!(bare.is_empty());
    }

    #[test]
    fn shell_selection_wraps_commands_like_the_legacy_cli() {
        let (program, args) = HookShell::Bash.wrap("echo hi");
        assert_eq!(program, "sh");
        assert_eq!(args, vec!["-c".to_owned(), "echo hi".to_owned()]);
        let (program, args) = HookShell::PowerShell.wrap("Write-Output hi");
        assert_eq!(program, "powershell");
        assert_eq!(args[0], "-NoLogo");
        assert_eq!(args[args.len() - 1], "Write-Output hi");
        assert_eq!(
            HookShell::default_for_platform().as_str(),
            if cfg!(windows) { "powershell" } else { "bash" }
        );
    }

    /// Run one hook command through the real runner against a real child.
    ///
    /// Every test below spawns a scripted child, exactly as the existing
    /// exit-code test does; none of them mock the runner. The timeout is bounded
    /// so a wedged child fails the test instead of hanging the suite.
    fn run_one(event: HookEvent, command: HookCommand) -> HookRunResult {
        let hooks =
            ProcessHooks::new().with_command(event, command.timeout(Duration::from_secs(20)));
        hooks
            .run_result_with_context(
                event,
                &payload(event, "Bash", "call-1", json!({"command": "ls"})),
                &HookContext {
                    cancelled: &AtomicBool::new(false),
                    timeout: Duration::ZERO,
                },
            )
            .expect("a hook whose stdout is not a decision document must not fail the run")
    }

    /// Print `text` on stdout and exit with `code`, under a real child.
    ///
    /// `fast_shell` is `cmd /c` on Windows, where `printf` resolves to a Git Bash
    /// binary that treats the whole rest of the line as a format string — so
    /// `printf 'x'; exit 2` prints `x; exit 2` and exits 0. These tests need the
    /// literal bytes and a chosen exit code, so they use Python on Windows (the
    /// same precedent as `process_hook_returns_before_child_exits`) and `sh`
    /// elsewhere.
    fn print_then_exit(text: &str, code: i32) -> HookCommand {
        // A single-quoted POSIX literal: `printf '%s'` must receive the BYTES, so
        // the text cannot go through Rust's `Debug` escaping (which would emit a
        // literal backslash-n that POSIX `printf` leaves alone). `'\''` is the
        // standard way to embed a quote.
        let quoted = format!("'{}'", text.replace('\'', r"'\''"));
        if cfg!(windows) {
            HookCommand::new(
                "python",
                [
                    "-c".to_owned(),
                    format!("import sys;sys.stdout.write({text:?});sys.exit({code})"),
                ],
            )
        } else {
            HookCommand::new(
                "sh",
                [
                    "-c".to_owned(),
                    format!("printf '%s' {quoted}; exit {code}"),
                ],
            )
        }
    }

    #[test]
    fn malformed_json_output_on_exit_zero_lets_the_tool_call_proceed() {
        // Legacy's `parseHookOutput` calls `jsonParse` inside a try; a throw is
        // caught and the hook falls through to the `status === 0` success branch
        // with `plainText = stdout` (src/utils/hooks.ts:447-450, :2617-2645).
        // A hook that traces `{build starting` (or a shell's brace progress, or
        // a Python dict repr) therefore SUCCEEDS. The port returned `Err` here,
        // which `rust/main.rs:8726-8729` turns into `ToolResult::failure` — every
        // tool call failed. Measured against a real legacy child: the same input
        // yields `hook_success` with content `{build starting`.
        let result = run_one(HookEvent::PreToolUse, print_then_exit("{build starting", 0));
        assert_eq!(
            result.outcome,
            HookRunOutcome::Success,
            "malformed JSON on exit 0 must not be a failure: {result:?}"
        );
        assert!(
            result.blocking_error.is_none(),
            "and it must not block: {result:?}"
        );
        // The stdout reaches the model as plain-text content, exactly as legacy's
        // `hook_success.content = result.stdout.trim()`.
        assert_eq!(result.output.as_deref(), Some("{build starting"));

        // A Python-style dict repr is the same class of input.
        let python = run_one(HookEvent::PreToolUse, print_then_exit("{'a': 1}", 0));
        assert_eq!(python.outcome, HookRunOutcome::Success);
        assert_eq!(python.output.as_deref(), Some("{'a': 1}"));

        // The consequence the tool loop sees. `run_with_context` is the seam
        // `rust/main.rs` `run_tool_hook` calls; `to_outcome` is what it matches
        // on. Legacy proceeds with the tool call here, so this must be
        // `Allow` — not `Block`, and not an `Err` that main turns into
        // `ToolResult::failure`.
        let hooks = ProcessHooks::new().with_command(
            HookEvent::PreToolUse,
            print_then_exit("{build starting", 0).timeout(Duration::from_secs(20)),
        );
        assert_eq!(
            hooks
                .run_with_context(
                    HookEvent::PreToolUse,
                    &payload(HookEvent::PreToolUse, "Bash", "c", json!({"command": "ls"})),
                    &HookContext {
                        cancelled: &AtomicBool::new(false),
                        timeout: Duration::ZERO,
                    },
                )
                .expect("the tool loop must not receive an Err for hook output"),
            HookOutcome::Allow,
            "the tool call must proceed"
        );
    }

    #[test]
    fn schema_invalid_json_on_exit_zero_is_non_blocking_not_a_failure() {
        // A document that parses but fails the output schema is
        // `hook_non_blocking_error` (src/utils/hooks.ts:2504-2531): the tool call
        // still proceeds. It is NOT the same arm as malformed JSON — that one is
        // a success carrying plain text, this one carries a validation message
        // and no stdout. Keeping them distinct is the point of this test.
        let result = run_one(
            HookEvent::PreToolUse,
            print_then_exit("{\"decision\":\"nope\"}", 0),
        );
        assert_eq!(
            result.outcome,
            HookRunOutcome::NonBlockingError,
            "schema-invalid JSON is non-blocking, not fatal: {result:?}"
        );
        assert!(result.blocking_error.is_none(), "{result:?}");
        assert_eq!(result.output, None, "no plain-text content in this arm");
        let message = result.system_messages.first().expect("a diagnostic");
        assert!(
            message.starts_with("JSON validation failed:"),
            "legacy's attachment text: {message}"
        );
        assert!(
            message.contains("Unknown hook decision type: nope"),
            "the schema rejection's own reason must survive: {message}"
        );
    }

    #[test]
    fn exit_two_still_blocks_after_the_json_ordering_fix() {
        // The guard against this change widening into "stop blocking anything".
        // Two arms: exit 2 with no JSON (stderr is the reason) and exit 2 with
        // malformed JSON (still blocks — legacy decides the parse failure is
        // plain text, then `status === 2` blocks). Both must remain blocking.
        let plain = if cfg!(windows) {
            HookCommand::new(
                "python",
                [
                    "-c".to_owned(),
                    "import sys;sys.stderr.write('denied: no writes');sys.exit(2)".to_owned(),
                ],
            )
        } else {
            HookCommand::new(
                "sh",
                [
                    "-c".to_owned(),
                    "printf '%s' 'denied: no writes' >&2; exit 2".to_owned(),
                ],
            )
        };
        let plain = run_one(HookEvent::PreToolUse, plain);
        assert_eq!(plain.outcome, HookRunOutcome::Blocking);
        let blocking = plain.blocking_error.expect("exit 2 must block");
        assert!(
            blocking.blocking_error.ends_with("denied: no writes"),
            "legacy's reason is stderr, not stdout: {}",
            blocking.blocking_error
        );

        let malformed = run_one(HookEvent::PreToolUse, print_then_exit("{oops", 2));
        assert_eq!(
            malformed.outcome,
            HookRunOutcome::Blocking,
            "a first line starting with a brace must not disable exit-2 blocking: {malformed:?}"
        );
        assert!(
            malformed
                .blocking_error
                .as_ref()
                .is_some_and(|error| error.blocking_error.contains("No stderr output")),
            "{malformed:?}"
        );
    }

    #[test]
    fn the_exit_code_is_carried_for_the_streamed_frame() {
        // Legacy labels the streamed `hook_response` from the EXIT CODE, not from
        // the decision: `outcome: result.status === 0 ? 'success' : 'error'`
        // (`src/utils/hooks.ts:2606`, `:2657`, `:2680`), and the frame carries
        // `exit_code` (`src/cli/print.ts:664-665`). A hook that exits 2 BLOCKS but
        // its frame says `error`; a decision document that blocks on exit 0 says
        // `success`. Carrying the code is what lets the emitter use that rule
        // instead of `Result::is_ok`, which labelled a blocking hook `success`
        // (rust/main.rs:6898). The emitter itself lives in main.rs — see NOTES.
        let blocked_by_exit = run_one(HookEvent::PreToolUse, print_then_exit("denied\n", 2));
        assert_eq!(blocked_by_exit.outcome, HookRunOutcome::Blocking);
        assert_eq!(blocked_by_exit.exit_code, Some(2), "exit 2 is `error`");

        // A multi-line document cannot short-circuit on line 1, so it is decided
        // after the child exits and the real code is observable.
        let blocked_by_document = run_one(
            HookEvent::PreToolUse,
            print_then_exit("{\n \"decision\": \"block\",\n \"reason\": \"x\"\n}", 0),
        );
        assert_eq!(blocked_by_document.outcome, HookRunOutcome::Blocking);
        assert_eq!(
            blocked_by_document.exit_code,
            Some(0),
            "a document that blocks on exit 0 is still `success`"
        );

        let failed = run_one(HookEvent::PreToolUse, print_then_exit("boom\n", 3));
        assert_eq!(failed.outcome, HookRunOutcome::NonBlockingError);
        assert_eq!(failed.exit_code, Some(3));
    }

    #[test]
    fn a_decision_document_wins_over_the_exit_code() {
        // Measured: legacy parses and validates stdout BEFORE consulting the exit
        // code, so `{"decision":"approve"}` with exit 3 is a success (it sets
        // permissionBehavior `allow`), not a non-blocking error. The inverse
        // case — a `block` document with exit 0 — blocks.
        let allow_on_exit_three = run_one(
            HookEvent::PreToolUse,
            print_then_exit("{\"decision\":\"approve\"}", 3),
        );
        assert_eq!(
            allow_on_exit_three.outcome,
            HookRunOutcome::Success,
            "the document decides, not the exit code: {allow_on_exit_three:?}"
        );
        assert_eq!(
            allow_on_exit_three.permission_behavior,
            Some(PermissionBehavior::Allow)
        );

        let block_on_exit_zero = run_one(
            HookEvent::PreToolUse,
            print_then_exit("{\"decision\":\"block\",\"reason\":\"nope\"}", 0),
        );
        assert_eq!(block_on_exit_zero.outcome, HookRunOutcome::Blocking);
        assert_eq!(
            block_on_exit_zero
                .blocking_error
                .as_ref()
                .map(|error| error.blocking_error.as_str()),
            Some("nope")
        );
    }

    #[test]
    fn the_whole_stdout_is_one_document_not_a_line_scan() {
        // `parseHookOutput` trims the WHOLE stdout and hands it to `JSON.parse`
        // once (`src/utils/hooks.ts:404-411`), so multi-line JSON is a decision
        // document and anything that merely CONTAINS a document is not. Probed
        // against a real legacy child: the multi-line object below blocks with
        // reason `x`; `starting up\n{"decision":"block"}` succeeds as plain text.
        // The old `decision_documents_are_found_in_noisy_output` asserted the
        // opposite for the second case — it encoded an invented line scanner.
        let multiline = run_one(
            HookEvent::PreToolUse,
            print_then_exit("{\n \"decision\": \"block\",\n \"reason\": \"x\"\n}", 0),
        );
        assert_eq!(
            multiline.outcome,
            HookRunOutcome::Blocking,
            "multi-line JSON is one document, not a non-decision: {multiline:?}"
        );
        assert_eq!(
            multiline
                .blocking_error
                .as_ref()
                .map(|error| error.blocking_error.as_str()),
            Some("x")
        );

        // Leading plain text means the whole stdout is not a document.
        let leading_noise = run_one(
            HookEvent::PreToolUse,
            print_then_exit("starting up\n{\"decision\":\"block\"}", 0),
        );
        assert_eq!(
            leading_noise.outcome,
            HookRunOutcome::Success,
            "text before the brace is plain output, never a decision: {leading_noise:?}"
        );
        assert!(leading_noise.blocking_error.is_none());
        assert!(
            leading_noise
                .output
                .as_deref()
                .is_some_and(|text| text.starts_with("starting up")),
            "the whole stdout is the content: {:?}",
            leading_noise.output
        );
    }

    #[test]
    fn env_expansion_is_limited_to_the_allowlist() {
        let allowed = std::collections::BTreeSet::from(["HOME".to_owned()]);
        assert_eq!(expand_env_vars("$SECRET", &allowed), "");
        assert_eq!(expand_env_vars("x${SECRET}y", &allowed), "xy");
        assert_eq!(
            expand_env_vars("${HOME}", &allowed),
            std::env::var("HOME").unwrap_or_default()
        );
    }

    // -- per-event match queries ------------------------------------------

    #[test]
    fn every_event_matches_the_legacy_payload_field() {
        // `getMatchingHooks` derives the matcher query from a different field per
        // event; a matcher written for the wrong field silently never fires.
        assert_eq!(HookEvent::PreToolUse.match_field(), Some("tool_name"));
        assert_eq!(HookEvent::PostToolUse.match_field(), Some("tool_name"));
        assert_eq!(
            HookEvent::PostToolUseFailure.match_field(),
            Some("tool_name")
        );
        assert_eq!(
            HookEvent::PermissionRequest.match_field(),
            Some("tool_name")
        );
        assert_eq!(HookEvent::PermissionDenied.match_field(), Some("tool_name"));
        assert_eq!(HookEvent::SessionStart.match_field(), Some("source"));
        assert_eq!(HookEvent::Setup.match_field(), Some("trigger"));
        assert_eq!(HookEvent::PreCompact.match_field(), Some("trigger"));
        assert_eq!(HookEvent::PostCompact.match_field(), Some("trigger"));
        assert_eq!(
            HookEvent::Notification.match_field(),
            Some("notification_type")
        );
        assert_eq!(HookEvent::SessionEnd.match_field(), Some("reason"));
        assert_eq!(HookEvent::StopFailure.match_field(), Some("error"));
        assert_eq!(HookEvent::SubagentStart.match_field(), Some("agent_type"));
        assert_eq!(HookEvent::SubagentStop.match_field(), Some("agent_type"));
        assert_eq!(
            HookEvent::Elicitation.match_field(),
            Some("mcp_server_name")
        );
        assert_eq!(
            HookEvent::ElicitationResult.match_field(),
            Some("mcp_server_name")
        );
        assert_eq!(HookEvent::ConfigChange.match_field(), Some("source"));
        assert_eq!(
            HookEvent::InstructionsLoaded.match_field(),
            Some("load_reason")
        );
        assert_eq!(HookEvent::FileChanged.match_field(), Some("file_path"));
        // Events with no match query at all.
        for event in [
            HookEvent::Stop,
            HookEvent::UserPromptSubmit,
            HookEvent::TeammateIdle,
            HookEvent::TaskCreated,
            HookEvent::TaskCompleted,
            HookEvent::WorktreeCreate,
            HookEvent::WorktreeRemove,
            HookEvent::CwdChanged,
        ] {
            assert_eq!(event.match_field(), None, "{}", event);
            assert_eq!(event.match_query(&json!({"source":"x"})), "");
        }
        // Every event resolves its query out of a matching payload.
        assert_eq!(
            HookEvent::SessionStart.match_query(&json!({"source":"resume"})),
            "resume"
        );
        assert_eq!(
            HookEvent::PreCompact.match_query(&json!({"trigger":"auto"})),
            "auto"
        );
        assert_eq!(
            HookEvent::SessionEnd.match_query(&json!({"reason":"logout"})),
            "logout"
        );
        assert_eq!(
            HookEvent::StopFailure.match_query(&json!({"error":"rate_limit"})),
            "rate_limit"
        );
        assert_eq!(
            HookEvent::SubagentStop.match_query(&json!({"agent_type":"Explore"})),
            "Explore"
        );
        assert_eq!(
            HookEvent::Notification.match_query(&json!({"notification_type":"perm"})),
            "perm"
        );
        assert_eq!(
            HookEvent::Elicitation.match_query(&json!({"mcp_server_name":"slack"})),
            "slack"
        );
        assert_eq!(
            HookEvent::InstructionsLoaded.match_query(&json!({"load_reason":"compact"})),
            "compact"
        );
        // A missing field yields an empty query rather than a panic.
        assert_eq!(HookEvent::SessionStart.match_query(&json!({})), "");
    }

    #[test]
    fn file_changed_matchers_name_the_bare_filename() {
        // The watcher fires with an absolute path; legacy matches the basename,
        // so `.envrc` matches `/home/x/project/.envrc`.
        assert_eq!(
            HookEvent::FileChanged.match_query(&json!({"file_path":"/home/x/project/.envrc"})),
            ".envrc"
        );
        let command = HookCommand::new("true", Vec::<String>::new())
            .matcher(".envrc|.env")
            .timeout(Duration::from_secs(5));
        let hooks = ProcessHooks::new().with_command(HookEvent::FileChanged, command);
        assert_eq!(
            hooks
                .commands_for(HookEvent::FileChanged)
                .first()
                .unwrap()
                .matcher
                .as_deref(),
            Some(".envrc|.env")
        );
        // Through the matcher gate, an unrelated file is skipped and the named
        // file matches regardless of its directory.
        let payload = json!({"file_path":"/tmp/other.txt"});
        assert!(!hook_applies(
            &hooks.commands_for(HookEvent::FileChanged)[0],
            HookEvent::FileChanged,
            &payload
        ));
        let payload = json!({"file_path":"/anywhere/deep/.env"});
        assert!(hook_applies(
            &hooks.commands_for(HookEvent::FileChanged)[0],
            HookEvent::FileChanged,
            &payload
        ));
    }

    #[test]
    fn non_tool_events_match_their_own_field_not_the_tool_name() {
        // A SessionStart matcher of "resume" gates on `source`, so a payload
        // that only carries `tool_name` must not match.
        let hooks = ProcessHooks::new().with_command(
            HookEvent::SessionStart,
            HookCommand::new("true", Vec::<String>::new()).matcher("resume"),
        );
        let command = &hooks.commands_for(HookEvent::SessionStart)[0];
        assert!(!hook_applies(
            command,
            HookEvent::SessionStart,
            &json!({"tool_name":"resume"})
        ));
        assert!(hook_applies(
            command,
            HookEvent::SessionStart,
            &json!({"source":"resume"})
        ));
        assert!(!hook_applies(
            command,
            HookEvent::SessionStart,
            &json!({"source":"clear"})
        ));
        // The same matcher on a tool event gates the other way: `tool_name`.
        let hooks = ProcessHooks::new().with_command(
            HookEvent::PreToolUse,
            HookCommand::new("true", Vec::<String>::new()).matcher("Bash"),
        );
        let command = &hooks.commands_for(HookEvent::PreToolUse)[0];
        assert!(hook_applies(
            command,
            HookEvent::PreToolUse,
            &json!({"tool_name":"Bash","tool_input":{}})
        ));
        assert!(!hook_applies(
            command,
            HookEvent::PreToolUse,
            &json!({"tool_name":"Write","tool_input":{}})
        ));
    }

    // -- HTTP hook policy --------------------------------------------------

    #[test]
    fn http_hook_url_allowlist_follows_legacy_semantics() {
        // Undefined means unrestricted; an empty list blocks everything.
        assert!(http_hook_url_allowed("https://x.test/hook", None));
        assert!(!http_hook_url_allowed("https://x.test/hook", Some(&[])));
        // Exact match.
        assert!(http_hook_url_allowed(
            "https://x.test/hook",
            Some(&["https://x.test/hook".to_owned()])
        ));
        // `*` is a wildcard over any characters, anchored to the whole URL.
        assert!(http_hook_url_allowed(
            "https://x.test/a/b",
            Some(&["https://x.test/*".to_owned()])
        ));
        assert!(!http_hook_url_allowed(
            "https://evil.test/a",
            Some(&["https://x.test/*".to_owned()])
        ));
        assert!(
            !http_hook_url_allowed("https://x.test/ab", Some(&["https://x.test/a".to_owned()])),
            "patterns are anchored, not prefix-matched"
        );
        // Regex metacharacters other than `*` are escaped first, exactly as
        // legacy does, so `.` in the pattern stays a literal dot. This is why
        // "https://x.test/.*" demands a slash-dot and not just any path.
        assert!(!http_hook_url_allowed(
            "https://xtest.com/",
            Some(&["https://x.test/.*".to_owned()])
        ));
        assert!(!http_hook_url_allowed(
            "https://x.test/anything",
            Some(&["https://x.test/.*".to_owned()])
        ));
        assert!(http_hook_url_allowed(
            "https://x.test/.anything",
            Some(&["https://x.test/.*".to_owned()])
        ));
        // Any one of several patterns is enough.
        assert!(http_hook_url_allowed(
            "https://b.test/hook",
            Some(&["https://a.test/*".to_owned(), "https://b.test/*".to_owned()])
        ));
    }

    #[test]
    fn http_hook_env_vars_intersect_with_the_policy() {
        let hook = vec!["A".to_owned(), "B".to_owned()];
        // No policy: the hook's own list applies.
        assert_eq!(
            effective_http_hook_env_vars(&hook, None),
            std::collections::BTreeSet::from(["A".to_owned(), "B".to_owned()])
        );
        // A policy narrows it; names outside the policy drop out.
        assert_eq!(
            effective_http_hook_env_vars(&hook, Some(&["B".to_owned(), "C".to_owned()])),
            std::collections::BTreeSet::from(["B".to_owned()])
        );
        // An empty policy blocks every interpolation.
        assert!(effective_http_hook_env_vars(&hook, Some(&[])).is_empty());
    }

    #[test]
    fn header_interpolation_strips_injection_bytes() {
        struct Guard(Option<std::ffi::OsString>);
        impl Drop for Guard {
            fn drop(&mut self) {
                unsafe {
                    match self.0.take() {
                        Some(value) => std::env::set_var("CLAUDIX_HOOK_SECRET", value),
                        None => std::env::remove_var("CLAUDIX_HOOK_SECRET"),
                    }
                }
            }
        }
        let previous = std::env::var_os("CLAUDIX_HOOK_SECRET");
        let _guard = Guard(previous);
        // SAFETY: single-threaded access to this test-only variable, restored on drop.
        unsafe { std::env::set_var("CLAUDIX_HOOK_SECRET", "tok\r\nX-Injected: 1") };
        let allowed = std::collections::BTreeSet::from(["CLAUDIX_HOOK_SECRET".to_owned()]);
        let value = interpolate_http_header_env_vars("Bearer $CLAUDIX_HOOK_SECRET", &allowed);
        // CR/LF are removed, so the value cannot start a second header.
        assert!(!value.contains('\r') && !value.contains('\n'), "{value:?}");
        assert!(value.starts_with("Bearer tok"), "{value:?}");
        assert!(
            value.contains("X-Injected: 1"),
            "payload survives, framing does not"
        );
        // A name outside the allowlist becomes empty rather than leaking.
        assert_eq!(
            interpolate_http_header_env_vars("Bearer $OTHER", &allowed),
            "Bearer "
        );
        // A NUL byte is stripped too.
        assert_eq!(interpolate_http_header_env_vars("a\0b", &allowed), "ab");
    }

    #[test]
    fn settings_load_carry_the_http_hook_policy() {
        let hooks = load_hooks_settings(&json!({
            "allowedHttpHookUrls": ["https://ok.test/*"],
            "httpHookAllowedEnvVars": ["KEEP"],
            "hooks": {"PostToolUse": [{"matcher": "Bash", "hooks": [
                {"type":"http","url":"https://ok.test/h","headers":{"A":"$KEEP"},"allowedEnvVars":["KEEP","DROP"]}
            ]}]}
        }))
        .unwrap();
        assert_eq!(
            hooks.http_hook_allowed_urls(),
            Some(&["https://ok.test/*".to_owned()][..])
        );
        assert_eq!(
            hooks.http_hook_allowed_env_vars(),
            Some(&["KEEP".to_owned()][..])
        );
        let command = &hooks.commands_for(HookEvent::PostToolUse)[0];
        // Header templates are kept verbatim at load time and resolved at
        // request time against the allowlist.
        assert_eq!(command.http_headers["A"], "$KEEP");
        assert!(command.http_allowed_env_vars.contains("KEEP"));
        assert!(command.http_allowed_env_vars.contains("DROP"));
        // A bare event map without the policy keys leaves it unrestricted.
        let plain = load_hooks_settings(&json!({
            "PostToolUse": [{"hooks": [{"type":"command","command":"x"}]}]
        }))
        .unwrap();
        assert_eq!(plain.http_hook_allowed_urls(), None);
        assert_eq!(plain.http_hook_allowed_env_vars(), None);
        // A non-array policy is rejected rather than ignored.
        let bad = load_hooks_settings(&json!({
            "allowedHttpHookUrls": "https://x",
            "hooks": {}
        }))
        .unwrap_err();
        assert!(bad.to_string().contains("arrays of strings"), "{bad}");
    }

    #[test]
    fn a_blocked_hook_url_is_non_blocking_before_any_request() {
        // The policy is enforced before I/O — no connection is attempted — but
        // the OUTCOME is legacy's. `execHttpHook` returns `{ ok: false, error }`
        // for a disallowed URL (`src/utils/hooks/execHttpHook.ts:143-152`) and
        // `executeHooks` yields `hook_non_blocking_error` for it
        // (`src/utils/hooks.ts:2334-2360`). Probed against a real legacy process
        // with `allowedHttpHookUrls: []`: stdout was
        // `hook_non_blocking_error`, not a thrown error. The previous revision
        // asserted `Err`, which made `rust/main.rs:8726-8729` fail the tool call
        // over a hook the policy had merely declined to run.
        let hooks = ProcessHooks::new()
            .with_http_hook_policy(Some(vec![]), None)
            .with_command(
                HookEvent::PostToolUse,
                HookCommand::http("http://127.0.0.1:1/hook", []),
            );
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: Duration::from_secs(5),
        };
        // Port 1 is never listening, so a request that WAS attempted would take
        // the connection-refused path and produce a different message. The
        // policy message proves the request never left.
        let result = hooks
            .run_result(
                HookEvent::PostToolUse,
                &json!({"tool_name":"Bash","tool_input":{}}),
                &context,
            )
            .expect("a policy-blocked HTTP hook must not fail the run");
        assert_eq!(result.outcome, HookRunOutcome::NonBlockingError);
        assert!(result.blocking_error.is_none());
        let message = result.system_messages.first().expect("a diagnostic");
        assert!(
            message.contains("does not match any pattern in allowedHttpHookUrls"),
            "{message}"
        );
        assert!(
            !message.contains("connection"),
            "the request must not have been attempted: {message}"
        );
    }

    // -- SSRF guard --------------------------------------------------------

    /// A one-shot loopback HTTP server that answers one request with `status`
    /// and `body`, then stops. Bounded so a wedged test cannot hang the suite.
    fn serve_once(status: u16, body: &'static str) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut bytes = [0u8; 1024];
            loop {
                let Ok(size) = stream.read(&mut bytes) else {
                    return;
                };
                if size == 0 {
                    break;
                }
                request.extend_from_slice(&bytes[..size]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        });
        format!("http://{address}/hook")
    }

    #[test]
    fn an_http_hook_failure_is_non_blocking_not_a_failed_tool_call() {
        // `execHttpHook` returns `{ ok: false, error }` rather than throwing, and
        // `executeHooks` turns that into `hook_non_blocking_error`
        // (`src/utils/hooks.ts:2334-2360`). Measured against a real legacy
        // process on 2026-10-28:
        //   HTTP 500 with a VALID block document -> "HTTP 500 from <url>"
        //   HTTP 302                              -> "HTTP 302 from <url>"
        //   HTTP 200, non-JSON body               -> "JSON validation failed: ..."
        //   refused connection                    -> "connect ECONNREFUSED ..."
        // Every one is non-blocking; the port returned `Err` for all of them,
        // which `rust/main.rs:8726-8729` turns into `ToolResult::failure`.
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::from_secs(10),
        };
        let run = |url: String| {
            ProcessHooks::new()
                .with_command(HookEvent::PreToolUse, HookCommand::http(url, []))
                .run_result(
                    HookEvent::PreToolUse,
                    &payload(HookEvent::PreToolUse, "Bash", "c", json!({"command": "ls"})),
                    &context,
                )
                .expect("an HTTP hook failure must not fail the run")
        };

        // A 500 whose body is a perfectly valid `block` document still does not
        // block: legacy checks the status before it parses the body.
        let server_error = run(serve_once(500, r#"{"decision":"block","reason":"denied"}"#));
        assert_eq!(server_error.outcome, HookRunOutcome::NonBlockingError);
        assert!(
            server_error.blocking_error.is_none(),
            "a 500 must not become a denial: {server_error:?}"
        );
        assert!(
            server_error
                .system_messages
                .first()
                .is_some_and(|message| message.starts_with("HTTP 500 from ")),
            "{server_error:?}"
        );

        // A non-2xx status without a useful body.
        let redirect = run(serve_once(302, ""));
        assert_eq!(redirect.outcome, HookRunOutcome::NonBlockingError);
        assert!(
            redirect
                .system_messages
                .first()
                .is_some_and(|message| message.starts_with("HTTP 302 from ")),
            "{redirect:?}"
        );

        // A 200 that is not JSON.
        let not_json = run(serve_once(200, "not json at all"));
        assert_eq!(not_json.outcome, HookRunOutcome::NonBlockingError);
        assert!(
            not_json
                .system_messages
                .first()
                .is_some_and(|message| message.contains("HTTP hook must return JSON")),
            "{not_json:?}"
        );

        // A 200 that is JSON but fails the schema — the same arm as the command
        // path, not the malformed one.
        let bad_schema = run(serve_once(200, r#"{"decision":"nope"}"#));
        assert_eq!(bad_schema.outcome, HookRunOutcome::NonBlockingError);
        assert!(
            bad_schema
                .system_messages
                .first()
                .is_some_and(|message| message.contains("Unknown hook decision type")),
            "{bad_schema:?}"
        );

        // An empty 200 body is an empty document: success.
        let empty = run(serve_once(200, ""));
        assert_eq!(empty.outcome, HookRunOutcome::Success);

        // A URL that cannot be parsed, and a scheme other than http(s).
        let invalid = run("not a url".to_owned());
        assert_eq!(invalid.outcome, HookRunOutcome::NonBlockingError);
        assert!(
            invalid
                .system_messages
                .first()
                .is_some_and(|message| message == "Invalid URL"),
            "{invalid:?}"
        );
        let wrong_scheme = run("file:///etc/passwd".to_owned());
        assert_eq!(wrong_scheme.outcome, HookRunOutcome::NonBlockingError);
        assert!(
            wrong_scheme
                .system_messages
                .first()
                .is_some_and(|message| message.contains("not supported")),
            "{wrong_scheme:?}"
        );

        // A refused connection (port 1 is never listening).
        let refused = run("http://127.0.0.1:1/hook".to_owned());
        assert_eq!(refused.outcome, HookRunOutcome::NonBlockingError);
        assert!(
            refused.system_messages.first().is_some(),
            "the failure reason must survive: {refused:?}"
        );
    }

    #[test]
    fn an_http_hook_that_blocks_still_blocks() {
        // The control arm: turning HTTP failures non-blocking must not turn a
        // genuine 200 `block` decision into a pass.
        let url = serve_once(200, r#"{"decision":"block","reason":"denied by server"}"#);
        let result = ProcessHooks::new()
            .with_command(HookEvent::PreToolUse, HookCommand::http(url, []))
            .run_result(
                HookEvent::PreToolUse,
                &payload(HookEvent::PreToolUse, "Bash", "c", json!({"command": "ls"})),
                &HookContext {
                    cancelled: &AtomicBool::new(false),
                    timeout: Duration::from_secs(10),
                },
            )
            .expect("a 200 decision document is not a failure");
        assert_eq!(result.outcome, HookRunOutcome::Blocking);
        assert_eq!(
            result
                .blocking_error
                .as_ref()
                .map(|error| error.blocking_error.as_str()),
            Some("denied by server")
        );
    }

    #[test]
    fn ssrf_guard_blocks_private_ranges_and_allows_loopback() {
        // Loopback is explicitly allowed for local dev policy servers.
        assert!(!is_blocked_address("127.0.0.1"));
        assert!(!is_blocked_address("127.9.9.9"));
        assert!(!is_blocked_address("::1"));
        // Cloud metadata and the documented IPv4 ranges.
        assert!(is_blocked_address("169.254.169.254"));
        assert!(is_blocked_address("0.0.0.0"));
        assert!(is_blocked_address("10.1.2.3"));
        assert!(is_blocked_address("172.16.0.1"));
        assert!(is_blocked_address("172.31.255.255"));
        assert!(is_blocked_address("192.168.1.1"));
        // Alibaba-style metadata inside the CGNAT range.
        assert!(is_blocked_address("100.100.100.200"));
        assert!(!is_blocked_address("100.63.0.1"), "below the CGNAT prefix");
        assert!(!is_blocked_address("100.128.0.1"), "above the CGNAT prefix");
        // 172.15 and 172.32 sit outside 172.16.0.0/12.
        assert!(!is_blocked_address("172.15.0.1"));
        assert!(!is_blocked_address("172.32.0.1"));
        // Public addresses pass.
        assert!(!is_blocked_address("93.184.216.34"));
        // IPv6 unique-local and link-local.
        assert!(is_blocked_address("fc00::1"));
        assert!(is_blocked_address("fd12:3456::7"));
        assert!(is_blocked_address("fe80::1"));
        assert!(!is_blocked_address("2001:db8::1"));
        // An IPv4-mapped address must not bypass the v4 rules, in hex form too.
        assert!(is_blocked_address("::ffff:169.254.169.254"));
        assert!(is_blocked_address("::ffff:a9fe:a9fe"));
        assert!(is_blocked_address("0:0:0:0:0:ffff:10.0.0.1"));
        assert!(
            !is_blocked_address("::ffff:127.0.0.1"),
            "mapped loopback stays open"
        );
        // Bracketed forms as they appear in URLs.
        assert!(is_blocked_address("[fe80::1]"));
        assert!(!is_blocked_address("[::1]"));
        // A non-IP string is not this function's problem (DNS path handles it).
        assert!(!is_blocked_address("not-an-ip"));
    }

    #[test]
    fn ssrf_lookup_validates_literals_and_rejects_blocked_hosts() {
        // An IP literal is validated without DNS.
        assert_eq!(
            resolve_ssrf_guarded("127.0.0.1").unwrap().to_string(),
            "127.0.0.1"
        );
        assert_eq!(resolve_ssrf_guarded("::1").unwrap().to_string(), "::1");
        let blocked = resolve_ssrf_guarded("169.254.169.254").unwrap_err();
        let text = blocked.to_string();
        assert!(text.contains("HTTP hook blocked"), "{text}");
        assert!(text.contains("169.254.169.254"), "{text}");
        // Loopback stays allowed and the message documents that.
        assert!(
            resolve_ssrf_guarded("10.0.0.5")
                .unwrap_err()
                .to_string()
                .contains("Loopback (127.0.0.1, ::1) is allowed for local dev.")
        );
    }

    // -- elicitation hook output -------------------------------------------

    #[test]
    fn elicitation_hooks_can_answer_programmatically() {
        // An accept answer is carried out of the decision document.
        let result = outcome_from_json_value(
            &json!({"hookSpecificOutput":{
                "hookEventName":"Elicitation","action":"accept","content":{"a":1}
            }}),
            "cmd",
            HookEvent::Elicitation,
        )
        .unwrap();
        assert_eq!(result.elicitation_response.as_deref(), Some("accept"));
        assert_eq!(result.outcome, HookRunOutcome::Success);
        // A decline blocks with the legacy reason text.
        let declined = outcome_from_json_value(
            &json!({"hookSpecificOutput":{"hookEventName":"Elicitation","action":"decline"}}),
            "cmd",
            HookEvent::Elicitation,
        )
        .unwrap();
        assert_eq!(declined.elicitation_response.as_deref(), Some("decline"));
        assert_eq!(declined.outcome, HookRunOutcome::Blocking);
        assert_eq!(
            declined.blocking_error.unwrap().blocking_error,
            "Elicitation denied by hook"
        );
        // The result event uses its own default reason.
        let result_event = outcome_from_json_value(
            &json!({"hookSpecificOutput":{"hookEventName":"ElicitationResult","action":"decline"}}),
            "cmd",
            HookEvent::ElicitationResult,
        )
        .unwrap();
        assert_eq!(result_event.outcome, HookRunOutcome::Blocking);
        assert_eq!(
            result_event.blocking_error.unwrap().blocking_error,
            "Elicitation result blocked by hook"
        );
        // A reason the hook supplied wins over the default.
        let reasoned = outcome_from_json_value(
            &json!({"reason":"user said no","hookSpecificOutput":{
                "hookEventName":"Elicitation","action":"decline"
            }}),
            "cmd",
            HookEvent::Elicitation,
        )
        .unwrap();
        assert_eq!(
            reasoned.blocking_error.unwrap().blocking_error,
            "user said no"
        );
        // Cancel does not block: the user walked away, nothing was refused.
        let cancelled = outcome_from_json_value(
            &json!({"hookSpecificOutput":{"hookEventName":"Elicitation","action":"cancel"}}),
            "cmd",
            HookEvent::Elicitation,
        )
        .unwrap();
        assert_eq!(cancelled.elicitation_response.as_deref(), Some("cancel"));
        assert_eq!(cancelled.outcome, HookRunOutcome::Success);
        assert!(cancelled.blocking_error.is_none());
        // An unknown action is an error, not a silent success.
        let junk = outcome_from_json_value(
            &json!({"hookSpecificOutput":{"hookEventName":"Elicitation","action":"maybe"}}),
            "cmd",
            HookEvent::Elicitation,
        )
        .unwrap_err();
        assert!(
            junk.to_string().contains("Unknown elicitation action"),
            "{junk}"
        );
        // A mismatched event name is still rejected.
        let mismatch = outcome_from_json_value(
            &json!({"hookSpecificOutput":{"hookEventName":"Elicitation","action":"accept"}}),
            "cmd",
            HookEvent::PostToolUse,
        )
        .unwrap_err();
        assert!(
            mismatch
                .to_string()
                .contains("Hook returned incorrect event name"),
            "{mismatch}"
        );
        // Merging keeps the last answer and the first blocking error.
        let mut aggregate = HookRunResult::default();
        merge_hook_result(
            &mut aggregate,
            HookRunResult {
                elicitation_response: Some("accept".to_owned()),
                ..HookRunResult::default()
            },
        );
        merge_hook_result(
            &mut aggregate,
            HookRunResult {
                elicitation_response: Some("decline".to_owned()),
                ..HookRunResult::default()
            },
        );
        assert_eq!(aggregate.elicitation_response.as_deref(), Some("decline"));
    }

    // -- hook execution events --------------------------------------------

    #[test]
    fn hook_event_broadcaster_gates_and_drains_like_legacy() {
        let mut broadcaster = HookEventBroadcaster::new();
        // SessionStart and Setup always emit, even before the opt-in.
        assert!(broadcaster.should_emit("SessionStart"));
        assert!(broadcaster.should_emit("Setup"));
        assert!(!broadcaster.should_emit("PreToolUse"));
        assert!(!broadcaster.should_emit("NotAnEvent"));
        // With no handler registered yet, events queue instead of being lost.
        assert!(broadcaster.emit(hook_started_event(
            "h1",
            "SessionStart hook",
            "SessionStart"
        )));
        assert_eq!(broadcaster.pending().len(), 1);
        assert!(broadcaster.delivered().is_empty());
        // Gated events are dropped entirely.
        assert!(!broadcaster.emit(hook_started_event("h2", "x", "PreToolUse")));
        assert_eq!(broadcaster.pending().len(), 1);
        // Registering a handler drains the backlog in order.
        broadcaster.register_handler(true);
        assert!(broadcaster.pending().is_empty());
        assert_eq!(broadcaster.delivered().len(), 1);
        assert_eq!(broadcaster.delivered()[0].kind(), "started");
        assert_eq!(broadcaster.delivered()[0].hook_event(), "SessionStart");
        // Once opted in, every real hook event passes.
        broadcaster.set_all_hook_events_enabled(true);
        assert!(broadcaster.should_emit("PreToolUse"));
        assert!(broadcaster.emit(hook_response_event(
            "h3",
            "pre",
            "PreToolUse",
            "out",
            "err",
            Some(2),
            "error",
        )));
        let delivered = broadcaster.take_delivered();
        assert_eq!(delivered.len(), 2);
        match &delivered[1] {
            HookExecutionEvent::Response {
                exit_code,
                outcome,
                output,
                ..
            } => {
                assert_eq!(*exit_code, Some(2));
                assert_eq!(outcome, "error");
                // Legacy reports stdout + stderr as one blob.
                assert_eq!(output, "outerr");
            }
            other => panic!("expected a response event, got {other:?}"),
        }
        // Clearing resets both the gate and the backlog.
        broadcaster.clear();
        assert!(!broadcaster.should_emit("PreToolUse"));
        assert!(broadcaster.delivered().is_empty());
    }

    #[test]
    fn the_pending_backlog_is_bounded() {
        let mut broadcaster = HookEventBroadcaster::new();
        for index in 0..(MAX_PENDING_HOOK_EVENTS + 25) {
            assert!(broadcaster.emit(hook_started_event(&index.to_string(), "s", "SessionStart",)));
        }
        assert_eq!(broadcaster.pending().len(), MAX_PENDING_HOOK_EVENTS);
        // The oldest events are dropped first, so the newest survive.
        assert_eq!(
            broadcaster
                .pending()
                .last()
                .and_then(|event| match event {
                    HookExecutionEvent::Started { hook_id, .. } => Some(hook_id.clone()),
                    _ => None,
                })
                .as_deref(),
            Some((MAX_PENDING_HOOK_EVENTS + 24).to_string().as_str())
        );
    }

    #[test]
    fn hook_execution_events_serialize_with_the_legacy_field_names() {
        let event = hook_response_event("h", "n", "PreToolUse", "o", "e", Some(0), "success");
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "response");
        assert_eq!(value["hookId"], "h");
        assert_eq!(value["hookName"], "n");
        assert_eq!(value["hookEvent"], "PreToolUse");
        assert_eq!(value["exitCode"], 0);
        assert_eq!(value["outcome"], "success");
        // A started event has no output fields at all.
        let started = serde_json::to_value(hook_started_event("h", "n", "Setup")).unwrap();
        assert_eq!(started["type"], "started");
        assert!(started.get("exitCode").is_none());
        assert!(started.get("stdout").is_none());
    }

    // -- CLAUDE_ENV_FILE wiring ---------------------------------------------

    #[test]
    fn env_file_name_covers_exactly_the_legacy_events() {
        assert_eq!(
            hook_env_file_name(HookEvent::SessionStart, 0).as_deref(),
            Some("sessionstart-hook-0.sh")
        );
        assert_eq!(
            hook_env_file_name(HookEvent::Setup, 3).as_deref(),
            Some("setup-hook-3.sh")
        );
        assert_eq!(
            hook_env_file_name(HookEvent::CwdChanged, 1).as_deref(),
            Some("cwdchanged-hook-1.sh")
        );
        assert_eq!(
            hook_env_file_name(HookEvent::FileChanged, 12).as_deref(),
            Some("filechanged-hook-12.sh")
        );
        // Every other event stays without an env file, matching the
        // `execCommandHook` gate, and the accepting set matches
        // `uses_env_file`.
        for event in HookEvent::ALL {
            assert_eq!(
                hook_env_file_name(event, 0).is_some(),
                event.uses_env_file(),
                "{event}"
            );
            if !matches!(
                event,
                HookEvent::SessionStart
                    | HookEvent::Setup
                    | HookEvent::CwdChanged
                    | HookEvent::FileChanged
            ) {
                assert_eq!(hook_env_file_name(event, 0), None);
            }
        }
    }

    #[test]
    fn env_file_path_matches_the_legacy_session_env_layout() {
        let home = tempfile::tempdir().unwrap();
        let path = hook_env_file_path_in(home.path(), "session-1", HookEvent::SessionStart, 2)
            .expect("session env path");
        assert_eq!(
            path,
            home.path()
                .join("session-env")
                .join("session-1")
                .join("sessionstart-hook-2.sh")
        );
        // `getSessionEnvDirPath` creates the directory lazily.
        assert!(path.parent().unwrap().is_dir());
        // Events without env files never produce a path.
        assert_eq!(
            hook_env_file_path_in(home.path(), "session-1", HookEvent::PreToolUse, 0),
            None
        );
        // A session id that is not a single safe path segment is rejected.
        for unsafe_id in ["a/b", "a\\b", "", ".", "..", "a:b", "CON", "LPT1"] {
            assert_eq!(
                hook_env_file_path_in(home.path(), unsafe_id, HookEvent::SessionStart, 0),
                None,
                "{unsafe_id:?} must not name an env-file directory"
            );
            assert_eq!(
                session_env_dir_path_in(home.path(), unsafe_id),
                None,
                "{unsafe_id:?} must not name a session-env directory"
            );
        }
        assert!(
            session_env_dir_path_in(home.path(), "session_1")
                .is_some_and(|path| path == home.path().join("session-env").join("session_1"))
        );
    }

    #[test]
    fn env_file_builder_and_session_id_are_stored() {
        let command =
            HookCommand::shell_command("echo hi", HookShell::Bash).env_file("/tmp/hook-0.sh");
        assert_eq!(
            command.env_file.as_deref(),
            Some(Path::new("/tmp/hook-0.sh"))
        );
        let mut hooks = ProcessHooks::new();
        assert_eq!(hooks.session_id(), None);
        hooks.set_session_id("session-7");
        assert_eq!(hooks.session_id(), Some("session-7"));
    }

    /// The read-back's contract, in the shape the shell provider consumes it:
    /// which files, in what order, and what text.
    ///
    /// Authority is `src/utils/sessionEnvironment.ts`: the inherited
    /// `CLAUDE_ENV_FILE` first (`:72-90`), then the session directory's hook
    /// files in settings order (`:92-131`, the order itself at `:146-166`), each
    /// trimmed with empty ones dropped (`:77-79`, `:105-108`), joined by `\n`
    /// (`:139`). This is the fixture the previous round said the accessor swap
    /// needed before it could be wired: the *emitted* shape, not just the
    /// selection.
    #[test]
    fn session_environment_read_back_joins_the_files_legacy_orders() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("session-env").join("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        // Written in an order that is not the load order, so a directory scan
        // cannot pass this by accident.
        std::fs::write(dir.join("filechanged-hook-2.sh"), "export LAST=1").unwrap();
        std::fs::write(dir.join("setup-hook-0.sh"), "\nexport FIRST=1\n").unwrap();
        std::fs::write(dir.join("sessionstart-hook-0.sh"), "   ").unwrap();
        std::fs::write(dir.join("cwdchanged-hook-0.sh"), "export MID=1").unwrap();
        // Not a hook env file by the anchored pattern, so it contributes nothing.
        std::fs::write(dir.join("setup-hook-abc.sh"), "export NOPE=1").unwrap();
        let parent = home.path().join("parent env.sh");
        std::fs::write(&parent, "  export PARENT=1  \n").unwrap();

        let env = session_environment_at(home.path(), "session-1", Some(&parent));
        assert_eq!(
            env.script.as_deref(),
            Some("export PARENT=1\nexport FIRST=1\nexport MID=1\nexport LAST=1")
        );
        let names: Vec<String> = env
            .sources
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "parent env.sh",
                "setup-hook-0.sh",
                "cwdchanged-hook-0.sh",
                "filechanged-hook-2.sh"
            ]
        );
    }

    /// The accessor the shell layer reads: the same read-back, cached, behind
    /// legacy's platform gate.
    ///
    /// `session_environment_sources` has no legacy counterpart — legacy returns
    /// only the joined string and logs a count (`:119-123`) — so it is pinned
    /// here as a diagnostics surface this port added: it must name the files the
    /// accessor actually applied, in load order, and nothing may emit it as
    /// output legacy never produced.
    #[test]
    fn the_session_environment_accessor_caches_and_honors_the_gate() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("session-env").join("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("setup-hook-0.sh"), "export FIRST=1").unwrap();

        // Legacy's `getPlatform() === 'windows'` short-circuit (`:61-64`)
        // returns before reading anything, so nothing can be named either. The
        // session id is set on both instances, so the gate is the only thing
        // that can make this one empty (`read_session_environment` reports an
        // empty result for a set with no session id, which would pass the check
        // below for the wrong reason).
        let mut gated = ProcessHooks::new().with_session_env_config(SessionEnvConfig {
            config_home: home.path().to_path_buf(),
            platform_supported: false,
        });
        gated.set_session_id("session-1");
        assert!(gated.session_environment_script().is_none());
        assert!(gated.session_environment_sources().is_empty());

        let mut hooks = ProcessHooks::new().with_session_env_config(SessionEnvConfig {
            config_home: home.path().to_path_buf(),
            platform_supported: true,
        });
        hooks.set_session_id("session-1");
        let loaded = hooks
            .session_environment_script()
            .expect("a hook file wrote env");
        assert!(
            loaded
                .script
                .as_deref()
                .is_some_and(|script| script.ends_with("export FIRST=1")),
            "{:?}",
            loaded.script
        );
        // Membership rather than an exact list: this process may itself have an
        // inherited `CLAUDE_ENV_FILE`, which legacy reads first (`:72-90`) and
        // which would legitimately add a source ahead of this one.
        assert!(
            hooks
                .session_environment_sources()
                .iter()
                .any(|path| path.ends_with("setup-hook-0.sh")),
            "{:?}",
            hooks.session_environment_sources()
        );

        // The next reads come from the cache (`:9-13`), so a file written
        // afterwards is invisible until the hook runner invalidates it
        // (`:55-58`, called at `src/utils/hooks.ts:4249-4252`).
        std::fs::write(dir.join("sessionstart-hook-0.sh"), "export SECOND=2").unwrap();
        let cached = hooks.session_environment_script().expect("still cached");
        assert!(
            !cached
                .script
                .as_deref()
                .unwrap_or_default()
                .contains("SECOND"),
            "the cache must answer before disk does: {:?}",
            cached.script
        );
        hooks.invalidate_session_env_cache();
        let refreshed = hooks
            .session_environment_script()
            .expect("re-read after invalidation");
        assert!(
            refreshed
                .script
                .as_deref()
                .is_some_and(|script| script.ends_with("export SECOND=2")),
            "{:?}",
            refreshed.script
        );
        let sources = hooks.session_environment_sources();
        assert!(
            sources
                .last()
                .is_some_and(|path| path.ends_with("sessionstart-hook-0.sh")),
            "{sources:?}"
        );
    }

    /// `clearCwdEnvFiles()` (`src/utils/sessionEnvironment.ts:33-53`) through
    /// the `ProcessHooks` entry point: truncate only the per-directory files,
    /// then invalidate the cache so the next read no longer serves them.
    ///
    /// `fileChangedWatcher.ts:147` calls `clearCwdEnvFiles()` before the new
    /// `CwdChanged` hooks write; pairing the truncation with the invalidation
    /// here is what makes that sequence observable without a second,
    /// forgettable call.
    #[test]
    fn clear_cwd_env_files_truncates_and_invalidates() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("session-env").join("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cwdchanged-hook-0.sh"), "export CWD=1").unwrap();
        std::fs::write(dir.join("filechanged-hook-2.sh"), "export FILE=1").unwrap();
        std::fs::write(dir.join("setup-hook-0.sh"), "export SETUP=1").unwrap();
        // Not a hook env file under `HOOK_ENV_REGEX` (`:152-153`), so the
        // truncation must leave it alone.
        std::fs::write(dir.join("setup-hook-abc.sh"), "export NOPE=1").unwrap();

        let mut hooks = ProcessHooks::new().with_session_env_config(SessionEnvConfig {
            config_home: home.path().to_path_buf(),
            platform_supported: true,
        });
        hooks.set_session_id("session-1");
        let loaded = hooks
            .session_environment_script()
            .expect("hook files wrote env");
        assert!(
            loaded
                .script
                .as_deref()
                .is_some_and(|script| script.contains("export CWD=1")),
            "{:?}",
            loaded.script
        );

        assert_eq!(hooks.clear_cwd_env_files(), 2);
        for name in ["cwdchanged-hook-0.sh", "filechanged-hook-2.sh"] {
            assert_eq!(
                std::fs::read_to_string(dir.join(name)).unwrap(),
                "",
                "{name} must be truncated, not deleted"
            );
        }
        // The session/setup files and the non-matching name are untouched.
        assert_eq!(
            std::fs::read_to_string(dir.join("setup-hook-0.sh")).unwrap(),
            "export SETUP=1"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("setup-hook-abc.sh")).unwrap(),
            "export NOPE=1"
        );

        // The pre-move script is gone from the accessor: without the
        // invalidation this read would answer from the cache.
        let after = hooks
            .session_environment_script()
            .expect("setup file still contributes");
        let after = after.script.as_deref().unwrap_or_default();
        assert!(!after.contains("CWD=1"), "{after:?}");
        assert!(!after.contains("FILE=1"), "{after:?}");
        assert!(after.contains("SETUP=1"), "{after:?}");

        // A set with no session id clears nothing, and a clear that truncates
        // nothing does not touch the cache.
        let mut no_session = ProcessHooks::new().with_session_env_config(SessionEnvConfig {
            config_home: home.path().to_path_buf(),
            platform_supported: true,
        });
        assert_eq!(no_session.clear_cwd_env_files(), 0);
        // The now-empty per-directory files are still counted by the free
        // helper (write-it-anyway), so the second clear still invalidates.
        assert_eq!(hooks.clear_cwd_env_files(), 2);
    }

    /// `run_result(CwdChanged)` truncates the stale per-directory env files
    /// *before* the new hooks run, matching `clearCwdEnvFiles()` preceding
    /// `executeCwdChangedHooks()` (`fileChangedWatcher.ts:147-148`). The hook
    /// appends a marker like a direnv hook writing `export X=`; without the
    /// truncate the old content would still be there, and with a truncate
    /// after the fact the new content would be gone. Python is the fixture
    /// program, matching the existing hook tests; no host path is asserted.
    #[test]
    fn run_result_cwd_changed_clears_stale_env_files_before_running() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("session-env").join("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cwdchanged-hook-0.sh"), "export OLD=1\n").unwrap();
        std::fs::write(dir.join("filechanged-hook-0.sh"), "export FILE=1\n").unwrap();
        // Session-scoped files are not per-directory files and must survive.
        std::fs::write(dir.join("sessionstart-hook-0.sh"), "export SESSION=1\n").unwrap();

        // `prepare_env_file` resolves the env-file path through the process
        // config home, so the hermetic home is injected via the environment
        // rather than a host path the expectation would have to encode. The
        // session-end env lock is the binary-wide lock for tests that mutate
        // process globals; the variable is restored on drop before the lock
        // releases, matching `OverrideGuard::set` below.
        let lock = crate::hooks::lock_session_end_env();
        let previous = std::env::var_os("CODENESS_CONFIG_DIR");
        // SAFETY: single test at a time on this variable (holding `lock`), and
        // it is restored before the lock releases.
        unsafe {
            std::env::set_var("CODENESS_CONFIG_DIR", home.path());
        }
        let _ = &lock;
        let mut hooks = ProcessHooks::new()
            .with_command(
                HookEvent::CwdChanged,
                // Append, like a directory hook sourcing into CLAUDE_ENV_FILE.
                HookCommand::new(
                    "python",
                    [
                        "-c".into(),
                        "import os,sys;open(os.environ['CLAUDE_ENV_FILE'],'a').write('export NEW=1\\n')"
                            .into(),
                    ],
                )
                .shell(HookShell::Bash),
            )
            .with_session_env_config(SessionEnvConfig {
                config_home: home.path().to_path_buf(),
                platform_supported: true,
            });
        hooks.set_session_id("session-1");
        // Warm the cache with the stale script so the invalidation half is
        // exercised: without it the pre-move value would be served from memory.
        let stale = hooks
            .session_environment_script()
            .expect("stale hook files wrote env");
        assert!(
            stale
                .script
                .as_deref()
                .is_some_and(|script| script.contains("OLD=1")),
            "{:?}",
            stale.script
        );

        let cancelled = AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: Duration::from_secs(10),
        };
        let result = hooks
            .run_result(
                HookEvent::CwdChanged,
                &json!({"old_cwd": "/old", "new_cwd": "/new"}),
                &context,
            )
            .unwrap();
        assert_eq!(result.executed, 1, "{result:?}");

        // The stale per-directory content is truncated before the hook runs, so
        // the new hook's append leaves exactly its own content (not the old
        // content plus the new), and the session-scoped file is untouched.
        // Expected value is trimmed: the fixture's newline literal is
        // normalised to CRLF by the source on Windows.
        assert_eq!(
            std::fs::read_to_string(dir.join("cwdchanged-hook-0.sh"))
                .unwrap()
                .trim(),
            "export NEW=1"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("filechanged-hook-0.sh")).unwrap(),
            ""
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("sessionstart-hook-0.sh")).unwrap(),
            "export SESSION=1\n"
        );
        // The cache was invalidated, so the read-back reflects the new files.
        let after = hooks
            .session_environment_script()
            .expect("new hook file wrote env");
        let after = after.script.as_deref().unwrap_or_default();
        assert!(!after.contains("OLD=1"), "{after:?}");
        assert!(!after.contains("FILE=1"), "{after:?}");
        assert!(after.contains("NEW=1"), "{after:?}");
        assert!(after.contains("SESSION=1"), "{after:?}");
        // SAFETY: still holding `lock`; restored before it releases.
        unsafe {
            match previous {
                Some(value) => std::env::set_var("CODENESS_CONFIG_DIR", value),
                None => std::env::remove_var("CODENESS_CONFIG_DIR"),
            }
        }
    }

    #[test]
    fn claude_env_file_reaches_bash_hooks_only() {
        // The hook prints the variable; the exit-0 plain-text contract returns
        // it as `output`. Harmless echoes only.
        fn print_env_command() -> HookCommand {
            if cfg!(windows) {
                HookCommand::new(
                    "powershell",
                    [
                        "-NoProfile".into(),
                        "-NonInteractive".into(),
                        "-Command".into(),
                        "[Console]::Out.Write($env:CLAUDE_ENV_FILE)".into(),
                    ],
                )
            } else {
                HookCommand::new(
                    "sh",
                    ["-c".into(), "printf '%s' \"$CLAUDE_ENV_FILE\"".into()],
                )
            }
        }
        let env_path = std::env::temp_dir().join("codeness-hook-env-test.sh");
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::from_secs(10),
        };
        // A bash hook on an env-file event receives the path.
        let hooks = ProcessHooks::new().with_command(
            HookEvent::SessionStart,
            print_env_command()
                .shell(HookShell::Bash)
                .env_file(env_path.clone()),
        );
        let result = hooks
            .run_result(
                HookEvent::SessionStart,
                &json!({"source": "startup"}),
                &context,
            )
            .unwrap();
        assert_eq!(
            result.output.as_deref().map(str::trim),
            Some(env_path.to_string_lossy().as_ref())
        );
        // A PowerShell hook on the same event never sees the variable.
        let powershell = ProcessHooks::new().with_command(
            HookEvent::SessionStart,
            print_env_command()
                .shell(HookShell::PowerShell)
                .env_file(env_path.clone()),
        );
        let result = powershell
            .run_result(
                HookEvent::SessionStart,
                &json!({"source": "startup"}),
                &context,
            )
            .unwrap();
        // An empty stdout is `None`, matching `exit_code_result`.
        assert_eq!(result.output, None);
        // So does a bash hook on an event that has no env file.
        let tool_event = ProcessHooks::new().with_command(
            HookEvent::PreToolUse,
            print_env_command()
                .shell(HookShell::Bash)
                .env_file(env_path),
        );
        let result = tool_event
            .run_result(
                HookEvent::PreToolUse,
                &payload(HookEvent::PreToolUse, "Bash", "c", json!({"command": "ls"})),
                &context,
            )
            .unwrap();
        assert_eq!(result.output, None);
    }

    // --- the session-environment predicates ---------------------------------
    //
    // `tools/shell_tools.rs` selects and orders the files it `.`-sources into
    // every bash command through these two. They had no tests when the port
    // landed, which is how the loose `starts_with`-based filter that shipped in
    // shell_tools went unnoticed: it sourced `setup-hook-abc.sh`, a name
    // legacy's fully anchored regex rejects outright. Sourcing an arbitrary
    // `.sh` from the session dir is an execution path, so the anchor is the
    // whole contract and is pinned here rather than trusted.

    #[test]
    fn hook_env_file_name_is_anchored_end_to_end() {
        // Accept: the four events, the literal "-hook-", a digit-only index, ".sh".
        for name in [
            "setup-hook-0.sh",
            "setup-hook-12.sh",
            "sessionstart-hook-3.sh",
            "cwdchanged-hook-7.sh",
            "filechanged-hook-99.sh",
        ] {
            assert!(is_hook_env_file(name), "{name} must be accepted");
        }
        // Reject: everything a merely prefix+suffix test would let through.
        // These each differ from a valid name in exactly one anchored position.
        for name in [
            "setup-hook-abc.sh",     // non-numeric index
            "setup-hook-.sh",        // empty index
            "setup-hook-1-extra.sh", // trailing junk after the index
            "setup-hook-1.sh.bak",   // not ".sh" at the end
            "xsetup-hook-1.sh",      // not anchored at the start
            "setup1-hook-1.sh",      // wrong event prefix
            "sessionstart.sh",       // no "-hook-" at all
            "Setup-hook-1.sh",       // events are lowercase (regex `:153`)
            "hooks-hook-1.sh",       // an event name that does not exist
            "setup-hook-1",          // missing the extension
            "",                      // empty
        ] {
            assert!(!is_hook_env_file(name), "{name} must be rejected");
        }
    }

    #[test]
    fn hook_env_sort_key_orders_by_event_then_declaration_index() {
        // `HOOK_ENV_PRIORITY` (sessionEnvironment.ts:146-151) is the event
        // order; the numeric tail is legacy's settings.json declaration index
        // (`sortHookEnvFiles` `:155-166`). Directory enumeration order is never
        // used, which is the point: the same files must concatenate identically
        // on two runs, or env overrides become host-dependent.
        let key = |name| hook_env_file_sort_key(name).expect("valid name has a key");
        assert_eq!(key("setup-hook-0.sh"), (0, 0));
        assert_eq!(key("sessionstart-hook-0.sh"), (1, 0));
        assert_eq!(key("cwdchanged-hook-0.sh"), (2, 0));
        assert_eq!(key("filechanged-hook-0.sh"), (3, 0));
        // Numeric, not lexicographic: 9 < 10 as a number, and the sort key is
        // `(u8, usize)` so a name like `setup-hook-10.sh` cannot beat 9.
        assert!(key("setup-hook-9.sh") < key("setup-hook-10.sh"));
        let mut names = [
            "filechanged-hook-1.sh",
            "setup-hook-10.sh",
            "setup-hook-9.sh",
            "sessionstart-hook-0.sh",
        ]
        .into_iter()
        .map(|name| (key(name), name))
        .collect::<Vec<_>>();
        names.sort_by_key(|(key, _)| *key);
        assert_eq!(
            names.iter().map(|(_, name)| *name).collect::<Vec<_>>(),
            [
                "setup-hook-9.sh",
                "setup-hook-10.sh",
                "sessionstart-hook-0.sh",
                "filechanged-hook-1.sh",
            ]
        );
        // A rejected name yields no key, so a caller cannot sort it into place.
        assert_eq!(hook_env_file_sort_key("setup-hook-abc.sh"), None);
    }

    // ------------------------------------------------------------------
    // Settings-defined hooks must reach the runtime call sites
    // ------------------------------------------------------------------
    //
    // REVIEW_2026-10-18 §3.4.2: the settings chain loaded only
    // `InstructionsLoaded`, so every other event that already had a runtime
    // call site (`run_lifecycle_hook` / `run_tool_hook` / `run_subagent`) saw
    // an empty runner. These tests drive the real settings loader and run the
    // resulting command hooks, instead of only asserting the enum survived.

    /// A shell line that appends its stdin (the hook payload) to `marker`.
    ///
    /// Both branches use the platform default shell that settings hooks get
    /// (`HookShell::default_for_platform`), so the test exercises the same
    /// wrapper a user's `settings.json` command would.
    fn append_payload_command(marker: &Path) -> String {
        if cfg!(windows) {
            format!(
                "$j=[Console]::In.ReadToEnd(); [IO.File]::AppendAllText('{}', $j + \"`n\")",
                marker.display()
            )
        } else {
            format!(
                "payload=$(cat); printf '%s\\n' \"$payload\" >> '{}'",
                marker.display()
            )
        }
    }

    fn settings_document(events: &[&str], command: &str) -> Value {
        let mut hooks = serde_json::Map::new();
        for event in events {
            hooks.insert(
                (*event).to_owned(),
                json!([{ "hooks": [{
                    "type": "command",
                    "command": command,
                    // Seconds, per `hook_timeout_setting`. This fixture starts
                    // five PowerShell child processes per run; at 30 s a fully
                    // loaded `cargo test --bin codeness` (6.4k tests on 20 cores)
                    // can starve a child past the budget and the hook reports
                    // `timed out` — measured once in a parallel gate while the
                    // same test passes alone in ~9.7 s. The budget is scheduling
                    // headroom, not an assertion: a hook that never runs still
                    // reports `executed: 0`, and a hook that never returns still
                    // times out.
                    "timeout": 300
                }] }]),
            );
        }
        json!({ "hooks": hooks })
    }

    #[test]
    fn settings_hooks_load_every_event_with_a_runtime_call_site() {
        // Every event whose non-test call site exists today. The first five
        // are the ones this lane executes end-to-end below.
        let events = [
            "PreToolUse",
            "PostToolUse",
            "PostToolUseFailure",
            "UserPromptSubmit",
            "SubagentStop",
            "PreCompact",
            "SessionStart",
            "Stop",
            "SessionEnd",
            "PostCompact",
            "SubagentStart",
            "InstructionsLoaded",
        ];
        let document = settings_document(&events, "exit 0");
        let hooks = settings_hooks(&document, &document).unwrap();
        for event in events {
            let parsed = HookEvent::from_name(event).expect("known event");
            assert_eq!(
                hooks.commands_for(parsed).len(),
                1,
                "settings hook for {event} was dropped"
            );
            assert!(
                hooks.configured_events().contains(&parsed),
                "{event} missing from configured_events"
            );
        }
    }

    #[test]
    fn settings_hooks_execute_through_the_runtime_runner() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("payloads.jsonl");
        let command = append_payload_command(&marker);
        let document = settings_document(
            &[
                "PreToolUse",
                "PostToolUse",
                "UserPromptSubmit",
                "SubagentStop",
                "PreCompact",
            ],
            &command,
        );
        let hooks = settings_hooks(&document, &document).unwrap();
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::ZERO,
        };
        // Lifecycle payloads deliberately omit `hook_event_name` (that is what
        // the Rust call sites pass); tool payloads come from `payload()`.
        let runs = [
            (
                HookEvent::PreToolUse,
                payload(
                    HookEvent::PreToolUse,
                    "Bash",
                    "call-1",
                    json!({"command": "echo hi"}),
                ),
            ),
            (
                HookEvent::PostToolUse,
                payload(
                    HookEvent::PostToolUse,
                    "Bash",
                    "call-1",
                    json!({"content": "ok", "is_error": false}),
                ),
            ),
            (
                HookEvent::UserPromptSubmit,
                json!({"event": "UserPromptSubmit", "prompt": "ship it"}),
            ),
            (
                HookEvent::SubagentStop,
                json!({"agent_id": "a1", "agent_type": "Explore"}),
            ),
            (
                HookEvent::PreCompact,
                json!({"trigger": "manual", "session_id": "s1"}),
            ),
        ];
        for (event, value) in &runs {
            let result = hooks.run_result(*event, value, &context).unwrap();
            assert_eq!(result.outcome, HookRunOutcome::Success, "{event:?}");
            assert_eq!(result.executed, 1, "{event:?} did not run its hook");
        }
        let text = std::fs::read_to_string(&marker).unwrap();
        let payloads: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("hook received the JSON payload"))
            .collect();
        assert_eq!(payloads.len(), runs.len());
        for ((event, _), received) in runs.iter().zip(payloads.iter()) {
            assert_eq!(
                received.get("hook_event_name").and_then(Value::as_str),
                Some(event.as_str()),
                "settings hook for {event:?} did not receive hook_event_name"
            );
        }
        // Event-specific fields survive alongside the normalised base field.
        assert_eq!(payloads[0]["tool_name"], "Bash");
        assert_eq!(payloads[2]["prompt"], "ship it");
        assert_eq!(payloads[4]["trigger"], "manual");
    }

    #[test]
    fn settings_hooks_keep_the_legacy_exit_code_contract() {
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::ZERO,
        };
        // Exit 2 blocks: legacy treats stderr as the blocking reason. With no
        // stderr it still refuses to continue (hooks.ts:2925-2950).
        let blocking = settings_hooks(
            &settings_document(&["UserPromptSubmit"], "exit 2"),
            &json!({}),
        )
        .unwrap();
        let result = blocking
            .run_result(
                HookEvent::UserPromptSubmit,
                &json!({"event": "UserPromptSubmit", "prompt": "hi"}),
                &context,
            )
            .unwrap();
        assert_eq!(result.outcome, HookRunOutcome::Blocking);
        assert!(
            matches!(
                result.to_outcome(
                    HookEvent::UserPromptSubmit,
                    &json!({"event": "UserPromptSubmit", "prompt": "hi"})
                ),
                HookOutcome::Block { .. }
            ),
            "exit 2 from a settings hook must block the runtime call site"
        );
        // Legacy renders `[${hook.command}]: ${stderr || 'No stderr output'}`
        // with the UNWRAPPED configured command (`src/utils/hooks.ts:2661`), so
        // the reason carries `[exit 2]:`, not the shell invocation.
        let blocking = result.blocking_error.as_ref().expect("blocking error");
        assert_eq!(blocking.command, "exit 2");
        assert_eq!(blocking.blocking_error, "[exit 2]: No stderr output");

        // Any other non-zero status is a non-blocking diagnostic.
        let failing =
            settings_hooks(&settings_document(&["PreToolUse"], "exit 3"), &json!({})).unwrap();
        let result = failing
            .run_result(
                HookEvent::PreToolUse,
                &payload(HookEvent::PreToolUse, "Bash", "c", json!({"command": "ls"})),
                &context,
            )
            .unwrap();
        assert_eq!(result.outcome, HookRunOutcome::NonBlockingError);
        assert!(matches!(
            result.to_outcome(
                HookEvent::PreToolUse,
                &payload(HookEvent::PreToolUse, "Bash", "c", json!({"command": "ls"}))
            ),
            HookOutcome::Diagnostic { .. }
        ));
    }

    /// The production seam, not just the loader: `ToolRegistry::discover`
    /// (the constructor the CLI uses) must merge the settings snapshot into
    /// the runner that `ask_with_cancel`/`run_tool_hook` read.
    #[test]
    fn settings_file_hooks_reach_the_registry_used_by_runtime_events() {
        use clap::Parser as _;
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("user_prompt.jsonl");
        let command = append_payload_command(&marker);
        let document = settings_document(&["UserPromptSubmit"], &command);
        let inline = serde_json::to_string(&document).unwrap();
        let options =
            crate::cli_args::Options::try_parse_from(["codeness", "--settings", &inline]).unwrap();
        let registry = crate::ToolRegistry::discover(
            &options,
            crate::tools::definitions_for_tools(),
            ProcessHooks::new(),
            &AtomicBool::new(false),
            &[],
            crate::mcp::HeadersHelperContext::non_interactive(),
        )
        .unwrap();
        assert_eq!(
            registry
                .hooks
                .commands_for(HookEvent::UserPromptSubmit)
                .len(),
            1,
            "a settings.json hook never reached the runtime runner"
        );
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::ZERO,
        };
        let result = registry
            .hooks
            .run_result(
                HookEvent::UserPromptSubmit,
                &json!({"event": "UserPromptSubmit", "prompt": "from settings"}),
                &context,
            )
            .unwrap();
        assert_eq!(result.executed, 1);
        let text = std::fs::read_to_string(&marker).unwrap();
        let received: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(received["hook_event_name"], "UserPromptSubmit");
        assert_eq!(received["prompt"], "from settings");
    }

    /// The classifier the payload-write race guard uses, pinned directly.
    ///
    /// The end-to-end version of this is the load-flake
    /// `claude_env_file_reaches_bash_hooks_only` (red only inside a full-target
    /// run, green alone), so it is not a reliable regression test on its own —
    /// the write result and the `try_wait` observation race, and which one wins
    /// depends on machine load. What is deterministic, and is the part that
    /// could silently fail on a different platform, is the mapping from the
    /// ACTUAL observed error to "benign", so it is asserted here. The measured
    /// Windows failure carried `os error 232`, and `ErrorKind::BrokenPipe` from
    /// a `from(kind)` construction carries no raw code, so both arms are needed.
    #[test]
    fn payload_write_race_guard_catches_the_measured_pipe_errors() {
        // The real one from the flake, plus the other pipe-teardown codes.
        for code in [232, 109, 230, 231, 233] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(
                ProcessHooks::payload_write_race_error(&error),
                "pipe code {code} must be treated as the benign race"
            );
        }
        // A broken-pipe error built from the kind alone (unix EPIPE arrives
        // this way through std) must be caught even with no raw code.
        let by_kind = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        assert!(
            ProcessHooks::payload_write_race_error(&by_kind),
            "ErrorKind::BrokenPipe must be caught regardless of raw code"
        );
    }

    /// And that the guard did not become "ignore every write failure".
    #[test]
    fn payload_write_race_guard_rejects_unrelated_write_errors() {
        for code in [5, 28, 33] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(
                !ProcessHooks::payload_write_race_error(&error),
                "os code {code} is not a pipe teardown; must stay a failure"
            );
        }
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(
            !ProcessHooks::payload_write_race_error(&denied),
            "a permission failure must stay a failure: {denied:?}"
        );
    }

    /// End-to-end smoke: a hook that exits without consuming a payload larger
    /// than the pipe buffer.
    ///
    /// Deterministic in the direction that matters after the fix — the outcome
    /// must never be the write-failure error — but it is NOT a reliable red
    /// test for the pre-fix code, because pre-fix it only fails on the runs
    /// where the writer's error loses the race against the exit observation.
    /// The classifier tests above are what prove the fix; this proves the
    /// integration path still delivers a normal exit-code result when the
    /// child never reads its stdin.
    #[test]
    fn a_hook_that_never_reads_a_oversized_payload_still_reports_its_exit_code() {
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::from_secs(10),
        };
        // Exit 0 immediately, printing nothing, without touching stdin.
        let silent = if cfg!(windows) {
            HookCommand::new("cmd", ["/C".into(), "exit 0".into()])
        } else {
            HookCommand::new("sh", ["-c".into(), "exit 0".into()])
        };
        let hooks = ProcessHooks::new().with_command(HookEvent::SessionStart, silent);
        // ~256 KB, far past any platform's pipe buffer, so `write_all` is
        // certainly still parked when the child exits.
        let big = "x".repeat(256 * 1024);
        let result = hooks.run_result(
            HookEvent::SessionStart,
            &json!({"hook_event_name": "SessionStart", "source": "startup", "pad": big}),
            &context,
        );
        match &result {
            Ok(run) => assert_eq!(
                run.executed, 1,
                "the hook ran and its exit code decides: {run:?}"
            ),
            Err(error) => panic!("an oversized unread payload must not fail the hook: {error:#}"),
        }
        assert!(
            result.is_ok(),
            "exit-0 with an unread payload must be a success: {result:?}"
        );
    }

    // ---- the SessionEnd hook budget -------------------------------------
    //
    // Three separate claims are pinned below, because the wave-60 state was a
    // combination no single test could catch: a constant named for the legacy
    // budget, a doc comment saying it matched legacy, and no code path that read
    // either. The number is one claim; that the number REACHES a running hook is
    // a different claim; that a user can still get legacy's exact number is a
    // third.

    /// Held for as long as the override is set: the guard owns BOTH the shared
    /// lock and the prior value, so the env cannot be restored while another test
    /// still believes it holds the variable.
    struct OverrideGuard(
        Option<std::ffi::OsString>,
        std::sync::MutexGuard<'static, ()>,
    );
    impl OverrideGuard {
        fn set(value: Option<&str>) -> Self {
            // Take the shared lock BEFORE touching the env — see
            // `lock_session_end_env`. It is moved into the guard, so it releases
            // only when the guard drops, i.e. after the variable is restored.
            let lock = crate::hooks::lock_session_end_env();
            let previous = std::env::var_os(SESSION_END_HOOK_TIMEOUT_MS_ENV);
            // SAFETY: the lock above is what makes access single-at-a-time, and
            // the guard restores the exact prior value (or unsets) on drop.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(SESSION_END_HOOK_TIMEOUT_MS_ENV, value),
                    None => std::env::remove_var(SESSION_END_HOOK_TIMEOUT_MS_ENV),
                }
            }
            Self(previous, lock)
        }
    }
    impl Drop for OverrideGuard {
        fn drop(&mut self) {
            // SAFETY: single test at a time on this variable, see `set`.
            unsafe {
                match self.0.take() {
                    Some(value) => std::env::set_var(SESSION_END_HOOK_TIMEOUT_MS_ENV, value),
                    None => std::env::remove_var(SESSION_END_HOOK_TIMEOUT_MS_ENV),
                }
            }
        }
    }

    #[test]
    fn the_session_end_budget_override_parses_like_legacy_getsessionendhooktimeoutms() {
        // Evidence: src/utils/hooks.ts:176-182 —
        //   const parsed = raw ? parseInt(raw, 10) : NaN;
        //   return Number.isFinite(parsed) && parsed > 0 ? parsed : DEFAULT
        // `parseInt` is a LEADING-integer read, which is what makes the middle
        // arms below non-obvious: a strict whole-string number parse passes the
        // well-formed cases and silently changes all three of these. Driven
        // through the pure parse function so no test in this binary has to own
        // the process env to prove the semantics.
        let cases: &[(&str, Duration)] = &[
            // Well-formed.
            ("1500", Duration::from_millis(1500)),
            ("  4000  ", Duration::from_millis(4000)),
            ("+2500", Duration::from_millis(2500)),
            // Leading-integer tolerance — the divergence-causing arms.
            ("1500abc", Duration::from_millis(1500)),
            ("1e3", Duration::from_millis(1)),
            ("4000.5", Duration::from_millis(4000)),
            // A very large finite value stays finite rather than falling back.
            ("99999999999999999999", Duration::from_millis(u64::MAX)),
            // Rejected by `> 0` / `isFinite`, so the default answers.
            ("", SESSION_END_HOOK_TIMEOUT_DEFAULT),
            ("abc", SESSION_END_HOOK_TIMEOUT_DEFAULT),
            ("0", SESSION_END_HOOK_TIMEOUT_DEFAULT),
            ("-5", SESSION_END_HOOK_TIMEOUT_DEFAULT),
            (".5", SESSION_END_HOOK_TIMEOUT_DEFAULT),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                parse_session_end_timeout_ms(Some(std::ffi::OsStr::new(raw))),
                *expected,
                "override {raw:?} must resolve to {expected:?}"
            );
        }
        // Unset is the default, not "no timeout".
        assert_eq!(
            parse_session_end_timeout_ms(None),
            SESSION_END_HOOK_TIMEOUT_DEFAULT
        );
        // And the env-reading wrapper agrees with the pure half for a real value,
        // so `session_end_hook_timeout` cannot become a second, different rule.
        let _guard = OverrideGuard::set(Some("2222"));
        assert_eq!(session_end_hook_timeout(), Duration::from_millis(2222));
    }

    #[test]
    fn the_session_end_default_clears_the_measured_powershell_start_floor() {
        // Why this CLI does not ship legacy's number, pinned as arithmetic
        // instead of prose. `MEASURED_POWERSHELL_HOOK_START_P_MAX_MS` is the
        // slowest cold `powershell -NoProfile -File hook.ps1` measured on this
        // box; a default under it kills HEALTHY session-end hooks on the platform
        // this CLI ships for. Same shape as `tools::powershell_ast`'s
        // bound-vs-measurement assert.
        assert!(
            SESSION_END_HOOK_TIMEOUT_DEFAULT
                > Duration::from_millis(MEASURED_POWERSHELL_HOOK_START_P_MAX_MS),
            "the shipped session-end budget must exceed the measured PowerShell start \
             ({} ms), or a healthy teardown hook is killed by default",
            MEASURED_POWERSHELL_HOOK_START_P_MAX_MS
        );
        // And the divergence stays visible: legacy's number is BELOW that floor,
        // which is the whole argument. If this goes red the host got faster, and
        // the divergence must be re-measured rather than silently kept.
        assert!(
            SESSION_END_HOOK_TIMEOUT_LEGACY_DEFAULT
                < Duration::from_millis(MEASURED_POWERSHELL_HOOK_START_P_MAX_MS),
            "legacy's 1.5 s is only a divergence worth documenting while it is \
             below the measured start cost"
        );
    }

    #[test]
    fn legacy_s_session_end_budget_is_reachable_through_the_override() {
        // The escape hatch is what makes the looser default honest rather than
        // silent leniency: a user on a fast host asks for legacy's number and
        // gets exactly it. It also keeps `SESSION_END_HOOK_TIMEOUT_LEGACY_DEFAULT`
        // a live value, so its doc cannot drift back into an unused name that
        // claims parity.
        let _guard = OverrideGuard::set(Some("1500"));
        assert_eq!(
            session_end_hook_timeout(),
            SESSION_END_HOOK_TIMEOUT_LEGACY_DEFAULT,
            "the documented legacy override must reproduce legacy exactly"
        );
    }

    /// A command that stays alive far past any test budget, built without a
    /// shell so no argv quoting is involved (same reasoning as
    /// `hook_trust_gate_tests::sentinel_command`'s `cmd /c copy /Y /B`).
    fn hanging_command() -> HookCommand {
        if cfg!(windows) {
            HookCommand::new(
                "ping",
                ["-n".to_owned(), "30".to_owned(), "127.0.0.1".to_owned()],
            )
        } else {
            HookCommand::new("sleep", ["30".to_owned()])
        }
    }

    #[test]
    fn a_session_end_budget_under_the_hook_kills_it_and_reports_timeout() {
        // The claim the dead constant never made true: the budget must REACH a
        // running hook. `effective_timeout` is where a caller-supplied budget
        // meets a hook's own `timeout`, and it takes the min — so a 200 ms budget
        // wins over this hook's declared 30 s. Drop the min (or stop passing the
        // budget) and both assertions go red: the hook either runs to completion
        // or blocks for tens of seconds. That is the mutation this pins.
        let _guard = OverrideGuard::set(None);
        let hooks = ProcessHooks::new().with_command(
            HookEvent::SessionEnd,
            hanging_command().timeout(Duration::from_secs(30)),
        );
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::from_millis(200),
        };
        let started = Instant::now();
        let error = hooks
            .run_result(HookEvent::SessionEnd, &json!({"reason": "exit"}), &context)
            .expect_err("a hook that outruns the batch budget must not report success");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "the budget must abort the batch promptly, not wait for the hook's own \
             30 s timeout: {elapsed:?}"
        );
        assert_eq!(
            hook_error_kind(&error),
            Some(HookErrorKind::Timeout),
            "a budget kill is a timeout, not a generic failure: {error:#}"
        );
    }

    #[test]
    fn a_budget_wider_than_the_hook_lets_the_session_end_hook_complete() {
        // Control arm for the test above, because a fixture that can only fail
        // proves nothing: same wiring, a budget the hook comfortably beats, and
        // the hook must run and report. An unconditional budget kill fails here.
        let _guard = OverrideGuard::set(Some("10000"));
        let hooks = ProcessHooks::new().with_command(
            HookEvent::SessionEnd,
            fast_shell("exit 0").timeout(Duration::from_secs(30)),
        );
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: Duration::from_secs(10),
        };
        let result = hooks
            .run_result(HookEvent::SessionEnd, &json!({"reason": "exit"}), &context)
            .expect("a hook inside the budget must succeed");
        assert_eq!(result.executed, 1);
    }
    #[test]
    fn pre_tool_hook_blocking_message_matches_legacy_template() {
        // Byte-pinned against `src/utils/hooks.ts:1882-1887` via a
        // template-evaluation probe: pre = "PreToolUse:Bash hook error:
        // hook stderr text" (44 bytes).
        let error = HookBlockingError {
            blocking_error: "hook stderr text".into(),
            command: "cmd".into(),
        };
        assert_eq!(
            pre_tool_hook_blocking_message("PreToolUse:Bash", &error),
            "PreToolUse:Bash hook error: hook stderr text"
        );
    }

    #[test]
    fn stop_hook_message_matches_legacy_template() {
        let error = HookBlockingError {
            blocking_error: "hook stderr text".into(),
            command: "cmd".into(),
        };
        assert_eq!(
            stop_hook_message(&error),
            "Stop hook feedback:
hook stderr text"
        );
    }

    #[test]
    fn teammate_idle_hook_message_matches_legacy_template() {
        let error = HookBlockingError {
            blocking_error: "hook stderr text".into(),
            command: "cmd".into(),
        };
        assert_eq!(
            teammate_idle_hook_message(&error),
            "TeammateIdle hook feedback:
hook stderr text"
        );
    }

    #[test]
    fn task_created_hook_message_matches_legacy_template() {
        let error = HookBlockingError {
            blocking_error: "hook stderr text".into(),
            command: "cmd".into(),
        };
        assert_eq!(
            task_created_hook_message(&error),
            "TaskCreated hook feedback:
hook stderr text"
        );
    }

    #[test]
    fn task_completed_hook_message_matches_legacy_template() {
        let error = HookBlockingError {
            blocking_error: "hook stderr text".into(),
            command: "cmd".into(),
        };
        assert_eq!(
            task_completed_hook_message(&error),
            "TaskCompleted hook feedback:
hook stderr text"
        );
    }

    #[test]
    fn user_prompt_submit_hook_blocking_message_matches_legacy_template() {
        let error = HookBlockingError {
            blocking_error: "hook stderr text".into(),
            command: "cmd".into(),
        };
        assert_eq!(
            user_prompt_submit_hook_blocking_message(&error),
            "UserPromptSubmit operation blocked by hook:
hook stderr text"
        );
    }

    #[test]
    fn to_outcome_formats_blocking_message_for_each_builder_event() {
        // `to_outcome` is the surfacing point the tool-loop consumers
        // (`main.rs` lifecycle hooks, `run_tool_hook`) read: the formatted
        // legacy prefix must reach the `Block` reason, not the raw error.
        let error = || HookBlockingError {
            blocking_error: "hook stderr text".into(),
            command: "cmd".into(),
        };
        let blocking = |error: HookBlockingError| HookRunResult {
            outcome: HookRunOutcome::Blocking,
            blocking_error: Some(error),
            ..HookRunResult::default()
        };

        assert_eq!(
            blocking(error()).to_outcome(HookEvent::PreToolUse, &json!({"tool_name": "Bash"})),
            HookOutcome::Block {
                reason: "PreToolUse:Bash hook error: hook stderr text".into()
            }
        );
        assert_eq!(
            blocking(error()).to_outcome(HookEvent::Stop, &json!({})),
            HookOutcome::Block {
                reason: "Stop hook feedback:
hook stderr text"
                    .into()
            }
        );
        assert_eq!(
            blocking(error()).to_outcome(HookEvent::TeammateIdle, &json!({})),
            HookOutcome::Block {
                reason: "TeammateIdle hook feedback:
hook stderr text"
                    .into()
            }
        );
        assert_eq!(
            blocking(error()).to_outcome(HookEvent::TaskCreated, &json!({})),
            HookOutcome::Block {
                reason: "TaskCreated hook feedback:
hook stderr text"
                    .into()
            }
        );
        assert_eq!(
            blocking(error()).to_outcome(HookEvent::TaskCompleted, &json!({})),
            HookOutcome::Block {
                reason: "TaskCompleted hook feedback:
hook stderr text"
                    .into()
            }
        );
        assert_eq!(
            blocking(error()).to_outcome(HookEvent::UserPromptSubmit, &json!({})),
            HookOutcome::Block {
                reason: "UserPromptSubmit operation blocked by hook:
hook stderr text"
                    .into()
            }
        );
    }

    #[test]
    fn to_outcome_leaves_events_outside_the_six_builders_raw_and_falls_back() {
        // Events legacy gives no blocking-message builder to (`SessionEnd`
        // among them) keep the raw error — matching the legacy surface where
        // those `blockingError`s are rendered without a prefix.
        let blocking = HookRunResult {
            outcome: HookRunOutcome::Blocking,
            blocking_error: Some(HookBlockingError {
                blocking_error: "raw reason".into(),
                command: "cmd".into(),
            }),
            ..HookRunResult::default()
        };
        assert_eq!(
            blocking.to_outcome(HookEvent::SessionEnd, &json!({})),
            HookOutcome::Block {
                reason: "raw reason".into()
            }
        );

        // No error and no stop reason: the historic fallback is unchanged.
        assert_eq!(
            HookRunResult {
                outcome: HookRunOutcome::Blocking,
                ..HookRunResult::default()
            }
            .to_outcome(HookEvent::Stop, &json!({})),
            HookOutcome::Block {
                reason: "blocked by hook".into()
            }
        );
    }

    /// The real-child program every notification test spawns. Each invocation
    /// appends one JSON line, so the assertion sees the bytes the hook actually
    /// received, not a value round-tripped through the runner.
    fn notification_fixture(log: &std::path::Path) -> HookCommand {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/hook_notification_fixture.py");
        HookCommand::new(
            "python",
            [
                script.to_string_lossy().into_owned(),
                log.to_string_lossy().into_owned(),
            ],
        )
        .timeout(Duration::from_secs(30))
    }

    fn recorded_notifications(log: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn notification_hook_receives_the_legacy_payload() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("notifications.jsonl");
        let hooks =
            ProcessHooks::new().with_command(HookEvent::Notification, notification_fixture(&log));
        let base = HookBaseInput::current("session-notify").transcript_path("transcript.jsonl");

        let result = hooks
            .run_notification(
                &base,
                "Claude Code login successful",
                Some("Claude Code"),
                "auth_success",
            )
            .unwrap();

        assert_eq!(result.executed, 1);
        assert_eq!(result.outcome, HookRunOutcome::Success);
        let recorded = recorded_notifications(&log);
        assert_eq!(recorded.len(), 1, "one configured hook, one child run");
        let payload = &recorded[0];
        assert_eq!(payload["hook_event_name"], "Notification");
        assert_eq!(payload["message"], "Claude Code login successful");
        assert_eq!(payload["title"], "Claude Code");
        assert_eq!(payload["notification_type"], "auth_success");
        assert_eq!(payload["session_id"], "session-notify");
        assert_eq!(payload["transcript_path"], "transcript.jsonl");
        assert!(
            payload.get("tool_name").is_none() && payload.get("tool_input").is_none(),
            "a notification payload carries no tool keys: {payload}"
        );
    }

    /// The external notifier only has a message: legacy still sends the
    /// session's `session_id`, `transcript_path` and `cwd`, because
    /// `executeNotificationHooks` builds its document with
    /// `createBaseHookInput` (`src/utils/hooks.ts:3570-3592`, `:300-325`). The
    /// runner owns that state, so it completes the caller's base.
    #[test]
    fn notification_hook_receives_the_session_id_transcript_and_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session");
        std::fs::create_dir_all(&session).unwrap();
        let log = dir.path().join("notification-session-fields.jsonl");
        let mut hooks = ProcessHooks::new()
            .with_session_cwd(&session)
            .with_command(HookEvent::Notification, notification_fixture(&log));
        hooks.set_session_id("session-from-runner");

        // No session id, no transcript, and only the process-directory default
        // for `cwd` — the base a notifier can build from a message alone.
        let base = HookBaseInput::current("");
        let result = hooks
            .run_notification(&base, "Claude Code login successful", None, "auth_success")
            .unwrap();
        assert_eq!(result.executed, 1, "{result:?}");

        let recorded = recorded_notifications(&log);
        assert_eq!(recorded.len(), 1);
        let payload = &recorded[0];
        assert_eq!(payload["session_id"], "session-from-runner");
        assert!(
            same_dir(payload["cwd"].as_str().unwrap_or_default(), &session),
            "a notification carries the session cwd: {payload}"
        );
        assert_eq!(
            payload["transcript_path"].as_str().unwrap_or_default(),
            expected_transcript(&session, "session-from-runner").unwrap_or_default(),
            "a notification carries the session transcript: {payload}"
        );
    }

    #[test]
    fn notification_matcher_selects_on_the_notification_type() {
        let dir = tempfile::tempdir().unwrap();
        let auth_log = dir.path().join("auth.jsonl");
        let elicitation_log = dir.path().join("elicitation.jsonl");
        // `with_command` replaces the event's list (`set_command`); two
        // matchers on one event need `add_command` to coexist.
        let mut hooks = ProcessHooks::new();
        hooks.add_command(
            HookEvent::Notification,
            notification_fixture(&auth_log).matcher("auth_success"),
        );
        hooks.add_command(
            HookEvent::Notification,
            notification_fixture(&elicitation_log).matcher("elicitation_response"),
        );
        let base = HookBaseInput::current("session-notify");

        let auth = hooks
            .run_notification(&base, "login succeeded", None, "auth_success")
            .unwrap();
        assert_eq!(auth.executed, 1, "only the auth_success hook matches");
        let recorded = recorded_notifications(&auth_log);
        assert_eq!(recorded.len(), 1);
        assert!(
            recorded[0].get("title").is_none(),
            "an absent title stays absent, matching the optional schema field"
        );
        assert!(recorded_notifications(&elicitation_log).is_empty());

        let elicitation = hooks
            .run_notification(
                &base,
                "Elicitation response for server \"slack\": accept",
                None,
                "elicitation_response",
            )
            .unwrap();
        assert_eq!(elicitation.executed, 1);
        assert_eq!(
            recorded_notifications(&auth_log).len(),
            1,
            "the first log is untouched"
        );
        assert_eq!(recorded_notifications(&elicitation_log).len(), 1);

        // A type no hook matches runs nothing at all: the runner reports an
        // empty batch rather than inventing a dispatch.
        let unmatched = hooks
            .run_notification(&base, "bell", None, "idle_prompt")
            .unwrap();
        assert_eq!(unmatched.executed, 0);
        assert_eq!(recorded_notifications(&auth_log).len(), 1);
        assert_eq!(recorded_notifications(&elicitation_log).len(), 1);
    }

    // --- prompt hook executor (execPromptHook.ts) -------------------------

    struct FakePromptRunner {
        reply: std::sync::Mutex<Result<String, PromptHookModelError>>,
        seen: std::sync::Mutex<Vec<PromptHookRequest>>,
    }

    impl FakePromptRunner {
        fn replying(reply: impl Into<String>) -> Self {
            Self {
                reply: std::sync::Mutex::new(Ok(reply.into())),
                seen: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn failing(error: PromptHookModelError) -> Self {
            Self {
                reply: std::sync::Mutex::new(Err(error)),
                seen: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn request(&self) -> PromptHookRequest {
            self.seen.lock().unwrap()[0].clone()
        }
    }

    impl PromptHookModelRunner for FakePromptRunner {
        fn run_prompt_hook(
            &self,
            request: &PromptHookRequest,
        ) -> Result<String, PromptHookModelError> {
            self.seen.lock().unwrap().push(request.clone());
            self.reply.lock().unwrap().clone()
        }
    }

    fn run_prompt(reply: &str, json_input: &str) -> HookRunResult {
        let runner = FakePromptRunner::replying(reply);
        execute_prompt_hook(
            &runner,
            "verify $ARGUMENTS",
            "Stop",
            HookEvent::Stop,
            json_input,
            Some("small-model"),
            None,
            None,
            &[],
        )
    }

    #[test]
    fn prompt_hook_ok_true_is_a_success() {
        let result = run_prompt("  {\"ok\": true}  ", "{\"x\":1}");
        assert_eq!(result.outcome, HookRunOutcome::Success);
    }

    #[test]
    fn prompt_hook_substitutes_arguments_into_the_request() {
        let runner = FakePromptRunner::replying("{\"ok\":true}");
        execute_prompt_hook(
            &runner,
            "verify $ARGUMENTS now",
            "Stop",
            HookEvent::Stop,
            "{\"x\":1}",
            Some("small-model"),
            Some(Duration::from_secs(7)),
            Some("tool-1"),
            &[json!({"role":"user","content":"earlier"})],
        );
        let request = runner.request();
        assert_eq!(request.prompt, "verify {\"x\":1} now");
        assert_eq!(request.model.as_deref(), Some("small-model"));
        assert_eq!(request.tool_use_id, "tool-1");
        assert_eq!(request.timeout, Duration::from_secs(7));
        assert_eq!(request.system_prompt, PROMPT_HOOK_SYSTEM_PROMPT);
        assert_eq!(request.conversation.len(), 1);
    }

    #[test]
    fn prompt_hook_ok_false_blocks_with_legacy_wording() {
        let result = run_prompt("{\"ok\": false, \"reason\": \"tests fail\"}", "{}");
        assert_eq!(result.outcome, HookRunOutcome::Blocking);
        assert!(result.prevent_continuation);
        assert_eq!(result.stop_reason.as_deref(), Some("tests fail"));
        let blocking = result.blocking_error.unwrap();
        assert_eq!(
            blocking.blocking_error,
            "Prompt hook condition was not met: tests fail"
        );
        assert_eq!(blocking.command, "verify $ARGUMENTS");
    }

    #[test]
    fn prompt_hook_missing_reason_interpolates_undefined() {
        // `parsed.data.reason` is undefined in JS, so the template string says
        // "undefined" and `stopReason` stays undefined.
        let result = run_prompt("{\"ok\": false}", "{}");
        assert_eq!(result.outcome, HookRunOutcome::Blocking);
        assert_eq!(result.stop_reason, None);
        assert_eq!(
            result.blocking_error.unwrap().blocking_error,
            "Prompt hook condition was not met: undefined"
        );
    }

    #[test]
    fn prompt_hook_not_json_is_a_non_blocking_error() {
        let result = run_prompt("not json at all", "{}");
        assert_eq!(result.outcome, HookRunOutcome::NonBlockingError);
        assert_eq!(result.system_messages, vec!["JSON validation failed"]);
    }

    #[test]
    fn prompt_hook_schema_failure_reproduces_zod_message() {
        let result = run_prompt("{\"ok\": \"yes\"}", "{}");
        assert_eq!(result.outcome, HookRunOutcome::NonBlockingError);
        // Measured against zod/v4 on 2026-11-13; this is `error.message`.
        assert_eq!(
            result.system_messages[0],
            "Schema validation failed: [\n  {\n    \"expected\": \"boolean\",\n    \"code\": \"invalid_type\",\n    \"path\": [\n      \"ok\"\n    ],\n    \"message\": \"Invalid input: expected boolean, received string\"\n  }\n]"
        );
    }

    #[test]
    fn prompt_hook_schema_failure_for_a_non_object_payload() {
        let result = run_prompt("[1,2]", "{}");
        assert_eq!(result.outcome, HookRunOutcome::NonBlockingError);
        assert!(result.system_messages[0].contains("\"expected\": \"object\""));
    }

    #[test]
    fn prompt_hook_cancellation_and_runner_failure_map_to_their_arms() {
        let cancelled = FakePromptRunner::failing(PromptHookModelError::Cancelled);
        let result = execute_prompt_hook(
            &cancelled,
            "p",
            "Stop",
            HookEvent::Stop,
            "{}",
            None,
            None,
            None,
            &[],
        );
        assert_eq!(result.outcome, HookRunOutcome::Cancelled);

        let failed = FakePromptRunner::failing(PromptHookModelError::Failed("boom".into()));
        let result = execute_prompt_hook(
            &failed,
            "p",
            "Stop",
            HookEvent::Stop,
            "{}",
            None,
            None,
            None,
            &[],
        );
        assert_eq!(result.outcome, HookRunOutcome::NonBlockingError);
        assert_eq!(
            result.system_messages,
            vec!["Error executing prompt hook: boom"]
        );
    }

    #[test]
    fn prompt_hook_response_schema_accepts_extras_and_rejects_null_reason() {
        assert_eq!(
            parse_hook_response("{\"ok\":true,\"extra\":1}"),
            HookResponseParse::Valid(HookResponse {
                ok: true,
                reason: None
            })
        );
        match parse_hook_response("{\"ok\":true,\"reason\":null}") {
            HookResponseParse::InvalidSchema(message) => {
                assert!(message.contains("received null"), "{message}")
            }
            other => panic!("expected a schema failure, got {other:?}"),
        }
        assert_eq!(parse_hook_response(""), HookResponseParse::NotJson);
        assert_eq!(parse_hook_response("  "), HookResponseParse::NotJson);
        // safeParseJSON strips a BOM before JSON.parse.
        assert_eq!(
            parse_hook_response("\u{feff}{\"ok\":false,\"reason\":\"r\"}"),
            HookResponseParse::Valid(HookResponse {
                ok: false,
                reason: Some("r".into())
            })
        );
    }

    // --- agent hook executor (execAgentHook.ts) --------------------------

    struct FakeAgentRunner {
        turns: std::sync::Mutex<std::collections::VecDeque<AgentHookTurn>>,
        seen: std::sync::Mutex<Vec<AgentHookRequest>>,
    }

    impl FakeAgentRunner {
        fn scripted(turns: impl IntoIterator<Item = AgentHookTurn>) -> Self {
            Self {
                turns: std::sync::Mutex::new(turns.into_iter().collect()),
                seen: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn request(&self) -> AgentHookRequest {
            self.seen.lock().unwrap().last().cloned().unwrap()
        }

        fn turn_count(&self) -> usize {
            self.seen.lock().unwrap().len()
        }
    }

    impl AgentHookModelRunner for FakeAgentRunner {
        fn run_agent_hook_turn(
            &self,
            request: &AgentHookRequest,
        ) -> Result<AgentHookTurn, AgentHookModelError> {
            self.seen.lock().unwrap().push(request.clone());
            Ok(self
                .turns
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(AgentHookTurn::Continue {
                    assistant: "still working".into(),
                }))
        }
    }

    fn run_agent(runner: &FakeAgentRunner) -> HookRunResult {
        execute_agent_hook(
            runner,
            "verify $ARGUMENTS",
            "Stop",
            HookEvent::Stop,
            "{\"x\":1}",
            Some("agent-model"),
            Some(Duration::from_secs(9)),
            Some("tool-9"),
            "/tmp/transcript.jsonl",
        )
    }

    #[test]
    fn agent_hook_runs_multiple_turns_until_structured_output() {
        let runner = FakeAgentRunner::scripted([
            AgentHookTurn::Continue {
                assistant: "reading the transcript".into(),
            },
            AgentHookTurn::Continue {
                assistant: "checking the tests".into(),
            },
            AgentHookTurn::Complete(HookResponse {
                ok: true,
                reason: None,
            }),
        ]);
        let result = run_agent(&runner);
        assert_eq!(result.outcome, HookRunOutcome::Success);
        assert_eq!(runner.turn_count(), 3);
        let request = runner.request();
        assert_eq!(request.turn, 3);
        assert_eq!(request.max_turns, MAX_AGENT_HOOK_TURNS);
        assert_eq!(request.prompt, "verify {\"x\":1}");
        assert_eq!(request.model.as_deref(), Some("agent-model"));
        assert_eq!(request.tool_use_id, "tool-9");
        assert_eq!(request.timeout, Duration::from_secs(9));
        assert!(request.system_prompt.contains("/tmp/transcript.jsonl"));
        assert_eq!(request.conversation.len(), 2);
    }

    #[test]
    fn agent_hook_ok_false_blocks_with_legacy_wording() {
        let runner = FakeAgentRunner::scripted([AgentHookTurn::Complete(HookResponse {
            ok: false,
            reason: Some("plan not complete".into()),
        })]);
        let result = run_agent(&runner);
        assert_eq!(result.outcome, HookRunOutcome::Blocking);
        assert!(result.prevent_continuation);
        assert_eq!(result.stop_reason.as_deref(), Some("plan not complete"));
        let blocking = result.blocking_error.unwrap();
        assert_eq!(
            blocking.blocking_error,
            "Agent hook condition was not met: plan not complete"
        );
        assert_eq!(blocking.command, "verify $ARGUMENTS");

        let runner = FakeAgentRunner::scripted([AgentHookTurn::Complete(HookResponse {
            ok: false,
            reason: None,
        })]);
        let result = run_agent(&runner);
        assert_eq!(result.stop_reason, None);
        assert_eq!(
            result.blocking_error.unwrap().blocking_error,
            "Agent hook condition was not met: undefined"
        );
    }

    #[test]
    fn agent_hook_failure_timeout_and_permission_denial_map_to_their_arms() {
        struct Failing(AgentHookModelError);
        impl AgentHookModelRunner for Failing {
            fn run_agent_hook_turn(
                &self,
                _request: &AgentHookRequest,
            ) -> Result<AgentHookTurn, AgentHookModelError> {
                Err(self.0.clone())
            }
        }
        let failed = execute_agent_hook(
            &Failing(AgentHookModelError::Failed("boom".into())),
            "p",
            "Stop",
            HookEvent::Stop,
            "{}",
            None,
            None,
            None,
            "",
        );
        assert_eq!(failed.outcome, HookRunOutcome::NonBlockingError);
        assert_eq!(
            failed.system_messages,
            vec!["Error executing agent hook: boom"]
        );

        let timed_out = execute_agent_hook(
            &Failing(AgentHookModelError::Cancelled),
            "p",
            "Stop",
            HookEvent::Stop,
            "{}",
            None,
            None,
            None,
            "",
        );
        assert_eq!(timed_out.outcome, HookRunOutcome::Cancelled);

        let denied = FakeAgentRunner::scripted([AgentHookTurn::PermissionDenied(
            "tool Read was denied".into(),
        )]);
        let result = run_agent(&denied);
        assert_eq!(result.outcome, HookRunOutcome::NonBlockingError);
        assert_eq!(
            result.system_messages,
            vec!["Error executing agent hook: tool Read was denied"]
        );
    }

    #[test]
    fn agent_hook_without_structured_output_cancels_at_the_turn_limit() {
        let runner =
            FakeAgentRunner::scripted((0..MAX_AGENT_HOOK_TURNS).map(|_| AgentHookTurn::Continue {
                assistant: "still working".into(),
            }));
        let result = run_agent(&runner);
        assert_eq!(result.outcome, HookRunOutcome::Cancelled);
        assert!(result.system_messages.is_empty());
        assert_eq!(runner.turn_count(), MAX_AGENT_HOOK_TURNS);
    }

    #[test]
    fn configured_prompt_hook_runs_through_the_installed_runner() {
        let settings = json!({"hooks": {
            "Stop": [{"hooks": [{"type": "prompt", "prompt": "verify $ARGUMENTS"}]}]
        }});
        let runner = Arc::new(FakePromptRunner::replying("{\"ok\":true}"));
        let hooks = load_hooks_settings(&settings)
            .unwrap()
            .with_prompt_hook_runner(runner.clone());
        let cancelled = AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: Duration::ZERO,
        };
        let result = hooks
            .run_result(
                HookEvent::Stop,
                &json!({"hook_event_name": "Stop"}),
                &context,
            )
            .unwrap();
        assert_eq!(result.outcome, HookRunOutcome::Success);
        assert_eq!(result.executed, 1);
        let request = runner.request();
        assert!(request.prompt.starts_with("verify {"), "{}", request.prompt);
        assert!(
            request.prompt.contains("\"hook_event_name\":\"Stop\""),
            "{}",
            request.prompt
        );
        assert_eq!(request.timeout, DEFAULT_PROMPT_HOOK_TIMEOUT);
        assert_eq!(request.hook_event, HookEvent::Stop);
    }

    #[test]
    fn configured_model_hooks_without_a_runner_are_explicit_non_blocking_errors() {
        let settings = json!({"hooks": {
            "Stop": [{"hooks": [
                {"type": "prompt", "prompt": "verify"},
                {"type": "agent", "prompt": "verify"}
            ]}]
        }});
        let hooks = load_hooks_settings(&settings).unwrap();
        let cancelled = AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: Duration::ZERO,
        };
        let result = hooks
            .run_result(
                HookEvent::Stop,
                &json!({"hook_event_name": "Stop"}),
                &context,
            )
            .unwrap();
        assert_eq!(result.outcome, HookRunOutcome::NonBlockingError);
        assert_eq!(
            result.system_messages,
            vec![
                "Error executing prompt hook: no model runner is installed",
                "Error executing agent hook: no model runner is installed"
            ]
        );
    }

    // --- fileChangedWatcher.ts: live watch service -------------------------

    #[test]
    fn a_runner_equipped_hook_set_does_not_report_the_types_it_accepts() {
        // A skill's frontmatter hooks are a bare event map, parsed before the
        // session's runners exist, so the parse marks its model-backed kinds
        // unsupported (`load_hooks_settings`). Merging that set into the
        // session's runner-equipped hooks (`main.rs:4755`) must not carry those
        // records over: both transports are installed, so the kinds are
        // accepted and the hook runs.
        let skill_hooks = load_hooks_settings(&json!({
            "Stop": [{"hooks": [
                {"type": "prompt", "prompt": "verify $ARGUMENTS"},
                {"type": "agent", "prompt": "review the plan"}
            ]}]
        }))
        .unwrap();
        assert_eq!(skill_hooks.unsupported().len(), 2);
        let prompt_runner = Arc::new(FakePromptRunner::replying("{\"ok\":true}"));
        let agent_runner = Arc::new(FakeAgentRunner::scripted([AgentHookTurn::Complete(
            HookResponse {
                ok: true,
                reason: None,
            },
        )]));
        let mut hooks = ProcessHooks::new()
            .with_prompt_hook_runner(prompt_runner.clone())
            .with_agent_hook_runner(agent_runner.clone());
        hooks.extend(&skill_hooks);
        assert!(
            hooks.unsupported().is_empty(),
            "an installed runner accepts the kind: {:?}",
            hooks.unsupported()
        );
        // The accepted kinds are loadable, not just absent from the report: a
        // settings-shaped prompt hook merged the same way executes.
        let settings = load_hooks_settings(&json!({"hooks": {
            "Stop": [{"hooks": [{"type": "prompt", "prompt": "verify"}]}]
        }}))
        .unwrap();
        hooks.extend(&settings);
        let cancelled = AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: Duration::ZERO,
        };
        let result = hooks
            .run_result(
                HookEvent::Stop,
                &json!({"hook_event_name": "Stop"}),
                &context,
            )
            .unwrap();
        assert_eq!(result.executed, 1);
        assert_eq!(result.outcome, HookRunOutcome::Success);
        assert_eq!(prompt_runner.seen.lock().unwrap().len(), 1);
        // Without the runner the same merge still reports the gap.
        let mut bare = ProcessHooks::new();
        bare.extend(&skill_hooks);
        assert_eq!(bare.unsupported().len(), 2);
    }

    #[test]
    fn hook_watch_paths_instantiate_a_real_watcher_that_runs_file_changed_hooks() {
        // `watch_paths` used to be merged into the result and dropped, so no OS
        // watcher existed and a `FileChanged` hook could never fire.
        let dir = tempfile::tempdir().unwrap();
        let watched = dir.path().join("watched.txt");
        let marker = dir.path().join("fired.txt");
        std::fs::write(&watched, "one").unwrap();
        let watched_text = watched.to_string_lossy().replace('\\', "/");
        let decision = json!({
            "hookSpecificOutput": {
                "hookEventName": "CwdChanged",
                "watchPaths": [watched_text]
            }
        });
        // Scripts, not `cmd /c echo …`: the JSON and the redirect both contain
        // quotes, and one argument per hook keeps the command line free of
        // nested-quote ambiguity.
        let (emit_name, fire_name, emit_body, fire_body) = if cfg!(windows) {
            (
                "emit.bat",
                "fire.bat",
                format!("@echo {decision}\r\n"),
                format!("@echo fired> \"{}\"\r\n", marker.display()),
            )
        } else {
            (
                "emit.sh",
                "fire.sh",
                format!("#!/bin/sh\necho '{}'\n", decision),
                format!("#!/bin/sh\necho fired > '{}'\n", marker.display()),
            )
        };
        let emit = dir.path().join(emit_name);
        let fire = dir.path().join(fire_name);
        std::fs::write(&emit, emit_body).unwrap();
        std::fs::write(&fire, fire_body).unwrap();
        let script = |path: &Path| {
            let text = path.to_string_lossy().into_owned();
            if cfg!(windows) {
                HookCommand::new("cmd", ["/c".to_owned(), text]).timeout(Duration::from_secs(30))
            } else {
                HookCommand::new("sh", [text]).timeout(Duration::from_secs(30))
            }
        };
        let mut hooks = ProcessHooks::new()
            .with_command(HookEvent::CwdChanged, script(&emit))
            .with_command(HookEvent::FileChanged, script(&fire));
        let cancelled = AtomicBool::new(false);
        let context = HookContext {
            cancelled: &cancelled,
            timeout: Duration::ZERO,
        };
        let result = hooks
            .run_result(
                HookEvent::CwdChanged,
                &json!({"cwd": dir.path().to_string_lossy()}),
                &context,
            )
            .unwrap();
        assert_eq!(result.watch_paths, vec![watched_text.clone()]);
        assert!(
            hooks.file_watch_active(),
            "the watch set must start a service"
        );
        assert_eq!(hooks.watched_paths(), vec![watched_text]);
        // The initial content was adopted without a spurious `add`.
        thread::sleep(Duration::from_millis(600));
        assert!(
            !marker.exists(),
            "ignoreInitial: no event for existing content"
        );

        std::fs::write(&watched, "two, with more bytes").unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline && !marker.exists() {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            marker.exists(),
            "a real change on disk must fire the FileChanged hook"
        );
        // The hook really ran for the changed path (it is the payload's basename
        // that the matcher normally gates on). Existence is not enough: the
        // shell's redirect creates the file before its content lands, so reading
        // on the first sight of it can observe "". Wait for the content itself.
        let mut fired = String::new();
        while Instant::now() < deadline {
            fired = std::fs::read_to_string(&marker).unwrap_or_default();
            if fired.trim() == "fired" {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(fired.trim(), "fired");
    }

    // --- session hooks (sessionHooks.ts) ----------------------------------

    fn command_hook(text: &str) -> HookCommand {
        HookCommand::shell_command(text, HookShell::Bash)
    }

    #[test]
    fn session_hooks_append_to_the_same_matcher_and_split_by_skill_root() {
        let mut store = SessionHooks::new();
        store.add_session_hook(
            "s1",
            HookEvent::PreToolUse,
            "Bash",
            SessionHook::Command(command_hook("a.sh")),
            None,
            false,
        );
        store.add_session_hook(
            "s1",
            HookEvent::PreToolUse,
            "Bash",
            SessionHook::Command(command_hook("b.sh")),
            None,
            false,
        );
        store.add_session_hook(
            "s1",
            HookEvent::PreToolUse,
            "Bash",
            SessionHook::Command(command_hook("c.sh")),
            Some("/skill"),
            false,
        );
        let hooks = store.get_session_hooks("s1", Some(HookEvent::PreToolUse));
        let matchers = hooks.get(&HookEvent::PreToolUse).unwrap();
        assert_eq!(matchers.len(), 2, "skillRoot distinguishes matchers");
        assert_eq!(matchers[0].hooks.len(), 2);
        assert_eq!(matchers[1].skill_root.as_deref(), Some("/skill"));
    }

    #[test]
    fn session_function_hooks_are_separate_and_removable() {
        let mut store = SessionHooks::new();
        let id = store.add_function_hook(
            "s1",
            HookEvent::Stop,
            "",
            "You MUST call the tool",
            None,
            Some("f-1"),
        );
        assert_eq!(id, "f-1");
        store.add_session_hook(
            "s1",
            HookEvent::Stop,
            "",
            SessionHook::Command(command_hook("a.sh")),
            None,
            false,
        );
        let derived = store.get_session_hooks("s1", None);
        let hooks = &derived[&HookEvent::Stop];
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].hooks.len(), 1, "function hooks are filtered out");

        let functions = store.get_session_function_hooks("s1", None);
        assert_eq!(functions[&HookEvent::Stop][0].hooks[0].id, "f-1");
        assert_eq!(
            store.get_session_function_hooks("s1", None)[&HookEvent::Stop][0].hooks[0].timeout,
            Duration::from_millis(5000)
        );

        store.remove_function_hook("s1", HookEvent::Stop, "f-1");
        assert!(store.get_session_function_hooks("s1", None).is_empty());
        assert!(
            !store.get_session_hooks("s1", None).is_empty(),
            "the command hook survives"
        );
    }

    #[test]
    fn session_hook_identity_ignores_timeout_but_not_shell_or_if() {
        let base = command_hook("a.sh");
        let same = command_hook("a.sh").timeout(Duration::from_secs(42));
        assert!(session_hook_equal(
            &SessionHook::Command(base.clone()),
            &SessionHook::Command(same)
        ));
        let different_shell = HookCommand::shell_command("a.sh", HookShell::PowerShell);
        assert!(!session_hook_equal(
            &SessionHook::Command(base.clone()),
            &SessionHook::Command(different_shell)
        ));
        let different_if = command_hook("a.sh").if_condition("Bash(git *)");
        assert!(!session_hook_equal(
            &SessionHook::Command(base.clone()),
            &SessionHook::Command(different_if)
        ));
        // Function hooks have no stable identity.
        let function = SessionHook::Function(FunctionHook {
            id: "x".into(),
            timeout: Duration::from_millis(1),
            error_message: String::new(),
        });
        assert!(!session_hook_equal(&function, &function));
    }

    #[test]
    fn removing_a_session_hook_drops_empty_matchers_and_events() {
        let mut store = SessionHooks::new();
        let hook = command_hook("a.sh");
        store.add_session_hook(
            "s1",
            HookEvent::PreToolUse,
            "Bash",
            SessionHook::Command(hook.clone()),
            None,
            false,
        );
        store.remove_session_hook("s1", HookEvent::PreToolUse, &SessionHook::Command(hook));
        assert!(store.get_session_hooks("s1", None).is_empty());
        store.clear_session_hooks("s1");
        assert_eq!(store.session_count(), 0);
    }

    #[test]
    fn session_hook_callback_lookup_uses_legacy_empty_matcher_rule() {
        let mut store = SessionHooks::new();
        let hook = command_hook("a.sh");
        store.add_session_hook(
            "s1",
            HookEvent::Stop,
            "Bash",
            SessionHook::Command(hook.clone()),
            None,
            true,
        );
        // Empty matcher matches any matcher entry.
        assert!(
            store
                .get_session_hook_callback(
                    "s1",
                    HookEvent::Stop,
                    "",
                    &SessionHook::Command(hook.clone())
                )
                .is_some()
        );
        assert!(
            store
                .get_session_hook_callback(
                    "s1",
                    HookEvent::Stop,
                    "Read",
                    &SessionHook::Command(hook.clone())
                )
                .is_none()
        );
    }

    #[test]
    fn on_hook_success_removes_only_once_hooks() {
        let mut store = SessionHooks::new();
        let once = command_hook("once.sh");
        let always = command_hook("always.sh");
        store.add_session_hook(
            "s1",
            HookEvent::Stop,
            "",
            SessionHook::Command(once.clone()),
            None,
            true,
        );
        store.add_session_hook(
            "s1",
            HookEvent::Stop,
            "",
            SessionHook::Command(always.clone()),
            None,
            false,
        );
        assert!(store.on_hook_success(
            "s1",
            HookEvent::Stop,
            "",
            &SessionHook::Command(once.clone())
        ));
        assert!(!store.on_hook_success(
            "s1",
            HookEvent::Stop,
            "",
            &SessionHook::Command(always.clone())
        ));
        let remaining = store.get_session_hooks("s1", Some(HookEvent::Stop));
        assert_eq!(remaining[&HookEvent::Stop][0].hooks.len(), 1);
    }

    #[test]
    fn frontmatter_hooks_convert_stop_to_subagent_stop_only_for_agents() {
        let matchers = vec![
            FrontmatterHookMatcher {
                event: HookEvent::Stop,
                matcher: None,
                hooks: vec![command_hook("stop.sh")],
            },
            FrontmatterHookMatcher {
                event: HookEvent::PreToolUse,
                matcher: Some("Bash".into()),
                hooks: vec![command_hook("pre.sh"), command_hook("pre2.sh")],
            },
        ];
        let mut agent_store = SessionHooks::new();
        assert_eq!(
            register_frontmatter_hooks(&mut agent_store, "agent-1", &matchers, true),
            3
        );
        let agent_hooks = agent_store.get_session_hooks("agent-1", None);
        assert!(agent_hooks.contains_key(&HookEvent::SubagentStop));
        assert!(!agent_hooks.contains_key(&HookEvent::Stop));
        assert_eq!(agent_hooks[&HookEvent::PreToolUse][0].hooks.len(), 2);

        let mut skill_store = SessionHooks::new();
        assert_eq!(
            register_frontmatter_hooks(&mut skill_store, "s1", &matchers, false),
            3
        );
        assert!(
            skill_store
                .get_session_hooks("s1", None)
                .contains_key(&HookEvent::Stop)
        );
    }

    #[test]
    fn skill_hooks_carry_skill_root_and_once_flag() {
        let matchers = vec![FrontmatterHookMatcher {
            event: HookEvent::PreToolUse,
            matcher: Some("Bash".into()),
            hooks: vec![command_hook("once.sh").once(), command_hook("always.sh")],
        }];
        let mut store = SessionHooks::new();
        assert_eq!(
            register_skill_hooks(&mut store, "s1", &matchers, Some("/skill/root")),
            2
        );
        let hooks = store.get_session_hooks("s1", Some(HookEvent::PreToolUse));
        let matcher = &hooks[&HookEvent::PreToolUse][0];
        assert_eq!(matcher.skill_root.as_deref(), Some("/skill/root"));
        let entries: Vec<&SessionHookEntry> = {
            // The public view strips entries' `remove_on_success`; read it via
            // the callback lookup with the hook identity.
            let once = command_hook("once.sh").once();
            let always = command_hook("always.sh");
            let once_entry = store
                .get_session_hook_callback(
                    "s1",
                    HookEvent::PreToolUse,
                    "Bash",
                    &SessionHook::Command(once),
                )
                .unwrap();
            let always_entry = store
                .get_session_hook_callback(
                    "s1",
                    HookEvent::PreToolUse,
                    "Bash",
                    &SessionHook::Command(always),
                )
                .unwrap();
            vec![once_entry, always_entry]
        };
        assert!(entries[0].remove_on_success);
        assert!(!entries[1].remove_on_success);
    }

    // --- register_session_hooks: the production entry point ----------------

    #[test]
    fn register_session_hooks_registers_agent_and_skill_frontmatter_for_the_runner() {
        // The `hooks:` documents a skill/agent frontmatter parses to, grouped
        // back into legacy's `(event, matcher)` entries.
        let agent_matchers = frontmatter_matchers(&json!({
            "Stop": [{ "hooks": [{ "type": "command", "command": "agent-stop.sh", "once": true }] }],
            "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "agent-pre.sh" }] }],
        }))
        .unwrap();
        assert_eq!(agent_matchers.len(), 2, "one entry per (event, matcher)");
        let skill_matchers = frontmatter_matchers(&json!({
            "PreToolUse": [{ "matcher": "Read", "hooks": [{ "type": "command", "command": "skill-once.sh", "once": true }] }],
        }))
        .unwrap();
        assert_eq!(skill_matchers.len(), 1);

        let mut store = SessionHooks::new();
        let registration = register_session_hooks(
            &mut store,
            Some(&FrontmatterHookSource::agent("agent-1", &agent_matchers)),
            Some(&FrontmatterHookSource::skill(
                "session-1",
                &skill_matchers,
                Some("/skills/foo"),
            )),
        );
        assert_eq!(registration.registered, 3);
        assert_eq!(registration.already_present, 0);

        // The agent run's hooks are visible to the runner under the agent id,
        // and its `Stop` hook fires as `SubagentStop` (`runAgent.ts:557-575`).
        let mut agent_runner = ProcessHooks::new();
        assert_eq!(store.apply_to("agent-1", &mut agent_runner), 2);
        assert_eq!(agent_runner.commands_for(HookEvent::SubagentStop).len(), 1);
        assert_eq!(
            agent_runner.commands_for(HookEvent::SubagentStop)[0].command_text(),
            "agent-stop.sh"
        );
        assert!(
            agent_runner.commands_for(HookEvent::Stop).is_empty(),
            "agents never register a plain Stop hook"
        );
        assert_eq!(
            agent_runner.commands_for(HookEvent::PreToolUse)[0]
                .matcher
                .as_deref(),
            Some("Bash")
        );
        // Legacy `registerFrontmatterHooks` passes no `onHookSuccess`, so an
        // agent's `once: true` hook is NOT removed after one run (`:56`).
        let agent_stop = agent_matchers
            .iter()
            .find(|entry| entry.event == HookEvent::Stop)
            .expect("the Stop entry parses")
            .hooks[0]
            .clone();
        assert!(
            agent_stop.once,
            "`once: true` must survive parsing; the agent registrar installs no removal callback"
        );
        assert!(
            !store
                .get_session_hook_callback(
                    "agent-1",
                    HookEvent::SubagentStop,
                    "",
                    &SessionHook::Command(agent_stop)
                )
                .unwrap()
                .remove_on_success
        );

        // The skill's hooks stay scoped to the session, keep their skill root
        // and their `once` contract (`registerSkillHooks.ts:35-53`).
        let mut session_runner = ProcessHooks::new();
        assert_eq!(store.apply_to("session-1", &mut session_runner), 1);
        assert_eq!(
            session_runner.commands_for(HookEvent::PreToolUse)[0]
                .matcher
                .as_deref(),
            Some("Read")
        );
        let stored = store.get_session_hooks("session-1", Some(HookEvent::PreToolUse));
        assert_eq!(
            stored[&HookEvent::PreToolUse][0].skill_root.as_deref(),
            Some("/skills/foo")
        );
        let skill_once = skill_matchers[0].hooks[0].clone();
        assert!(skill_once.once);
        assert!(
            store
                .get_session_hook_callback(
                    "session-1",
                    HookEvent::PreToolUse,
                    "Read",
                    &SessionHook::Command(skill_once)
                )
                .unwrap()
                .remove_on_success
        );
    }

    #[test]
    fn registering_the_same_frontmatter_twice_does_not_duplicate_the_session_entries() {
        let matchers = frontmatter_matchers(&json!({
            "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "agent-pre.sh" }] }],
        }))
        .unwrap();

        let mut store = SessionHooks::new();
        let first = register_session_hooks(
            &mut store,
            Some(&FrontmatterHookSource::agent("agent-1", &matchers)),
            None,
        );
        assert_eq!(first.registered, 1);
        assert_eq!(first.already_present, 0);

        let second = register_session_hooks(
            &mut store,
            Some(&FrontmatterHookSource::agent("agent-1", &matchers)),
            None,
        );
        assert_eq!(
            second.registered, 0,
            "the same frontmatter must not register twice"
        );
        assert_eq!(second.already_present, 1);

        // The store kept ONE matcher entry holding ONE hook, not a second copy.
        let stored = store.get_session_hooks("agent-1", Some(HookEvent::PreToolUse));
        assert_eq!(stored[&HookEvent::PreToolUse].len(), 1);
        assert_eq!(stored[&HookEvent::PreToolUse][0].hooks.len(), 1);
        let mut runner = ProcessHooks::new();
        assert_eq!(
            store.apply_to("agent-1", &mut runner),
            1,
            "the runner sees the hook once"
        );

        // A hook the session does not hold yet still registers.
        let mut extended = matchers.clone();
        extended[0]
            .hooks
            .push(command_hook("agent-pre-2.sh").matcher("Bash"));
        let third = register_session_hooks(
            &mut store,
            Some(&FrontmatterHookSource::agent("agent-1", &extended)),
            None,
        );
        assert_eq!(third.registered, 1);
        assert_eq!(third.already_present, 1);
        assert_eq!(
            store.get_session_hooks("agent-1", Some(HookEvent::PreToolUse))[&HookEvent::PreToolUse]
                [0]
            .hooks
            .len(),
            2
        );
    }

    /// Legacy's per-event list is three tiers — settings snapshot, registered
    /// matchers, session store (`src/utils/hooks.ts:1509-1545`) — and this port
    /// holds them as one list with the session tier appended. The boundary
    /// [`ProcessHooks::commands_before_registered`] reports is what lets the
    /// worktree arms run the registered callback between the first two tiers
    /// and the appended one.
    #[test]
    fn apply_to_records_where_the_session_tier_starts() {
        let mut runner =
            ProcessHooks::new().with_command(HookEvent::PreToolUse, command_hook("settings.sh"));
        // No session tier yet: every configured command precedes the callback.
        assert_eq!(runner.commands_before_registered(HookEvent::PreToolUse), 1);
        assert_eq!(runner.commands_before_registered(HookEvent::Stop), 0);

        let mut store = SessionHooks::new();
        store.add_session_hook(
            "s1",
            HookEvent::PreToolUse,
            "",
            SessionHook::Command(command_hook("session.sh")),
            None,
            false,
        );
        assert_eq!(store.apply_to("s1", &mut runner), 1);
        assert_eq!(runner.commands_for(HookEvent::PreToolUse).len(), 2);
        assert_eq!(
            runner.commands_before_registered(HookEvent::PreToolUse),
            1,
            "the settings hook stays ahead of the appended session hook"
        );

        // A settings source merged afterwards joins the pre-registered tier,
        // ahead of the session hook rather than after it.
        let more =
            ProcessHooks::new().with_command(HookEvent::PreToolUse, command_hook("settings-2.sh"));
        runner.extend(&more);
        assert_eq!(runner.commands_before_registered(HookEvent::PreToolUse), 2);
        assert_eq!(
            runner.commands_for(HookEvent::PreToolUse)[1].command_text(),
            "settings-2.sh"
        );
        assert_eq!(
            runner.commands_for(HookEvent::PreToolUse)[2].command_text(),
            "session.sh"
        );

        // Replacing the list forgets the boundary: the caller supplied every
        // command, so none of them is the session tier.
        let mut narrowed = runner.clone();
        narrowed.set_command(HookEvent::PreToolUse, command_hook("only.sh"));
        assert_eq!(
            narrowed.commands_before_registered(HookEvent::PreToolUse),
            1
        );
    }

    #[test]
    fn clearing_the_session_container_removes_the_registered_frontmatter_hooks() {
        let agent_matchers = frontmatter_matchers(&json!({
            "Stop": [{ "hooks": [{ "type": "command", "command": "agent-stop.sh" }] }],
        }))
        .unwrap();
        let skill_matchers = frontmatter_matchers(&json!({
            "SessionStart": [{ "hooks": [{ "type": "command", "command": "skill-start.sh" }] }],
        }))
        .unwrap();

        let agent = FrontmatterHookSource::agent("agent-1", &agent_matchers);
        let skill = FrontmatterHookSource::skill("session-1", &skill_matchers, None);
        let mut store = SessionHooks::new();
        assert_eq!(
            register_session_hooks(&mut store, Some(&agent), Some(&skill)).registered,
            2
        );
        assert!(!store.get_session_hooks("agent-1", None).is_empty());

        // `clearSessionHooks` is the agent-teardown call (`runAgent.ts:816-822`).
        store.clear_session_hooks("agent-1");
        assert!(store.get_session_hooks("agent-1", None).is_empty());
        let mut agent_runner = ProcessHooks::new();
        assert_eq!(store.apply_to("agent-1", &mut agent_runner), 0);
        assert!(agent_runner.configured_events().is_empty());
        // Only that session's hooks go: the skill's session is untouched.
        assert!(!store.get_session_hooks("session-1", None).is_empty());

        // Registration after the clear starts from empty, so the hooks come back.
        let again = register_session_hooks(&mut store, Some(&agent), None);
        assert_eq!(again.registered, 1);
        assert_eq!(again.already_present, 0);
        assert_eq!(store.session_count(), 2);
    }
    /// The process-level store ([`SESSION_HOOKS`], legacy's
    /// `AppState.sessionHooks`) is the container the registrars must write: an
    /// entry registered through [`with_session_hooks`] is still there after the
    /// call returns, a repeat does not duplicate it, and
    /// [`clear_session_hooks_process`] removes it.
    #[test]
    fn the_process_store_keeps_registrations_and_clearing_empties_it() {
        let _guard = lock_session_hooks_store();
        clear_session_hooks_process();

        let matchers = frontmatter_matchers(&json!({
            "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "skill-pre.sh" }] }],
        }))
        .unwrap();
        let skill = FrontmatterHookSource::skill("session-process", &matchers, Some("/skills/foo"));

        let first = with_session_hooks(|store| register_session_hooks(store, None, Some(&skill)));
        assert_eq!(first.registered, 1);
        assert_eq!(first.already_present, 0);

        // Read back in a SEPARATE closure: the entry outlived the registration.
        let stored = with_session_hooks(|store| {
            store.get_session_hooks("session-process", Some(HookEvent::PreToolUse))
        });
        assert_eq!(
            stored[&HookEvent::PreToolUse].len(),
            1,
            "the matcher entry must still be in the store after the write returned"
        );
        assert_eq!(stored[&HookEvent::PreToolUse][0].hooks.len(), 1);
        assert_eq!(
            stored[&HookEvent::PreToolUse][0].skill_root.as_deref(),
            Some("/skills/foo"),
            "the skill root survives the process-level round trip"
        );

        // A second registration of the same block is idempotent on the store.
        let second = with_session_hooks(|store| register_session_hooks(store, None, Some(&skill)));
        assert_eq!(second.registered, 0, "a repeat must not register again");
        assert_eq!(second.already_present, 1);
        assert_eq!(
            with_session_hooks(|store| store
                .get_session_hooks("session-process", Some(HookEvent::PreToolUse))
                [&HookEvent::PreToolUse][0]
                .hooks
                .len()),
            1,
            "the registered hook must not be duplicated"
        );

        clear_session_hooks_process();
        assert!(
            with_session_hooks(|store| store.get_session_hooks("session-process", None).is_empty()),
            "clearing the process store must remove the registered hooks"
        );
        assert_eq!(
            with_session_hooks(|store| store.session_count()),
            0,
            "the cleared store holds no session at all"
        );

        // Registration after the clear starts from empty, so the hook comes back.
        let again = with_session_hooks(|store| register_session_hooks(store, None, Some(&skill)));
        assert_eq!(again.registered, 1);
        assert_eq!(again.already_present, 0);
        clear_session_hooks_process();
    }

    // --- fileChangedWatcher.ts --------------------------------------------

    #[test]
    fn watch_paths_resolve_relative_names_and_dedupe_in_order() {
        let cwd = Path::new("C:\\work");
        let matchers = vec![Some(".envrc|.env".to_owned()), None, Some(" | ".to_owned())];
        let dynamic = vec!["C:\\work\\.env".to_owned(), "C:\\other".to_owned()];
        let paths = resolve_file_watch_paths(&matchers, cwd, &dynamic);
        assert_eq!(
            paths,
            vec![
                "C:\\work\\.envrc".to_owned(),
                "C:\\work\\.env".to_owned(),
                "C:\\other".to_owned()
            ]
        );
    }

    #[test]
    fn watch_paths_restart_only_when_the_sorted_set_changes() {
        let current = vec!["a".to_owned(), "b".to_owned()];
        assert!(!watch_paths_require_restart(
            &current,
            &["b".to_owned(), "a".to_owned()]
        ));
        assert!(watch_paths_require_restart(
            &current,
            &["a".to_owned(), "c".to_owned()]
        ));
        assert!(config_has_env_hooks(false, true));
        assert!(config_has_env_hooks(true, false));
        assert!(!config_has_env_hooks(false, false));
    }

    // --- AsyncHookRegistry.ts ---------------------------------------------

    fn pending(process_id: &str, event: HookEvent) -> PendingAsyncHook {
        PendingAsyncHook {
            process_id: process_id.into(),
            hook_id: "hook-1".into(),
            hook_name: event.as_str().into(),
            hook_event: event.as_str().into(),
            tool_name: Some("Bash".into()),
            plugin_id: None,
            start_time_ms: 0,
            timeout_ms: DEFAULT_ASYNC_HOOK_TIMEOUT_MS,
            command: "a.sh".into(),
            response_attachment_sent: false,
            status: AsyncHookStatus::Running,
            stdout: String::new(),
            stderr: String::new(),
            exit_code: None,
        }
    }

    #[test]
    fn async_registry_registers_and_lists_undelivered_hooks() {
        let mut registry = AsyncHookRegistry::new();
        registry.register(pending("p1", HookEvent::PreToolUse));
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.get_pending()[0].process_id, "p1");
        registry.kill("p1");
        assert_eq!(registry.get_pending()[0].status, AsyncHookStatus::Killed);
        registry.clear();
        assert!(registry.is_empty());
    }

    #[test]
    fn async_registry_check_parses_the_first_sync_json_line() {
        let mut registry = AsyncHookRegistry::new();
        registry.register(pending("p1", HookEvent::PreToolUse));
        registry.complete(
            "p1",
            AsyncHookStatus::Completed,
            "log line\n{\"async\":true}\n{\"decision\":\"approve\"}\n{\"second\":1}\n",
            "",
            Some(0),
        );
        let check = registry.check_for_responses();
        assert_eq!(check.responses.len(), 1);
        assert_eq!(check.responses[0].response, json!({"decision":"approve"}));
        assert_eq!(check.responses[0].exit_code, Some(0));
        assert!(!check.session_start_completed);
        assert!(registry.is_empty(), "a delivered hook is removed");

        // A non-object JSON line is skipped (legacy's `'async' in parsed` throws
        // inside the try/catch), so the response stays `{}`.
        registry.register(pending("p2", HookEvent::PreToolUse));
        registry.complete("p2", AsyncHookStatus::Completed, "[1,2]\n", "", Some(0));
        let check = registry.check_for_responses();
        assert_eq!(check.responses[0].response, json!({}));
    }

    #[test]
    fn async_registry_check_removes_killed_and_stdoutless_hooks() {
        let mut registry = AsyncHookRegistry::new();
        registry.register(pending("killed", HookEvent::PreToolUse));
        registry.kill("killed");
        registry.register(pending("empty", HookEvent::PreToolUse));
        registry.complete("empty", AsyncHookStatus::Completed, "   \n", "", Some(0));
        registry.register(pending("running", HookEvent::PreToolUse));
        let check = registry.check_for_responses();
        assert!(check.responses.is_empty());
        assert_eq!(registry.len(), 1, "the running hook stays pending");
        assert_eq!(registry.get_pending()[0].process_id, "running");
    }

    #[test]
    fn async_registry_session_start_response_sets_the_cache_flag() {
        let mut registry = AsyncHookRegistry::new();
        registry.register(pending("p1", HookEvent::SessionStart));
        registry.complete(
            "p1",
            AsyncHookStatus::Completed,
            "{\"ok\":true}\n",
            "",
            Some(0),
        );
        let check = registry.check_for_responses();
        assert!(check.session_start_completed);
        assert_eq!(check.responses.len(), 1);
    }

    #[test]
    fn async_registry_finalize_reports_completed_and_cancels_the_rest() {
        let mut registry = AsyncHookRegistry::new();
        registry.register(pending("done", HookEvent::PreToolUse));
        registry.complete("done", AsyncHookStatus::Completed, "x", "", Some(0));
        registry.register(pending("running", HookEvent::PreToolUse));
        let responses = registry.finalize_pending();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0].exit_code, Some(0));
        assert_eq!(
            responses[1].exit_code,
            Some(1),
            "cancelled uses exit code 1"
        );
        assert!(registry.is_empty());
    }

    #[test]
    fn async_registry_removes_only_delivered_hooks() {
        let mut registry = AsyncHookRegistry::new();
        registry.register(pending("p1", HookEvent::PreToolUse));
        registry.remove_delivered(&["p1".to_owned()]);
        assert_eq!(registry.len(), 1, "an undelivered hook is kept");
    }

    // --- postSamplingHooks.ts / skillImprovement gate ----------------------

    struct RecordingPostHook {
        error: Option<String>,
        runs: Arc<Mutex<usize>>,
    }

    impl PostSamplingHook for RecordingPostHook {
        fn run(&self, _context: &PostSamplingContext) -> Result<(), String> {
            *self.runs.lock().unwrap() += 1;
            match &self.error {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            }
        }
    }

    #[test]
    fn post_sampling_hooks_run_in_order_and_isolate_errors() {
        let runs = Arc::new(Mutex::new(0));
        let mut hooks = PostSamplingHooks::new();
        hooks.register(Arc::new(RecordingPostHook {
            error: None,
            runs: Arc::clone(&runs),
        }));
        hooks.register(Arc::new(RecordingPostHook {
            error: Some("boom".into()),
            runs: Arc::clone(&runs),
        }));
        assert_eq!(hooks.len(), 2);
        let context = PostSamplingContext {
            messages: Vec::new(),
            system_prompt: "sys".into(),
            user_context: BTreeMap::new(),
            system_context: BTreeMap::new(),
            query_source: Some("repl_main_thread".into()),
        };
        let errors = hooks.execute(&context);
        assert_eq!(
            *runs.lock().unwrap(),
            2,
            "the failure does not stop the run"
        );
        assert_eq!(errors, vec!["boom"]);
        hooks.clear();
        assert!(hooks.is_empty());
    }

    #[test]
    fn header_env_interpolation_matches_the_legacy_regex() {
        let mut allowed = std::collections::BTreeSet::new();
        // Non-ASCII text survives; the old byte-wise cast turned every
        // multi-byte character into two mojibake chars.
        assert_eq!(expand_env_vars("héllo", &allowed), "héllo");
        // Not well-formed env names, so the regex never matches and the text
        // stays literal (they are NOT substituted with an empty string).
        assert_eq!(expand_env_vars("${lower}", &allowed), "${lower}");
        assert_eq!(expand_env_vars("$lower", &allowed), "$lower");
        assert_eq!(expand_env_vars("${}", &allowed), "${}");
        assert_eq!(expand_env_vars("${1BAD}", &allowed), "${1BAD}");
        assert_eq!(expand_env_vars("$1BAD", &allowed), "$1BAD");
        assert_eq!(expand_env_vars("cost is $", &allowed), "cost is $");
        // Well-formed but not allowlisted → empty string.
        assert_eq!(expand_env_vars("a ${NOT_SET} b", &allowed), "a  b");
        // Allowlisted and unset → empty string (`process.env[name] ?? ''`).
        allowed.insert("CLAUDE_TEST_HEADER_TOKEN".to_owned());
        assert_eq!(
            expand_env_vars("Bearer $CLAUDE_TEST_HEADER_TOKEN", &allowed),
            "Bearer "
        );
        assert_eq!(
            expand_env_vars("${CLAUDE_TEST_HEADER_TOKEN}x", &allowed),
            "x"
        );
    }

    #[test]
    fn progress_tracker_emits_only_when_the_output_changes() {
        let mut tracker = HookProgressTracker::new();
        assert!(
            tracker
                .poll("id", "Stop", "PreToolUse", "", "booting")
                .is_some()
        );
        assert!(
            tracker
                .poll("id", "Stop", "PreToolUse", "", "booting")
                .is_none()
        );
        let changed = tracker
            .poll("id", "Stop", "PreToolUse", "done", "booting")
            .unwrap();
        assert_eq!(changed.kind(), "progress");
        match changed {
            HookExecutionEvent::Progress { stdout, output, .. } => {
                assert_eq!(stdout, "done");
                assert_eq!(output, "donebooting");
            }
            other => panic!("expected a progress frame, got {other:?}"),
        }
    }

    #[test]
    fn skill_improvement_needs_the_build_flag_and_the_remote_gate() {
        // feature('SKILL_IMPROVEMENT') measures FALSE in this restore
        // (.tmp-vim-probe/feature-all-gates.json:73), so no remote value can
        // register the hook.
        assert!(!skill_improvement_enabled(false, true));
        assert!(!skill_improvement_enabled(false, false));
        assert!(!skill_improvement_enabled(true, false));
        assert!(skill_improvement_enabled(true, true));
    }

    fn hook_permission(
        behavior: PermissionBehavior,
        updated_input: Option<Value>,
    ) -> HookPermissionResult {
        HookPermissionResult {
            behavior,
            updated_input,
            message: None,
        }
    }
    /// `HookRunResult::permission_result` is the bridge the permission
    /// composition consumes: legacy's `hookPermissionResult`
    /// (`toolExecution.ts:921`) is the aggregate's decision, its
    /// `permissionDecisionReason` and its `updatedInput`.
    #[test]
    fn permission_result_reports_the_aggregate_hook_decision() {
        let none = HookRunResult::default();
        assert_eq!(none.permission_result(), None);

        let passthrough = HookRunResult {
            permission_behavior: Some(PermissionBehavior::Passthrough),
            ..HookRunResult::default()
        };
        assert_eq!(passthrough.permission_result(), None);

        let deny = HookRunResult {
            permission_behavior: Some(PermissionBehavior::Deny),
            permission_decision_reason: Some("no writes".to_owned()),
            updated_input: Some(json!({"file_path": "safe.rs"})),
            ..HookRunResult::default()
        };
        assert_eq!(
            deny.permission_result(),
            Some(HookPermissionResult {
                behavior: PermissionBehavior::Deny,
                updated_input: Some(json!({"file_path": "safe.rs"})),
                message: Some("no writes".to_owned()),
            })
        );

        let ask = HookRunResult {
            permission_behavior: Some(PermissionBehavior::Ask),
            ..HookRunResult::default()
        };
        assert_eq!(
            ask.permission_result(),
            Some(hook_permission(PermissionBehavior::Ask, None))
        );
    }

    #[test]
    fn resolve_hook_permission_allow_wins_only_after_guards() {
        let input = json!({"command": "ls"});
        let updated = json!({"command": "ls -la"});
        let allow = hook_permission(PermissionBehavior::Allow, None);

        // No guard, no rule: the hook allow is the decision.
        let plan = resolve_hook_permission_decision(Some(&allow), &input, false, false, || None);
        assert_eq!(
            plan.decision,
            HookPermissionDecision::Decided(allow.clone())
        );
        assert_eq!(plan.input, input);

        // A required interaction without updatedInput is not satisfied.
        let plan = resolve_hook_permission_decision(Some(&allow), &input, true, false, || None);
        assert_eq!(plan.decision, HookPermissionDecision::CanUseTool(None));
        assert_eq!(plan.input, input);

        // `requireCanUseTool` always defers, carrying the hook's input.
        let updated_allow = hook_permission(PermissionBehavior::Allow, Some(updated.clone()));
        let plan =
            resolve_hook_permission_decision(Some(&updated_allow), &input, false, true, || None);
        assert_eq!(plan.decision, HookPermissionDecision::CanUseTool(None));
        assert_eq!(plan.input, updated);

        // updatedInput satisfies an interactive tool and becomes the input.
        let plan =
            resolve_hook_permission_decision(Some(&updated_allow), &input, true, false, || None);
        assert_eq!(
            plan.decision,
            HookPermissionDecision::Decided(updated_allow.clone())
        );
        assert_eq!(plan.input, updated);
    }

    #[test]
    fn resolve_hook_permission_allow_honours_deny_and_ask_rules() {
        let input = json!({"command": "rm -rf build"});
        let updated = json!({"command": "rm -rf build/"});
        let allow = hook_permission(PermissionBehavior::Allow, Some(updated.clone()));

        // Deny rule overrides the hook approval.
        let plan = resolve_hook_permission_decision(Some(&allow), &input, false, false, || {
            Some(HookRuleVerdict::Deny {
                message: "Permission to use Bash has been denied.".into(),
            })
        });
        assert_eq!(
            plan.decision,
            HookPermissionDecision::Decided(HookPermissionResult {
                behavior: PermissionBehavior::Deny,
                updated_input: None,
                message: Some("Permission to use Bash has been denied.".into()),
            })
        );
        assert_eq!(plan.input, updated);

        // Ask rule: the dialog is required despite the hook approval.
        let plan = resolve_hook_permission_decision(Some(&allow), &input, false, false, || {
            Some(HookRuleVerdict::Ask {
                message: "Bash requires approval".into(),
            })
        });
        assert_eq!(plan.decision, HookPermissionDecision::CanUseTool(None));
        assert_eq!(plan.input, updated);

        // The rule check runs only after the interaction guard passes: an
        // interactive tool whose hook supplied no updatedInput returns earlier.
        let no_input_allow = hook_permission(PermissionBehavior::Allow, None);
        let mut checked = false;
        let plan =
            resolve_hook_permission_decision(Some(&no_input_allow), &input, true, false, || {
                checked = true;
                Some(HookRuleVerdict::Deny {
                    message: "denied".into(),
                })
            });
        assert!(!checked);
        assert_eq!(plan.decision, HookPermissionDecision::CanUseTool(None));
    }

    #[test]
    fn resolve_hook_permission_deny_ignores_updated_input_and_ask_forces_prompt() {
        let input = json!({"command": "ls"});
        let updated = json!({"command": "rm"});

        let deny = hook_permission(PermissionBehavior::Deny, Some(updated.clone()));
        let mut checked = false;
        let plan = resolve_hook_permission_decision(Some(&deny), &input, false, false, || {
            checked = true;
            None
        });
        assert_eq!(plan.decision, HookPermissionDecision::Decided(deny));
        assert_eq!(plan.input, input);
        assert!(!checked);

        // Ask carries the hook result as `forceDecision` and its updatedInput.
        let ask = hook_permission(PermissionBehavior::Ask, Some(updated.clone()));
        let plan = resolve_hook_permission_decision(Some(&ask), &input, false, false, || None);
        assert_eq!(plan.decision, HookPermissionDecision::CanUseTool(Some(ask)));
        assert_eq!(plan.input, updated);

        // Ask without updatedInput keeps the original input.
        let ask = hook_permission(PermissionBehavior::Ask, None);
        let plan = resolve_hook_permission_decision(Some(&ask), &input, false, false, || None);
        assert_eq!(plan.decision, HookPermissionDecision::CanUseTool(Some(ask)));
        assert_eq!(plan.input, input);
    }

    #[test]
    fn resolve_hook_permission_no_hook_falls_through_to_can_use_tool() {
        let input = json!({"command": "ls"});
        let mut checked = false;
        let plan = resolve_hook_permission_decision(None, &input, true, true, || {
            checked = true;
            None
        });
        assert_eq!(plan.decision, HookPermissionDecision::CanUseTool(None));
        assert_eq!(plan.input, input);
        assert!(!checked);

        // Passthrough is not a hook verdict; it also falls through.
        let pass = hook_permission(PermissionBehavior::Passthrough, Some(json!({"x": 1})));
        let plan = resolve_hook_permission_decision(Some(&pass), &input, false, false, || None);
        assert_eq!(plan.decision, HookPermissionDecision::CanUseTool(None));
        assert_eq!(plan.input, input);
    }

    #[test]
    fn hook_env_secret_name_detection_covers_providers_and_actions_inputs() {
        for secret in [
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "DEEPSEEK_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_ACCESS_KEY_ID",
            "GH_TOKEN",
            "HUGGING_FACE_HUB_TOKEN",
            "NPM_TOKEN",
            "AZURE_CLIENT_SECRET",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "SSH_SIGNING_KEY",
            "INPUT_OPENAI_API_KEY",
            "INPUT_AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(is_hook_secret_env_name(secret), "{secret} must be scrubbed");
        }
        for public in [
            "PATH",
            "HOME",
            "USERPROFILE",
            "CLAUDE_PROJECT_DIR",
            "CLAUDE_ENV_FILE",
            "TOKENIZERS_PARALLELISM",
            "MAX_TOKENS",
            "GIT_AUTHOR_NAME",
        ] {
            assert!(
                !is_hook_secret_env_name(public),
                "{public} is not a credential"
            );
        }
    }

    #[test]
    fn command_hooks_do_not_inherit_credential_environment_variables() {
        if !cfg!(windows) {
            return;
        }
        let _env = crate::test_support::process_env_guard();
        let fixtures = [
            ("ANTHROPIC_API_KEY", "fixture-anthropic"),
            ("OPENROUTER_API_KEY", "fixture-openrouter"),
            ("AWS_SECRET_ACCESS_KEY", "fixture-aws"),
            ("GH_TOKEN", "fixture-github"),
            ("INPUT_OPENAI_API_KEY", "fixture-actions-input"),
            ("TOKENIZERS_PARALLELISM", "false"),
        ];
        let previous: Vec<_> = fixtures
            .iter()
            .map(|(name, _)| (*name, std::env::var_os(name)))
            .collect();
        // SAFETY: the shared process-environment lock serialises this mutation.
        for (name, value) in fixtures {
            unsafe { std::env::set_var(name, value) };
        }
        let hooks = ProcessHooks::new().with_command(
            HookEvent::PreToolUse,
            HookCommand::new(
                "cmd",
                [
                    "/c".to_owned(),
                    "if defined ANTHROPIC_API_KEY (echo LEAK-ANTHROPIC) \
                     else if defined OPENROUTER_API_KEY (echo LEAK-OPENROUTER) \
                     else if defined AWS_SECRET_ACCESS_KEY (echo LEAK-AWS) \
                     else if defined GH_TOKEN (echo LEAK-GITHUB) \
                     else if defined INPUT_OPENAI_API_KEY (echo LEAK-INPUT) \
                     else if not defined TOKENIZERS_PARALLELISM (echo MISSING-PUBLIC) \
                     else (echo CLEAN)"
                        .to_owned(),
                ],
            )
            .timeout(Duration::from_secs(30)),
        );
        let result = hooks.run_result(
            HookEvent::PreToolUse,
            &json!({"tool_name": "Bash", "tool_input": {}}),
            &HookContext {
                cancelled: &AtomicBool::new(false),
                timeout: NO_CALLER_BUDGET,
            },
        );
        // SAFETY: same lock as above, and the guard restores process state.
        for (name, value) in previous {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        let result = result.expect("the hook itself succeeds");
        assert_eq!(
            result.stdout.as_deref().unwrap_or_default().trim(),
            "CLEAN",
            "the child must not see any inherited credential, but public env stays visible"
        );
    }

    #[test]
    fn cancelled_hook_terminates_its_descendant_process_tree() {
        if !cfg!(windows) {
            return;
        }
        let directory = crate::test_support::tempdir();
        let pid_file = directory.path().join("child.pid");
        let quoted = pid_file.to_string_lossy().replace('\'', "''");
        let script = format!(
            "$p = Start-Process -FilePath powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 60' -PassThru -WindowStyle Hidden; \
             $p.Id | Set-Content -LiteralPath '{quoted}'; \
             Wait-Process -Id $p.Id"
        );
        let hooks = ProcessHooks::new().with_command(
            HookEvent::PreToolUse,
            HookCommand::new(
                "powershell",
                [
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-Command".to_owned(),
                    script,
                ],
            )
            .timeout(Duration::from_secs(60)),
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&cancelled);
        let handle = thread::spawn(move || {
            hooks.run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &HookContext {
                    cancelled: &cancel,
                    timeout: NO_CALLER_BUDGET,
                },
            )
        });

        let mut child_pid = None;
        for _ in 0..1500 {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                child_pid = Some(pid);
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        cancelled.store(true, Ordering::Release);
        let error = handle
            .join()
            .expect("hook thread")
            .expect_err("the cancelled hook reports an error");
        assert_eq!(hook_error_kind(&error), Some(HookErrorKind::Cancelled));
        let child_pid = child_pid.expect("the fixture hook records its child PID");
        let mut gone = false;
        for _ in 0..150 {
            if !crate::lifecycle::windows_process::presence(child_pid).unwrap_or(true) {
                gone = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            gone,
            "descendant process {child_pid} survived hook cancellation"
        );
    }

    #[test]
    fn hook_output_over_limit_fails_for_stdout_and_stderr() {
        if !cfg!(windows) {
            return;
        }
        for (stream, writer) in [
            ("stdout", "[Console]::Out.Write"),
            ("stderr", "[Console]::Error.Write"),
        ] {
            let script = format!("{writer}(('x' * {}))", MAX_HOOK_STREAM_OUTPUT_BYTES + 4096);
            let command = HookCommand::new(
                "powershell",
                [
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-Command".to_owned(),
                    script,
                ],
            )
            .timeout(Duration::from_secs(30));
            let error = ProcessHooks::new()
                .with_command(HookEvent::PreToolUse, command)
                .run_result(
                    HookEvent::PreToolUse,
                    &json!({"tool_name": "Bash", "tool_input": {}}),
                    &HookContext {
                        cancelled: &AtomicBool::new(false),
                        timeout: NO_CALLER_BUDGET,
                    },
                )
                .expect_err("an overflowing hook must fail instead of buffering forever");
            assert_eq!(hook_error_kind(&error), Some(HookErrorKind::Failed));
            let message = error.to_string();
            assert!(message.contains(stream), "{stream}: {message}");
            assert!(message.contains("output limit"), "{stream}: {message}");
        }
    }

    #[test]
    fn bounded_reader_still_parses_a_first_line_decision_and_plain_output() {
        if !cfg!(windows) {
            return;
        }
        let context = HookContext {
            cancelled: &AtomicBool::new(false),
            timeout: NO_CALLER_BUDGET,
        };
        let powershell = |script: &str| {
            HookCommand::new(
                "powershell",
                [
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-Command".to_owned(),
                    script.to_owned(),
                ],
            )
            .timeout(Duration::from_secs(30))
        };
        let decision = ProcessHooks::new()
            .with_command(
                HookEvent::PreToolUse,
                powershell(r#"[Console]::Out.WriteLine('{"decision":"approve"}')"#),
            )
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &context,
            )
            .expect("a first-line decision must pass through the bounded reader");
        assert_eq!(decision.outcome, HookRunOutcome::Success);
        assert_eq!(
            decision.permission_behavior,
            Some(PermissionBehavior::Allow)
        );

        let plain = ProcessHooks::new()
            .with_command(
                HookEvent::PreToolUse,
                powershell("[Console]::Out.WriteLine('plain-output')"),
            )
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &context,
            )
            .expect("plain stdout must pass through the bounded reader");
        assert_eq!(plain.outcome, HookRunOutcome::Success);
        assert_eq!(plain.output.as_deref().map(str::trim), Some("plain-output"));
    }

    #[test]
    fn overflowing_hook_terminates_its_descendant_process_tree() {
        if !cfg!(windows) {
            return;
        }
        let directory = crate::test_support::tempdir();
        let pid_file = directory.path().join("overflow-child.pid");
        let quoted = pid_file.to_string_lossy().replace('\'', "''");
        let script = format!(
            "$p = Start-Process -FilePath powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 60' -PassThru -WindowStyle Hidden; \
             $p.Id | Set-Content -LiteralPath '{quoted}'; \
             Start-Sleep -Milliseconds 200; \
             [Console]::Out.Write(('x' * {})); \
             Start-Sleep -Seconds 30",
            MAX_HOOK_STREAM_OUTPUT_BYTES + 4096
        );
        let error = ProcessHooks::new()
            .with_command(
                HookEvent::PreToolUse,
                HookCommand::new(
                    "powershell",
                    [
                        "-NoProfile".to_owned(),
                        "-NonInteractive".to_owned(),
                        "-Command".to_owned(),
                        script,
                    ],
                )
                .timeout(Duration::from_secs(30)),
            )
            .run_result(
                HookEvent::PreToolUse,
                &json!({"tool_name": "Bash", "tool_input": {}}),
                &HookContext {
                    cancelled: &AtomicBool::new(false),
                    timeout: NO_CALLER_BUDGET,
                },
            )
            .expect_err("output overflow must terminate the hook");
        assert_eq!(hook_error_kind(&error), Some(HookErrorKind::Failed));
        assert!(error.to_string().contains("output limit"), "{error:#}");
        let child_pid = std::fs::read_to_string(&pid_file)
            .expect("the fixture hook records its child PID")
            .trim()
            .parse::<u32>()
            .expect("fixture PID is numeric");
        let mut gone = false;
        for _ in 0..150 {
            if !crate::lifecycle::windows_process::presence(child_pid).unwrap_or(true) {
                gone = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            gone,
            "descendant process {child_pid} survived output-overflow cleanup"
        );
    }
}
