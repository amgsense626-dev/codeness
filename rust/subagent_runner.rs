//! Production [`SubagentRunner`] for the Agent tool: drives a real
//! model-call -> `tool_use` -> execute -> `tool_result` -> model-call loop.
//!
//! Legacy spec: `src/tools/AgentTool/runAgent.ts` (the loop) plus
//! `agentToolUtils.ts:finalizeAgentTool` (how a finished run becomes the
//! report). The Rust pieces it stands on:
//!
//! * [`crate::api::ApiClient::send_rich`] — one normalized provider turn.
//! * [`crate::tool_loop::dispatch_one`] — the permission boundary plus the
//!   deny/unknown encoding for one call.
//! * [`crate::session_jsonl`] — the JSONL transcript the parent can poll.
//!
//! Two seams live outside this lane and are trait-shaped so the orchestrator
//! can wire them without this file depending on `main.rs`:
//!
//! * [`SubagentToolHost`] — executes one tool call. The production adapter for
//!   a shared [`crate::tools::LocalTools`] is [`LocalToolsHost`]; see its doc
//!   comment for the deadlock rule.
//! * [`ClientFactory`] — builds the [`ApiClient`] for a run so a model
//!   override and OAuth credential refresh keep working. [`client_factory`] is
//!   the production constructor: it carries the parent's credential refresher,
//!   request signer and session id. Without a factory the runner builds its
//!   client from a cloned [`Settings`], which still honours
//!   `Settings::provider` but cannot carry those `Arc` handles.
//!
//! The background path closes here too. Legacy hands a backgrounded agent to
//! `runAsyncAgentLifecycle` (`agentToolUtils.ts:511`): the run happens
//! detached, the task output file *is* the agent transcript
//! (`initTaskOutputAsSymlink(taskId, getAgentTranscriptPath(...))`,
//! `LocalAgentTask.tsx:483`), and completion settles the task registry with the
//! clean final answer (`completeAsyncAgent` / `failAsyncAgent` /
//! `killAsyncAgent`). [`BackgroundAgentSpawner`] is the Rust executor for that
//! shape — see [`SubagentRunnerImpl::spawn_background`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
#[path = "child_mcp.rs"]
mod child_mcp;
pub(crate) use child_mcp::RunCancellation;

