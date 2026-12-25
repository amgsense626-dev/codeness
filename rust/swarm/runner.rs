//! In-process teammate runtime and task state: the *registration and lifecycle*
//! half of `src/utils/swarm/spawnInProcess.ts` (294), plus the mailbox/format
//! helpers of `src/utils/swarm/inProcessRunner.ts` (1,441).
//!
//! ## What is ported here, and what is not
//!
//! **Migration status** — The APIs below are ported from the TypeScript
//! implementation. This lane is parked pending product wiring.
//!
//! * [`TeammateRuntime`] / [`RunnerIdentity`] / [`RunnerConfig`] /
//!   [`RunnerResult`] — the task state `createTaskStateBase` +
//!   `InProcessTeammateTaskState` produce;
//! * [`spawn_in_process_teammate`] (`spawnInProcessTeammate`, `:104-216`) and
//!   [`TeammateRuntime::spawn_in_process`];
//! * [`TeammateRuntime::register_out_of_process`]
//!   (`registerOutOfProcessTeammateTask`, `spawnMultiAgent.ts:760-834`) — the
//!   background-task entry a tmux / iTerm2 teammate gets;
//! * [`kill_in_process_teammate`] (`killInProcessTeammate`, `:227-328`) and the
//!   process-global task registry (`registerTask`/`getTask`/
//!   `evictTerminalTask`/`updateTaskState`);
//! * [`AbortHandle`] controllers, [`append_capped_message`], the
//!   idle-notification and teammate-message builders (`teammateMailbox.ts`),
//!   shutdown detection, and
//!   [`TeammateContextGuard`] (the AsyncLocalStorage stand-in).
//!
//! **The turn loop** — [`run_in_process_teammate`] /
//! [`start_in_process_teammate`] are `runInProcessTeammate` /
//! `startInProcessTeammate` (`inProcessRunner.ts:883-1552`): the initial
//! `<teammate-message>` wrapper, the per-prompt work abort, the mailbox poll
//! that keeps an idle teammate alive, shutdown-request prioritisation, idle
//! notifications and the completed/failed terminal bookkeeping.
//!
//! The subsystems the loop calls are each owned by another lane and are
//! injected, not faked: `runAgent()` (`tools/AgentTool/runAgent.ts`) through
//! [`TurnExecutor`], and the team task list (`utils/tasks.ts`) through
//! [`TurnLoopOptions::claim_next_task`]. A missing seam is a hard error.
//!
//! System-prompt assembly (`constants/prompts.ts`, `:923-970`), auto-compaction
//! (`compactConversation`, `:1071-1126`), the progress tracker
//! (`tasks/LocalAgentTask`) and Perfetto unregister are **not** modelled: they
//! belong to the prompts/runtime lanes, and the loop's state transitions do not
//! depend on them.
//!
//! ## No AsyncLocalStorage
//!
//! Legacy isolates identity with `runWithTeammateContext()` /
//! `runWithAgentContext()`. This tree has no per-frame storage, so the identity is
//! passed explicitly on [`RunnerConfig`] and the process-global in
//! [`super::teammate::set_in_process_teammate_context`] stands in for the
//! "one teammate per turn" case. [`TeammateContextGuard`] sets it and clears it on
//! drop, which is the same scoping `runWithTeammateContext` gives its callback.

use super::permission_bridge::parse_typed_message;
use super::spawn::SpawnError;
use super::state::{Clock, MailboxEntry, SwarmStore, iso_from_millis, now_millis, wall_clock};
use super::teammate::{DynamicTeamContext, TeammateContext};
use super::{ERROR_MESSAGE_USER_ABORT, Json, Object, TEAM_LEAD_NAME, TEAMMATE_MESSAGE_TAG};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

// ---------------------------------------------------------------------------
// identity + configuration — inProcessRunner.ts:471-514, spawnInProcess.ts:56-90
// ---------------------------------------------------------------------------

/// `TeammateIdentity` (`src/tasks/InProcessTeammateTask/types.ts:15-22`), the
/// plain-data twin of `TeammateContext` that lives in the task state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunnerIdentity {
    /// `agentId` — `name@team`.
    pub agent_id: String,
    pub agent_name: String,
    pub team_name: String,
    /// `color?: string` — legacy's optional, so `None` rather than `""`: the
    /// worker badge is built only when a colour exists
    /// (`inProcessRunner.ts:234-236`).
    pub color: Option<String>,
    pub plan_mode_required: bool,
    pub parent_session_id: String,
}

impl RunnerIdentity {
    /// The `TeammateContext` shape the mailbox and permission paths take.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_context(&self) -> TeammateContext {
        TeammateContext {
            agent_id: self.agent_id.clone(),
            agent_name: self.agent_name.clone(),
            team_name: self.team_name.clone(),
            color: self.color.clone().unwrap_or_default(),
            plan_mode_required: self.plan_mode_required,
            parent_session_id: self.parent_session_id.clone(),
        }
    }
}

/// `systemPromptMode?: 'default' | 'replace' | 'append'`
/// (`inProcessRunner.ts:491`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SystemPromptMode {
    /// Compose the base prompt + the teammate addendum (+ the agent's own prompt).
    #[default]
    Default,
    /// Use `system_prompt` alone (`:925-926`).
    Replace,
    /// Base + addendum, then `system_prompt` last (`:965-967`).
    Append,
}

impl SystemPromptMode {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or("default") {
            "replace" => Self::Replace,
            "append" => Self::Append,
            _ => Self::Default,
        }
    }
}

/// `InProcessRunnerConfig` (`inProcessRunner.ts:471-502`).
///
/// `agentDefinition?: CustomAgentDefinition` is narrowed to `agent_tools` (the
/// only field the loop reads: `:982` `agentDefinition?.tools` and `:1000`
/// `agentDefinition?.model`) plus [`RunnerConfig::agent_prompt`]/[`RunnerConfig::agent_memory`]
/// for `:941-962`. The rest of a definition belongs to the agents lane.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RunnerConfig {
    pub identity: RunnerIdentity,
    /// `taskId` — the key in the task registry.
    pub task_id: String,
    pub prompt: String,
    pub description: Option<String>,
    pub model: Option<String>,
    /// `agentDefinition?.tools` (`:982`). `None` is legacy's "no definition",
    /// which yields the `['*']` tool list.
    pub agent_tools: Option<Vec<String>>,
    /// `agentDefinition.getSystemPrompt()` result (`:941-945`).
    pub agent_prompt: Option<String>,
    /// `agentDefinition.memory` (`:948`) — drives the
    /// `tengu_agent_memory_loaded` analytics event, and `agentType` the
    /// `USER_TYPE === 'ant'` branch of it.
    pub agent_memory: Option<String>,
    pub agent_type: Option<String>,
    /// `agentDefinition.model` (`:1000`) — the fallback a caller uses when
    /// `model` is absent.
    pub agent_model: Option<String>,
    /// `teammateContext` — the AsyncLocalStorage payload.
    pub teammate_context: TeammateContext,
    /// `abortController` (lifecycle: kills the whole teammate).
    pub abort: AbortHandle,
    /// `allowedTools` (`:493`).
    pub allowed_tools: Option<Vec<String>>,
    /// `allowPermissionPrompts` (`:496`); legacy default `true` at `:1194`.
    pub allow_permission_prompts: Option<bool>,
    pub system_prompt: Option<String>,
    pub system_prompt_mode: Option<SystemPromptMode>,
    /// `invokingRequestId` (`:501`) — for `tengu_api_*` lineage.
    pub invoking_request_id: Option<String>,
}

/// `InProcessRunnerResult` (`inProcessRunner.ts:507-514`). `messages` is the
/// accumulated transcript, so it is the JSON form of each message this tree can
/// already represent.
#[derive(Clone, Debug, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RunnerResult {
    pub success: bool,
    pub error: Option<String>,
    pub messages: Vec<Json>,
}

// ---------------------------------------------------------------------------
// inProcessRunner.ts — the prompt loop (`runInProcessTeammate`, :883-1534)
// ---------------------------------------------------------------------------

/// `PERMISSION_POLL_INTERVAL_MS` (`inProcessRunner.ts:114`) and the loop's own
/// `POLL_INTERVAL_MS` (`:697`) — the only cadence the prompt loop has.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TURN_POLL_INTERVAL_MS: u64 = 500;