use std::io::{BufRead, BufReader, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::agents::{
    AgentDefinition, AgentToolInput, BackgroundAgentHandle, SubagentOutcome, SubagentRequest,
    SubagentRunOptions, SubagentRunner, SubagentTextBlock, SubagentUsage, build_subagent_request,
};
use crate::api::{
    ApiClient, CancellationToken, ContentBlock, CredentialRefresher,
    MAX_OUTPUT_TOKENS_RECOVERY_LIMIT, RequestSigner, RichMessage, RichOptions, TurnStatus,
};
use crate::config::Settings;
use crate::model_tiers::{AgentModelRoutes, ModelTier};
use crate::permissions::{PermissionContext, PermissionDecision, Permissions};
use crate::session::legacy_project_dir;
use crate::session_jsonl::{EntryKind, TranscriptWrite, append_line, read_transcript_strict};
use crate::tool_loop::dispatch_one;
use crate::tools::tool_result_budget::{
    ContentReplacementState, ToolResultReplacementRecord, enforce_tool_result_budget,
    get_per_message_budget_limit, skip_tool_names,
};
use crate::tools::tool_result_offload::reconstruct_for_subagent_resume;
use crate::tools::{
    BackgroundTasks, ToolCall, ToolDefinition, ToolResult, canonical_tool_name,
    is_parallel_batchable,
};

/// Tool execution boundary for one subagent run.
///
/// The runner never reaches into `tools/` itself: the orchestrator supplies an
/// implementation backed by the executor the subagent's calls should run on.
pub trait SubagentToolHost: Send + Sync {
    /// Execute one call the subagent's model produced.
    fn execute(&self, call: &ToolCall) -> ToolResult;

    /// Run-aware cancellation for local tools that may block in a child process.
    fn execute_with_cancel(
        &self,
        call: &ToolCall,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> ToolResult {
        if cancelled() {
            return ToolResult::failure(&call.id, "tool execution cancelled");
        }
        self.execute(call)
    }

    /// Execute one `is_parallel_batchable` call off the loop's thread, handing
    /// back the `isMeta` notes the call produced alongside its result.
    ///
    /// The batch dispatcher hands read-only calls to workers, but the executor
    /// sits behind the host's `&mut` lock, so it cannot be lent to a thread:
    /// a scoped borrow cannot move a `MutexGuard`, and the lock is also what
    /// makes two workers' calls safe. A host that CAN hand out an independent
    /// executor (the production [`LocalToolsHost`] forks its `LocalTools`, whose
    /// read snapshots are folded back with `LocalTools::merge_from`) overrides
    /// this to run on a worker. The default keeps the call on the loop thread so
    /// a host with no fork seam — a test double, a remote executor — stays a
    /// one-at-a-time host rather than gaining a fake concurrency that the lock
    /// would serialize anyway.
    ///
    /// The notes ride with the result because a forked worker's queue is not the
    /// live executor's [`Self::take_meta_notes`] drains; returning them per call
    /// lets the loop push them in MODEL order after their result, exactly as the
    /// serial path does.
    fn execute_parallel(
        &self,
        call: &ToolCall,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> (ToolResult, Vec<Vec<crate::api::ContentBlock>>) {
        (self.execute_with_cancel(call, cancelled), Vec::new())
    }

    /// Whether a call may be handed to [`Self::execute_parallel`] at all.
    ///
    /// Parallelism is only real when the host owns a fork seam; a host that
    /// answers `false` keeps every call serial, so the runner's batch loop
    /// degenerates to the old in-order path with no behaviour change.
    fn supports_parallel(&self) -> bool {
        false
    }

    /// This host owns the eager instruction load, even when it returns no files.
    /// Opting in suppresses the legacy parent-side system-prompt append and
    /// honors the request's omit/already-embedded metadata. External hosts keep
    /// their callback unchanged until they opt in. The template and any host
    /// returned by `for_run` must agree about this responsibility.
    fn initial_instructions_are_authoritative(&self) -> bool {
        false
    }

    /// Initial instruction context for this run's actual workspace. The runner
    /// inserts it into each request copy; it never becomes transcript history.
    /// Custom hosts without a local instruction surface keep an empty context.
    fn initial_context(
        &self,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<crate::context::ConversationContext> {
        let _ = cancelled;
        Ok(crate::context::ConversationContext::default())
    }

    fn workspace_root(&self) -> Option<PathBuf> {
        None
    }

    /// Drain this tool batch's lazy (Read-triggered) instruction targets.
    ///
    /// Lives on the host rather than taking `&mut Workspace` because the child's
    /// workspace is behind the host's own lock, and the settings that gate a lazy
    /// load must be built from *that* workspace's canonical root — see
    /// [`LocalToolsHost::for_run`]. The runner owns only *when* the drain
    /// happens: once per batch, after the results are collected and inside the
    /// same user message (legacy runs `getAttachments` after tool execution,
    /// `query.ts:1580-1590`).
    ///
    /// `Ok(None)` means nothing matched or this session suppresses instructions;
    /// a host that owns no workspace (a test double, a remote executor) has no
    /// lazy surface at all and keeps this default.
    fn drain_lazy_instructions(
        &self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<crate::instruction_context::LazyBatch>> {
        let _ = cancelled;
        Ok(None)
    }

    /// Skill prompts and grants belong to this run, not the template host.
    fn take_skill_invocation(&self) -> Option<crate::tools::SkillInvocation> {
        None
    }

    /// The `isMeta` user messages the last call produced — legacy's
    /// `newMessages` (the image coordinate note and the two PDF arms). A host
    /// that owns no executor has none.
    fn take_meta_notes(&self) -> Vec<Vec<crate::api::ContentBlock>> {
        Vec::new()
    }

    /// Permission verdict for one call. The default (`Allow`) is the
    /// "no policy installed" state tests and permissive sessions run under;
    /// the production host overrides it from `permissions.rs`.
    fn permission_decision(&self, call: &ToolCall) -> PermissionDecision {
        let _ = call;
        PermissionDecision::Allow
    }

    /// Production hosts provide a fresh per-run state snapshot. Test/custom
    /// hosts may keep their explicitly shared implementation.
    fn for_run(
        &self,
        _request: &SubagentRequest,
        _model: &str,
    ) -> Result<Option<Arc<dyn SubagentToolHost>>> {
        Ok(None)
    }

    /// Immutable policy used for request advertisement; call-time decisions
    /// still run through `permission_decision` below.
    fn permissions(&self) -> Option<Permissions> {
        None
    }

    fn live_parent_policy(&self) -> Option<Permissions> {
        None
    }

    /// Wire definitions for the agent's resolved tool list, in the order the
    /// list arrives. Built-ins are the default; a host that owns MCP
    /// definitions overrides this so those tools stay advertised.
    fn definitions_for(&self, names: &[String]) -> Vec<ToolDefinition> {
        let all = crate::tools::definitions_for_tools();
        names
            .iter()
            .filter_map(|name| {
                let canonical = canonical_tool_name(name);
                all.iter().find(|definition| definition.name == canonical)
            })
            .cloned()
            .collect()
    }

    /// The parent session's per-message tool-result budget, when this host owns
    /// the state needed to enforce one.
    ///
    /// `None` (the default) leaves a fresh child unbudgeted, which is what a
    /// test double or a host with no workspace should do. [`LocalToolsHost`]
    /// answers from the executor it wraps, so a production child inherits the
    /// same limit, `Read`-skip set and tool-results directory its parent loop
    /// uses. A resumed child ignores this: its budget, including whether it is
    /// enabled at all, travels on the resume seed.
    fn tool_result_budget(&self) -> Option<ResumeBudget> {
        None
    }
}

/// Select the single eager source for authoritative hosts. The legacy branch
/// deliberately preserves existing external hosts' callbacks, which may supply
/// context in addition to the parent's historical system-prompt append. Such a
/// host can opt in above to take full responsibility without changing its API.
fn initial_context_for_request(
    host: &dyn SubagentToolHost,
    request: &SubagentRequest,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Result<crate::context::ConversationContext> {
    use crate::agents::SubagentInitialInstructions;
    if host.initial_instructions_are_authoritative()
        && request.initial_instructions != SubagentInitialInstructions::Load
    {
        Ok(crate::context::ConversationContext::default())
    } else {
        host.initial_context(cancelled)
    }
}

/// Why a subagent run stopped before producing a report.
///
/// Both cases used to surface only as `anyhow` strings, so a caller had to
/// sniff text to tell a user cancellation from the runner's own deadline.
/// [`classify_subagent_abort`] reads these typed causes (and the provider-layer
/// ones a cancelled request already carries) in one place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentAbortKind {
    /// The parent's cancellation token / session probe fired.
    Cancelled,
    /// The run's agent-execution deadline (or a single tool call's timeout)
    /// expired.
    TimedOut,
}

/// The typed abort carried in a subagent run's error chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubagentAbort {
    kind: SubagentAbortKind,
}

impl SubagentAbort {
    pub fn cancelled() -> Self {
        Self {
            kind: SubagentAbortKind::Cancelled,
        }
    }

    pub fn timed_out() -> Self {
        Self {
            kind: SubagentAbortKind::TimedOut,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn kind(self) -> SubagentAbortKind {
        self.kind
    }

    /// The crate-wide classification a caller retries/displays by. A timeout is
    /// the transport class, the same bucket [`crate::api::StreamIdleTimeout`]
    /// lands in; cancellation is non-retryable.
    pub fn provider_kind(self) -> crate::api::ProviderErrorKind {
        match self.kind {
            SubagentAbortKind::Cancelled => crate::api::ProviderErrorKind::Cancelled,
            SubagentAbortKind::TimedOut => {
                crate::api::ProviderErrorKind::Retryable(crate::api::RetryableErrorKind::Transport)
            }
        }
    }
}

impl std::fmt::Display for SubagentAbort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.kind {
            SubagentAbortKind::Cancelled => "subagent run cancelled",
            SubagentAbortKind::TimedOut => "subagent run timed out",
        })
    }
}

impl std::error::Error for SubagentAbort {}

/// A cancelled subagent run, typed for [`classify_subagent_abort`].
pub fn cancelled_run() -> anyhow::Error {
    anyhow::Error::new(SubagentAbort::cancelled())
}

/// A timed-out subagent run, typed for [`classify_subagent_abort`].
pub fn timed_out_run() -> anyhow::Error {
    anyhow::Error::new(SubagentAbort::timed_out())
}

/// Classify a subagent failure through the typed causes in its error chain.
///
/// Typed errors win over text: a cancelled request already carries
/// [`crate::api::ProviderCancelled`], a stream deadline carries
/// [`crate::api::StreamIdleTimeout`], and this runner's own aborts carry
/// [`SubagentAbort`]. The legacy string spellings are matched only as a last
/// resort.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_subagent_abort(error: &anyhow::Error) -> crate::api::ProviderErrorKind {
    use crate::api::{ProviderCancelled, ProviderErrorKind, RetryableErrorKind, StreamIdleTimeout};

    if let Some(abort) = chain_find::<SubagentAbort>(error) {
        return abort.provider_kind();
    }
    if chain_find::<ProviderCancelled>(error).is_some() {
        return ProviderErrorKind::Cancelled;
    }
    if chain_find::<StreamIdleTimeout>(error).is_some() {
        return ProviderErrorKind::Retryable(RetryableErrorKind::Transport);
    }
    let text = format!("{error:#}");
    if text.contains("subagent run cancelled") || text.contains("Request was aborted.") {
        ProviderErrorKind::Cancelled
    } else if text.contains("timed out") || text.contains("deadline exceeded") {
        ProviderErrorKind::Retryable(RetryableErrorKind::Transport)
    } else {
        ProviderErrorKind::Protocol(crate::api::ProtocolErrorKind::Other)
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn chain_find<T>(error: &anyhow::Error) -> Option<&T>
where
    T: std::error::Error + Send + Sync + 'static,
{
    error
        .downcast_ref::<T>()
        .or_else(|| error.chain().find_map(|cause| cause.downcast_ref::<T>()))
}

/// Whether this outcome stopped at a run cap instead of the model finishing.
///
/// The marker lives in `content` because [`SubagentOutcome`] carries no
/// truncation flag; a parent that wants a structured answer can use this
/// helper rather than matching text itself. Both cap markers count: `max_turns`
/// ([`crate::agents::SUBAGENT_TRUNCATED_MARKER`]) and a run budget such as the
/// tool-call cap ([`crate::agents::SUBAGENT_BUDGET_MARKER`]).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn outcome_is_truncated(outcome: &SubagentOutcome) -> bool {
    outcome.content.iter().any(|block| {
        block
            .text
            .contains(crate::agents::SUBAGENT_TRUNCATED_MARKER)
            || block.text.contains(crate::agents::SUBAGENT_BUDGET_MARKER)
    })
}

/// Host over a shared [`crate::tools::LocalTools`] plus the session's
/// permission policy.
///
/// **Deadlock rule for the orchestrator:** the `Arc<Mutex<LocalTools>>` handed
/// here must NOT be the executor whose `subagent_runner` field holds this
/// runner. `LocalTools::execute` for an Agent call holds `&mut self` while the
/// runner runs, so a host that locks the same executor would self-deadlock.
/// Give the host its own clone (`LocalTools: Clone`), or an executor dedicated
/// to subagents.
///
/// Each run snapshots the template into its own host before executing tools.
/// Background runs therefore cannot inherit a sibling's cwd or read cache.
pub struct LocalToolsHost {
    tools: Arc<Mutex<crate::tools::LocalTools>>,
    permissions: Option<Arc<Permissions>>,
    live_mode: Option<crate::tty::LiveControls>,
    permission_context: PermissionContext,
    /// Where this host's session keeps its instruction settings, and whether the
    /// session is bare — the inputs a child's lazy settings resolve from. The
    /// workspace root is NOT stored here on purpose: each host resolves against
    /// its own canonical root, see [`LocalToolsHost::lazy_settings_at`]. `None`
    /// drains nothing at all.
    lazy_base: Option<LazyBase>,
    /// Resolved once per run, because `LazySettings::resolve` reads the settings
    /// chain while a drain runs per tool batch.
    lazy_workspace: Mutex<Option<LazyWorkspaceContext>>,
    /// The parent session's `ENABLE_LSP_TOOL` advertisement gate. The pool
    /// itself rides on the cloned [`crate::tools::LocalTools`]; this flag lets
    /// [`SubagentToolHost::definitions_for`] put the LSP definition on the
    /// child's wire only when the parent would have advertised it. Bare mode is
    /// read from [`LazyBase::bare`], which `--bare` reaches as
    /// `CLAUDE_CODE_SIMPLE`.
    lsp_enabled: bool,
}

struct LazyWorkspaceContext {
    root: PathBuf,
    add_dir: Vec<PathBuf>,
    settings: Option<crate::instruction_context::LazySettings>,
}

/// The settings-side half of a child's lazy-instruction context: the homes the
/// session's settings chain reads, and the bare flag.
#[derive(Clone)]
pub struct LazyBase {
    /// `Some` pins the homes; `None` means "whatever `SettingsPaths::resolve()`
    /// gives this process", which is the production session.
    pub paths: Option<crate::config::SettingsPaths>,
    /// `--bare`. A child has no argv of its own, and `--bare` is exported as
    /// `CLAUDE_CODE_SIMPLE` by `bootstrap::apply_env_overrides`, so the parent's
    /// bare state is readable here without threading `Options` through.
    pub bare: bool,
}

impl LocalToolsHost {
    pub fn new(tools: Arc<Mutex<crate::tools::LocalTools>>) -> Self {
        // Production shape: `main.rs::install_child_runner` builds the template
        // from the live session, and every child re-derives its own root inside
        // `for_run`. The ambient session is the same process environment the
        // parent's own instruction gates read (`context.rs:49`, `main.rs:2063`) —
        // `--bare` reaches it as `CLAUDE_CODE_SIMPLE`, which
        // `bootstrap::apply_env_overrides` exports — so a template built with
        // `new` matches the parent without main.rs owing a new call.
        Self {
            tools,
            permissions: None,
            live_mode: None,
            permission_context: PermissionContext::default(),
            lazy_base: None,
            lazy_workspace: Mutex::new(None),
            // No LSP advertisement unless the owner says the parent session
            // passed the gate (`main.rs::install_child_runner` does). A host
            // with no pool could not execute the tool anyway.
            lsp_enabled: false,
        }
        .with_ambient_lazy_paths()
    }

    /// Resolve lazy instructions against the process's real settings homes.
    pub fn with_ambient_lazy_paths(mut self) -> Self {
        self.lazy_base = Some(LazyBase {
            paths: None,
            bare: crate::config::env_truthy("CLAUDE_CODE_SIMPLE"),
        });
        self
    }

    /// Pin the settings chain a child resolves its lazy instructions against,
    /// instead of the ambient one. The root stays the child's own workspace root.
    ///
    /// Resolve relative homes and flag files against the parent's original cwd
    /// now. A background child may initialize after /resume changes process cwd.
    pub fn with_lazy_paths(mut self, mut paths: crate::config::SettingsPaths, bare: bool) -> Self {
        let parent_cwd = paths.cwd.clone();
        let pin = |path: PathBuf| {
            if path.is_relative() {
                parent_cwd.join(path)
            } else {
                path
            }
        };
        paths.codeness_home = pin(paths.codeness_home);
        paths.legacy_home = pin(paths.legacy_home);
        paths.managed_dir = pin(paths.managed_dir);
        if let Some(crate::config::FlagSettings::File(path)) = &mut paths.flag {
            *path = pin(std::mem::take(path));
        }
        self.lazy_base = Some(LazyBase {
            paths: Some(paths),
            bare,
        });
        self
    }

    /// Carry the parent session's `ENABLE_LSP_TOOL` gate into the child.
    ///
    /// The command-line `--bare` half is already in [`LazyBase`], so
    /// [`SubagentToolHost::definitions_for`] can re-apply the whole advertising
    /// gate legacy keeps process-global (`isLspConnected()`).
    pub fn with_lsp_enabled(mut self, enabled: bool) -> Self {
        self.lsp_enabled = enabled;
        self
    }

    /// Gate every call through the session's [`Permissions`]. Left unset, calls
    /// run un-gated (legacy's `bypassPermissions` shape).
    pub fn with_permissions(
        mut self,
        permissions: Arc<Permissions>,
        context: PermissionContext,
    ) -> Self {
        self.permissions = Some(permissions);
        self.permission_context = context;
        self
    }

    pub(crate) fn with_live_mode(mut self, mode: Option<crate::tty::LiveControls>) -> Self {
        self.live_mode = mode;
        self
    }

    /// Resolve lazy settings for one workspace root against this host's session.
    ///
    /// `root` MUST be the canonical root of the very [`crate::tools::Workspace`]
    /// whose `Read` calls are being drained, and is read from that workspace
    /// rather than from a re-canonicalized requested cwd: `Workspace::new`
    /// canonicalizes its root and `Read` resolves every `file_path` against it, so
    /// the workspace's own value is the only one guaranteed to agree *as written*
    /// with the targets the loader prefix-gates. Two independent canonicalizations
    /// do not agree — a short/8.3 spelling of the same directory passes the
    /// workspace's containment check and fails the loader's — and the mismatch is
    /// silent: the drain injects nothing and the run still reports success.
    ///
    /// A resolution failure degrades to `None` rather than propagating: a child
    /// must not start refusing to run because an optional context loader could not
    /// read a settings file.
    fn lazy_settings_at(
        &self,
        root: &Path,
        add_dir: &[PathBuf],
    ) -> Option<crate::instruction_context::LazySettings> {
        let base = self.lazy_base.as_ref()?;
        let resolved;
        let paths = if let Some(paths) = &base.paths {
            paths
        } else {
            resolved = crate::config::SettingsPaths::resolve().ok()?;
            &resolved
        };
        crate::instruction_context::LazySettings::resolve_for_workspace(
            paths, root, add_dir, base.bare,
        )
        .ok()
        .flatten()
    }

    /// This host's workspace root — the canonical path its `Read` calls resolve
    /// against, and the only root its lazy settings may be gated by.
    fn root(&self) -> PathBuf {
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .workspace()
            .root()
            .to_path_buf()
    }

    /// Re-apply the parent's LSP advertising gate against this host's own
    /// executor: `ENABLE_LSP_TOOL` (carried in [`Self::lsp_enabled`]), not
    /// `--bare` (carried in [`LazyBase`]), and a connected pool. Legacy's
    /// `isLspConnected()` is process-global; here the child's pool is a clone of
    /// the parent's `Arc`, so the same check answers the same question.
    fn lsp_advertised(&self) -> bool {
        let bare = self.lazy_base.as_ref().map_or_else(
            || crate::config::env_truthy("CLAUDE_CODE_SIMPLE"),
            |base| base.bare,
        );
        self.lsp_enabled
            && !bare
            && self
                .tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_lsp_connected()
    }
}

impl SubagentToolHost for LocalToolsHost {
    fn initial_instructions_are_authoritative(&self) -> bool {
        true
    }

    fn initial_context(
        &self,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<crate::context::ConversationContext> {
        let Some(base) = &self.lazy_base else {
            return Ok(crate::context::ConversationContext::default());
        };
        let paths = match &base.paths {
            Some(paths) => paths.clone(),
            None => crate::config::SettingsPaths::resolve()?,
        };
        // for_run derived these only from the parent's opted-in extra roots.
        // Its primary root, added as a tool-access root by for_subagent, must
        // never accidentally become an eager --add-dir instruction source.
        let root = self.root();
        let additional = self
            .lazy_workspace
            .lock()
            .map_err(|_| anyhow::anyhow!("subagent lazy context is poisoned"))?
            .as_ref()
            .map(|lazy| lazy.add_dir.clone())
            .unwrap_or_default();
        let context = crate::context::ConversationContext::load_for_workspace(
            &paths,
            &root,
            &additional,
            base.bare,
            true,
            &|| cancelled(),
        )?;
        if context.files.is_empty() {
            // The enhanced child system prompt already supplies the date. No
            // extra reminder is needed when all instruction loads are disabled.
            return Ok(crate::context::ConversationContext::default());
        }
        // Eager context is guidance, not a model Read: seed only instruction
        // dedup, never a full read snapshot that could authorize an Edit.
        let mut tools = self
            .tools
            .lock()
            .map_err(|_| anyhow::anyhow!("subagent tools are poisoned"))?;
        for file in &context.files {
            tools
                .workspace_mut()
                .mark_instruction_loaded(file.path.clone());
        }
        Ok(context)
    }

    fn workspace_root(&self) -> Option<PathBuf> {
        Some(self.root())
    }

    fn for_run(
        &self,
        request: &SubagentRequest,
        model: &str,
    ) -> Result<Option<Arc<dyn SubagentToolHost>>> {
        let add_dir;
        let mut tools = {
            let template = self
                .tools
                .lock()
                .map_err(|_| anyhow::anyhow!("subagent tool template is poisoned"))?;
            // The session's opted-in extra roots, i.e. the parent's `--add-dir`
            // list. Read off the TEMPLATE, not the child: `for_subagent` also
            // mixes the parent's *primary* root into the child's root list, and a
            // primary cwd is not an opted-in directory. Passing that through would
            // make a bare session look like it had `--add-dir`, defeating the exact
            // gate that suppresses instructions for a bare run.
            add_dir = template
                .workspace()
                .roots()
                .iter()
                .skip(1)
                .cloned()
                .collect::<Vec<_>>();
            template.for_subagent(&request.cwd, &request.agent_id)?
        };
        tools.set_team_lead_model(model.to_owned());
        if let Some(mode) = request
            .permission_mode
            .as_deref()
            .and_then(crate::permissions::PermissionMode::parse)
        {
            tools.plan_state_mut().set_mode(mode);
        }
        let mut child = Self {
            tools: Arc::new(Mutex::new(tools)),
            permissions: self.permissions.clone(),
            live_mode: self.live_mode.clone(),
            permission_context: self.permission_context.clone(),
            lazy_base: self.lazy_base.clone(),
            lazy_workspace: Mutex::new(None),
            lsp_enabled: self.lsp_enabled,
        };
        // Resolved from the CHILD's own root, read off its freshly-built
        // workspace, never from `request.cwd` and never inherited from the
        // template. Both shortcuts were tried and both inject nothing, because
        // `tempfile`/`$env:TEMP` hand this box an 8.3 spelling
        // (`C:\Users\ADMINI~1\...`) while `Workspace::new` canonicalizes to the
        // long form the Read targets carry — and the loader compares those paths
        // as strings (`agents.rs` nested-dir `starts_with`, and `lazy_globs_match`'s
        // `strip_prefix`). `Workspace::root()` is the one value already on the
        // target side of that comparison. An empty drain is otherwise invisible:
        // same results, same success.
        let root = child.root();
        let settings = child.lazy_settings_at(&root, &add_dir);
        *child
            .lazy_workspace
            .lock()
            .map_err(|_| anyhow::anyhow!("subagent lazy context is poisoned"))? =
            Some(LazyWorkspaceContext {
                root,
                add_dir,
                settings,
            });
        Ok(Some(Arc::new(child)))
    }

    /// Wire definitions for the child, including the LSP tool the parent's
    /// process-global `isLspConnected()` would expose.
    ///
    /// The default implementation resolves only the flat, ungated table
    /// ([`crate::tools::definitions_for_tools`]); `LSP` lives outside it because
    /// it is appended per session when the advertising gate passes. The child's
    /// executor is a clone of the parent ([`crate::tools::LocalTools::for_subagent`]),
    /// so its pool is the same `Arc` — the Rust equivalent of legacy's
    /// process-global check.
    ///
    /// With `lsp_enabled` off, `--bare`, or no connected pool, the name resolves
    /// to nothing, exactly as the parent's advertisement would.
    fn definitions_for(&self, names: &[String]) -> Vec<ToolDefinition> {
        let all = crate::tools::definitions_for_tools();
        let mut definitions = Vec::new();
        for name in names {
            let canonical = canonical_tool_name(name);
            if canonical == crate::tools::lsp_tool::LSP_TOOL_NAME {
                if self.lsp_advertised() {
                    definitions.push(crate::tools::lsp_tool::definition());
                }
                continue;
            }
            if let Some(definition) = all.iter().find(|definition| definition.name == canonical) {
                definitions.push(definition.clone());
            }
        }
        definitions
    }

    fn permissions(&self) -> Option<Permissions> {
        self.live_parent_policy()
            .or_else(|| self.permissions.as_deref().cloned())
    }

    fn live_parent_policy(&self) -> Option<Permissions> {
        let mode = self.live_mode.as_ref()?.mode();
        let mut parent = self.permissions.as_deref()?.clone();
        parent.apply_mode(mode);
        Some(parent)
    }

    fn execute(&self, call: &ToolCall) -> ToolResult {
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .execute(call)
    }

    fn execute_with_cancel(
        &self,
        call: &ToolCall,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> ToolResult {
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .execute_with_cancel(call, cancelled)
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    /// Run one batchable call on a forked executor.
    ///
    /// The lock is held only long enough to clone the executor, so two workers
    /// execute simultaneously; the fork's recorded read snapshot is folded back
    /// under the lock on the same short critical section. This is exactly the
    /// parent's `run_parallel_chunk` / `execute_on_fork` shape, and it is safe
    /// for the same reason: [`is_parallel_batchable`] admits only stateless
    /// reads, and the loop only sends a call here after it has been advertised,
    /// allowed, and freed of interactive/side-effect tools.
    ///
    /// The one-shot side channels a call can set (`Skill` grants, the shell
    /// `Out` payload, a worktree record) live on the fork and are dropped with
    /// it: no batchable tool sets any of them. The `Read` meta notes are the
    /// exception — an image/PDF `Read` records one — so they are drained from
    /// the fork and handed back with the result for the loop to place in model
    /// order.
    fn execute_parallel(
        &self,
        call: &ToolCall,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> (ToolResult, Vec<Vec<crate::api::ContentBlock>>) {
        let mut fork = self
            .tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fork();
        let result = fork.execute_with_cancel(call, cancelled);
        let meta_notes = fork.take_meta_notes();
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .merge_from(&fork);
        (result, meta_notes)
    }

    fn take_skill_invocation(&self) -> Option<crate::tools::SkillInvocation> {
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_last_skill_invocation()
    }

    fn take_meta_notes(&self) -> Vec<Vec<crate::api::ContentBlock>> {
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_meta_notes()
    }

    /// Drain this run's queue of Read-triggered instruction targets through the
    /// CHILD's own settings.
    ///
    /// This is the parity half the child was missing: `file_tools.rs` queues a
    /// target on any successful text `Read` and both hosts share that handler, so
    /// a child's Reads accumulated in its workspace forever and no one drained
    /// them. The parent drained in its turn loop; the child's `reminder(...)`
    /// reference was only the transcript RENDER path, i.e. it formatted
    /// attachments the child could never produce.
    ///
    /// The workspace is behind this host's lock, so the drain lives here rather
    /// than taking a `&mut Workspace` from the runner.
    fn drain_lazy_instructions(
        &self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<crate::instruction_context::LazyBatch>> {
        let root = self.root();
        let mut lazy_workspace = self
            .lazy_workspace
            .lock()
            .map_err(|_| anyhow::anyhow!("subagent lazy context is poisoned"))?;
        if let Some(lazy) = lazy_workspace.as_mut()
            && lazy.root != root
        {
            lazy.root = root;
            lazy.settings = self.lazy_settings_at(&lazy.root, &lazy.add_dir);
        }
        let mut locked = self
            .tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::instruction_context::load_workspace_batch(
            lazy_workspace
                .as_ref()
                .and_then(|lazy| lazy.settings.as_ref()),
            locked.workspace_mut(),
            cancelled,
        )
    }

    fn permission_decision(&self, call: &ToolCall) -> PermissionDecision {
        match &self.permissions {
            Some(permissions) => permissions.decide_call(call, &self.permission_context),
            None => PermissionDecision::Allow,
        }
    }

    fn tool_result_budget(&self) -> Option<ResumeBudget> {
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .subagent_tool_result_budget()
    }
}

/// Cooperative cancellation probe, checked between turns.
pub type CancelProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// The session queue a finished background run notifies through.
///
/// Legacy's `<task-notification>` bytes are built by
/// `enqueueAgentNotification` (`LocalAgentTask.tsx:197-262`) and pushed with
/// `enqueuePendingNotification` (`messageQueueManager.ts:142-149`, priority
/// `later`). The Rust producer is
/// `crate::command_queue::TurnQueue::enqueue_task_notification`
/// (`command_queue.rs:479`); the production sink is wired by the orchestrator
/// (see `main.rs::install_child_runner`) so this module needs no dependency on
/// `main.rs`. Tests install a recording sink and assert the exact bytes.
///
/// When unset (`None`), a background run settles the task registry exactly as
/// before and enqueues nothing — the seam is the only thing that needs wiring.
pub type TaskNotificationSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Builds the [`ApiClient`] for one subagent run. The orchestrator's factory
/// can install the same credential refresher and request signer the parent
/// client carries, which a `Settings` clone alone cannot reproduce.
pub type ClientFactory = Arc<dyn Fn() -> Result<ApiClient> + Send + Sync>;

/// The production [`ClientFactory`] for [`SubagentRunnerImpl`]: every run gets
/// a fresh [`ApiClient`] built from the same `Settings` the parent used, and
/// then the parent's live credential machinery is installed on it —
///
/// * `refresher` — the same [`CredentialRefresher`] the parent installed with
///   [`ApiClient::enable_oauth_refresh_with`] (or [`crate::api::oauth_refresher_for`]),
///   so a 401/403 "token revoked" on a child request recovers like the parent's
///   does.
/// * `signer` — the same [`RequestSigner`] the parent carries
///   ([`ApiClient::set_request_signer`]), so Bedrock/Vertex children sign with
///   the parent's credentials instead of re-resolving them.
/// * `session_id` — the parent's `X-Claude-Code-Session-Id`
///   ([`ApiClient::set_session_id`]); legacy's `getAnthropicClient` reads one
///   process-global session id for every request
///   (`src/services/api/client.ts:125`), parent and subagent alike.
///
/// The factory closure builds a new client per call rather than sharing one
/// because a run may override the model and [`ApiClient::set_model`] takes
/// `&mut`. `settings.provider` picks the wire family exactly as `main.rs`
/// does — `new_for_provider` for an explicit provider, `new` otherwise — so a
/// factory-built client cannot drift from the parent's transport.
pub fn client_factory(
    settings: Settings,
    refresher: Option<CredentialRefresher>,
    signer: Option<Arc<dyn RequestSigner>>,
    session_id: Option<String>,
) -> ClientFactory {
    let kind = settings.provider;
    Arc::new(move || {
        let mut client = match kind {
            Some(kind) => ApiClient::new_for_provider(settings.clone(), kind)?,
            None => ApiClient::new(settings.clone())?,
        };
        if let Some(refresher) = &refresher {
            client.enable_oauth_refresh_with(refresher.clone());
        }
        if let Some(signer) = &signer {
            client.set_request_signer(signer.clone());
        }
        if let Some(session_id) = &session_id {
            client.set_session_id(session_id.clone());
        }
        Ok(client)
    })
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct ParentTurn {
    model: Option<String>,
    thinking_mode: Option<String>,
    budget: Option<u64>,
    effort: Option<String>,
    // A resolved auto has a source even when its level is absent. Historical
    // execution sidecars predate this field.
    #[serde(default)]
    effort_source: Option<String>,
}

impl ParentTurn {
    // Only standalone maintenance runners lack a resolved parent request.
    fn standalone() -> Self {
        use crate::model_runtime::EffortEnv;
        let mut parent = Self::default();
        if let Some(env) = EffortEnv::from_env() {
            parent.effort_source = Some("env".into());
            if let EffortEnv::Level(level) = env {
                parent.effort = Some(level);
            }
        }
        parent
    }

    fn thinking_disabled(&self) -> bool {
        self.thinking_mode.as_deref() == Some("disabled") || self.effort.as_deref() == Some("none")
    }

    fn pins_effort(&self) -> bool {
        matches!(
            self.effort_source.as_deref(),
            Some("managed_env" | "cli" | "session" | "env")
        )
    }

    fn restore_child(&mut self, saved: Self) {
        if self.thinking_disabled() {
            return;
        }
        // A saved none is normalized to a disabled switch on disk. Replaying it
        // here would erase an active, pinned level in into_child below.
        if self.pins_effort() && self.effort.is_some() && saved.thinking_disabled() {
            return;
        }
        // Only the live parent can pin a level. Preserve the child's original
        // selection (including auto) ahead of any changed agent definition.
        if !self.pins_effort() {
            self.effort = saved.effort;
            self.effort_source = Some("resume".into());
        }
        self.thinking_mode = saved.thinking_mode;
        self.budget = saved.budget;
    }

    fn into_child(mut self, model: String, child_effort: Option<&str>) -> Self {
        self.model = Some(model);
        if !self.thinking_disabled()
            && !self.pins_effort()
            && let Some(level) = child_effort
        {
            self.effort = Some(level.to_owned());
            self.effort_source = Some("agent".into());
        }
        if self.thinking_disabled() || crate::config::env_truthy("CLAUDE_CODE_DISABLE_THINKING") {
            self.thinking_mode = Some("disabled".into());
            self.budget = None;
            self.effort = None;
        }
        self
    }

    fn child_options(&self, tools: Vec<ToolDefinition>) -> RichOptions {
        RichOptions {
            tools,
            // `auto` masks the effort level, not the thinking switch or budget.
            thinking_mode: self.thinking_mode.clone(),
            thinking_budget_tokens: self.budget,
            reasoning_effort: self.effort.clone(),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod effort_inheritance_tests {
    use super::*;
    use crate::env_guard::EnvGuard;

    fn parent(source: &str, level: Option<&str>) -> ParentTurn {
        ParentTurn {
            model: Some("parent-model".into()),
            thinking_mode: Some("enabled".into()),
            budget: Some(8192),
            effort: level.map(str::to_owned),
            effort_source: Some(source.into()),
        }
    }

    #[test]
    fn resolved_parent_pins_the_level_or_auto_across_children() {
        let _env = EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_EFFORT_LEVEL", "low"),
            ("CLAUDE_CODE_DISABLE_THINKING", "0"),
        ]);
        for source in ["managed_env", "cli", "session", "env"] {
            for level in [Some("high"), None] {
                let child = parent(source, level).into_child("child".into(), Some("medium"));
                let nested = child.into_child("nested".into(), Some("low"));
                assert_eq!(nested.effort_source.as_deref(), Some(source));
                let options = nested.child_options(vec![]);
                assert_eq!(options.reasoning_effort.as_deref(), level, "{source}");
                assert_eq!(options.thinking_mode.as_deref(), Some("enabled"));
                assert_eq!(options.thinking_budget_tokens, Some(8192));
            }
        }
    }

    #[test]
    fn agent_choice_overrides_only_parent_defaults() {
        let _env = EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_EFFORT_LEVEL", "auto"),
            ("CLAUDE_CODE_DISABLE_THINKING", "0"),
        ]);
        for source in [
            "settings",
            "thinking",
            "agent",
            "resume",
            "provider_default",
        ] {
            let level = (source != "provider_default").then_some("medium");
            let inherited = parent(source, level).into_child("child".into(), None);
            assert_eq!(inherited.effort.as_deref(), level);
            let selected = parent(source, level).into_child("child".into(), Some("high"));
            assert_eq!(selected.effort.as_deref(), Some("high"));
            assert_eq!(selected.effort_source.as_deref(), Some("agent"));
        }
        let standalone = ParentTurn::standalone().into_child("child".into(), Some("high"));
        assert_eq!(standalone.effort, None);
        assert_eq!(standalone.effort_source.as_deref(), Some("env"));
    }

    #[test]
    fn active_live_pin_reopens_a_previously_disabled_child() {
        let _env = EnvGuard::remove("CLAUDE_CODE_DISABLE_THINKING");
        let saved = parent("cli", Some("none")).into_child("old".into(), Some("low"));
        assert!(saved.thinking_disabled());
        for source in ["managed_env", "cli", "session", "env"] {
            let mut live = parent(source, Some("high"));
            live.restore_child(saved.clone());
            let child = live.into_child("resumed".into(), None);
            assert_eq!(child.effort.as_deref(), Some("high"));
            assert_eq!(child.effort_source.as_deref(), Some(source));
            assert_eq!(child.thinking_mode.as_deref(), Some("enabled"));
            assert_eq!(child.budget, Some(8192));
        }
    }

    #[test]
    fn auto_and_fallback_preserve_a_saved_disabled_switch() {
        let _env = EnvGuard::remove("CLAUDE_CODE_DISABLE_THINKING");
        let saved = parent("cli", Some("none")).into_child("old".into(), None);
        for mut live in [parent("session", None), parent("settings", Some("medium"))] {
            live.restore_child(saved.clone());
            let child = live.into_child("resumed".into(), None);
            assert_eq!(child.thinking_mode.as_deref(), Some("disabled"));
            assert_eq!(child.effort, None);
            assert_eq!(child.budget, None);
        }
    }

    #[test]
    fn hard_close_survives_resume_and_child_selection() {
        let _env = EnvGuard::remove("CLAUDE_CODE_DISABLE_THINKING");
        let mut disabled = parent("managed_env", Some("high"));
        disabled.thinking_mode = Some("disabled".into());
        for mut current in [disabled, parent("settings", Some("none"))] {
            current.restore_child(parent("agent", Some("max")));
            let child = current.into_child("child".into(), Some("high"));
            let options = child.child_options(vec![]);
            assert_eq!(options.thinking_mode.as_deref(), Some("disabled"));
            assert_eq!(options.thinking_budget_tokens, None);
            assert_eq!(options.reasoning_effort, None);
        }
        let child = parent("settings", Some("high")).into_child("child".into(), Some("none"));
        assert_eq!(child.thinking_mode.as_deref(), Some("disabled"));
    }

    #[test]
    fn thinking_disable_environment_beats_managed_effort() {
        let _env = EnvGuard::set("CLAUDE_CODE_DISABLE_THINKING", "1");
        let mut live = parent("managed_env", Some("high"));
        live.restore_child(parent("cli", Some("none")));
        let child = live.into_child("child".into(), None);
        assert_eq!(child.thinking_mode.as_deref(), Some("disabled"));
        assert_eq!(child.budget, None);
        assert_eq!(child.effort, None);
    }

    #[test]
    fn old_sidecars_restore_auto_and_level_under_the_live_parent_policy() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("agent.jsonl");
        for level in [None, Some("low")] {
            let legacy = json!({"execution": {
                "model": "saved-model", "thinking_mode": "enabled", "budget": 4096,
                "effort": level
            }});
            std::fs::write(agent_metadata_path(&transcript), legacy.to_string()).unwrap();
            let saved = read_agent_metadata(&transcript).unwrap().execution.unwrap();
            assert_eq!(saved.effort_source, None);
            let mut current = parent("settings", Some("medium"));
            current.restore_child(saved.clone());
            assert_eq!(current.model.as_deref(), Some("parent-model"));
            assert_eq!(current.effort.as_deref(), level);
            assert_eq!(current.effort_source.as_deref(), Some("resume"));
            for source in ["managed_env", "cli", "session", "env"] {
                for selection in [Some("high"), None] {
                    let mut live = parent(source, selection);
                    live.restore_child(saved.clone());
                    assert_eq!(live.effort.as_deref(), selection);
                    assert_eq!(live.effort_source.as_deref(), Some(source));
                    assert_eq!(live.budget, Some(4096));
                }
            }
        }
    }
}

fn resolve_max_turns(
    requested: Option<u32>,
    fallback: Option<u32>,
    resource_cap: Option<u32>,
) -> Result<Option<u32>> {
    // The tighter bound wins. A request (an agent definition's `maxTurns`) must
    // not widen a cap the runner already installed: `AgentRunMonitor::begin_turn`
    // enforces the `ResourceLimits` cap as a hard error, so letting the request
    // win would replace the loop's truncation marker with a run failure on the
    // turn after the installed cap. The installed cap is kept separately from
    // `fallback` because `with_default_max_turns` can be called after
    // `with_agent_resource_limits`.
    // Request/definition precedence is unchanged (`requested.or(fallback)`); only
    // the installed RESOURCE cap may lower it. The fallback is a default, not a
    // hard ceiling, as its field documents.
    let max_turns = requested
        .or(fallback)
        .map(|value| resource_cap.map_or(value, |cap| value.min(cap)))
        .or(resource_cap);
    if max_turns == Some(0) {
        bail!("subagent max_turns must be greater than zero");
    }
    Ok(max_turns)
}

/// The production runner. Injected with
/// [`crate::tools::LocalTools::set_subagent_runner`].
pub struct SubagentRunnerImpl {
    settings: Settings,
    client_factory: Option<ClientFactory>,
    host: Arc<dyn SubagentToolHost>,
    /// Immutable configs only; live MCP clients are owned by each run/thread.
    mcp_entries: Vec<crate::mcp::McpServerEntry>,
    /// The parent session's workspace-trust verdict for `headersHelper`
    /// commands, so a subagent's reconnect runs a project/local helper under
    /// the same gate the parent did.
    headers_helper: crate::mcp::HeadersHelperContext,
    /// Parent-selected transcript root: the native data directory for persistent
    /// sessions, or this live session's private temporary directory.
    data_dir: PathBuf,
    /// Fallback turn cap when [`SubagentRequest::max_turns`] is `None`.
    /// `None` means unbounded, matching `query.ts:1705`'s
    /// `if (maxTurns && ...)`.
    default_max_turns: Option<u32>,
    /// The `ResourceLimits::max_turns` the installed runtime monitor enforces.
    /// Kept apart from [`Self::default_max_turns`] so calling
    /// [`Self::with_default_max_turns`] afterwards cannot widen the monitor's
    /// hard cap (see [`resolve_max_turns`]).
    resource_max_turns: Option<u32>,
    parent_turn: Mutex<Option<ParentTurn>>,
    model_routes: AgentModelRoutes,
    /// A resumed conversation uses the saved deployment literally, bypassing
    /// selector/alias resolution. Policy validation still uses the live route.
    resumed_model: Option<String>,
    cancel: Option<CancelProbe>,
    /// Extra destination every appended transcript line is mirrored to, set by
    /// [`SubagentRunnerImpl::spawn_background`] to the background handle's
    /// `output_file`. Legacy's task output file for a `local_agent` is a
    /// symlink to the agent transcript (`initTaskOutputAsSymlink`, see the
    /// module doc), so the same bytes land in both places; Windows cannot
    /// portably create that symlink, so the line is appended to each file.
    output_mirror: Option<PathBuf>,
    /// Destination for the terminal `<task-notification>`. `None` until the
    /// orchestrator installs one (see [`TaskNotificationSink`]).
    notification_sink: Option<TaskNotificationSink>,
    /// The session/agent hook set every child tool call fires through
    /// (`PreToolUse` / `PostToolUse` / `PostToolUseFailure`). `None` until the
    /// session installs one with [`SubagentRunnerImpl::with_process_hooks`],
    /// which is the "no hooks configured" state and leaves the loop exactly as
    /// it was.
    ///
    /// Legacy has no equivalent field: `runAgent` shares
    /// `toolUseContext.options.hooks` with the parent (`runAgent.ts:449`), and
    /// every `execute*Hooks` call reads the process-global session hook set, so
    /// a child's tool call fires the same hooks the parent's would. This runner
    /// is handed a snapshot instead, and [`SubagentRunnerImpl::for_background`]
    /// carries it onto the detached thread — before that, a background run had
    /// no hook set at all and its tool calls fired nothing.
    hooks: Option<crate::hooks::ProcessHooks>,
    /// Lifecycle, resource, health and diagnostics state shared by inline and
    /// background runs.
    runtime_monitor: Arc<Mutex<crate::agent_diagnostics::AgentRuntimeMonitor>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SubagentRunnerImpl {
    pub fn new(settings: Settings, host: Arc<dyn SubagentToolHost>, data_dir: PathBuf) -> Self {
        Self {
            settings,
            client_factory: None,
            host,
            mcp_entries: Vec::new(),
            headers_helper: crate::mcp::HeadersHelperContext::untrusted(),
            data_dir,
            default_max_turns: None,
            resource_max_turns: None,
            parent_turn: Mutex::new(None),
            model_routes: AgentModelRoutes::default(),
            resumed_model: None,
            cancel: None,
            output_mirror: None,
            notification_sink: None,
            hooks: None,
            runtime_monitor: Arc::new(Mutex::new(
                crate::agent_diagnostics::AgentRuntimeMonitor::new(),
            )),
        }
    }

    pub fn with_mcp_servers(mut self, entries: Vec<crate::mcp::McpServerEntry>) -> Self {
        self.mcp_entries = entries;
        self
    }

    /// Carry the parent session's `headersHelper` trust verdict into every
    /// subagent connection.
    pub fn with_headers_helper_context(
        mut self,
        context: crate::mcp::HeadersHelperContext,
    ) -> Self {
        self.headers_helper = context;
        self
    }

    pub fn with_client_factory(mut self, factory: ClientFactory) -> Self {
        self.client_factory = Some(factory);
        self
    }

    pub fn with_default_max_turns(mut self, max_turns: Option<u32>) -> Self {
        self.default_max_turns = max_turns;
        self
    }

    pub(crate) fn with_model_routes(mut self, routes: AgentModelRoutes) -> Self {
        self.model_routes = routes;
        self
    }

    fn parent_turn(&self) -> ParentTurn {
        self.parent_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(ParentTurn::standalone)
    }

    pub fn with_cancel(mut self, cancel: CancelProbe) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Mirror every appended transcript line to `path` as well (see the
    /// `output_mirror` field). [`SubagentRunnerImpl::spawn_background`] is the
    /// production caller.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_output_mirror(mut self, path: PathBuf) -> Self {
        self.output_mirror = Some(path);
        self
    }

    /// Install the queue a finished background run notifies through (see
    /// [`TaskNotificationSink`]). The production sink closes over the session's
    /// `TurnQueue` and calls `enqueue_task_notification(value, None)`.
    pub fn with_notification_sink(mut self, sink: TaskNotificationSink) -> Self {
        self.notification_sink = Some(sink);
        self
    }

    /// Install the session hook set a child's tool calls fire through.
    ///
    /// Legacy's `runAgent` passes the parent's `hooks` on the child's
    /// `toolUseContext` (`runAgent.ts:449`) and the hook executor reads the
    /// process-global session store, so a child's `PreToolUse`/`PostToolUse`
    /// events are the SAME hooks the parent's turn runs. The Rust session keeps
    /// its hook set on `ToolRegistry::hooks`, so the orchestrator hands a clone
    /// here (`main.rs::install_child_runner`).
    ///
    /// The snapshot is per runner, not per call: hooks added to the registry
    /// after install (a `/reload-plugins` swap) reach new runs only when the
    /// install call is repeated, which `install_child_runner`'s call sites do.
    pub fn with_process_hooks(mut self, hooks: crate::hooks::ProcessHooks) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// Configure the limits enforced by the production runtime monitor. The
    /// monitor's `max_turns` also becomes the runner's turn fallback: without
    /// that, `begin_turn` enforces the cap as a hard error on the turn after it
    /// while the loop, which only knows `default_max_turns`, keeps going. When a
    /// fallback is already installed the tighter of the two is kept, so this
    /// call can never widen one. The request's own `max_turns` is still resolved
    /// separately because output-token recovery does not consume a requested
    /// turn; [`resolve_max_turns`] takes the tighter of the two as well.
    pub fn with_agent_resource_limits(
        mut self,
        limits: crate::agent_execution::ResourceLimits,
    ) -> Self {
        if let Some(cap) = limits.max_turns {
            self.resource_max_turns = Some(
                self.resource_max_turns
                    .map_or(cap, |current| current.min(cap)),
            );
            self.default_max_turns = Some(
                self.default_max_turns
                    .map_or(cap, |current| current.min(cap)),
            );
        }
        self.runtime_monitor = Arc::new(Mutex::new(
            crate::agent_diagnostics::AgentRuntimeMonitor::new().with_resource_limits(limits),
        ));
        self
    }

    /// The latest text diagnostic for a completed or failed run.
    pub fn agent_diagnostics_text(&self, agent_id: &str) -> Option<String> {
        self.runtime_monitor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_diagnostics(agent_id)
            .map(str::to_owned)
    }

    /// System-wide metrics/health summary for all runs observed by this runner.
    pub fn agent_system_summary(&self) -> String {
        self.runtime_monitor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .system_summary()
    }

    /// A copy of this runner for one detached background run, carrying the
    /// host, client factory, credential plumbing and cancel probe, with the
    /// handle's output file installed as the transcript mirror.
    fn for_background(&self, output_file: PathBuf) -> SubagentRunnerImpl {
        SubagentRunnerImpl {
            settings: self.settings.clone(),
            client_factory: self.client_factory.clone(),
            host: self.host.clone(),
            mcp_entries: self.mcp_entries.clone(),
            headers_helper: self.headers_helper,
            data_dir: self.data_dir.clone(),
            default_max_turns: self.default_max_turns,
            resource_max_turns: self.resource_max_turns,
            parent_turn: Mutex::new(Some(self.parent_turn())),
            model_routes: self.model_routes.clone(),
            resumed_model: self.resumed_model.clone(),
            cancel: self.cancel.clone(),
            output_mirror: Some(output_file),
            notification_sink: self.notification_sink.clone(),
            // The detached run fires the same hook set the inline one would;
            // without this the background thread had no hooks at all.
            hooks: self.hooks.clone(),
            runtime_monitor: Arc::clone(&self.runtime_monitor),
        }
    }

    fn build_client(&self, request: &SubagentRequest, parent: &ParentTurn) -> Result<ApiClient> {
        let client = match &self.client_factory {
            Some(factory) => factory()?,
            // Without a factory the runner can only rebuild from `Settings`,
            // but it still selects the wire family the way `main.rs` does, so
            // a Bedrock/Vertex session does not silently come back as an
            // Anthropic transport.
            None => match self.settings.provider {
                Some(kind) => ApiClient::new_for_provider(self.settings.clone(), kind)?,
                None => ApiClient::new(self.settings.clone())?,
            },
        };
        let parent_model = parent.model.clone().unwrap_or_else(|| client.model());
        let model = if let Some(saved) = &self.resumed_model {
            self.model_routes.select_exact(
                saved,
                &parent_model,
                client.provider(),
                &self.settings.state_dir,
            )?
        } else {
            self.model_routes.select(
                request.model_tier,
                request.model.as_deref(),
                request.model_from_agent_selector,
                &parent_model,
                client.provider(),
                &self.settings.state_dir,
            )?
        };
        if model != client.model() {
            client.set_model(model)?;
        }
        Ok(client)
    }

    fn transcript_path(&self, request: &SubagentRequest) -> PathBuf {
        legacy_project_dir(&self.native_root(), &request.cwd)
            .join(format!("{}.jsonl", request.agent_id))
    }

    /// The native root as `session_jsonl::append_entry` will canonicalize it.
    /// On Windows `fs::canonicalize` returns the `\\?\`-prefixed long form, and
    /// a destination path built from the short (8.3) form of the same
    /// directory would fail the containment check, so the writer's own root is
    /// used to build the destination as well.
    fn native_root(&self) -> PathBuf {
        std::fs::canonicalize(&self.data_dir).unwrap_or_else(|_| self.data_dir.clone())
    }

    fn cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|probe| probe())
    }
}

/// The `ToolSearch` pool for one child request.
///
/// The projection is [`crate::tools::searchable_tool`], the same one the
/// parent's turn loop uses, so a definition's legacy `searchHint` reaches the
/// child's `ToolSearch` scoring too. A blanket-denied tool is not searchable.
fn child_search_pool(
    definitions: &[ToolDefinition],
    deferred: &std::collections::HashSet<String>,
    policy: &Permissions,
) -> Vec<crate::tools::tool_search::SearchableTool> {
    definitions
        .iter()
        .filter(|tool| !policy.is_blanket_denied(&tool.name))
        .map(|tool| crate::tools::searchable_tool(tool, deferred.contains(&tool.name)))
        .collect()
}

fn restrict_request_tool_names(
    requested: &[String],
    parent_advertised_tools: Option<&[String]>,
    access_mode: crate::agents::SubagentAccessMode,
) -> Vec<String> {
    requested
        .iter()
        .filter(|name| {
            parent_advertised_tools.is_none_or(|pool| {
                let wanted = canonical_tool_name(name);
                pool.iter()
                    .any(|allowed| canonical_tool_name(allowed) == wanted)
            })
        })
        .filter(|name| access_mode.allows_tool(name))
        .cloned()
        .collect()
}

fn request_tool_names(request: &SubagentRequest) -> Vec<String> {
    restrict_request_tool_names(
        &request.tools,
        request.parent_advertised_tools.as_deref(),
        request.access_mode,
    )
}

/// Finish the tool-result pairing for a batch that stopped after one or more
/// calls had already run. Hooks and cancellation can stop the loop between
/// calls, but the assistant turn still has to be persisted with one result for
/// every tool use so a later resume does not replay an already executed call.
/// Match by id instead of assuming result order or counting unrelated content
/// blocks. A lazy instruction attachment or tool-reference block may already
/// be in results when settlement begins.
fn append_unexecuted_tool_placeholders(results: &mut Vec<ContentBlock>, tool_calls: &[ToolCall]) {
    let answered: BTreeSet<String> = results
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult(result) => Some(result.id.clone()),
            ContentBlock::ToolReferences { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    for call in tool_calls {
        if !answered.contains(&call.id) {
            results.push(ContentBlock::ToolResult(ToolResult::failure(
                &call.id,
                "not executed: subagent batch settled early (post-tool hook failure or cancellation); completed results above are preserved",
            )));
        }
    }
}

fn cap_by_access_mode(
    mode: crate::agents::SubagentAccessMode,
    tool_name: &str,
    decision: PermissionDecision,
) -> PermissionDecision {
    if mode.allows_tool(tool_name) {
        decision
    } else {
        PermissionDecision::Deny
    }
}

#[cfg(test)]
mod access_mode_tests {
    use super::*;

    #[test]
    fn subagent_transcript_appends_only_in_native_data_under_a_shared_home() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codeness");
        let _env = crate::env_guard::EnvGuard::set_multiple(&[
            ("CODENESS_CONFIG_DIR", home.to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", home.to_str().unwrap()),
        ]);
        let data = home.join("data");
        let cwd = temp.path().join("workspace");
        let path = agent_transcript_path_for(&data, &cwd, "agent-test");
        let mut chain = TranscriptChain::open(data.clone(), path.clone(), None, "agent-test");
        chain
            .append_text(EntryKind::User, "user", "first", &cwd)
            .unwrap();
        chain
            .append_text(EntryKind::Assistant, "assistant", "second", &cwd)
            .unwrap();
        let transcript = crate::session_jsonl::read_transcript(&path).unwrap();
        assert_eq!(transcript.entries.len(), 2);

        let legacy = agent_transcript_path_for(&home, &cwd, "agent-test");
        for root in [&home, &data, &home.join("projects")] {
            assert!(append_line(root, &legacy, b"{}\n").is_err());
        }
        assert!(append_line(&home, &path, b"{}\n").is_err());
        assert!(append_line(&data, &data.join("../projects/escape.jsonl"), b"{}\n").is_err());
        assert!(!legacy.exists());
    }

    #[test]
    fn read_only_capability_filters_process_edit_and_mcp_tools_before_connect() {
        let tools = [
            "Read",
            "Glob",
            "Grep",
            "Bash",
            "PowerShell",
            "Edit",
            "Write",
            "mcp__fs__write_file",
            "ToolSearch",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        let names =
            restrict_request_tool_names(&tools, None, crate::agents::SubagentAccessMode::ReadOnly);
        assert_eq!(names, ["Read", "Glob", "Grep"]);
    }

    #[test]
    fn dispatch_capability_overrides_allow_decisions_only_for_read_only_requests() {
        for tool in [
            "Read",
            "Glob",
            "Grep",
            "Bash",
            "PowerShell",
            "Edit",
            "Write",
            "mcp__fs__write_file",
            "ToolSearch",
        ] {
            let decision = cap_by_access_mode(
                crate::agents::SubagentAccessMode::ReadOnly,
                tool,
                PermissionDecision::Allow,
            );
            let should_allow = matches!(tool, "Read" | "Glob" | "Grep");
            assert_eq!(
                decision == PermissionDecision::Allow,
                should_allow,
                "{tool}"
            );
        }
        for tool in ["Read", "Bash", "mcp__fs__write_file", "Edit"] {
            assert_eq!(
                cap_by_access_mode(
                    crate::agents::SubagentAccessMode::Standard,
                    tool,
                    PermissionDecision::Allow
                ),
                PermissionDecision::Allow,
                "standard access must preserve existing tool behavior for {tool}"
            );
        }
    }
}

/// Fire one tool event through the run's hook set.
///
/// The payload is [`crate::hooks::payload`], the same builder the parent's
/// `main.rs::run_tool_hook` uses, so a hook configured once sees the same
/// `tool_name` / `tool_input` document whether the call came from the parent or
/// from a child. The structured-output `hook_started`/`hook_response` frames are
/// the parent's to emit: a subagent has no `--output-format stream-json` stream
/// of its own.
///
/// A hook error is returned to the caller rather than swallowed: a cancelled or
/// timed-out `PreToolUse` batch must not silently let the call run.
fn run_child_tool_hook(
    hooks: &crate::hooks::ProcessHooks,
    event: crate::hooks::HookEvent,
    call: &ToolCall,
    value: Value,
    cancelled: &AtomicBool,
) -> Result<(
    crate::hooks::HookOutcome,
    Option<crate::hooks::HookPermissionResult>,
)> {
    let payload = match event {
        crate::hooks::HookEvent::PostToolUse | crate::hooks::HookEvent::PostToolUseFailure => {
            crate::hooks::post_tool_payload(event, call, value)
        }
        _ => crate::hooks::payload(event, &call.name, &call.id, value),
    };
    let result = hooks.run_result(
        event,
        &payload,
        &crate::hooks::HookContext {
            cancelled,
            timeout: std::time::Duration::ZERO,
        },
    )?;
    Ok((
        result.to_outcome(event, &payload),
        result.permission_result(),
    ))
}

/// `main.rs::tool_requires_interaction` for a child call: the two built-ins that
/// need an answer from a human, so a bare hook `allow` does not satisfy them
/// (`src/services/tools/toolHooks.ts:344`).
fn child_tool_requires_interaction(tool_name: &str) -> bool {
    matches!(tool_name, "AskUserQuestion" | "ExitPlanMode")
}

/// Own the monitor that interrupts a blocking tool without cancelling the run.
struct ToolTimeout {
    done: Arc<AtomicBool>,
    monitor: Option<std::thread::JoinHandle<()>>,
}

impl ToolTimeout {
    fn run<T>(
        duration: Duration,
        run_cancelled: &Arc<AtomicBool>,
        execute: impl FnOnce(&AtomicBool) -> T,
    ) -> Result<T, String> {
        // The executor can finish before the monitor gets its first timeslice.
        // Charge startup time and check the same clock on both sides of the call.
        let started = Instant::now();
        let timed_out = || format!("tool execution timed out after {duration:?}");
        let check_start = || {
            if run_cancelled.load(Ordering::Acquire) {
                Err("tool execution cancelled".to_owned())
            } else if started.elapsed() >= duration {
                Err(timed_out())
            } else {
                Ok(())
            }
        };
        check_start()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let thread_done = Arc::clone(&done);
        let thread_cancelled = Arc::clone(&cancelled);
        let parent = Arc::clone(run_cancelled);
        let monitor = std::thread::Builder::new()
            .spawn(move || {
                while !thread_done.load(Ordering::Acquire) {
                    let remaining = duration.saturating_sub(started.elapsed());
                    if parent.load(Ordering::Acquire) || remaining.is_zero() {
                        thread_cancelled.store(true, Ordering::Release);
                        break;
                    }
                    std::thread::park_timeout(remaining.min(Duration::from_millis(20)));
                }
            })
            .map_err(|error| format!("could not start tool timeout monitor: {error}"))?;
        let _guard = Self {
            done,
            monitor: Some(monitor),
        };
        check_start()?;
        let output = execute(&cancelled);
        if started.elapsed() >= duration && !run_cancelled.load(Ordering::Acquire) {
            return Err(timed_out());
        }
        Ok(output)
    }
}

impl Drop for ToolTimeout {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(thread) = self.monitor.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// The per-tool budget, capped by the run's own deadline. A configured
/// five-minute tool timeout must not let one call outlive a run whose
/// `max_duration` expires in five seconds.
fn effective_tool_timeout(
    monitor: &crate::agent_diagnostics::AgentRunMonitor,
) -> std::time::Duration {
    let configured = monitor.tool_timeout();
    monitor
        .time_remaining()
        .map_or(configured, |remaining| configured.min(remaining))
}

/// The widest parallel batch the child starts, matching the parent's
/// `DispatchOptions::default().max_parallel` (legacy `getMaxToolUseConcurrency`).
/// A wider group would only queue on the executor's own core count without
/// shortening the wall clock.
const SUBAGENT_MAX_PARALLEL: usize = 4;
const MAX_CONSECUTIVE_CHILD_COMPACTIONS: u32 = 3;

/// A maximal run of batchable, allowed calls starting at `start`, or `None` if
/// the call at `start` must run serially.
///
/// This is the child's `partitionToolCalls`: it groups only calls that are ALL
/// of `is_parallel_batchable`, advertised, local (not MCP) and permitted
/// (`Allow`). Anything else — `Bash`, `Edit`, `Write`, an `AskUserQuestion`, a
/// denied call — ends the run, so the serial arms keep their existing
/// semantics for every non-read tool.
///
/// Three conditions keep the whole batch serial:
/// * a child tool-execution hook is configured: `PreToolUse`/
///   `PostToolUse`/`PostToolUseFailure` run per call, and a batch completes out
///   of model order, so the serial arm is the only one that preserves hook order;
/// * the host has no fork seam ([`SubagentToolHost::supports_parallel`]):
///   threads that all queue on one lock buy no concurrency;
/// * a call is an MCP tool: only local read tools are batchable, and an MCP
///   worker would need the loop's `&mut ChildMcp`.
///
/// The first call (`actual`) was already hooked and decided by the caller; the
/// rest are re-checked here against the same policy the serial arm would use.
fn parallel_run(
    calls: &[ToolCall],
    start: usize,
    actual: &ToolCall,
    decision: PermissionDecision,
    policy: &Permissions,
    host_has_policy: bool,
    host: &dyn SubagentToolHost,
    all_definitions: &[ToolDefinition],
    child_mcp: Option<&child_mcp::ChildMcp>,
    hooks: Option<&crate::hooks::ProcessHooks>,
    access_mode: crate::agents::SubagentAccessMode,
) -> Option<(usize, Vec<ToolCall>)> {
    let is_advertised = |name: &str| all_definitions.iter().any(|tool| tool.name == name);
    let is_mcp = |name: &str| {
        child_mcp.is_some_and(|mcp| mcp.definitions.iter().any(|tool| tool.name == name))
    };
    if hooks.is_some_and(crate::hooks::ProcessHooks::has_child_tool_execution_hooks)
        || !host.supports_parallel()
        || !is_advertised(&actual.name)
        || is_mcp(&actual.name)
        || decision != PermissionDecision::Allow
        || !is_parallel_batchable(&actual.name)
    {
        return None;
    }
    let allowed = |candidate: &ToolCall| {
        // Batchable + local + advertised are preconditions. An unadvertised
        // name must go through the serial arm, which answers it with the
        // `No such tool available` result the model needs.
        if !is_parallel_batchable(&candidate.name)
            || !is_advertised(&candidate.name)
            || is_mcp(&candidate.name)
            || !access_mode.allows_tool(&candidate.name)
        {
            return false;
        }
        // Replay the serial arm's decision chain for this call, in its order:
        // blanket deny first, the policy when one is installed, else the host's
        // verdict. Hook composition was already excluded by the tool-hook gate
        // above.
        if policy.is_blanket_denied(&candidate.name) {
            return false;
        }
        let decision = if host_has_policy {
            policy.decide_call(candidate, &PermissionContext::default())
        } else {
            host.permission_decision(candidate)
        };
        if decision != PermissionDecision::Allow {
            return false;
        }
        // The serial arm re-reads the live parent policy for every call. The
        // parallel arm used the policy snapshot taken before the batch, so a
        // mode tightening while this turn was running could let a later call
        // in the same batch through. Stop the group at that call and let the
        // serial arm produce the ordinary denial result.
        if let Some(parent) = host.live_parent_policy()
            && parent.decide_call(candidate, &PermissionContext::default())
                != PermissionDecision::Allow
        {
            return false;
        }
        true
    };
    let mut end = start + 1;
    while end < calls.len() && allowed(&calls[end]) {
        end += 1;
    }
    // A single call gains nothing from a worker (and would pay a thread start),
    // so it falls through to the serial arm.
    if end - start < 2 {
        return None;
    }
    Some((end, calls[start..end].to_vec()))
}

struct ParallelToolResult {
    result: ToolResult,
    notes: Vec<Vec<ContentBlock>>,
    /// Only attempted calls consume the execution budget, including failures.
    elapsed: Option<Duration>,
}

impl ParallelToolResult {
    fn skipped(call: &ToolCall) -> Self {
        Self {
            result: ToolResult::failure(&call.id, "not executed: subagent run cancelled"),
            notes: Vec::new(),
            elapsed: None,
        }
    }
}

fn execute_parallel_tool(
    host: &dyn SubagentToolHost,
    call: &ToolCall,
    cancel: &CancellationToken,
    cancellation_flag: &Arc<AtomicBool>,
    monitor: &crate::agent_diagnostics::AgentRunMonitor,
) -> (ToolResult, Vec<Vec<ContentBlock>>) {
    ToolTimeout::run(effective_tool_timeout(monitor), cancellation_flag, |flag| {
        host.execute_parallel(call, &|| {
            cancellation_flag.load(Ordering::Acquire)
                || cancel.is_cancelled()
                || flag.load(Ordering::Acquire)
        })
    })
    .unwrap_or_else(|error| (ToolResult::failure(&call.id, error), Vec::new()))
}

/// Join each bounded group in model order. The worker owns its clock so time
/// spent waiting for a sibling or an earlier group never enters its metrics.
fn parallel_batch(
    calls: &[ToolCall],
    cancelled: &(impl Fn() -> bool + Sync),
    execute: &(impl Fn(&ToolCall) -> (ToolResult, Vec<Vec<ContentBlock>>) + Sync),
    now: &(impl Fn() -> Instant + Sync),
) -> Vec<ParallelToolResult> {
    let mut out = Vec::with_capacity(calls.len());
    for chunk in calls.chunks(SUBAGENT_MAX_PARALLEL) {
        let mut stopped = false;
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(chunk.len());
            for call in chunk {
                if cancelled() {
                    stopped = true;
                    break;
                }
                handles.push(scope.spawn(move || {
                    // Cancellation may have raced the spawn. Avoid creating
                    // either a timeout monitor or a host fork in that case.
                    if cancelled() {
                        return ParallelToolResult::skipped(call);
                    }
                    let started = now();
                    let output =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(call)));
                    let elapsed = now().duration_since(started);
                    let (result, notes) = output.unwrap_or_else(|_| {
                        (
                            ToolResult::failure(
                                &call.id,
                                "tool execution panicked on a parallel worker",
                            ),
                            Vec::new(),
                        )
                    });
                    ParallelToolResult {
                        result,
                        notes,
                        elapsed: Some(elapsed),
                    }
                }));
            }
            for (call, handle) in chunk.iter().zip(handles) {
                out.push(handle.join().unwrap_or_else(|_| ParallelToolResult {
                    result: ToolResult::failure(&call.id, "parallel worker panicked"),
                    notes: Vec::new(),
                    elapsed: None,
                }));
            }
        });
        if stopped {
            break;
        }
    }
    out.extend(calls[out.len()..].iter().map(ParallelToolResult::skipped));
    out
}

#[cfg(test)]
mod parallel_batch_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn exhausted_tool_budget_skips_execution_without_cancelling_the_next_call() {
        let run_flag = Arc::new(AtomicBool::new(false));
        let result = ToolTimeout::run(Duration::ZERO, &run_flag, |_| {
            panic!("an expired tool must not start");
        });
        assert!(result.unwrap_err().contains("timed out"));
        assert!(!run_flag.load(Ordering::Acquire));
        let next = ToolTimeout::run(Duration::from_secs(60), &run_flag, |flag| {
            flag.load(Ordering::Acquire)
        });
        assert_eq!(next, Ok(false));
        assert_eq!(Arc::strong_count(&run_flag), 1);
    }

    #[test]
    fn cancellation_takes_precedence_over_an_exhausted_tool_budget() {
        let run_flag = Arc::new(AtomicBool::new(true));
        let result = ToolTimeout::run(Duration::ZERO, &run_flag, |_| {
            panic!("a cancelled tool must not start");
        });
        assert_eq!(result.unwrap_err(), "tool execution cancelled");
    }

    fn calls(count: usize) -> Vec<ToolCall> {
        (0..count)
            .map(|index| ToolCall {
                id: index.to_string(),
                name: "Read".to_owned(),
                input: Value::Null,
            })
            .collect()
    }

    #[test]
    fn cancellation_stops_spawning_and_pairs_every_call_in_order() {
        let calls = calls(2 * SUBAGENT_MAX_PARALLEL + 1);
        let dispatcher = std::thread::current().id();
        for allowed in [0, SUBAGENT_MAX_PARALLEL] {
            let cancelled = AtomicBool::new(allowed == 0);
            let workers = AtomicUsize::new(0);
            let attempts = AtomicUsize::new(0);
            let results = parallel_batch(
                &calls,
                &|| {
                    // Count even workers that exit before invoking the tool.
                    if std::thread::current().id() != dispatcher {
                        workers.fetch_add(1, Ordering::Relaxed);
                    }
                    cancelled.load(Ordering::Acquire)
                },
                &|call| {
                    if attempts.fetch_add(1, Ordering::Relaxed) + 1 == allowed {
                        cancelled.store(true, Ordering::Release);
                    }
                    (
                        ToolResult::success(&call.id, "done"),
                        vec![vec![ContentBlock::Text(call.id.clone())]],
                    )
                },
                &Instant::now,
            );
            assert_eq!(workers.load(Ordering::Relaxed), allowed);
            assert_eq!(attempts.load(Ordering::Relaxed), allowed);
            assert_eq!(results.len(), calls.len());
            for (index, slot) in results.iter().enumerate() {
                let id = &calls[index].id;
                assert_eq!(&slot.result.id, id);
                assert_eq!(slot.elapsed.is_some(), index < allowed);
                assert_eq!(slot.result.is_error, index >= allowed);
                if index < allowed {
                    assert_eq!(slot.notes, vec![vec![ContentBlock::Text(id.clone())]]);
                } else {
                    assert!(slot.result.content.contains("cancelled"));
                    assert!(slot.notes.is_empty());
                }
            }
        }
    }

    #[test]
    fn cancellation_between_spawn_and_worker_entry_skips_execution() {
        let dispatcher = std::thread::current().id();
        let results = parallel_batch(
            &calls(1),
            &|| std::thread::current().id() != dispatcher,
            &|call| (ToolResult::success(&call.id, "ran"), Vec::new()),
            &Instant::now,
        );
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].result.id, "0");
        assert!(results[0].result.is_error);
        assert!(results[0].result.content.contains("cancelled"));
        assert_eq!(results[0].elapsed, None);
    }

    #[test]
    fn each_worker_reports_its_own_duration_and_reaps_its_timeout_on_panic() {
        // A local clock makes both sibling and cross-chunk timings deterministic.
        thread_local! {
            static ELAPSED: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
        }
        let base = Instant::now();
        let run_flag = Arc::new(AtomicBool::new(false));
        let calls = calls(SUBAGENT_MAX_PARALLEL + 1);
        let results = parallel_batch(
            &calls,
            &|| false,
            &|call| {
                ToolTimeout::run(Duration::from_secs(60), &run_flag, |_| {
                    let index = call.id.parse::<u64>().unwrap();
                    ELAPSED.set(Duration::from_millis(100 - index));
                    if index == 1 {
                        panic!("test tool panic");
                    }
                    (ToolResult::success(&call.id, "done"), Vec::new())
                })
                .unwrap()
            },
            &|| base + ELAPSED.get(),
        );
        assert_eq!(Arc::strong_count(&run_flag), 1);
        assert_eq!(results.len(), calls.len());
        for (index, slot) in results.iter().enumerate() {
            assert_eq!(slot.result.id, calls[index].id);
            assert_eq!(
                slot.elapsed,
                Some(Duration::from_millis(100 - index as u64))
            );
            assert_eq!(slot.result.is_error, index == 1);
        }
        assert!(results[1].result.content.contains("panicked"));
    }
}

impl SubagentRunner for SubagentRunnerImpl {
    fn loads_initial_instructions(&self) -> bool {
        self.host.initial_instructions_are_authoritative()
    }

    fn set_parent_turn(&self, model: String, options: &RichOptions, effort_source: &'static str) {
        *self
            .parent_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ParentTurn {
            model: Some(model),
            thinking_mode: options.thinking_mode.clone(),
            budget: options.thinking_budget_tokens,
            effort: options.reasoning_effort.clone(),
            effort_source: Some(effort_source.to_owned()),
        });
    }

    fn run(&self, request: &SubagentRequest) -> Result<SubagentOutcome> {
        self.run_with_grants(request, &[])
    }

    fn run_with_cancel(
        &self,
        request: &SubagentRequest,
        cancel: &CancellationToken,
    ) -> Result<SubagentOutcome> {
        self.run_with_seed(request, &[], None, Some(cancel))
    }

    /// Run a forked skill's child with its `allowed-tools` pre-granted.
    ///
    /// Legacy applies the grant to the child's `alwaysAllowRules.command`
    /// (`createGetAppStateWithAllowedTools`, `forkedAgent.ts:147-171`), which
    /// is the same policy fold `Permissions::with_grants` performs for the
    /// inline skill path. The grant is added before the first turn and before
    /// `request.permission_mode` is layered on, so a mode that denies still
    /// wins — grants never deny and never widen the resolved tool pool.
    fn run_with_grants(
        &self,
        request: &SubagentRequest,
        granted_tools: &[String],
    ) -> Result<SubagentOutcome> {
        self.run_with_seed(request, granted_tools, None, None)
    }

    fn run_with_grants_and_cancel(
        &self,
        request: &SubagentRequest,
        granted_tools: &[String],
        cancel: &CancellationToken,
    ) -> Result<SubagentOutcome> {
        self.run_with_seed(request, granted_tools, None, Some(cancel))
    }
}

impl SubagentRunnerImpl {
    /// The shared child loop. `seed` is `Some` only for a `SendMessage`
    /// in-process resume: it supplies the prior sidechain turns and the
    /// reconstructed replacement state that has to be re-applied to every
    /// request copy before the first provider call.
    fn run_with_seed(
        &self,
        request: &SubagentRequest,
        granted_tools: &[String],
        seed: Option<ResumedSeed>,
        foreground_cancel: Option<&CancellationToken>,
    ) -> Result<SubagentOutcome> {
        let cancelled =
            || self.cancelled() || foreground_cancel.is_some_and(CancellationToken::is_cancelled);
        if cancelled() {
            return Err(cancelled_run());
        }
        let max_turns = resolve_max_turns(
            request.max_turns,
            self.default_max_turns,
            self.resource_max_turns,
        )?;
        let monitor =
            crate::agent_diagnostics::AgentRuntimeMonitor::start(&self.runtime_monitor, request)?;
        let result = self.run_with_seed_inner(
            request,
            granted_tools,
            seed,
            foreground_cancel,
            max_turns,
            &monitor,
        );
        match result {
            Ok(outcome) => {
                let report = monitor.finish(
                    crate::agent_diagnostics::AgentTerminalOutcome::Completed,
                    None,
                )?;
                if let Some(cleanup_error) = report.cleanup_error {
                    bail!("subagent completed but lifecycle cleanup failed: {cleanup_error}");
                }
                Ok(outcome)
            }
            Err(error) => {
                // The deadline forces a failed termination even though the
                // cancellation probe also fires while it is exceeded; keep the
                // two classifications separate so a caller can tell them apart.
                let timed_out = monitor.is_timed_out();
                let externally_cancelled = cancelled();
                if externally_cancelled {
                    monitor.cancel();
                }
                monitor.record_error("agent_execution", &format!("{error:#}"));
                let outcome = if externally_cancelled && !timed_out {
                    crate::agent_diagnostics::AgentTerminalOutcome::Cancelled
                } else {
                    crate::agent_diagnostics::AgentTerminalOutcome::Failed
                };
                let report = monitor.finish(outcome, Some(format!("{error:#}")));
                if let Err(settlement_error) = report {
                    let message = format!(
                        "agent lifecycle settlement also failed: {settlement_error:#}; {error:#}"
                    );
                    return Err(if timed_out {
                        timed_out_run().context(message)
                    } else {
                        error.context(message)
                    });
                }
                if timed_out {
                    // Surface the deadline as the typed timeout even when the
                    // inner error came from the cancellation token, which would
                    // otherwise classify as a user cancellation.
                    return Err(timed_out_run().context(format!("{error:#}")));
                }
                Err(error)
            }
        }
    }

    fn run_with_seed_inner(
        &self,
        request: &SubagentRequest,
        granted_tools: &[String],
        seed: Option<ResumedSeed>,
        foreground_cancel: Option<&CancellationToken>,
        max_turns: Option<u32>,
        monitor: &crate::agent_diagnostics::AgentRunMonitor,
    ) -> Result<SubagentOutcome> {
        let cancelled =
            || self.cancelled() || foreground_cancel.is_some_and(CancellationToken::is_cancelled);
        let is_resumed = seed.is_some();
        let (resumed_messages, mut budget_state, mut budget, hook_contexts) = match seed {
            Some(seed) => (seed.messages, seed.state, seed.budget, seed.hook_contexts),
            None => (Vec::new(), None, ResumeBudget::default(), Vec::new()),
        };
        let started = Instant::now();
        let parent_tool_use_id = request.parent_tool_use_id.clone();
        let parent = self.parent_turn();
        let client = self.build_client(request, &parent)?;
        let host = self
            .host
            .for_run(request, &client.model())?
            .unwrap_or_else(|| self.host.clone());
        // A fresh child runs legacy's `query()` too, so it starts with a
        // provisioned replacement state and the parent's budget inputs. A
        // resumed child keeps the seed's values verbatim: `None` there means the
        // parent's budget feature was off and legacy enforces nothing.
        if !is_resumed
            && let Some(inherited) = self
                .host
                .tool_result_budget()
                .or_else(|| host.tool_result_budget())
        {
            budget = inherited;
            budget_state = Some(ContentReplacementState::default());
        }
        // Re-check the request's tool names against the parent's advertised pool.
        //
        // The names in `request.tools` are normally already inside that pool,
        // because `agents::build_subagent_request` resolves them through
        // `resolve_agent_tools(definition, options.available_tools, ..)` and
        // `main.rs::install_child_runner` fills that list from the session-gated
        // `registry.definitions` (`tools::definitions_for_session(swarms, !print)`).
        // `SubagentToolHost::definitions_for`, though, looks names up in the FLAT
        // ungated 28-table, so on that path the only thing keeping a gated-off
        // tool out of the child's wire request is `request.tools` itself — true of
        // legacy as well, whose `assembleToolPool` gate lives in pool construction
        // rather than in the lookup. This line moves the guarantee from "every
        // caller resolves first" to "the runner re-checks", which is what makes a
        // hand-assembled request (a resumed run, a test double, a future
        // resolution bypass) unable to hand the child a tool the parent was never
        // given. Legacy needs no equivalent because
        // `resumeAgent.ts:162-164` rebuilds the child pool with the parent's own
        // gated function instead of accepting names from a request.
        //
        // `None` (a request built without a recorded parent pool) leaves the names
        // exactly as supplied — see `SubagentRequest::parent_advertised_tools`.
        let tool_names = request_tool_names(request);
        let execution = parent.into_child(client.model(), request.effort.as_deref());
        let mut options = execution.child_options(host.definitions_for(&tool_names));
        if cancelled() {
            return Err(cancelled_run());
        }
        let cancel = CancellationToken::new();
        let session_cancel = self.cancel.clone();
        let call_cancel = foreground_cancel.cloned();
        let monitor_for_cancel = monitor.clone();
        let cancellation_probe: Option<CancelProbe> = Some(Arc::new(move || {
            call_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
                || session_cancel.as_ref().is_some_and(|probe| probe())
                || monitor_for_cancel.is_timed_out()
        }));
        let cancellation = RunCancellation::new(cancellation_probe, Some(cancel.clone()));
        let context =
            initial_context_for_request(host.as_ref(), request, &|| cancel.is_cancelled())
                .context("could not load the subagent's initial instructions")?;
        let mut child_mcp = child_mcp::ChildMcp::connect(
            &self.mcp_entries,
            &tool_names,
            &cancellation.flag,
            self.headers_helper,
        )?;
        options.tools.extend(child_mcp.definitions.clone());
        if tool_names.iter().any(|name| name == "ToolSearch") {
            options
                .tools
                .push(crate::tools::tool_search::definition(false));
        }
        let host_policy = host.permissions();
        let mut policy = host_policy.clone().unwrap_or_default();
        if !granted_tools.is_empty() {
            policy = policy.with_grants(granted_tools.iter().cloned());
        }
        if let Some(mode) = request
            .permission_mode
            .as_deref()
            .and_then(crate::permissions::PermissionMode::parse)
        {
            policy.apply_mode(mode);
        }
        policy.register_tools(options.tools.iter().map(|tool| tool.name.clone()));
        let all_definitions = options.tools.clone();
        // Local deferred tools (`LSP` carries `defer_loading`) belong to the
        // child's `ToolSearch` set exactly as they do the parent's; `child_mcp`
        // only knows the MCP half.
        let mut deferred_names = child_mcp.deferred.clone();
        deferred_names.extend(
            all_definitions
                .iter()
                .filter(|definition| definition.defer_loading)
                .map(|definition| definition.name.clone()),
        );
        let search_enabled =
            crate::tool_discovery::enabled(&client, &all_definitions, &deferred_names, &policy);
        let search_pool = child_search_pool(&all_definitions, &deferred_names, &policy);

        let transcript_path = self.transcript_path(request);
        // `writeAgentMetadata` (`resumeAgent.ts:63-66` + `:189-193`): persist the
        // agent type next to the transcript so a resume routes to the original
        // definition instead of silently degrading to general-purpose. Old
        // transcripts without a sidecar retain their fallback.
        // Save the actual selected model and reasoning settings too: rebuilding
        // these from the current parent or a changed definition on resume loses
        // the original child overrides, including an inherited model or auto
        // effort. No credentials or model output are included in this sidecar.
        write_agent_metadata(&transcript_path, request, &request.cwd, Some(&execution))
            .context("could not preserve the subagent's execution settings")?;
        let mut transcript = TranscriptChain::open(
            self.native_root(),
            transcript_path.clone(),
            self.output_mirror.clone(),
            &request.agent_id,
        );

        let mut messages: Vec<RichMessage> = Vec::new();
        if !request.system_prompt.trim().is_empty() {
            let base = request.system_prompt_for_provider(client.provider());
            let mut environment = crate::prompt_environment::PromptEnvironmentInput::capture(
                &request.cwd,
                &client.model(),
                &[],
                false,
            )
            .context("could not capture the subagent environment")?;
            environment.model.compatible_provider = !client.provider().is_anthropic_messages();
            messages.push(RichMessage {
                role: "system".into(),
                content: vec![ContentBlock::Text(
                    crate::system_prompt::enhance_subagent_system_prompt(&base, &environment),
                )],
                is_meta: None,
            });
        }
        if resumed_messages.is_empty() {
            let first_user = first_user_message(request);
            messages.push(RichMessage::user(first_user.clone()));
            transcript
                .append_text(EntryKind::User, "user", &first_user, &request.cwd)
                .context("could not write the subagent's first user message to its transcript")?;
        } else {
            // `resumeAgent.ts:168-171`: the transcript's turns come first and
            // the new `SendMessage` text is the last user message. The prior
            // turns already exist on disk, so they are not re-appended.
            messages.extend(resumed_messages);
            let prompt = request.prompt.clone();
            messages.push(RichMessage::user(prompt.clone()));
            transcript
                .append_text(EntryKind::User, "user", &prompt, &request.cwd)
                .context("could not write the resumed subagent's message to its transcript")?;
        }
        // `runAgent.ts:545-555`: the `SubagentStart` batch runs AFTER the prompt
        // list is assembled, and its contexts are appended as ONE more
        // `hook_additional_context` meta user message (`initialMessages.push`).
        // `hook_contexts` is empty on every non-seed path — a fresh run carries
        // the same contexts through `request.additional_contexts`, which
        // [`first_user_message`] folds into the first turn instead — so this
        // cannot double-inject. It sits outside the branch above because legacy
        // appends it to `initialMessages` regardless of how many prior turns a
        // resumed transcript had.
        if let Some(context) = hook_context_message(&hook_contexts) {
            transcript
                .append_meta_text("user", &context, &request.cwd)
                .context("could not write the subagent's hook context")?;
            messages.push(RichMessage::meta_blocks(vec![ContentBlock::Text(context)]));
        }

        let mut turns: u32 = 0;
        let mut output_limit_recoveries: usize = 0;
        let mut continuation = crate::query_helpers::OutputContinuation::default();
        let mut final_answer = crate::query_helpers::FinalAnswerRecovery::default();
        let mut total_tool_use_count: u64 = 0;
        let mut usage = SubagentUsage::default();
        let mut assistant_content = Vec::new();
        let mut truncated = false;
        // Which cap marker the final report carries when `truncated` is set: the
        // `max_turns` one by default, the run-budget one when a tool-call budget
        // ended the batch.
        let mut truncation_marker = crate::agents::SUBAGENT_TRUNCATED_MARKER;
        // Set when a run budget (today: the tool-call cap) ended the batch: the
        // remaining calls of that batch were answered with synthetic failures so
        // the assistant turn keeps one `tool_result` per `tool_use`, and the loop
        // must not ask the provider for another turn.
        let mut budget_stop = false;
        // `hasAttemptedReactiveCompact` (`query.ts:209`): one prompt-too-long
        // compaction per run, exactly like the parent turn loop.
        let mut reactive_compact = crate::compact::ReactiveCompactState::new();
        // `AutoCompactTrackingState`: the parent's circuit breaker and
        // recompaction chain. The child now runs the same proactive threshold
        // check as the parent (`auto_compact_subagent_if_needed`), so it needs
        // the same state to avoid compacting in a loop after a failed summary.
        let mut auto_compact_tracking = crate::compact::AutoCompactTracking::default();
        // Anchor usage to the actual sent request, not the newest committed
        // assistant: cut/reasoning-only responses do not enter `messages`, so
        // transcript position is not a reliable boundary during recovery.
        let mut request_usage = SubagentRequestUsage::default();
        // `ToolReferences` are the live source for request-time tool discovery,
        // but auto/reactive compaction can replace the turn that carried them.
        // Keep names discovered during this child run independently so the
        // corresponding schemas stay advertised for the rest of the run.
        let mut discovered_tools = crate::tool_discovery::discovered(&messages);
        // Consecutive proactive compactions that have ended in `continue`
        // WITHOUT the request being sent in between. The child compacts BEFORE
        // the send (unlike the parent, which always sends after its check), so a
        // compaction that leaves the estimate above the threshold — a summary
        // that re-estimates large, or a conversation whose last API round alone
        // exceeds it — would re-enter this arm forever while
        // `turns = turns.saturating_sub(1)` keeps `max_turns` from ever
        // tripping. Bound the run of compactions and send the (already
        // rewritten) request once the bound is reached; the provider then either
        // answers or rejects with prompt-too-long, which the reactive path
        // handles.
        let mut unpaid_compactions = 0u32;
        let mut compaction_progress = crate::compact::CompactionProgress::default();

        loop {
            if cancelled() {
                cancel.cancel();
            }
            cancel.check()?;
            monitor.begin_turn()?;
            turns += 1;
            discovered_tools.extend(crate::tool_discovery::discovered(&messages));
            options.tools = crate::tool_discovery::request_tools(
                &all_definitions,
                &child_mcp.deferred,
                &messages,
                &discovered_tools,
                search_enabled,
                &policy,
            );
            let mut request_messages = context.request_history(
                crate::tool_discovery::request_history(&messages, search_enabled),
            );
            continuation.append_to_request(&mut request_messages);
            final_answer.prepare(
                &mut request_messages,
                &mut options,
                total_tool_use_count > 0,
            );
            // `query.ts:381-392` for the child: apply the per-message budget to
            // the REQUEST copy. Never to `messages` (and therefore never to the
            // transcript), because legacy keeps the original bytes on disk and
            // stores only the preview in the replacement record — the exact
            // split that makes a resume byte-identical. A fresh run starts with
            // an empty state and the parent host's budget inputs; a resumed run
            // re-applies the sidechain's reconstructed state.
            if let Some(state) = budget_state.as_mut() {
                let records = apply_resumed_budget(&mut request_messages, state, &budget);
                if !records.is_empty() {
                    transcript
                        .append_content_replacements(&records)
                        .context("could not persist the subagent's replacements")?;
                }
            }
            if search_enabled {
                crate::tool_discovery::insert_catalog(
                    &mut request_messages,
                    &search_pool,
                    client.provider(),
                );
            }
            // Count the request that will really be sent: root instruction
            // context, system prompt, selected tool schemas, discovery catalog,
            // and request-only output/final-answer recovery messages. This is
            // after tool-result budgeting so a replacement is counted once.
            let request_tokens =
                estimate_subagent_request_tokens(&request_messages, &options.tools)?;
            compaction_progress.observe_rebuilt(request_tokens);
            // Proactive auto-compaction, before the request goes out. The child
            // used to compact only after a prompt-too-long rejection and only
            // once; a long run that crossed the threshold twice died on the
            // second rejection. This is the parent's decision
            // (`compact::auto_compact_decision`), applied to the child's
            // conversation. HISTORY ORDER IS LOAD-BEARING: the check must run on
            // a request copy built AFTER it, or it re-sends the pre-compaction
            // prefix. So a compaction rebuilds the request from the rewritten
            // `messages` and skips the send for this iteration.
            match if compaction_progress.can_compact()
                && unpaid_compactions < MAX_CONSECUTIVE_CHILD_COMPACTIONS
            {
                auto_compact_subagent_if_needed(
                    &client,
                    &mut messages,
                    request_usage.estimate(request_tokens),
                    &auto_compact_tracking,
                    &cancel,
                )
            } else {
                Ok(false)
            } {
                Ok(true) => {
                    auto_compact_tracking.record_auto_compact_success(crate::api::new_uuid());
                    // The compaction rewrote the history, so the provider's last
                    // usage no longer describes the prompt.
                    request_usage.clear();
                    // A compaction is not a model turn; carry the index over so
                    // it does not consume one of the child's `max_turns`.
                    turns = turns.saturating_sub(1);
                    unpaid_compactions += 1;
                    compaction_progress.record_success(request_tokens);
                    continue;
                }
                // A failed summary is advisory, exactly legacy `query.ts`'s
                // `catch` around `tryAutoCompact`: the conversation was not
                // touched, the threshold sits below the model's hard limit, so
                // the request still has room and the run continues. The failure
                // is counted so the circuit breaker stops retrying a summarizer
                // that keeps failing. Propagating it here (the previous shape)
                // turned one transient aux-call error — an empty summary, a
                // provider 5xx — into a dead subagent that never sent its turn.
                Err(_) => {
                    auto_compact_tracking.record_auto_compact_failure();
                }
                Ok(false) => {}
            }
            // A request is going out, so the compaction chain has paid off;
            // a later threshold crossing starts a fresh, bounded run.
            unpaid_compactions = 0;
            let turn_started = Instant::now();
            let mut turn = match client.send_rich(&request_messages, &options, &cancel) {
                Ok(turn) => turn,
                Err(error) => {
                    // `query.ts:1074-1171`: a prompt-too-long rejection is
                    // recovered by compacting ONCE and re-sending, never by
                    // compacting again on a second rejection. The child's
                    // compaction mutates only the in-memory conversation; the
                    // transcript's original turns stay untouched.
                    let verdict = error
                        .downcast_ref::<crate::api::ProviderError>()
                        .and_then(crate::api::ProviderError::prompt_too_long);
                    if let Some(verdict) = verdict {
                        let action = crate::compact::prompt_too_long_action(
                            Some(&verdict),
                            reactive_compact.is_attempted(),
                            cancel.is_cancelled(),
                            crate::compact::is_auto_compact_enabled_for_process(),
                            Some("agent:custom"),
                        );
                        if compaction_progress.can_compact()
                            && action == crate::compact::PromptTooLongAction::CompactAndRetry
                            && reactive_compact.try_begin()
                        {
                            match compact_subagent_messages(&client, &mut messages, &cancel) {
                                Ok(true) => {
                                    request_usage.clear();
                                    compaction_progress.record_success(request_tokens);
                                    // Recovery remains part of the same model turn.
                                    turns = turns.saturating_sub(1);
                                    continue;
                                }
                                Ok(false) => {}
                                Err(compact_error) => {
                                    let detail = format!(
                                        "reactive compaction failed: {compact_error:#}; original provider error: {error:#}"
                                    );
                                    return Err(error.context(detail));
                                }
                            }
                        }
                        if let crate::compact::CompactionProgress::Stalled { before, after } =
                            compaction_progress
                        {
                            let detail = format!(
                                "compaction did not reduce the request estimate ({before} -> {after}); another summary requires a settled tool execution; original provider error: {error:#}"
                            );
                            return Err(error.context(detail));
                        }
                    }
                    return Err(error);
                }
            };
            let turn_duration = turn_started.elapsed();
            let turn_usage = turn.usage.as_ref().map_or_default(usage_from_value);
            // Input usage measures this exact request. Output is counted when
            // it actually appears in the next request (a cut continuation, a
            // tool turn, etc.); counting response output here as well would
            // charge it twice. Missing input usage clears a stale anchor.
            request_usage.observe(client.provider(), turn.usage.as_ref(), request_tokens);
            // Same withheld-output-limit recovery as the parent's turn loop: a
            // subagent runs legacy's `query()` too, so an output cut is resumed
            // rather than reported as a failure. See `api::is_output_limit_stop`
            // for which stop reasons qualify.
            if let Some(resume) = turn.status.output_limit_recovery() {
                if turn.tool_calls.is_empty()
                    && output_limit_recoveries >= MAX_OUTPUT_TOKENS_RECOVERY_LIMIT
                {
                    let _ = monitor.complete_turn(
                        turn_usage.input_tokens,
                        turn_usage.output_tokens,
                        turn_duration,
                        false,
                    );
                    bail!(
                        turn.status
                            .exhausted_recovery_message(client.output_token_limit(&options))
                    );
                }
                if turn.tool_calls.is_empty() {
                    // A continuation is paid even though the logical turn has
                    // not finished. Enforce per-request and runtime limits now.
                    monitor.complete_continuation_request(
                        turn_usage.input_tokens,
                        turn_usage.output_tokens,
                        turn_duration,
                    )?;
                    output_limit_recoveries += 1;
                    // The cut turn still billed its tokens, so account for them
                    // exactly as the completed path below does.
                    usage.add_assign(&turn_usage);
                    if let Some(parent) = &parent_tool_use_id {
                        crate::tty::note_agent_tokens(parent, usage.total_tokens());
                    }
                    final_answer.retain_before_cut(
                        &mut continuation,
                        &options,
                        total_tool_use_count > 0,
                    );
                    continuation.retain_cut(&turn, resume);
                    // A recovery carries turnCount over (`query.ts:1231-1244`), so
                    // it must not consume one of the subagent's `max_turns`.
                    turns = turns.saturating_sub(1);
                    continue;
                }
                turn.status = TurnStatus::Completed;
            }
            match final_answer.observe(&turn, &options, continuation.awaiting_fragment()) {
                Ok(false) => {}
                Ok(true) => {
                    if let Some(history) = final_answer.take_anthropic_recovery_history(
                        &turn,
                        &options,
                        total_tool_use_count > 0,
                        continuation.awaiting_fragment(),
                    ) {
                        transcript
                            .append_turn(&turn, &request.cwd)
                            .context("could not preserve subagent thinking-only recovery")?;
                        if let [ContentBlock::Text(instruction)] = history[1].content.as_slice() {
                            transcript
                                .append_meta_text("user", instruction, &request.cwd)
                                .context("could not preserve subagent recovery instruction")?;
                        }
                        messages.extend(history);
                    } else {
                        continuation.retain_native(&turn);
                    }
                    usage.add_assign(&turn_usage);
                    if let Some(parent) = &parent_tool_use_id {
                        crate::tty::note_agent_tokens(parent, usage.total_tokens());
                    }
                    monitor.complete_continuation_request(
                        turn_usage.input_tokens,
                        turn_usage.output_tokens,
                        turn_duration,
                    )?;
                    // A reasoning-only completed reply did not finish the
                    // requested model turn. The continuation request is part of
                    // that same turn, just like the output-limit recovery above.
                    turns = turns.saturating_sub(1);
                    continue;
                }
                Err(error) => {
                    usage.add_assign(&turn_usage);
                    if let Some(parent) = &parent_tool_use_id {
                        crate::tty::note_agent_tokens(parent, usage.total_tokens());
                    }
                    // The bounded recovery failed: bill this response once and
                    // close the logical turn as a failure before settling it.
                    let _ = monitor.complete_turn(
                        turn_usage.input_tokens,
                        turn_usage.output_tokens,
                        turn_duration,
                        false,
                    );
                    return Err(error);
                }
            }
            match &turn.status {
                TurnStatus::Completed => {
                    monitor.complete_turn(
                        turn_usage.input_tokens,
                        turn_usage.output_tokens,
                        turn_duration,
                        true,
                    )?;
                }
                TurnStatus::Cancelled => {
                    let _ = monitor.complete_turn(
                        turn_usage.input_tokens,
                        turn_usage.output_tokens,
                        turn_duration,
                        false,
                    );
                    monitor.record_error("provider_cancelled", "subagent run cancelled");
                    return Err(cancelled_run());
                }
                TurnStatus::Failed(reason) | TurnStatus::Incomplete(reason) => {
                    let _ = monitor.complete_turn(
                        turn_usage.input_tokens,
                        turn_usage.output_tokens,
                        turn_duration,
                        false,
                    );
                    monitor.record_error("provider_failure", reason);
                    bail!("subagent provider turn failed: {reason}")
                }
                TurnStatus::TruncatedToolBatch => {
                    let _ = monitor.complete_turn(
                        turn_usage.input_tokens,
                        turn_usage.output_tokens,
                        turn_duration,
                        false,
                    );
                    monitor.record_error("provider_failure", crate::api::TRUNCATED_TOOL_BATCH);
                    bail!(
                        "subagent provider turn failed: {}",
                        crate::api::TRUNCATED_TOOL_BATCH
                    )
                }
            }
            if turn.tool_calls.is_empty() {
                continuation.finish(&mut turn);
            } else {
                turn.content = continuation.tool_message(&turn).content;
            }
            transcript
                .append_turn(&turn, &request.cwd)
                .context("could not write a subagent assistant turn to its transcript")?;
            // A pure tool turn falls back to the last turn that carried text.
            let blocks = text_blocks(&turn);
            if !blocks.is_empty() {
                assistant_content = blocks;
            }
            usage.add_assign(&turn_usage);
            if let Some(parent) = &parent_tool_use_id {
                crate::tty::note_agent_tokens(parent, usage.total_tokens());
            }

            if turn.tool_calls.is_empty() {
                break;
            }
            total_tool_use_count += turn.tool_calls.len() as u64;
            let mut results = Vec::new();
            let mut skill_prompts = Vec::new();
            // `Read`'s `newMessages`: the image coordinate note, PDF page images
            // and a whole-document PDF block, each a separate `isMeta` user turn
            // (`FileReadTool.ts:879-890`, `:916-945`, `:999-1016`), collected
            // here and pushed after the results, as in the parent loop.
            let mut meta_notes: Vec<Vec<crate::api::ContentBlock>> = Vec::new();
            // Settlement (mirrors the parent loop in `ask_rich`): once a call
            // has executed, its result is evidence that must reach the
            // transcript and history even if the post-tool hook fails or the
            // run is cancelled mid-batch. The first such failure is recorded
            // here and returned only after the batch — completed results
            // plus not-executed placeholders for the rest — has been
            // appended and pushed below.
            let mut settlement_error: Option<anyhow::Error> = None;
            let mut round_executed_tool = false;
            // The concrete index of the call being dispatched. A `while` (not
            // `enumerate`) because the parallel arm hands a contiguous run to a
            // worker group and the loop resumes at the run's first non-executed
            // call.
            let mut index = 0usize;
            while index < turn.tool_calls.len() {
                let call = &turn.tool_calls[index];
                if cancelled() {
                    cancel.cancel();
                }
                if settlement_error.is_none()
                    && let Err(error) = cancel.check()
                {
                    settlement_error = Some(error);
                    break;
                }
                if let Err(error) = monitor.begin_tool_call() {
                    // A run BUDGET is not a tool failure. Answer every call of
                    // this batch that did not run — the current one included —
                    // so the assistant turn keeps one `tool_result` per
                    // `tool_use` (a resume's `filter_unresolved_tool_uses` must
                    // not have to paper over this turn), then end the run with
                    // the budget marker instead of an opaque limit error. Any
                    // other limit — the run deadline, memory — still ends the
                    // run here, which is the caller-visible hard stop.
                    //
                    // The limit's text is copied out first: the typed read
                    // borrows `error`, and the `Err` arm below has to move it.
                    let budget_limit = crate::agent_execution::limit_exceeded(&error)
                        .filter(|limit| {
                            matches!(
                                limit.limit(),
                                crate::agent_execution::ResourceLimitExceeded::MaxToolCalls { .. }
                            )
                        })
                        .map(std::string::ToString::to_string);
                    let Some(limit_message) = budget_limit else {
                        settlement_error = Some(error);
                        break;
                    };
                    monitor.record_error("resource_limit", &limit_message);
                    let answer = format!(
                        "<tool_use_error>Error: the subagent run's tool-call budget was reached \
                         before this call ran ({limit_message}). The run is ending; report what \
                         you have so far.</tool_use_error>"
                    );
                    for skipped in &turn.tool_calls[index..] {
                        results.push(ContentBlock::ToolResult(ToolResult::failure(
                            &skipped.id,
                            answer.clone(),
                        )));
                    }
                    truncated = true;
                    truncation_marker = crate::agents::SUBAGENT_BUDGET_MARKER;
                    budget_stop = true;
                    break;
                }
                let tool_started = Instant::now();
                // Legacy's child runs the same `toolExecution` the parent does,
                // so a session hook's `PreToolUse` answer decides a subagent's
                // call exactly as it decides the parent's. The parent's shape is
                // `main.rs::run_executor_start`: the hook batch runs FIRST, then
                // its answer is composed with the policy. `with_process_hooks`
                // is the only way `self.hooks` is set; until the session
                // installs one this whole block is skipped and the loop behaves
                // as before.
                let mut actual = call.clone();
                let mut hook_permission = None;
                let advertised = all_definitions.iter().any(|tool| tool.name == actual.name);
                // A name the parent never advertised cannot execute anyway, so
                // firing hooks for it would only spawn processes for a call that
                // is about to be denied.
                if advertised
                    && let Some(hooks) = self
                        .hooks
                        .as_ref()
                        .filter(|hooks| hooks.has_child_tool_execution_hooks())
                {
                    let hook_result = run_child_tool_hook(
                        hooks,
                        crate::hooks::HookEvent::PreToolUse,
                        call,
                        call.input.clone(),
                        &cancellation.flag,
                    );
                    if cancelled() || cancellation.flag.load(Ordering::Acquire) {
                        // A flag with no external cancellation is the tool
                        // timeout firing, not the user aborting. Settle the
                        // batch (preserving earlier results) instead of
                        // returning here and discarding them.
                        settlement_error.get_or_insert_with(|| {
                            if cancelled() {
                                cancelled_run()
                            } else {
                                timed_out_run()
                            }
                        });
                        break;
                    }
                    match hook_result {
                        Ok((outcome, permission)) => {
                            hook_permission = permission;
                            match outcome {
                                crate::hooks::HookOutcome::Block { reason } => {
                                    if let Err(error) = monitor.complete_tool_call(
                                        &call.name,
                                        tool_started.elapsed(),
                                        false,
                                        Some(reason.clone()),
                                    ) && settlement_error.is_none()
                                    {
                                        settlement_error = Some(error);
                                    }
                                    results.push(ContentBlock::ToolResult(ToolResult::failure(
                                        &call.id,
                                        format!("tool blocked by hook: {reason}"),
                                    )));
                                    index += 1;
                                    continue;
                                }
                                crate::hooks::HookOutcome::Modified { payload } => {
                                    if !payload.is_object() {
                                        if let Err(error) = monitor.complete_tool_call(
                                            &call.name,
                                            tool_started.elapsed(),
                                            false,
                                            Some(
                                                "hook modification requires object tool input"
                                                    .to_owned(),
                                            ),
                                        ) && settlement_error.is_none()
                                        {
                                            settlement_error = Some(error);
                                        }
                                        results.push(ContentBlock::ToolResult(
                                            ToolResult::failure(
                                                &call.id,
                                                "hook modification requires object tool input",
                                            ),
                                        ));
                                        index += 1;
                                        continue;
                                    }
                                    actual.input = payload;
                                }
                                crate::hooks::HookOutcome::Allow
                                | crate::hooks::HookOutcome::Diagnostic { .. } => {}
                            }
                        }
                        Err(error) => {
                            if let Err(error) = monitor.complete_tool_call(
                                &call.name,
                                tool_started.elapsed(),
                                false,
                                Some(format!("{error:#}")),
                            ) && settlement_error.is_none()
                            {
                                settlement_error = Some(error);
                            }
                            results.push(ContentBlock::ToolResult(ToolResult::failure(
                                &call.id,
                                format!("pre-tool hook failed: {error:#}"),
                            )));
                            index += 1;
                            continue;
                        }
                    }
                }
                if !advertised {
                    let error = format!("No such tool available: {}", actual.name);
                    if let Err(error) = monitor.complete_tool_call(
                        &call.name,
                        tool_started.elapsed(),
                        false,
                        Some(error),
                    ) && settlement_error.is_none()
                    {
                        settlement_error = Some(error);
                    }
                    results.push(ContentBlock::ToolResult(ToolResult::failure(
                        &actual.id,
                        format!(
                            "<tool_use_error>Error: No such tool available: {}</tool_use_error>",
                            actual.name
                        ),
                    )));
                    index += 1;
                    continue;
                }
                let mut decision = if policy.is_blanket_denied(&actual.name) {
                    PermissionDecision::Deny
                } else if host_policy.is_some() {
                    policy.decide_call(&actual, &PermissionContext::default())
                } else {
                    host.permission_decision(&actual)
                };
                // `resolveHookPermissionDecision` (`toolHooks.ts:332-433`) over
                // the input the hook rewrote. With a session policy present this
                // is the parent's own composition (a hook `deny` wins, a hook
                // `allow` still cannot bypass a settings deny); without one —
                // a test double, a host that owns no policy — there are no
                // settings rules to fold, so the hook's answer IS the decision.
                if let Some(permission) = &hook_permission {
                    if host_policy.is_some() {
                        let composition = crate::permissions::resolve_hook_permission_for_call(
                            Some(permission),
                            &actual,
                            &PermissionContext::default(),
                            &policy,
                            child_tool_requires_interaction(&actual.name),
                            false,
                        );
                        actual.input = composition.input;
                        decision = composition.decision;
                    } else {
                        decision = match permission.behavior {
                            crate::hooks::PermissionBehavior::Allow => PermissionDecision::Allow,
                            crate::hooks::PermissionBehavior::Deny => PermissionDecision::Deny,
                            crate::hooks::PermissionBehavior::Ask => {
                                PermissionDecision::NeedsApproval
                            }
                            crate::hooks::PermissionBehavior::Passthrough => decision,
                        };
                        if let Some(updated) = &permission.updated_input {
                            actual.input = updated.clone();
                        }
                    }
                }
                // A child may be narrower, never broader than the live parent session.
                // Re-check after hooks since they can rewrite the input.
                if decision == PermissionDecision::Allow
                    && let Some(parent) = host.live_parent_policy()
                {
                    let cap = parent.decide_call(&actual, &PermissionContext::default());
                    if cap != PermissionDecision::Allow {
                        decision = cap;
                    }
                }
                // A tool name/input capability is separate from permissions.
                // This final check follows hook rewriting and cannot be
                // overridden by bypass modes, grants, or hook Allow decisions.
                decision = cap_by_access_mode(request.access_mode, &actual.name, decision);
                if actual.name == "ToolSearch"
                    && search_enabled
                    && decision == PermissionDecision::Allow
                {
                    round_executed_tool = true;
                    let deferred: Vec<_> =
                        search_pool.iter().filter(|tool| tool.deferred).collect();
                    match crate::tools::tool_search::execute(
                        &actual.input,
                        &search_pool,
                        &deferred,
                        &[],
                    ) {
                        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                            Ok(value) => {
                                let names: Vec<_> = value["matches"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|v| v.as_str().map(str::to_owned))
                                    .collect();
                                if names.is_empty() {
                                    results.push(ContentBlock::ToolResult(ToolResult::success(
                                        &call.id,
                                        "No matching deferred tools found",
                                    )));
                                } else {
                                    results.push(ContentBlock::ToolReferences {
                                        id: call.id.clone(),
                                        names,
                                    });
                                }
                                {
                                    if let Err(error) = monitor.complete_tool_call(
                                        &actual.name,
                                        tool_started.elapsed(),
                                        true,
                                        None,
                                    ) {
                                        if settlement_error.is_none() {
                                            settlement_error = Some(error);
                                        }
                                    }
                                }
                            }
                            Err(error) => {
                                let error = format!("ToolSearch returned invalid JSON: {error}");
                                {
                                    if let Err(error) = monitor.complete_tool_call(
                                        &actual.name,
                                        tool_started.elapsed(),
                                        false,
                                        Some(error.clone()),
                                    ) {
                                        if settlement_error.is_none() {
                                            settlement_error = Some(error);
                                        }
                                    }
                                }
                                results.push(ContentBlock::ToolResult(ToolResult::failure(
                                    &call.id, error,
                                )));
                            }
                        },
                        Err(error) => {
                            {
                                if let Err(error) = monitor.complete_tool_call(
                                    &actual.name,
                                    tool_started.elapsed(),
                                    false,
                                    Some(error.clone()),
                                ) {
                                    if settlement_error.is_none() {
                                        settlement_error = Some(error);
                                    }
                                }
                            }
                            results.push(ContentBlock::ToolResult(ToolResult::failure(
                                &call.id, error,
                            )));
                        }
                    }
                } else if let Some((_, mut calls)) = parallel_run(
                    &turn.tool_calls,
                    index,
                    &actual,
                    decision,
                    &policy,
                    host_policy.is_some(),
                    host.as_ref(),
                    &all_definitions,
                    Some(&child_mcp),
                    self.hooks.as_ref(),
                    request.access_mode,
                ) {
                    // A maximal run of batchable, allowed calls. The child used
                    // to run every tool one at a time even though the parent
                    // runs these concurrently and the system prompt tells the
                    // model to "spawn multiple parallel tool calls" — which made
                    // a 20-Read Explore agent ~20x slower than the same batch on
                    // the parent. This mirrors the parent's concurrent arm while
                    // preserving MODEL ORDER: results are pushed one per call,
                    // in call order, and each carries its own id.
                    // begin_tool_call checked only the first call. Reserve no
                    // more than the remaining run budget before any worker is
                    // dispatched. The next loop iteration answers every skipped
                    // call through the ordinary paired budget-stop path.
                    let remaining = match monitor.remaining_tool_calls() {
                        Ok(remaining) => remaining,
                        Err(error) => {
                            settlement_error.get_or_insert(error);
                            break;
                        }
                    };
                    if let Some(remaining) = remaining {
                        calls.truncate(remaining as usize);
                    }
                    // A whole chunk can finish between polls of RunCancellation.
                    // Check the live probes before dispatch as well as the flags.
                    let batch_cancelled = || {
                        if cancel.is_cancelled() || cancellation.flag.load(Ordering::Acquire) {
                            return true;
                        }
                        if cancelled() || monitor.is_timed_out() {
                            cancel.cancel();
                        }
                        cancel.is_cancelled()
                    };
                    let completed = parallel_batch(
                        &calls,
                        &batch_cancelled,
                        &|call| {
                            execute_parallel_tool(
                                host.as_ref(),
                                call,
                                &cancel,
                                &cancellation.flag,
                                monitor,
                            )
                        },
                        &Instant::now,
                    );
                    for (call, completed) in calls.iter().zip(completed) {
                        let result = completed.result;
                        if let Some(elapsed) = completed.elapsed {
                            round_executed_tool = true;
                            if let Err(error) = monitor.complete_tool_call(
                                &call.name,
                                elapsed,
                                !result.is_error,
                                result.is_error.then(|| result.content.clone()),
                            ) {
                                settlement_error.get_or_insert(error);
                            }
                        }
                        results.push(ContentBlock::ToolResult(result));
                        // A parallel `Read` of an image/PDF records its note on
                        // its fork; push it right after this call's result, in
                        // model order, matching the serial arm.
                        meta_notes.extend(completed.notes);
                    }
                    // Settle even if this group contains the turn's final call.
                    if batch_cancelled() {
                        settlement_error.get_or_insert_with(cancelled_run);
                    }
                    if settlement_error.is_some() {
                        break;
                    }
                    index += calls.len();
                    continue;
                } else {
                    let result = dispatch_one(&actual, decision, |call| {
                        let tool_timeout = effective_tool_timeout(monitor);
                        ToolTimeout::run(tool_timeout, &cancellation.flag, |flag| {
                            round_executed_tool = true;
                            child_mcp.execute(call, flag).unwrap_or_else(|| {
                                host.execute_with_cancel(call, &|| {
                                    cancellation.flag.load(Ordering::Acquire)
                                        || flag.load(Ordering::Acquire)
                                        || cancel.check().is_err()
                                })
                            })
                        })
                        .unwrap_or_else(|error| ToolResult::failure(&call.id, error))
                    })
                    .result;
                    {
                        if let Err(error) = monitor.complete_tool_call(
                            &actual.name,
                            tool_started.elapsed(),
                            !result.is_error,
                            result.is_error.then(|| result.content.clone()),
                        ) {
                            if settlement_error.is_none() {
                                settlement_error = Some(error);
                            }
                        }
                    }
                    // The result is evidence from this point on: push it
                    // BEFORE cancellation/hook settlement so a hook failure
                    // or abort below cannot discard an executed call.
                    let result_content = result.content.clone();
                    let result_is_error = result.is_error;
                    let result_data = result.data.clone();
                    results.push(ContentBlock::ToolResult(result));
                    // Recoverable timeout: the failure result above is already
                    // in `results` and is fed back to the model, which can pick
                    // a faster path. Only a real cancellation ends the run —
                    // via settlement, after the batch is persisted below.
                    if cancelled() {
                        settlement_error.get_or_insert_with(cancelled_run);
                        break;
                    }
                    // `PostToolUse` / `PostToolUseFailure` (`toolExecution.ts`):
                    // the same event pair the parent's executor fires for its own
                    // results. A blocking post-hook ends the turn, so this run
                    // fails the way `main.rs`'s executor fails the parent's —
                    // but only after the batch (with placeholders for the
                    // not-executed remainder) is persisted below.
                    let event = if result_is_error {
                        crate::hooks::HookEvent::PostToolUseFailure
                    } else {
                        crate::hooks::HookEvent::PostToolUse
                    };
                    if let Some(hooks) = self
                        .hooks
                        .as_ref()
                        .filter(|hooks| !hooks.commands_for(event).is_empty())
                    {
                        let mut settled_response =
                            json!({"content": result_content, "is_error": result_is_error});
                        if let Some(data) = result_data {
                            settled_response["data"] = data;
                        }
                        match run_child_tool_hook(
                            hooks,
                            event,
                            call,
                            settled_response,
                            &cancellation.flag,
                        )
                        .with_context(|| format!("post-tool hook failed for {}", call.name))
                        {
                            Ok((outcome, _)) => match outcome {
                                crate::hooks::HookOutcome::Allow
                                | crate::hooks::HookOutcome::Diagnostic { .. } => {}
                                crate::hooks::HookOutcome::Block { reason } => {
                                    settlement_error.get_or_insert_with(|| {
                                        anyhow::anyhow!(
                                            "post-tool hook blocked {}: {reason}",
                                            call.name
                                        )
                                    });
                                    break;
                                }
                                crate::hooks::HookOutcome::Modified { .. } => {
                                    settlement_error.get_or_insert_with(|| {
                                        anyhow::anyhow!(
                                            "post-tool hook cannot modify an already executed result"
                                        )
                                    });
                                    break;
                                }
                            },
                            Err(error) => {
                                settlement_error.get_or_insert(error);
                                break;
                            }
                        }
                    }
                }
                if let Some(invocation) = host.take_skill_invocation() {
                    policy = policy.with_grants(invocation.allowed_tools);
                    skill_prompts.push(invocation.prompt);
                }
                meta_notes.extend(host.take_meta_notes());
                if settlement_error.is_none()
                    && let Err(error) = cancel.check()
                {
                    settlement_error = Some(error);
                    break;
                }
                index += 1;
            }
            if settlement_error.is_some() {
                // Complete the pairing for calls that never ran, exactly
                // like the budget-stop path above: one synthesized failure
                // per remaining tool_use, so resume's
                // `filter_unresolved_tool_uses` sees a fully answered turn
                // and the completed results above survive in history.
                append_unexecuted_tool_placeholders(&mut results, &turn.tool_calls);
            }
            if let Some(parent) = &parent_tool_use_id {
                for call in &turn.tool_calls {
                    crate::tty::note_agent_tool_finished(parent, &call.name);
                }
            }
            // Drain this batch's Read-triggered instruction targets, at the same
            // relative point the parent drains in its turn loop: after every
            // result is collected and before the user message is pushed, so the
            // attachment rides in the SAME message and never leads a result.
            // Legacy's `getAttachmentMessages` runs after tool execution and
            // pushes into `toolResults` (`query.ts:1580-1590`); the merge into one
            // provider turn is this port's `instruction_context::request_history`.
            // A drain failure must NOT discard the batch: every tool call in
            // this turn already has its real (or synthesized-placeholder)
            // result in `results`, and returning here with `?` before the
            // transcript append below would lose the completed work — the
            // exact data loss the settlement path above was fixed to
            // prevent. Fold the drain error into `settlement_error` (the
            // FIRST failure wins) and let the append + return below run.
            match host
                .drain_lazy_instructions(&|| cancel.is_cancelled())
                .context("could not load the subagent's nested instructions")
            {
                Ok(Some(batch)) => {
                    results.extend(batch.blocks());
                    // `batch.loaded` (InstructionsLoaded audit events) is not emitted
                    // from the child either — the parent records the same debt at its
                    // own drain site. Not silently dropped: mirrored as owed.
                }
                Ok(None) => {}
                Err(error) => {
                    if settlement_error.is_none() {
                        settlement_error = Some(error);
                    }
                }
            }
            // `critical_system_reminder` (`attachments.ts:917-919`, producer
            // `:1585-1593`, rendered by `messages.ts:3877-3881`). Legacy's child
            // loop runs `getAttachmentMessages` after every tool batch
            // (`query.ts:1585-1595`) over the context `runAgent.ts:711-712`
            // stamped with the definition's reminder, so it is re-sent on every
            // turn after the first and joins the tool-result turn
            // (`normalizeMessagesForAPI` merges consecutive user messages).
            // `CLAUDE_CODE_DISABLE_ATTACHMENTS` / `CLAUDE_CODE_SIMPLE` suppress
            // it with every other attachment (`attachments.ts:752-761`).
            let attachments_disabled = crate::attachments::is_env_truthy(
                std::env::var("CLAUDE_CODE_DISABLE_ATTACHMENTS")
                    .ok()
                    .as_deref(),
            ) || crate::attachments::is_env_truthy(
                std::env::var("CLAUDE_CODE_SIMPLE").ok().as_deref(),
            );
            if !attachments_disabled {
                let env = crate::attachments::PromptAttachmentEnv::default();
                for attachment in crate::attachments::get_critical_system_reminder_attachment(
                    request.critical_system_reminder.as_deref(),
                ) {
                    results.extend(crate::attachments::attachment_content_blocks(
                        &attachment,
                        &env,
                    ));
                }
            }
            transcript
                .append(
                    EntryKind::User,
                    "user",
                    results.iter().map(content_block_json).collect(),
                    &request.cwd,
                )
                .context("could not write subagent tool results to its transcript")?;
            messages.push(turn.assistant_message());
            messages.push(RichMessage {
                role: "user".into(),
                content: results,
                is_meta: None,
            });
            for prompt in skill_prompts {
                transcript
                    .append_meta_text("user", &prompt, &request.cwd)
                    .context("could not write the subagent's skill prompt to its transcript")?;
                messages.push(RichMessage::meta_user(prompt));
            }
            // The `Read` arms' `newMessages`, after the tool results like
            // legacy's `toolExecution.ts:1566-1570`, and persisted as a meta line
            // so the child's transcript says what the model saw. A non-text
            // block (page image, PDF document) has no transcript spelling of its
            // own, so the log line names it the way the compat flattening does.
            for blocks in meta_notes {
                let note = blocks
                    .iter()
                    .map(|block| match block {
                        crate::api::ContentBlock::Text(text) => text.clone(),
                        crate::api::ContentBlock::Image(_) => "[image]".to_owned(),
                        crate::api::ContentBlock::Document { .. } => "[document]".to_owned(),
                        other => format!("[{other:?}]"),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                transcript
                    .append_meta_text("user", &note, &request.cwd)
                    .context("could not write the subagent's metadata note to its transcript")?;
                messages.push(RichMessage::meta_blocks(blocks));
            }

            if let Some(error) = settlement_error.take() {
                return Err(error);
            }
            if budget_stop {
                // The batch was answered in place above; asking the provider for
                // another turn would spend the budget it just refused.
                break;
            }
            if round_executed_tool {
                compaction_progress.tool_round_committed();
            }
            if let Some(max) = max_turns
                && turns >= max
            {
                // `max_turns` is an abnormal stop: the model did not finish, so
                // the parent must be able to tell this report from a completed
                // one. The marker below is that signal.
                truncated = true;
                break;
            }
        }

        // A cap can end a continued answer before finish(). Report the whole
        // prefix to the parent while keeping each transcript turn local.
        if truncated && let Some(text) = continuation.into_truncated_tool_text() {
            assistant_content = vec![SubagentTextBlock { text }];
        }
        let last_assistant_message = assistant_content
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let last_assistant_message =
            (!last_assistant_message.is_empty()).then_some(last_assistant_message);
        if truncated {
            assistant_content.push(SubagentTextBlock {
                text: truncation_marker.to_owned(),
            });
        }

        Ok(SubagentOutcome {
            content: assistant_content,
            total_tool_use_count,
            total_duration_ms: started.elapsed().as_millis() as u64,
            usage,
            transcript_path: Some(transcript_path),
            last_assistant_message,
        })
    }
}

/// Append one already-serialized transcript line to a background run's output
/// file.
///
/// Unlike [`crate::session_jsonl::append_line`] this destination is not under
/// the native root — the handle points into the temp directory — so no
/// containment check applies. The path comes from the harness's
/// [`BackgroundAgentHandle`], never from model input, and the file is opened
/// append-only: a mirroring writer must never truncate the transcript it
/// copies (the exact failure the tools lane's post-run rewrite has).
fn append_mirror_line(path: &Path, line: &[u8]) -> Result<()> {
    let public_line = crate::api::responses_reasoning::public_jsonl_line(line)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "could not create agent output directory {}",
                parent.display()
            )
        })?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("could not open the agent output file {}", path.display()))?
        .write_all(&public_line)
        .with_context(|| format!("could not mirror a transcript line to {}", path.display()))
}

/// A backgrounded subagent run, detached on its own thread.
///
/// Returned by [`SubagentRunnerImpl::spawn_background`]. The caller (the Agent
/// tool's `async_launched` path) already attached the task registry entry;
/// when the run settles, the executor marks that entry terminal with the clean
/// final answer, exactly like legacy's `completeAsyncAgent` /
/// `failAsyncAgent` / `killAsyncAgent`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BackgroundAgentRun {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    agent_id: String,
    output_file: PathBuf,
    join: std::thread::JoinHandle<()>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BackgroundAgentRun {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// The handle's output file, where the transcript is mirrored.
    pub fn output_file(&self) -> &Path {
        &self.output_file
    }

    /// Wait for the run to settle. Its registry entry is terminal by the time
    /// this returns (test / shutdown use).
    pub fn join(self) -> std::thread::Result<()> {
        self.join.join()
    }
}

/// Apply legacy's keep/remove rule to a worktree whose background run never
/// started, so a launch failure cannot leave a clean tree behind. Mirrors
/// `cleanupWorktreeIfNeeded` being reachable from the `finally` of the async
/// lifecycle (`AgentTool.tsx:976-1035`).
fn cleanup_unspawned_worktree(worktree: Option<&crate::agents::AgentWorktree>) {
    if let Some(worktree) = worktree {
        if let crate::agents::AgentWorktreeCleanup::RemovalFailed { message, .. } =
            crate::agents::cleanup_agent_worktree(worktree)
        {
            crate::error_log::log_error(&message);
        }
    }
}