/// `runAgent()` (`src/tools/AgentTool/runAgent.ts`) as the prompt loop consumes
/// it: one prompt in, the turn's messages out, `Err` for legacy's `catch`
/// (`inProcessRunner.ts:1465-1533`).
///
/// The real tool loop lives in `subagent_runner.rs`; injecting it keeps the
/// message pump, the two abort scopes and the terminal bookkeeping testable
/// without a model.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait TurnExecutor {
    fn run_turn(&mut self, request: &TurnRequest<'_>) -> Result<Vec<Json>, String>;
}

/// The per-turn arguments of `runAgent({...})` (`inProcessRunner.ts:1175-1203`)
/// the loop owns.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TurnRequest<'a> {
    pub identity: &'a RunnerIdentity,
    /// `currentPrompt` — the XML-wrapped teammate message, or a raw user prompt.
    pub prompt: &'a str,
    /// `forkContextMessages` — the accumulated transcript before this prompt
    /// (`:1128-1131`).
    pub context_messages: &'a [Json],
    /// `currentWorkAbortController` — Escape stops this turn, not the teammate
    /// (`:1053-1056`).
    pub work_abort: &'a AbortHandle,
    /// `abortController` — the lifecycle controller, which kills the teammate.
    pub lifecycle_abort: &'a AbortHandle,
    pub model: Option<&'a str>,
    pub agent_tools: Option<&'a [String]>,
    pub allowed_tools: Option<&'a [String]>,
    /// `canShowPermissionPrompts: allowPermissionPrompts ?? true` (`:1194`).
    pub can_show_permission_prompts: bool,
    pub agent_type: Option<&'a str>,
    /// The task's current `permissionMode` (`:1144-1154`).
    pub permission_mode: &'a str,
    pub invoking_request_id: Option<&'a str>,
}

/// The two knobs legacy hard-codes: the 500 ms poll and
/// `tryClaimNextTask(taskListId, agentName)` (`:624-657`, `:854-861`). Both are
/// injected so a test runs the pump without sleeping and observes the claims.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TurnLoopOptions {
    pub poll_interval: Duration,
    pub claim_next_task: Option<Box<dyn FnMut(&str, &str) -> Option<String> + Send>>,
}

impl Default for TurnLoopOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(TURN_POLL_INTERVAL_MS),
            claim_next_task: None,
        }
    }
}

// ---------------------------------------------------------------------------
// abort controllers — src/utils/abortController.ts as the runner uses it
// ---------------------------------------------------------------------------

/// An `AbortController` + `signal.aborted`. The runner needs three per
/// teammate: the lifecycle controller (spawn), `currentWorkAbortController`
/// (one per prompt, so Escape stops a turn and not the teammate, `:1056`), and
/// the shutdown flag the kill path sets.
#[derive(Clone, Debug, Default)]
pub struct AbortHandle {
    aborted: Arc<AtomicBool>,
}

impl PartialEq for AbortHandle {
    /// Identity, not value: two handles are equal only when they drive the *same*
    /// flag. Comparing the booleans instead would make a fresh handle of a
    /// respawned teammate `==` the original one, so a [`RunnerConfig`] diff would
    /// report two different teammates as the same config.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.aborted, &other.aborted)
    }
}

impl Eq for AbortHandle {}

impl AbortHandle {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    /// `signal.aborted`.
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    /// `abort()`. Idempotent, like the DOM one (`{ once: true }` listeners).
    pub fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
    }
}

/// `registerCleanup` (`src/utils/cleanupRegistry.ts`) as the single unregister
/// closure `spawnInProcess.ts:183-188` stores on the task, and
/// `onIdleCallbacks` (`:1867`/`InProcessTeammateTaskState`) as a shared list the
/// kill path drains.
#[derive(Clone, Default)]
struct IdleCallbacks {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    items: Arc<Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>>,
}

impl IdleCallbacks {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn push(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.items.lock() {
            guard.push(callback);
        }
    }

    /// Legacy `task.onIdleCallbacks?.forEach(cb => cb())` followed by
    /// `onIdleCallbacks: []`. Drained first so a callback cannot re-enter itself.
    fn fire_and_clear(&self) {
        let pending = self
            .items
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default();
        for callback in pending {
            // A panicking waiter must not prevent other waiters or the SDK
            // termination event from being delivered after a terminal claim.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback()));
        }
    }
}

// ---------------------------------------------------------------------------
// task ids and the task registry — Task.ts:78-125, task/framework.ts
// ---------------------------------------------------------------------------

/// `TASK_ID_ALPHABET` (`Task.ts:96`) — digits + lowercase, so ids survive
/// case-insensitive comparison.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const TASK_ID_ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

/// `TASK_ID_PREFIXES` (`Task.ts:79-87`) with `getTaskIdPrefix`'s `?? 'x'`
/// fallback (`:90-92`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn task_id_prefix(task_type: &str) -> &'static str {
    match task_type {
        "local_bash" => "b",
        "local_agent" => "a",
        "remote_agent" => "r",
        "in_process_teammate" => "t",
        "local_workflow" => "w",
        "monitor_mcp" => "m",
        "dream" => "d",
        _ => "x",
    }
}

/// `generateTaskId(type)` (`Task.ts:98-106`): prefix + 8 characters taken from
/// 8 random bytes modulo the alphabet length.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn generate_task_id(task_type: &str, bytes: &[u8; 8]) -> String {
    let mut id = String::with_capacity(9);
    id.push_str(task_id_prefix(task_type));
    for byte in bytes {
        id.push(TASK_ID_ALPHABET[(*byte as usize) % TASK_ID_ALPHABET.len()] as char);
    }
    id
}

/// The `randomBytes(8)` of `Task.ts:100`. Falls back to a clock-derived value if
/// the OS RNG is unavailable — an id collision is not worth aborting a spawn.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn random_task_bytes() -> [u8; 8] {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = now_millis().wrapping_mul(1_000_000) ^ (std::process::id() as u64) << 17;
        bytes.copy_from_slice(&nanos.to_le_bytes());
    }
    bytes
}

/// `TaskStatus` (`src/Task.ts`) restricted to the values the teammate states
/// take: `pending` from `createTaskStateBase` (`:117`), then `running`,
/// `completed`, `failed`, `killed`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskStatus {
    #[default]
    Pending,
    Running,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Completed,
    Failed,
    Killed,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TaskStatus {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }

    /// A terminal task must not be flipped by a late runner.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Killed)
    }
}

/// `InProcessTeammateTaskState` (`types.ts:24-72`) plus the `TaskStateBase`
/// fields (`Task.ts:45-57`). Runtime-only members are represented where legacy
/// keeps them: `abortController`/`currentWorkAbortController` as [`AbortHandle`]s,
/// `onIdleCallbacks` as [`IdleCallbacks`], `unregisterCleanup` as a closure.
///
/// `messages` is the *capped UI mirror* (`appendCappedMessage`, `types.ts:88-101`),
/// not the full transcript — the full one is the runner's local `allMessages`.
#[derive(Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeammateRuntime {
    // TaskStateBase
    pub task_id: String,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub task_type: &'static str,
    pub status: TaskStatus,
    pub description: String,
    pub tool_use_id: Option<String>,
    pub start_time: u64,
    pub end_time: Option<u64>,
    pub total_paused_ms: u64,
    pub output_file: String,
    pub output_offset: u64,
    pub notified: bool,
    // in_process_teammate
    pub identity: RunnerIdentity,
    pub prompt: String,
    pub model: Option<String>,
    pub error: Option<String>,
    pub progress: Option<Json>,
    pub messages: Vec<Json>,
    pub in_progress_tool_use_ids: Vec<String>,
    pub pending_user_messages: Vec<String>,
    /// `spinnerVerb` / `pastTenseVerb` (`spawnInProcess.ts:171-172`).
    /// `sample()` over the constants module, which is not this lane's; the
    /// caller injects both and this type only stores them.
    pub spinner_verb: Option<String>,
    pub past_tense_verb: Option<String>,
    pub awaiting_plan_approval: bool,
    pub permission_mode: String,
    pub is_idle: bool,
    pub shutdown_requested: bool,
    pub last_reported_tool_count: u64,
    pub last_reported_token_count: u64,
    pub abort: AbortHandle,
    /// `currentWorkAbortController` — set fresh per prompt (`:1056-1063`).
    pub work_abort: AbortHandle,
    idle_callbacks: IdleCallbacks,
    unregister_cleanup: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
    /// The `registerCleanup` handle's own abort half
    /// (`spawnInProcess.ts:183-187`: the cleanup aborts the teammate).
    cleanup_abort: AbortHandle,
    /// What the teammate's abort listener would do, recorded as data.
    ///
    /// `registerOutOfProcessTeammateTask` ends with
    /// `abortController.signal.addEventListener('abort', () => { if
    /// (isPaneBackend(backendType)) void
    /// getBackendByType(backendType).killPane(paneId, !insideTmux) })`
    /// (`spawnMultiAgent.ts:825-833`). This tree's [`AbortHandle`] is a plain
    /// flag with no listener list, and running a pane command from here would
    /// break the lane's "stub the spawn, assert what would run" rule, so the
    /// intent is stored for the caller that owns the real controller wiring.
    /// `None` for an in-process teammate, whose abort is handled by
    /// `killInProcessTeammate`.
    pub pane_kill_intent: Option<PaneKillOnAbort>,
}