/// The parent-session facts a background run's `SubagentStart` / `SubagentStop`
/// payloads are built from.
///
/// Legacy reads them from process-global state (`createBaseHookInput`,
/// `src/utils/hooks.ts:900-930`): the session id, the parent transcript path
/// and the run's `agentType`. This port threads them explicitly so both fresh
/// and resumed background runs can fire their lifecycle hooks.
///
/// Fresh background handles and resume plans both carry these values from the
/// parent run. A fresh background run already fired `SubagentStart` upstream,
/// but its detached completion still owns the matching `SubagentStop` phase.
#[derive(Clone, Debug)]
struct RunSessionFacts {
    parent_session_id: String,
    parent_transcript_path: String,
    agent_type: String,
}

/// Fire `SubagentStart` for a background run and return the contexts it added.
///
/// Byte-shape twin of `agents::start_subagent`'s batch
/// (`src/utils/hooks.ts:3932-3950`): base input from the parent session, then
/// `agent_id` / `agent_type`, which is also the field the event matches on
/// ([`crate::hooks::HookEvent::SubagentStart`]'s `match_field`). An empty
/// command list returns immediately, so a session that configures no
/// `SubagentStart` hook costs one map lookup.
///
/// Deliberately a twin rather than a call: `agents::start_subagent` is a
/// private `fn` that also allocates the id, creates the worktree input and
/// builds the [`SubagentRequest`] — none of which a resume may redo, since the
/// id and the request are already rebuilt from the persisted transcript two
/// hundred lines above. The two share the payload builder
/// ([`crate::hooks::hook_input`]) and the same `ProcessHooks::run_result`
/// contract, so a shape change lands in both. `agents.rs` is another lane's
/// file this tick, so extracting a shared helper would have crossed it.
fn fire_subagent_start(
    hooks: &crate::hooks::ProcessHooks,
    facts: &RunSessionFacts,
    agent_id: &str,
    cancelled: &AtomicBool,
) -> Result<Vec<String>> {
    if hooks
        .commands_for(crate::hooks::HookEvent::SubagentStart)
        .is_empty()
    {
        return Ok(Vec::new());
    }
    let base = hooks.session_base(
        &crate::hooks::HookBaseInput::current(facts.parent_session_id.clone())
            .transcript_path(facts.parent_transcript_path.clone()),
    );
    let payload = crate::hooks::hook_input(
        crate::hooks::HookEvent::SubagentStart,
        &base,
        json!({"agent_id": agent_id, "agent_type": facts.agent_type}),
    );
    let result = hooks.run_result(
        crate::hooks::HookEvent::SubagentStart,
        &payload,
        &crate::hooks::HookContext {
            cancelled,
            // `rust/agents.rs` passes ZERO for this event too: each hook runs
            // under its own resolved timeout rather than a batch cap.
            timeout: std::time::Duration::ZERO,
        },
    )?;
    Ok(result.additional_contexts)
}

/// `runAgent.ts:546-555` + `messages.ts:4121-4133`: when the `SubagentStart`
/// batch added any context, the child gets **one** extra meta user message
/// carrying all of it — not one message per hook and not a system message.
///
/// The text is byte-exact: the attachment is
/// `createAttachmentMessage({type: 'hook_additional_context', content,
/// hookName: 'SubagentStart', hookEvent: 'SubagentStart'})`, and its renderer
/// is `` wrapInSystemReminder(`${hookName} hook additional context:
/// ${content.join('\n')}`) `` — a **single** newline between entries, then
/// `<system-reminder>\n…\n</system-reminder>`. Trailing whitespace per entry is
/// trimmed because a hook's stdout almost always ends in a newline, and the
/// raw join would otherwise emit it inside the reminder.
///
/// Returns `None` for an empty list, which is the legacy `content.length > 0`
/// guard: the caller must not push an empty message.
fn hook_context_message(contexts: &[String]) -> Option<String> {
    let parts: Vec<&str> = contexts
        .iter()
        .map(|context| context.trim_end())
        .filter(|context| !context.is_empty())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(crate::attachments::wrap_in_system_reminder(&format!(
            "SubagentStart hook additional context: {}",
            parts.join("\n")
        )))
    }
}

/// Fire `SubagentStop` for a finished background run and return the contexts it
/// added. Same payload `agents::stop_subagent` builds, plus that function's
/// blocking rule: a `Blocking` stop hook fails the run rather than being
/// swallowed.
fn fire_subagent_stop(
    hooks: &crate::hooks::ProcessHooks,
    facts: &RunSessionFacts,
    agent_id: &str,
    outcome: &SubagentOutcome,
    cancel: Option<CancelProbe>,
) -> Result<Vec<String>> {
    if hooks
        .commands_for(crate::hooks::HookEvent::SubagentStop)
        .is_empty()
    {
        return Ok(Vec::new());
    }
    // The query's cancellation monitor is already gone when the stop hook runs.
    // Bridge both TaskStop and parent shutdown for this final hook batch.
    let cancellation = RunCancellation::new(cancel, None);
    let base = hooks.session_base(
        &crate::hooks::HookBaseInput::current(facts.parent_session_id.clone())
            .transcript_path(facts.parent_transcript_path.clone()),
    );
    let payload = crate::hooks::hook_input(
        crate::hooks::HookEvent::SubagentStop,
        &base,
        json!({
            "stop_hook_active": false,
            "agent_id": agent_id,
            "agent_type": facts.agent_type,
            "agent_transcript_path": outcome
                .transcript_path
                .as_deref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            "last_assistant_message": outcome.last_assistant_message,
        }),
    );
    let result = hooks.run_result(
        crate::hooks::HookEvent::SubagentStop,
        &payload,
        &crate::hooks::HookContext {
            cancelled: &cancellation.flag,
            timeout: std::time::Duration::ZERO,
        },
    )?;
    if result.outcome == crate::hooks::HookRunOutcome::Blocking {
        bail!(
            "subagent stop hook blocked: {}",
            result
                .blocking_error
                .map(|error| error.blocking_error)
                .unwrap_or_else(|| "blocked by hook".to_owned())
        );
    }
    Ok(result.additional_contexts)
}