impl std::fmt::Debug for TeammateRuntime {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("TeammateRuntime")
            .field("task_id", &self.task_id)
            .field("status", &self.status)
            .field("identity", &self.identity)
            .field("is_idle", &self.is_idle)
            .field("messages", &self.messages.len())
            .finish()
    }
}

impl PartialEq for TeammateRuntime {
    fn eq(&self, other: &Self) -> bool {
        self.task_id == other.task_id
            && self.status == other.status
            && self.identity == other.identity
            && self.is_idle == other.is_idle
            && self.messages == other.messages
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TeammateRuntime {
    /// `createTeammateContext` (`teammateContext.ts`) as the plain record the
    /// runner installs around a turn.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn context(&self) -> TeammateContext {
        RunnerIdentity {
            ..self.identity.clone()
        }
        .to_context()
    }

    /// `registerTask`'s observable half: the task is in the registry under its id.
    pub fn registered(&self) -> bool {
        registry_lock().contains_key(&self.task_id)
    }

    /// `updateTaskState` for this runtime's own field set: `onIdleCallbacks`
    /// registration (`:1867`'s leader-side wait) and the cleanup unregister.
    pub fn register_idle_callback(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        self.idle_callbacks.push(callback);
    }

    /// `teammateTask.unregisterCleanup?.()` (`spawnInProcess.ts:259`,
    /// `inProcessRunner.ts:1434`, `:1485`).
    pub fn unregister_cleanup(&self) {
        let handle = self
            .unregister_cleanup
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(handle) = handle {
            handle();
        }
    }
}

fn task_registry() -> &'static Mutex<BTreeMap<String, TeammateRuntime>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<String, TeammateRuntime>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Lock the registry, recovering from a poisoned guard.
///
/// The map is a set of independent task records. A panic while one record was
/// being updated leaves no partially-written key behind (`BTreeMap` operations
/// are not observable mid-update), so recovering the guard is strictly better
/// than the old `if let Ok` / `.ok()`, which silently dropped a spawn (the
/// teammate ran but was untracked) or made `get_task` report "missing".
fn registry_lock() -> std::sync::MutexGuard<'static, BTreeMap<String, TeammateRuntime>> {
    task_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `registerTask` (`src/utils/task/framework.ts`): insert under `task.id`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn register_task(runtime: TeammateRuntime) {
    registry_lock().insert(runtime.task_id.clone(), runtime);
}

/// Remove a task whose owner never completed registration successfully.
///
/// This is deliberately narrower than [`evict_terminal_task`]: it is for a
/// caller that has just created the record and knows it owns the failed spawn,
/// not for a consumer observing terminal state.
pub(crate) fn unregister_task(task_id: &str) -> bool {
    registry_lock().remove(task_id).is_some()
}

/// `getTask(taskId)`; `None` for an unknown id.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_task(task_id: &str) -> Option<TeammateRuntime> {
    registry_lock().get(task_id).cloned()
}

/// Every registered teammate task, in id order. Used by the leader-side waiters
/// and by tests.
pub fn list_teammate_tasks() -> Vec<TeammateRuntime> {
    registry_lock().values().cloned().collect()
}

/// `updateTaskState` (`inProcessRunner.ts:519-541`) against the registry:
///
/// * unknown id, or a task whose `type` is not `in_process_teammate` -> no-op
///   (`:526-528`);
/// * an updater that changes nothing -> no-op (legacy's `updated === task`
///   identity check, `:530-532`; here the caller says so by returning `false`);
/// * otherwise the record is replaced.
///
/// Returns whether the updater ran, which is what the guards in the runner need.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn update_task_state<F>(task_id: &str, updater: F) -> bool
where
    F: FnOnce(&mut TeammateRuntime) -> bool,
{
    let mut tasks = registry_lock();
    let Some(task) = tasks.get_mut(task_id) else {
        return false;
    };
    if task.task_type != "in_process_teammate" {
        return false;
    }
    let changed = updater(task);
    // Legacy returns `prev` untouched when the updater produced the same object;
    // `evictTerminalTask`/`appendCappedMessage` rely on the no-op being a no-op.
    changed
}

/// `findInProcessTeammateTaskId` (`src/utils/inProcessTeammateHelpers.ts:33`–`:46`):
/// the first registered task whose type is `in_process_teammate` and whose
/// `identity.agentName` matches. Agent names are unique per team, so the first
/// match is the only match; ids are visited in `BTreeMap` order rather than
/// legacy's insertion order, the one difference the registry's shape forces.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn find_in_process_teammate_task_id(agent_name: &str) -> Option<String> {
    list_teammate_tasks()
        .into_iter()
        .find(|task| {
            task.task_type == "in_process_teammate" && task.identity.agent_name == agent_name
        })
        .map(|task| task.task_id)
}

/// `setAwaitingPlanApproval` (`src/utils/inProcessTeammateHelpers.ts:55`–`:64`).
///
/// Legacy spreads the task into a new object, so the updater always replaces
/// the record and reports `true`; the `false` return is reserved for a task id
/// the registry does not hold (or holds under another type), matching
/// `updateTaskState`'s guard (`:526`–`:528`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_awaiting_plan_approval(task_id: &str, awaiting: bool) -> bool {
    update_task_state(task_id, |task| {
        task.awaiting_plan_approval = awaiting;
        true
    })
}

/// `handlePlanApprovalResponse` (`src/utils/inProcessTeammateHelpers.ts:77`–`:83`):
/// a response always clears the flag. The response payload itself is unused
/// there (`_response`) and is not threaded here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn handle_plan_approval_response(task_id: &str) -> bool {
    set_awaiting_plan_approval(task_id, false)
}

/// `evictTerminalTask` (`src/utils/task/framework.ts`): drop the record so the
/// pill stops showing it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn evict_terminal_task(task_id: &str) -> bool {
    evict_terminal_task_for(task_id, None)
}

fn evict_terminal_task_for(task_id: &str, owner: Option<&AbortHandle>) -> bool {
    let mut tasks = registry_lock();
    if tasks.get(task_id).is_some_and(|task| {
        task.status.is_terminal() && owner.is_none_or(|abort| abort == &task.abort)
    }) {
        return tasks.remove(task_id).is_some();
    }
    false
}

/// Everything the registry holds, for a lane that needs to reset between cases.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_task_registry() {
    registry_lock().clear();
}

/// `appendCappedMessage` (`types.ts:93-101`): always a new vec; at the cap, keep
/// the last `CAP-1` and append.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn append_capped_message(messages: &[Json], message: Json) -> Vec<Json> {
    let cap = super::state::TEAMMATE_MESSAGES_UI_CAP;
    if messages.is_empty() {
        return vec![message];
    }
    if messages.len() >= cap {
        let mut next = messages[messages.len() - (cap - 1)..].to_vec();
        next.push(message);
        return next;
    }
    let mut next = messages.to_vec();
    next.push(message);
    next
}

// ---------------------------------------------------------------------------
// spawnInProcess.ts
// ---------------------------------------------------------------------------

/// `InProcessSpawnConfig` (`spawnInProcess.ts:59-72`), minus `name`/`teamName`
/// which the caller already has as the resolved `agentId`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct InProcessSpawnConfig {
    pub name: String,
    pub team_name: String,
    pub prompt: String,
    pub color: Option<String>,
    pub plan_mode_required: bool,
    pub model: Option<String>,
    /// `spinnerVerbs` / `turnCompletionVerbs` (`:171-172`), injected: the
    /// constants module is not part of this lane.
    pub spinner_verbs: Vec<String>,
    pub past_tense_verbs: Vec<String>,
    /// The RNG source for `generateTaskId` and `sample()`; tests inject a fixed
    /// one so a task id is assertable.
    pub random: Option<Vec<u8>>,
}