/// The background executor seam the Agent tool's `async_launched` path needs:
/// a runner that can take a [`BackgroundAgentHandle`] and run it detached.
///
/// Kept separate from [`SubagentRunner`] so the synchronous trait object does
/// not grow a method most of it does not need; [`SubagentRunnerImpl`]
/// implements both, so one `Arc<SubagentRunnerImpl>` can fill both roles.
pub trait BackgroundAgentSpawner: Send + Sync {
    /// Run `handle`'s request on a worker thread.
    ///
    /// * The run mirrors its transcript into `handle.output_file` as it goes
    ///   (legacy's output-file symlink) and preserves it on completion; the
    ///   final report text also lands in the registry entry's `result`, which
    ///   is what `TaskOutput` prefers for a `local_agent`.
    /// * `tasks` must already contain `handle.agent_id` — legacy registers the
    ///   task (`registerAsyncAgent`) before launching
    ///   (`runAsyncAgentLifecycle`), and the completion call needs the entry.
    /// * `SubagentStart` is not fired here. A fresh run fires it upstream, in
    ///   `agents::start_subagent`, before this handle exists — the same point
    ///   legacy's `runAgent` fires it (`runAgent.ts:530-543`). Firing it on
    ///   this thread too would run the batch twice.
    /// * The worker fires `SubagentStop` after producing an outcome, using the
    ///   parent session facts and run hook set from the handle.
    fn spawn_background(
        &self,
        handle: &BackgroundAgentHandle,
        tasks: &BackgroundTasks,
    ) -> Result<BackgroundAgentRun>;

    /// Resume an in-process agent that has prior results (legacy
    /// `resumeAgentBackground`). The default is a hard error rather than a
    /// silent no-op: a `SendMessage` that reports "resumed" without a run is
    /// the false success this migration forbids.
    fn resume_background(
        &self,
        plan: &AgentResumePlan,
        tasks: &BackgroundTasks,
    ) -> Result<BackgroundAgentRun> {
        let _ = (plan, tasks);
        bail!("in-process agent resume is not supported by this agent spawner")
    }
}

impl SubagentRunnerImpl {
    /// The production [`BackgroundAgentSpawner`]. See the trait for the
    /// contract.
    pub fn spawn_background(
        &self,
        handle: &BackgroundAgentHandle,
        tasks: &BackgroundTasks,
    ) -> Result<BackgroundAgentRun> {
        let mut runner = self.for_background(handle.output_file.clone());
        // The handle's set is complete by construction (`run_hook_set` cloned
        // the parent's hooks before applying the agent's frontmatter), so it
        // REPLACES the runner snapshot instead of extending it — `extend`
        // would run every parent hook twice.
        if let Some(run_hooks) = &handle.hooks {
            runner.hooks = Some(run_hooks.clone());
        }
        let stop_facts = RunSessionFacts {
            parent_session_id: handle.parent_session_id.clone(),
            parent_transcript_path: handle.parent_transcript_path.clone(),
            agent_type: handle.agent_type.clone(),
        };
        Self::launch_background_worker(
            runner,
            handle.request.clone(),
            None,
            tasks,
            handle.agent_id.clone(),
            handle.description.clone(),
            handle.output_file.clone(),
            handle.worktree.clone(),
            stop_facts,
        )
    }

    /// The shared detached-worker launcher for a fresh background agent and a
    /// resumed one. `seed` is `Some` only for [`Self::resume_background`].
    #[allow(clippy::too_many_arguments)]
    fn launch_background_worker(
        mut runner: SubagentRunnerImpl,
        request: SubagentRequest,
        resume: Option<(ResumedSeed, Option<crate::hooks::ProcessHooks>)>,
        tasks: &BackgroundTasks,
        agent_id: String,
        description: String,
        output_file: PathBuf,
        // `isolation: "worktree"` created this tree before the run
        // (`AgentTool.tsx:579-590`). This executor owns the asynchronous
        // completion path that cleans it (`cleanupWorktreeIfNeeded`,
        // `:643-690`, `:976-1035`).
        worktree: Option<crate::agents::AgentWorktree>,
        stop_facts: RunSessionFacts,
    ) -> Result<BackgroundAgentRun> {
        // A launch that fails before the thread exists never reaches the
        // completion path, so apply the same keep/remove rule here. Legacy's
        // cleanup sits in the `finally` of the surrounding lifecycle, which
        // covers this window too.
        let task_cancel = Arc::new(AtomicBool::new(false));
        let mut task_lease = match tasks.register_agent_cancellation(&agent_id, task_cancel.clone())
        {
            Ok(lease) => lease,
            Err(error) => {
                cleanup_unspawned_worktree(worktree.as_ref());
                return Err(error);
            }
        };
        let output_start = match open_output_for_run(&output_file) {
            Ok(offset) => offset,
            Err(error) => {
                cleanup_unspawned_worktree(worktree.as_ref());
                return Err(error);
            }
        };
        let parent_cancel = runner.cancel.clone();
        runner.cancel = Some(Arc::new(move || {
            task_cancel.load(Ordering::Acquire)
                || parent_cancel.as_ref().is_some_and(|probe| probe())
        }));
        let thread_agent_id = agent_id.clone();
        let notify_output_file = output_file.clone();
        let thread_worktree = worktree.clone();
        let join = std::thread::Builder::new()
            .name(format!("codeness-subagent-{agent_id}"))
            .spawn(move || {
                // Keep unwinds in the execution phase from skipping task
                // settlement and worktree cleanup. Never put the panic payload
                // in task output or notifications.
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut outcome = if let Some((mut seed, parent_hooks)) = resume {
                        if runner.cancelled() {
                            return Err(cancelled_run());
                        }
                        // Resume starts after cancellation ownership exists.
                        // Use the parent snapshot, not the merged run hooks.
                        if let Some(hooks) = &parent_hooks {
                            let cancellation = RunCancellation::new(runner.cancel.clone(), None);
                            seed.hook_contexts = fire_subagent_start(
                                hooks,
                                &stop_facts,
                                &thread_agent_id,
                                &cancellation.flag,
                            )?;
                        }
                        runner.run_with_seed(&request, &[], Some(seed), None)?
                    } else {
                        runner.run(&request)?
                    };
                    if runner.cancelled() {
                        return Err(cancelled_run());
                    }
                    // `runAgent.ts:816-822`: only a run that produced an
                    // outcome fires SubagentStop, using its own hook set.
                    if let Some(hooks) = &runner.hooks {
                        let stop = fire_subagent_stop(
                            hooks,
                            &stop_facts,
                            &thread_agent_id,
                            &outcome,
                            runner.cancel.clone(),
                        );
                        if runner.cancelled() {
                            return Err(cancelled_run());
                        }
                        match stop {
                            Ok(contexts) => outcome.content.extend(
                                contexts.into_iter().map(|text| SubagentTextBlock { text }),
                            ),
                            // The model finished and the report already exists.
                            // A post-run hook failure is a warning on that run,
                            // not a reason to turn it into a failed task with no
                            // result (the foreground path applies the same rule).
                            Err(error) => outcome.content.push(SubagentTextBlock {
                                text: format!("Warning: subagent stop hook failed: {error:#}"),
                            }),
                        }
                    }
                    Ok(outcome)
                }));
                let (proposed, result, error, usage) = match outcome {
                    Ok(Ok(outcome)) => (
                        "completed",
                        final_report_text(&outcome),
                        None,
                        Some((
                            outcome.usage.total_tokens(),
                            outcome.total_tool_use_count,
                            outcome.total_duration_ms,
                        )),
                    ),
                    Ok(Err(error)) => (
                        if runner.cancelled() {
                            "killed"
                        } else {
                            "failed"
                        },
                        None,
                        Some(notification_error_text(&error)),
                        None,
                    ),
                    Err(_) => (
                        "failed",
                        None,
                        Some("background agent worker panicked".to_owned()),
                        None,
                    ),
                };
                let settled = task_lease.finish(proposed, result.clone(), error.clone());
                // Unblock TaskOutput before potentially slow git cleanup; keep the lease
                // until cleanup and notification finish so a resume cannot overlap them.
                let (worktree, cleanup_error) = match thread_worktree.as_ref() {
                    Some(worktree) => match crate::agents::cleanup_agent_worktree(worktree) {
                        crate::agents::AgentWorktreeCleanup::Removed => (None, None),
                        crate::agents::AgentWorktreeCleanup::Kept { path, branch } => {
                            (Some((path, branch)), None)
                        }
                        crate::agents::AgentWorktreeCleanup::RemovalFailed {
                            path,
                            branch,
                            message,
                        } => (
                            Some((path, branch)),
                            Some(format!("agent worktree cleanup failed: {message}")),
                        ),
                    },
                    None => (None, None),
                };
                if let Some(cleanup_error) = &cleanup_error {
                    let _ = task_lease.append_error(cleanup_error.clone());
                    crate::error_log::log_error(cleanup_error);
                }
                let status = match settled {
                    Ok(Some(status)) => status,
                    Ok(None) => return,
                    Err(error) => {
                        crate::error_log::log_error(&format!(
                            "Could not settle background agent {thread_agent_id}: {error}"
                        ));
                        return;
                    }
                };
                if !task_lease.session_closing()
                    && let Some(sink) = &runner.notification_sink
                {
                    let (final_message, error, usage) = match status {
                        "completed" => (result, None, usage),
                        "failed" => (None, error, None),
                        "killed" => (
                            partial_result_from_transcript(&notify_output_file, output_start),
                            None,
                            None,
                        ),
                        other => {
                            crate::error_log::log_error(&format!(
                                "Background agent {thread_agent_id} returned unexpected \
                                 terminal status {other}"
                            ));
                            return;
                        }
                    };
                    sink(&task_notification_message(&AgentNotification {
                        task_id: thread_agent_id,
                        description,
                        status,
                        output_file: notify_output_file.to_string_lossy().into_owned(),
                        final_message,
                        error,
                        usage,
                        worktree,
                    }));
                }
            })
            .map_err(|error| {
                cleanup_unspawned_worktree(worktree.as_ref());
                anyhow::anyhow!("could not spawn background agent {agent_id}: {error}")
            })?;
        Ok(BackgroundAgentRun {
            agent_id,
            output_file,
            join,
        })
    }

    /// `resumeAgentBackground` (`resumeAgent.ts:42-265`) for the
    /// `SendMessage` in-process branch.
    ///
    /// The replacement state is rebuilt BEFORE the detached run starts, so a
    /// caller-visible failure (no transcript, no definition) is reported
    /// synchronously in the `SendMessage` result, exactly like legacy's
    /// `try { await resumeAgentBackground(...) } catch { success: false }`.
    ///
    /// Divergences, all recorded rather than hidden:
    ///
    /// * `SubagentStart` / `SubagentStop` DO fire on this path, because legacy's
    ///   resume reaches them through the same `runAgent`
    ///   (`resumeAgent.ts:141-178`): the start batch at `runAgent.ts:530-555`
    ///   (before the child's first turn, its contexts appended after the new
    ///   prompt as one `hook_additional_context` message — see
    ///   [`hook_context_message`]) and the stop batch from the run's exit
    ///   (`runAgent.ts:816-822` → `executeStopHooks(…, subagentId, …)`,
    ///   `src/utils/hooks.ts:3651`). A blocking stop hook fails the run, the
    ///   same rule `agents::stop_subagent` applies. What the plan does NOT
    ///   carry is the parent's hook SNAPSHOT — the run set here is
    ///   `self.hooks` folded with the resumed definition's own frontmatter
    ///   hooks ([`resumed_hook_set`]), which is what legacy's `runAgent` sees
    ///   too: `toolUseContext.options.hooks` plus the agent's registered set.
    /// * `enableSummarization` (`resumeAgent.ts:250-253`) is not ported; see
    ///   `crate::agent_summary`'s gate note. No summary consumer exists in
    ///   this binary.
    pub fn resume_background(
        &self,
        plan: &AgentResumePlan,
        tasks: &BackgroundTasks,
    ) -> Result<BackgroundAgentRun> {
        // Same canonical root the writer used (`transcript_path` above); a
        // short/8.3 spelling of `data_dir` would otherwise miss the file.
        let transcript_path =
            locate_agent_transcript(&self.native_root(), &plan.cwd, &plan.agent_id)
                .with_context(|| format!("No transcript found for agent ID: {}", plan.agent_id))?;
        let resumed = load_resumed_agent(&transcript_path, &plan.agent_id)?;
        let definition = resumed_definition(
            &plan.roster,
            resumed.agent_type.as_deref(),
            resumed.builtin_identity.as_deref(),
        )?;
        let description = plan
            .description
            .clone()
            .or_else(|| resumed.description.clone())
            .unwrap_or_else(|| "(resumed)".to_owned());
        // `resumeAgent.ts:82-97`: reuse the original cwd/worktree when it still
        // exists, else fall back to the parent's. The stale-worktree mtime bump
        // is not ported (this tree has no stale-worktree sweep).
        let resumed_cwd = resumed
            .cwd
            .clone()
            .filter(|path| path.is_dir())
            .unwrap_or_else(|| plan.cwd.clone());
        // `resumeAgent.ts:166-195`: rebuild the child request through the same
        // builder a fresh run uses, with the original definition and the new
        // prompt. `initialPrompt` is deliberately not re-injected — legacy
        // passes only `[...resumedMessages, createUserMessage({content:
        // prompt})]`.
        let input = AgentToolInput {
            description: description.clone(),
            prompt: plan.prompt.clone(),
            subagent_type: Some(definition.agent_type.clone()),
            model: None,
            model_tier: None,
            effort: None,
            run_in_background: true,
            name: None,
            team_name: None,
            mode: None,
            isolation: None,
            cwd: Some(resumed_cwd.clone()),
        };
        let options = SubagentRunOptions {
            parent_tool_use_id: plan.parent_tool_use_id.clone(),
            available_tools: plan.available_tools.clone(),
            // A persisted exact model is a runtime override, not a tier or
            // alias to re-resolve against the parent's current configuration.
            // The builder still gives an explicit input model/tier precedence.
            model_override: resumed
                .execution
                .as_ref()
                .and_then(|saved| saved.model.clone()),
            // Resumed background run: no live parent model is carried on the
            // plan, so no Bedrock region prefix is inherited here.
            parent_model: None,
            cwd: resumed_cwd,
            parent_session_id: plan.parent_session_id.clone(),
            parent_transcript_path: plan.parent_transcript_path.clone(),
            permission_mode: plan.permission_mode.clone(),
            background: true,
        };
        let mut request = build_subagent_request(&definition, &input, &options, &plan.agent_id);
        request.access_mode = request.access_mode.most_restrictive(resumed_access_mode(
            resumed.agent_type.as_deref(),
            resumed.access_mode,
        ));
        request.initial_user_message = None;
        let state = reconstruct_resumed_state(plan.parent_replacements.as_ref(), &resumed);
        let session_facts = RunSessionFacts {
            parent_session_id: plan.parent_session_id.clone(),
            parent_transcript_path: plan.parent_transcript_path.clone(),
            agent_type: definition.agent_type.clone(),
        };
        // `SubagentStart` runs in the detached worker after its cancellation
        // lease is registered. Carry the parent's hook snapshot separately from
        // the merged run hooks so event routing stays unchanged.
        let seed = ResumedSeed {
            messages: resumed.messages,
            state,
            budget: plan.budget.clone(),
            hook_contexts: Vec::new(),
        };
        // `runAgent.ts:557-575`: every `runAgent` re-registers the agent
        // definition's frontmatter hooks under that run's agent id, and
        // legacy's resume (`resumeAgent.ts:141-178`) reaches them through the
        // same `runAgent`. They are not inherited from the prior run either:
        // its exit path clears them (`clearSessionHooks(rootSetAppState,
        // agentId)`, `runAgent.ts:816-822`). Rust keeps the store per run, so
        // the equivalent step is folding this registration into the hook set
        // the resumed child fires through.
        let mut runner = self.for_background(plan.output_file.clone());
        if let Some(mut saved) = resumed.execution {
            // SendMessage has no new effort override. Discard the rebuilt
            // definition's default and keep the live model as the policy baseline.
            request.effort = None;
            runner.resumed_model = saved.model.take();
            let mut current = runner.parent_turn();
            current.restore_child(saved);
            runner.parent_turn = Mutex::new(Some(current));
        }
        runner.hooks = resumed_hook_set(self.hooks.as_ref(), &plan.agent_id, &definition);
        Self::launch_background_worker(
            runner,
            request,
            Some((seed, self.hooks.clone())),
            tasks,
            plan.agent_id.clone(),
            description,
            plan.output_file.clone(),
            None,
            session_facts,
        )
    }
}

impl BackgroundAgentSpawner for SubagentRunnerImpl {
    fn spawn_background(
        &self,
        handle: &BackgroundAgentHandle,
        tasks: &BackgroundTasks,
    ) -> Result<BackgroundAgentRun> {
        SubagentRunnerImpl::spawn_background(self, handle, tasks)
    }

    fn resume_background(
        &self,
        plan: &AgentResumePlan,
        tasks: &BackgroundTasks,
    ) -> Result<BackgroundAgentRun> {
        SubagentRunnerImpl::resume_background(self, plan, tasks)
    }
}

/// One terminal background-run fact the notification is rendered from.
///
/// Mirrors the `enqueueAgentNotification` input (`LocalAgentTask.tsx:197-262`):
/// the three legacy statuses, the optional agent description, the final
/// (completed) or partial (killed) text, the failure message (failed), and the
/// usage block (completed only, matching the legacy call sites).
pub struct AgentNotification {
    pub task_id: String,
    pub description: String,
    pub status: &'static str,
    pub output_file: String,
    pub final_message: Option<String>,
    pub error: Option<String>,
    pub usage: Option<(u64, u64, u64)>,
    /// The kept worktree path/branch from `cleanupWorktreeIfNeeded`
    /// (`AgentTool.tsx:643-690`). `None` when the run was not isolated or its
    /// clean tree was removed.
    pub worktree: Option<(PathBuf, Option<String>)>,
}

/// Byte-exact port of `enqueueAgentNotification`'s message construction
/// (`LocalAgentTask.tsx:246-257`, tag constants `xml.ts:28-38`).
///
/// Layout, with every conditional section inline on its own line:
///
/// ```text
/// <task-notification>
/// <task-id>{taskId}</task-id>
/// <output-file>{outputPath}</output-file>
/// <status>{status}</status>
/// <summary>{summary}</summary>[<result>{finalMessage}</result>][<usage>...</usage>][<worktree><worktreePath>...</worktreePath>[<worktreeBranch>...</worktreeBranch>]</worktree>]
/// </task-notification>
/// ```
///
/// The summary is `Agent "<description>" completed`, `Agent "<description>"
/// failed: <error or "Unknown error">`, or `Agent "<description>" was stopped`.
/// There is no `tool-use-id` section: this runner has no parent tool-use id.
/// The `<worktree>` section renders only when `cleanupWorktreeIfNeeded` kept
/// the run's isolated tree (`LocalAgentTask.tsx:251`).
pub fn task_notification_message(notification: &AgentNotification) -> String {
    let summary = match notification.status {
        "completed" => format!("Agent \"{}\" completed", notification.description),
        "failed" => format!(
            "Agent \"{}\" failed: {}",
            notification.description,
            notification.error.as_deref().unwrap_or("Unknown error")
        ),
        "killed" => format!("Agent \"{}\" was stopped", notification.description),
        other => format!("Agent \"{}\" {other}", notification.description),
    };
    let result_section = match &notification.final_message {
        Some(text) => format!("\n<result>{text}</result>"),
        None => String::new(),
    };
    let usage_section = match notification.usage {
        Some((total_tokens, tool_uses, duration_ms)) => format!(
            "\n<usage><total_tokens>{total_tokens}</total_tokens><tool_uses>{tool_uses}</tool_uses><duration_ms>{duration_ms}</duration_ms></usage>"
        ),
        None => String::new(),
    };
    let worktree_section = match &notification.worktree {
        Some((path, branch)) => {
            let branch = match branch {
                Some(branch) => format!("<worktreeBranch>{branch}</worktreeBranch>"),
                None => String::new(),
            };
            format!(
                "\n<worktree><worktreePath>{}</worktreePath>{branch}</worktree>",
                path.to_string_lossy()
            )
        }
        None => String::new(),
    };
    format!(
        "<task-notification>\n<task-id>{}</task-id>\n<output-file>{}</output-file>\n<status>{}</status>\n<summary>{}</summary>{result_section}{usage_section}{worktree_section}\n</task-notification>",
        notification.task_id, notification.output_file, notification.status, summary
    )
}

/// Human fallback for a failed run with no error text — legacy's
/// `error || 'Unknown error'` in the summary.
fn notification_error_text(error: &anyhow::Error) -> String {
    let text = error.to_string();
    if text.is_empty() {
        "Unknown error".to_owned()
    } else {
        text
    }
}

/// Legacy's `extractPartialResult` (`agentToolUtils.ts:488-500`) over the
/// transcript the killed run mirrored: keep its latest non-empty assistant
/// text (all text blocks joined with `'\n'`, as `extractTextContent` does).
/// Read only this launch's suffix; a resumed task shares its old output file.
/// No assistant text in this run means no `<result>` section.
fn partial_result_from_transcript(path: &Path, start: u64) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut latest: Option<String> = None;
    for line in BufReader::new(file).lines() {
        // A killed run stops mid-write, so the LAST mirrored line is routinely
        // a partial JSON object. Skipping an unparsable line keeps the earlier
        // complete assistant turns; aborting the whole scan on it (the previous
        // `?`) threw away the very partial result this function exists to
        // recover. A read error is different: the remainder of the file is not
        // trustworthy, so stop there with what has already been collected.
        let Ok(line) = line else {
            break;
        };
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = entry.pointer("/message/content").and_then(Value::as_array) else {
            continue;
        };
        let text: Vec<&str> = blocks
            .iter()
            .filter_map(|block| {
                (block.get("type").and_then(Value::as_str) == Some("text")).then(|| {
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                })
            })
            .filter(|text| !text.is_empty())
            .collect();
        if !text.is_empty() {
            latest = Some(text.join("\n"));
        }
    }
    latest
}

/// `extractTextContent(agentResult.content, '\n')`
/// (`agentToolUtils.ts:605`): the final report text the notification and
/// `TaskOutput`'s `result` field carry.
fn final_report_text(outcome: &SubagentOutcome) -> Option<String> {
    let text = outcome
        .content
        .iter()
        .map(|block| block.text.as_str())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

/// Make the output file present from launch, like legacy's
/// `registerAsyncAgent` → `initTaskOutputAsSymlink` (which materializes the
/// symlink before the run starts). Never truncate; return the first offset
/// this run can append to, including when a resume reuses the mirror.
fn open_output_for_run(path: &Path) -> Result<u64> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "could not create agent output directory {}",
                parent.display()
            )
        })?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("could not create the agent output file {}", path.display()))?;
    Ok(file.metadata()?.len())
}

/// The first user turn: the definition's `initialPrompt` prepended to the
/// task, matching `main.tsx:2105`, then any `SubagentStart` hook context.
fn first_user_message(request: &SubagentRequest) -> String {
    let task = match request.initial_user_message.as_deref() {
        Some(initial) if !initial.trim().is_empty() => {
            if request.prompt.trim().is_empty() {
                initial.to_owned()
            } else {
                format!("{initial}\n\n{}", request.prompt)
            }
        }
        _ => request.prompt.clone(),
    };
    if request.additional_contexts.is_empty() {
        return task;
    }
    let mut message = task;
    for context in &request.additional_contexts {
        message.push('\n');
        message.push_str(context);
    }
    message
}

pub(crate) fn resolve_main_agent_model(
    settings: &Value,
    client: &ApiClient,
    tier: Option<ModelTier>,
    id: Option<&str>,
) -> Result<String> {
    let active = client.settings_snapshot();
    AgentModelRoutes::from_settings(settings, &active).select(
        tier,
        id,
        true,
        &active.model,
        client.provider(),
        &active.config_dir,
    )
}

fn text_blocks(turn: &crate::api::ProviderTurn) -> Vec<SubagentTextBlock> {
    turn.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(SubagentTextBlock { text: text.clone() }),
            _ => None,
        })
        .collect()
}