/// `spawnInProcessTeammate` (`spawnInProcess.ts:104-216`). Registers the task in
/// the process-global registry (legacy's `AppState.tasks`) and returns the
/// runtime, which is what [`RunnerConfig`] is assembled from.
///
/// `parent_session_id` is legacy's `getSessionId()` (`:125`); `tool_use_id` is
/// `context.toolUseId` (`:52-54`, `:162`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn spawn_in_process_teammate(
    config: &InProcessSpawnConfig,
    parent_session_id: &str,
    tool_use_id: Option<&str>,
) -> Result<TeammateRuntime, SpawnError> {
    let agent_id = super::state::format_agent_id(&config.name, &config.team_name);
    let task_id = match config.random.as_deref() {
        Some(bytes) if bytes.len() >= 8 => {
            let mut fixed = [0u8; 8];
            fixed.copy_from_slice(&bytes[..8]);
            generate_task_id("in_process_teammate", &fixed)
        }
        _ => generate_task_id("in_process_teammate", &random_task_bytes()),
    };

    // The whole body is inside legacy's try (`:119-215`); a panic-free Rust port
    // has no throw site here, so the failure branch is kept for the one case the
    // source can actually hit — a name that makes the id ambiguous is rejected by
    // the caller's sanitizer, so an empty id means "spawn config was wrong".
    if config.name.is_empty() || config.team_name.is_empty() {
        return Err(SpawnError("Failed to spawn in-process teammate".to_owned()));
    }

    let identity = RunnerIdentity {
        agent_id: agent_id.clone(),
        agent_name: config.name.clone(),
        team_name: config.team_name.clone(),
        color: config.color.clone().filter(|color| !color.is_empty()),
        plan_mode_required: config.plan_mode_required,
        parent_session_id: parent_session_id.to_owned(),
    };

    // `description = `${name}: ${prompt.substring(0, 50)}${prompt.length > 50 ? '...' : ''}``
    // (`:155`). `substring` is by UTF-16 unit; see `js_substring`.
    let description = format!("{}: {}", config.name, truncate_js(&config.prompt, 50))
        + if chars_utf16_len(&config.prompt) > 50 {
            "..."
        } else {
            ""
        };

    let abort = AbortHandle::new();
    // `createAbortController()` linked to nothing: a teammate survives the
    // leader's query interruption (`:120-122`).
    let cleanup_abort = abort.clone();
    let unregister_cleanup: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> =
        Arc::new(Mutex::new(Some(Arc::new(move || {
            // `registerCleanup(async () => { ...; abortController.abort() })`
            // (`:183-187`).
            cleanup_abort.abort();
        }))));

    let runtime = TeammateRuntime {
        // `createTaskStateBase` (`Task.ts:108-125`) — `status` starts `pending`
        // and is immediately overridden below, exactly as the spread order does.
        task_id: task_id.clone(),
        task_type: "in_process_teammate",
        status: TaskStatus::Running, // `:165`
        description,
        tool_use_id: tool_use_id.map(str::to_owned),
        start_time: now_millis(),
        end_time: None,
        total_paused_ms: 0,
        output_file: task_output_path(&task_id),
        output_offset: 0,
        notified: false,
        identity,
        prompt: config.prompt.clone(),
        model: config.model.clone(),
        error: None,
        progress: None,
        messages: Vec::new(), // `:179` "Initialize to empty array so getDisplayedMessages works"
        in_progress_tool_use_ids: Vec::new(),
        pending_user_messages: Vec::new(),
        spinner_verb: sample(&config.spinner_verbs, config.random.as_deref(), 0),
        past_tense_verb: sample(&config.past_tense_verbs, config.random.as_deref(), 1),
        awaiting_plan_approval: false, // `:170`
        // `permissionMode: planModeRequired ? 'plan' : 'default'` (`:173`)
        permission_mode: if config.plan_mode_required {
            "plan".to_owned()
        } else {
            "default".to_owned()
        },
        is_idle: false,               // `:174`
        shutdown_requested: false,    // `:175`
        last_reported_tool_count: 0,  // `:176`
        last_reported_token_count: 0, // `:177`
        abort: abort.clone(),
        work_abort: AbortHandle::new(),
        idle_callbacks: IdleCallbacks::default(),
        unregister_cleanup,
        cleanup_abort: abort,
        // `spawnInProcessTeammate` has no pane-kill listener: an in-process
        // teammate is stopped by `killInProcessTeammate` (`:227-328`).
        pane_kill_intent: None,
    };

    register_task(runtime.clone());
    Ok(runtime)
}

/// What a teammate's abort listener would do, recorded instead of run
/// (`spawnMultiAgent.ts:825-833`). See
/// [`TeammateRuntime::pane_kill_intent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneKillOnAbort {
    /// `backendType` — the backend that created the pane.
    pub backend_type: String,
    /// `paneId`.
    pub pane_id: String,
    /// `!insideTmux` — legacy's `use_external_session` argument.
    pub use_external_session: bool,
}

impl TeammateRuntime {
    /// `registerOutOfProcessTeammateTask` (`spawnMultiAgent.ts:760-834`): the
    /// background-task entry a tmux / iTerm2 teammate gets, so it shows in the
    /// tasks pill like an in-process one.
    ///
    /// Same `createTaskStateBase` + `generateTaskId('in_process_teammate')` shape
    /// as [`spawn_in_process_teammate`], and deliberately three differences,
    /// each straight from the source:
    ///
    /// * **no `model`** — the literal at `:791-817` never sets it (the pane
    ///   process got `--model` on its command line instead), so
    ///   `RunnerResult`/UI reads `None` here where an in-process teammate has
    ///   `Some`.
    /// * **no `spinnerVerb`/`pastTenseVerb`** — `sample()` is only in
    ///   `spawnInProcessTeammate:171-172`.
    /// * **no `registerCleanup`** — only the in-process path registers one
    ///   (`spawnInProcess.ts:183-188`), so [`TeammateRuntime::unregister_cleanup`]
    ///   is a no-op for these.
    ///
    /// Its abort listener (`:825-833`) is recorded as
    /// [`PaneKillOnAbort`] guarded by `isPaneBackend(backendType)` (`:828`),
    /// which is what keeps this lane from running `tmux kill-pane` in a test.
    ///
    /// `toolUseId` is not passed: legacy reads `context.toolUseId`
    /// (`:485`, `:699`) and this lane's [`super::spawn::SpawnContext`] does not
    /// carry it yet. The caller that wires the tool use can set the field.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn register_out_of_process(
        teammate_id: &str,
        sanitized_name: &str,
        team_name: &str,
        teammate_color: &str,
        prompt: &str,
        plan_mode_required: bool,
        pane_id: &str,
        inside_tmux: bool,
        backend_type: &str,
        parent_session_id: &str,
    ) -> Self {
        let task_id = generate_task_id("in_process_teammate", &random_task_bytes());
        let identity = RunnerIdentity {
            agent_id: teammate_id.to_owned(),
            agent_name: sanitized_name.to_owned(),
            team_name: team_name.to_owned(),
            color: Some(teammate_color.to_owned()).filter(|color| !color.is_empty()),
            plan_mode_required,
            parent_session_id: parent_session_id.to_owned(),
        };
        // `description = `${sanitizedName}: ${prompt.substring(0, 50)}${prompt.length > 50 ? '...' : ''}`` (`:787`).
        let description = format!("{}: {}", sanitized_name, truncate_js(prompt, 50))
            + if chars_utf16_len(prompt) > 50 {
                "..."
            } else {
                ""
            };
        let abort = AbortHandle::new();
        let runtime = TeammateRuntime {
            task_id: task_id.clone(),
            task_type: "in_process_teammate",
            status: TaskStatus::Running, // `:799`
            description,
            tool_use_id: None,
            start_time: now_millis(),
            end_time: None,
            total_paused_ms: 0,
            output_file: task_output_path(&task_id),
            output_offset: 0,
            notified: false,
            identity,
            prompt: prompt.to_owned(),
            // `:791-817` sets none of these four; the spread of
            // `createTaskStateBase` does not either.
            model: None,
            error: None,
            progress: None,
            spinner_verb: None,
            past_tense_verb: None,
            messages: Vec::new(),
            in_progress_tool_use_ids: Vec::new(),
            pending_user_messages: Vec::new(),
            awaiting_plan_approval: false, // `:810`
            // `permissionMode: plan_mode_required ? 'plan' : 'default'` (`:811`).
            permission_mode: if plan_mode_required {
                "plan".to_owned()
            } else {
                "default".to_owned()
            },
            is_idle: false,               // `:812`
            shutdown_requested: false,    // `:813`
            last_reported_tool_count: 0,  // `:814`
            last_reported_token_count: 0, // `:815`
            abort: abort.clone(),
            work_abort: AbortHandle::new(),
            idle_callbacks: IdleCallbacks::default(),
            // `unregisterCleanup` is never assigned on this path.
            unregister_cleanup: Arc::new(Mutex::new(None)),
            cleanup_abort: abort,
            pane_kill_intent: super::state::is_pane_backend(backend_type).then(|| {
                PaneKillOnAbort {
                    backend_type: backend_type.to_owned(),
                    pane_id: pane_id.to_owned(),
                    use_external_session: !inside_tmux,
                }
            }),
        };
        // `registerTask(taskState, setAppState)` (`:819`).
        register_task(runtime.clone());
        runtime
    }

    /// [`spawn_in_process_teammate`] reached as an associated function, which is
    /// the shape the spawn handler calls it in. `config`'s `name`/`team_name`
    /// are the already-resolved sanitized name and team; legacy's
    /// `setAppState` half is this lane's process-global registry, so no store is
    /// threaded through here.
    pub fn spawn_in_process(
        name: &str,
        team_name: &str,
        prompt: &str,
        color: Option<&str>,
        plan_mode_required: bool,
        model: Option<&str>,
        parent_session_id: &str,
        tool_use_id: Option<&str>,
    ) -> Result<Self, SpawnError> {
        let config = InProcessSpawnConfig {
            name: name.to_owned(),
            team_name: team_name.to_owned(),
            prompt: prompt.to_owned(),
            color: color.map(str::to_owned),
            plan_mode_required,
            model: model.map(str::to_owned),
            ..InProcessSpawnConfig::default()
        };
        spawn_in_process_teammate(&config, parent_session_id, tool_use_id)
    }
}

/// `getTaskOutputPath(id)` (`src/utils/task/diskOutput.ts`) narrowed to what the
/// teammate state stores: the path string under the swarm home, so the shape is
/// assertable without touching the disk. `framework.rs` in the session lane owns
/// the real writer; this lane only records the field.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn task_output_path(task_id: &str) -> String {
    let dir = super::state::task_output_dir_override().unwrap_or_else(|| "tasks".to_owned());
    format!("{dir}/{task_id}.output")
}

/// `lodash sample()` over an injected slice and RNG bytes (`:171-172`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn sample(items: &[String], random: Option<&[u8]>, offset: usize) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let byte = match random {
        Some(bytes) => bytes.get(offset % bytes.len().max(1)).copied().unwrap_or(0),
        None => random_task_bytes()[offset % 8],
    };
    Some(items[(byte as usize) % items.len()].clone())
}

impl TeammateRuntime {
    fn running_for(&self, owner: Option<&AbortHandle>) -> bool {
        self.task_type == "in_process_teammate"
            && self.status == TaskStatus::Running
            && owner.is_none_or(|abort| abort == &self.abort)
    }
}

impl RunnerConfig {
    /// A slow turn may return after a kill, eviction or reuse of its id.
    /// The lifecycle controller identifies the original registration.
    fn update_running_task<T>(&self, update: impl FnOnce(&mut TeammateRuntime) -> T) -> Option<T> {
        let mut tasks = registry_lock();
        let task = tasks.get_mut(&self.task_id)?;
        task.running_for(Some(&self.abort)).then(|| update(task))
    }
}

/// Only the caller that moves a live registration to a terminal state owns
/// its SDK event. Keep the killed row for the stopped display window and
/// remove other terminal rows in the same critical section as the claim.
fn claim_running_task(
    task_id: &str,
    owner: Option<&AbortHandle>,
    status: TaskStatus,
    error: Option<&str>,
) -> Option<TeammateRuntime> {
    let mut tasks = registry_lock();
    let task = tasks.get_mut(task_id)?;
    if !task.running_for(owner) {
        return None;
    }
    if status == TaskStatus::Killed {
        task.abort.abort();
    }
    if let Some(error) = error {
        task.error = Some(error.to_owned());
        task.is_idle = true;
    }
    task.status = status;
    task.notified = true;
    task.end_time = Some(now_millis());
    task.messages = task.messages.last().cloned().into_iter().collect();
    task.pending_user_messages.clear();
    task.in_progress_tool_use_ids.clear();
    task.work_abort = AbortHandle::new();
    let finished = if status == TaskStatus::Killed {
        task.clone()
    } else {
        tasks.remove(task_id)?
    };
    drop(tasks);

    // Waiters may synchronously query or update the registry.
    finished.unregister_cleanup();
    finished.idle_callbacks.fire_and_clear();
    Some(finished)
}

/// `killInProcessTeammate` (`spawnInProcess.ts:227-328`).
///
/// Returns `false` (and changes nothing) when the task is missing, is not an
/// in-process teammate, or is not `running` (`:238-247`). On a kill: aborts,
/// unregisters cleanup, drains idle callbacks, drops the `teamContext.teammates`
/// entry, stamps the terminal state, removes the member from the team file, and
/// reports the SDK bookend + eviction the source schedules.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn kill_in_process_teammate(
    task_id: &str,
    store: Option<&SwarmStore>,
    teammates: Option<&mut super::spawn::TeamContextState>,
    emit: &mut dyn FnMut(SdkTaskTerminated),
) -> bool {
    let Some(previous) = claim_running_task(task_id, None, TaskStatus::Killed, None) else {
        return false;
    };

    // `delete prev.teamContext.teammates[agentId]` (`:268-275`).
    if let Some(teammates) = teammates {
        teammates.teammates.remove(&previous.identity.agent_id);
    }

    // `removeMemberByAgentId(teamName, agentId)` (`:302-304`).
    if let Some(store) = store {
        let _ = store
            .remove_member_by_agent_id(&previous.identity.team_name, &previous.identity.agent_id);
    }

    // `void evictTaskOutput(taskId)` (`:307`) — the writer owns the file; this is
    // the observable record of the intent.
    emit(SdkTaskTerminated {
        task_id: task_id.to_owned(),
        status: "stopped".to_owned(),
        tool_use_id: previous.tool_use_id.clone(),
        // `summary: description` (`:312-315`) — note this is the *task*
        // description (`name: prompt…`), unlike the runner's own `agentId`.
        summary: Some(previous.description.clone()),
        evict_after_ms: Some(super::state::STOPPED_DISPLAY_MS),
    });
    // `setTimeout(evictTerminalTask.bind(null, taskId, setAppState),
    // STOPPED_DISPLAY_MS)` (`:316-319`): deferred, so the record survives the
    // "stopped" display window and is then removed. A detached timer matches
    // legacy's handle and does not require a consumer to notice the field.
    let evict_id = previous.task_id;
    let owner = previous.abort;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(
            super::state::STOPPED_DISPLAY_MS,
        ));
        evict_terminal_task_for(&evict_id, Some(&owner));
    });
    true
}

/// `emitTaskTerminatedSdk(taskId, status, {toolUseId, summary})`
/// (`src/utils/sdkEventQueue.ts`), as data: the SDK lane turns it into the
/// `task_notification` event. `evict_after_ms` is `None` when the runner closes
/// the bookend without a deferred eviction (`spawnInProcess.ts:316-319` is the
/// only site that schedules one).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SdkTaskTerminated {
    pub task_id: String,
    pub status: String,
    pub tool_use_id: Option<String>,
    pub summary: Option<String>,
    pub evict_after_ms: Option<u64>,
}

// ---------------------------------------------------------------------------
// teammateMailbox.ts — idle notification + XML formatting
// ---------------------------------------------------------------------------

/// `createIdleNotification(agentId, options)`
/// (`src/utils/teammateMailbox.ts:410-430`). Key order is the literal's:
/// `type, from, timestamp, idleReason, summary, completedTaskId,
/// completedStatus, failureReason`; an `undefined` field is dropped by
/// `JSON.stringify`, which is what [`Object::set_some`] models.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_idle_notification(
    agent_id: &str,
    idle_reason: Option<&str>,
    summary: Option<&str>,
    completed_task_id: Option<&str>,
    completed_status: Option<&str>,
    failure_reason: Option<&str>,
) -> Json {
    create_idle_notification_at(
        &wall_clock(),
        agent_id,
        idle_reason,
        summary,
        completed_task_id,
        completed_status,
        failure_reason,
    )
}