/// Convert one provider usage object into the outcome's normalized shape.
fn usage_from_value(usage: &Value) -> SubagentUsage {
    let count = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    let optional = |name: &str| usage.get(name).and_then(Value::as_u64);
    SubagentUsage {
        input_tokens: optional("input_tokens").unwrap_or_else(|| count("prompt_tokens")),
        output_tokens: optional("output_tokens").unwrap_or_else(|| count("completion_tokens")),
        cache_creation_input_tokens: optional("cache_creation_input_tokens"),
        cache_read_input_tokens: optional("cache_read_input_tokens"),
        web_search_requests: usage
            .pointer("/server_tool_use/web_search_requests")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        web_fetch_requests: usage
            .pointer("/server_tool_use/web_fetch_requests")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

/// Append-only writer for one subagent's JSONL transcript.
///
/// Each subagent owns its own file (`<agent_id>.jsonl`) because
/// [`SubagentRequest`] carries no parent transcript path — legacy's sidechain
/// entries live in the parent session file, which the runner cannot reach from
/// here. The line shape is the same, so `session_jsonl::parse_transcript`
/// reads it: `isSidechain`/`agentId` mark the file as a subagent chain.
///
/// A background run additionally mirrors every line to the handle's output
/// file (legacy's symlink), so a Read/tail of the output file sees the
/// transcript grow while the run is in flight.
struct TranscriptChain {
    native_root: PathBuf,
    path: PathBuf,
    mirror: Option<PathBuf>,
    agent_id: String,
    last_uuid: Option<String>,
}

impl TranscriptChain {
    fn open(native_root: PathBuf, path: PathBuf, mirror: Option<PathBuf>, agent_id: &str) -> Self {
        // append_line resolves missing paths and creates the file after validation.
        Self {
            native_root,
            path,
            mirror,
            agent_id: agent_id.to_owned(),
            last_uuid: None,
        }
    }

    fn append(
        &mut self,
        kind: EntryKind,
        role: &str,
        blocks: Vec<Value>,
        cwd: &Path,
    ) -> Result<()> {
        let uuid = crate::api::new_uuid();
        let timestamp = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let mut entry = TranscriptWrite::new(kind, uuid.clone(), timestamp)
            .field("sessionId", json!(self.agent_id))
            .field("cwd", json!(cwd.to_string_lossy()))
            .field("isSidechain", json!(true))
            .field("agentId", json!(self.agent_id))
            .field("message", json!({"role": role, "content": blocks}));
        if let Some(parent) = &self.last_uuid {
            entry = entry.parent(parent.clone());
        }
        // Serialize once so the mirror is the transcript byte for byte.
        let line = format!("{}\n", entry.to_line()?);
        append_line(&self.native_root, &self.path, line.as_bytes())?;
        if let Some(mirror) = &self.mirror
            && mirror != &self.path
        {
            append_mirror_line(mirror, line.as_bytes())?;
        }
        self.last_uuid = Some(uuid);
        Ok(())
    }

    fn append_text(&mut self, kind: EntryKind, role: &str, text: &str, cwd: &Path) -> Result<()> {
        self.append(kind, role, vec![json!({"type": "text", "text": text})], cwd)
    }

    /// A CLI-injected user turn: legacy's `createUserMessage({ isMeta: true })`,
    /// which it persists with the `isMeta` key so its own transcript scanner can
    /// skip the line when it looks for real turns
    /// (`src/utils/sessionStoragePortable.ts:147`). `Read`'s image arm delivers
    /// its `[Image: …]` coordinate note this way (`FileReadTool.ts:879-890`).
    fn append_meta_text(&mut self, role: &str, text: &str, cwd: &Path) -> Result<()> {
        let uuid = crate::api::new_uuid();
        let timestamp = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let mut entry = TranscriptWrite::new(EntryKind::User, uuid.clone(), timestamp)
            .field("sessionId", json!(self.agent_id))
            .field("cwd", json!(cwd.to_string_lossy()))
            .field("isSidechain", json!(true))
            .field("agentId", json!(self.agent_id))
            .field("isMeta", json!(true))
            .field(
                "message",
                json!({"role": role, "content": [{"type": "text", "text": text}]}),
            );
        if let Some(parent) = &self.last_uuid {
            entry = entry.parent(parent.clone());
        }
        let line = format!("{}\n", entry.to_line()?);
        append_line(&self.native_root, &self.path, line.as_bytes())?;
        if let Some(mirror) = &self.mirror
            && mirror != &self.path
        {
            append_mirror_line(mirror, line.as_bytes())?;
        }
        self.last_uuid = Some(uuid);
        Ok(())
    }

    /// Persist one budget pass's NEW replacement decisions, keyed by this agent.
    ///
    /// Legacy's `insertContentReplacement(replacements, agentId)`
    /// (`sessionStorage.ts:1159-1170`) writes a `content-replacement` entry
    /// with `agentId` set; `getAgentTranscript` reads those back for the agent
    /// (`:4236-4282`). Without this, a sidechain that replaced a large result
    /// has no record of the exact preview string, so a resume would freeze the
    /// original bytes as "seen, unreplaced" and change the wire prefix. The
    /// entry carries no `parentUuid`: it is a metadata record, not a turn.
    fn append_content_replacements(
        &mut self,
        records: &[ToolResultReplacementRecord],
    ) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let uuid = crate::api::new_uuid();
        let timestamp = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let entry = TranscriptWrite::new(EntryKind::ContentReplacement, uuid, timestamp)
            .field("sessionId", json!(self.agent_id))
            .field("agentId", json!(self.agent_id))
            .field(
                "replacements",
                Value::Array(
                    records
                        .iter()
                        .map(ToolResultReplacementRecord::to_wire)
                        .collect(),
                ),
            );
        let line = format!("{}\n", entry.to_line()?);
        append_line(&self.native_root, &self.path, line.as_bytes())?;
        if let Some(mirror) = &self.mirror
            && mirror != &self.path
        {
            append_mirror_line(mirror, line.as_bytes())?;
        }
        Ok(())
    }

    fn append_turn(&mut self, turn: &crate::api::ProviderTurn, cwd: &Path) -> Result<()> {
        let blocks = turn
            .content
            .iter()
            .map(content_block_json)
            .collect::<Vec<Value>>();
        self.append(EntryKind::Assistant, "assistant", blocks, cwd)
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn append_tool_results(&mut self, results: &[ToolResult], cwd: &Path) -> Result<()> {
        // Legacy records the sidechain user message verbatim from the blocks it
        // built, so the transcript carries exactly the flag state the request
        // did (`ToolResult::anthropic_block`).
        let blocks = results
            .iter()
            .map(ToolResult::anthropic_block)
            .collect::<Vec<Value>>();
        self.append(EntryKind::User, "user", blocks, cwd)
    }
}

fn content_block_json(block: &ContentBlock) -> Value {
    match block {
        ContentBlock::ResponsesReasoning(item) => item.storage_value(),
        ContentBlock::Text(text) => json!({"type": "text", "text": text}),
        ContentBlock::Image(source) => json!({"type": "image", "source": source}),
        // The transcript stores the whole-document PDF block as it goes on the
        // wire (`FileReadTool.ts:1004-1011`), so a reader sees what the model saw.
        ContentBlock::Document { media_type, data } => json!({
            "type": "document",
            "source": {"type": "base64", "media_type": media_type, "data": data}
        }),
        ContentBlock::ToolUse(call) => {
            json!({"type": "tool_use", "id": call.id, "name": call.name, "input": call.input})
        }
        ContentBlock::ToolResult(result) => result.anthropic_block(),
        ContentBlock::ToolReferences { id, names } => json!({
            "type":"tool_result", "tool_use_id":id,
            "content":names.iter().map(|name| json!({"type":"tool_reference","tool_name":name})).collect::<Vec<_>>()
        }),
        ContentBlock::Reasoning(text) => json!({"type": "thinking", "thinking": text}),
        // A sidechain transcript stores the API block itself, signature included.
        ContentBlock::Thinking {
            thinking,
            signature,
        } => json!({"type": "thinking", "thinking": thinking, "signature": signature}),
        ContentBlock::RedactedThinking { data } => {
            json!({"type": "redacted_thinking", "data": data})
        }
        ContentBlock::InstructionAttachment { path, content } => json!({
            "type": "text", "text": crate::instruction_context::reminder(path, content)
        }),
    }
}

// ---------------------------------------------------------------------------
// Subagent resume (`src/tools/AgentTool/resumeAgent.ts`)
// ---------------------------------------------------------------------------

/// The per-message budget inputs a child run needs.
///
/// A fresh child receives them from the host it runs on
/// ([`SubagentToolHost::tool_result_budget`]); a resumed child receives them
/// from the caller that owns the session
/// (`tools::agent_tool::LocalTools::try_resume_in_process_agent`), because the
/// parent's live replacement state is part of that plan.
///
/// Legacy's child runs through `query()`, whose `applyToolResultBudget` call
/// reads the parent's GrowthBook window, the `Read`-only skip set and
/// `getToolResultsDir()`. This port threads the same three facts explicitly
/// because `subagent_runner` owns no settings or session state.
#[derive(Clone, Debug)]
pub struct ResumeBudget {
    pub limit: usize,
    pub skip_tool_names: BTreeSet<String>,
    pub tool_results_dir: Option<PathBuf>,
}

impl Default for ResumeBudget {
    fn default() -> Self {
        Self {
            limit: get_per_message_budget_limit(None),
            skip_tool_names: skip_tool_names(&["Read"]),
            tool_results_dir: None,
        }
    }
}

/// One `SendMessage`-triggered in-process resume, resolved by the tool layer.
///
/// Mirrors `resumeAgentBackground`'s inputs (`resumeAgent.ts:42-54`): the
/// agent id, the new prompt, the description the task registry shows, the
/// parent's tool ceiling/permission/transcript facts, and the parent's live
/// replacement map. The definition's transcript and metadata are resolved on
/// the runner side, which is the only place that knows `data_dir`.
#[derive(Clone, Debug)]
pub struct AgentResumePlan {
    pub agent_id: String,
    /// The original Agent `tool_use` row's id, when the TUI registry has seen its
    /// result text. `None` falls back to no stats rather than attaching them to
    /// the SendMessage call.
    pub parent_tool_use_id: Option<String>,
    pub prompt: String,
    pub description: Option<String>,
    pub roster: Vec<AgentDefinition>,
    pub available_tools: Vec<String>,
    pub cwd: PathBuf,
    pub permission_mode: Option<String>,
    pub parent_session_id: String,
    pub parent_transcript_path: String,
    /// The parent thread's replacement map, exact strings included. `None`
    /// means the budget feature is off, so `reconstruct_for_subagent_resume`
    /// returns `None` and the resumed run enforces nothing — legacy's
    /// `parentState === undefined` arm (`resumeAgent.ts:76-79`).
    pub parent_replacements: Option<BTreeMap<String, String>>,
    pub budget: ResumeBudget,
    pub output_file: PathBuf,
}

/// `getAgentTranscript`'s answer (`sessionStorage.ts:4236-4282`): the
/// conversation chain for one agent, plus the sidechain's replacement records.
#[derive(Debug)]
pub struct ResumedAgent {
    pub messages: Vec<RichMessage>,
    pub records: Vec<ToolResultReplacementRecord>,
    pub agent_type: Option<String>,
    pub description: Option<String>,
    /// The cwd the original run used, from the metadata sidecar. Legacy's
    /// `resumedWorktreePath`/`cwd` restore; a path that no longer exists falls
    /// back to the parent's cwd (legacy's `stat` guard).
    pub cwd: Option<PathBuf>,
    /// Present in new sidecars. Legacy sidecars use the safe type-based
    /// fallback so old Explore/Plan transcripts remain read-only.
    pub access_mode: Option<crate::agents::SubagentAccessMode>,
    /// Trusted identity of built-in Explore/Plan definitions. Used to avoid
    /// resolving a resumed built-in through a same-name user/project override.
    pub builtin_identity: Option<String>,
    /// Absent on legacy transcripts. An execution snapshot preserves the
    /// original model and reasoning settings across a parent/definition change.
    execution: Option<ParentTurn>,
}

/// `getAgentTranscriptPath` for this port's layout:
/// `<data_dir>/projects/<sanitizePath(cwd)>/<agent_id>.jsonl` — the same
/// destination [`SubagentRunnerImpl::transcript_path`] writes.
pub fn agent_transcript_path_for(data_dir: &Path, cwd: &Path, agent_id: &str) -> PathBuf {
    legacy_project_dir(data_dir, cwd).join(format!("{agent_id}.jsonl"))
}

/// Find an agent transcript when the caller does not know the cwd it was
/// launched with (a resumed run does not: `cwd` may have been overridden or a
/// worktree). The direct spelling is tried first; otherwise the one-level
/// project scan is the reachable set this writer produces. Legacy's
/// `findNestedAgentFilePath` recurses arbitrarily; this port's transcripts live
/// exactly one level down, so an unbounded walk would only add cost.
pub fn locate_agent_transcript(data_dir: &Path, cwd: &Path, agent_id: &str) -> Option<PathBuf> {
    let direct = agent_transcript_path_for(data_dir, cwd, agent_id);
    if direct.is_file() {
        return Some(direct);
    }
    let projects = data_dir.join("projects");
    let entries = std::fs::read_dir(&projects).ok()?;
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let candidate = entry.path().join(format!("{agent_id}.jsonl"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// `<transcript>.meta.json` — legacy's `getAgentMetadataPath`
/// (`sessionStorage.ts:303-308`). Written atomically before the first request
/// so a resume retains the agent type, execution settings, and non-overridable
/// access capability. Legacy sidecars without these optional fields remain
/// readable, with Explore/Plan retaining their historical read-only ceiling.
fn agent_metadata_path(transcript_path: &Path) -> PathBuf {
    transcript_path.with_extension("meta.json")
}

fn write_agent_metadata(
    transcript_path: &Path,
    request: &SubagentRequest,
    cwd: &Path,
    execution: Option<&ParentTurn>,
) -> Result<()> {
    let path = agent_metadata_path(transcript_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "could not create subagent metadata parent for {}",
                path.display()
            )
        })?;
    }
    let builtin_identity = if request.access_mode == crate::agents::SubagentAccessMode::ReadOnly
        && request.builtin_identity.is_some()
        && matches!(request.agent_type.as_str(), "Explore" | "Plan")
    {
        Some(request.agent_type.as_str())
    } else {
        None
    };
    let value = json!({
        "agentType": request.agent_type,
        "accessMode": request.access_mode,
        "builtinIdentity": builtin_identity,
        "cwd": cwd.to_string_lossy(),
        "execution": execution,
    });
    crate::fs_atomic::write_atomic(&path, value.to_string().as_bytes(), &Default::default())
}

#[derive(Debug, Default)]
struct SavedAgentMetadata {
    agent_type: Option<String>,
    description: Option<String>,
    cwd: Option<PathBuf>,
    execution: Option<ParentTurn>,
    access_mode: Option<crate::agents::SubagentAccessMode>,
    builtin_identity: Option<String>,
}

fn read_agent_metadata(transcript_path: &Path) -> Result<SavedAgentMetadata> {
    let path = agent_metadata_path(transcript_path);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SavedAgentMetadata::default());
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not read subagent metadata {}", path.display()));
        }
    };
    let value: Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid subagent metadata {}", path.display()))?;
    value.as_object().with_context(|| {
        format!(
            "invalid subagent metadata {}: expected an object",
            path.display()
        )
    })?;
    // Option fields allow the historical sidecar schema, not arbitrary JSON or
    // fields with the wrong type. A corrupt existing file must never silently
    // discard the child's execution settings and adopt the current parent.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacyMetadata {
        agent_type: Option<String>,
        description: Option<String>,
        cwd: Option<PathBuf>,
        access_mode: Option<crate::agents::SubagentAccessMode>,
        builtin_identity: Option<String>,
    }
    let metadata: LegacyMetadata = serde_json::from_value(value.clone())
        .with_context(|| format!("invalid subagent metadata {}", path.display()))?;
    if let Some(identity) = metadata.builtin_identity.as_deref() {
        if !matches!(identity, "Explore" | "Plan")
            || metadata.agent_type.as_deref() != Some(identity)
        {
            bail!("invalid saved built-in identity in {}", path.display());
        }
    }
    let execution_value = value.get("execution").filter(|value| !value.is_null());
    if execution_value.is_some_and(|value| !value.is_object()) {
        bail!(
            "invalid saved subagent execution settings in {}: expected an object",
            path.display()
        );
    }
    let execution = execution_value
        .map(|value| serde_json::from_value::<ParentTurn>(value.clone()))
        .transpose()
        .with_context(|| {
            format!(
                "invalid saved subagent execution settings in {}",
                path.display()
            )
        })?;
    if let Some(saved) = &execution {
        if !saved
            .model
            .as_deref()
            .is_some_and(|model| !model.is_empty() && !model.chars().any(char::is_whitespace))
            || saved
                .thinking_mode
                .as_deref()
                .is_some_and(|mode| !matches!(mode, "enabled" | "adaptive" | "disabled"))
            || saved.effort.as_deref().is_some_and(|effort| {
                !matches!(effort, "none" | "low" | "medium" | "high" | "xhigh" | "max")
                    && effort.parse::<i64>().is_err()
            })
        {
            bail!(
                "invalid saved subagent execution settings in {}",
                path.display()
            );
        }
    }
    Ok(SavedAgentMetadata {
        agent_type: metadata.agent_type,
        description: metadata.description,
        cwd: metadata.cwd,
        execution,
        access_mode: metadata.access_mode,
        builtin_identity: metadata.builtin_identity,
    })
}

/// One message candidate before legacy's three transcript filters run.
///
/// `message_id` is `message.id` (`entry.message_id`), which
/// `filterOrphanedThinkingOnlyMessages` needs to keep a thinking-only sibling
/// that will be merged with its non-thinking partner.
struct ResumeTurn {
    message: RichMessage,
    message_id: Option<String>,
}

fn is_thinking_block(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            // An unsigned `thinking` block imports as `Reasoning`; on disk its
            // legacy type is still `thinking`, so it counts as thinking here.
            | ContentBlock::Reasoning(_)
    )
}

/// `filterUnresolvedToolUses` (`messages.ts:2795-2840`): drop an assistant
/// message only when ALL of its tool_use blocks lack a tool_result. A partially
/// resolved turn (parallel calls across sibling assistant messages) survives.
///
/// A tool result is carried by two `ContentBlock` variants in this port:
/// `ToolResult` and `ToolReferences` (a ToolSearch answer, which providers
/// encode as a `tool_result` — see `rust/tool_pairing.rs`). Recognising only
/// the first made a resumed agent whose `ToolSearch` call was answered by
/// references look unresolved, so its assistant turn was dropped and the
/// restored history started at the wrong place.
fn filter_unresolved_tool_uses(turns: Vec<ResumeTurn>) -> Vec<ResumeTurn> {
    let mut tool_use_ids = BTreeSet::new();
    let mut tool_result_ids = BTreeSet::new();
    for turn in &turns {
        for block in &turn.message.content {
            match block {
                ContentBlock::ToolUse(call) => {
                    tool_use_ids.insert(call.id.clone());
                }
                ContentBlock::ToolResult(result) => {
                    tool_result_ids.insert(result.id.clone());
                }
                ContentBlock::ToolReferences { id, .. } => {
                    tool_result_ids.insert(id.clone());
                }
                _ => {}
            }
        }
    }
    let unresolved: BTreeSet<&String> = tool_use_ids
        .iter()
        .filter(|id| !tool_result_ids.contains(*id))
        .collect();
    if unresolved.is_empty() {
        return turns;
    }
    turns
        .into_iter()
        .filter(|turn| {
            if turn.message.role != "assistant" {
                return true;
            }
            if turn
                .message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
            {
                return true;
            }
            let ids: Vec<&String> = turn
                .message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse(call) => Some(&call.id),
                    _ => None,
                })
                .collect();
            if ids.is_empty() {
                return true;
            }
            !ids.iter().all(|id| unresolved.contains(id))
        })
        .collect()
}

/// `filterOrphanedThinkingOnlyMessages` (`messages.ts:4996-5058`).
fn filter_orphaned_thinking_only_messages(turns: Vec<ResumeTurn>) -> Vec<ResumeTurn> {
    let mut ids_with_content = BTreeSet::new();
    for turn in &turns {
        if turn.message.role != "assistant" || turn.message.content.is_empty() {
            continue;
        }
        let has_non_thinking = turn
            .message
            .content
            .iter()
            .any(|block| !is_thinking_block(block));
        if has_non_thinking && let Some(id) = &turn.message_id {
            ids_with_content.insert(id.clone());
        }
    }
    let recovery_pairs: BTreeSet<_> = turns
        .windows(2)
        .enumerate()
        .filter_map(|(index, pair)| {
            crate::query_helpers::is_anthropic_recovery_pair(
                &pair[0].message,
                Some(&pair[1].message),
            )
            .then_some(index)
        })
        .collect();
    turns
        .into_iter()
        .enumerate()
        .filter(|(index, turn)| {
            if turn.message.role != "assistant" || turn.message.content.is_empty() {
                return true;
            }
            let all_thinking = turn.message.content.iter().all(is_thinking_block);
            if !all_thinking || recovery_pairs.contains(index) {
                return true;
            }
            turn.message_id
                .as_ref()
                .is_some_and(|id| ids_with_content.contains(id))
        })
        .map(|(_, turn)| turn)
        .collect()
}

/// `filterWhitespaceOnlyAssistantMessages` (`messages.ts:4874-4930`): an
/// assistant turn whose blocks are all text and all whitespace has no semantic
/// value and the API rejects it.
fn filter_whitespace_only_assistant_messages(turns: Vec<ResumeTurn>) -> Vec<ResumeTurn> {
    turns
        .into_iter()
        .filter(|turn| {
            if turn.message.role != "assistant" || turn.message.content.is_empty() {
                return true;
            }
            let mut all_whitespace_text = true;
            for block in &turn.message.content {
                match block {
                    ContentBlock::Text(text) if text.trim().is_empty() => {}
                    _ => {
                        all_whitespace_text = false;
                        break;
                    }
                }
            }
            !all_whitespace_text
        })
        .collect()
}

/// Read one agent's sidechain transcript and rebuild the message list legacy
/// hands to `reconstructForSubagentResume` (`resumeAgent.ts:63-79`).
///
/// The chain is `LegacyTranscript::conversation_chain()` (the latest leaf's
/// parent walk, the same shape `loadTranscriptFile` produces), filtered to
/// entries stamped with this `agentId` and `isSidechain`, then to `user` /
/// `assistant` turns. `replay_blocks` is the existing entry→wire converter, so
/// a resumed tool result keeps its block-array shape where the transcript
/// preserved it.
pub fn load_resumed_agent(transcript_path: &Path, agent_id: &str) -> Result<ResumedAgent> {
    let transcript = read_transcript_strict(transcript_path).with_context(|| {
        format!(
            "could not resume agent ID {agent_id} from {}",
            transcript_path.display()
        )
    })?;
    let mut turns = Vec::new();
    for index in transcript.conversation_chain() {
        let entry = &transcript.entries[index];
        if !matches!(entry.kind, EntryKind::User | EntryKind::Assistant) {
            continue;
        }
        if entry.agent_id.as_deref() != Some(agent_id) || !entry.is_sidechain {
            continue;
        }
        let (blocks, _dropped) = entry.replay_blocks();
        if blocks.is_empty() {
            continue;
        }
        turns.push(ResumeTurn {
            message: RichMessage {
                role: if entry.kind == EntryKind::Assistant {
                    "assistant".to_owned()
                } else {
                    "user".to_owned()
                },
                content: blocks,
                is_meta: entry.is_meta.then_some(true),
            },
            message_id: entry.message_id.clone(),
        });
    }
    if turns.is_empty() {
        bail!("No transcript found for agent ID: {agent_id}");
    }
    let turns = filter_whitespace_only_assistant_messages(filter_orphaned_thinking_only_messages(
        filter_unresolved_tool_uses(turns),
    ));
    let records = transcript
        .entries
        .iter()
        .filter(|entry| {
            entry.kind == EntryKind::ContentReplacement
                && entry.agent_id.as_deref() == Some(agent_id)
        })
        .filter_map(|entry| entry.raw.get("replacements").and_then(Value::as_array))
        .flatten()
        .filter_map(ToolResultReplacementRecord::from_wire)
        .collect();
    let metadata = read_agent_metadata(transcript_path)?;
    Ok(ResumedAgent {
        messages: turns.into_iter().map(|turn| turn.message).collect(),
        records,
        agent_type: metadata.agent_type,
        description: metadata.description,
        cwd: metadata.cwd,
        execution: metadata.execution,
        access_mode: metadata.access_mode,
        builtin_identity: metadata.builtin_identity,
    })
}

/// `reconstructForSubagentResume`'s caller-side gate: `None` parent state means
/// no enforcement, otherwise sidechain records win and the parent's map fills
/// only ids the records do not cover.
pub fn reconstruct_resumed_state(
    parent_replacements: Option<&BTreeMap<String, String>>,
    resumed: &ResumedAgent,
) -> Option<ContentReplacementState> {
    let parent = parent_replacements.map(|replacements| ContentReplacementState {
        seen_ids: replacements.keys().cloned().collect(),
        replacements: replacements.clone(),
    });
    reconstruct_for_subagent_resume(parent.as_ref(), &resumed.messages, &resumed.records)
}

/// Apply the per-message budget to a request copy and return the records that
/// must be persisted to the sidechain transcript.
///
/// This is `query.ts:381-392`'s `applyToolResultBudget` for a child run. It
/// runs on the request copy, never on the canonical `messages`, because legacy
/// stores the original content in the transcript and only the preview string in
/// the replacement record — which is what makes a fresh run's first decisions
/// and a resumed run's re-application byte-identical.
fn apply_resumed_budget(
    messages: &mut [RichMessage],
    state: &mut ContentReplacementState,
    budget: &ResumeBudget,
) -> Vec<ToolResultReplacementRecord> {
    let report = enforce_tool_result_budget(
        messages,
        state,
        &budget.skip_tool_names,
        budget.limit,
        budget.tool_results_dir.as_deref(),
    );
    report.newly_replaced
}

/// The child loop's proactive auto-compaction check.
///
/// The parent asks `compact::auto_compact_decision` every turn and compacts
/// when the estimate crosses the model's threshold (`main.rs`'s
/// `auto_compact_decision` call site). Without the same check a child only
/// compacted REACTIVELY, on a prompt-too-long rejection, and exactly once: a
/// long Explore/Plan run that hit a second rejection died. This reuses the
/// parent's decision function unchanged, with the child's own query source so
/// the recursion guards still recognize a compaction fork, and then compacts
/// through the same [`compact_subagent_messages`] the reactive path already
/// uses — so there is no second compaction implementation to drift.
///
/// `estimated_tokens` measures the fully assembled, budgeted request, adjusted
/// by the most recent matching input-usage anchor when one exists. The caller
/// rebuilds that request after a successful compaction before retrying.
fn auto_compact_subagent_if_needed(
    client: &ApiClient,
    messages: &mut Vec<RichMessage>,
    estimated_tokens: i64,
    tracking: &crate::compact::AutoCompactTracking,
    cancel: &CancellationToken,
) -> Result<bool> {
    let decision = crate::compact::auto_compact_decision(
        &crate::compact::AutoCompactInputs {
            token_count: estimated_tokens,
            // Snip compaction is a legacy stub; the child has no freed-token
            // delta to subtract (same as the parent's call site).
            snip_tokens_freed: 0,
            auto_compact_threshold: crate::compact::auto_compact_threshold_for_deployment(
                &client.model(),
                Some(&client.deployment_origin()),
            ),
            auto_compact_enabled: crate::compact::is_auto_compact_enabled_for_process(),
            // `agent:custom` — a child `query()` fork, not the main thread, but
            // also not one of the compaction sources `is_compaction_query_source`
            // treats as non-recursable.
            query_source: Some("agent:custom"),
            gates: crate::compact::CompactFeatureGates::default(),
        },
        Some(tracking),
        false,
    );
    if !decision.should_compact() {
        return Ok(false);
    }
    compact_subagent_messages(client, messages, cancel)
}

/// The input usage belongs to a specific complete request, including its
/// static context and schemas. Estimate only the difference to the next request.
/// This remains correct when a response is retained only in OutputContinuation,
/// when a final-answer retry drops private reasoning, or when ToolSearch changes
/// the advertised schemas. None of those transitions has a stable transcript
/// "last assistant" boundary.
#[derive(Clone, Copy, Debug, Default)]
struct SubagentRequestUsage {
    anchor: Option<(i64, i64)>,
}

impl SubagentRequestUsage {
    fn estimate(&self, request_tokens: i64) -> i64 {
        self.anchor
            .map_or(request_tokens, |(input_tokens, previous_estimate)| {
                input_tokens
                    .saturating_add(request_tokens.saturating_sub(previous_estimate))
                    .max(0)
            })
    }

    fn observe(
        &mut self,
        provider: crate::api::ProviderKind,
        usage: Option<&Value>,
        request_tokens: i64,
    ) {
        // A response with missing/zero input usage cannot describe the request
        // just sent, even if it reports output tokens. Clear rather than reuse
        // the previous response's unrelated boundary.
        self.anchor = usage
            .and_then(|usage| subagent_reported_input_tokens(provider, usage))
            .map(|tokens| (i64::try_from(tokens).unwrap_or(i64::MAX), request_tokens));
    }

    fn clear(&mut self) {
        self.anchor = None;
    }
}