/// The clock-injected form. `timestamp` is the one field of this payload that is
/// not a pure function of the arguments, so the seam is a millisecond clock
/// rather than a whole `SwarmStore`: a test pins the instant and can then
/// compare the serialised object byte-for-byte, which is the only way to pin
/// legacy's *literal key order* (`teammateMailbox.ts`'s object-literal shape).
/// Leaving the clock to the wall clock here would make that assertion
/// order-sensitive by one millisecond.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_idle_notification_at(
    clock: &Clock,
    agent_id: &str,
    idle_reason: Option<&str>,
    summary: Option<&str>,
    completed_task_id: Option<&str>,
    completed_status: Option<&str>,
    failure_reason: Option<&str>,
) -> Json {
    Object::new()
        .set("type", "idle_notification")
        .set("from", agent_id)
        .set("timestamp", iso_from_millis(clock()))
        .set_some("idleReason", idle_reason)
        .set_some("summary", summary)
        .set_some("completedTaskId", completed_task_id)
        .set_some("completedStatus", completed_status)
        .set_some("failureReason", failure_reason)
        .finish()
}

/// `sendMessageToLeader(from, text, color, teamName)`
/// (`inProcessRunner.ts:547-563`): a plain [`MailboxEntry`] to `team-lead`'s
/// inbox. `read` is added by the store, matching legacy's `{...message, read:false}`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn send_message_to_leader(
    store: &SwarmStore,
    from: &str,
    text: &str,
    color: Option<&str>,
    team_name: &str,
) -> bool {
    send_message_to_leader_at(&wall_clock(), store, from, text, color, team_name)
}

/// The clock-injected form: the entry's `timestamp` is the only field that is
/// not a function of the arguments.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn send_message_to_leader_at(
    clock: &Clock,
    store: &SwarmStore,
    from: &str,
    text: &str,
    color: Option<&str>,
    team_name: &str,
) -> bool {
    let entry = MailboxEntry {
        from: from.to_owned(),
        text: text.to_owned(),
        timestamp: iso_from_millis(clock()),
        read: false,
        color: color.filter(|value| !value.is_empty()).map(str::to_owned),
        summary: None,
    };
    store
        .write_to_mailbox(TEAM_LEAD_NAME, &entry, team_name)
        .is_ok()
}

/// `sendIdleNotification(agentName, agentColor, teamName, options)`
/// (`inProcessRunner.ts:569-589`). The payload is `jsonStringify(notification)`
/// — compact, not pretty — and the sender is `agentName`, not `agentId`
/// (`:567`'s comment: consistency with process-based teammates).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn send_idle_notification(
    store: &SwarmStore,
    agent_name: &str,
    agent_color: Option<&str>,
    team_name: &str,
    idle_reason: Option<&str>,
    summary: Option<&str>,
    completed_task_id: Option<&str>,
    completed_status: Option<&str>,
    failure_reason: Option<&str>,
) -> bool {
    send_idle_notification_at(
        &wall_clock(),
        store,
        agent_name,
        agent_color,
        team_name,
        idle_reason,
        summary,
        completed_task_id,
        completed_status,
        failure_reason,
    )
}

/// The clock-injected form, so a test can pin both the payload `timestamp` and
/// the enclosing mailbox entry `timestamp` from one instant.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn send_idle_notification_at(
    clock: &Clock,
    store: &SwarmStore,
    agent_name: &str,
    agent_color: Option<&str>,
    team_name: &str,
    idle_reason: Option<&str>,
    summary: Option<&str>,
    completed_task_id: Option<&str>,
    completed_status: Option<&str>,
    failure_reason: Option<&str>,
) -> bool {
    let notification = create_idle_notification_at(
        clock,
        agent_name,
        idle_reason,
        summary,
        completed_task_id,
        completed_status,
        failure_reason,
    );
    send_message_to_leader_at(
        clock,
        store,
        agent_name,
        &notification.to_string_indent(0),
        agent_color,
        team_name,
    )
}

/// `formatAsTeammateMessage(from, content, color?, summary?)`
/// (`inProcessRunner.ts:457-466`). Attribute order and the two newlines are
/// model-facing text, so they are byte-exact; `teammateMailbox.ts:386` builds the
/// same tag for the mailbox-read path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_as_teammate_message(
    from: &str,
    content: &str,
    color: Option<&str>,
    summary: Option<&str>,
) -> String {
    let color_attr = match color {
        Some(color) if !color.is_empty() => format!(" color=\"{color}\""),
        _ => String::new(),
    };
    let summary_attr = match summary {
        Some(summary) if !summary.is_empty() => format!(" summary=\"{summary}\""),
        _ => String::new(),
    };
    format!(
        "<{TEAMMATE_MESSAGE_TAG} teammate_id=\"{from}\"{color_attr}{summary_attr}>\n{content}\n</{TEAMMATE_MESSAGE_TAG}>"
    )
}

/// `isShutdownRequest(text)` (`teammateMailbox.ts:868-880`): unvalidated, so any
/// object with the matching `type` passes and the caller reads `from`/`requestId`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_shutdown_request(text: &str) -> Option<Json> {
    parse_typed_message(text, "shutdown_request")
}

/// `waitForNextPromptOrShutdown`'s return (`inProcessRunner.ts:662-677`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum WaitOutcome {
    ShutdownRequest {
        from: String,
        original_message: String,
    },
    NewMessage {
        message: String,
        from: String,
        color: Option<String>,
        summary: Option<String>,
    },
    Aborted,
}

/// `runInProcessTeammate` (`inProcessRunner.ts:883-1534`): the prompt loop.
///
/// One turn runs through `executor`, then the loop sends an idle notification
/// and polls the teammate's mailbox for the next prompt or a shutdown request.
/// It exits on the lifecycle abort (success), on a shutdown request the model
/// answers through the task state, or on an executor error (failure). The
/// per-turn work abort only ends the current turn.
///
/// `emit` is `emitTaskTerminatedSdk` (`src/utils/sdkEventQueue.ts`), invoked
/// once with the terminal `completed`/`failed` status exactly as the source's
/// two `catch`/success tails do.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_in_process_teammate(
    store: &SwarmStore,
    config: &RunnerConfig,
    executor: &mut dyn TurnExecutor,
    options: &mut TurnLoopOptions,
    emit: &mut dyn FnMut(SdkTaskTerminated),
) -> RunnerResult {
    let identity = &config.identity;
    let task_id = config.task_id.as_str();
    let lifecycle = &config.abort;

    let mut all_messages: Vec<Json> = Vec::new();
    let mut current_prompt = format_as_teammate_message(
        TEAM_LEAD_NAME,
        &config.prompt,
        None,
        config.description.as_deref(),
    );

    let mut should_exit = false;
    while !lifecycle.is_aborted() && !should_exit {
        // `createAbortController()` per turn (`:1056-1063`): Escape stops the
        // turn; the lifecycle controller stops the teammate.
        let work_abort = AbortHandle::new();
        let Some(permission_mode) = config.update_running_task(|task| {
            if all_messages.is_empty() {
                task.messages =
                    append_capped_message(&task.messages, Json::String(current_prompt.clone()));
            }
            task.work_abort = work_abort.clone();
            task.is_idle = false;
            task.permission_mode.clone()
        }) else {
            break;
        };

        // Claim the initial task only after verifying this runner still owns it.
        if all_messages.is_empty()
            && let Some(claim) = options.claim_next_task.as_mut()
        {
            let _ = claim(&identity.parent_session_id, &identity.agent_name);
        }
        if lifecycle.is_aborted() {
            break;
        }

        let context_messages = all_messages.clone();
        let user_message = Json::String(current_prompt.clone());
        all_messages.push(user_message);

        let request = TurnRequest {
            identity,
            prompt: &current_prompt,
            context_messages: &context_messages,
            work_abort: &work_abort,
            lifecycle_abort: lifecycle,
            model: config.model.as_deref(),
            agent_tools: config.agent_tools.as_deref(),
            allowed_tools: config.allowed_tools.as_deref(),
            can_show_permission_prompts: config.allow_permission_prompts.unwrap_or(true),
            agent_type: config.agent_type.as_deref(),
            permission_mode: &permission_mode,
            invoking_request_id: config.invoking_request_id.as_deref(),
        };

        let turn_messages = match executor.run_turn(&request) {
            Ok(messages) => messages,
            Err(error) => {
                return fail_in_process_teammate(store, config, all_messages, error, emit);
            }
        };

        for message in &turn_messages {
            // Lifecycle abort kills the teammate; work abort stops this turn.
            if lifecycle.is_aborted() {
                break;
            }
            if work_abort.is_aborted() {
                break;
            }
            all_messages.push(message.clone());
            config.update_running_task(|task| {
                task.messages = append_capped_message(&task.messages, message.clone());
                task.in_progress_tool_use_ids =
                    next_in_progress_tool_use_ids(&task.in_progress_tool_use_ids, message);
            });
        }

        if lifecycle.is_aborted() {
            break;
        }

        let work_was_aborted = work_abort.is_aborted();
        let Some((was_already_idle, callbacks)) = config.update_running_task(|task| {
            task.work_abort = AbortHandle::new();
            if work_was_aborted {
                task.messages = append_capped_message(
                    &task.messages,
                    Json::String(ERROR_MESSAGE_USER_ABORT.to_owned()),
                );
            }
            let was_already_idle = task.is_idle;
            task.is_idle = true;
            (was_already_idle, task.idle_callbacks.clone())
        }) else {
            break;
        };
        callbacks.fire_and_clear();
        if lifecycle.is_aborted() {
            break;
        }

        if !was_already_idle {
            let summary = get_last_peer_dm_summary(&all_messages);
            send_idle_notification(
                store,
                &identity.agent_name,
                identity.color.as_deref(),
                &identity.team_name,
                Some(if work_was_aborted {
                    "interrupted"
                } else {
                    "available"
                }),
                summary.as_deref(),
                None,
                None,
                None,
            );
        }

        match wait_for_next_prompt(store, config, options) {
            WaitOutcome::ShutdownRequest {
                from,
                original_message,
            } => {
                current_prompt = format_as_teammate_message(&from, &original_message, None, None);
                config.update_running_task(|task| {
                    task.messages =
                        append_capped_message(&task.messages, Json::String(current_prompt.clone()));
                });
            }
            WaitOutcome::NewMessage {
                message,
                from,
                color,
                summary,
            } => {
                if from == "user" {
                    current_prompt = message;
                } else {
                    current_prompt = format_as_teammate_message(
                        &from,
                        &message,
                        color.as_deref(),
                        summary.as_deref(),
                    );
                    config.update_running_task(|task| {
                        task.messages = append_capped_message(
                            &task.messages,
                            Json::String(current_prompt.clone()),
                        );
                    });
                }
            }
            WaitOutcome::Aborted => should_exit = true,
        }
    }

    if let Some(task) = claim_running_task(task_id, Some(lifecycle), TaskStatus::Completed, None) {
        emit(SdkTaskTerminated {
            task_id: task_id.to_owned(),
            status: "completed".to_owned(),
            tool_use_id: task.tool_use_id,
            summary: Some(identity.agent_id.clone()),
            evict_after_ms: None,
        });
    }

    RunnerResult {
        success: true,
        error: None,
        messages: all_messages,
    }
}

/// `startInProcessTeammate` (`inProcessRunner.ts:1544-1552`): fire-and-forget
/// execution. The returned handle is the thread's `RunnerResult`, which legacy
/// only logs.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn start_in_process_teammate(
    store: SwarmStore,
    config: RunnerConfig,
    mut executor: Box<dyn TurnExecutor + Send>,
    mut options: TurnLoopOptions,
    mut emit: Box<dyn FnMut(SdkTaskTerminated) + Send>,
) -> thread::JoinHandle<RunnerResult> {
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_in_process_teammate(
                &store,
                &config,
                executor.as_mut(),
                &mut options,
                emit.as_mut(),
            )
        }));
        match result {
            Ok(result) => result,
            Err(_) => {
                // The detached supervisor is the only owner left to settle the
                // task when the executor panics. Without this catch the thread
                // unwound through the JoinHandle and the task stayed `running`
                // forever, with no terminal SDK bookend or leader notification.
                fail_in_process_teammate(
                    &store,
                    &config,
                    Vec::new(),
                    "in-process teammate worker panicked".to_owned(),
                    emit.as_mut(),
                )
            }
        }
    })
}

/// The `catch` tail (`inProcessRunner.ts:1465-1533`): failed status, SDK
/// bookend and the failure idle notification.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn fail_in_process_teammate(
    store: &SwarmStore,
    config: &RunnerConfig,
    all_messages: Vec<Json>,
    error: String,
    emit: &mut dyn FnMut(SdkTaskTerminated),
) -> RunnerResult {
    let identity = &config.identity;
    let task_id = config.task_id.as_str();
    if let Some(task) = claim_running_task(
        task_id,
        Some(&config.abort),
        TaskStatus::Failed,
        Some(&error),
    ) {
        emit(SdkTaskTerminated {
            task_id: task_id.to_owned(),
            status: "failed".to_owned(),
            tool_use_id: task.tool_use_id,
            summary: Some(identity.agent_id.clone()),
            evict_after_ms: None,
        });
        send_idle_notification(
            store,
            &identity.agent_name,
            identity.color.as_deref(),
            &identity.team_name,
            Some("failed"),
            None,
            None,
            Some("failed"),
            Some(&error),
        );
    }

    RunnerResult {
        success: false,
        error: Some(error),
        messages: all_messages,
    }
}

/// `waitForNextPromptOrShutdown` (`inProcessRunner.ts:689-868`).
///
/// Pending in-memory user messages win immediately (from transcript viewing),
/// then unread shutdown requests are prioritised over regular messages, then
/// team-lead messages over peer messages, then FIFO, then the team task list.
/// Every consumed mailbox entry is marked read.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn wait_for_next_prompt(
    store: &SwarmStore,
    config: &RunnerConfig,
    options: &mut TurnLoopOptions,
) -> WaitOutcome {
    let identity = &config.identity;
    let lifecycle = &config.abort;
    let mut poll_count: u64 = 0;
    while !lifecycle.is_aborted() {
        // A concurrent kill clears this queue. Check and pop under one lock.
        let Some(pending) = config.update_running_task(|task| {
            let queue = &mut task.pending_user_messages;
            (!queue.is_empty()).then(|| queue.remove(0))
        }) else {
            return WaitOutcome::Aborted;
        };
        if let Some(message) = pending {
            return WaitOutcome::NewMessage {
                message,
                from: "user".to_owned(),
                color: None,
                summary: None,
            };
        }

        // Skip the wait on the first poll so an already-queued prompt is
        // handled without a 500 ms delay (`:741-745`).
        if poll_count > 0 && !options.poll_interval.is_zero() {
            thread::sleep(options.poll_interval);
        }
        poll_count += 1;

        if lifecycle.is_aborted() {
            return WaitOutcome::Aborted;
        }

        let messages = store.read_mailbox(&identity.agent_name, &identity.team_name);

        let mut shutdown = None;
        for (index, entry) in messages.iter().enumerate() {
            if entry.read {
                continue;
            }
            if let Some(parsed) = is_shutdown_request(&entry.text) {
                let from = parsed
                    .get("from")
                    .and_then(Json::as_str)
                    .unwrap_or(TEAM_LEAD_NAME)
                    .to_owned();
                shutdown = Some((index, from));
                break;
            }
        }
        if let Some((index, from)) = shutdown {
            let _ = store.mark_message_as_read_by_index(
                &identity.agent_name,
                &identity.team_name,
                index,
            );
            return WaitOutcome::ShutdownRequest {
                from,
                original_message: messages[index].text.clone(),
            };
        }

        let selected = messages
            .iter()
            .position(|entry| !entry.read && entry.from == TEAM_LEAD_NAME)
            .or_else(|| messages.iter().position(|entry| !entry.read));
        if let Some(index) = selected {
            let _ = store.mark_message_as_read_by_index(
                &identity.agent_name,
                &identity.team_name,
                index,
            );
            let entry = &messages[index];
            return WaitOutcome::NewMessage {
                message: entry.text.clone(),
                from: entry.from.clone(),
                color: entry.color.clone(),
                summary: entry.summary.clone(),
            };
        }

        if let Some(claim) = options.claim_next_task.as_mut() {
            if let Some(message) = claim(&identity.parent_session_id, &identity.agent_name) {
                return WaitOutcome::NewMessage {
                    message,
                    from: "task-list".to_owned(),
                    color: None,
                    summary: None,
                };
            }
        }
    }
    WaitOutcome::Aborted
}

/// `updateProgressFromMessage`'s in-progress half (`inProcessRunner.ts:1235-1262`):
/// assistant `tool_use` ids are added, user `tool_result` ids removed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn next_in_progress_tool_use_ids(current: &[String], message: &Json) -> Vec<String> {
    let mut ids = current.to_vec();
    let blocks = message
        .get("message")
        .and_then(|body| body.get("content"))
        .and_then(Json::as_array);
    let Some(blocks) = blocks else {
        return ids;
    };
    match message.get("type").and_then(Json::as_str) {
        Some("assistant") => {
            for block in blocks {
                if block.get("type").and_then(Json::as_str) != Some("tool_use") {
                    continue;
                }
                if let Some(id) = block.get("id").and_then(Json::as_str) {
                    if !ids.iter().any(|existing| existing == id) {
                        ids.push(id.to_owned());
                    }
                }
            }
        }
        Some("user") => {
            for block in blocks {
                if block.get("type").and_then(Json::as_str) != Some("tool_result") {
                    continue;
                }
                if let Some(id) = block.get("tool_use_id").and_then(Json::as_str) {
                    ids.retain(|existing| existing != id);
                }
            }
        }
        _ => {}
    }
    ids
}