fn subagent_reported_input_tokens(
    provider: crate::api::ProviderKind,
    usage: &Value,
) -> Option<u64> {
    let field = |name| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    let input = if provider.is_anthropic_messages() {
        // Anthropic's uncached input and both cache buckets are disjoint.
        field("input_tokens")
            .saturating_add(field("cache_creation_input_tokens"))
            .saturating_add(field("cache_read_input_tokens"))
    } else {
        // Chat/Responses input already includes cached tokens. Their nested
        // cache details (and gateway cached_tokens aliases) are subsets.
        ["input_tokens", "prompt_tokens", "promptTokenCount"]
            .iter()
            .find_map(|key| usage.get(*key).and_then(Value::as_u64))
            .unwrap_or(0)
    };
    (input > 0).then_some(input)
}

/// Conservative estimate of the exact request copy, including system text and
/// normalized lazy instruction attachments. This also sees initial context
/// inserted by ConversationContext::request_history before this helper runs.
fn estimate_subagent_request_tokens(
    messages: &[RichMessage],
    tools: &[ToolDefinition],
) -> Result<i64> {
    let countable = crate::instruction_context::request_history(messages)?;
    let history = crate::compact::estimate_request_messages_tokens(&countable);
    if tools.is_empty() {
        return Ok(history);
    }
    let schemas = Value::Array(tools.iter().map(ToolDefinition::as_json).collect()).to_string();
    Ok(history.saturating_add(crate::compact::pad_token_estimate(
        crate::compact::rough_token_count(&schemas),
    )))
}

/// Reactive compaction for one child run (`query.ts:1119-1160`).
///
/// The child has no `Session` to compact and no boundary records to write, so
/// this mirrors the parent's in-memory fallback: summarize every API round
/// except the most recent one and replace that prefix with the standard
/// continuation message. The leading system prompt is preserved.
///
/// Only the in-memory conversation changes. The sidechain transcript keeps the
/// original turns byte-for-byte; a later resume therefore replays the real
/// history and re-applies its own replacement records.
fn compact_subagent_messages(
    client: &ApiClient,
    messages: &mut Vec<RichMessage>,
    cancel: &CancellationToken,
) -> Result<bool> {
    let system_count = messages
        .iter()
        .take_while(|message| message.role == "system")
        .count();
    let conversation = &messages[system_count..];
    if conversation.len() < 3 {
        return Ok(false);
    }
    let Some(prefix_end) = crate::compact::rich_compact_prefix_end(conversation) else {
        return Ok(false);
    };
    let transcript = subagent_conversation_transcript(&conversation[..prefix_end])?;
    let summary = request_subagent_compact_summary(client, &transcript, cancel)?;
    let mut summary_message = RichMessage::user(crate::session::compact_user_summary_message(
        &summary, true, None, false,
    ));
    summary_message
        .content
        .extend(crate::instruction_context::compaction_attachments(
            &conversation[..prefix_end],
            &conversation[prefix_end..],
        ));
    messages.splice(
        system_count..system_count + prefix_end,
        std::iter::once(summary_message),
    );
    Ok(true)
}

/// `request_compact_summary`'s child-side equivalent (`main.rs` owns the
/// parent's copy): the byte-pinned compact prompt, the aux provider call with
/// thinking disabled, prompt-too-long head-drop retry, and the same guards.
fn request_subagent_compact_summary(
    client: &ApiClient,
    transcript: &str,
    cancel: &CancellationToken,
) -> Result<String> {
    crate::request_summary_text(
        client,
        &crate::compact::get_compact_prompt(None),
        transcript,
        cancel,
    )
}

/// Use the same bounded JSONL and safe identity groups as the parent.
fn subagent_conversation_transcript(messages: &[RichMessage]) -> Result<String> {
    Ok(crate::compact::project_rich_compact_transcript(messages)?.text)
}

/// The run-loop seed for one resumed child: prior turns (never re-appended to
/// the transcript), the reconstructed budget state, the budget inputs, and the
/// contexts the run's `SubagentStart` hooks produced.
///
/// `hook_contexts` is part of the seed rather than the request because legacy
/// appends the `SubagentStart` context message to `initialMessages` AFTER the
/// new prompt (`runAgent.ts:545-555`), and a resumed run's message list is the
/// seed's prior turns plus that prompt. A fresh run injects the same contexts
/// through [`SubagentRequest::additional_contexts`], which
/// [`first_user_message`] folds into the first user turn.
struct ResumedSeed {
    messages: Vec<RichMessage>,
    state: Option<ContentReplacementState>,
    budget: ResumeBudget,
    hook_contexts: Vec<String>,
}

/// `resumeAgent.ts:99-112`: pick the original definition by the persisted
/// `agentType`, else the general-purpose fallback.
fn resumed_definition(
    roster: &[AgentDefinition],
    agent_type: Option<&str>,
    builtin_identity: Option<&str>,
) -> Result<AgentDefinition> {
    let wanted = agent_type.unwrap_or("general-purpose");
    if let Some(identity) = builtin_identity {
        if identity != wanted {
            bail!("saved built-in identity does not match agent type");
        }
        if let Some(definition) = roster.iter().find(|definition| {
            definition.source == crate::agents::AgentSource::BuiltIn
                && definition.agent_type == identity
        }) {
            return Ok(definition.clone());
        }
        if let Some(definition) = crate::agents::built_in_agents()
            .into_iter()
            .find(|definition| definition.agent_type == identity)
        {
            return Ok(definition);
        }
    }
    if let Some(definition) = roster
        .iter()
        .find(|definition| definition.agent_type == wanted)
    {
        return Ok(definition.clone());
    }
    if wanted != "general-purpose"
        && let Some(definition) = roster
            .iter()
            .find(|definition| definition.agent_type == "general-purpose")
    {
        return Ok(definition.clone());
    }
    crate::agents::active_agents(
        &crate::agents::load_agents_with_default_plugins(&crate::agents::default_setting_sources())
            .all,
    )
    .into_iter()
    .find(|definition| definition.agent_type == wanted)
    .with_context(|| format!("agent type '{wanted}' not found"))
}

fn resumed_access_mode(
    agent_type: Option<&str>,
    saved_mode: Option<crate::agents::SubagentAccessMode>,
) -> crate::agents::SubagentAccessMode {
    saved_mode.unwrap_or_default().most_restrictive(
        crate::agents::SubagentAccessMode::legacy_resume_default(agent_type),
    )
}

#[cfg(test)]
mod access_mode_resume_tests {
    use super::*;

    fn read_sidecar(value: Value) -> Result<SavedAgentMetadata> {
        let directory = tempfile::tempdir()?;
        let transcript = directory.path().join("agent.jsonl");
        std::fs::write(agent_metadata_path(&transcript), value.to_string())?;
        read_agent_metadata(&transcript)
    }

    #[test]
    fn old_sidecars_default_to_standard_except_legacy_explore_and_plan() {
        let old_generic = read_sidecar(json!({
            "agentType": "general-purpose",
            "cwd": "E:/workspace"
        }))
        .expect("valid historical metadata");
        assert_eq!(old_generic.access_mode, None);
        assert_eq!(
            resumed_access_mode(old_generic.agent_type.as_deref(), old_generic.access_mode),
            crate::agents::SubagentAccessMode::Standard
        );

        let old_explore = read_sidecar(json!({
            "agentType": "Explore",
            "cwd": "E:/workspace"
        }))
        .expect("valid historical Explore metadata");
        assert_eq!(old_explore.access_mode, None);
        assert_eq!(
            resumed_access_mode(old_explore.agent_type.as_deref(), old_explore.access_mode),
            crate::agents::SubagentAccessMode::ReadOnly
        );
    }

    #[test]
    fn sidecar_access_mode_round_trips_and_invalid_values_fail_closed() {
        let directory = tempfile::tempdir().expect("metadata test directory");
        let transcript = directory.path().join("agent.jsonl");
        std::fs::write(
            agent_metadata_path(&transcript),
            json!({
                "agentType": "Explore",
                "accessMode": "read_only",
                "builtinIdentity": "Explore"
            })
            .to_string(),
        )
        .expect("write valid sidecar");
        let metadata = read_agent_metadata(&transcript).expect("read valid sidecar");
        assert_eq!(
            metadata.access_mode,
            Some(crate::agents::SubagentAccessMode::ReadOnly)
        );
        assert_eq!(metadata.builtin_identity.as_deref(), Some("Explore"));

        std::fs::write(
            agent_metadata_path(&transcript),
            json!({ "agentType": "Explore", "accessMode": "write" }).to_string(),
        )
        .expect("write invalid sidecar");
        assert!(read_agent_metadata(&transcript).is_err());
    }

    #[test]
    fn saved_builtin_identity_selects_builtin_and_standard_cannot_weaken_it() {
        let builtin = crate::agents::built_in_agents()
            .into_iter()
            .find(|definition| definition.agent_type == "Explore")
            .expect("Explore built-in");
        let mut same_name_override = builtin.clone();
        same_name_override.source = crate::agents::AgentSource::Project;
        same_name_override.access_mode = crate::agents::SubagentAccessMode::Standard;
        let resumed = resumed_definition(&[same_name_override], Some("Explore"), Some("Explore"))
            .expect("saved built-in identity resolves");
        assert_eq!(resumed.source, crate::agents::AgentSource::BuiltIn);
        assert_eq!(
            resumed.access_mode,
            crate::agents::SubagentAccessMode::ReadOnly
        );

        let effective = resumed_access_mode(
            Some("Explore"),
            Some(crate::agents::SubagentAccessMode::Standard),
        );
        assert_eq!(effective, crate::agents::SubagentAccessMode::ReadOnly);
    }

    #[test]
    fn builtin_read_only_mode_survives_metadata_write_and_resume_resolution() {
        let directory = tempfile::tempdir().expect("metadata test directory");
        let transcript = directory.path().join("agent.jsonl");
        let definition = crate::agents::built_in_agents()
            .into_iter()
            .find(|definition| definition.agent_type == "Explore")
            .expect("Explore built-in");
        let input = crate::agents::AgentToolInput {
            description: "inspect".into(),
            prompt: "read sources".into(),
            subagent_type: Some("Explore".into()),
            model: None,
            model_tier: None,
            effort: None,
            run_in_background: true,
            name: None,
            team_name: None,
            mode: None,
            isolation: None,
            cwd: None,
        };
        let options = crate::agents::SubagentRunOptions {
            available_tools: vec!["Read".into(), "Glob".into(), "Grep".into()],
            cwd: directory.path().to_path_buf(),
            parent_session_id: "session".into(),
            ..crate::agents::SubagentRunOptions::default()
        };
        let request = crate::agents::build_subagent_request(&definition, &input, &options, "a1");
        write_agent_metadata(&transcript, &request, &request.cwd, None)
            .expect("write capability sidecar");
        let saved = read_agent_metadata(&transcript).expect("read capability sidecar");
        assert_eq!(
            saved.access_mode,
            Some(crate::agents::SubagentAccessMode::ReadOnly)
        );
        assert_eq!(saved.builtin_identity.as_deref(), Some("Explore"));

        let mut override_definition = definition.clone();
        override_definition.source = crate::agents::AgentSource::Project;
        override_definition.access_mode = crate::agents::SubagentAccessMode::Standard;
        let resumed = resumed_definition(
            &[override_definition],
            saved.agent_type.as_deref(),
            saved.builtin_identity.as_deref(),
        )
        .expect("saved built-in definition is restored");
        let effective = resumed.access_mode.most_restrictive(resumed_access_mode(
            saved.agent_type.as_deref(),
            saved.access_mode,
        ));
        assert_eq!(resumed.source, crate::agents::AgentSource::BuiltIn);
        assert_eq!(effective, crate::agents::SubagentAccessMode::ReadOnly);
    }
}

/// The hook set one resumed child fires through: the caller's snapshot plus the
/// resumed definition's frontmatter hooks, registered under the same agent id.
///
/// This is the resume half of `runAgent.ts:557-575`. A fresh run builds it in
/// `agents::run_hook_set` from the id `start_subagent` just minted; a resume
/// reuses the persisted id, so `resumeAgentBackground`
/// (`resumeAgent.ts:141-178`) reaches the same `runAgent` and re-registers the
/// same hooks. Skipping it does not merely lose the retargeted `SubagentStop`:
/// the prior run cleared its registration on exit (`runAgent.ts:816-822`), so
/// the resumed child would execute with no frontmatter hooks at all.
///
/// Registration goes through `agents::register_agent_frontmatter_hooks`, the
/// same wrapper the two inline call sites use, so `Stop` → `SubagentStop` and
/// the `agent_id` scoping stay one implementation. `None` is returned only
/// when there is nothing to fire: no caller snapshot and no registrable
/// document (legacy's `agentDefinition.hooks === undefined` or an unparseable
/// block, `registerFrontmatterHooks.ts:26-34`).
fn resumed_hook_set(
    parent: Option<&crate::hooks::ProcessHooks>,
    agent_id: &str,
    definition: &AgentDefinition,
) -> Option<crate::hooks::ProcessHooks> {
    let Some(hooks) = definition.hooks.as_ref() else {
        return parent.cloned();
    };
    let mut session_hooks = crate::hooks::SessionHooks::new();
    let registration =
        crate::agents::register_agent_frontmatter_hooks(&mut session_hooks, agent_id, Some(hooks));
    if registration.registered == 0 {
        return parent.cloned();
    }
    let mut run_hooks = parent
        .cloned()
        .unwrap_or_else(crate::hooks::ProcessHooks::new);
    session_hooks.apply_to(agent_id, &mut run_hooks);
    Some(run_hooks)
}

#[cfg(test)]
mod mirror_redaction_tests {
    use super::*;
    use crate::api::{ProviderTurn, ResponsesReasoningItem, ResponsesReasoningSource};

    #[test]
    fn mirrored_subagent_jsonl_strips_responses_reasoning_while_private_transcript_retains_state() {
        let dir = tempfile::tempdir().expect("tempdir for subagent transcript regression");
        let native_root = dir.path().join("native");
        let transcript_path = native_root.join("subagents").join("agent-redaction.jsonl");
        let mirror_path = dir.path().join("mirror").join("agent-redaction.output");
        let cwd = dir.path();

        let source = ResponsesReasoningSource::new(
            &reqwest::Url::parse("https://responses.example.test/v1/responses")
                .expect("synthetic responses endpoint"),
            "gpt-synthetic-subagent-model",
        )
        .expect("synthetic responses reasoning source");

        let mut reasoning = ResponsesReasoningItem::received(&json!({
            "type": "reasoning",
            "id": "rs_subagent_opaque_001",
            "status": "completed",
            "encrypted_content": "opaque-subagent-encrypted-resume-blob",
            "summary": [
                {"type": "summary_text", "text": "synthetic subagent reasoning summary"}
            ]
        }))
        .expect("synthetic responses reasoning item");
        reasoning
            .bind_received(&source)
            .expect("bind synthetic responses reasoning source");

        let turn = ProviderTurn {
            content: vec![
                ContentBlock::ResponsesReasoning(reasoning.clone()),
                ContentBlock::Text("synthetic subagent final answer".to_owned()),
            ],
            tool_calls: Vec::new(),
            usage: None,
            stop_reason: Some("end_turn".to_owned()),
            status: TurnStatus::Completed,
            message_id: Some("msg_synthetic_subagent".to_owned()),
        };

        let mut chain = TranscriptChain::open(
            native_root.clone(),
            transcript_path.clone(),
            Some(mirror_path.clone()),
            "agent-redaction",
        );
        chain
            .append_turn(&turn, cwd)
            .expect("append assistant turn to native transcript and mirror");

        // 1. Mirrored public JSONL must strip opaque reasoning state and metadata.
        let mirror_raw =
            std::fs::read_to_string(&mirror_path).expect("read mirrored subagent JSONL");
        let mirror_lines: Vec<&str> = mirror_raw.lines().collect();
        assert_eq!(mirror_lines.len(), 1);
        assert!(!mirror_raw.contains("encrypted_content"));
        assert!(!mirror_raw.contains("opaque-subagent-encrypted-resume-blob"));
        assert!(!mirror_raw.contains("codeness_responses_reasoning"));
        assert!(!mirror_raw.contains("endpoint_sha256"));
        assert!(!mirror_raw.contains("gpt-synthetic-subagent-model"));
        assert!(!mirror_raw.contains("rs_subagent_opaque_001"));

        let mirror_entry: Value =
            serde_json::from_str(mirror_lines[0]).expect("parse mirrored subagent JSONL");
        assert_eq!(
            mirror_entry["message"]["content"][0],
            json!({
                "type": "thinking",
                "thinking": "synthetic subagent reasoning summary"
            })
        );
        assert_eq!(
            mirror_entry["message"]["content"][1],
            json!({
                "type": "text",
                "text": "synthetic subagent final answer"
            })
        );

        // 2. Native private transcript must retain full opaque resume state.
        let private_raw =
            std::fs::read_to_string(&transcript_path).expect("read native private transcript");
        let private_lines: Vec<&str> = private_raw.lines().collect();
        assert_eq!(private_lines.len(), 1);
        let private_entry: Value =
            serde_json::from_str(private_lines[0]).expect("parse native private transcript");
        let stored_block = &private_entry["message"]["content"][0];
        assert_eq!(stored_block["type"], "codeness_responses_reasoning");
        assert_eq!(
            stored_block["payload"]["item"]["encrypted_content"],
            "opaque-subagent-encrypted-resume-blob"
        );
        assert_eq!(
            stored_block["payload"]["item"]["id"],
            "rs_subagent_opaque_001"
        );
        assert_eq!(
            stored_block["payload"]["source"]["model"],
            "gpt-synthetic-subagent-model"
        );
        assert!(
            stored_block["payload"]["source"]["endpoint_sha256"]
                .as_str()
                .is_some_and(|hex| hex.len() == 64)
        );
        let restored = ResponsesReasoningItem::from_storage(stored_block)
            .expect("restore opaque reasoning from native private transcript");
        assert_eq!(restored, reasoning);
        restored
            .check_source(&source)
            .expect("native private transcript retains replay-valid source and payload");

        // 3. Mirroring fails closed on malformed JSONL rather than leaking raw bytes.
        let malformed_path = dir.path().join("mirror").join("malformed.output");
        assert!(
            append_mirror_line(&malformed_path, b"{not-json opaque-unparsed-secret\n").is_err()
        );
        assert!(!malformed_path.exists());
    }
}

#[cfg(test)]
mod post_tool_settlement_tests {
    use super::*;
    use crate::agents::{SubagentAccessMode, SubagentInitialInstructions};
    use crate::api::{ApiFormat, ProviderKind};
    use crate::tools::{ToolCall, ToolResult};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex as StdMutex;

    struct RecordingHost {
        calls: StdMutex<Vec<ToolCall>>,
    }

    impl SubagentToolHost for RecordingHost {
        fn supports_parallel(&self) -> bool {
            true
        }

        fn execute(&self, call: &ToolCall) -> ToolResult {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(call.clone());
            ToolResult::success(&call.id, "wrote-the-file")
        }
    }

    fn read_one_request(socket: &mut TcpStream) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let count = socket.read(&mut chunk).expect("read child request");
            if count == 0 {
                return;
            }
            buffer.extend_from_slice(&chunk[..count]);
            let text = String::from_utf8_lossy(&buffer);
            if let Some(header_end) = text.find("\r\n\r\n") {
                let length = text
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buffer.len() >= header_end + 4 + length {
                    return;
                }
            }
        }
    }

    fn scripted_server(responses: Vec<Value>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind provider fixture");
        let address = listener.local_addr().expect("get provider fixture address");
        let server = std::thread::spawn(move || {
            for response in responses {
                let (mut socket, _) = listener.accept().expect("accept child request");
                read_one_request(&mut socket);
                let body = response.to_string();
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket
                    .write_all(headers.as_bytes())
                    .expect("write response headers");
                socket
                    .write_all(body.as_bytes())
                    .expect("write response body");
            }
        });
        (format!("http://{address}"), server)
    }

    fn request(cwd: &Path) -> SubagentRequest {
        SubagentRequest {
            agent_id: "agent-post-hook-settlement".to_owned(),
            session_id: "parent-session".to_owned(),
            parent_tool_use_id: None,
            agent_type: "general-purpose".to_owned(),
            access_mode: SubagentAccessMode::Standard,
            initial_instructions: SubagentInitialInstructions::Load,
            system_prompt: "You are a subagent.".to_owned(),
            builtin_identity: None,
            model_from_agent_selector: false,
            prompt: "write then read".to_owned(),
            tools: vec!["Write".to_owned(), "Read".to_owned()],
            model: None,
            model_tier: None,
            effort: None,
            permission_mode: None,
            max_turns: None,
            cwd: cwd.to_path_buf(),
            additional_contexts: Vec::new(),
            initial_user_message: None,
            is_async: false,
            background: false,
            parent_advertised_tools: None,
            critical_system_reminder: None,
        }
    }

    fn settings(base_url: String, data_dir: &Path) -> Settings {
        Settings {
            api_format: ApiFormat::Anthropic,
            provider: Some(ProviderKind::Anthropic),
            base_url,
            model: "test-model".to_owned(),
            max_tokens: Some(64),
            api_key: "test-token".to_owned(),
            bearer_auth: false,
            headers: Default::default(),
            config_dir: data_dir.to_path_buf(),
            state_dir: data_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
        }
    }

    fn blocking_post_tool_hook(dir: &Path) -> crate::hooks::ProcessHooks {
        let command = if cfg!(windows) {
            r#"Write-Output '{"decision":"block","reason":"settlement probe"}'"#.to_owned()
        } else {
            r#"printf '%s' '{"decision":"block","reason":"settlement probe"}'"#.to_owned()
        };
        crate::hooks::ProcessHooks::new()
            .with_session_env_config(crate::hooks::SessionEnvConfig {
                config_home: dir.join("config-home"),
                platform_supported: false,
            })
            .with_command(
                crate::hooks::HookEvent::PostToolUse,
                crate::hooks::HookCommand::shell_command(
                    command,
                    crate::hooks::HookShell::default_for_platform(),
                ),
            )
    }

    #[test]
    fn post_tool_hook_failure_preserves_completed_write_and_placeholders() {
        let dir = tempfile::tempdir().expect("temporary subagent fixture");
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).expect("create data directory");
        let (base_url, server) = scripted_server(vec![json!({
            "content": [
                {"type": "text", "text": "writing"},
                {"type": "tool_use", "id": "toolu_w", "name": "Write", "input": {"file_path": "out.txt", "content": "hello"}},
                {"type": "tool_use", "id": "toolu_r", "name": "Read", "input": {"file_path": "out.txt"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })]);
        let settings = settings(base_url, &data_dir);
        let host = Arc::new(RecordingHost {
            calls: StdMutex::new(Vec::new()),
        });
        let runner = SubagentRunnerImpl::new(settings, host.clone(), data_dir)
            .with_process_hooks(blocking_post_tool_hook(dir.path()));
        let request = request(dir.path());
        let transcript_path = runner.transcript_path(&request);

        let error = runner
            .run(&request)
            .expect_err("a blocking post-tool hook fails the run");
        server
            .join()
            .expect("synthetic provider thread must finish");
        assert!(
            error.to_string().contains("post-tool hook blocked Write"),
            "{error:#}"
        );

        let transcript = crate::session_jsonl::read_transcript_strict(&transcript_path)
            .expect("read completed subagent transcript");
        let assistant_calls = transcript
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Assistant)
            .flat_map(|entry| &entry.blocks)
            .filter_map(|block| match block {
                crate::session_jsonl::TranscriptBlock::ToolUse { id, name, .. } => {
                    Some((id.as_str(), name.as_str()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let results = transcript
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::User)
            .flat_map(|entry| &entry.blocks)
            .filter_map(|block| match block {
                crate::session_jsonl::TranscriptBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    content,
                } => Some((tool_use_id.as_str(), *is_error, content.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(assistant_calls, [("toolu_w", "Write"), ("toolu_r", "Read")]);
        assert_eq!(results.len(), assistant_calls.len());
        assert_eq!(results[0].0, "toolu_w");
        assert!(!results[0].1);
        assert_eq!(results[0].2, "wrote-the-file");
        assert_eq!(results[1].0, "toolu_r");
        assert!(results[1].1);
        assert!(results[1].2.contains("not executed"), "{}", results[1].2);

        let executed = host
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0].id, "toolu_w");
        assert_eq!(executed[0].name, "Write");
    }

    #[test]
    fn capped_continuation_keeps_text_and_settles_every_read_once() {
        let cut = |text: &str| {
            json!({
                "content": [{"type":"text", "text":text}],
                "stop_reason":"max_tokens",
                "usage":{"input_tokens":10,"output_tokens":2}
            })
        };
        let reads = |text: &str, first: &str, second: &str| {
            json!({
                "content": [
                    {"type":"text", "text":text},
                    {"type":"tool_use", "name":"Read", "id":first, "input":{"file_path":"a"}},
                    {"type":"tool_use", "name":"Read", "id":second, "input":{"file_path":"b"}}
                ],
                "stop_reason":"tool_use",
                "usage":{"input_tokens":12,"output_tokens":3}
            })
        };
        for (allowed, marker) in [
            (3, crate::agents::SUBAGENT_BUDGET_MARKER),
            (4, crate::agents::SUBAGENT_TRUNCATED_MARKER),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let data_dir = dir.path().join("data");
            std::fs::create_dir_all(&data_dir).unwrap();
            let (base_url, server) = scripted_server(vec![
                cut("A-"),
                reads("B-", "a", "b"),
                cut("C-"),
                reads("D", "c", "d"),
            ]);
            let host = Arc::new(RecordingHost {
                calls: StdMutex::new(Vec::new()),
            });
            let limits = crate::agent_execution::ResourceLimits {
                max_tool_calls: Some(allowed),
                max_turns: Some(2),
                ..crate::agent_execution::ResourceLimits::unlimited()
            };
            let runner =
                SubagentRunnerImpl::new(settings(base_url, &data_dir), host.clone(), data_dir)
                    .with_agent_resource_limits(limits);
            let outcome = runner.run(&request(dir.path())).unwrap();
            assert_eq!(outcome.last_assistant_message.as_deref(), Some("A-B-C-D"));
            assert_eq!(outcome.content.len(), 2);
            assert_eq!(outcome.content[0].text, "A-B-C-D");
            assert_eq!(outcome.content[1].text, marker);
            server.join().unwrap();
            assert_eq!(
                (outcome.usage.input_tokens, outcome.usage.output_tokens),
                (44, 10)
            );
            let transcript =
                crate::session_jsonl::read_transcript_strict(&outcome.transcript_path.unwrap())
                    .unwrap();
            let messages = transcript
                .entries
                .iter()
                .filter(|entry| entry.kind == EntryKind::Assistant)
                .map(|entry| entry.text_content())
                .collect::<Vec<_>>();
            assert_eq!(messages, ["A-B-", "C-D"]);
            let results = transcript
                .entries
                .iter()
                .flat_map(|entry| &entry.blocks)
                .filter_map(|block| match block {
                    crate::session_jsonl::TranscriptBlock::ToolResult {
                        tool_use_id,
                        is_error,
                        ..
                    } => Some((tool_use_id.as_str(), *is_error)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                results,
                [
                    ("a", false),
                    ("b", false),
                    ("c", false),
                    ("d", allowed == 3)
                ]
            );
            let calls = host.calls.lock().unwrap();
            let mut ids = calls
                .iter()
                .map(|call| call.id.as_str())
                .collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, &["a", "b", "c", "d"][..allowed as usize]);
        }
    }
}