/// `getLastPeerDmSummary` (`teammateMailbox.ts:1149-1183`): the last
/// `SendMessage` to a peer before the newest string user prompt, rendered
/// `[to <name>] <summary>`; the summary falls back to the first 80 UTF-16 units.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn get_last_peer_dm_summary(messages: &[Json]) -> Option<String> {
    for message in messages.iter().rev() {
        let message_type = message.get("type").and_then(Json::as_str);
        let content = message.get("message").and_then(|body| body.get("content"));
        if message_type == Some("user") && matches!(content, Some(Json::String(_))) {
            break;
        }
        if message_type != Some("assistant") {
            continue;
        }
        let Some(blocks) = content.and_then(Json::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Json::as_str) != Some("tool_use")
                || block.get("name").and_then(Json::as_str)
                    != Some(super::state::SEND_MESSAGE_TOOL_NAME)
            {
                continue;
            }
            let Some(input) = block.get("input") else {
                continue;
            };
            let Some(to) = input.get("to").and_then(Json::as_str) else {
                continue;
            };
            if to == "*" || to.eq_ignore_ascii_case(TEAM_LEAD_NAME) {
                continue;
            }
            let Some(text) = input.get("message").and_then(Json::as_str) else {
                continue;
            };
            let summary = input
                .get("summary")
                .and_then(Json::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| truncate_js(text, 80));
            return Some(format!("[to {to}] {summary}"));
        }
    }
    None
}

/// JavaScript's `String.prototype.substring(0, n)` counts UTF-16 units, and the
/// `... prompt.length > 50 ? '...' : ''` guard after it compares the same unit
/// count. A Rust `chars().take(50)` would disagree for any astral character, so
/// both halves go through this pair.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn truncate_js(value: &str, limit: usize) -> String {
    let units: Vec<u16> = value.encode_utf16().collect();
    if units.len() <= limit {
        return value.to_owned();
    }
    String::from_utf16_lossy(&units[..limit])
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn chars_utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// `runWithTeammateContext(ctx, fn)` + `runWithAgentContext` (`:1160-1161`): the
/// scoped identity. Dropping the guard restores the previous value, so a nested
/// teammate (a subagent inside a teammate) behaves like legacy's frame stack.
#[must_use = "the guard restores the previous teammate context when dropped"]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeammateContextGuard {
    previous: Option<TeammateContext>,
}

impl TeammateContextGuard {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn enter(context: TeammateContext) -> Self {
        let previous = super::teammate::get_in_process_teammate_context();
        super::teammate::set_in_process_teammate_context(Some(context));
        Self { previous }
    }
}

impl Drop for TeammateContextGuard {
    fn drop(&mut self) {
        super::teammate::set_in_process_teammate_context(self.previous.clone());
    }
}

/// `setDynamicTeamContext`'s counterpart for the leader-side path
/// (`teammate.ts:56-67`), which `spawnMultiAgent` never touches but the runner's
/// badge/identity readers fall back to.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn current_dynamic_context() -> Option<DynamicTeamContext> {
    super::teammate::get_dynamic_team_context()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn worker(seed: u8) -> (TeammateRuntime, RunnerConfig) {
        let task = spawn_in_process_teammate(
            &InProcessSpawnConfig {
                name: "worker".to_owned(),
                team_name: "test".to_owned(),
                prompt: "work".to_owned(),
                random: Some(vec![seed; 8]),
                ..Default::default()
            },
            "parent",
            Some("tool"),
        )
        .expect("register worker");
        let config = RunnerConfig {
            identity: task.identity.clone(),
            task_id: task.task_id.clone(),
            prompt: task.prompt.clone(),
            abort: task.abort.clone(),
            ..Default::default()
        };
        (task, config)
    }

    struct Turn<F>(F);

    impl<F: FnMut() -> Result<Vec<Json>, String>> TurnExecutor for Turn<F> {
        fn run_turn(&mut self, _: &TurnRequest<'_>) -> Result<Vec<Json>, String> {
            (self.0)()
        }
    }

    #[test]
    fn late_turn_after_kill_and_eviction_cannot_finish_twice_or_retire_a_replacement() {
        for (failed, replace) in [(false, false), (true, false), (true, true)] {
            let home = tempfile::tempdir().expect("swarm home");
            let store = SwarmStore::new(home.path());
            let (task, config) = worker(21);
            let (started_tx, started) = mpsc::channel();
            let (resume_tx, resume) = mpsc::channel();
            let (events_tx, events) = mpsc::channel();
            let runner_events = events_tx.clone();
            let handle = start_in_process_teammate(
                store.clone(),
                config,
                Box::new(Turn(move || {
                    started_tx.send(()).expect("signal turn");
                    resume.recv_timeout(TIMEOUT).expect("resume turn")
                })),
                TurnLoopOptions::default(),
                Box::new(move |event| runner_events.send(event.status).unwrap()),
            );
            started.recv_timeout(TIMEOUT).expect("turn started");
            assert!(kill_in_process_teammate(
                &task.task_id,
                None,
                None,
                &mut |event| {
                    events_tx.send(event.status).unwrap();
                }
            ));
            // Expire the display row deterministically while the executor is blocked.
            assert!(evict_terminal_task(&task.task_id));
            if replace {
                let _ = worker(21);
            }
            let result = if failed {
                Err("late failure".to_owned())
            } else {
                Ok(Vec::new())
            };
            resume_tx.send(result).expect("release turn");
            assert_eq!(handle.join().expect("runner").success, !failed);
            assert_eq!(events.try_iter().collect::<Vec<_>>(), ["stopped"]);
            assert!(store.read_mailbox(TEAM_LEAD_NAME, "test").is_empty());
            if replace {
                assert!(!evict_terminal_task(&task.task_id));
                let replacement = get_task(&task.task_id).expect("replacement still running");
                assert_eq!(replacement.status, TaskStatus::Running);
                assert!(!replacement.abort.is_aborted());
                assert!(unregister_task(&task.task_id));
            }
        }
    }

    #[test]
    fn idle_waiter_can_read_committed_state_and_end_the_runner() {
        let home = tempfile::tempdir().expect("swarm home");
        let (task, config) = worker(22);
        let id = task.task_id.clone();
        let abort = task.abort.clone();
        let (observed_tx, observed) = mpsc::channel();
        task.register_idle_callback(Arc::new(move || {
            // Bound the wait so a registry-lock regression fails rather than hangs.
            let id = id.clone();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let _ = tx.send(get_task(&id).is_some_and(|task| task.is_idle));
            });
            abort.abort();
            observed_tx.send(rx.recv_timeout(TIMEOUT)).unwrap();
        }));
        let mut events = Vec::new();
        run_in_process_teammate(
            &SwarmStore::new(home.path()),
            &config,
            &mut Turn(|| Ok(Vec::new())),
            &mut TurnLoopOptions::default(),
            &mut |event| events.push(event.status),
        );
        assert_eq!(observed.try_recv().expect("waiter fired"), Ok(true));
        assert_eq!(events, ["completed"]);
        assert!(!task.registered());
    }

    #[test]
    fn failing_waiter_cannot_suppress_terminal_event_or_other_waiters() {
        let home = tempfile::tempdir().expect("swarm home");
        let store = SwarmStore::new(home.path());
        let (task, config) = worker(23);
        let (tx, rx) = mpsc::channel();
        task.register_idle_callback(Arc::new(|| panic!("broken waiter")));
        task.register_idle_callback(Arc::new(move || tx.send(()).unwrap()));
        let mut events = Vec::new();
        run_in_process_teammate(
            &store,
            &config,
            &mut Turn(|| Err("failed turn".to_owned())),
            &mut TurnLoopOptions::default(),
            &mut |event| events.push(event.status),
        );
        rx.try_recv().expect("remaining waiter fired");
        assert_eq!(events, ["failed"]);
        assert_eq!(store.read_mailbox(TEAM_LEAD_NAME, "test").len(), 1);
        assert!(!task.registered());
    }
}
