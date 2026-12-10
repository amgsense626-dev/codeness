//! Production [`SubagentRunner`] for the Agent tool: drives a real
//! model-call -> tool_use -> execute -> tool_result -> model-call loop.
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
use std::time::Instant;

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
    /// still run through permission_decision below.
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
fn chain_find<'a, T>(error: &'a anyhow::Error) -> Option<&'a T>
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
    lazy_settings: Option<crate::instruction_context::LazySettings>,
    /// The parent session's `ENABLE_LSP_TOOL` advertisement gate. The pool
    /// itself rides on the cloned [`crate::tools::LocalTools`]; this flag lets
    /// [`SubagentToolHost::definitions_for`] put the LSP definition on the
    /// child's wire only when the parent would have advertised it. Bare mode is
    /// read from [`LazyBase::bare`], which `--bare` reaches as
    /// `CLAUDE_CODE_SIMPLE`.
    lsp_enabled: bool,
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
            lazy_settings: None,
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
        let paths = match &base.paths {
            Some(paths) => paths,
            None => {
                resolved = crate::config::SettingsPaths::resolve().ok()?;
                &resolved
            }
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
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
        let bare = self
            .lazy_base
            .as_ref()
            .map(|base| base.bare)
            .unwrap_or_else(|| crate::config::env_truthy("CLAUDE_CODE_SIMPLE"));
        self.lsp_enabled
            && !bare
            && self
                .tools
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_lsp_connected()
    }
}

impl SubagentToolHost for LocalToolsHost {
    fn initial_context(
        &self,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<crate::context::ConversationContext> {
        let Some(base) = &self.lazy_base else {
            return Ok(crate::context::ConversationContext::default());
        };
        let mut paths = match &base.paths {
            Some(paths) => paths.clone(),
            None => crate::config::SettingsPaths::resolve()?,
        };
        paths.cwd = self.root();
        // for_run derived these only from the parent's opted-in extra roots.
        // Its primary root, added as a tool-access root by for_subagent, must
        // never accidentally become an eager --add-dir instruction source.
        let additional = self
            .lazy_settings
            .as_ref()
            .map(|settings| settings.options.additional_directories.as_slice())
            .unwrap_or(&[]);
        let context = crate::context::ConversationContext::load_at(
            &paths,
            additional,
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
            lazy_settings: None,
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
        child.lazy_settings = child.lazy_settings_at(&root, &add_dir);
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
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .execute(call)
    }

    fn execute_with_cancel(
        &self,
        call: &ToolCall,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> ToolResult {
        self.tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .fork();
        let result = fork.execute_with_cancel(call, cancelled);
        let meta_notes = fork.take_meta_notes();
        self.tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .merge_from(&fork);
        (result, meta_notes)
    }

    fn take_skill_invocation(&self) -> Option<crate::tools::SkillInvocation> {
        self.tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take_last_skill_invocation()
    }

    fn take_meta_notes(&self) -> Vec<Vec<crate::api::ContentBlock>> {
        self.tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
        let mut locked = self
            .tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::instruction_context::load_workspace_batch(
            self.lazy_settings.as_ref(),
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
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
}

impl ParentTurn {
    fn child_options(&self, child_effort: Option<&str>, tools: Vec<ToolDefinition>) -> RichOptions {
        let disabled = |tools: Vec<ToolDefinition>| RichOptions {
            tools,
            thinking_mode: Some("disabled".into()),
            ..Default::default()
        };
        // The parent's hard close is absolute: env cannot re-enable it.
        if self.thinking_mode.as_deref() == Some("disabled")
            || self.effort.as_deref() == Some("none")
            || crate::config::env_truthy("CLAUDE_CODE_DISABLE_THINKING")
        {
            return disabled(tools);
        }
        // A child request is resolved like a fresh one, so `EffortEnv` is
        // reapplied here instead of inheriting the parent's already-resolved
        // value. `auto` suppresses every level; a concrete env level outranks
        // the agent's explicit effort; only when the env is unset do the agent
        // and then the parent get a say.
        let reasoning_effort = match crate::model_runtime::EffortEnv::from_env() {
            Some(crate::model_runtime::EffortEnv::Auto) => None,
            Some(crate::model_runtime::EffortEnv::Level(level)) => Some(level),
            None => {
                let chosen = child_effort.or(self.effort.as_deref());
                if chosen == Some("none") {
                    return disabled(tools);
                }
                chosen.map(str::to_owned)
            }
        };
        RichOptions {
            tools,
            // `auto` masks the effort level, not the thinking switch or budget.
            thinking_mode: self.thinking_mode.clone(),
            thinking_budget_tokens: self.budget,
            reasoning_effort,
            ..Default::default()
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
    parent_turn: Mutex<ParentTurn>,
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
            // Standalone maintenance runners have no issuing parent turn. Leave
            // every field unset: `Some("disabled")` here made background,
            // resume and maintenance children run with thinking hard-off even
            // when the parent session had it on — the "same model, same prompt,
            // worse work" symptom. The normal Agent path calls
            // `set_parent_turn`, which still overrides this default.
            parent_turn: Mutex::new(ParentTurn::default()),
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
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_diagnostics(agent_id)
            .map(str::to_owned)
    }

    /// System-wide metrics/health summary for all runs observed by this runner.
    pub fn agent_system_summary(&self) -> String {
        self.runtime_monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
            parent_turn: Mutex::new(self.parent_turn()),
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

/// The ToolSearch pool for one child request.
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
    let payload = crate::hooks::payload(event, &call.name, &call.id, value);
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

/// A private cancellation source for one tool call. Both executors poll this
/// flag; cancelling the call never cancels a later tool in the same run.
struct ToolTimeout {
    cancelled: Arc<AtomicBool>,
    expired: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    monitor: Option<std::thread::JoinHandle<()>>,
}

impl ToolTimeout {
    fn new(duration: std::time::Duration, run_cancelled: Arc<AtomicBool>) -> Self {
        let cancelled = Arc::new(AtomicBool::new(run_cancelled.load(Ordering::Acquire)));
        let expired = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let thread_expired = Arc::clone(&expired);
        let thread_done = Arc::clone(&done);
        let thread_cancelled = Arc::clone(&cancelled);
        let monitor = std::thread::spawn(move || {
            let deadline = Instant::now() + duration;
            while !thread_done.load(Ordering::Acquire) {
                if run_cancelled.load(Ordering::Acquire) {
                    thread_cancelled.store(true, Ordering::Release);
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    thread_expired.store(true, Ordering::Release);
                    thread_cancelled.store(true, Ordering::Release);
                    break;
                }
                std::thread::park_timeout(remaining.min(std::time::Duration::from_millis(20)));
            }
        });
        Self {
            cancelled,
            expired,
            done,
            monitor: Some(monitor),
        }
    }

    fn finish(mut self) -> bool {
        self.stop();
        self.expired.load(Ordering::Acquire)
    }

    fn stop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(thread) = self.monitor.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

impl Drop for ToolTimeout {
    fn drop(&mut self) {
        self.stop();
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

/// Execute one run concurrently and return `(result, meta notes)` pairs in
/// `calls` order.
///
/// Each call runs on [`SubagentToolHost::execute_parallel`] in its own scoped
/// worker. Results are collected per slot by index, so a slower earlier call
/// cannot shift a later call's result onto the wrong id: the model's call order
/// is the wire order regardless of completion order. A worker that panics yields
/// an explicit failure rather than a missing slot, so the assistant turn always
/// keeps one `tool_result` per `tool_use`.
fn parallel_batch(
    host: &dyn SubagentToolHost,
    calls: &[ToolCall],
    cancel: &CancellationToken,
    cancellation_flag: &Arc<AtomicBool>,
    monitor: &crate::agent_diagnostics::AgentRunMonitor,
) -> Vec<(ToolResult, Vec<Vec<crate::api::ContentBlock>>)> {
    // Chunked (not one thread per call) so a wide batch cannot start more
    // workers than the parent's own `max_parallel`.
    let mut out: Vec<Option<(ToolResult, Vec<Vec<crate::api::ContentBlock>>)>> =
        (0..calls.len()).map(|_| None).collect();
    for (chunk_index, chunk) in calls.chunks(SUBAGENT_MAX_PARALLEL).enumerate() {
        let base = chunk_index * SUBAGENT_MAX_PARALLEL;
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(chunk.len());
            for (offset, call) in chunk.iter().enumerate() {
                // Start each timeout when its worker starts, rather than when
                // an earlier chunk starts. A slow call must remain recoverable
                // whether it runs alone or beside another read.
                handles.push((
                    offset,
                    scope.spawn(move || {
                        let tool_timeout = effective_tool_timeout(monitor);
                        let timeout = ToolTimeout::new(tool_timeout, Arc::clone(cancellation_flag));
                        let (mut result, mut notes) = host.execute_parallel(call, &|| {
                            cancellation_flag.load(Ordering::Acquire)
                                || cancel.is_cancelled()
                                || timeout.cancelled.load(Ordering::Acquire)
                        });
                        if timeout.finish() {
                            result = ToolResult::failure(
                                &call.id,
                                format!("tool execution timed out after {tool_timeout:?}"),
                            );
                            notes.clear();
                        }
                        (result, notes)
                    }),
                ));
            }
            for (offset, handle) in handles {
                let slot = base + offset;
                out[slot] = Some(handle.join().unwrap_or_else(|_| {
                    (
                        ToolResult::failure(
                            &calls[slot].id,
                            "tool execution panicked on a parallel worker",
                        ),
                        Vec::new(),
                    )
                }));
            }
        });
    }
    out.into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.unwrap_or_else(|| {
                (
                    ToolResult::failure(&calls[index].id, "tool execution produced no result"),
                    Vec::new(),
                )
            })
        })
        .collect()
}

impl SubagentRunner for SubagentRunnerImpl {
    fn set_parent_turn(&self, model: String, options: &RichOptions) {
        *self.parent_turn.lock().unwrap_or_else(|e| e.into_inner()) = ParentTurn {
            model: Some(model),
            thinking_mode: options.thinking_mode.clone(),
            budget: options.thinking_budget_tokens,
            effort: options.reasoning_effort.clone(),
        };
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
        let tool_names: Vec<String> = match &request.parent_advertised_tools {
            Some(pool) => request
                .tools
                .iter()
                .filter(|name| {
                    let wanted = canonical_tool_name(name);
                    pool.iter()
                        .any(|allowed| canonical_tool_name(allowed) == wanted)
                })
                .cloned()
                .collect(),
            None => request.tools.clone(),
        };
        let mut options =
            parent.child_options(request.effort.as_deref(), host.definitions_for(&tool_names));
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
        let context = host
            .initial_context(&|| cancel.is_cancelled())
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
        // child's ToolSearch set exactly as they do the parent's; `child_mcp`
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
        let execution = ParentTurn {
            model: Some(client.model()),
            thinking_mode: options.thinking_mode.clone(),
            budget: options.thinking_budget_tokens,
            effort: options.reasoning_effort.clone(),
        };
        write_agent_metadata(
            &transcript_path,
            &request.agent_type,
            &request.cwd,
            Some(&execution),
        )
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
        let mut assistant_texts: Vec<Vec<SubagentTextBlock>> = Vec::new();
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
        const MAX_CONSECUTIVE_CHILD_COMPACTIONS: u32 = 3;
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
                &crate::tool_discovery::request_history(&messages, search_enabled),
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
            let turn_usage = turn
                .usage
                .as_ref()
                .map(usage_from_value)
                .unwrap_or_default();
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
                        &turn, &options, total_tool_use_count > 0, continuation.awaiting_fragment(),
                    ) {
                        transcript.append_turn(&turn, &request.cwd)
                            .context("could not preserve subagent thinking-only recovery")?;
                        if let [ContentBlock::Text(instruction)] = history[1].content.as_slice() {
                            transcript.append_meta_text("user", instruction, &request.cwd)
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
            assistant_texts.push(text_blocks(&turn));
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
                        .map(|limit| limit.to_string());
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
                                    {
                                        if let Err(error) = monitor.complete_tool_call(
                                        &call.name,
                                        tool_started.elapsed(),
                                        false,
                                        Some(reason.clone()),
                                    ) {
                                            if settlement_error.is_none() {
                                                settlement_error = Some(error);
                                            }
                                        }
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
                                        {
                                            if let Err(error) = monitor.complete_tool_call(
                                            &call.name,
                                            tool_started.elapsed(),
                                            false,
                                            Some(
                                                "hook modification requires object tool input"
                                                    .to_owned(),
                                            ),
                                        ) {
                                                if settlement_error.is_none() {
                                                    settlement_error = Some(error);
                                                }
                                            }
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
                            {
                                if let Err(error) = monitor.complete_tool_call(
                                &call.name,
                                tool_started.elapsed(),
                                false,
                                Some(format!("{error:#}")),
                            ) {
                                    if settlement_error.is_none() {
                                        settlement_error = Some(error);
                                    }
                                }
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
                    {
                        if let Err(error) = monitor.complete_tool_call(
                        &call.name,
                        tool_started.elapsed(),
                        false,
                        Some(error),
                    ) {
                            if settlement_error.is_none() {
                                settlement_error = Some(error);
                            }
                        }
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
                    let end = index + calls.len();
                    let starts: Vec<Instant> = calls.iter().map(|_| Instant::now()).collect();
                    let completed =
                        parallel_batch(host.as_ref(), &calls, &cancel, &cancellation.flag, monitor);
                    // Every worker enters execute_parallel; timeout/panic only
                    // replaces its result after that call has been attempted.
                    round_executed_tool |= !calls.is_empty();
                    for ((call, (result, notes)), started) in
                        calls.iter().zip(completed).zip(starts.into_iter())
                    {
                        {
                            if let Err(error) = monitor.complete_tool_call(
                            &call.name,
                            started.elapsed(),
                            !result.is_error,
                            result.is_error.then(|| result.content.clone()),
                        ) {
                                if settlement_error.is_none() {
                                    settlement_error = Some(error);
                                }
                            }
                        }
                        results.push(ContentBlock::ToolResult(result));
                        // A parallel `Read` of an image/PDF records its note on
                        // its fork; push it right after this call's result, in
                        // model order, matching the serial arm.
                        meta_notes.extend(notes);
                    }
                    index = end;
                    continue;
                } else {
                    let tool_timeout = effective_tool_timeout(monitor);
                    // The timeout monitor flips a PRIVATE flag on expiry; it does
                    // NOT flip the run's shared cancellation flag. It used to,
                    // and then chose to return `Err(timed_out_run())` anyway, so
                    // one slow tool destroyed an entire subagent run and every
                    // finding it had already gathered. Legacy instead feeds the
                    // timeout back to the model as a tool_result and lets the
                    // turn continue. The guard still needs a flag to interrupt
                    // the blocking executor, so it polls its own.
                    let timeout = ToolTimeout::new(tool_timeout, Arc::clone(&cancellation.flag));
                    let mut result = dispatch_one(&actual, decision, |call| {
                        round_executed_tool = true;
                        child_mcp
                            .execute(call, &timeout.cancelled)
                            .unwrap_or_else(|| {
                                host.execute_with_cancel(call, &|| {
                                    cancellation.flag.load(Ordering::Acquire)
                                        || timeout.cancelled.load(Ordering::Acquire)
                                        || cancel.check().is_err()
                                })
                            })
                    })
                    .result;
                    // Join before sampling expiry so a deadline racing the
                    // executor's return cannot change the result afterwards.
                    if timeout.finish() {
                        result = ToolResult::failure(
                            &actual.id,
                            format!("tool execution timed out after {:?}", tool_timeout),
                        );
                    }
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
                        match run_child_tool_hook(
                            hooks,
                            event,
                            call,
                            json!({"content": result_content, "is_error": result_is_error}),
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
                let answered = results
                    .iter()
                    .filter(|block| {
                        matches!(
                            block,
                            ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. }
                        )
                    })
                    .count();
                for skipped in &turn.tool_calls[answered..] {
                    results.push(ContentBlock::ToolResult(ToolResult::failure(
                        &skipped.id,
                        "not executed: subagent batch settled early (post-tool hook failure or cancellation); completed results above are preserved",
                    )));
                }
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
                    .append_text(EntryKind::User, "user", &prompt, &request.cwd)
                    .context("could not write the subagent's skill prompt to its transcript")?;
                messages.push(RichMessage::user(prompt));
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

        // `finalizeAgentTool`: the last assistant message's text blocks; if the
        // final turn was a pure tool_use turn (a max-turns exit), fall back to
        // the most recent assistant turn that carried text.
        let mut content = assistant_texts
            .iter()
            .rev()
            .find(|blocks| !blocks.is_empty())
            .cloned()
            .unwrap_or_default();
        if truncated {
            content.push(SubagentTextBlock {
                text: truncation_marker.to_owned(),
            });
        }
        let last_assistant_message = assistant_texts
            .iter()
            .rev()
            .find(|blocks| !blocks.is_empty())
            .map(|blocks| {
                blocks
                    .iter()
                    .map(|block| block.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|text| !text.is_empty());

        Ok(SubagentOutcome {
            content,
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

#[cfg(test)]
impl BackgroundAgentRun {
    /// A handle whose worker has already finished, for tests that assert the
    /// caller's wiring rather than the run itself.
    pub fn completed_for_test(agent_id: impl Into<String>, output_file: PathBuf) -> Self {
        Self {
            agent_id: agent_id.into(),
            output_file,
            join: std::thread::spawn(|| {}),
        }
    }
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
        let definition = resumed_definition(&plan.roster, resumed.agent_type.as_deref())?;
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
            model_override: resumed.execution.as_ref().and_then(|saved| saved.model.clone()),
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
        if let Some(saved) = &resumed.execution {
            // SendMessage has no new effort override. Preserve even an unset
            // saved level (auto); a changed definition must not replace it.
            request.effort = saved.effort.clone();
        }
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
            // Restore the child's thinking switch/budget as well as its level,
            // but the live parent's hard close must remain absolute. The child
            // resolver still reapplies current effort/disable environment vars.
            let current = runner.parent_turn();
            runner.resumed_model = saved.model.clone();
            // The saved child model is already in request.model. Keep the
            // current parent as the policy baseline so a saved model does not
            // gain the allowlist exemption of a currently selected parent.
            saved.model = current.model.clone();
            if current.thinking_mode.as_deref() == Some("disabled")
                || current.effort.as_deref() == Some("none")
            {
                saved.thinking_mode = Some("disabled".into());
                saved.budget = None;
                saved.effort = None;
            }
            *runner.parent_turn.lock().unwrap_or_else(|error| error.into_inner()) = saved;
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
        // Pre-create the empty file so `ensure_under_native_root` can
        // canonicalize it; a missing destination falls back to its short
        // spelling and is rejected against a `\\?\`-prefixed root on Windows.
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = OpenOptions::new().create(true).append(true).open(&path);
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
    /// The original Agent tool_use row's id, when the TUI registry has seen its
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
    /// Absent on legacy transcripts. An execution snapshot preserves the
    /// original model and reasoning settings across a parent/definition change.
    execution: Option<ParentTurn>,
}

#[cfg(test)]
mod native_sidechain_resume_contract_tests {
    use super::*;

    #[test]
    fn native_sidechain_disk_resume_keeps_reasoning_with_unresolved_call() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("agent.jsonl");
        let raw = json!({"type":"reasoning","id":"rs-sidechain","summary":[],"encrypted_content":"opaque-sidechain"});
        let mut item = crate::api::ResponsesReasoningItem::received(&raw).unwrap();
        let source = crate::api::ResponsesReasoningSource::new(&reqwest::Url::parse("http://127.0.0.1:9/v1/responses").unwrap(), "fixture").unwrap();
        item.bind_received(&source).unwrap();
        let call = ContentBlock::ToolUse(ToolCall {id:"pending-child".into(),name:"Read".into(),input:json!({})});
        let user = json!({"type":"user","uuid":"u","agentId":"child-fixture","isSidechain":true,"sessionId":"fixture","message":{"role":"user","content":[{"type":"text","text":"read"}]}});
        let assistant = json!({"type":"assistant","uuid":"a","parentUuid":"u","agentId":"child-fixture","isSidechain":true,"sessionId":"fixture","message":{"role":"assistant","content":[item.storage_value(),content_block_json(&call)]}});
        std::fs::write(&path,format!("{user}\n{assistant}\n")).unwrap();
        let resumed = load_resumed_agent(&path,"child-fixture").unwrap();
        assert!(resumed.messages.iter().flat_map(|message| &message.content).any(|block| matches!(block,ContentBlock::ResponsesReasoning(saved) if saved == &item)));
        let paired = crate::tool_pairing::repair_history(&resumed.messages);
        assert!(paired.iter().flat_map(|message| &message.content).any(|block| matches!(block,ContentBlock::ToolResult(result) if result.id == "pending-child")));
    }

    #[test]
    fn native_private_transcript_and_public_task_output_have_separate_payloads() {
        let directory = tempfile::tempdir().unwrap();
        let private = directory.path().join("private.jsonl");
        let public = directory.path().join("agent.output");
        let raw = json!({"type":"reasoning","id":"rs-output","summary":[{"type":"summary_text","text":"safe public summary"}],"encrypted_content":"opaque-background-canary"});
        let item = crate::api::ResponsesReasoningItem::received(&raw).unwrap();
        let mut transcript = TranscriptChain::open(directory.path().canonicalize().unwrap(),private.clone(),Some(public.clone()),"child");
        transcript.append(EntryKind::Assistant,"assistant",vec![item.storage_value()],directory.path()).unwrap();
        assert!(std::fs::read_to_string(&private).unwrap().contains("opaque-background-canary"));
        let readable = std::fs::read_to_string(&public).unwrap();
        assert!(readable.contains("safe public summary"));
        assert!(!readable.contains("opaque-background-canary"));
        assert!(!readable.contains("endpoint_sha256"));
        let tasks = crate::tools::BackgroundTasks::new(directory.path().join("tasks")).unwrap();
        let mut task = crate::tools::RunningTask::new("child".into(),"local_agent","fixture","fixture");
        task.output_file = Some(public);
        for status in ["running","failed"] {
            task.status = status.into();
            let output = tasks.output_text(&task);
            assert!(output.contains("safe public summary"));
            assert!(!output.contains("opaque-background-canary"));
        }
    }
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
/// so a resume retains the agent type and execution settings. Legacy sidecars
/// without execution settings remain readable.
fn agent_metadata_path(transcript_path: &Path) -> PathBuf {
    transcript_path.with_extension("meta.json")
}

fn write_agent_metadata(
    transcript_path: &Path,
    agent_type: &str,
    cwd: &Path,
    execution: Option<&ParentTurn>,
) -> Result<()> {
    let path = agent_metadata_path(transcript_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create subagent metadata parent for {}", path.display()))?;
    }
    let value = json!({
        "agentType": agent_type,
        "cwd": cwd.to_string_lossy(),
        "execution": execution,
    });
    crate::fs_atomic::write_atomic(&path, value.to_string().as_bytes(), &Default::default())
}

fn read_agent_metadata(
    transcript_path: &Path,
) -> Result<(Option<String>, Option<String>, Option<PathBuf>, Option<ParentTurn>)> {
    let path = agent_metadata_path(transcript_path);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((None, None, None, None));
        }
        Err(error) => return Err(error)
            .with_context(|| format!("could not read subagent metadata {}", path.display())),
    };
    let value: Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid subagent metadata {}", path.display()))?;
    value.as_object()
        .with_context(|| format!("invalid subagent metadata {}: expected an object", path.display()))?;
    // Option fields allow the historical sidecar schema, not arbitrary JSON or
    // fields with the wrong type. A corrupt existing file must never silently
    // discard the child's execution settings and adopt the current parent.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacyMetadata {
        agent_type: Option<String>,
        description: Option<String>,
        cwd: Option<PathBuf>,
    }
    let metadata: LegacyMetadata = serde_json::from_value(value.clone())
        .with_context(|| format!("invalid subagent metadata {}", path.display()))?;
    let execution_value = value.get("execution").filter(|value| !value.is_null());
    if execution_value.is_some_and(|value| !value.is_object()) {
        bail!("invalid saved subagent execution settings in {}: expected an object", path.display());
    }
    let execution = execution_value
        .map(|value| serde_json::from_value::<ParentTurn>(value.clone()))
        .transpose()
        .with_context(|| format!("invalid saved subagent execution settings in {}", path.display()))?;
    if let Some(saved) = &execution {
        if !saved.model.as_deref().is_some_and(|model| {
            !model.is_empty() && !model.chars().any(char::is_whitespace)
        }) || saved.thinking_mode.as_deref().is_some_and(|mode| {
            !matches!(mode, "enabled" | "adaptive" | "disabled")
        }) || saved.effort.as_deref().is_some_and(|effort| {
            !matches!(effort, "none" | "low" | "medium" | "high" | "xhigh" | "max")
                && effort.parse::<i64>().is_err()
        }) {
            bail!("invalid saved subagent execution settings in {}", path.display());
        }
    }
    Ok((metadata.agent_type, metadata.description, metadata.cwd, execution))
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
            if turn.message.content.iter().any(|block| matches!(block, ContentBlock::ResponsesReasoning(_))) {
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
    let recovery_pairs: BTreeSet<_> = turns.windows(2).enumerate()
        .filter_map(|(index, pair)| crate::query_helpers::is_anthropic_recovery_pair(
            &pair[0].message, Some(&pair[1].message),
        ).then_some(index))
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
    let (agent_type, description, cwd, execution) = read_agent_metadata(transcript_path)?;
    Ok(ResumedAgent {
        messages: turns.into_iter().map(|turn| turn.message).collect(),
        records,
        agent_type,
        description,
        cwd,
        execution,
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
            auto_compact_threshold: crate::compact::auto_compact_threshold_for_process(
                &client.model(),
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
    let mut countable = crate::instruction_context::request_history(messages)?;
    for message in &mut countable {
        if message.role == "system" {
            // The shared history estimator deliberately omits system-role
            // messages. Re-label only this temporary counting copy.
            message.role = "user".into();
        }
    }
    let history = crate::compact::estimate_rich_messages_tokens(&countable);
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
    summary_message.content.extend(crate::instruction_context::compaction_attachments(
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
    let prompt = format!(
        "{}\n\nConversation to summarize:\n{transcript}",
        crate::compact::get_compact_prompt(None),
    );
    let request = vec![
        crate::api::Message::system(
            "You produce loss-aware conversation handoff summaries for context compaction."
                .to_owned(),
        ),
        crate::api::Message::user(&prompt),
    ];
    let summary = crate::api::compact_prompt_too_long_retry(&request, |messages| {
        client.send_complete_cancelable_aux(messages, cancel, crate::api::AuxThinking::Disabled)
    })
    .map_err(
        |error| match crate::compact::compact_summary_failure_text(&error) {
            Some(text) => anyhow::anyhow!("{text}"),
            None => error,
        },
    )?;
    if summary.trim().is_empty() {
        bail!("{}", crate::compact::ERROR_MESSAGE_NO_SUMMARY);
    }
    if crate::api::starts_with_api_error_prefix(&summary) {
        bail!("{summary}");
    }
    Ok(summary)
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
) -> Result<AgentDefinition> {
    let wanted = agent_type.unwrap_or("general-purpose");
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
mod tests {
    use super::*;
    use crate::api::{ApiFormat, ProviderKind};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex as StdMutex;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn tool_timeout_cancels_only_its_call_and_propagates_run_cancellation() {
        let run = Arc::new(AtomicBool::new(false));
        let first = ToolTimeout::new(Duration::from_millis(20), run.clone());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !first.cancelled.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(first.cancelled.load(Ordering::Acquire));
        assert!(first.finish());
        assert!(!run.load(Ordering::Acquire));
        let second = ToolTimeout::new(Duration::from_secs(5), run.clone());
        assert!(!second.cancelled.load(Ordering::Acquire));
        run.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !second.cancelled.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(second.cancelled.load(Ordering::Acquire));
        assert!(
            !second.finish(),
            "user cancellation is distinct from a deadline"
        );
    }

    #[test]
    fn subagent_mcp_tool_timeout_returns_a_result_and_continues_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let tool = "mcp__slow__fixture_echo";
        let (base_url, server) = scripted_server(vec![
            json!({"content":[{"type":"tool_use","id":"slow-call","name":tool,"input":{"value":"slow"}}],"stop_reason":"tool_use"}),
            json!({"content":[{"type":"tool_use","id":"next-call","name":"Read","input":{"file_path":"notes.txt"}}],"stop_reason":"tool_use"}),
            json!({"content":[{"type":"text","text":"recovered"}],"stop_reason":"end_turn"}),
        ]);
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_stdio_fixture.py");
        let entries = crate::mcp::parse_server_configs(&json!({"mcpServers":{"slow":{"command":"python","args":[script,"slow_first_tool","slow",dir.path().join("calls.jsonl")]}}})).unwrap();
        let host = Arc::new(RecordingHost::new("read after timeout"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host.clone(),
            dir.path().to_path_buf(),
        )
        .with_mcp_servers(entries)
        .with_headers_helper_context(crate::mcp::HeadersHelperContext::non_interactive())
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            tool_timeout: Duration::from_millis(100),
            max_duration: Some(Duration::from_secs(30)),
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let mut req = request("recover after a slow tool");
        req.cwd = dir.path().to_path_buf();
        req.tools = vec![tool.into(), "Read".into()];
        let outcome = runner.run(&req).unwrap();
        assert_eq!(outcome.last_assistant_message.as_deref(), Some("recovered"));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[1].contains("tool execution timed out"));
        assert!(requests[1].contains("slow-call"));
        assert!(requests[2].contains("read after timeout"));
        assert_eq!(host.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn parallel_tool_timeout_returns_a_result_without_cancelling_a_healthy_sibling() {
        struct CancellableHost;
        impl SubagentToolHost for CancellableHost {
            fn execute(&self, _call: &ToolCall) -> ToolResult {
                panic!("this fixture must exercise parallel dispatch");
            }

            fn supports_parallel(&self) -> bool {
                true
            }

            fn execute_parallel(
                &self,
                call: &ToolCall,
                cancelled: &(dyn Fn() -> bool + Send + Sync),
            ) -> (ToolResult, Vec<Vec<crate::api::ContentBlock>>) {
                if call.id == "slow-call" {
                    let watchdog = Instant::now() + Duration::from_secs(3);
                    while !cancelled() && Instant::now() < watchdog {
                        thread::park_timeout(Duration::from_millis(2));
                    }
                    return (ToolResult::success(&call.id, "late result"), Vec::new());
                }
                (
                    ToolResult::success(&call.id, "healthy sibling result"),
                    Vec::new(),
                )
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![
            json!({"content":[
                {"type":"tool_use","id":"slow-call","name":"Read","input":{"file_path":"slow.txt"}},
                {"type":"tool_use","id":"fast-call","name":"Read","input":{"file_path":"fast.txt"}}
            ],"stop_reason":"tool_use"}),
            json!({"content":[{"type":"text","text":"recovered"}],"stop_reason":"end_turn"}),
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            Arc::new(CancellableHost),
            dir.path().to_path_buf(),
        )
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            tool_timeout: Duration::from_millis(100),
            max_duration: Some(Duration::from_secs(10)),
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let outcome = runner
            .run(&request("recover from a parallel timeout"))
            .unwrap();
        assert_eq!(outcome.last_assistant_message.as_deref(), Some("recovered"));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("tool execution timed out"));
        assert!(requests[1].contains("healthy sibling result"));
        assert!(!requests[1].contains("late result"));
    }

    /// Restores the named environment variables when dropped. The caller holds
    /// [`crate::test_support::process_env_guard`] for the whole scope (the same
    /// helper `compact`'s own tests use).
    struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvRestore {
        fn capture(names: &[&'static str]) -> Self {
            Self(
                names
                    .iter()
                    .map(|name| (*name, std::env::var_os(name)))
                    .collect(),
            )
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (name, value) in self.0.drain(..) {
                match value {
                    Some(value) => unsafe { std::env::set_var(name, value) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
        }
    }

    pub(super) struct RecordingHost {
        pub(super) calls: StdMutex<Vec<ToolCall>>,
        reply: String,
        permission: PermissionDecision,
        budget: Option<ResumeBudget>,
        /// Whether the double pretends to have a fork seam. Default off, so the
        /// existing serial-path tests are unchanged.
        parallel: bool,
    }

    impl RecordingHost {
        pub(super) fn new(reply: &str) -> Self {
            Self {
                calls: StdMutex::new(Vec::new()),
                reply: reply.to_owned(),
                permission: PermissionDecision::Allow,
                budget: None,
                parallel: false,
            }
        }

        /// Opt this double into the parallel path (an independent execute seam).
        pub(super) fn with_parallel(mut self) -> Self {
            self.parallel = true;
            self
        }

        /// Opt this double into the parent's per-message tool-result budget.
        pub(super) fn with_tool_result_budget(mut self, budget: ResumeBudget) -> Self {
            self.budget = Some(budget);
            self
        }
    }

    impl SubagentToolHost for RecordingHost {
        fn execute(&self, call: &ToolCall) -> ToolResult {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(call.clone());
            ToolResult::success(&call.id, self.reply.clone())
        }

        fn permission_decision(&self, _call: &ToolCall) -> PermissionDecision {
            self.permission
        }

        fn tool_result_budget(&self) -> Option<ResumeBudget> {
            self.budget.clone()
        }

        fn supports_parallel(&self) -> bool {
            self.parallel
        }

        fn execute_parallel(
            &self,
            call: &ToolCall,
            cancelled: &(dyn Fn() -> bool + Send + Sync),
        ) -> (ToolResult, Vec<Vec<crate::api::ContentBlock>>) {
            (self.execute_with_cancel(call, cancelled), Vec::new())
        }
    }

    /// A host whose batchable calls sleep for per-call durations, to prove the
    /// child's parallel arm re-orders results back into model order.
    ///
    /// `durations` maps a tool-call id to how long its `execute_parallel`
    /// sleeps, so a call the model issued FIRST can finish LAST. The call log
    /// is shared, and `completed` records start/finish so a test can assert the
    /// calls actually overlapped rather than merely ran to completion.
    pub(super) struct SleepingHost {
        pub(super) calls: StdMutex<Vec<String>>,
        durations: BTreeMap<String, Duration>,
    }

    impl SleepingHost {
        pub(super) fn new(durations: &[(&str, Duration)]) -> Self {
            Self {
                calls: StdMutex::new(Vec::new()),
                durations: durations
                    .iter()
                    .map(|(id, duration)| ((*id).to_owned(), *duration))
                    .collect(),
            }
        }
    }

    impl SubagentToolHost for SleepingHost {
        fn execute(&self, call: &ToolCall) -> ToolResult {
            ToolResult::success(&call.id, format!("serial:{}", call.id))
        }

        fn supports_parallel(&self) -> bool {
            true
        }

        fn execute_parallel(
            &self,
            call: &ToolCall,
            _cancelled: &(dyn Fn() -> bool + Send + Sync),
        ) -> (ToolResult, Vec<Vec<crate::api::ContentBlock>>) {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(call.id.clone());
            if let Some(duration) = self.durations.get(&call.id) {
                thread::sleep(*duration);
            }
            (
                ToolResult::success(&call.id, format!("parallel:{}", call.id)),
                Vec::new(),
            )
        }
    }

    fn request(prompt: &str) -> SubagentRequest {
        SubagentRequest {
            agent_id: "agent-test".to_owned(),
            session_id: "parent-session".to_owned(),
            parent_tool_use_id: None,
            agent_type: "general-purpose".to_owned(),
            system_prompt: "You are a subagent.".to_owned(),
            builtin_identity: None,
            model_from_agent_selector: false,
            prompt: prompt.to_owned(),
            tools: vec!["Read".to_owned()],
            model: None,
            model_tier: None,
            effort: None,
            permission_mode: None,
            max_turns: None,
            cwd: std::env::temp_dir(),
            additional_contexts: Vec::new(),
            initial_user_message: None,
            is_async: false,
            background: false,
            // `None` = "no recorded parent pool", i.e. the pre-gate behaviour where
            // the supplied names pass through untouched. Every existing test here
            // hand-supplies `tools`, so all of them must stay in that state; the
            // gating tests below set it explicitly.
            parent_advertised_tools: None,
            critical_system_reminder: None,
        }
    }

    pub(super) fn settings_for(base_url: String, data_dir: PathBuf) -> Settings {
        Settings {
            api_format: ApiFormat::Anthropic,
            provider: None,
            base_url,
            model: "test-model".into(),
            max_tokens: Some(64),
            api_key: "test-token".into(),
            bearer_auth: true,
            headers: Default::default(),
            config_dir: data_dir.clone(),
            state_dir: data_dir.clone(),
            data_dir,
        }
    }

    /// Read one full HTTP request (headers + Content-Length body).
    pub(super) fn read_request(socket: &mut TcpStream) -> String {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = socket.read(&mut chunk).expect("request read");
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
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
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buffer).into_owned()
    }

    /// Accept one connection, or `None` once `timeout` expires, so a runner that
    /// stops early cannot leave the test server parked.
    ///
    /// The bound must OUTLAST the client it serves, not the other way round.
    /// The provider client's connect budget is `CONNECT_TIMEOUT` = 10s
    /// (`api.rs:45`). The FIRST accept waits on a cold client — a freshly
    /// spawned runner thread whose connect can be starved past 2s under
    /// full-suite load — and that is exactly how
    /// `a_child_run_injects_the_rule_its_own_read_triggered` and
    /// `run_owned_host_retains_root_background_registry_and_cancellation_handles`
    /// failed in the round-101 suite while passing alone in <0.4s: the mock gave
    /// up, closed the listener, and the client read `error sending request`.
    /// Later accepts are for a client already mid-run, whose next connect is
    /// warm, so they keep the short window (a test that deliberately scripts
    /// MORE responses than the runner consumes must not pay the long window on
    /// every spurious accept).
    pub(super) fn accept_or_stop(listener: &TcpListener, timeout: Duration) -> Option<TcpStream> {
        let _ = listener.set_nonblocking(true);
        let deadline = Instant::now() + timeout;
        loop {
            match listener.accept() {
                Ok((socket, _)) => {
                    let _ = socket.set_nonblocking(false);
                    return Some(socket);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("test server accept failed: {error}"),
            }
        }
    }

    /// Serve one scripted JSON response per incoming request, recording each
    /// full request. Stops after the script is exhausted.
    pub(super) fn scripted_server(
        responses: Vec<Value>,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        scripted_server_with_status(responses.into_iter().map(|value| (200, value)).collect())
    }

    /// [`scripted_server`] with explicit status codes, for runs that must see a
    /// rejected credential before the scripted success.
    fn scripted_server_with_status(
        responses: Vec<(u16, Value)>,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        scripted_server_with_status_and_window(responses, Duration::from_secs(2))
    }

    /// [`scripted_server_with_status`] with an explicit deadline for every
    /// accept AFTER the first.
    ///
    /// The 2 s default in [`scripted_server_with_status`] assumes the gap
    /// between two requests is client-side work. It is not when a hook sits
    /// between them: a frontmatter `command` hook runs through
    /// `HookShell::default_for_platform`, and PowerShell's own startup on this
    /// box measures ~2.9 s, so a 2 s window closes before the second request
    /// is even attempted. The listener then breaks, the client's connect is
    /// refused, and the run spends its retry budget instead of finishing —
    /// which is what made `a_resumed_run_re_registers_the_agents_frontmatter_hooks`
    /// hang rather than fail. A test that fires a hook between turns passes a
    /// window covering the shell's startup; every other caller keeps 2 s.
    pub(super) fn scripted_server_with_status_and_window(
        responses: Vec<(u16, Value)>,
        settle: Duration,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for (index, (status, response)) in responses.into_iter().enumerate() {
                // 15s for the FIRST accept — a loaded client's cold connect can
                // be starved well past the client's own 10s budget, which is the
                // race this lane exists for. `settle` afterwards, so an
                // intentionally over-scripted mock that never gets the extra
                // turn is not made to wait the whole window.
                let window = if index == 0 {
                    Duration::from_secs(15)
                } else {
                    settle
                };
                let Some(mut socket) = accept_or_stop(&listener, window) else {
                    break;
                };
                requests.push(read_request(&mut socket));
                let payload = response.to_string();
                let reason = if status == 200 { "OK" } else { "Unauthorized" };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(payload.as_bytes());
            }
            requests
        });
        (base_url, server)
    }

    pub(super) fn assistant_turn() -> Value {
        json!({
            "content": [
                {"type": "text", "text": "working"},
                {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"file_path": "x"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })
    }

    fn malformed_child_server(
        content_type: &'static str,
        first_response: String,
    ) -> (
        String,
        std::sync::mpsc::Sender<()>,
        thread::JoinHandle<Vec<String>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            let safe_extra = json!({"content":[{"type":"text","text":"unexpected retry"}],"stop_reason":"end_turn"}).to_string();
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline && requests.len() < 8 {
                if stopped.try_recv().is_ok() { break; }
                let wait = if requests.is_empty() { Duration::from_secs(15) } else { Duration::from_millis(10) };
                let Some(mut socket) = accept_or_stop(&listener, wait) else {
                    if requests.is_empty() { break; }
                    continue;
                };
                requests.push(read_request(&mut socket));
                // Reply to an accidental retry so the test records a second
                // request rather than waiting for a network timeout.
                let (mime, payload) = if requests.len() == 1 {
                    (content_type, first_response.as_str())
                } else { ("application/json", safe_extra.as_str()) };
                let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
                let _ = socket.write_all(reply.as_bytes());
            }
            requests
        });
        (base_url, stop, server)
    }

    fn malformed_child_runner(settings: Settings, host: Arc<RecordingHost>) -> SubagentRunnerImpl {
        let data_dir = settings.data_dir.clone();
        let factory_settings = settings.clone();
        let factory: ClientFactory = Arc::new(move || {
            let mut client = ApiClient::new(factory_settings.clone())?.with_nonstreaming_fallback(true);
            client.set_retry_policy(crate::api::RetryPolicy {
                max_retries: 1,
                base_delay: Duration::ZERO,
                max_backoff: Duration::ZERO,
                ..crate::api::RetryPolicy::default()
            });
            Ok(client)
        });
        SubagentRunnerImpl::new(settings, host, data_dir).with_client_factory(factory)
    }

    fn malformed_child_sse(raw: &str) -> String {
        let mut frames = Vec::new();
        for (index, id, arguments) in [(0, "valid-buffered", "{}"), (1, "invalid-call", raw)] {
            frames.extend([
                json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":"Read","input":{}}}),
                json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":arguments}}),
                json!({"type":"content_block_stop","index":index}),
            ]);
        }
        frames.extend([
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ]);
        frames.into_iter().map(|frame| format!("data: {frame}\n\n")).collect()
    }

    #[test]
    fn malformed_tool_arguments_child_fails_before_any_host_call_or_assistant_commit() {
        let _guard = crate::env_guard::EnvGuard::set_multiple(&[("CLAUDE_CODE_EXTRA_BODY", "{}")]);
        let mut cases = Vec::new();
        for raw in ["{", "{}{}", "[]", "null", "{\"opaque-child-canary\":]"] {
            cases.push(("text/event-stream", malformed_child_sse(raw)));
        }
        for invalid in [Value::Null, json!([]), json!("opaque-child-canary")] {
            cases.push(("application/json", json!({"content":[
                {"type":"tool_use","id":"valid-buffered","name":"Read","input":{"file_path":"x"}},
                {"type":"tool_use","id":"invalid-call","name":"Read","input":invalid},
            ],"stop_reason":"tool_use"}).to_string()));
        }
        for (id, name) in [("valid-buffered", "Read"), (" \t", "Read"), ("invalid-call", " \t")] {
            cases.push(("application/json", json!({"content":[
                {"type":"tool_use","id":"valid-buffered","name":"Read","input":{"file_path":"x"}},
                {"type":"tool_use","id":id,"name":name,"input":{}},
            ],"stop_reason":"tool_use"}).to_string()));
        }
        for (index, (content_type, payload)) in cases.into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let (base_url, stop, server) = malformed_child_server(content_type, payload);
            let host = Arc::new(RecordingHost::new("must not execute"));
            let runner = malformed_child_runner(settings_for(base_url, dir.path().join("data")), host.clone());
            let mut child = request("inspect this file");
            child.agent_id = format!("agent-malformed-{index}");
            child.cwd = dir.path().to_path_buf();
            let outcome = runner.run(&child);
            let _ = stop.send(());
            let requests = server.join().unwrap();
            let error = outcome.unwrap_err();
            assert!(crate::api::InvalidProviderToolArguments::is(&error), "{content_type}: {error:#}");
            assert!(!format!("{error:#} {error:?}").contains("opaque-child-canary"));
            assert!(host.calls.lock().unwrap().is_empty(), "a buffered valid sibling or malformed call reached the tool host");
            assert_eq!(requests.len(), 1, "invalid child arguments must not retry or advance to another model turn");
            let wire: Value = serde_json::from_str(requests[0].split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(wire["stream"], true, "the actual child send_rich entry was used");
            let transcript = std::fs::read_to_string(runner.transcript_path(&child)).unwrap();
            let entries: Vec<Value> = transcript.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
            assert_eq!(entries.len(), 1, "a failed provider turn must not be committed as an assistant success: {transcript}");
            assert_eq!(entries[0]["message"]["role"], "user");
            assert_eq!(entries[0]["message"]["content"][0]["text"], child.prompt);
            assert!(!transcript.contains("invalid-call") && !transcript.contains("valid-buffered"));
            assert!(!transcript.contains("tool_use") && !transcript.contains("tool_result"));
            assert!(!transcript.contains("unexpected retry") && !transcript.contains("opaque-child-canary"));
        }
    }

    #[test]
    fn malformed_tool_arguments_background_child_reports_failure_and_preserves_only_user_transcript() {
        let _guard = crate::env_guard::EnvGuard::set_multiple(&[("CLAUDE_CODE_EXTRA_BODY", "{}")]);
        let dir = tempfile::tempdir().unwrap();
        let (base_url, stop, server) = malformed_child_server("text/event-stream", malformed_child_sse("{"));
        let host = Arc::new(RecordingHost::new("must not execute"));
        let runner = malformed_child_runner(settings_for(base_url, dir.path().join("data")), host.clone());
        let tasks = BackgroundTasks::new(dir.path().join("tasks")).unwrap();
        let output_file = dir.path().join("output").join("agent-malformed-bg.jsonl");
        let mut handle = background_handle("agent-malformed-bg", output_file.clone(), "inspect this file");
        handle.request.cwd = dir.path().to_path_buf();
        attach_agent_task(&tasks, "agent-malformed-bg", "inspect this file");
        runner.spawn_background(&handle, &tasks).unwrap().join().unwrap();
        let _ = stop.send(());
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(host.calls.lock().unwrap().is_empty());
        let task = tasks.get("agent-malformed-bg").unwrap();
        assert_eq!(task.status, "failed");
        assert!(task.result.is_none());
        assert!(task.error.as_deref().unwrap_or_default().contains("invalid provider tool arguments"));
        let transcript = std::fs::read_to_string(runner.transcript_path(&handle.request)).unwrap();
        assert_eq!(std::fs::read_to_string(output_file).unwrap(), transcript);
        let entries: Vec<Value> = transcript.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["message"]["role"], "user");
        assert!(!transcript.contains("tool_use") && !transcript.contains("tool_result"));
    }

    #[test]
    fn local_child_runs_use_their_cwd_without_inheriting_sibling_reads() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(dir.path().join("x"), "parent-only").unwrap();
        std::fs::write(first.join("x"), "first-only").unwrap();
        std::fs::write(second.join("x"), "second-only").unwrap();
        let done = json!({
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn"
        });
        let edit = json!({
            "content": [{"type": "tool_use", "id": "edit", "name": "Edit",
                "input": {"file_path": "x", "old_string": "first-only", "new_string": "changed"}}],
            "stop_reason": "tool_use"
        });
        let (base_url, server) = scripted_server(vec![
            assistant_turn(),
            done.clone(),
            edit,
            done.clone(),
            assistant_turn(),
            done,
        ]);
        let template = Arc::new(Mutex::new(
            crate::tools::LocalTools::new_with_config_home(
                dir.path(),
                &[],
                &dir.path().join("config"),
            )
            .unwrap(),
        ));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().join("data")),
            Arc::new(LocalToolsHost::new(template.clone())),
            dir.path().join("data"),
        );
        for (id, cwd) in [("reader", &first), ("editor", &first), ("other", &second)] {
            let mut child = request("inspect");
            child.agent_id = id.to_owned();
            child.cwd = cwd.clone();
            child.tools = vec!["Read".to_owned(), "Edit".to_owned()];
            runner.run(&child).unwrap();
        }
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 6);
        assert!(requests[1].contains("first-only"));
        assert!(!requests[1].contains("parent-only"));
        // The `editor` run shares `reader`'s cwd but must not inherit its read
        // observation, so its Edit is denied. The denial text is legacy's
        // verbatim constant (`FileEditTool.ts:281`), proven by
        // .tmp-vim-probe/edit-error-oracle.ts. The phrase previously asserted
        // here, "read the current file before editing", exists nowhere in
        // `src/` (the oracle prints HAS_INVENTED_PHRASE=false), so no correct
        // production string could ever satisfy it.
        assert!(
            requests[3].contains("File has not been read yet. Read it first before writing to it.")
        );
        assert!(requests[5].contains("second-only"));
        assert_eq!(
            std::fs::read_to_string(first.join("x")).unwrap(),
            "first-only"
        );
        assert!(
            !template
                .lock()
                .unwrap()
                .workspace()
                .has_snapshot(&first.join("x").canonicalize().unwrap())
        );
    }

    /// A child that `Read`s a file with a nested rule must get that rule injected
    /// into ITS next request, exactly as the parent does.
    ///
    /// Before this wiring, `file_tools.rs` queued the Read target on the child's
    /// workspace and nothing ever drained it: the parent's turn loop drained, the
    /// child's loop did not, so the rule reached neither the child's messages nor
    /// its transcript. Asserted on captured request BYTES (the mechanism the
    /// neighbouring child tests already use), because an un-injecting drain is
    /// indistinguishable from a working one at every other observable — same exit
    /// status, same tool results, and the host field populated either way.
    fn lazy_child_fixture(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let project = root.join("project");
        std::fs::create_dir_all(project.join("src/deep")).unwrap();
        std::fs::create_dir_all(project.join(".claude/rules")).unwrap();
        std::fs::write(project.join("src/deep/a.rs"), "target-body\n").unwrap();
        std::fs::write(
            project.join(".claude/rules/scoped.md"),
            "---\npaths: src/**\n---\nchild-scoped-rule-marker",
        )
        .unwrap();
        (project, root.join("pin"))
    }

    /// Pin every settings home at `pin` so the run cannot touch the operator's
    /// real `~/.claude/CLAUDE.md`, `~/.codeness` or `~/.doge`.
    fn pinned_paths(pin: &Path) -> crate::config::SettingsPaths {
        crate::config::SettingsPaths::from_parts(
            pin.join("codeness"),
            pin.join("legacy"),
            pin.join("cwd"),
            pin.join("managed"),
        )
    }

    #[test]
    fn initial_child_context_pins_relative_settings_without_authorizing_edits() {
        let _cwd = crate::test_support::CwdGuard::hold();
        let original_cwd = std::env::current_dir().unwrap();
        let _env = crate::test_support::EnvGuard::remove(&[
            "NODE_ENV",
            "CLAUDE_CODE_SIMPLE",
            "CLAUDE_CODE_DISABLE_CLAUDE_MDS",
            "CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD",
            "USERPROFILE",
            "HOME",
        ]);
        let scratch = crate::test_support::tempdir();
        let parent = scratch.path().join("parent");
        let child = scratch.path().join("child");
        let other_cwd = scratch.path().join("other");
        for root in [&parent, &child, &other_cwd] {
            std::fs::create_dir_all(root).unwrap();
        }
        unsafe {
            std::env::set_var("USERPROFILE", scratch.path().join("empty-home"));
            std::env::set_var("HOME", scratch.path().join("empty-home"));
        }
        std::fs::write(child.join("CLAUDE.md"), "CHILD_ROOT_GUIDANCE\n@./skip.md").unwrap();
        std::fs::write(child.join("skip.md"), "EXCLUDED_CHILD_GUIDANCE").unwrap();
        std::fs::write(
            parent.join("flag.json"),
            r#"{"claudeMdExcludes":["**/skip.md"]}"#,
        )
        .unwrap();
        std::fs::write(other_cwd.join("flag.json"), "{}").unwrap();
        let paths =
            crate::config::SettingsPaths::from_parts("native", "legacy", &parent, "managed")
                .with_flag(crate::config::FlagSettings::File(PathBuf::from(
                    "flag.json",
                )));
        let tools = Arc::new(Mutex::new(
            crate::tools::LocalTools::new_with_config_home(&child, &[], &parent.join("native"))
                .unwrap(),
        ));
        let host = LocalToolsHost::new(tools.clone()).with_lazy_paths(paths, false);
        let pinned = host.lazy_base.as_ref().unwrap().paths.as_ref().unwrap();
        assert_eq!(pinned.codeness_home, parent.join("native"));
        assert_eq!(pinned.legacy_home, parent.join("legacy"));
        assert_eq!(pinned.managed_dir, parent.join("managed"));
        assert_eq!(pinned.flag_settings_file(), Some(parent.join("flag.json")));
        std::env::set_current_dir(&other_cwd).unwrap();
        let context = host.initial_context(&|| false).unwrap();
        std::env::set_current_dir(original_cwd).unwrap();
        assert!(
            context
                .files
                .iter()
                .any(|file| file.content.contains("CHILD_ROOT_GUIDANCE"))
        );
        assert!(
            !context
                .files
                .iter()
                .any(|file| file.content.contains("EXCLUDED_CHILD_GUIDANCE"))
        );
        let history = vec![RichMessage::user("inspect")];
        for _ in 0..2 {
            let sent = serde_json::to_string(&context.request_history(&history)).unwrap();
            assert_eq!(sent.matches("CHILD_ROOT_GUIDANCE").count(), 1);
        }
        assert_eq!(history.len(), 1, "initial context is request-only");
        let tools = tools.lock().unwrap();
        for file in &context.files {
            assert!(tools.workspace().instruction_already_loaded(&file.path));
            assert!(
                !tools.workspace().has_snapshot(&file.path),
                "guidance is not a model Read"
            );
        }
    }

    #[test]
    fn initial_child_context_uses_its_own_external_include_approval() {
        let _cwd = crate::test_support::CwdGuard::hold();
        let _env = crate::test_support::EnvGuard::remove(&[
            "NODE_ENV",
            "CLAUDE_CODE_SIMPLE",
            "CLAUDE_CODE_DISABLE_CLAUDE_MDS",
            "CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD",
            "USERPROFILE",
            "HOME",
        ]);
        let scratch = crate::test_support::tempdir();
        let parent = scratch.path().join("parent");
        let child = scratch.path().join("child");
        for root in [&parent, &child] {
            std::fs::create_dir_all(root).unwrap();
        }
        unsafe {
            std::env::set_var("USERPROFILE", scratch.path().join("empty-home"));
            std::env::set_var("HOME", scratch.path().join("empty-home"));
        }
        std::fs::write(child.join("CLAUDE.md"), "CHILD_GUIDANCE\n@../external.md").unwrap();
        std::fs::write(scratch.path().join("external.md"), "EXTERNAL_GUIDANCE").unwrap();
        let mut paths = pinned_paths(&scratch.path().join("pin"));
        paths.cwd = parent.clone();
        let approval_file = paths.legacy_global_config_file();
        std::fs::create_dir_all(approval_file.parent().unwrap()).unwrap();
        let key = |cwd: &Path| {
            crate::config::project_path_for_config(
                cwd,
                Some(&crate::prompt_memory::canonical_git_root(cwd)),
            )
        };
        let parent_key = key(&parent);
        let child_key = key(&child);
        assert_ne!(
            parent_key, child_key,
            "the fixture projects must be independent"
        );
        for (approval, expected) in [
            ("{}".to_owned(), false),
            (json!({"projects":{parent_key.clone():{"hasClaudeMdExternalIncludesApproved":true}}}).to_string(), false),
            (json!({"projects":{child_key.clone():{"hasClaudeMdExternalIncludesApproved":true}}}).to_string(), true),
            ("not-json".to_owned(), false),
        ] {
            std::fs::write(&approval_file, approval).unwrap();
            let tools = Arc::new(Mutex::new(
                crate::tools::LocalTools::new_with_config_home(&child, &[], &paths.codeness_home).unwrap(),
            ));
            let host = LocalToolsHost::new(tools).with_lazy_paths(paths.clone(), false);
            let context = host.initial_context(&|| false).unwrap();
            assert!(context.files.iter().any(|file| file.content.contains("CHILD_GUIDANCE")));
            assert_eq!(context.files.iter().any(|file| file.content == "EXTERNAL_GUIDANCE"), expected);
        }
    }

    fn child_read_turn(file: &str, id: &str) -> Value {
        json!({
            "content": [{"type": "tool_use", "id": id, "name": "Read",
                "input": {"file_path": file}}],
            "stop_reason": "tool_use"
        })
    }

    fn run_lazy_child(
        dir: &Path,
        project: &Path,
        pin: &Path,
        bare: bool,
        turns: Vec<Value>,
    ) -> (Vec<String>, SubagentOutcome) {
        let (base_url, server) = scripted_server(turns);
        let template = Arc::new(Mutex::new(
            crate::tools::LocalTools::new_with_config_home(dir, &[], &dir.join("config")).unwrap(),
        ));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.join("data")),
            Arc::new(LocalToolsHost::new(template).with_lazy_paths(pinned_paths(pin), bare)),
            dir.join("data"),
        );
        let mut child = request("read the nested tree");
        child.agent_id = "lazy-child".to_owned();
        child.cwd = project.to_path_buf();
        child.tools = vec!["Read".to_owned()];
        let outcome = runner.run(&child).unwrap();
        (server.join().unwrap(), outcome)
    }

    #[test]
    fn a_child_run_injects_the_rule_its_own_read_triggered() {
        let dir = tempfile::tempdir().unwrap();
        let (project, pin) = lazy_child_fixture(dir.path());
        let done = json!({
            "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"
        });
        let (requests, outcome) = run_lazy_child(
            dir.path(),
            &project,
            &pin,
            false,
            vec![child_read_turn("src/deep/a.rs", "read-1"), done],
        );
        assert_eq!(requests.len(), 2);
        assert!(
            !requests[0].contains("child-scoped-rule-marker"),
            "the rule is not in the request that preceded the Read"
        );
        assert!(
            requests[1].contains("child-scoped-rule-marker"),
            "the child's next request must carry the rule its Read triggered:\n{}",
            requests[1]
        );
        // The source renders a nested-memory attachment as a reminder; both the
        // typed block and this wrapper are Rust-port artefacts of
        // `instruction_context::reminder`, verified against
        // `src/utils/attachments.ts` `nested_memory` rather than assumed.
        assert!(
            requests[1].contains("<system-reminder>"),
            "reminder-wrapped, not bare text:\n{}",
            requests[1]
        );
        assert!(
            requests[1].contains("target-body"),
            "the Read result itself is still delivered"
        );
        // Ordering parity with the parent: the attachment rides the SAME user
        // message as the tool result and must follow it, never lead it.
        let body = &requests[1];
        let result_at = body.find("target-body").expect("result in request 2");
        let rule_at = body
            .find("child-scoped-rule-marker")
            .expect("rule in request 2");
        assert!(
            result_at < rule_at,
            "the attachment follows the batch's results, never leads them \
             (result at {result_at}, rule at {rule_at})"
        );
        // The child's transcript carries the same attachment, so a resumed child
        // replays the history it actually sent.
        let transcript = std::fs::read_to_string(
            outcome
                .transcript_path
                .expect("a child run lands a transcript"),
        )
        .unwrap();
        assert!(
            transcript.contains("child-scoped-rule-marker"),
            "the child transcript must carry the injected rule:\n{transcript}"
        );
    }

    /// The same drain must be silent under the instruction killswitch. Without
    /// this half, "injects nothing" and "drain is broken" stay the same shape.
    #[test]
    fn a_bare_child_run_injects_no_rule_for_its_own_read() {
        let dir = tempfile::tempdir().unwrap();
        let (project, pin) = lazy_child_fixture(dir.path());
        let done = json!({
            "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"
        });
        let (requests, _) = run_lazy_child(
            dir.path(),
            &project,
            &pin,
            true,
            vec![child_read_turn("src/deep/a.rs", "read-1"), done],
        );
        assert_eq!(requests.len(), 2);
        // The Read still works — only the injection is suppressed.
        assert!(requests[1].contains("target-body"));
        assert!(
            !requests[1].contains("child-scoped-rule-marker"),
            "a bare child must inject nothing:\n{}",
            requests[1]
        );
        // PROTO-008: a text-arm Read now always carries the 340-byte malware
        // reminder, so the tag alone no longer proves a drain. The rule body's
        // absence above does; here pin that the ONLY reminder in the request
        // is that malware note, not an instruction wrapper.
        assert_eq!(
            requests[1].matches("<system-reminder>").count(),
            1,
            "a suppressed drain must not append an instruction-rule wrapper:\n{}",
            requests[1]
        );
        assert!(requests[1].contains("Whenever you read a file"));
    }

    /// Two Reads of the same trigger file inject the rule once.
    ///
    /// The dedup set is `Workspace::loaded_instructions`, which lives on the
    /// CHILD's own workspace — `LocalTools::for_subagent` replaces the cloned
    /// workspace with a fresh `Workspace::new`, so a child starts with nothing
    /// loaded (workspace.rs's own doc says so) and this test proves the second
    /// batch is suppressed by the mark the FIRST drain wrote, on the same host,
    /// within the same run. Not by any inheritance from the parent.
    #[test]
    fn a_child_reading_the_same_file_twice_injects_the_rule_once() {
        let dir = tempfile::tempdir().unwrap();
        let (project, pin) = lazy_child_fixture(dir.path());
        let done = json!({
            "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"
        });
        let (requests, _) = run_lazy_child(
            dir.path(),
            &project,
            &pin,
            false,
            vec![
                child_read_turn("src/deep/a.rs", "read-1"),
                child_read_turn("src/deep/a.rs", "read-2"),
                done,
            ],
        );
        assert_eq!(requests.len(), 3);
        let first = requests[1].matches("child-scoped-rule-marker").count();
        let second = requests[2].matches("child-scoped-rule-marker").count();
        assert_eq!(first, 1, "the rule lands exactly once after the first Read");
        assert_eq!(
            second, 1,
            "the second batch must not re-inject a rule this run already \
             drained and marked (2 = the mark is not being read back)"
        );
    }

    /// The drain must be gated by the CHILD's root, not the parent's.
    ///
    /// This is what separates a real per-child wiring from one that merely looks
    /// right: building the settings from the session/parent cwd still drains, still
    /// returns `Ok`, and injects nothing, because `load_lazy_instructions` rejects
    /// every target outside its `paths.cwd`. Here two siblings rooted in different
    /// trees each get their OWN rule and neither other's, so a parent-rooted
    /// settings value fails the first assertion and a shared/sibling-leaked value
    /// fails the second.
    #[test]
    fn each_child_drains_nested_rules_against_its_own_root() {
        let dir = tempfile::tempdir().unwrap();
        let pin = dir.path().join("pin");
        // The template (the "parent") root is a SIBLING of the child trees, not
        // their ancestor: `load_lazy_instructions` walks `.claude/rules` up from
        // the child cwd to the filesystem root (legacy's cwd-level phase), so a
        // parent root above the children would inject its rule legitimately and
        // this test would then be measuring the ancestor walk, not the root the
        // drain was gated by.
        let parent_root = dir.path().join("parentroot");
        std::fs::create_dir_all(parent_root.join(".claude/rules")).unwrap();
        std::fs::write(
            parent_root.join(".claude/rules/parent.md"),
            "---\npaths: src/**\n---\nparent-root-rule-marker",
        )
        .unwrap();
        let mut marker_of = Vec::new();
        let mut turns = Vec::new();
        let done = json!({
            "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"
        });
        for name in ["alpha", "beta"] {
            let project = dir.path().join(name);
            std::fs::create_dir_all(project.join("src/deep")).unwrap();
            std::fs::create_dir_all(project.join(".claude/rules")).unwrap();
            std::fs::write(project.join("src/deep/a.rs"), "target-body\n").unwrap();
            let marker = format!("{name}-root-rule-marker");
            std::fs::write(
                project.join(".claude/rules/scoped.md"),
                format!("---\npaths: src/**\n---\n{marker}"),
            )
            .unwrap();
            marker_of.push(marker);
            turns.push(child_read_turn("src/deep/a.rs", "read-1"));
            turns.push(done.clone());
        }
        let (base_url, server) = scripted_server(turns);
        // The template — the executor the parent hands the child-host factory —
        // is rooted at `parentroot`, a SIBLING of both child trees. That is what
        // makes this a discriminator rather than a tautology: with the settings
        // gate taken from the template root, every child Read falls outside
        // `paths.cwd` and the drain injects nothing, so the "must inject its OWN
        // rule" assertion below fails. (Rooting the template ABOVE the children
        // does not test this: the loader's ancestor walk then reaches each child's
        // rules legitimately through the parent cwd, and both a parent-rooted and
        // a child-rooted drain pass. Verified, not assumed — see the negative
        // control note in this lane's report.)
        let template = Arc::new(Mutex::new(
            crate::tools::LocalTools::new_with_config_home(
                &parent_root,
                &[],
                &dir.path().join("config"),
            )
            .unwrap(),
        ));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().join("data")),
            Arc::new(LocalToolsHost::new(template).with_lazy_paths(pinned_paths(&pin), false)),
            dir.path().join("data"),
        );
        for name in ["alpha", "beta"] {
            let mut child = request("read the nested tree");
            child.agent_id = format!("lazy-{name}");
            child.cwd = dir.path().join(name);
            child.tools = vec!["Read".to_owned()];
            runner.run(&child).unwrap();
        }
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        for (index, marker) in marker_of.iter().enumerate() {
            let mine = &requests[index * 2 + 1];
            assert!(
                mine.contains(marker),
                "child at index {index} must inject its OWN rule:\n{mine}"
            );
            let other = &marker_of[1 - index];
            assert!(
                !mine.contains(other),
                "child {index} must not inject its sibling's rule {other}:\n{mine}"
            );
            assert!(
                !mine.contains("parent-root-rule-marker"),
                "child {index} must not fall back to the parent root's rule:\n{mine}"
            );
        }
    }

    #[test]
    fn runner_uses_run_owned_definitions_and_policy() {
        struct RunHost;
        impl SubagentToolHost for RunHost {
            fn execute(&self, _call: &ToolCall) -> ToolResult {
                panic!("the run's deny rule must prevent execution");
            }

            fn definitions_for(&self, _names: &[String]) -> Vec<ToolDefinition> {
                vec![ToolDefinition::new(
                    "Read",
                    "run-owned schema",
                    json!({"type": "object"}),
                )]
            }

            fn permissions(&self) -> Option<Permissions> {
                Some(Permissions::with_tool_filters(None::<[&str; 0]>, ["Read"]))
            }
        }
        struct TemplateHost;
        impl SubagentToolHost for TemplateHost {
            fn execute(&self, _call: &ToolCall) -> ToolResult {
                panic!("the template must not execute a child call");
            }

            fn for_run(
                &self,
                _request: &SubagentRequest,
                model: &str,
            ) -> Result<Option<Arc<dyn SubagentToolHost>>> {
                assert_eq!(model, "test-model");
                Ok(Some(Arc::new(RunHost)))
            }

            fn definitions_for(&self, _names: &[String]) -> Vec<ToolDefinition> {
                panic!("definitions must come from the run host");
            }

            fn permissions(&self) -> Option<Permissions> {
                panic!("policy must come from the run host");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![
            assistant_turn(),
            json!({"content": [{"type": "text", "text": "denied"}], "stop_reason": "end_turn"}),
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().into()),
            Arc::new(TemplateHost),
            dir.path().into(),
        );
        runner.run(&request("read")).unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        // Blanket-denied definitions must not be advertised either.
        assert!(!requests[0].contains("run-owned schema"));
        let body: Value =
            serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
        let result = &body["messages"].as_array().unwrap().last().unwrap()["content"][0];
        assert_eq!(result["is_error"], true);
        assert_eq!(result["content"], "Permission to use Read has been denied.");
    }

    /// The child's advertised pool can never exceed the pool the parent was given.
    ///
    /// `SubagentToolHost::definitions_for` resolves names against the FLAT,
    /// ungated 28-table (`crate::tools::definitions_for_tools()`), so the only
    /// thing separating a child's tool list from the whole table is upstream
    /// resolution. Legacy keeps them separated structurally —
    /// `resumeAgent.ts:162-164` and `AgentTool.tsx:577` both build the child pool
    /// with `assembleToolPool(...)`, the same session-gated function the parent
    /// used, so a name the session gated off is never in the child's pool at all.
    /// Rust accepts *names* on a [`SubagentRequest`], so `run` re-checks them
    /// against the parent's advertised list before advertising anything. Without
    /// that check this test's second request would carry `"TaskCreate"` in its
    /// `tools` array, i.e. a headless session handing its subagent a tool the
    /// parent itself never had.
    #[test]
    fn a_child_is_never_advertised_a_tool_the_parent_pool_gated_off() {
        let dir = tempfile::tempdir().unwrap();
        let done = json!({
            "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"
        });
        let (base_url, server) = scripted_server(vec![done.clone(), done]);
        let template = Arc::new(Mutex::new(
            crate::tools::LocalTools::new_with_config_home(
                dir.path(),
                &[],
                &dir.path().join("config"),
            )
            .unwrap(),
        ));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().join("data")),
            Arc::new(LocalToolsHost::new(template)),
            dir.path().join("data"),
        );

        // A hand-built request that names a gated-off tool anyway — exactly what a
        // resumed run or any future caller that skips `resolve_agent_tools` would
        // produce.
        let mut gated = request("gated off upstream");
        gated.agent_id = "gated-child".to_owned();
        gated.cwd = dir.path().to_path_buf();
        gated.tools = vec!["Read".to_owned(), "TaskCreate".to_owned()];
        gated.parent_advertised_tools = Some(vec!["Read".to_owned()]);
        runner.run(&gated).unwrap();

        // The control: with the parent's list recorded, a name that IS in it still
        // reaches the wire — so the exclusion above cannot be a definition lookup
        // failing for an unrelated reason.
        let mut allowed = request("allowed upstream");
        allowed.agent_id = "allowed-child".to_owned();
        allowed.cwd = dir.path().to_path_buf();
        allowed.tools = vec!["Read".to_owned()];
        allowed.parent_advertised_tools = Some(vec!["Read".to_owned()]);
        runner.run(&allowed).unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        let advertised = |body: &str, name: &str| {
            let body: Value = serde_json::from_str(body.split_once("\r\n\r\n").unwrap().1).unwrap();
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == name)
        };
        assert!(
            advertised(&requests[0], "Read"),
            "the tool inside the parent pool must still be advertised:\n{}",
            requests[0]
        );
        assert!(
            !advertised(&requests[0], "TaskCreate"),
            "a tool the parent pool gated off must not reach the child:\n{}",
            requests[0]
        );
        assert!(advertised(&requests[1], "Read"));
    }

    /// The other half of the gate: a request carrying NO recorded parent pool keeps
    /// its names verbatim.
    ///
    /// This is the documented "built by a caller that did not go through
    /// `build_subagent_request`" state, and every pre-existing test in this file
    /// relies on it (they hand-supply `tools` and expect them advertised — e.g.
    /// `run_owned_host_retains_root_background_registry_and_cancellation_handles`
    /// names `TaskOutput`/`TaskStop` directly). Asserted as a behaviour, not left
    /// as an inferred `None` branch, because silently narrowing it would be the
    /// same class of bug this lane is fixing, pointed the other way.
    #[test]
    fn a_request_without_a_recorded_parent_pool_keeps_its_names_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![json!({
            "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"
        })]);
        let template = Arc::new(Mutex::new(
            crate::tools::LocalTools::new_with_config_home(
                dir.path(),
                &[],
                &dir.path().join("config"),
            )
            .unwrap(),
        ));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().join("data")),
            Arc::new(LocalToolsHost::new(template)),
            dir.path().join("data"),
        );
        let mut child = request("no parent pool recorded");
        child.cwd = dir.path().to_path_buf();
        child.tools = vec!["TaskCreate".to_owned()];
        assert!(child.parent_advertised_tools.is_none());
        runner.run(&child).unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        let body: Value =
            serde_json::from_str(requests[0].split_once("\r\n\r\n").unwrap().1).unwrap();
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "TaskCreate"),
            "an unrecorded parent pool must not narrow the request:\n{}",
            requests[0]
        );
    }

    #[test]
    fn simultaneous_local_child_hosts_do_not_share_read_observations() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x"), "unchanged").unwrap();
        let host = LocalToolsHost::new(Arc::new(Mutex::new(
            crate::tools::LocalTools::new_with_config_home(
                dir.path(),
                &[],
                &dir.path().join("config"),
            )
            .unwrap(),
        )));
        let mut child = request("read");
        child.cwd = dir.path().to_path_buf();
        let first = host.for_run(&child, "Lab/First").unwrap().unwrap();
        child.agent_id = "other-child".to_owned();
        let second = host.for_run(&child, "Lab/Second").unwrap().unwrap();
        let barrier = std::sync::Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                let result = first.execute(&ToolCall {
                    id: "read".into(),
                    name: "Read".into(),
                    input: json!({"file_path": "x"}),
                });
                barrier.wait();
                assert!(!result.is_error, "{}", result.content);
            });
            scope.spawn(|| {
                barrier.wait();
                let result = second.execute(&ToolCall {
                    id: "edit".into(), name: "Edit".into(),
                    input: json!({"file_path": "x", "old_string": "unchanged", "new_string": "changed"}),
                });
                assert!(result.is_error);
                // See the note in
                // `local_child_runs_use_their_cwd_without_inheriting_sibling_reads`:
                // a sibling host's Read must not grant this child an Edit, and
                // the denial text is legacy's verbatim message, not the
                // invented phrase this assertion used to name.
                assert!(
                    result
                        .content
                        .contains("File has not been read yet. Read it first before writing to it.")
                );
            });
        });
        assert_eq!(
            std::fs::read_to_string(dir.path().join("x")).unwrap(),
            "unchanged"
        );
    }

    #[test]
    fn child_skill_prompts_and_grants_reach_the_loop_without_leaking_to_the_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let skills = dir.path().join(".codeness/skills/run-grant");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(
            skills.join("SKILL.md"),
            "---\nname: run-grant\ndescription: Grant fixture\nallowed-tools: Write\n---\nRun skill in ${CLAUDE_SESSION_ID}\n",
        ).unwrap();
        let mut tools = crate::tools::LocalTools::new_with_config_home(
            dir.path(),
            &[],
            &dir.path().join("config"),
        )
        .unwrap();
        tools.set_session_id("root-skill-session");
        tools
            .skill_sources_mut()
            .set_session_id(Some("root-skill-session".to_owned()));
        let done =
            json!({"content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"});
        let write = |id: &str, path: &str| {
            json!({
                "content": [{"type": "tool_use", "id": id, "name": "Write",
                    "input": {"file_path": path, "content": "written with grant"}}],
                "stop_reason": "tool_use"
            })
        };
        let (url, server) = scripted_server(vec![
            json!({"content": [{"type": "tool_use", "id": "skill", "name": "Skill",
                "input": {"skill": "run-grant"}}], "stop_reason": "tool_use"}),
            write("first-write", "granted.txt"),
            done.clone(),
            write("second-write", "ungranted.txt"),
            done,
        ]);
        let host = LocalToolsHost::new(Arc::new(Mutex::new(tools))).with_permissions(
            Arc::new(Permissions::default().with_grants(["Skill"])),
            PermissionContext::default(),
        );
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().join("data")),
            Arc::new(host),
            dir.path().join("data"),
        );
        let mut child = request("use the skill");
        child.cwd = dir.path().to_path_buf();
        child.tools = vec!["Skill".into(), "Write".into()];
        let first = runner.run(&child).unwrap();
        child.agent_id = "next-run".to_owned();
        runner.run(&child).unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(requests[1].contains("Run skill in root-skill-session"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("granted.txt")).unwrap(),
            "written with grant"
        );
        assert!(!dir.path().join("ungranted.txt").exists());
        assert!(requests[4].contains("haven't granted it yet"));
        let transcript = std::fs::read_to_string(first.transcript_path.unwrap()).unwrap();
        assert!(transcript.contains("Run skill in root-skill-session"));
    }

    #[test]
    fn child_skill_grants_cannot_override_denials_or_expand_the_resolved_tool_pool() {
        for denied in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let skills = dir.path().join(".codeness/skills/overbroad");
            std::fs::create_dir_all(&skills).unwrap();
            std::fs::write(
                skills.join("SKILL.md"),
                "---\nname: overbroad\ndescription: Grant fixture\nallowed-tools: Write\n---\nA grant is not a new tool.\n",
            ).unwrap();
            let tools = crate::tools::LocalTools::new_with_config_home(
                dir.path(),
                &[],
                &dir.path().join("config"),
            )
            .unwrap();
            let policy = if denied {
                Permissions::with_tool_filters(None::<[&str; 0]>, ["Write"])
            } else {
                Permissions::default()
            }
            .with_grants(["Skill"]);
            let host = LocalToolsHost::new(Arc::new(Mutex::new(tools)))
                .with_permissions(Arc::new(policy), PermissionContext::default());
            let (url, server) = scripted_server(vec![
                json!({"content": [{"type": "tool_use", "id": "skill", "name": "Skill",
                    "input": {"skill": "overbroad"}}], "stop_reason": "tool_use"}),
                json!({"content": [{"type": "tool_use", "id": "write", "name": "Write",
                    "input": {"file_path": "forbidden.txt", "content": "must not write"}}],
                    "stop_reason": "tool_use"}),
                json!({"content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"}),
            ]);
            let runner = SubagentRunnerImpl::new(
                settings_for(url, dir.path().join("data")),
                Arc::new(host),
                dir.path().join("data"),
            );
            let mut child = request("use the skill");
            child.cwd = dir.path().to_path_buf();
            child.tools = vec!["Skill".into()];
            if denied {
                child.tools.push("Write".into());
            }
            runner.run(&child).unwrap();
            let requests = server.join().unwrap();
            assert_eq!(requests.len(), 3);
            assert!(!dir.path().join("forbidden.txt").exists());
            for request in &requests {
                let body: Value =
                    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert!(
                    !body["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["name"] == "Write")
                );
            }
            if denied {
                assert!(requests[2].contains("Permission to use Write has been denied"));
            } else {
                assert!(requests[2].contains("Error: No such tool available: Write"));
            }
        }
    }

    /// A forked skill's `allowed-tools` are granted to the child BEFORE its
    /// first turn (`createGetAppStateWithAllowedTools`, `forkedAgent.ts:147-171`).
    /// The same fixture without the grant is denied, which proves the grant —
    /// not a permissive default — let the write through.
    #[test]
    fn run_with_grants_pre_approves_the_forked_skills_tools_before_the_first_turn() {
        for granted in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let tools = crate::tools::LocalTools::new_with_config_home(
                dir.path(),
                &[],
                &dir.path().join("config"),
            )
            .unwrap();
            let host = LocalToolsHost::new(Arc::new(Mutex::new(tools))).with_permissions(
                Arc::new(Permissions::default()),
                PermissionContext::default(),
            );
            let (url, server) = scripted_server(vec![
                json!({"content": [{"type": "tool_use", "id": "write", "name": "Write",
                    "input": {"file_path": "forked.txt", "content": "written by the fork"}}],
                    "stop_reason": "tool_use"}),
                json!({"content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"}),
            ]);
            let runner = SubagentRunnerImpl::new(
                settings_for(url, dir.path().join("data")),
                Arc::new(host),
                dir.path().join("data"),
            );
            let mut forked = request("run the forked skill");
            forked.cwd = dir.path().to_path_buf();
            forked.tools = vec!["Write".into()];
            let grants = if granted {
                vec!["Write".to_owned()]
            } else {
                Vec::new()
            };
            let outcome = runner.run_with_grants(&forked, &grants).unwrap();
            let requests = server.join().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(outcome.last_assistant_message.as_deref(), Some("done"));
            if granted {
                assert_eq!(
                    std::fs::read_to_string(dir.path().join("forked.txt")).unwrap(),
                    "written by the fork"
                );
            } else {
                assert!(!dir.path().join("forked.txt").exists());
                assert!(requests[1].contains("haven't granted it yet"));
            }
        }
    }

    #[test]
    fn run_owned_host_retains_root_background_registry_and_cancellation_handles() {
        let dir = tempfile::tempdir().unwrap();
        let mut root = crate::tools::LocalTools::new_with_config_home(
            dir.path(),
            &[],
            &dir.path().join("config"),
        )
        .unwrap();
        root.set_session_id("root-session");
        let tasks = root.background_tasks().unwrap();
        let host = LocalToolsHost::new(Arc::new(Mutex::new(root.clone())));
        // Register after taking the template snapshot: the registry is live,
        // not a copy of the tasks present when the runner was constructed.
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        tasks
            .attach(crate::tools::RunningTask::new(
                "root-job".into(),
                "local_agent",
                "root background work",
                "wait",
            ))
            .unwrap();
        let _lease = tasks
            .register_agent_cancellation("root-job", flag.clone())
            .unwrap();
        let (url, server) = scripted_server(vec![
            json!({"content": [{"type": "tool_use", "id": "output", "name": "TaskOutput",
                "input": {"task_id": "root-job", "block": false}}], "stop_reason": "tool_use"}),
            json!({"content": [{"type": "tool_use", "id": "stop", "name": "TaskStop",
                "input": {"task_id": "root-job"}}], "stop_reason": "tool_use"}),
            json!({"content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"}),
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().join("data")),
            Arc::new(host),
            dir.path().join("data"),
        );
        let mut child = request("inspect root job");
        child.cwd = dir.path().to_path_buf();
        // Normal Agent resolution excludes these; an explicitly supplied run
        // still has to preserve the root task registry's execution contract.
        child.tools = vec!["TaskOutput".into(), "TaskStop".into()];
        runner.run(&child).unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[1].contains("not_ready"));
        assert!(flag.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(tasks.get("root-job").unwrap().status, "killed");
        assert_eq!(root.task_list_id(), "root-session");
    }

    #[test]
    fn background_task_stop_interrupts_a_local_shell_in_the_running_child_host() {
        let dir = tempfile::tempdir().unwrap();
        let mut root = crate::tools::LocalTools::new_with_config_home(
            dir.path(),
            &[],
            &dir.path().join("config"),
        )
        .unwrap();
        let tasks = root.background_tasks().unwrap();
        // The shell must still be mid-command when TaskStop lands, so its
        // idle window has to outlast any plausible scheduling stall between
        // the moment this thread sees `cancel-started.txt` and the moment it
        // calls stop. Ten seconds was thin under a ~2700-test gate (a thread
        // frozen for the remainder of that window would let the child finish
        // and write `cancel-late.txt`, i.e. a false failure of exactly the
        // class this test is meant to catch). Thirty seconds costs the green
        // path nothing — the child is killed well before it — and is only
        // paid when cancellation is genuinely broken.
        //
        // WHAT THE DELAY IS MADE OF IS PART OF THIS TEST'S CORRECTNESS, and it
        // is why the most-recurring red on this box was never a product defect.
        // `cmd /C "A & B & C"` runs its clauses SEQUENTIALLY (verified here: the
        // old chain took 30.4 s and wrote both files), so the ONLY way
        // `cancel-late.txt` can exist is the delay clause `B` having EXITED.
        // Every recorded red panicked at 1.9-22.3 s elapsed —
        // `.loop/r56-survey/gate-isolate-merge.log:23007` at 3.2006159 s,
        // `.loop/r38/gate-clean.txt:22248` at 8.6770431 s — against a clause
        // supposed to take 30 s, and elapsed time is never asserted here. That
        // arithmetic is the proof: the delay returned early, the third clause
        // ran, and the test blamed TaskStop for its own collapsed fixture.
        //
        // The delay was `ping -n 31 127.0.0.1`, which is not a timer but a
        // network client: measured on this box, `ping -n 31 <target>` holds its
        // 30 s when the target answers (127.0.0.1, and 40-way concurrently) and
        // returns in ~1 s when the IP stack cannot service it
        // (`ping -n 31 255.255.255.255` → "Unknown host", exit 1 s). A delay
        // whose length depends on network-stack state cannot serve as a
        // precondition. `node -e setTimeout(function(){},30000)` is a libuv
        // timer: no socket, no route, no console, no stdin, and no nested quotes
        // to survive three shell layers (Rust string → CreateProcess → `cmd /S
        // /C`). Node is already an unconditional dependency of this suite
        // (`tests/package_launcher_fixture.rs:46`), so nothing new is required.
        // The delay process writes `cancel-sleeping.txt` itself as its first act,
        // so waiting on that marker — not on the first clause's file — makes "the
        // child was inside its 30 s command when TaskStop landed" an observed
        // event instead of an inference. Verified out-of-band: this exact chain
        // runs 30 s and creates all three files.
        //
        // The Windows arm must be bash-syntax: the r102 shellrestore
        // (`34fc29c`) made the `Bash` tool run git-bash on Windows via
        // `preferred_posix_shell` (legacy `findGitBashPath`), never `cmd.exe`.
        // The previous `cmd /C "A & B & C"` spelling — `&` as a sequential
        // separator with an unquoted `node -e require(...)` script — is a
        // parse error under bash (`syntax error near unexpected token '('`),
        // so `node` never starts and `cancel-sleeping.txt` never appears.
        // `&&` is the sequential separator and the double-quoted `-e` script
        // the POSIX shell accepts (verified under `/usr/bin/bash.exe` here).
        // On a host whose only shell is the `cmd` fallback this arm would
        // need the cmd spelling back; that fallback is already
        // documented non-legacy (`shell_tools.rs` `build_child`).
        //
        // THE ASSERTION STILL HAS TEETH. Shortening this very delay to 100 ms (so
        // the chain reaches its last clause before TaskStop is called) reproduces
        // the rostered panic verbatim — "TaskStop must interrupt the running
        // shell; it ran on for 1.1218642s and wrote its post-sleep file" — see
        // `.lane/logs/teeth-shortdelay.log`. That is also the direct confirmation
        // of the diagnosis above: a delay that ends early makes this test red with
        // cancellation working perfectly.
        let command = if cfg!(windows) {
            "echo started>cancel-started.txt && node -e \"require('fs').writeFileSync('cancel-sleeping.txt','s'),setTimeout(function(){},30000)\" && echo late>cancel-late.txt"
        } else {
            "printf started > cancel-started.txt; printf sleeping > cancel-sleeping.txt; sleep 30; printf late > cancel-late.txt"
        };
        let (url, server) = scripted_server(vec![
            json!({"content": [{"type": "tool_use", "id": "shell", "name": "Bash",
                "input": {"command": command}}], "stop_reason": "tool_use"}),
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().join("data")),
            Arc::new(LocalToolsHost::new(Arc::new(Mutex::new(root)))),
            dir.path().join("data"),
        );
        let mut handle = background_handle(
            "local-shell-child",
            dir.path().join("child-output.jsonl"),
            "wait in shell",
        );
        handle.request.cwd = dir.path().to_path_buf();
        handle.request.tools = vec!["Bash".into()];
        attach_agent_task(&tasks, &handle.agent_id, &handle.prompt);
        let run = runner.spawn_background(&handle, &tasks).unwrap();
        // Both waits below take their bound from this file's existing
        // precedent — the 30-second provider gate in `gated_server`
        // (`gate.recv_timeout(Duration::from_secs(30))`) and the 8-second
        // release in `task_stop_cancels_a_background_agent_blocked_on_provider`
        // — not from a guess. Under a full parallel gate (~2700 tests in this
        // bin) the time these handoffs take is dominated by thread scheduling
        // and process startup on this box, never by the product behaviour
        // under test. The budgets are generous to scheduling and still far
        // tighter than any real hang, so a genuine failure to cancel or to
        // start still trips them.
        let deadline = Instant::now() + Duration::from_secs(30);
        // Wait for the SECOND clause, not the first: `cancel-sleeping.txt` is
        // created by `cmd` at the moment the delay clause starts, so seeing it
        // proves the child was inside its 30 s command when TaskStop landed.
        // `cancel-started.txt` only proves the chain began, which is what let the
        // collapsed-fixture red above read as a cancellation failure.
        while !dir.path().join("cancel-sleeping.txt").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let shell_started = dir.path().join("cancel-sleeping.txt").exists();
        let stop_at = Instant::now();
        tasks.stop(&handle.agent_id).unwrap();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let joiner = thread::spawn(move || {
            let _ = finished_tx.send(run.join());
        });
        // Event-driven, not time-budgeted: the join thread sends on the
        // channel the instant the run returns, so `recv` wakes on the
        // completion signal itself. The 30s is only an escape hatch so a
        // run that never returns fails the test instead of hanging the
        // gate; it is not what proves prompt interruption — `cancel-late.txt`
        // below does. A stop that did NOT interrupt would let the shell idle
        // out its whole command and write that file well before the run is
        // allowed to return, so widening this bound cannot mask a broken
        // cancellation.
        let finished = finished_rx.recv_timeout(Duration::from_secs(30));
        let interrupted_after = stop_at.elapsed();
        joiner.join().unwrap();
        server.join().unwrap();
        assert!(
            shell_started,
            "the local shell must be executing before TaskStop"
        );
        finished
            .expect("TaskStop must interrupt the shell, not wait for its idle command to elapse")
            .unwrap();
        // Recorded for the failure message only: the long idle command is the
        // discriminator and it is `cancel-late.txt` that proves it, because a
        // cancelled-and-completed registry status is "killed" either way
        // (`AgentTaskLease::finish` refuses to move a killed task, see
        // tools/background_tasks.rs). Elapsed time is never asserted: it is
        // the one quantity scheduling contention inflates without any product
        // defect, which is what made the old fixed budget flake.
        assert!(
            !dir.path().join("cancel-late.txt").exists(),
            "TaskStop must interrupt the running shell; it ran on for \
             {interrupted_after:?} and wrote its post-sleep file"
        );
        assert_eq!(tasks.get(&handle.agent_id).unwrap().status, "killed");
    }

    /// The child's batch of read-only calls runs CONCURRENTLY, yet the results
    /// reach the provider in MODEL ORDER.
    ///
    /// Before this fix the child's loop dispatched every call inline, so a 20-
    /// Read Explore subagent was ~20x slower than the same batch on the parent
    /// while the system prompt still told the model to "spawn multiple parallel
    /// tool calls". The double sleeps longest on the FIRST call, so if order
    /// were completion order the wire results would be reversed; asserting the
    /// model order proves the re-ordering, and the total elapsed proves the
    /// calls actually overlapped (serial would be ~240 ms, concurrent ~90 ms
    /// plus client overhead).
    #[test]
    fn a_parallel_read_batch_runs_concurrently_and_keeps_the_models_order() {
        let dir = tempfile::tempdir().unwrap();
        let calls_turn = json!({
            "content": [
                {"type": "text", "text": "working"},
                {"type": "tool_use", "id": "toolu_a", "name": "Read", "input": {"file_path": "a"}},
                {"type": "tool_use", "id": "toolu_b", "name": "Read", "input": {"file_path": "b"}},
                {"type": "tool_use", "id": "toolu_c", "name": "Read", "input": {"file_path": "c"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        let (base_url, server) = scripted_server(vec![
            calls_turn,
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }),
        ]);
        // Serial sleeps would be 500 + 350 + 250 = 1100 ms; concurrent is
        // ~500 ms. The gap survives CI jitter without assuming a fixed budget.
        let host = Arc::new(SleepingHost::new(&[
            ("toolu_a", Duration::from_millis(500)),
            ("toolu_b", Duration::from_millis(350)),
            ("toolu_c", Duration::from_millis(250)),
        ]));
        let hooks = crate::hooks::ProcessHooks::new().with_command(
            crate::hooks::HookEvent::SubagentStart,
            crate::hooks::HookCommand::new("unused", Vec::<String>::new()),
        );
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host.clone(),
            dir.path().to_path_buf(),
        )
        .with_process_hooks(hooks);
        let started = Instant::now();
        let mut child = request("read three");
        child.tools = vec!["Read".to_owned()];
        let outcome = runner.run(&child).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(outcome.total_tool_use_count, 3);

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2, "one tool turn then the final answer");
        let body: Value =
            serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
        let tool_results: Vec<&Value> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["content"].as_array())
            .flatten()
            .filter(|block| block["type"] == "tool_result")
            .collect();
        let ids: Vec<&str> = tool_results
            .iter()
            .filter_map(|block| block["tool_use_id"].as_str())
            .collect();
        assert_eq!(
            ids,
            ["toolu_a", "toolu_b", "toolu_c"],
            "results must replay in the model's call order, not completion order"
        );
        // Each result pairs with its own call: `SleepingHost` tags the content
        // with the id it executed, so a mismatched slot would show up here.
        for block in &tool_results {
            let id = block["tool_use_id"].as_str().unwrap();
            assert!(
                block["content"].as_str().unwrap_or_default().contains(id),
                "result for {id} must carry that call's output: {block}"
            );
        }
        // Every call actually went through the parallel seam.
        assert_eq!(
            host.calls.lock().unwrap().len(),
            3,
            "all three reads executed on the parallel seam"
        );
        // Concurrency, not just correctness: serial sleeps would be 1100 ms;
        // 900 ms leaves room for the ~500 ms concurrent floor plus CI overhead
        // while still proving the batch overlapped.
        assert!(
            elapsed < Duration::from_millis(900),
            "the batch must overlap, not serialize; took {elapsed:?}"
        );
    }

    #[test]
    fn a_parallel_batch_stops_at_a_live_parent_denial() {
        use crate::permissions::{PermissionDecision, Permissions};

        struct LiveCapHost;

        impl SubagentToolHost for LiveCapHost {
            fn execute(&self, _call: &ToolCall) -> ToolResult {
                panic!("the live cap must stop the batch before execution");
            }

            fn permission_decision(&self, _call: &ToolCall) -> PermissionDecision {
                PermissionDecision::Allow
            }

            fn live_parent_policy(&self) -> Option<Permissions> {
                Some(Permissions::with_tool_filters(None::<[&str; 0]>, ["Glob"]))
            }

            fn supports_parallel(&self) -> bool {
                true
            }
        }

        let calls = vec![
            ToolCall {
                id: "read-a".to_owned(),
                name: "Read".to_owned(),
                input: json!({"file_path": "a"}),
            },
            ToolCall {
                id: "glob-a".to_owned(),
                name: "Glob".to_owned(),
                input: json!({"pattern": "*"}),
            },
            ToolCall {
                id: "read-b".to_owned(),
                name: "Read".to_owned(),
                input: json!({"file_path": "b"}),
            },
        ];
        let definitions = vec![
            ToolDefinition::new("Read", "", json!({"type": "object"})),
            ToolDefinition::new("Glob", "", json!({"type": "object"})),
        ];
        let host = LiveCapHost;
        let live = host.live_parent_policy().expect("live policy");
        assert_eq!(
            live.decide_call(&calls[1], &PermissionContext::default()),
            PermissionDecision::Deny,
            "precondition: the live parent policy denies Glob"
        );

        let batch = parallel_run(
            &calls,
            0,
            &calls[0],
            PermissionDecision::Allow,
            &Permissions::default(),
            true,
            &host,
            &definitions,
            None,
            None,
        );
        assert!(
            batch.is_none(),
            "the live denial must break the run before Glob is grouped; \
             otherwise the serial arm's per-call live-policy check is skipped"
        );
    }

    #[test]
    fn parallel_run_only_serializes_for_child_tool_execution_hooks() {
        let calls = vec![
            ToolCall {
                id: "read-a".to_owned(),
                name: "Read".to_owned(),
                input: json!({"file_path": "a"}),
            },
            ToolCall {
                id: "read-b".to_owned(),
                name: "Read".to_owned(),
                input: json!({"file_path": "b"}),
            },
        ];
        let definitions = vec![ToolDefinition::new("Read", "", json!({"type": "object"}))];
        let host = RecordingHost::new("ok").with_parallel();
        let parallel_batch = |hooks: Option<&crate::hooks::ProcessHooks>| {
            parallel_run(
                &calls,
                0,
                &calls[0],
                PermissionDecision::Allow,
                &Permissions::default(),
                true,
                &host,
                &definitions,
                None,
                hooks,
            )
        };

        assert!(
            parallel_batch(None).is_some(),
            "no hook set permits batching"
        );
        let empty_hooks = crate::hooks::ProcessHooks::new();
        assert!(
            parallel_batch(Some(&empty_hooks)).is_some(),
            "an empty hook set permits batching"
        );
        let lifecycle_hooks = crate::hooks::ProcessHooks::new().with_command(
            crate::hooks::HookEvent::SubagentStart,
            crate::hooks::HookCommand::new("unused", Vec::<String>::new()),
        );
        assert!(
            parallel_batch(Some(&lifecycle_hooks)).is_some(),
            "lifecycle-only hooks permit batching"
        );

        for event in [
            crate::hooks::HookEvent::PreToolUse,
            crate::hooks::HookEvent::PostToolUse,
            crate::hooks::HookEvent::PostToolUseFailure,
        ] {
            let tool_hooks = crate::hooks::ProcessHooks::new().with_command(
                event,
                crate::hooks::HookCommand::new("unused", Vec::<String>::new()),
            );
            assert!(
                parallel_batch(Some(&tool_hooks)).is_none(),
                "{event} hooks require serial execution"
            );
        }
    }

    /// A batch containing a non-batchable tool (`Bash`) stays serial: the run
    /// is split at the `Bash` call, so only the leading `Read`s go parallel and
    /// order is still preserved end to end.
    #[test]
    fn a_batchable_tool_parallel_run_stops_at_a_non_batchable_neighbour() {
        let dir = tempfile::tempdir().unwrap();
        let calls_turn = json!({
            "content": [
                {"type": "text", "text": "working"},
                {"type": "tool_use", "id": "toolu_a", "name": "Read", "input": {"file_path": "a"}},
                {"type": "tool_use", "id": "toolu_b", "name": "Read", "input": {"file_path": "b"}},
                {"type": "tool_use", "id": "toolu_c", "name": "Bash", "input": {"command": "echo hi"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        let (base_url, server) = scripted_server(vec![
            calls_turn,
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }),
        ]);
        let host = Arc::new(RecordingHost::new("ok").with_parallel());
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host.clone(),
            dir.path().to_path_buf(),
        );
        let mut child = request("read then bash");
        child.tools = vec!["Read".to_owned(), "Bash".to_owned()];
        runner.run(&child).unwrap();
        let calls = host.calls.lock().unwrap();
        let names: Vec<&str> = calls.iter().map(|call| call.name.as_str()).collect();
        assert_eq!(
            names,
            ["Read", "Read", "Bash"],
            "every call still runs exactly once, in model order"
        );
    }

    /// The child proactively auto-compacts BEFORE sending a request once its
    /// conversation crosses the auto-compact threshold.
    ///
    /// Before this fix the child only compacted reactively, on a prompt-too-long
    /// rejection and exactly once, so a long run that crossed the threshold
    /// twice died on the second rejection. The working window is pinned with
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW` to the standard 200k-model threshold,
    /// and the first turn reports a usage count over it (the parent's
    /// `last_usage` analogue) so the second iteration compacts before its
    /// request. The summary is a
    /// SECOND request (the aux provider call), which the scripted server serves;
    /// the third request must then carry the continuation summary in place of
    /// the original large prompt.
    #[test]
    fn a_child_auto_compacts_before_a_request_that_crosses_the_threshold() {
        let _serial = crate::test_support::process_env_guard();
        let _env = EnvRestore::capture(&[
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
            "DISABLE_COMPACT",
            "DISABLE_AUTO_COMPACT",
        ]);
        // A 200k working window gives the standard threshold: 200 000 -
        // min(32 000, 20 000) - 13 000 = 167 000 tokens. The first response
        // reports 200 005, while the compacted conversation (summary + the
        // kept round) is comfortably under it, so the run compacts exactly
        // once. Pin the window rather than leaving it to the host: a platform
        // `CLAUDE_CODE_MAX_CONTEXT_TOKENS=1000000` would otherwise raise the
        // threshold past the reported count. This value is also what other
        // concurrent child tests see, i.e. the ordinary 200k-model threshold,
        // and the two disable names are cleared so an unrelated earlier test
        // that leaked one cannot turn the check off under this one.
        // SAFETY: process-global mutation serialized by `process_env_guard`.
        unsafe {
            std::env::set_var("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "200000");
            std::env::remove_var("DISABLE_COMPACT");
            std::env::remove_var("DISABLE_AUTO_COMPACT");
        }

        let dir = tempfile::tempdir().unwrap();
        let large_prompt = "L".repeat(20_000);
        // The first turn MUST carry a tool call, or the loop breaks before the
        // next iteration and the proactive check never runs. It reports a usage
        // count over the 167 000 threshold, which is the child's
        // `last_usage_tokens`. The next iteration therefore compacts before its
        // request: the aux summary call is served second, then the real answer.
        let (base_url, server) = scripted_server(vec![
            json!({
                "content": [
                    {"type": "text", "text": "working"},
                    {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"file_path": "x"}}
                ],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 200_000, "output_tokens": 5}
            }),
            json!({
                "content": [{"type": "text", "text": "SUMMARY-OF-EARLIER-TURNS"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 10}
            }),
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        ]);
        let host = Arc::new(RecordingHost::new("unused"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host,
            dir.path().to_path_buf(),
        );
        let child = request(&large_prompt);
        let outcome = runner.run(&child).unwrap();
        assert_eq!(outcome.content[0].text, "done");

        let requests = server.join().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "turn, compact summary, then the resumed turn"
        );
        // The first two requests still carry the raw prompt.
        assert!(requests[0].contains(&large_prompt));
        // The third is post-compaction: the continuation message replaces the
        // long prompt. A missing proactive check would send the raw prompt here
        // a second time instead.
        let resumed = &requests[2];
        assert!(
            resumed.contains("This session is being continued from a previous conversation"),
            "the post-compaction request must carry the continuation summary:\n{resumed}"
        );
        assert!(
            resumed.contains("SUMMARY-OF-EARLIER-TURNS"),
            "the summary text must be in the conversation:\n{resumed}"
        );
        assert!(
            !resumed.contains(&large_prompt),
            "the summarized prefix must no longer be re-sent"
        );
        // The last round survives whole: its assistant tool_use must still be
        // in the request, or the kept tool_result is orphaned and the provider
        // rejects the sequence.
        assert!(
            resumed.contains("\"type\":\"tool_use\""),
            "the post-compaction request must keep the kept round's tool_use:\n{resumed}"
        );
    }

    /// A ToolSearch result must continue selecting its tool schema after the
    /// result-bearing turn is summarized out of the live request history.
    #[test]
    fn discovered_tool_schema_survives_child_compaction_without_bypassing_denies() {
        let _serial = crate::test_support::process_env_guard();
        let _env = EnvRestore::capture(&[
            "ENABLE_TOOL_SEARCH",
            "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS",
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
            "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE",
            "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            "DISABLE_COMPACT",
            "DISABLE_AUTO_COMPACT",
        ]);
        // SAFETY: process-global mutation is serialized above and restored by
        // `EnvRestore`, matching the adjacent auto-compaction fixtures.
        unsafe {
            std::env::set_var("ENABLE_TOOL_SEARCH", "1");
            std::env::remove_var("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS");
            std::env::set_var("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "200000");
            std::env::set_var("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", "");
            std::env::remove_var("CLAUDE_CODE_MAX_CONTEXT_TOKENS");
            std::env::remove_var("DISABLE_COMPACT");
            std::env::remove_var("DISABLE_AUTO_COMPACT");
        }

        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![
            json!({
                "content": [{
                    "type": "tool_use", "id": "search-web-fetch", "name": "ToolSearch",
                    "input": {"query": "select:WebFetch", "max_results": 1}
                }],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
            json!({
                "content": [{
                    "type": "tool_use", "id": "read-after-search", "name": "Read",
                    "input": {"file_path": "x"}
                }],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 200000, "output_tokens": 5}
            }),
            json!({
                "content": [{"type": "text", "text": "SUMMARY-TOOL-SEARCH-TURN"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 10}
            }),
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            Arc::new(RecordingHost::new("read result")),
            dir.path().to_path_buf(),
        );
        let mut child = request("find and use the web fetch tool");
        child.agent_id = "agent-tool-search-compact".to_owned();
        child.cwd = dir.path().to_path_buf();
        child.tools = vec!["Read".into(), "WebFetch".into(), "ToolSearch".into()];
        child.parent_advertised_tools = Some(child.tools.clone());

        let outcome = runner.run(&child).unwrap();
        assert_eq!(outcome.last_assistant_message.as_deref(), Some("done"));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4, "two turns, compact summary, final turn");
        let body = |raw: &str| -> Value {
            serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        fn has_tool<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == name)
        }

        let first = body(&requests[0]);
        assert!(has_tool(&first, "ToolSearch").is_some());
        assert!(
            has_tool(&first, "WebFetch").is_none(),
            "WebFetch starts deferred until ToolSearch returns its schema"
        );

        let discovered = body(&requests[1]);
        let web_fetch = has_tool(&discovered, "WebFetch")
            .expect("ToolSearch's result must advertise WebFetch before compaction");
        assert_eq!(web_fetch["defer_loading"], true);

        let resumed = body(&requests[3]);
        assert!(
            serde_json::to_string(&resumed["messages"])
                .unwrap()
                .contains("SUMMARY-TOOL-SEARCH-TURN"),
            "the last request must follow the real compact-summary response"
        );
        let web_fetch = has_tool(&resumed, "WebFetch")
            .expect("the discovered schema must remain advertised after compaction");
        assert_eq!(web_fetch["defer_loading"], true);

        // Carrying a discovered name must not override a subsequent blanket
        // denial: the production request builder still applies the live policy
        // filter even when compacted history no longer contains ToolReferences.
        let definitions = crate::tools::definitions_for_tools();
        let carried = std::collections::HashSet::from(["WebFetch".to_owned()]);
        let denied = Permissions::with_tool_filters(None::<[&str; 0]>, ["WebFetch"]);
        let after_deny = crate::tool_discovery::request_tools(
            &definitions,
            &std::collections::HashSet::new(),
            &[],
            &carried,
            true,
            &denied,
        );
        assert!(
            !after_deny.iter().any(|tool| tool.name == "WebFetch"),
            "a carried ToolSearch result must not re-advertise a blanket-denied tool"
        );
    }

    /// The proactive check must count the prompt-cache buckets, not the bare
    /// `input_tokens` field.
    ///
    /// On a cached child session Anthropic reports `input_tokens` as the small
    /// uncached remainder and puts the context in `cache_read_input_tokens`.
    /// The old count read only `input_tokens` (10 here), so it never crossed the
    /// 167 000-token threshold and the run kept re-sending a 200 000-token
    /// prompt until the provider rejected it. With the full count the child
    /// compacts BEFORE that request: the summary is the second request and the
    /// third carries the continuation message.
    #[test]
    fn a_cached_child_counts_cache_reads_toward_the_proactive_threshold() {
        let _serial = crate::test_support::process_env_guard();
        let _env = EnvRestore::capture(&[
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
            "DISABLE_COMPACT",
            "DISABLE_AUTO_COMPACT",
        ]);
        // The standard 200k-model threshold: 200 000 - 20 000 (reserve) -
        // 13 000 (buffer) = 167 000. Pinning the window keeps a host
        // `CLAUDE_CODE_MAX_CONTEXT_TOKENS` from raising it.
        // SAFETY: process-global mutation serialized by `process_env_guard`.
        unsafe {
            std::env::set_var("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "200000");
            std::env::remove_var("DISABLE_COMPACT");
            std::env::remove_var("DISABLE_AUTO_COMPACT");
        }

        let dir = tempfile::tempdir().unwrap();
        let large_prompt = "P".repeat(20_000);
        let (base_url, server) = scripted_server(vec![
            json!({
                "content": [
                    {"type": "text", "text": "working"},
                    {"type": "tool_use", "id": "toolu_cache", "name": "Read", "input": {"file_path": "x"}}
                ],
                "stop_reason": "tool_use",
                // The context is almost entirely a cache read; `input_tokens`
                // alone would look like ten, while the full count is 200 010 —
                // over the 167 000 threshold.
                "usage": {"input_tokens": 5, "cache_read_input_tokens": 200_000, "output_tokens": 5}
            }),
            json!({
                "content": [{"type": "text", "text": "SUMMARY-OF-CACHED-TURNS"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 10}
            }),
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        ]);
        let host = Arc::new(RecordingHost::new("unused"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host,
            dir.path().to_path_buf(),
        );
        let outcome = runner.run(&request(&large_prompt)).unwrap();
        assert_eq!(outcome.content[0].text, "done");

        let requests = server.join().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "a cached 200k context must cross the 167k threshold before the next turn; \
             seeing two requests means the cache reads were not counted"
        );
        assert!(
            requests[2].contains("SUMMARY-OF-CACHED-TURNS"),
            "the post-compaction request must carry the summary:\n{}",
            requests[2]
        );
        assert!(
            !requests[2].contains(&large_prompt),
            "the summarized prefix must no longer be re-sent"
        );
        assert!(
            requests[2].contains("\"type\":\"tool_use\""),
            "the kept last round must still carry its tool_use:\n{}",
            requests[2]
        );
    }

    /// A compaction failure is advisory: legacy's `catch` around
    /// `tryAutoCompact` keeps the turn. The child must send its pending request
    /// instead of dying on the summarizer's error, and the failure must arm the
    /// circuit breaker rather than abort the run.
    #[test]
    fn a_failed_child_compaction_is_advisory_and_the_turn_still_runs() {
        let _serial = crate::test_support::process_env_guard();
        let _env = EnvRestore::capture(&[
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
            "DISABLE_COMPACT",
            "DISABLE_AUTO_COMPACT",
        ]);
        // The standard 200k-model threshold (167 000), pinned against a host
        // `CLAUDE_CODE_MAX_CONTEXT_TOKENS`; the reported usage is over it.
        // SAFETY: process-global mutation serialized by `process_env_guard`.
        unsafe {
            std::env::set_var("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "200000");
            std::env::remove_var("DISABLE_COMPACT");
            std::env::remove_var("DISABLE_AUTO_COMPACT");
        }

        let dir = tempfile::tempdir().unwrap();
        let prompt = "Q".repeat(2_000);
        let (base_url, server) = scripted_server(vec![
            json!({
                "content": [
                    {"type": "text", "text": "working"},
                    {"type": "tool_use", "id": "toolu_fail", "name": "Read", "input": {"file_path": "x"}}
                ],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 200_000, "output_tokens": 5}
            }),
            // The aux summarizer returns no text: `ERROR_MESSAGE_NO_SUMMARY`.
            json!({
                "content": [{"type": "text", "text": ""}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 0}
            }),
            json!({
                "content": [{"type": "text", "text": "done anyway"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        ]);
        let host = Arc::new(RecordingHost::new("unused"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host,
            dir.path().to_path_buf(),
        );
        let outcome = runner.run(&request(&prompt)).unwrap();
        assert_eq!(
            outcome.content[0].text, "done anyway",
            "a failed summary must not end the run"
        );

        let requests = server.join().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "turn, failed summary, then the pending turn"
        );
        assert!(
            requests[1].contains("Your task is to create a detailed summary"),
            "the second request is the summary attempt"
        );
        assert!(
            requests[2].contains(&prompt),
            "the uncompacted conversation is re-sent after the failed summary"
        );
    }

    #[test]
    fn child_request_estimate_counts_system_tools_and_typed_instructions() {
        let task = [RichMessage::user("task")];
        let base = estimate_subagent_request_tokens(&task, &[]).unwrap();
        let mut request = vec![RichMessage {
            role: "system".into(),
            content: vec![ContentBlock::Text("S".repeat(12_000))],
            is_meta: None,
        }];
        request.extend_from_slice(&task);
        request.push(RichMessage::meta_blocks(vec![
            ContentBlock::InstructionAttachment {
                path: "/repo/CLAUDE.md".into(),
                content: "I".repeat(12_000),
            },
        ]));
        let tools = [ToolDefinition::new(
            "Read",
            &"D".repeat(12_000),
            json!({"type":"object"}),
        )];
        let with_context = estimate_subagent_request_tokens(&request, &[]).unwrap();
        assert!(
            with_context > base + 7_000,
            "system and instruction text must count"
        );
        assert!(estimate_subagent_request_tokens(&request, &tools).unwrap() > with_context + 3_500);
        assert_eq!(
            request[0].role, "system",
            "the actual request was not re-labelled"
        );
    }

    #[test]
    fn child_request_usage_counts_static_overhead_once_and_schema_changes_as_deltas() {
        let provider = crate::api::ProviderKind::OpenAiChat;
        let task = [RichMessage::user("task")];
        let small_tools = [ToolDefinition::new(
            "Read",
            "read",
            json!({"type":"object"}),
        )];
        let big_tools = [ToolDefinition::new(
            "Read",
            &"D".repeat(12_000),
            json!({"type":"object"}),
        )];
        let small = estimate_subagent_request_tokens(&task, &small_tools).unwrap();
        let big = estimate_subagent_request_tokens(&task, &big_tools).unwrap();
        let mut usage = SubagentRequestUsage::default();
        usage.observe(
            provider,
            Some(&json!({"prompt_tokens": 10_000, "completion_tokens": 500})),
            small,
        );
        assert_eq!(
            usage.estimate(small),
            10_000,
            "the same schema is already in input usage"
        );
        assert!(
            usage.estimate(big) > 13_500,
            "newly loaded schema must add its size"
        );
        usage.observe(provider, Some(&json!({"prompt_tokens": 20_000})), big);
        assert!(
            usage.estimate(small) < 16_500,
            "removed schema must not remain charged"
        );
    }

    #[test]
    fn child_request_usage_tracks_cut_continuations_without_recounting_an_old_tool_tail() {
        let provider = crate::api::ProviderKind::Anthropic;
        let mut request = vec![
            RichMessage::user("task"),
            RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::Text("working".into())],
                is_meta: None,
            },
            RichMessage::user("R".repeat(12_000)),
        ];
        let mut usage = SubagentRequestUsage::default();
        usage.observe(
            provider,
            Some(&json!({"input_tokens": 10_000, "output_tokens": 500})),
            estimate_subagent_request_tokens(&request, &[]).unwrap(),
        );
        // The cut response lives only in OutputContinuation, not messages.
        request.push(RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::Text("C".repeat(1_200))],
            is_meta: None,
        });
        request.push(RichMessage::meta_user("continue"));
        let next = estimate_subagent_request_tokens(&request, &[]).unwrap();
        let estimate = usage.estimate(next);
        assert!(
            (10_300..10_600).contains(&estimate),
            "the old 12k tail is already billed: {estimate}"
        );
        usage.observe(
            provider,
            Some(&json!({"input_tokens": 10_400, "output_tokens": 500})),
            next,
        );
        assert_eq!(
            usage.estimate(next),
            10_400,
            "a second recovery cannot re-add the same cut"
        );
    }

    #[test]
    fn child_request_usage_falls_back_when_usage_disappears_or_only_output_is_reported() {
        let provider = crate::api::ProviderKind::Anthropic;
        let mut usage = SubagentRequestUsage::default();
        for report in [
            None,
            Some(json!({})),
            Some(json!({"input_tokens":0})),
            Some(json!({"output_tokens":9000})),
        ] {
            usage.observe(provider, Some(&json!({"input_tokens": 90_000})), 500);
            usage.observe(provider, report.as_ref(), 600);
            assert_eq!(
                usage.estimate(700),
                700,
                "the earlier usage anchor must be discarded"
            );
        }
        usage.observe(provider, Some(&json!({"input_tokens": 90_000})), 500);
        usage.clear();
        assert_eq!(
            usage.estimate(700),
            700,
            "compaction invalidates the input anchor"
        );
    }

    #[test]
    fn child_request_input_usage_includes_disjoint_cache_buckets_only_once() {
        use crate::api::ProviderKind;
        assert_eq!(
            subagent_reported_input_tokens(
                ProviderKind::Anthropic,
                &json!({"input_tokens":5,"cache_read_input_tokens":200_000,"cache_creation_input_tokens":7,"output_tokens":9})
            ),
            Some(200_012)
        );
        assert_eq!(
            subagent_reported_input_tokens(
                ProviderKind::OpenAiChat,
                &json!({"prompt_tokens":200_000,"cached_tokens":150_000,"prompt_tokens_details":{"cached_tokens":150_000}})
            ),
            Some(200_000)
        );
        assert_eq!(
            subagent_reported_input_tokens(
                ProviderKind::OpenAiResponses,
                &json!({"input_tokens":200_000,"input_tokens_details":{"cached_tokens":150_000}})
            ),
            Some(200_000)
        );
    }

    /// Regression through the real child runner and its HTTP request bodies.
    /// The first reply deliberately has no usage: preflight must see the system
    /// prompt and selected schema rather than only the persisted conversation.
    #[test]
    fn a_no_usage_child_preflights_system_and_schema_before_resending_its_history() {
        struct SchemaHost;
        impl SubagentToolHost for SchemaHost {
            fn execute(&self, call: &ToolCall) -> ToolResult {
                ToolResult::success(&call.id, "read complete")
            }

            fn definitions_for(&self, names: &[String]) -> Vec<ToolDefinition> {
                assert_eq!(names, &["Read"]);
                vec![ToolDefinition::new(
                    "Read",
                    "D".repeat(200_000),
                    json!({"type":"object"}),
                )]
            }
        }

        let _serial = crate::test_support::process_env_guard();
        let _env = EnvRestore::capture(&[
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
            "DISABLE_COMPACT",
            "DISABLE_AUTO_COMPACT",
        ]);
        // SAFETY: serialized by the process-wide fixture guard.
        unsafe {
            std::env::set_var("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "200000");
            std::env::remove_var("DISABLE_COMPACT");
            std::env::remove_var("DISABLE_AUTO_COMPACT");
        }
        let dir = tempfile::tempdir().unwrap();
        let original_task = "P".repeat(120_000);
        let (base_url, server) = scripted_server(vec![
            json!({"content":[{"type":"tool_use","id":"read-1","name":"Read","input":{}}],"stop_reason":"tool_use"}),
            json!({"content":[{"type":"text","text":"SUMMARY-FROM-FULL-REQUEST-PREFLIGHT"}],"stop_reason":"end_turn"}),
            json!({"content":[{"type":"text","text":"done after preflight"}],"stop_reason":"end_turn"}),
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            Arc::new(SchemaHost),
            dir.path().to_path_buf(),
        );
        let mut child = request(&original_task);
        child.cwd = dir.path().to_path_buf();
        child.system_prompt = "S".repeat(200_000);
        let outcome = runner.run(&child).unwrap();
        assert_eq!(outcome.content[0].text, "done after preflight");
        let captured = server.join().unwrap();
        assert_eq!(captured.len(), 3, "turn, summary, then compacted turn");
        let body = |raw: &str| -> Value {
            serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        let first = body(&captured[0]);
        assert!(first["system"].to_string().contains(&"S".repeat(200_000)));
        assert!(first["tools"][0]["description"].as_str().unwrap().len() >= 200_000);
        assert!(captured[1].contains("Your task is to create a detailed summary"));
        assert!(captured[2].contains("SUMMARY-FROM-FULL-REQUEST-PREFLIGHT"));
        assert!(!captured[2].contains(&original_task));
        assert!(
            captured[2].contains("read-1"),
            "preserve the full last tool round"
        );
        assert!(
            body(&captured[2])["system"]
                .to_string()
                .contains(&"S".repeat(200_000))
        );
    }

    /// Compaction must split at a round boundary, never between a `tool_use`
    /// and the `tool_result` that answers it.
    ///
    /// The previous split forced at least two summarized messages
    /// (`.max(2)`). On a child that had completed one round it summarized the
    /// initial prompt AND the assistant `tool_use`, keeping only the trailing
    /// `tool_result`: the request after compaction was `[summary, tool_result]`
    /// with no matching `tool_use`, which the provider rejects.
    #[test]
    fn child_compaction_split_keeps_tool_use_and_result_together() {
        let assistant = |id: &str, text: &str| RichMessage {
            role: "assistant".into(),
            content: vec![
                ContentBlock::Text(text.into()),
                ContentBlock::ToolUse(ToolCall {
                    id: id.into(),
                    name: "Read".into(),
                    input: json!({"file_path": "x"}),
                }),
            ],
            is_meta: None,
        };
        let results = |id: &str| RichMessage::tool_results([ToolResult::success(id, "recorded")]);
        let assert_paired = |kept: &[RichMessage]| {
            for (index, message) in kept.iter().enumerate() {
                for block in &message.content {
                    let ContentBlock::ToolResult(result) = block else {
                        continue;
                    };
                    let paired = kept[..index].iter().any(|earlier| {
                        earlier.content.iter().any(|block| {
                            matches!(block, ContentBlock::ToolUse(call) if call.id == result.id)
                        })
                    });
                    assert!(
                        paired,
                        "kept tool_result {} has no kept tool_use",
                        result.id
                    );
                }
            }
        };

        // One completed round: only the prompt is summarized.
        let conversation = vec![
            RichMessage::user("task"),
            assistant("toolu_1", "first"),
            results("toolu_1"),
        ];
        let prefix_end =
            crate::compact::rich_compact_prefix_end(&conversation).expect("two rounds");
        assert_eq!(prefix_end, 1, "the last round starts at its assistant turn");
        assert_paired(&conversation[prefix_end..]);

        // Two completed rounds: the newest one survives whole.
        let conversation = vec![
            RichMessage::user("task"),
            assistant("toolu_1", "first"),
            results("toolu_1"),
            assistant("toolu_2", "second"),
            results("toolu_2"),
        ];
        let prefix_end =
            crate::compact::rich_compact_prefix_end(&conversation).expect("two rounds");
        assert_eq!(prefix_end, 3);
        assert_paired(&conversation[prefix_end..]);
        assert!(
            !conversation[prefix_end..].iter().any(|message| {
                message.content.iter().any(|block| {
                    matches!(block, ContentBlock::ToolResult(result) if result.id == "toolu_1")
                })
            }),
            "the summarized round's results must not survive it"
        );

        // A single message has no round to keep.
        assert_eq!(
            crate::compact::rich_compact_prefix_end(&[RichMessage::user("task")]),
            None
        );
    }

    #[test]
    fn child_compact_transcript_keeps_the_task_and_caps_each_tool_result() {
        let mut messages = vec![RichMessage::user("ORIGINAL TASK: fix the parser")];
        for index in 0..100 {
            let id = format!("toolu_{index:03}");
            messages.push(RichMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(crate::tools::ToolCall {
                    id: id.clone(), name: "Read".into(), input: Value::Null,
                })],
                is_meta: None,
            });
            let size = if index == 0 { 500_000 } else { 5_000 };
            messages.push(RichMessage::tool_results([ToolResult::success(
                id, format!("HEAD-{index:03}{}TAIL-{index:03}", "z".repeat(size)),
            )]));
        }
        messages.push(RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::Text("FINAL NOTE: parser fixed".into())],
            is_meta: None,
        });
        let transcript = subagent_conversation_transcript(&messages).unwrap();
        assert!(transcript.contains("ORIGINAL TASK: fix the parser"));
        assert!(transcript.contains("FINAL NOTE: parser fixed"));
        assert!(transcript.contains("TAIL-000"));
        assert!(transcript.contains("\"omitted_utf16\":"));
        assert!(transcript.contains("\"kind\":\"omitted_history\""));
        assert!(transcript.encode_utf16().count() <= crate::compact::COMPACT_TRANSCRIPT_UTF16);
        for line in transcript.split_inclusive('\n') {
            assert!(line.encode_utf16().count() <= crate::compact::COMPACT_RECORD_UTF16);
        }
        for index in 0..100 {
            let count = transcript.matches(&format!("\"id\":\"toolu_{index:03}\"")).count();
            assert!(count == 0 || count == 2, "partial group {index}");
        }
    }

    #[test]
    fn child_compact_projection_refusal_prevents_summary_capture_and_preserves_history() {
        let history = [RichMessage::tool_results([ToolResult::success("orphan", "body")])];
        let before = serde_json::to_value(&history).unwrap();
        let captures = std::cell::Cell::new(0usize);
        let outcome = subagent_conversation_transcript(&history).map(|transcript| {
            captures.set(captures.get() + 1);
            transcript
        });
        assert!(outcome.unwrap_err().downcast_ref::<crate::compact::CompactProjectionError>().is_some());
        assert_eq!(captures.get(), 0);
        assert_eq!(serde_json::to_value(&history).unwrap(), before);
    }

    #[test]
    fn subagent_loop_executes_a_tool_and_returns_the_final_report() {
        let dir = crate::test_support::tempdir();
        let data_dir = dir.path().to_path_buf();
        let (base_url, server) = scripted_server(vec![
            assistant_turn(),
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 20,
                    "output_tokens": 7,
                    "cache_read_input_tokens": 3,
                    "server_tool_use": {"web_search_requests": 1, "web_fetch_requests": 0}
                }
            }),
        ]);

        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let settings = settings_for(base_url, data_dir);
        let runner = SubagentRunnerImpl::new(settings, host.clone(), dir.path().to_path_buf());
        let outcome = runner.run(&request("read x")).unwrap();

        assert_eq!(
            outcome.content,
            vec![SubagentTextBlock {
                text: "done".into()
            }]
        );
        assert_eq!(outcome.total_tool_use_count, 1);
        assert_eq!(outcome.last_assistant_message.as_deref(), Some("done"));
        assert_eq!(outcome.usage.input_tokens, 30);
        assert_eq!(outcome.usage.output_tokens, 12);
        assert_eq!(outcome.usage.cache_read_input_tokens, Some(3));
        assert_eq!(outcome.usage.web_search_requests, 1);

        let calls = host
            .calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "toolu_1");
        assert_eq!(calls[0].name, "Read");
        assert_eq!(calls[0].input["file_path"], "x");
        drop(calls);

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2, "exactly one model call per turn");
        assert!(
            requests[0].contains("Agent threads always have their cwd reset"),
            "the child must receive the cross-agent path discipline notes"
        );
        assert!(
            requests[0].contains("Working directory:"),
            "the child must receive its captured environment"
        );
        assert!(
            requests[0].contains("\"Read\""),
            "first request advertises the resolved tool list"
        );
        assert!(
            requests[1].contains("toolu_1"),
            "second request replays the tool_use"
        );
        assert!(
            requests[1].contains("recorded:hello"),
            "second request replays the tool result"
        );

        let transcript = outcome.transcript_path.clone().expect("transcript path");
        assert!(transcript.exists(), "transcript file must be written");
        let lines = std::fs::read_to_string(&transcript).unwrap();
        let lines: Vec<&str> = lines.lines().collect();
        assert_eq!(
            lines.len(),
            4,
            "user + assistant + tool_result + final assistant"
        );
        assert!(lines[1].contains("\"toolu_1\""));
        assert!(lines[1].contains("\"isSidechain\":true"));
        assert!(lines[2].contains("\"tool_result\""));
        assert!(lines[3].contains("done"));
    }

    /// `runAgent.ts:711-712` + `attachments.ts:917-919`: a definition's
    /// critical reminder is re-sent after every tool batch, wrapped once, and
    /// never rides the first prompt (legacy computes no attachments for it).
    #[test]
    fn a_child_with_a_critical_reminder_resends_it_after_every_tool_batch() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![
            assistant_turn(),
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }),
        ]);
        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host,
            dir.path().to_path_buf(),
        );
        let mut child = request("read x");
        child.critical_system_reminder = Some("CRITICAL: verify only".to_owned());
        runner.run(&child).unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            !requests[0].contains("CRITICAL: verify only"),
            "the first prompt carries no attachment"
        );
        assert_eq!(
            requests[1]
                .matches("<system-reminder>\\nCRITICAL: verify only\\n</system-reminder>")
                .count(),
            1,
            "the tool-result turn carries the wrapped reminder exactly once"
        );
    }

    /// Without a reminder on the definition nothing is added.
    #[test]
    fn a_child_without_a_critical_reminder_sends_none() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![
            assistant_turn(),
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }),
        ]);
        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host,
            dir.path().to_path_buf(),
        );
        runner.run(&request("read x")).unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(!requests[1].contains("CRITICAL"));
    }

    #[test]
    fn subagent_loop_without_tool_calls_finishes_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![json!({
            "content": [{"type": "text", "text": "no tools needed"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 4, "output_tokens": 2}
        })]);

        let host = Arc::new(RecordingHost::new("unused"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host.clone(),
            dir.path().to_path_buf(),
        );
        let outcome = runner.run(&request("say hi")).unwrap();

        assert_eq!(outcome.total_tool_use_count, 0);
        assert_eq!(
            outcome.content,
            vec![SubagentTextBlock {
                text: "no tools needed".into()
            }]
        );
        assert!(host.calls.lock().unwrap().is_empty());
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("say hi"));
        let lines = std::fs::read_to_string(outcome.transcript_path.unwrap()).unwrap();
        assert_eq!(lines.lines().count(), 2, "user + assistant only");
    }

    #[test]
    fn subagent_loop_stops_at_max_turns_and_falls_back_to_the_last_text() {
        let dir = tempfile::tempdir().unwrap();
        // The runner must stop after ONE turn, so the server is scripted with
        // two turns but only the first may be requested.
        let (base_url, server) = scripted_server(vec![
            assistant_turn(),
            json!({
                "content": [{"type": "text", "text": "never requested"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }),
        ]);

        let host = Arc::new(RecordingHost::new("ok"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host.clone(),
            dir.path().to_path_buf(),
        );
        let mut req = request("keep going");
        req.max_turns = Some(1);
        let outcome = runner.run(&req).unwrap();

        assert_eq!(outcome.total_tool_use_count, 1);
        // The final requested turn was pure tool_use, so the report falls back
        // to the most recent assistant text (`finalizeAgentTool`) and then adds
        // the truncation marker so the parent can tell this from a finished run.
        assert_eq!(outcome.content.len(), 2, "{:?}", outcome.content);
        assert_eq!(outcome.content[0].text, "working");
        assert_eq!(
            outcome.content[1].text,
            crate::agents::SUBAGENT_TRUNCATED_MARKER
        );
        assert!(
            outcome_is_truncated(&outcome),
            "the structured helper must agree with the marker block"
        );
        assert_eq!(outcome.last_assistant_message.as_deref(), Some("working"));
        let calls = host.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "the tool from the capped turn still runs");
        drop(calls);

        let requests = server.join().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "max_turns=1 allows exactly one model call"
        );
    }

    /// The tool-call cap is a run BUDGET, not a tool failure.
    ///
    /// Before this fix `monitor.begin_tool_call()?` aborted the whole run the
    /// moment the cap was reached: the assistant turn had already been written
    /// to the transcript with N `tool_use` blocks and only k of them had a
    /// result, and the parent was told the run failed. Now the rest of the batch
    /// is answered with explicit `tool_use_error` results (so the turn stays
    /// paired for a resume) and the report carries the budget marker.
    #[test]
    fn a_tool_call_cap_answers_the_rest_of_the_batch_and_stops_the_run() {
        assert_tool_call_cap_answers_the_rest_of_the_batch(false);
    }

    #[test]
    fn a_parallel_tool_call_cap_answers_the_rest_before_dispatch() {
        assert_tool_call_cap_answers_the_rest_of_the_batch(true);
    }

    fn assert_tool_call_cap_answers_the_rest_of_the_batch(parallel: bool) {
        let dir = tempfile::tempdir().unwrap();
        let two_calls = json!({
            "content": [
                {"type": "text", "text": "working"},
                {"type": "tool_use", "id": "toolu_a", "name": "Read", "input": {"file_path": "x"}},
                {"type": "tool_use", "id": "toolu_b", "name": "Read", "input": {"file_path": "y"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        // A second response is scripted but must never be requested.
        let (base_url, server) = scripted_server(vec![
            two_calls,
            json!({
                "content": [{"type": "text", "text": "never requested"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }),
        ]);

        let mut host = RecordingHost::new("recorded");
        if parallel {
            host = host.with_parallel();
        }
        let host = Arc::new(host);
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host.clone(),
            dir.path().to_path_buf(),
        )
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            max_tool_calls: Some(1),
            max_duration: None,
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let mut req = request("read both");
        req.max_turns = Some(10);
        let outcome = runner.run(&req).expect("a budget stop is not a failed run");

        // One call ran; the second is answered, not executed.
        let calls = host.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "only the in-budget call may execute");
        assert_eq!(calls[0].id, "toolu_a");
        drop(calls);

        // The report says it was cut off, and says which cap did it.
        assert!(outcome_is_truncated(&outcome), "{:?}", outcome.content);
        assert_eq!(outcome.content[0].text, "working");
        assert_eq!(
            outcome.content[1].text,
            crate::agents::SUBAGENT_BUDGET_MARKER
        );
        // The model's two `tool_use` blocks were both accounted for.
        assert_eq!(outcome.total_tool_use_count, 2);

        let transcript = std::fs::read_to_string(outcome.transcript_path.unwrap()).unwrap();
        let result_line = transcript
            .lines()
            .find(|line| line.contains("\"tool_result\""))
            .expect("the batch's results must be persisted");
        assert_eq!(
            result_line.matches("\"tool_result\"").count(),
            2,
            "one result per tool_use: {result_line}"
        );
        assert!(result_line.contains("toolu_a"), "{result_line}");
        assert!(result_line.contains("toolu_b"), "{result_line}");
        assert!(result_line.contains("tool-call budget"), "{result_line}");

        let requests = server.join().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "the loop must not request another turn after a budget stop"
        );
    }

    #[test]
    fn parallel_tool_budget_accounts_for_calls_completed_in_earlier_turns() {
        let dir = tempfile::tempdir().unwrap();
        let tool_turn = |first: &str, second: &str| {
            json!({"content":[
                {"type":"text","text":"working"},
                {"type":"tool_use","id":first,"name":"Read","input":{"file_path":"x"}},
                {"type":"tool_use","id":second,"name":"Read","input":{"file_path":"y"}}
            ],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5}})
        };
        let (base_url, server) = scripted_server(vec![
            tool_turn("read-a", "read-b"),
            tool_turn("read-c", "read-d"),
            json!({"content":[{"type":"text","text":"never requested"}],"stop_reason":"end_turn"}),
        ]);
        let host = Arc::new(RecordingHost::new("read result").with_parallel());
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host.clone(),
            dir.path().to_path_buf(),
        )
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            max_tool_calls: Some(3),
            max_duration: None,
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let outcome = runner.run(&request("read four files")).unwrap();
        assert!(outcome_is_truncated(&outcome), "{:?}", outcome.content);
        let calls = host.calls.lock().unwrap();
        let ids: BTreeSet<_> = calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, BTreeSet::from(["read-a", "read-b", "read-c"]));
        assert_eq!(calls.len(), 3);
        drop(calls);
        let transcript = std::fs::read_to_string(outcome.transcript_path.unwrap()).unwrap();
        let results: Vec<_> = transcript
            .lines()
            .filter(|line| line.contains("\"tool_result\""))
            .collect();
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|line| line.matches("\"tool_result\"").count() == 2)
        );
        assert!(results[1].contains("read-d"));
        assert!(results[1].contains("tool-call budget"));
        assert_eq!(server.join().unwrap().len(), 2);
    }

    /// A fresh child runs legacy's `query()` too, so an oversized tool result
    /// must be replaced with the persisted preview on the wire while the
    /// transcript keeps the original bytes. Before the budget was wired into
    /// the child loop, the full result was replayed on every turn.
    #[test]
    fn a_fresh_child_budgets_oversized_tool_outputs_on_the_wire_only() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(50_000);
        let tool_turn = json!({
            "content": [
                {"type": "text", "text": "working"},
                {"type": "tool_use", "id": "toolu_big", "name": "Bash",
                 "input": {"command": "big"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        // Give the persist + rebuild between the two requests a wider window
        // than the 2 s default: it writes a 50 KB file before reconnecting.
        let (base_url, server) = scripted_server_with_status_and_window(
            vec![
                (200, tool_turn),
                (
                    200,
                    json!({
                        "content": [{"type": "text", "text": "done"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 1, "output_tokens": 1}
                    }),
                ),
            ],
            Duration::from_secs(5),
        );

        let budget = ResumeBudget {
            limit: 1024,
            skip_tool_names: BTreeSet::new(),
            tool_results_dir: Some(dir.path().join("tool-results")),
        };
        let host = Arc::new(RecordingHost::new(&big).with_tool_result_budget(budget));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host,
            dir.path().to_path_buf(),
        );
        let mut req = request("run it");
        req.tools = vec!["Bash".to_owned()];
        let outcome = runner.run(&req).unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2, "one tool turn plus the final answer");
        assert!(
            requests[1].contains(crate::mcp::PERSISTED_OUTPUT_TAG),
            "the replayed result must be the persisted preview"
        );
        assert!(
            !requests[1].contains(big.as_str()),
            "the full oversized result must not be resent on the wire"
        );
        assert_eq!(outcome.total_tool_use_count, 1);

        let transcript = std::fs::read_to_string(outcome.transcript_path.unwrap()).unwrap();
        assert!(
            transcript.contains(big.as_str()),
            "the transcript must keep the original tool result bytes"
        );
    }

    /// Cancellation and timeout are one typed classification now. Typed causes
    /// win over the legacy strings, and both the runner's own abort type and
    /// the provider-layer types a cancelled request carries resolve correctly.
    #[test]
    fn subagent_aborts_classify_through_typed_errors() {
        use crate::api::{
            ProviderCancelled, ProviderErrorKind, RetryableErrorKind, StreamIdleTimeout,
        };

        assert_eq!(
            classify_subagent_abort(&anyhow::Error::new(ProviderCancelled)),
            ProviderErrorKind::Cancelled
        );
        assert_eq!(
            classify_subagent_abort(&anyhow::Error::new(SubagentAbort::cancelled())),
            ProviderErrorKind::Cancelled
        );
        assert_eq!(
            classify_subagent_abort(&anyhow::Error::new(SubagentAbort::timed_out())),
            ProviderErrorKind::Retryable(RetryableErrorKind::Transport)
        );
        assert_eq!(
            classify_subagent_abort(&anyhow::Error::new(StreamIdleTimeout)),
            ProviderErrorKind::Retryable(RetryableErrorKind::Transport)
        );
        // Legacy spellings still classify for errors built outside this lane.
        assert_eq!(
            classify_subagent_abort(&anyhow::anyhow!("subagent run cancelled")),
            ProviderErrorKind::Cancelled
        );
        assert_eq!(
            classify_subagent_abort(&anyhow::anyhow!("tool execution timed out after 5s")),
            ProviderErrorKind::Retryable(RetryableErrorKind::Transport)
        );
    }

    #[test]
    fn a_pre_cancelled_child_fails_with_a_typed_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let runner = SubagentRunnerImpl::new(
            settings_for("http://127.0.0.1:9".to_owned(), dir.path().to_path_buf()),
            Arc::new(RecordingHost::new("unused")),
            dir.path().to_path_buf(),
        );
        let cancel = CancellationToken::new();
        cancel.cancel();

        let error = runner
            .run_with_cancel(&request("must not run"), &cancel)
            .expect_err("a pre-cancelled child must not reach the provider");

        assert_eq!(
            classify_subagent_abort(&error),
            crate::api::ProviderErrorKind::Cancelled
        );
        assert!(error.to_string().contains("cancelled"), "{error:#}");
    }

    #[test]
    fn zero_max_turns_is_rejected_before_the_provider_is_called() {
        let dir = tempfile::tempdir().unwrap();
        let runner = SubagentRunnerImpl::new(
            settings_for("http://127.0.0.1:9".to_owned(), dir.path().to_path_buf()),
            Arc::new(RecordingHost::new("unused")),
            dir.path().to_path_buf(),
        );
        let mut req = request("must not run");
        req.max_turns = Some(0);

        let error = runner
            .run(&req)
            .expect_err("max_turns=0 must be rejected before building or calling the client");

        assert!(
            error
                .to_string()
                .contains("subagent max_turns must be greater than zero"),
            "{error:#}"
        );
    }

    #[test]
    fn zero_default_max_turns_is_rejected_too() {
        let dir = tempfile::tempdir().unwrap();
        let runner = SubagentRunnerImpl::new(
            settings_for("http://127.0.0.1:9".to_owned(), dir.path().to_path_buf()),
            Arc::new(RecordingHost::new("unused")),
            dir.path().to_path_buf(),
        )
        .with_default_max_turns(Some(0));

        let error = runner
            .run(&request("must not run"))
            .expect_err("a zero default must not silently become a one-turn run");

        assert!(
            error
                .to_string()
                .contains("subagent max_turns must be greater than zero"),
            "{error:#}"
        );
    }

    /// A definition's `maxTurns` may be larger than the resource cap the runner
    /// was installed with. The loop must resolve to the tighter bound and end
    /// with the truncation marker; letting the request win made turn `cap + 1`
    /// reach `begin_turn`, which fails the whole run as a limit error and
    /// discards the report.
    #[test]
    fn a_request_cannot_widen_the_installed_resource_turn_cap() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![
            assistant_turn(),
            json!({
                "content": [
                    {"type": "text", "text": "still working"},
                    {"type": "tool_use", "id": "toolu_2", "name": "Read", "input": {"file_path": "y"}}
                ],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
            json!({
                "content": [{"type": "text", "text": "never requested"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }),
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            Arc::new(RecordingHost::new("ok")),
            dir.path().to_path_buf(),
        )
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            max_turns: Some(2),
            ..crate::agent_execution::ResourceLimits::default()
        })
        // A later fallback assignment must not widen the monitor's hard cap.
        .with_default_max_turns(Some(10));
        let mut req = request("keep going");
        req.max_turns = Some(10);

        let outcome = runner.run(&req).expect(
            "the installed cap must stop the run with a truncation marker, not a limit error",
        );
        assert!(outcome_is_truncated(&outcome));
        assert_eq!(
            outcome.content.last().unwrap().text,
            crate::agents::SUBAGENT_TRUNCATED_MARKER
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2, "the request may not widen the cap to 10");
    }

    /// A subagent runs legacy's `query()` too, so an output-token cut must be
    /// resumed there, not reported as a failure. Before this the child loop
    /// bailed with `subagent provider turn failed: max_tokens` on the same
    /// reply the parent recovers from.
    #[test]
    fn subagent_resumes_an_output_limit_cut_like_the_parent_loop() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![
            // Cut mid-answer: text but `max_tokens`, no tool_use.
            json!({
                "content": [{"type": "text", "text": "cut part and "}],
                "stop_reason": "max_tokens",
                "usage": {"input_tokens": 7, "output_tokens": 64}
            }),
            json!({
                "content": [{"type":"text","text":"the rest"},{"type":"tool_use","id":"child-read","name":"Read","input":{"file_path":"x"}}],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 8, "output_tokens": 9}
            }),
            json!({
                "content": [{"type": "text", "text": "."}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 8, "output_tokens": 9}
            }),
        ]);
        let host = Arc::new(RecordingHost::new("ok"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host.clone(),
            dir.path().to_path_buf(),
        );
        let outcome = runner.run(&request("write a lot")).unwrap();
        assert_eq!(
            outcome.content,
            vec![SubagentTextBlock {
                text: "cut part and the rest.".into()
            }]
        );
        assert_eq!(
            outcome.last_assistant_message.as_deref(),
            Some("cut part and the rest.")
        );
        assert_eq!(outcome.total_tool_use_count, 1);
        assert_eq!(host.calls.lock().unwrap()[0].id, "child-read");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3, "resume, then the tool's result");
        // The resume request carries the cut answer plus legacy's meta message.
        assert!(requests[1].contains("cut part"), "the cut text replays");
        assert!(
            requests[1].contains("Output token limit hit. Resume directly"),
            "legacy's resume instruction is in the second request"
        );
        assert!(requests[2].contains("cut part and the rest"));
        assert!(requests[2].contains("child-read"));
        assert!(!requests[2].contains("Output token limit hit"));
    }

    #[test]
    fn a_reasoning_only_output_cut_continues_with_tools_instead_of_forcing_an_answer() {
        let dir = crate::test_support::tempdir();
        let (base_url, server) = scripted_server(vec![
            json!({
                "content": [{"type": "thinking", "thinking": "still working", "signature": ""}],
                "stop_reason": "max_tokens",
                "usage": {"input_tokens": 7, "output_tokens": 64}
            }),
            json!({
                "content": [{"type": "text", "text": "finished"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 9, "output_tokens": 2}
            }),
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            Arc::new(RecordingHost::new("unused")),
            dir.path().to_path_buf(),
        );
        let outcome = runner.run(&request("finish the task")).unwrap();
        assert_eq!(outcome.content[0].text, "finished");

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2, "the cut turn is resumed once");
        assert!(
            requests[1].contains("Output token limit hit. Resume directly"),
            "the continuation instruction must be the output-limit one:\n{}",
            requests[1]
        );
        assert!(
            !requests[1].contains("Please give the user your final answer now"),
            "a cut is not a reasoning-only final-answer recovery:\n{}",
            requests[1]
        );
        assert!(
            requests[1].contains("\"Read\""),
            "the continuation must keep the task's tools:\n{}",
            requests[1]
        );
    }

    #[test]
    fn subagent_recovers_a_thought_only_chat_turn_and_accounts_for_both_requests() {
        let dir = tempfile::tempdir().unwrap();
        let (url, server) = scripted_server(vec![
            json!({
                "choices":[{"message":{"content":null,"reasoning_content":"private calculation"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":7,"completion_tokens":12}
            }),
            json!({
                "choices":[{"message":{"content":"finished"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":18,"completion_tokens":2}
            }),
        ]);
        let mut settings = settings_for(url, dir.path().to_path_buf());
        settings.api_format = ApiFormat::Openai;
        let host = Arc::new(RecordingHost::new("unexpected tool"));
        let runner = SubagentRunnerImpl::new(settings, host.clone(), dir.path().to_path_buf())
            .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
                max_turns: Some(1),
                // Each response is within its own bound; their totals exceed it.
                max_input_tokens: Some(20),
                max_output_tokens: Some(12),
                max_memory_mb: None,
                ..crate::agent_execution::ResourceLimits::default()
            });
        let mut req = request("return your result");
        req.max_turns = Some(1);
        let outcome = runner.run(&req).unwrap();
        assert_eq!(
            outcome.content,
            vec![SubagentTextBlock {
                text: "finished".into()
            }]
        );
        assert_eq!(outcome.last_assistant_message.as_deref(), Some("finished"));
        assert_eq!(outcome.usage.input_tokens, 25);
        assert_eq!(outcome.usage.output_tokens, 14);
        assert_eq!(outcome.total_tool_use_count, 0);
        assert!(host.calls.lock().unwrap().is_empty());
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("give the user your final answer"));
        assert!(!requests[1].contains("private calculation"));
        let report = runner.agent_diagnostics_text(&req.agent_id).unwrap();
        assert!(report.contains("Requests: 2"), "{report}");
        assert!(report.contains("Turns: 1 (100.0% success)"), "{report}");
        assert!(report.contains("Tokens: 39 (25in/14out)"), "{report}");
    }

    #[test]
    fn subagent_anthropic_native_only_recovery_preserves_boundaries_through_tool_and_transcript_resume() {
        const FIRST_TEXT: &str = "child-native-recovery-before-read";
        const FIRST_SIGNATURE: &str = "sig-child-native-recovery-a";
        const REDACTED: &str = "opaque-child-native-recovery-a";
        const SECOND_TEXT: &str = "child-native-recovery-read-now";
        const SECOND_SIGNATURE: &str = "sig-child-native-recovery-b";
        const CALL_ID: &str = "child-native-recovery-read";
        const MARKER: &str = "actual-child-recovery-file-bytes";
        const FINAL: &str = "child recovery finished";
        const RECOVERY: &str = "Continue the user's task. If you need an available tool to do the work, call it now. Otherwise, give the user your final answer.";

        fn assert_boundaries(messages: &[Value], with_tool: bool) {
            let first = messages.iter().position(|message| {
                message["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|block| block["signature"] == FIRST_SIGNATURE)
                })
            }).expect("the complete native-only response A must remain present");
            assert_eq!(messages[first]["role"], "assistant");
            assert_eq!(messages[first]["content"], json!([
                {"type":"thinking","thinking":FIRST_TEXT,"signature":FIRST_SIGNATURE},
                {"type":"redacted_thinking","data":REDACTED},
            ]), "A keeps its exact block sequence and native credentials");
            assert_eq!(messages[first + 1]["role"], "user");
            assert_eq!(messages[first + 1]["content"][0]["type"], "text");
            assert_eq!(messages[first + 1]["content"][0]["text"], RECOVERY);
            let blocks: Vec<_> = messages.iter().flat_map(|message| {
                message["content"].as_array().into_iter().flatten()
            }).collect();
            assert_eq!(blocks.iter().filter(|block| block["signature"] == FIRST_SIGNATURE).count(), 1);
            assert_eq!(blocks.iter().filter(|block| block["data"] == REDACTED).count(), 1);
            assert_eq!(blocks.iter().filter(|block| block["text"] == RECOVERY).count(), 1);
            if with_tool {
                let second = first + 2;
                assert_eq!(messages[second]["role"], "assistant");
                assert_eq!(messages[second]["content"], json!([
                    {"type":"thinking","thinking":SECOND_TEXT,"signature":SECOND_SIGNATURE},
                    {"type":"tool_use","id":CALL_ID,"name":"Read","input":{"file_path":"note.txt"}},
                ]), "B retains its own signed response boundary");
                assert_eq!(messages[second + 1]["role"], "user");
                assert_eq!(blocks.iter().filter(|block| block["signature"] == SECOND_SIGNATURE).count(), 1);
                assert_eq!(blocks.iter().filter(|block| block["type"] == "tool_use" && block["id"] == CALL_ID).count(), 1);
                let results: Vec<_> = blocks.iter().filter(|block| {
                    block["type"] == "tool_result" && block["tool_use_id"] == CALL_ID
                }).collect();
                assert_eq!(results.len(), 1, "one receipt for the dispatched Read");
                assert_eq!(results[0]["content"], MARKER);
                assert_ne!(results[0]["is_error"], true);
            } else {
                assert_eq!(blocks.iter().filter(|block| block["signature"] == SECOND_SIGNATURE).count(), 0);
                assert_eq!(blocks.iter().filter(|block| block["type"] == "tool_result").count(), 0);
            }
        }

        // The host seam reads independently created bytes and records actual
        // dispatches. This exercises the child loop, rather than the file-tool
        // implementation, which has separate end-to-end coverage.
        struct ReadHost {
            root: PathBuf,
            calls: StdMutex<Vec<ToolCall>>,
        }
        impl SubagentToolHost for ReadHost {
            fn execute(&self, call: &ToolCall) -> ToolResult {
                assert_eq!(call.name, "Read");
                assert_eq!(call.input, json!({"file_path":"note.txt"}));
                self.calls.lock().unwrap().push(call.clone());
                let bytes = std::fs::read_to_string(self.root.join("note.txt")).unwrap();
                ToolResult::success(&call.id, bytes)
            }
        }

        let dir = crate::test_support::tempdir();
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("note.txt"), MARKER).unwrap();
        let (url, server) = scripted_server(vec![
            json!({"content":[
                {"type":"thinking","thinking":FIRST_TEXT,"signature":FIRST_SIGNATURE},
                {"type":"redacted_thinking","data":REDACTED},
            ],"stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":12}}),
            json!({"content":[
                {"type":"thinking","thinking":SECOND_TEXT,"signature":SECOND_SIGNATURE},
                {"type":"tool_use","id":CALL_ID,"name":"Read","input":{"file_path":"note.txt"}},
            ],"stop_reason":"tool_use","usage":{"input_tokens":18,"output_tokens":5}}),
            json!({"content":[{"type":"text","text":FINAL}],
                "stop_reason":"end_turn","usage":{"input_tokens":24,"output_tokens":3}}),
        ]);
        let host = Arc::new(ReadHost { root: cwd.clone(), calls: StdMutex::new(Vec::new()) });
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().join("data")), host.clone(), dir.path().join("data"),
        ).with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let mut req = request("read note.txt then report");
        req.cwd = cwd;
        req.agent_id = "agent-native-recovery-fixture".into();
        let outcome = runner.run(&req).expect("the native-only recovery completes");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3, "one recovery, one tool batch, one final response");
        let request_body = |raw: &str| -> Value {
            serde_json::from_str(raw.split_once("\r\n\r\n").expect("HTTP body").1).unwrap()
        };
        assert_boundaries(request_body(&requests[1])["messages"].as_array().unwrap(), false);
        assert_boundaries(request_body(&requests[2])["messages"].as_array().unwrap(), true);
        let calls = host.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "the Read is dispatched once");
        assert_eq!(calls[0].id, CALL_ID);
        drop(calls);
        assert_eq!(outcome.total_tool_use_count, 1);
        assert_eq!(outcome.content, vec![SubagentTextBlock { text: FINAL.into() }]);
        assert_eq!(outcome.last_assistant_message.as_deref(), Some(FINAL));

        let path = agent_transcript_path_for(&runner.native_root(), &req.cwd, &req.agent_id);
        let disk = std::fs::read_to_string(&path).expect("the child transcript is on disk");
        let lines: Vec<Value> = disk.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let turns: Vec<Value> = lines.iter().filter_map(|line| {
            (matches!(line["type"].as_str(), Some("assistant" | "user")))
                .then(|| line["message"].clone())
        }).collect();
        assert_boundaries(&turns, true);
        let recovery = lines.iter().find(|line| {
            line["message"]["content"][0]["text"] == RECOVERY
        }).expect("the recovery boundary is persisted");
        assert_eq!(recovery["isMeta"], true, "the synthetic instruction remains private meta history");
        let resumed = load_resumed_agent(&path, &req.agent_id).expect("the child transcript resumes");
        let resumed_messages: Vec<Value> = resumed.messages.iter().map(|message| {
            json!({"role":message.role,"content":message.content.iter().map(content_block_json).collect::<Vec<_>>()})
        }).collect();
        assert_boundaries(&resumed_messages, true);
        assert!(resumed.messages.iter().any(|message| message.is_meta == Some(true)
            && matches!(message.content.as_slice(), [ContentBlock::Text(text)] if text == RECOVERY)));
        assert_eq!(host.calls.lock().unwrap().len(), 1, "transcript reload cannot rerun a Read");
    }

    #[test]
    fn child_recovery_request_followed_by_a_tool_spends_the_one_logical_turn() {
        let dir = crate::test_support::tempdir();
        let (url, server) = scripted_server(vec![
            json!({"content":[{"type":"thinking","thinking":"private","signature":""}],
                "stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":12}}),
            assistant_turn(),
            json!({"content":[{"type":"text","text":"must never be requested"}],"stop_reason":"end_turn"}),
        ]);
        let host = Arc::new(RecordingHost::new("receipt"));
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().into()),
            host.clone(),
            dir.path().into(),
        )
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            max_turns: Some(1),
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let mut req = request("read the file then report");
        req.max_turns = Some(10);
        let outcome = runner.run(&req).expect("recovery may reach the tool batch");
        assert!(outcome_is_truncated(&outcome));
        assert_eq!(outcome.total_tool_use_count, 1);
        assert_eq!(host.calls.lock().unwrap().len(), 1);
        assert_eq!(host.calls.lock().unwrap()[0].id, "toolu_1");
        assert_eq!(outcome.usage.input_tokens, 17);
        assert_eq!(outcome.usage.output_tokens, 17);
        let requests = server.join().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "a recovered tool batch cannot obtain a second logical turn"
        );
        assert!(requests[1].contains("give the user your final answer"));
        let report = runner.agent_diagnostics_text(&req.agent_id).unwrap();
        assert!(report.contains("Requests: 2"), "{report}");
        assert!(report.contains("Turns: 1 (100.0% success)"), "{report}");
    }

    #[test]
    fn child_recovery_request_with_a_second_reasoning_only_reply_is_bounded_and_billed() {
        let dir = crate::test_support::tempdir();
        let hidden = |input, output| {
            json!({
                "content":[{"type":"thinking","thinking":"private","signature":""}],
                "stop_reason":"end_turn","usage":{"input_tokens":input,"output_tokens":output}
            })
        };
        let (url, server) = scripted_server(vec![hidden(7, 12), hidden(18, 2), hidden(99, 99)]);
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().into()),
            Arc::new(RecordingHost::new("unused")),
            dir.path().into(),
        )
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            max_turns: Some(1),
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let req = request("return the result");
        let error = runner
            .run(&req)
            .expect_err("there is only one final-answer follow-up");
        assert!(
            error
                .to_string()
                .contains("returned no final answer after a follow-up request"),
            "{error:#}"
        );
        assert_eq!(server.join().unwrap().len(), 2);
        let report = runner.agent_diagnostics_text(&req.agent_id).unwrap();
        assert!(report.contains("Requests: 2"), "{report}");
        assert!(report.contains("Turns: 1 (0.0% success)"), "{report}");
        assert!(report.contains("Tokens: 39 (25in/14out)"), "{report}");
    }

    #[test]
    fn child_output_recovery_request_is_billed_with_the_same_one_turn_cap() {
        let dir = crate::test_support::tempdir();
        let (url, server) = scripted_server(vec![
            json!({"content":[{"type":"text","text":"first "}],"stop_reason":"max_tokens",
                "usage":{"input_tokens":7,"output_tokens":64}}),
            json!({"content":[{"type":"text","text":"last"}],"stop_reason":"end_turn",
                "usage":{"input_tokens":8,"output_tokens":2}}),
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().into()),
            Arc::new(RecordingHost::new("unused")),
            dir.path().into(),
        )
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            max_turns: Some(1),
            max_input_tokens: Some(8),
            max_output_tokens: Some(64),
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let req = request("complete the answer");
        let outcome = runner.run(&req).unwrap();
        assert_eq!(
            outcome.last_assistant_message.as_deref(),
            Some("first last")
        );
        assert_eq!(outcome.usage.input_tokens, 15);
        assert_eq!(outcome.usage.output_tokens, 66);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("Output token limit hit. Resume directly"));
        let report = runner.agent_diagnostics_text(&req.agent_id).unwrap();
        assert!(report.contains("Requests: 2"), "{report}");
        assert!(report.contains("Turns: 1 (100.0% success)"), "{report}");
        assert!(report.contains("Tokens: 81 (15in/66out)"), "{report}");
    }

    #[test]
    fn child_output_recovery_request_cannot_bypass_the_three_resume_bound() {
        let dir = crate::test_support::tempdir();
        let cut = json!({"content":[{"type":"text","text":"chunk"}],"stop_reason":"max_tokens",
            "usage":{"input_tokens":1,"output_tokens":1}});
        let (url, server) = scripted_server(vec![cut; 5]);
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().into()),
            Arc::new(RecordingHost::new("unused")),
            dir.path().into(),
        )
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            max_turns: Some(1),
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let req = request("never finishes");
        let error = runner
            .run(&req)
            .expect_err("the fourth cut exhausts recovery");
        assert!(
            error
                .to_string()
                .contains("Claude's response exceeded the 64 output token maximum"),
            "{error:#}"
        );
        assert_eq!(
            server.join().unwrap().len(),
            4,
            "initial request plus three resumes"
        );
        let report = runner.agent_diagnostics_text(&req.agent_id).unwrap();
        assert!(report.contains("Requests: 4"), "{report}");
        assert!(report.contains("Turns: 1 (0.0% success)"), "{report}");
        assert!(report.contains("Tokens: 8 (4in/4out)"), "{report}");
    }

    #[test]
    fn child_recovery_request_enforces_both_token_bounds_on_both_recovery_paths() {
        for stop in ["end_turn", "max_tokens"] {
            for input_bound in [true, false] {
                let dir = crate::test_support::tempdir();
                let (url, server) = scripted_server(vec![
                    json!({"content":[{"type":"thinking","thinking":"private","signature":""}],
                        "stop_reason":stop,"usage":{"input_tokens":9,"output_tokens":7}}),
                    json!({"content":[{"type":"text","text":"must never be requested"}],"stop_reason":"end_turn"}),
                ]);
                let runner = SubagentRunnerImpl::new(
                    settings_for(url, dir.path().into()),
                    Arc::new(RecordingHost::new("unused")),
                    dir.path().into(),
                )
                .with_agent_resource_limits(
                    crate::agent_execution::ResourceLimits {
                        max_turns: Some(1),
                        max_memory_mb: None,
                        max_input_tokens: input_bound.then_some(8),
                        max_output_tokens: (!input_bound).then_some(6),
                        ..crate::agent_execution::ResourceLimits::default()
                    },
                );
                let req = request("complete the answer");
                let error = runner
                    .run(&req)
                    .expect_err("the first paid response exceeds a per-request cap");
                let limit =
                    crate::agent_execution::limit_exceeded(&error).expect("typed token limit");
                assert!(
                    matches!(
                        (input_bound, limit.limit()),
                        (
                            true,
                            crate::agent_execution::ResourceLimitExceeded::MaxInputTokens {
                                limit: 8,
                                used: 9
                            }
                        ) | (
                            false,
                            crate::agent_execution::ResourceLimitExceeded::MaxOutputTokens {
                                limit: 6,
                                used: 7
                            }
                        )
                    ),
                    "{error:#}"
                );
                assert_eq!(
                    server.join().unwrap().len(),
                    1,
                    "no recovery request after a token breach"
                );
                let report = runner.agent_diagnostics_text(&req.agent_id).unwrap();
                assert!(report.contains("Requests: 1"), "{report}");
                assert!(report.contains("Tokens: 16 (9in/7out)"), "{report}");
            }
        }
    }

    #[test]
    fn child_output_recovery_request_with_real_tools_is_a_logical_turn() {
        let dir = crate::test_support::tempdir();
        let mut cut = assistant_turn();
        cut["stop_reason"] = json!("max_tokens");
        let (url, server) = scripted_server(vec![
            cut,
            json!({"content":[{"type":"text","text":"must never be requested"}],"stop_reason":"end_turn"}),
        ]);
        let host = Arc::new(RecordingHost::new("receipt"));
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().into()),
            host.clone(),
            dir.path().into(),
        )
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            max_turns: Some(1),
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let req = request("read the file");
        let outcome = runner.run(&req).unwrap();
        assert!(outcome_is_truncated(&outcome));
        assert_eq!(outcome.total_tool_use_count, 1);
        assert_eq!(host.calls.lock().unwrap().len(), 1);
        assert_eq!(
            server.join().unwrap().len(),
            1,
            "a valid batch is not a free continuation"
        );
        let report = runner.agent_diagnostics_text(&req.agent_id).unwrap();
        assert!(report.contains("Requests: 1"), "{report}");
        assert!(report.contains("Turns: 1 (100.0% success)"), "{report}");
    }

    #[test]
    fn child_recovery_request_mixing_reasoning_and_output_cuts_does_not_reset_either_bound() {
        let dir = crate::test_support::tempdir();
        let hidden = json!({"content":[{"type":"thinking","thinking":"private","signature":""}],
            "stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}});
        let cut = json!({"content":[{"type":"text","text":"chunk"}],
            "stop_reason":"max_tokens","usage":{"input_tokens":1,"output_tokens":1}});
        let (url, server) = scripted_server(vec![
            hidden.clone(),
            cut.clone(),
            cut.clone(),
            cut,
            hidden.clone(),
            hidden,
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().into()),
            Arc::new(RecordingHost::new("unused")),
            dir.path().into(),
        )
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits {
            max_turns: Some(1),
            max_memory_mb: None,
            ..crate::agent_execution::ResourceLimits::default()
        });
        let req = request("return the result");
        let error = runner
            .run(&req)
            .expect_err("cuts cannot replenish a used final-answer follow-up");
        assert!(
            error
                .to_string()
                .contains("returned no final answer after a follow-up request"),
            "{error:#}"
        );
        assert_eq!(
            server.join().unwrap().len(),
            5,
            "one final-answer recovery and three output resumes, no sixth request"
        );
        let report = runner.agent_diagnostics_text(&req.agent_id).unwrap();
        assert!(report.contains("Requests: 5"), "{report}");
        assert!(report.contains("Turns: 1 (0.0% success)"), "{report}");
        assert!(report.contains("Tokens: 10 (5in/5out)"), "{report}");
    }

    #[test]
    fn subagent_chat_cutoff_never_dispatches_a_partial_batch() {
        let dir = tempfile::tempdir().unwrap();
        let (url, server) = scripted_server(vec![
            json!({"choices":[{"message":{"tool_calls":[
                {"id":"child-first","type":"function","function":{"name":"Read","arguments":"{\"file_path\":\"x\"}"}},
                {"id":"child-cut","type":"function","function":{"name":"Read","arguments":"{\"file_path\":\""}}
            ]},"finish_reason":"length"}]}),
            json!({"choices":[{"message":{"content":"finished"},"finish_reason":"stop"}]}),
        ]);
        let mut settings = settings_for(url, dir.path().to_path_buf());
        settings.api_format = ApiFormat::Openai;
        let host = Arc::new(RecordingHost::new("unexpected tool"));
        let runner = SubagentRunnerImpl::new(settings, host.clone(), dir.path().to_path_buf());
        let mut req = request("check two files");
        req.max_turns = Some(1);
        let outcome = runner.run(&req).unwrap();
        assert_eq!(outcome.last_assistant_message.as_deref(), Some("finished"));
        assert_eq!(outcome.total_tool_use_count, 0);
        assert!(host.calls.lock().unwrap().is_empty());
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("No tools from that batch ran"));
        assert!(!requests[1].contains("child-first") && !requests[1].contains("child-cut"));
    }

    /// Exhausting the three resumes surfaces legacy's withheld error, and the
    /// run still fails — the recovery is bounded, not an infinite loop.
    #[test]
    fn subagent_output_limit_recovery_is_bounded_and_reports_the_legacy_error() {
        let dir = tempfile::tempdir().unwrap();
        let cut = json!({
            "content": [{"type": "text", "text": "chunk"}],
            "stop_reason": "max_tokens",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        });
        let (base_url, server) = scripted_server(vec![
            cut.clone(),
            cut.clone(),
            cut.clone(),
            cut.clone(),
            cut,
        ]);
        let host = Arc::new(RecordingHost::new("ok"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host.clone(),
            dir.path().to_path_buf(),
        );
        let error = runner
            .run(&request("never finishes"))
            .expect_err("a fourth cut must fail");
        assert!(
            error
                .to_string()
                .contains("Claude's response exceeded the 64 output token maximum"),
            "{error:#}"
        );
        // settings_for pins max_tokens: Some(64), so the error names 64.
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4, "one request plus exactly three resumes");
    }

    #[test]
    fn denied_calls_never_reach_the_host_and_are_reported_to_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![
            assistant_turn(),
            json!({
                "content": [{"type": "text", "text": "understood"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 9, "output_tokens": 3}
            }),
        ]);

        let mut host = RecordingHost::new("should not run");
        host.permission = PermissionDecision::Deny;
        let host = Arc::new(host);
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host.clone(),
            dir.path().to_path_buf(),
        );
        let outcome = runner.run(&request("read x")).unwrap();

        assert!(
            host.calls.lock().unwrap().is_empty(),
            "a denied call must not execute"
        );
        assert_eq!(
            outcome.content,
            vec![SubagentTextBlock {
                text: "understood".into()
            }]
        );
        assert_eq!(
            outcome.total_tool_use_count, 1,
            "the model's tool_use is still counted"
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1].contains("Permission to use Read has been denied.")
                && requests[1].contains("toolu_1"),
            "the refusal is replayed as the tool_result; got: {}",
            requests[1]
        );
    }

    #[test]
    fn neutral_model_tier_resolves_only_in_the_current_profile_and_keeps_ids_literal() {
        let active = settings_for("http://127.0.0.1:1".into(), PathBuf::new());
        let profile = json!({"id":"one", "api_format":"anthropic", "base_url":active.base_url});
        let mut config = json!({"providers":[profile], "modelSelection":{
            "fast":{"providerId":"one","model":"Org/Fast:V2"},
            "balance":"Org/Balance:V2",
            "quality":{"providerId":"elsewhere","model":"private-deployment"}
        }});
        let routes = AgentModelRoutes::from_settings(&config, &active);
        assert_eq!(
            routes.resolve_tier(ModelTier::Fast, "main").unwrap(),
            "Org/Fast:V2"
        );
        assert_eq!(
            routes.resolve_tier(ModelTier::Balance, "main").unwrap(),
            "Org/Balance:V2"
        );
        assert!(routes.resolve_tier(ModelTier::Quality, "main").is_err());
        assert_eq!(
            routes
                .resolve(Some("fast"), "main", ProviderKind::OpenAiChat, false)
                .unwrap(),
            "fast",
            "a model value is an opaque id; capability selection uses model_tier"
        );
        config["providers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"two", "api_format":"anthropic", "base_url":active.base_url}));
        let ambiguous = AgentModelRoutes::from_settings(&config, &active);
        assert!(ambiguous.resolve_tier(ModelTier::Fast, "main").is_err());
        for invalid in [
            json!({"providerId":7,"model":"x"}),
            json!({"id":"wrong"}),
            json!("a b"),
        ] {
            config["modelSelection"]["fast"] = invalid;
            assert!(
                AgentModelRoutes::from_settings(&config, &active)
                    .resolve_tier(ModelTier::Fast, "main")
                    .is_err()
            );
        }
        for setting in [Value::Null, json!("inherit")] {
            config["modelSelection"]["fast"] = setting;
            assert_eq!(
                AgentModelRoutes::from_settings(&config, &active)
                    .resolve_tier(ModelTier::Fast, "main")
                    .unwrap(),
                "main"
            );
        }
    }

    #[test]
    fn agent_model_values_are_opaque_and_only_configured_aliases_resolve() {
        let kind = ProviderKind::OpenAiChat;
        let mut active = settings_for("http://127.0.0.1:1".into(), PathBuf::new());
        active.provider = Some(kind);
        let routes = AgentModelRoutes::from_settings(
            &json!({
                "providers": [{"id":"current", "base_url":active.base_url, "api_format":"openai"}],
                "modelSelection": {"quality": {"providerId":"current", "model":"Deploy/Opaque:V2"}}
            }),
            &active,
        );
        let resolve = |id| routes.resolve(Some(id), "current-actual", kind, false);
        assert_eq!(
            resolve("Lab/Opaque:V2").unwrap(),
            "Lab/Opaque:V2",
            "a model value is an opaque deployment id"
        );
        assert_eq!(resolve("Lab/OPAQUE:V2").unwrap(), "Lab/OPAQUE:V2");
        assert_eq!(resolve("Lab/Opaque-A").unwrap(), "Lab/Opaque-A");
        let aliased = AgentModelRoutes::from_settings(
            &json!({
                "modelAliases": {"review": "quality"},
                "modelSelection": {"quality": "Deploy/Opaque:V2"}
            }),
            &active,
        );
        assert_eq!(
            aliased
                .resolve(Some("review"), "parent", kind, false)
                .unwrap(),
            "Deploy/Opaque:V2",
            "an explicit modelAliases entry still selects a capability"
        );
        let routes = AgentModelRoutes::default();
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::Bedrock,
            ProviderKind::Vertex,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
            ProviderKind::Gemini,
        ] {
            for id in ["Lab/Opus-Alt", "Lab/Sonnet-Alt", "Lab/Haiku-Alt"] {
                assert_eq!(routes.resolve(Some(id), "real", kind, false).unwrap(), id);
            }
            assert_eq!(
                routes
                    .resolve(Some("inherit"), "real", kind, false)
                    .unwrap(),
                "real"
            );
        }
    }

    #[test]
    fn resumed_child_keeps_saved_deployment_literal_after_alias_changes() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings_for("http://127.0.0.1:1".into(), dir.path().to_path_buf());
        let routes = AgentModelRoutes::from_settings(
            &json!({"modelAliases":{"saved-child-model":"changed-child-model"}}),
            &settings,
        );
        let mut runner = SubagentRunnerImpl::new(
            settings,
            Arc::new(RecordingHost::new("unused")),
            dir.path().to_path_buf(),
        ).with_model_routes(routes);
        runner.resumed_model = Some("saved-child-model".into());
        let mut resumed = request("continue");
        resumed.model = Some("saved-child-model".into());
        let client = runner.build_client(&resumed, &ParentTurn {
            model: Some("current-parent".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(client.model(), "saved-child-model");
    }

    #[test]
    fn agent_controls_new_parent_turn_does_not_retarget_a_detached_child() {
        let dir = tempfile::tempdir().unwrap();
        let runner = SubagentRunnerImpl::new(
            settings_for("http://127.0.0.1:1".into(), dir.path().to_owned()),
            Arc::new(RecordingHost::new("ok")),
            dir.path().to_owned(),
        );
        runner.set_parent_turn(
            "old-live-model".into(),
            &RichOptions {
                thinking_mode: Some("disabled".into()),
                ..Default::default()
            },
        );
        let launched = runner.for_background(dir.path().join("launched.output"));
        runner.set_parent_turn(
            "new-live-model".into(),
            &RichOptions {
                thinking_mode: Some("adaptive".into()),
                reasoning_effort: Some("medium".into()),
                ..Default::default()
            },
        );
        let old = launched.parent_turn();
        assert_eq!(old.model.as_deref(), Some("old-live-model"));
        assert_eq!(old.thinking_mode.as_deref(), Some("disabled"));
        assert!(old.effort.is_none());
        let new = runner.parent_turn();
        assert_eq!(new.model.as_deref(), Some("new-live-model"));
        assert_eq!(new.thinking_mode.as_deref(), Some("adaptive"));
        assert_eq!(new.effort.as_deref(), Some("medium"));
    }

    #[test]
    fn child_effort_reapplies_the_environment_and_keeps_the_parent_hard_close() {
        let _serial = crate::test_support::process_env_guard();
        let _restore = crate::test_support::EnvGuard::remove(&[
            "CLAUDE_CODE_EFFORT_LEVEL",
            "CLAUDE_CODE_DISABLE_THINKING",
        ]);
        let parent = ParentTurn {
            thinking_mode: Some("adaptive".into()),
            effort: Some("low".into()),
            ..Default::default()
        };
        // No env: the agent's explicit value wins, then the parent's.
        let options = parent.child_options(Some("high"), Vec::new());
        assert_eq!(options.reasoning_effort.as_deref(), Some("high"));
        let options = parent.child_options(None, Vec::new());
        assert_eq!(options.reasoning_effort.as_deref(), Some("low"));
        // `auto` suppresses every level, including the agent's.
        unsafe { std::env::set_var("CLAUDE_CODE_EFFORT_LEVEL", "auto") };
        let options = parent.child_options(Some("high"), Vec::new());
        assert!(options.reasoning_effort.is_none());
        // A concrete env level outranks the agent's explicit effort.
        unsafe { std::env::set_var("CLAUDE_CODE_EFFORT_LEVEL", "medium") };
        let options = parent.child_options(Some("low"), Vec::new());
        assert_eq!(options.reasoning_effort.as_deref(), Some("medium"));
        // A child `none` is still a hard close when the env is unset, and the
        // parent's `none` is a hard close regardless of the env.
        unsafe { std::env::remove_var("CLAUDE_CODE_EFFORT_LEVEL") };
        let options = parent.child_options(Some("none"), Vec::new());
        assert_eq!(options.thinking_mode.as_deref(), Some("disabled"));
        assert!(options.reasoning_effort.is_none());
        unsafe { std::env::set_var("CLAUDE_CODE_EFFORT_LEVEL", "medium") };
        let disabled_parent = ParentTurn {
            thinking_mode: Some("adaptive".into()),
            effort: Some("none".into()),
            ..Default::default()
        };
        let options = disabled_parent.child_options(Some("high"), Vec::new());
        assert_eq!(options.thinking_mode.as_deref(), Some("disabled"));
        assert!(options.reasoning_effort.is_none());
    }

    /// The factory installs the parent's credential refresher and signer.
    #[test]
    fn client_factory_carries_the_parents_refresher_and_signer() {
        let dir = tempfile::tempdir().unwrap();
        let refresher: CredentialRefresher = Arc::new(|_| Ok(None));
        let signer: Arc<dyn RequestSigner> =
            Arc::new(crate::api::StaticTokenSigner::new("bedrock-token").unwrap());
        let factory = client_factory(
            settings_for("https://api.example.test".into(), dir.path().to_path_buf()),
            Some(refresher),
            Some(signer),
            Some("sess-1".into()),
        );
        let client = factory().unwrap();
        assert!(
            client.oauth_refresh_enabled(),
            "the parent's refresher must reach the subagent client"
        );
        assert!(
            client.request_signer().is_some(),
            "the parent's signer must reach the subagent client"
        );

        let bare = client_factory(
            settings_for("https://api.example.test".into(), dir.path().to_path_buf()),
            None,
            None,
            None,
        )()
        .unwrap();
        assert!(!bare.oauth_refresh_enabled());
        assert!(bare.request_signer().is_none());
    }

    /// The factory selects the wire family from `Settings::provider`, exactly
    /// as `main.rs` does, so a Bedrock/Vertex/Gemini parent does not hand its
    /// children an Anthropic transport.
    #[test]
    fn client_factory_honours_the_configured_provider() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = settings_for(
            "https://generativelanguage.googleapis.com".into(),
            dir.path().to_path_buf(),
        );
        settings.provider = Some(ProviderKind::Gemini);
        let client = client_factory(settings, None, None, None)().unwrap();
        assert_eq!(client.provider(), ProviderKind::Gemini);
    }

    /// With a factory installed, the run must use the factory's client — not
    /// one rebuilt from the runner's own `Settings`.
    #[test]
    fn subagent_run_uses_the_factory_client_when_set() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![json!({
            "content": [{"type": "text", "text": "factory answer"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 1}
        })]);
        // The runner's own settings point at a closed port; only a client the
        // factory builds can reach the scripted server.
        let runner_settings = settings_for("http://127.0.0.1:1".into(), dir.path().to_path_buf());
        let factory = client_factory(
            settings_for(base_url, dir.path().to_path_buf()),
            None,
            None,
            Some("sess-factory".into()),
        );
        let host = Arc::new(RecordingHost::new("unused"));
        let runner = SubagentRunnerImpl::new(runner_settings, host, dir.path().to_path_buf())
            .with_client_factory(factory);
        let outcome = runner.run(&request("hello")).unwrap();

        assert_eq!(
            outcome.content,
            vec![SubagentTextBlock {
                text: "factory answer".into()
            }]
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].contains("x-claude-code-session-id: sess-factory"),
            "the factory's session id must ride along; got: {}",
            requests[0]
        );
    }

    /// A factory that carries the parent's refresher recovers a 401 during a
    /// subagent run, exactly like the parent's client would.
    #[test]
    fn factory_refresher_recovers_a_rejected_credential_during_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server_with_status(vec![
            (
                401,
                json!({
                    "type": "error",
                    "error": {"type": "authentication_error", "message": "invalid bearer token"}
                }),
            ),
            (
                200,
                json!({
                    "content": [{"type": "text", "text": "recovered"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 2, "output_tokens": 1}
                }),
            ),
        ]);
        let refresher: CredentialRefresher = Arc::new(|failed: &str| {
            assert_eq!(failed, "test-token", "the refresher sees the failed token");
            Ok(Some(crate::auth::RefreshedCredential {
                access_token: "fresh-token".into(),
                expires_at: None,
            }))
        });
        let factory = client_factory(
            settings_for(base_url, dir.path().to_path_buf()),
            Some(refresher),
            None,
            None,
        );
        let host = Arc::new(RecordingHost::new("unused"));
        let runner = SubagentRunnerImpl::new(
            settings_for("http://127.0.0.1:1".into(), dir.path().to_path_buf()),
            host,
            dir.path().to_path_buf(),
        )
        .with_client_factory(factory);
        let outcome = runner.run(&request("hello")).unwrap();

        assert_eq!(
            outcome.content,
            vec![SubagentTextBlock {
                text: "recovered".into()
            }]
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2, "the rejected attempt is re-issued");
        assert!(
            requests[0].contains("Bearer test-token"),
            "the first attempt uses the settings credential"
        );
        assert!(
            requests[1].contains("Bearer fresh-token"),
            "the retry uses the credential the refresher returned; got: {}",
            requests[1]
        );
    }

    /// Without a factory the run still works, authenticating with the
    /// credential from `Settings`.
    #[test]
    fn runner_without_a_factory_authenticates_with_the_settings_credential() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = scripted_server(vec![json!({
            "content": [{"type": "text", "text": "fallback"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })]);
        let host = Arc::new(RecordingHost::new("unused"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().to_path_buf()),
            host,
            dir.path().to_path_buf(),
        );
        let outcome = runner.run(&request("hello")).unwrap();

        assert_eq!(
            outcome.content,
            vec![SubagentTextBlock {
                text: "fallback".into()
            }]
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].contains("Bearer test-token"),
            "the fallback client authenticates from Settings; got: {}",
            requests[0]
        );
    }

    // --- background executor -------------------------------------------------

    /// Register the `local_agent` task the way the Agent tool does before it
    /// hands the handle to the executor.
    pub(super) fn attach_agent_task(tasks: &BackgroundTasks, agent_id: &str, prompt: &str) {
        let mut task =
            crate::tools::RunningTask::new(agent_id.to_owned(), "local_agent", "bg test", prompt);
        task.prompt = Some(prompt.to_owned());
        tasks.attach(task).unwrap();
    }

    pub(super) fn background_handle(
        agent_id: &str,
        output_file: PathBuf,
        prompt: &str,
    ) -> BackgroundAgentHandle {
        let mut request = request(prompt);
        request.agent_id = agent_id.to_owned();
        request.background = true;
        request.is_async = true;
        BackgroundAgentHandle {
            agent_id: agent_id.to_owned(),
            agent_type: "general-purpose".to_owned(),
            description: "bg test".to_owned(),
            prompt: prompt.to_owned(),
            output_file,
            request,
            worktree: None,
            hooks: None,
            parent_session_id: "session-1".to_owned(),
            parent_transcript_path: "parent.jsonl".to_owned(),
        }
    }

    fn read_text(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{error}: {path:?}"))
    }

    /// Serve the first response immediately, hold the second until `gate` fires
    /// so a test can observe the run mid-flight.
    fn gated_server(
        first: Value,
        second: Value,
        gate: std::sync::mpsc::Receiver<()>,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            let respond = |socket: &mut TcpStream, value: &Value| {
                let payload = value.to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(payload.as_bytes());
            };
            let Some(mut socket) = accept_or_stop(&listener, Duration::from_secs(15)) else {
                return requests;
            };
            requests.push(read_request(&mut socket));
            respond(&mut socket, &first);
            // The client is already mid-run, so its next connect is warm;
            // this accept keeps the short window (see `accept_or_stop`).
            let Some(mut socket) = accept_or_stop(&listener, Duration::from_secs(2)) else {
                return requests;
            };
            requests.push(read_request(&mut socket));
            let _ = gate.recv_timeout(Duration::from_secs(30));
            respond(&mut socket, &second);
            requests
        });
        (base_url, server)
    }

    /// The background executor: the handle's request runs on a thread, the
    /// transcript is mirrored byte-for-byte into the handle's output file, and
    /// completion settles the task registry with the clean final answer
    /// (legacy `completeAsyncAgent`).
    #[test]
    fn background_spawn_lands_the_transcript_and_settles_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let (base_url, server) = scripted_server(vec![
            assistant_turn(),
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 20, "output_tokens": 7}
            }),
        ]);
        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, data_dir.clone()),
            host.clone(),
            data_dir,
        );
        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        let output_file = dir.path().join("agent-output").join("agent-bg-1.json");
        let handle = background_handle("agent-bg-1", output_file.clone(), "read x");
        attach_agent_task(&tasks, "agent-bg-1", "read x");

        let run = runner.spawn_background(&handle, &tasks).unwrap();
        assert_eq!(run.agent_id(), "agent-bg-1");
        assert_eq!(run.output_file(), output_file);
        assert!(
            output_file.is_file(),
            "the output file exists from launch, like legacy's symlink"
        );
        run.join().expect("the background thread must not panic");

        let task = tasks.get("agent-bg-1").expect("task stays registered");
        assert_eq!(task.status, "completed");
        assert_eq!(
            task.result.as_deref(),
            Some("done"),
            "the clean final answer is what TaskOutput prefers"
        );

        let transcript = read_text(&runner.transcript_path(&handle.request));
        let mirrored = read_text(&output_file);
        assert_eq!(
            mirrored, transcript,
            "the output file must mirror the transcript byte for byte (legacy's symlink)"
        );
        assert_eq!(
            mirrored.lines().count(),
            4,
            "user + assistant + tool_result + final assistant"
        );
        assert!(mirrored.contains("\"isSidechain\":true"));
        assert!(
            mirrored.lines().last().unwrap().contains("done"),
            "the final report rides inside the transcript, not over it"
        );

        let calls = host.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "Read");
        drop(calls);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2, "the background run drives the full loop");
    }

    #[test]
    fn task_stop_cancels_a_background_agent_blocked_on_provider() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let _ = read_request(&mut socket);
            seen_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(8));
        });
        let runner = SubagentRunnerImpl::new(
            settings_for(url, dir.path().into()),
            Arc::new(RecordingHost::new("unused")),
            dir.path().into(),
        );
        let tasks = BackgroundTasks::new(dir.path().join("tasks")).unwrap();
        let handle =
            background_handle("agent-stop-flight", dir.path().join("output.jsonl"), "wait");
        attach_agent_task(&tasks, "agent-stop-flight", "wait");
        let run = runner.spawn_background(&handle, &tasks).unwrap();
        seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let stopped = tasks.stop("agent-stop-flight").unwrap();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let joiner = thread::spawn(move || {
            let result = run.join();
            let _ = finished_tx.send(result);
        });
        let result = finished_rx.recv_timeout(Duration::from_secs(3));
        let _ = release_tx.send(());
        server.join().unwrap();
        joiner.join().unwrap();
        result
            .expect("cancellation must interrupt provider wait, not wait for HTTP timeout")
            .unwrap();
        let finalized = tasks.get("agent-stop-flight").unwrap();
        assert_eq!(finalized.status, "killed");
        assert_eq!(
            finalized.error, stopped.error,
            "TaskStop already settled the task"
        );
        assert_eq!(finalized.ended, stopped.ended);
        assert!(finalized.result.is_none());
        assert!(
            tasks.remove(&handle.agent_id).unwrap(),
            "the worker released its lease"
        );
        assert!(read_text(&handle.output_file).contains("isSidechain"));
    }

    #[test]
    fn ephemeral_agent_roots_are_shared_only_within_one_live_parent_identity() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = crate::command_queue_turn_tests::test_registry(dir.path());
        crate::bind_private_agent_files(&mut registry, "parent-one".into()).unwrap();
        let old = registry.local.background_tasks().unwrap();
        let file = old.output_path("agent-old");
        std::fs::write(&file, "first session").unwrap();
        crate::bind_private_agent_files(&mut registry, "parent-one".into()).unwrap();
        assert_eq!(
            registry
                .local
                .background_tasks()
                .unwrap()
                .read_output("agent-old"),
            "first session"
        );
        crate::bind_private_agent_files(&mut registry, "parent-two".into()).unwrap();
        assert!(!file.exists());
        let next = registry.local.background_tasks().unwrap();
        assert_ne!(old.tasks_dir(), next.tasks_dir());
        assert_eq!(next.read_output("agent-old"), "");
    }

    #[test]
    fn ephemeral_session_exit_cancels_a_live_child_before_removing_its_files() {
        let home = tempfile::tempdir().unwrap();
        let persistent = home.path().join("data");
        let mut tools = crate::tools::LocalTools::new_with_config_home(
            home.path(),
            &[],
            &home.path().join("config"),
        )
        .unwrap();
        let session = tools.begin_ephemeral_agent_session().unwrap();
        let root = session.path().to_owned();
        let tasks = tools.background_tasks().unwrap();
        let (base_url, arrived, release, server) = gated_single_response_server();
        let (notify, notifications) = std::sync::mpsc::channel();
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, persistent.clone()),
            Arc::new(RecordingHost::new("unused")),
            tools.agent_transcript_root(&persistent).to_owned(),
        )
        .with_notification_sink(Arc::new(move |message| {
            let _ = notify.send(message.to_owned());
        }));
        let handle = background_handle(
            "private-exit",
            tasks.output_path("private-exit"),
            "private prompt",
        );
        attach_agent_task(&tasks, &handle.agent_id, &handle.prompt);
        let run = runner.spawn_background(&handle, &tasks).unwrap();
        arrived.recv_timeout(Duration::from_secs(15)).unwrap();
        assert!(handle.output_file.starts_with(&root));
        assert!(read_text(&handle.output_file).contains("private prompt"));
        assert!(runner.transcript_path(&handle.request).is_file());

        let (closed, closing) = std::sync::mpsc::channel();
        let closer = thread::spawn(move || {
            drop(session);
            let _ = closed.send(());
        });
        let result = closing.recv_timeout(Duration::from_secs(5));
        let _ = release.send(());
        server.join().unwrap();
        closer.join().unwrap();
        run.join().unwrap();
        result.expect("session shutdown must interrupt the pending provider");
        assert!(
            notifications.try_recv().is_err(),
            "a closed session has no notification recipient"
        );
        assert_eq!(tasks.get(&handle.agent_id).unwrap().status, "killed");
        assert!(!root.exists());
        assert!(runner.spawn_background(&handle, &tasks).is_err());
        assert!(
            !root.exists(),
            "late launches must not recreate the private root"
        );
        assert!(!persistent.join("projects").exists());
    }

    fn local_agent_executor(
        dir: &Path,
        base_url: String,
    ) -> (crate::tools::LocalTools, Arc<SubagentRunnerImpl>) {
        let mut tools =
            crate::tools::LocalTools::new_with_config_home(dir, &[], &dir.join("config")).unwrap();
        tools.set_session_id("parent-session");
        tools.set_agent_roster(crate::agents::built_in_agents());
        tools.set_advertised_tools(vec![
            "Agent".to_owned(),
            "Read".to_owned(),
            "Grep".to_owned(),
            "Glob".to_owned(),
        ]);

        let host = Arc::new(LocalToolsHost::new(Arc::new(Mutex::new(tools.clone()))));
        let data_dir = dir.join("data");
        let runner = Arc::new(SubagentRunnerImpl::new(
            settings_for(base_url, data_dir.clone()),
            host,
            data_dir,
        ));
        tools.set_subagent_runner(runner.clone());
        (tools, runner)
    }

    fn gated_single_response_server() -> (
        String,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let Some(mut socket) = accept_or_stop(&listener, Duration::from_secs(15)) else {
                return;
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let _ = read_request(&mut socket);
            if seen_tx.send(()).is_err() {
                return;
            }
            let _ = release_rx.recv_timeout(Duration::from_secs(30));
            let body = json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 2, "output_tokens": 1}
            })
            .to_string();
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes());
            let _ = socket.write_all(body.as_bytes());
        });
        (url, seen_rx, release_tx, server)
    }

    fn agent_call(run_in_background: bool) -> ToolCall {
        ToolCall {
            id: if run_in_background {
                "toolu_detached_agent"
            } else {
                "toolu_foreground_agent"
            }
            .to_owned(),
            name: "Agent".to_owned(),
            input: json!({
                "description": "inspect the project",
                "prompt": "inspect the project",
                "subagent_type": "Explore",
                "run_in_background": run_in_background,
            }),
        }
    }

    #[test]
    fn prompt_cancel_interrupts_a_foreground_agent_provider_wait() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, seen_rx, release_tx, server) = gated_single_response_server();
        let (mut tools, _runner) = local_agent_executor(dir.path(), base_url);

        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let call = agent_call(false);
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let executor = thread::spawn(move || {
            let result = tools.execute_with_turn_cancellation(&call, &worker_cancel, None);
            let _ = result_tx.send(result);
        });

        seen_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the real Agent tool must reach its first provider request");
        cancel.cancel();
        let result = result_rx.recv_timeout(Duration::from_secs(3));
        let _ = release_tx.send(());
        server.join().unwrap();
        executor.join().unwrap();
        let result =
            result.expect("the parent Esc must interrupt the child before the provider responds");
        assert!(result.is_error, "cancelled Agent result must be an error");
        assert!(
            result.content.contains("cancelled"),
            "the result reports the cancelled child: {}",
            result.content
        );
    }

    #[test]
    fn prompt_cancel_does_not_cancel_a_detached_agent() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, seen_rx, release_tx, server) = gated_single_response_server();
        let (mut tools, runner) = local_agent_executor(dir.path(), base_url);
        tools.set_background_spawner(runner.clone());

        let cancel = CancellationToken::new();
        let result = tools.execute_with_turn_cancellation(&agent_call(true), &cancel, None);
        assert!(result.is_success(), "{}", result.content);
        seen_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the detached child must reach its provider request");

        let tasks = tools.background_tasks().unwrap();
        let task_ids = tasks.ids();
        let [agent_id] = task_ids.as_slice() else {
            panic!("exactly one detached Agent task is expected");
        };
        cancel.cancel();
        assert_eq!(tasks.get(agent_id).unwrap().status, "running");

        release_tx.send(()).unwrap();
        let completed = tasks
            .wait(agent_id, Duration::from_secs(10), &|| false)
            .unwrap()
            .expect("the detached task remains registered");
        server.join().unwrap();
        assert_eq!(completed.status, "completed");
    }

    fn assert_background_cancellation_interrupts_hook(
        event: crate::hooks::HookEvent,
        provider_turn: Value,
        expected_tool_calls: usize,
        parent_shutdown: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, provider) = scripted_server(vec![provider_turn]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hook_url = format!("http://{}/hook", listener.local_addr().unwrap());
        let (hook_started_tx, hook_started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let hook_server = thread::spawn(move || {
            let Some(mut socket) = accept_or_stop(&listener, Duration::from_secs(18)) else {
                return;
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let _ = read_request(&mut socket);
            if hook_started_tx.send(()).is_ok() {
                let _ = release_rx.recv_timeout(Duration::from_secs(25));
            }
        });
        let hooks = super::hook_tests::fixture_hooks(dir.path()).with_command(
            event,
            crate::hooks::HookCommand::http(hook_url, []).timeout(Duration::from_secs(30)),
        );
        let host = Arc::new(RecordingHost::new("read complete"));
        let parent_cancel = CancellationToken::new();
        let (notify, notifications) = std::sync::mpsc::channel();
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, dir.path().join("data")),
            host.clone(),
            dir.path().join("data"),
        )
        .with_notification_sink(Arc::new(move |message| {
            let _ = notify.send(message.to_owned());
        }))
        .with_process_hooks(hooks)
        .with_cancel({
            let token = parent_cancel.clone();
            Arc::new(move || token.is_cancelled())
        });
        let tasks = BackgroundTasks::new(dir.path().join("tasks")).unwrap();
        let handle =
            background_handle("agent-stop-hook", dir.path().join("output.jsonl"), "read x");
        attach_agent_task(&tasks, &handle.agent_id, &handle.prompt);
        let run = runner.spawn_background(&handle, &tasks).unwrap();

        let hook_started = hook_started_rx.recv_timeout(Duration::from_secs(18));
        let stop = if parent_shutdown {
            parent_cancel.cancel();
            None
        } else {
            Some(tasks.stop(&handle.agent_id))
        };
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let joiner = thread::spawn(move || {
            let _ = finished_tx.send(run.join());
        });
        let finished = finished_rx.recv_timeout(Duration::from_secs(3));
        let _ = release_tx.send(());
        hook_server.join().unwrap();
        joiner.join().unwrap();
        assert_eq!(provider.join().unwrap().len(), 1);

        hook_started.expect("the hook must be in flight before stopping the task");
        if let Some(stop) = stop {
            assert_eq!(stop.unwrap().status, "killed");
        }
        finished
            .expect("the agent must exit while the hook server is still blocked")
            .unwrap();
        assert_eq!(host.calls.lock().unwrap().len(), expected_tool_calls);
        assert_eq!(tasks.get(&handle.agent_id).unwrap().status, "killed");
        let messages: Vec<_> = notifications.try_iter().collect();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("<status>killed</status>"));
        let partial = if event == crate::hooks::HookEvent::SubagentStop {
            "done"
        } else {
            "working"
        };
        assert!(messages[0].contains(&format!("<result>{partial}</result>")));
        assert!(!messages[0].contains("<usage>"));
    }

    #[test]
    fn task_stop_interrupts_a_running_pre_tool_hook_without_dispatching_the_tool() {
        assert_background_cancellation_interrupts_hook(
            crate::hooks::HookEvent::PreToolUse,
            assistant_turn(),
            0,
            false,
        );
    }

    #[test]
    fn task_stop_interrupts_a_running_post_tool_hook() {
        assert_background_cancellation_interrupts_hook(
            crate::hooks::HookEvent::PostToolUse,
            assistant_turn(),
            1,
            false,
        );
    }

    #[test]
    fn task_stop_interrupts_a_running_subagent_stop_hook() {
        assert_background_cancellation_interrupts_hook(
            crate::hooks::HookEvent::SubagentStop,
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
            }),
            0,
            false,
        );
    }

    #[test]
    fn parent_shutdown_interrupts_a_running_subagent_stop_hook() {
        assert_background_cancellation_interrupts_hook(
            crate::hooks::HookEvent::SubagentStop,
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
            }),
            0,
            true,
        );
    }

    /// While the run is blocked on the provider, the output file already shows
    /// the transcript written so far — legacy's "check progress before
    /// completion by reading the output file".
    #[test]
    fn background_output_file_grows_while_the_run_is_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let (base_url, server) = gated_server(
            assistant_turn(),
            json!({
                "content": [{"type": "text", "text": "late answer"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }),
            gate_rx,
        );
        let host = Arc::new(RecordingHost::new("ok"));
        let runner =
            SubagentRunnerImpl::new(settings_for(base_url, data_dir.clone()), host, data_dir);
        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        let output_file = dir.path().join("agent-output").join("agent-bg-2.json");
        let handle = background_handle("agent-bg-2", output_file.clone(), "keep going");
        attach_agent_task(&tasks, "agent-bg-2", "keep going");

        let run = runner.spawn_background(&handle, &tasks).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let lines = read_text(&output_file).lines().count();
            if lines >= 3 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the mirror never reached the tool_result line; saw {lines}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            tasks.get("agent-bg-2").unwrap().status,
            "running",
            "the run is still blocked on the provider"
        );

        gate_tx.send(()).unwrap();
        run.join().unwrap();
        let task = tasks.get("agent-bg-2").unwrap();
        assert_eq!(task.status, "completed");
        assert_eq!(task.result.as_deref(), Some("late answer"));
        assert_eq!(read_text(&output_file).lines().count(), 4);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
    }

    /// A failing run settles the task as `failed` with the provider's error and
    /// keeps the partial transcript at the output file — never a rewrite
    /// (legacy `failAsyncAgent` + `evictTaskOutput`).
    #[test]
    fn background_spawn_marks_a_failed_run_and_keeps_the_partial_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        // 400 is not in the retryable set, so the run fails on the first turn.
        let (base_url, server) = scripted_server_with_status(vec![(
            400,
            json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": "boom"}
            }),
        )]);
        let host = Arc::new(RecordingHost::new("unused"));
        let runner =
            SubagentRunnerImpl::new(settings_for(base_url, data_dir.clone()), host, data_dir);
        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        let output_file = dir.path().join("agent-output").join("agent-bg-3.json");
        let handle = background_handle("agent-bg-3", output_file.clone(), "read x");
        attach_agent_task(&tasks, "agent-bg-3", "read x");

        let run = runner.spawn_background(&handle, &tasks).unwrap();
        run.join().unwrap();

        let task = tasks.get("agent-bg-3").expect("task stays registered");
        assert_eq!(task.status, "failed");
        assert!(task.result.is_none());
        assert!(
            task.error.as_deref().unwrap_or("").contains("boom"),
            "the provider error text is reported; got {:?}",
            task.error
        );
        let mirrored = read_text(&output_file);
        assert_eq!(
            mirrored.lines().count(),
            1,
            "only the first user line was mirrored before the failed turn"
        );
        assert!(mirrored.contains("read x"));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1, "a 400 is not retried");
    }

    #[test]
    fn background_worker_panic_settles_tasks_and_preserves_worktree_policy() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-qm",
            "initial",
        ]);
        let clean = crate::agents::create_agent_worktree(&repo, "panic-clean").unwrap();
        let dirty = crate::agents::create_agent_worktree(&repo, "panic-dirty").unwrap();
        let dirty_file = dirty.path.join("fixture.txt");
        std::fs::write(&dirty_file, "keep this change").unwrap();
        assert!(clean.head_commit.is_some());
        assert!(dirty.head_commit.is_some());

        let data_dir = dir.path().join("data");
        let notifications = Arc::new(StdMutex::new(Vec::new()));
        let runner = SubagentRunnerImpl::new(
            settings_for("http://127.0.0.1:1".to_owned(), data_dir.clone()),
            Arc::new(RecordingHost::new("unused")),
            data_dir,
        )
        .with_client_factory(Arc::new(|| panic!("fixture panic payload")))
        .with_notification_sink({
            let notifications = notifications.clone();
            Arc::new(move |message| notifications.lock().unwrap().push(message.to_owned()))
        });
        let tasks = BackgroundTasks::new(dir.path().join("tasks")).unwrap();
        for (agent_id, worktree) in [
            ("agent-panic-no-tree", None),
            ("agent-panic-clean", Some(clean.clone())),
            ("agent-panic-dirty", Some(dirty)),
        ] {
            let mut handle = background_handle(agent_id, tasks.output_path(agent_id), "read x");
            if let Some(tree) = &worktree {
                handle.request.cwd = tree.path.clone();
            }
            handle.worktree = worktree;
            attach_agent_task(&tasks, agent_id, "read x");

            runner
                .spawn_background(&handle, &tasks)
                .unwrap()
                .join()
                .unwrap();

            let task = tasks.get(agent_id).unwrap();
            assert_eq!(task.status, "failed");
            assert_eq!(
                task.error.as_deref(),
                Some("background agent worker panicked")
            );
            assert!(tasks.remove(agent_id).unwrap(), "the lease is released");
        }
        let notifications = notifications.lock().unwrap();
        assert_eq!(notifications.len(), 3);
        for notification in notifications.iter() {
            assert!(notification.contains("background agent worker panicked"));
            assert!(!notification.contains("fixture panic payload"));
        }
        assert!(!clean.path.exists(), "a clean worktree is removed");
        assert_eq!(
            std::fs::read_to_string(dirty_file).unwrap(),
            "keep this change"
        );
    }

    /// A finished background run enqueues the terminal `<task-notification>`
    /// through the installed sink (legacy `enqueueAgentNotification`), byte for
    /// byte, and the registry entry settles with the same status/result.
    #[test]
    fn background_completion_enqueues_the_exact_notification_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let (base_url, server) = scripted_server(vec![
            assistant_turn(),
            json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 20, "output_tokens": 7}
            }),
        ]);
        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let notified = Arc::new(StdMutex::new(Vec::new()));
        let runner =
            SubagentRunnerImpl::new(settings_for(base_url, data_dir.clone()), host, data_dir)
                .with_notification_sink(Arc::new({
                    let notified = notified.clone();
                    move |message: &str| notified.lock().unwrap().push(message.to_owned())
                }));
        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        let output_file = dir.path().join("agent-output").join("agent-bg-notify.json");
        let handle = background_handle("agent-bg-notify", output_file.clone(), "read x");
        attach_agent_task(&tasks, "agent-bg-notify", "read x");

        runner
            .spawn_background(&handle, &tasks)
            .unwrap()
            .join()
            .unwrap();

        let task = tasks.get("agent-bg-notify").unwrap();
        assert_eq!(task.status, "completed");
        let messages = notified.lock().unwrap();
        assert_eq!(messages.len(), 1);
        let expected = format!(
            "<task-notification>\n<task-id>agent-bg-notify</task-id>\n<output-file>{}</output-file>\n<status>completed</status>\n<summary>Agent \"bg test\" completed</summary>\n<result>done</result>\n<usage><total_tokens>42</total_tokens><tool_uses>1</tool_uses><duration_ms>{}</duration_ms></usage>\n</task-notification>",
            output_file.to_string_lossy(),
            {
                // The duration is measured by the runner; only its presence in
                // the `<usage>` block is pinned here, not its value.
                let _ = &task;
                "0"
            }
        );
        // Compare with the `<duration_ms>` value wildcarded: the exact bytes
        // modulo the wall-clock field are the contract.
        let actual = messages[0]
            .split("<duration_ms>")
            .next()
            .unwrap()
            .to_owned();
        let want = expected.split("<duration_ms>").next().unwrap();
        assert_eq!(actual, want);
        assert!(
            messages[0].contains("</duration_ms></usage>"),
            "the usage block must close before the tag"
        );
        drop(messages);
        let _ = server.join().unwrap();
    }

    /// A killed run stops mid-write, so the mirrored transcript's last line is
    /// often a partial JSON object. That truncation must not discard the
    /// complete assistant turn before it — the partial result the killed
    /// notification carries. A non-assistant or text-less line is skipped too.
    #[test]
    fn killed_notification_keeps_the_partial_result_before_a_truncated_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-killed.output");
        let first = json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": "older"}]}
        })
        .to_string();
        let second = json!({
            "type": "assistant",
            "message": {"content": [
                {"type": "text", "text": "newest"},
                {"type": "text", "text": "answer"}
            ]}
        })
        .to_string();
        let malformed = "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"te";
        std::fs::write(&path, format!("{first}\n{second}\n{malformed}\n")).unwrap();

        assert_eq!(
            partial_result_from_transcript(&path, 0).as_deref(),
            Some("newest\nanswer"),
            "the complete turn before the cut must survive"
        );
        // The launch offset still applies: a resumed run sharing the output
        // file only sees its own suffix.
        let offset = format!("{first}\n").len() as u64;
        assert_eq!(
            partial_result_from_transcript(&path, offset).as_deref(),
            Some("newest\nanswer")
        );
        assert_eq!(
            partial_result_from_transcript(&path, path.metadata().unwrap().len()).as_deref(),
            None
        );

        // A malformed line in the middle is skipped, not treated as EOF.
        let recovered = dir.path().join("agent-killed-recovered.output");
        std::fs::write(&recovered, format!("{malformed}\n{first}\n")).unwrap();
        assert_eq!(
            partial_result_from_transcript(&recovered, 0).as_deref(),
            Some("older")
        );
    }

    /// The detached runner carries the parent's client factory, so a background
    /// run reaches the same provider stack (session id included) as the
    /// foreground path.
    #[test]
    fn background_spawn_carries_the_runner_client_factory() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let (base_url, server) = scripted_server(vec![json!({
            "content": [{"type": "text", "text": "factory answer"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 1}
        })]);
        // The runner's own settings point at a closed port; only the factory's
        // client can reach the scripted server.
        let factory = client_factory(
            settings_for(base_url, data_dir.clone()),
            None,
            None,
            Some("sess-bg".into()),
        );
        let host = Arc::new(RecordingHost::new("unused"));
        let runner = SubagentRunnerImpl::new(
            settings_for("http://127.0.0.1:1".into(), data_dir.clone()),
            host,
            data_dir,
        )
        .with_client_factory(factory);
        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        let output_file = dir.path().join("agent-output").join("agent-bg-4.json");
        let handle = background_handle("agent-bg-4", output_file, "hello");
        attach_agent_task(&tasks, "agent-bg-4", "hello");

        runner
            .spawn_background(&handle, &tasks)
            .unwrap()
            .join()
            .unwrap();

        let task = tasks.get("agent-bg-4").unwrap();
        assert_eq!(task.status, "completed");
        assert_eq!(task.result.as_deref(), Some("factory answer"));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].contains("x-claude-code-session-id: sess-bg"),
            "the factory's session id must ride along; got: {}",
            requests[0]
        );
    }

    /// A scripted stdio LSP server: records every inbound frame, answers
    /// `initialize` and `hover`, and pushes one diagnostic after `didOpen` so
    /// the test can prove the child's pool is the parent's pool *including* its
    /// diagnostic sink.
    const LSP_CHILD_SERVER: &str = r#"
import json, sys

log_path = sys.argv[1]

def read_message(stream):
    headers = {}
    while True:
        line = stream.readline()
        if not line:
            return None
        text = line.decode('utf-8').rstrip('\r\n')
        if text == '':
            break
        name, _, value = text.partition(':')
        headers[name.strip().lower()] = value.strip()
    body = stream.read(int(headers['content-length']))
    return json.loads(body.decode('utf-8'))

def write_message(payload):
    body = json.dumps(payload).encode('utf-8')
    out = b'Content-Length: ' + str(len(body)).encode('ascii') + b'\r\n\r\n' + body
    sys.stdout.buffer.write(out)
    sys.stdout.buffer.flush()

def record(value):
    with open(log_path, 'a', encoding='utf-8') as handle:
        handle.write(json.dumps(value) + '\n')

stdin = sys.stdin.buffer
while True:
    message = read_message(stdin)
    if message is None:
        break
    record(message)
    method = message.get('method')
    if method == 'initialize':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': {
            'capabilities': {'hoverProvider': True}}})
    elif method == 'textDocument/didOpen':
        uri = message['params']['textDocument']['uri']
        write_message({'jsonrpc': '2.0', 'method': 'textDocument/publishDiagnostics',
            'params': {'uri': uri, 'diagnostics': [{
                'range': {'start': {'line': 0, 'character': 0},
                          'end': {'line': 0, 'character': 1}},
                'severity': 1, 'source': 'fake-lsp', 'message': 'child diagnostic'}]}})
    elif method == 'textDocument/hover':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': {
            'contents': {'kind': 'plaintext', 'value': 'hovered from child'}}})
    elif method == 'shutdown':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': None})
    elif method == 'exit':
        break
    elif 'id' in message:
        write_message({'jsonrpc': '2.0', 'id': message['id'],
                       'error': {'code': -32601, 'message': 'method not found'}})
"#;

    /// Legacy's `isLspConnected()` is process-global, so a child re-computing
    /// its tool list sees LSP. Rust's child executor is `LocalTools::for_subagent`
    /// over a clone of the parent, i.e. the SAME pool `Arc`; the missing half
    /// was `SubagentToolHost::definitions_for`, which resolved only the flat
    /// table. This test proves the child's provider request carries `LSP`, that
    /// the call executes against the shared pool, and that the server's
    /// `publishDiagnostics` reaches the parent's sink because the pool — not a
    /// copy — is shared.
    #[test]
    fn a_child_advertises_lsp_and_answers_through_the_parent_pool() {
        let _migration = crate::env_guard::EnvGuard::set("CODENESS_LEGACY_MODEL_MIGRATION", "1");
        let sandbox = tempfile::tempdir().unwrap();
        let project = sandbox.path().join("project");
        let config_home = sandbox.path().join("config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&config_home).unwrap();
        let script = sandbox.path().join("lsp_server.py");
        let log = sandbox.path().join("frames.log");
        std::fs::write(&script, LSP_CHILD_SERVER).unwrap();
        let file = project.join("main.fake");
        std::fs::write(&file, "fake content").unwrap();

        let config = crate::tools::lsp_tool::LspServerConfig {
            command: "python".to_string(),
            args: Some(vec![
                script.to_string_lossy().into_owned(),
                log.to_string_lossy().into_owned(),
            ]),
            extension_to_language: [(".fake".to_string(), "fakelang".to_string())]
                .into_iter()
                .collect(),
            transport: "stdio".to_string(),
            env: None,
            initialization_options: None,
            settings: None,
            workspace_folder: None,
            startup_timeout: None,
            shutdown_timeout: None,
            restart_on_crash: None,
            max_restarts: None,
        };
        let sink: crate::tools::lsp_tool::DiagnosticSink = Arc::new(Mutex::new(
            crate::lsp_diagnostics::LspDiagnosticRegistry::new(),
        ));
        let (pool, failures) = crate::tools::lsp_tool::LspServerPool::new(
            &[("fake-lsp".to_string(), config)],
            &project,
            Some(sink.clone()),
        );
        assert!(failures.is_empty(), "{failures:?}");
        let mut parent =
            crate::tools::LocalTools::new_with_config_home(&project, &[], &config_home).unwrap();
        parent.set_lsp_pool(pool.with_test_timing());
        assert!(parent.is_lsp_connected(), "the fixture pool is connected");

        let child = parent.for_subagent(&project, "agent-lsp").unwrap();
        assert!(
            Arc::ptr_eq(
                &parent.lsp_pool_handle().expect("parent pool"),
                &child.lsp_pool_handle().expect("child pool"),
            ),
            "the child executor must share the parent's pool handle"
        );

        // Negative control: without the parent's advertisement gate the child
        // host does not invent the definition.
        let disabled = LocalToolsHost::new(Arc::new(Mutex::new(child.clone())));
        assert!(
            disabled
                .definitions_for(&[crate::tools::lsp_tool::LSP_TOOL_NAME.to_owned()])
                .is_empty(),
            "no parent LSP gate, no child LSP definition"
        );

        let host = LocalToolsHost::new(Arc::new(Mutex::new(child)))
            .with_lazy_paths(pinned_paths(&sandbox.path().join("settings")), false)
            .with_lsp_enabled(true);
        let definitions = host.definitions_for(&[crate::tools::lsp_tool::LSP_TOOL_NAME.to_owned()]);
        assert_eq!(definitions.len(), 1, "{definitions:?}");
        assert_eq!(definitions[0].name, crate::tools::lsp_tool::LSP_TOOL_NAME);
        assert!(definitions[0].defer_loading);
        assert_eq!(
            definitions[0].search_hint.as_deref(),
            Some(crate::tools::lsp_tool::SEARCH_HINT),
            "the child definition carries the legacy searchHint"
        );

        // The child's deferred index must carry the same hint, or a child
        // ToolSearch could not find LSP by capability phrase.
        let deferred: std::collections::HashSet<String> =
            [crate::tools::lsp_tool::LSP_TOOL_NAME.to_string()]
                .into_iter()
                .collect();
        let child_pool = child_search_pool(&definitions, &deferred, &Permissions::default());
        assert_eq!(child_pool.len(), 1);
        assert_eq!(
            child_pool[0].search_hint.as_deref(),
            Some(crate::tools::lsp_tool::SEARCH_HINT)
        );

        let hover = json!({
            "operation": "hover",
            "filePath": file.to_string_lossy(),
            "line": 1,
            "character": 1,
        });
        let (base_url, server) = scripted_server(vec![
            json!({
                "content": [{"type": "tool_use", "id": "lsp-1", "name": "LSP", "input": hover}],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
            json!({
                "content": [{"type": "text", "text": "child used lsp"}],
                "stop_reason": "end_turn"
            }),
        ]);
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, sandbox.path().join("data")),
            Arc::new(host),
            sandbox.path().join("data"),
        );
        let mut child_request = request("use lsp");
        // A Haiku model disables ToolSearch in `tool_discovery::enabled`
        // regardless of an ambient `ENABLE_TOOL_SEARCH`, so LSP is advertised
        // inline and the wire assertion below is deterministic.
        child_request.model = Some("haiku".to_owned());
        child_request.agent_id = "agent-lsp".to_owned();
        child_request.cwd = project.clone();
        child_request.tools = vec![crate::tools::lsp_tool::LSP_TOOL_NAME.to_owned()];
        child_request.parent_advertised_tools =
            Some(vec![crate::tools::lsp_tool::LSP_TOOL_NAME.to_owned()]);
        let outcome = runner.run(&child_request).unwrap();
        assert_eq!(outcome.total_tool_use_count, 1);
        assert_eq!(outcome.content[0].text, "child used lsp");

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        let body = |raw: &str| -> Value {
            serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        let first = body(&requests[0]);
        let wire_lsp = first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == crate::tools::lsp_tool::LSP_TOOL_NAME)
            .expect("the child provider request must carry LSP");
        assert_eq!(
            wire_lsp["input_schema"]["properties"]["operation"]["enum"][0],
            json!("goToDefinition")
        );
        assert!(
            wire_lsp.get("searchHint").is_none() && wire_lsp.get("search_hint").is_none(),
            "searchHint is local ToolSearch metadata, never provider wire data"
        );

        let second = body(&requests[1]);
        let tool_result = &second["messages"].as_array().unwrap().last().unwrap()["content"][0];
        assert_eq!(tool_result["type"], "tool_result");
        assert_eq!(tool_result["tool_use_id"], "lsp-1");
        assert_eq!(tool_result["content"], "hovered from child");
        assert!(
            tool_result.get("is_error").is_none(),
            "the hover must succeed through the shared pool: {tool_result}"
        );

        // The diagnostic the server pushed during the CHILD's hover call is in
        // the parent's registry: same pool, same sink.
        let mut delivered = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            delivered = crate::attachments::get_lsp_diagnostic_attachments(&sink);
            if !delivered.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !delivered.is_empty(),
            "the child's server push must reach the parent's diagnostic sink"
        );
        let rendered = serde_json::to_string(&delivered).unwrap();
        assert!(rendered.contains("child diagnostic"), "{rendered}");

        if let Some(shared) = parent.lsp_pool_handle() {
            shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .shutdown()
                .expect("shut the fixture pool down");
        }

        let frames: Vec<Value> = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("recorded frame is JSON"))
            .collect();
        let methods: Vec<&str> = frames
            .iter()
            .filter_map(|frame| frame["method"].as_str())
            .collect();
        assert_eq!(
            methods,
            [
                "initialize",
                "initialized",
                "textDocument/didOpen",
                "textDocument/hover",
                "shutdown",
                "exit"
            ],
            "the child must drive the real server, not a stub: {frames:#?}"
        );
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "codeness-resume-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture root");
        dir
    }

    fn line(value: Value) -> String {
        format!("{value}\n")
    }

    /// A two-turn sidechain with one tool result, plus a replacement record.
    fn resume_fixture(root: &Path, preview: &str) -> PathBuf {
        let path = root.join("agent-1.jsonl");
        let body = [
            line(json!({
                "type": "user", "uuid": "u1", "parentUuid": Value::Null,
                "sessionId": "agent-1", "isSidechain": true, "agentId": "agent-1",
                "message": {"role": "user", "content": [{"type": "text", "text": "run it"}]}
            })),
            line(json!({
                "type": "assistant", "uuid": "a1", "parentUuid": "u1",
                "sessionId": "agent-1", "isSidechain": true, "agentId": "agent-1",
                "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "x"}}
                ]}
            })),
            line(json!({
                "type": "user", "uuid": "u2", "parentUuid": "a1",
                "sessionId": "agent-1", "isSidechain": true, "agentId": "agent-1",
                "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "original bytes"}
                ]}
            })),
            line(json!({
                "type": "content-replacement", "uuid": "r1",
                "sessionId": "agent-1", "agentId": "agent-1",
                "replacements": [
                    {"kind": "tool-result", "toolUseId": "toolu_1", "replacement": preview}
                ]
            })),
        ]
        .concat();
        std::fs::write(&path, body).expect("write fixture");
        path
    }

    #[test]
    fn bounded_child_resume_refuses_a_sparse_file_above_the_shared_cap() {
        let root = crate::test_support::tempdir();
        let path = root.path().join("agent-huge.jsonl");
        let size = crate::session_jsonl::MAX_TRANSCRIPT_READ_BYTES + 1;
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(size).unwrap();
        drop(file);
        let error = load_resumed_agent(&path, "agent-huge").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("agent-huge"), "{message}");
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains("read limit; it was not read"), "{message}");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
    }

    #[test]
    fn bounded_child_resume_keeps_strict_utf8_for_valid_and_truncated_records() {
        let root = crate::test_support::tempdir();
        let path = resume_fixture(root.path(), "preview");
        let original = std::fs::read(&path).unwrap();
        for tail in [b"\xff\n".as_slice(), b"\xe4\xb8".as_slice()] {
            let mut contents = original.clone();
            contents.extend_from_slice(tail);
            std::fs::write(&path, &contents).unwrap();
            let error = load_resumed_agent(&path, "agent-1").unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("valid UTF-8"), "{message}");
            assert!(message.contains(&path.display().to_string()), "{message}");
            assert_eq!(std::fs::read(&path).unwrap(), contents);
        }
        // A well-formed non-ASCII tool-result preview remains byte exact.
        let path = resume_fixture(root.path(), "é中🦀");
        let resumed = load_resumed_agent(&path, "agent-1").unwrap();
        assert_eq!(resumed.records[0].replacement, "é中🦀");
    }

    fn bounded_child_resume_write_oversized_prefix(path: &Path, invalid_utf8: bool) {
        use std::io::{Read as _, Write as _};
        let original = std::fs::read(path).unwrap();
        let mut file = std::fs::File::create(path).unwrap();
        std::io::copy(
            &mut std::io::repeat(b'x')
                .take(crate::session_jsonl::MAX_TRANSCRIPT_LINE_BYTES as u64 + 64),
            &mut file,
        )
        .unwrap();
        if invalid_utf8 {
            file.write_all(&[0xff]).unwrap();
        }
        file.write_all(b"\n").unwrap();
        file.write_all(&original).unwrap();
    }

    #[test]
    fn bounded_child_resume_quarantines_one_oversized_record_and_keeps_its_neighbours() {
        let root = crate::test_support::tempdir();
        let path = resume_fixture(root.path(), "preview");
        bounded_child_resume_write_oversized_prefix(&path, false);
        let transcript = read_transcript_strict(&path).unwrap();
        assert_eq!(transcript.stats.oversized_lines, 1);
        assert_eq!(transcript.quarantine.len(), 1);
        assert_eq!(transcript.quarantine[0].line, 1);
        assert!(transcript.quarantine[0].raw.is_empty());
        let resumed = load_resumed_agent(&path, "agent-1").unwrap();
        assert_eq!(resumed.messages.len(), 3);
        assert_eq!(resumed.records[0].replacement, "preview");
    }

    #[test]
    fn bounded_child_resume_invalid_utf8_inside_a_discarded_record_still_fails() {
        let root = crate::test_support::tempdir();
        let path = resume_fixture(root.path(), "preview");
        bounded_child_resume_write_oversized_prefix(&path, true);
        let error = load_resumed_agent(&path, "agent-1").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("valid UTF-8"), "{message}");
    }

    #[test]
    fn bounded_child_resume_keeps_pre_boundary_replacements_above_the_main_window_threshold() {
        let root = crate::test_support::tempdir();
        let path = resume_fixture(root.path(), "old-preview");
        let filler = "x".repeat(crate::session_jsonl::SKIP_PRECOMPACT_THRESHOLD as usize + 1);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(line(json!({"type":"tag", "tag":filler})).as_bytes())
            .unwrap();
        file.write_all(
            line(json!({
                "type":"system", "uuid":"boundary", "parentUuid":"u2",
                "sessionId":"agent-1", "agentId":"agent-1", "isSidechain":true,
                "subtype":"compact_boundary", "compactMetadata":{"trigger":"auto"}
            }))
            .as_bytes(),
        )
        .unwrap();
        file.write_all(
            line(json!({
                "type":"assistant", "uuid":"after", "parentUuid":"boundary",
                "sessionId":"agent-1", "agentId":"agent-1", "isSidechain":true,
                "message":{"role":"assistant", "content":"after compact"}
            }))
            .as_bytes(),
        )
        .unwrap();
        drop(file);
        assert!(
            std::fs::metadata(&path).unwrap().len()
                > crate::session_jsonl::SKIP_PRECOMPACT_THRESHOLD
        );
        let resumed = load_resumed_agent(&path, "agent-1").unwrap();
        assert_eq!(resumed.messages.len(), 4);
        assert_eq!(resumed.records.len(), 1);
        assert_eq!(resumed.records[0].replacement, "old-preview");
        assert!(
            matches!(resumed.messages[0].content.first(), Some(ContentBlock::Text(text)) if text == "run it")
        );
        assert!(
            matches!(resumed.messages[3].content.first(), Some(ContentBlock::Text(text)) if text == "after compact")
        );
    }

    #[test]
    fn a_resumed_transcript_keeps_sidechain_turns_and_records() {
        let root = temp_root("load");
        let path = resume_fixture(&root, "<persisted-output>preview</persisted-output>");
        let resumed = load_resumed_agent(&path, "agent-1").expect("load");
        assert_eq!(resumed.messages.len(), 3, "two turns plus the tool result");
        assert_eq!(resumed.messages[0].role, "user");
        assert_eq!(resumed.messages[1].role, "assistant");
        assert_eq!(resumed.messages[2].role, "user");
        assert_eq!(resumed.records.len(), 1);
        assert_eq!(resumed.records[0].tool_use_id, "toolu_1");
    }

    #[test]
    fn a_transcript_for_another_agent_is_not_resumed() {
        let root = temp_root("wrong-agent");
        let path = resume_fixture(&root, "preview");
        let error = load_resumed_agent(&path, "agent-2").expect_err("must not load");
        assert!(
            error
                .to_string()
                .contains("No transcript found for agent ID: agent-2"),
            "{error}"
        );
    }

    #[test]
    fn sidechain_records_win_over_the_parent_and_outer_ids_are_not_injected() {
        let root = temp_root("gap-fill");
        let path = resume_fixture(&root, "<persisted-output>sidechain</persisted-output>");
        let resumed = load_resumed_agent(&path, "agent-1").expect("load");
        let parent = BTreeMap::from([
            (
                "toolu_1".to_owned(),
                "<persisted-output>stale parent</persisted-output>".to_owned(),
            ),
            (
                "toolu_orphan".to_owned(),
                "<persisted-output>not in the child</persisted-output>".to_owned(),
            ),
        ]);
        let state = reconstruct_resumed_state(Some(&parent), &resumed).expect("state");
        assert_eq!(
            state.replacements.get("toolu_1").map(String::as_str),
            Some("<persisted-output>sidechain</persisted-output>"),
            "a sidechain record outranks the parent's value"
        );
        assert!(
            !state.replacements.contains_key("toolu_orphan"),
            "an inherited id outside the resumed messages must not be injected"
        );
        assert!(state.seen_ids.contains("toolu_1"));
    }

    #[test]
    fn parent_inherited_replacements_fill_a_gap_byte_identically() {
        let root = temp_root("inherited");
        // No content-replacement entry: the fork inherited this replacement at
        // first run, which legacy never persists to the sidechain.
        let path = root.join("agent-1.jsonl");
        let body = [
            line(json!({
                "type": "assistant", "uuid": "a1", "parentUuid": Value::Null,
                "sessionId": "agent-1", "isSidechain": true, "agentId": "agent-1",
                "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "x"}}
                ]}
            })),
            line(json!({
                "type": "user", "uuid": "u2", "parentUuid": "a1",
                "sessionId": "agent-1", "isSidechain": true, "agentId": "agent-1",
                "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "original bytes"}
                ]}
            })),
        ]
        .concat();
        std::fs::write(&path, body).expect("write fixture");
        let resumed = load_resumed_agent(&path, "agent-1").expect("load");
        let preview = "<persisted-output>\nOutput too large\n</persisted-output>";
        let parent = BTreeMap::from([("toolu_1".to_owned(), preview.to_owned())]);
        let mut state = reconstruct_resumed_state(Some(&parent), &resumed).expect("state");
        let mut messages = resumed.messages.clone();
        let records = apply_resumed_budget(&mut messages, &mut state, &ResumeBudget::default());
        assert!(
            records.is_empty(),
            "a re-applied preview is not a new decision"
        );
        let applied = messages
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|block| match block {
                ContentBlock::ToolResult(result) => Some(result.content.as_str()),
                _ => None,
            })
            .expect("tool result");
        assert_eq!(
            applied, preview,
            "the exact inherited bytes must reach the resumed wire"
        );
    }

    #[test]
    fn a_resumed_agent_sees_the_same_preview_bytes() {
        let root = temp_root("preview");
        let preview = "<persisted-output>sidechain</persisted-output>";
        let path = resume_fixture(&root, preview);
        let resumed = load_resumed_agent(&path, "agent-1").expect("load");
        let mut state = reconstruct_resumed_state(Some(&BTreeMap::new()), &resumed).expect("state");
        let mut messages = resumed.messages.clone();
        // A one-byte budget would re-persist the original if the record were
        // not re-applied.
        let budget = ResumeBudget {
            limit: 1,
            skip_tool_names: BTreeSet::new(),
            tool_results_dir: Some(root.clone()),
        };
        let records = apply_resumed_budget(&mut messages, &mut state, &budget);
        assert!(records.is_empty(), "the decision was already made");
        let applied = messages
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|block| match block {
                ContentBlock::ToolResult(result) => Some(result.content.as_str()),
                _ => None,
            })
            .expect("tool result");
        assert_eq!(applied, preview);
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy() == "toolu_1.txt")
            .collect();
        assert!(
            leftovers.is_empty(),
            "re-application must not write a second file"
        );
    }

    #[test]
    fn content_replacement_entries_round_trip_through_the_transcript() {
        let root = temp_root("round-trip");
        let path = root.join("agent-7.jsonl");
        let mut chain = TranscriptChain::open(root.clone(), path.clone(), None, "agent-7");
        chain
            .append_text(EntryKind::User, "user", "hello", &root)
            .expect("append turn");
        chain
            .append_content_replacements(&[ToolResultReplacementRecord {
                tool_use_id: "toolu_9".to_owned(),
                replacement: "PREVIEW".to_owned(),
            }])
            .expect("append replacement");
        let resumed = load_resumed_agent(&path, "agent-7").expect("load");
        assert_eq!(
            resumed.records,
            vec![ToolResultReplacementRecord {
                tool_use_id: "toolu_9".to_owned(),
                replacement: "PREVIEW".to_owned(),
            }]
        );
    }

    #[test]
    fn the_metadata_sidecar_routes_a_resume_to_the_original_agent_type() {
        let root = temp_root("metadata");
        let path = root.join("agent-3.jsonl");
        let mut chain = TranscriptChain::open(root.clone(), path.clone(), None, "agent-3");
        chain
            .append_text(EntryKind::User, "user", "hello", &root)
            .expect("append turn");
        write_agent_metadata(&path, "explore", &root, None).unwrap();
        let resumed = load_resumed_agent(&path, "agent-3").expect("load");
        assert_eq!(resumed.agent_type.as_deref(), Some("explore"));
        assert!(resumed.execution.is_none(), "legacy sidecars keep their fallback");
    }

    #[test]
    fn a_resume_rejects_malformed_saved_execution_settings() {
        let root = crate::test_support::tempdir();
        let path = resume_fixture(root.path(), "preview");
        std::fs::write(
            agent_metadata_path(&path),
            json!({"agentType":"reviewer", "execution":{"model":17}}).to_string(),
        )
        .unwrap();
        let error = load_resumed_agent(&path, "agent-1").unwrap_err();
        assert!(format!("{error:#}").contains("invalid saved subagent execution settings"));
        assert!(format!("{error:#}").contains(&agent_metadata_path(&path).display().to_string()));
    }

    #[test]
    fn a_resume_accepts_missing_and_valid_legacy_metadata() {
        let root = crate::test_support::tempdir();
        let path = resume_fixture(root.path(), "preview");
        let absent = load_resumed_agent(&path, "agent-1").unwrap();
        assert!(absent.agent_type.is_none());
        assert!(absent.execution.is_none());
        std::fs::write(
            agent_metadata_path(&path),
            json!({"agentType":"reviewer", "cwd":root.path()}).to_string(),
        ).unwrap();
        let legacy = load_resumed_agent(&path, "agent-1").unwrap();
        assert_eq!(legacy.agent_type.as_deref(), Some("reviewer"));
        assert_eq!(legacy.cwd.as_deref(), Some(root.path()));
        assert!(legacy.execution.is_none());
    }

    #[test]
    fn the_three_legacy_filters_apply_to_resumed_messages() {
        let root = temp_root("filters");
        let path = root.join("agent-4.jsonl");
        let body = [
            // Unresolved tool_use: no tool_result anywhere.
            line(json!({
                "type": "assistant", "uuid": "a1", "parentUuid": Value::Null,
                "sessionId": "agent-4", "isSidechain": true, "agentId": "agent-4",
                "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_missing", "name": "Bash", "input": {}}
                ]}
            })),
            // Orphaned thinking-only turn.
            line(json!({
                "type": "assistant", "uuid": "a2", "parentUuid": "a1",
                "sessionId": "agent-4", "isSidechain": true, "agentId": "agent-4",
                "message": {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "sig"}
                ]}
            })),
            // Whitespace-only assistant turn.
            line(json!({
                "type": "assistant", "uuid": "a3", "parentUuid": "a2",
                "sessionId": "agent-4", "isSidechain": true, "agentId": "agent-4",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "  \n "}]}
            })),
            // A real turn that must survive.
            line(json!({
                "type": "assistant", "uuid": "a4", "parentUuid": "a3",
                "sessionId": "agent-4", "isSidechain": true, "agentId": "agent-4",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}]}
            })),
        ]
        .concat();
        std::fs::write(&path, body).expect("write fixture");
        let resumed = load_resumed_agent(&path, "agent-4").expect("load");
        assert_eq!(resumed.messages.len(), 1, "{:?}", resumed.messages);
        assert!(matches!(
            resumed.messages[0].content.first(),
            Some(ContentBlock::Text(text)) if text == "done"
        ));
    }

    #[test]
    fn a_toolsearch_result_counts_as_resolved_when_resuming() {
        // A `ToolSearch` answer is persisted as a `ToolReferences` block, which
        // the provider encodes as a `tool_result`. If the resume filter only
        // recognises `ToolResult`, this assistant turn looks unanswered and is
        // dropped — the resumed agent then loses the call it already made.
        let root = temp_root("resume-toolreferences");
        let path = root.join("agent-5.jsonl");
        let body = [
            line(json!({
                "type": "user", "uuid": "u1", "parentUuid": Value::Null,
                "sessionId": "agent-5", "isSidechain": true, "agentId": "agent-5",
                "message": {"role": "user", "content": [{"type": "text", "text": "find a tool"}]}
            })),
            line(json!({
                "type": "assistant", "uuid": "a1", "parentUuid": "u1",
                "sessionId": "agent-5", "isSidechain": true, "agentId": "agent-5",
                "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_search", "name": "ToolSearch",
                     "input": {"query": "read"}}
                ]}
            })),
            line(json!({
                "type": "user", "uuid": "u2", "parentUuid": "a1",
                "sessionId": "agent-5", "isSidechain": true, "agentId": "agent-5",
                "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_search",
                     "content": [{"type": "tool_reference", "tool_name": "Read"}]}
                ]}
            })),
            line(json!({
                "type": "assistant", "uuid": "a2", "parentUuid": "u2",
                "sessionId": "agent-5", "isSidechain": true, "agentId": "agent-5",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "found it"}]}
            })),
        ]
        .concat();
        std::fs::write(&path, body).expect("write fixture");
        let resumed = load_resumed_agent(&path, "agent-5").expect("load");
        assert!(
            resumed
                .messages
                .iter()
                .any(|message| message.content.iter().any(|block| matches!(
                    block,
                    ContentBlock::ToolUse(call) if call.id == "toolu_search"
                ))),
            "the resolved ToolSearch turn must survive resume: {:?}",
            resumed.messages
        );
    }

    #[test]
    fn resume_start_does_not_request_agent_summaries() {
        // `resumeAgent.ts:250-253` ORs three predicates into
        // `enableSummarization`. This binary can supply none of them: the two
        // build flags are hard false and the SDK opt-in has no init route, so
        // the resume path has no summary consumer to wire.
        let gate = crate::agent_summary::SummaryGateInputs::default();
        assert!(!crate::agent_summary::summarization_enabled(&gate));
    }
}

/// The session/agent hook set on the child path: whether a subagent's tool
/// calls fire the hooks the parent's do, and whether a hook's answer decides
/// them. Kept beside `tests` rather than inside it so the hook set's wiring has
/// its own home; the fixtures are the background-run helpers `tests` already
/// owns.
#[cfg(test)]
mod hook_tests {
    use super::tests::{
        RecordingHost, accept_or_stop, assistant_turn, attach_agent_task, background_handle,
        read_request, scripted_server, scripted_server_with_status_and_window, settings_for,
    };
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    // --- the session/agent hook set on the child path ------------------------

    /// A hook command that creates `sentinel` and prints nothing.
    ///
    /// The redirection lives inside a script file on purpose: `cmd /c type NUL
    /// > dest` with each word as its own argv entry is NOT a redirection (cmd
    /// receives a quoted `>` argument), and `copy` reports "1 file(s) copied."
    /// in this box's OEM code page, which the hook runner reads as strict UTF-8
    /// and rejects (`hook stdout read failed: stream did not contain valid
    /// UTF-8`). A silent script keeps the fixture about "the hook fired and
    /// allowed" rather than about the runner's stdout decoding.
    fn sentinel_command(dir: &Path, sentinel: &Path) -> crate::hooks::HookCommand {
        let dest = sentinel.to_string_lossy().into_owned();
        if cfg!(windows) {
            let name = sentinel
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "sentinel".to_owned());
            let script = dir.join(format!("sentinel-{name}.cmd"));
            std::fs::write(&script, format!("@copy /Y /B NUL \"{dest}\" >nul\r\n")).unwrap();
            crate::hooks::HookCommand::new(
                "cmd",
                ["/c".to_owned(), script.to_string_lossy().into_owned()],
            )
        } else {
            crate::hooks::HookCommand::new("touch", [dest])
        }
    }

    /// A hook command that prints one JSON decision document. The document goes
    /// into a script file so no quoting layer sits between the test and the hook
    /// process.
    fn decision_command(dir: &Path, decision: &str, reason: &str) -> crate::hooks::HookCommand {
        let body = json!({"decision": decision, "reason": reason}).to_string();
        if cfg!(windows) {
            let script = dir.join(format!("hook-{decision}.cmd"));
            std::fs::write(&script, format!("@echo {body}\r\n")).unwrap();
            crate::hooks::HookCommand::new(
                "cmd",
                ["/c".to_owned(), script.to_string_lossy().into_owned()],
            )
        } else {
            let script = dir.join(format!("hook-{decision}.sh"));
            std::fs::write(&script, format!("#!/bin/sh\nprintf '%s\\n' '{body}'\n")).unwrap();
            crate::hooks::HookCommand::new("sh", [script.to_string_lossy().into_owned()])
        }
    }

    /// The session hook set the runner fires through, with its config home
    /// pinned at the fixture: this test machine has a real `~/.claude` and
    /// `~/.doge`, so an unpinned hooks config would make the assertion about the
    /// operator's box as much as about the code.
    pub(super) fn fixture_hooks(dir: &Path) -> crate::hooks::ProcessHooks {
        crate::hooks::ProcessHooks::new().with_session_env_config(crate::hooks::SessionEnvConfig {
            config_home: dir.join("config-home"),
            platform_supported: false,
        })
    }

    fn background_done() -> Value {
        json!({
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 2, "output_tokens": 1}
        })
    }

    #[test]
    fn fresh_background_run_fires_subagent_stop_once_with_its_parent_facts() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let (base_url, server) = scripted_server(vec![background_done()]);
        let sentinel = dir.path().join("stop-hook-runs.txt");
        let command = if cfg!(windows) {
            format!(
                "[Console]::In.ReadToEnd() | Add-Content -LiteralPath '{}'",
                sentinel.to_string_lossy().replace('\'', "''")
            )
        } else {
            let path = sentinel.to_string_lossy().replace('\'', "'\"'\"'");
            format!("{{ cat; printf '\\n'; }} >> '{path}'")
        };
        let hooks = fixture_hooks(dir.path()).with_command(
            crate::hooks::HookEvent::SubagentStop,
            crate::hooks::HookCommand::shell_command(
                command,
                crate::hooks::HookShell::default_for_platform(),
            ),
        );
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, data_dir.clone()),
            Arc::new(RecordingHost::new("unused")),
            data_dir,
        );
        let tasks = BackgroundTasks::new(dir.path().join("tasks")).unwrap();
        let mut handle = background_handle(
            "agent-background-stop",
            dir.path().join("output.jsonl"),
            "run the task",
        );
        handle.hooks = Some(hooks);
        handle.parent_session_id = "session-background-parent".to_owned();
        handle.parent_transcript_path = dir
            .path()
            .join("parent.jsonl")
            .to_string_lossy()
            .into_owned();
        attach_agent_task(&tasks, &handle.agent_id, &handle.prompt);

        runner
            .spawn_background(&handle, &tasks)
            .unwrap()
            .join()
            .unwrap();

        let records = std::fs::read_to_string(&sentinel).unwrap();
        assert_eq!(
            records.lines().count(),
            1,
            "the stop phase runs exactly once per completed background run"
        );
        let payload: Value = serde_json::from_str(records.trim()).unwrap();
        assert_eq!(payload["hook_event_name"], "SubagentStop");
        assert_eq!(payload["session_id"], "session-background-parent");
        assert_eq!(
            payload["transcript_path"],
            handle.parent_transcript_path.as_str()
        );
        assert_eq!(payload["agent_id"], handle.agent_id.as_str());
        assert_eq!(payload["agent_type"], handle.agent_type.as_str());
        assert_eq!(payload["last_assistant_message"], "done");
        assert!(
            payload["agent_transcript_path"]
                .as_str()
                .unwrap()
                .ends_with("agent-background-stop.jsonl")
        );
        let task = tasks.get(&handle.agent_id).unwrap();
        assert_eq!(task.status, "completed");
        assert_eq!(task.result.as_deref(), Some("done"));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn a_blocking_background_stop_hook_keeps_the_completed_report() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let (base_url, server) = scripted_server(vec![background_done()]);
        let command = if cfg!(windows) {
            "[Console]::Error.Write('stop hook blocked'); exit 2".to_owned()
        } else {
            "printf 'stop hook blocked' >&2; exit 2".to_owned()
        };
        let hooks = fixture_hooks(dir.path()).with_command(
            crate::hooks::HookEvent::SubagentStop,
            crate::hooks::HookCommand::shell_command(
                command,
                crate::hooks::HookShell::default_for_platform(),
            ),
        );
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, data_dir.clone()),
            Arc::new(RecordingHost::new("unused")),
            data_dir,
        );
        let tasks = BackgroundTasks::new(dir.path().join("tasks")).unwrap();
        let mut handle = background_handle(
            "agent-background-stop-failure",
            dir.path().join("output.jsonl"),
            "run the task",
        );
        handle.hooks = Some(hooks);
        attach_agent_task(&tasks, &handle.agent_id, &handle.prompt);

        runner
            .spawn_background(&handle, &tasks)
            .unwrap()
            .join()
            .unwrap();

        let task = tasks.get(&handle.agent_id).unwrap();
        assert_eq!(
            task.status, "completed",
            "a post-run hook failure must not discard a finished child"
        );
        let result = task.result.as_deref().unwrap_or_default();
        assert!(result.contains("done"), "{result}");
        assert!(
            result.contains("Warning: subagent stop hook failed"),
            "the failed stop hook must be visible on the report: {result}"
        );
        assert!(
            result.contains("stop hook blocked"),
            "the hook's own error must survive: {result}"
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }

    /// Settlement (TOOL-04): a PostToolUse hook failure after a tool has
    /// already executed must not discard the completed batch. The Write
    /// result lands in the child transcript, the unexecuted Read gets a
    /// synthesized not-executed failure, and only then does the run fail —
    /// the same ordering the parent loop guarantees in `ask_rich`.
    #[test]
    fn post_tool_hook_failure_preserves_completed_write_and_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let turn = json!({
            "content": [
                {"type": "text", "text": "writing"},
                {"type": "tool_use", "id": "toolu_w", "name": "Write", "input": {"file_path": "out.txt", "content": "hello"}},
                {"type": "tool_use", "id": "toolu_r", "name": "Read", "input": {"file_path": "out.txt"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        let (base_url, _server) = scripted_server(vec![turn]);
        let command = if cfg!(windows) {
            r#"Write-Output '{"decision":"block","reason":"settlement probe"}'"#.to_owned()
        } else {
            r#"printf '%s' '{"decision":"block","reason":"settlement probe"}'"#.to_owned()
        };
        let hooks = fixture_hooks(dir.path()).with_command(
            crate::hooks::HookEvent::PostToolUse,
            crate::hooks::HookCommand::shell_command(
                command,
                crate::hooks::HookShell::default_for_platform(),
            ),
        );
        let host = Arc::new(RecordingHost::new("wrote-the-file"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, data_dir.clone()),
            host.clone(),
            data_dir,
        )
        .with_process_hooks(hooks);
        let mut request =
            background_handle("agent-settlement", dir.path().join("output.jsonl"), "write then read")
                .request;
        request.tools = vec!["Write".to_owned(), "Read".to_owned()];
        let transcript_path = runner.transcript_path(&request);

        let outcome = runner.run(&request);
        assert!(
            outcome.is_err(),
            "the post-hook block must still fail the run: {outcome:?}"
        );
        let transcript = std::fs::read_to_string(&transcript_path).unwrap_or_default();
        assert!(
            transcript.contains("wrote-the-file"),
            "completed Write result must survive settlement: {transcript}"
        );
        assert!(
            transcript.contains("not executed"),
            "unexecuted Read must get a synthesized placeholder: {transcript}"
        );
        let calls = host.calls.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(calls.len(), 1, "Read must never execute: {calls:?}");
        assert_eq!(calls[0].name, "Write");
    }

    /// Legacy's child fires the session hook set: `runAgent` hands the child
    /// `toolUseContext.options.hooks` (`runAgent.ts:449`) and every
    /// `execute*Hooks` call reads the process-global session store, so a
    /// subagent's `PreToolUse` is the parent's hook set. The background executor
    /// used to clone a runner with no hook set at all, so nothing fired on the
    /// detached thread.
    ///
    /// Asserted on the file the hook creates from the BACKGROUND thread — not on
    /// a `ProcessHooks` field — because "carried the set" and "fired the set"
    /// are different claims and only the second is parity. The Bash matcher is
    /// the control: the child calls Read, so a hook gated on another tool name
    /// must stay silent.
    #[test]
    fn a_background_run_fires_the_session_pre_tool_use_hook_set() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let (base_url, server) = scripted_server(vec![assistant_turn(), background_done()]);
        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let read_sentinel = dir.path().join("read-fired.txt");
        let bash_sentinel = dir.path().join("bash-fired.txt");
        // `with_command` routes through `set_command`, which CLEARS the event's
        // list, so two `PreToolUse` hooks need `add_command` for the second.
        let mut hooks = fixture_hooks(dir.path());
        hooks.add_command(
            crate::hooks::HookEvent::PreToolUse,
            sentinel_command(dir.path(), &read_sentinel).matcher("Read"),
        );
        hooks.add_command(
            crate::hooks::HookEvent::PreToolUse,
            sentinel_command(dir.path(), &bash_sentinel).matcher("Bash"),
        );
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, data_dir.clone()),
            host.clone(),
            data_dir,
        )
        .with_process_hooks(hooks);
        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        let output_file = dir.path().join("agent-output").join("agent-hooked.json");
        let handle = background_handle("agent-hooked", output_file, "read x");
        attach_agent_task(&tasks, "agent-hooked", "read x");

        let run = runner.spawn_background(&handle, &tasks).unwrap();
        run.join().expect("the background thread must not panic");

        assert!(
            read_sentinel.is_file(),
            "the background run's Read call must fire the session PreToolUse hook"
        );
        assert!(
            !bash_sentinel.is_file(),
            "the hook matcher gates it: the child called Read, never Bash"
        );
        let transcript = std::fs::read_to_string(&handle.output_file).unwrap_or_default();
        let calls = host.calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            1,
            "the hook runs, it does not replace the call; transcript:\n{transcript}"
        );
        drop(calls);
        assert_eq!(tasks.get("agent-hooked").unwrap().status, "completed");
        assert_eq!(
            server.join().unwrap().len(),
            2,
            "the hooked run still drives the full two-turn loop"
        );
    }

    /// The same fixture with no hook set: nothing fires. Without this half,
    /// "the hook fired" and "a file appeared for another reason" are the same
    /// observation.
    #[test]
    fn a_background_run_without_a_hook_set_fires_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let (base_url, server) = scripted_server(vec![assistant_turn(), background_done()]);
        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let sentinel = dir.path().join("read-fired.txt");
        // Build the command, then deliberately do NOT install it on the runner.
        assert!(!sentinel_command(dir.path(), &sentinel).program.is_empty());
        let runner =
            SubagentRunnerImpl::new(settings_for(base_url, data_dir.clone()), host, data_dir);
        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        let handle = background_handle(
            "agent-unhooked",
            dir.path().join("agent-output").join("agent-unhooked.json"),
            "read x",
        );
        attach_agent_task(&tasks, "agent-unhooked", "read x");

        let run = runner.spawn_background(&handle, &tasks).unwrap();
        run.join().expect("the background thread must not panic");

        assert!(!sentinel.is_file(), "no hook set means no hook fired");
        assert_eq!(tasks.get("agent-unhooked").unwrap().status, "completed");
        assert_eq!(server.join().unwrap().len(), 2);
    }

    /// A `PreToolUse` deny must DECIDE the call, not merely run: the child's
    /// tool is never executed and the blocked result reaches the next provider
    /// request. A hook that fires but whose answer is dropped would still pass
    /// the sentinel test above, so this is the assertion that pins the
    /// composition (`toolHooks.ts:332-433`).
    #[test]
    fn a_denying_pre_tool_use_hook_stops_a_background_child_call() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let (base_url, server) = scripted_server(vec![assistant_turn(), background_done()]);
        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let hooks = fixture_hooks(dir.path()).with_command(
            crate::hooks::HookEvent::PreToolUse,
            decision_command(dir.path(), "deny", "lane-w3g-deny"),
        );
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, data_dir.clone()),
            host.clone(),
            data_dir,
        )
        .with_process_hooks(hooks);
        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        let handle = background_handle(
            "agent-denied",
            dir.path().join("agent-output").join("agent-denied.json"),
            "read x",
        );
        attach_agent_task(&tasks, "agent-denied", "read x");

        let run = runner.spawn_background(&handle, &tasks).unwrap();
        run.join()
            .expect("a hook denial is a tool result, not a crash");

        assert!(
            host.calls.lock().unwrap().is_empty(),
            "the denied call must never reach the tool host"
        );
        let requests = server.join().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "the run continues with the blocked result as the tool answer"
        );
        assert!(
            requests[1].contains("tool blocked by hook"),
            "the deny reaches the model as a blocked tool result:\n{}",
            requests[1]
        );
        assert!(
            requests[1].contains("lane-w3g-deny"),
            "the hook's own reason is carried, not a generic message:\n{}",
            requests[1]
        );
        assert_eq!(tasks.get("agent-denied").unwrap().status, "completed");
    }

    // --- the resumed run's frontmatter hooks ---------------------------------

    /// A resumed in-process agent must re-register its own frontmatter hooks
    /// before the new turn runs.
    ///
    /// Legacy reaches them through the same `runAgent`
    /// (`resumeAgent.ts:141-178` → `runAgent.ts:557-575`), and cannot inherit
    /// them from the prior run: that run cleared them on exit
    /// (`clearSessionHooks(rootSetAppState, agentId)`, `runAgent.ts:816-822`).
    /// Asserted on the file the hook writes from the DETACHED worker thread,
    /// through the production `resume_background` entry point — so this fails
    /// if the registration is merely stored and never folded into the hook set
    /// the resumed child fires through.
    #[test]
    fn a_resumed_run_re_registers_the_agents_frontmatter_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let agent_id = "agent-resume-hooked";
        let sentinel = dir.path().join("resume-fired.txt");
        // Frontmatter command hooks run through the platform shell
        // (`HookShell::default_for_platform`), so the command text is the
        // shell's own.
        let command = if cfg!(windows) {
            format!(
                "$null = New-Item -ItemType File -Force -Path '{}'",
                sentinel.display()
            )
        } else {
            format!("touch '{}'", sentinel.display())
        };
        let agent_md = dir.path().join("reviewer.md");
        // The command is a PLAIN scalar on one line, not the `>-` folded block
        // this fixture used to carry. `rust/skills.rs::parse_hooks_block` is a
        // hand-rolled reader with no block-scalar support (folded `>-` or
        // literal `|`), where legacy parses frontmatter with a real `yaml`
        // parser (`src/utils/yaml.ts:9-15`). A folded block therefore reached
        // the hook executor as the literal string `>-`, PowerShell failed on
        // it, and the sentinel was never created — the test failed on the
        // assertion, not on the behaviour under test. The claim is "the
        // resumed child fires the definition's frontmatter hook", and a plain
        // scalar states exactly that. The parser gap itself is reported, not
        // papered over: `rust/skills.rs` is outside this lane.
        std::fs::write(
            &agent_md,
            format!(
                "---\nname: reviewer\ndescription: Reviews code\nhooks:\n  PreToolUse:\n\
                 \x20   - matcher: Read\n      hooks:\n        - type: command\n          command: {command}\n\
                 ---\nYou review."
            ),
        )
        .unwrap();
        let definition =
            crate::agents::parse_agent_markdown(&agent_md, crate::agents::AgentSource::Project)
                .unwrap();
        assert!(definition.hooks.is_some(), "the fixture must carry hooks");

        // A frontmatter `command` hook fires between the two scripted turns, so
        // the gap covers PowerShell startup (~2.9 s here). The default 2 s
        // settle window would refuse the second request and push the run into
        // its retry budget — a hang, not a failure.
        let (base_url, server) = scripted_server_with_status_and_window(
            [(200, assistant_turn()), (200, background_done())].into(),
            Duration::from_secs(30),
        );
        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, data_dir.clone()),
            host.clone(),
            data_dir,
        )
        .with_process_hooks(fixture_hooks(dir.path()));
        // The transcript a resume loads is the sidechain the original run
        // wrote; the sidecar routes the resume back to `reviewer`.
        let transcript = agent_transcript_path_for(&runner.native_root(), &cwd, agent_id);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let body = [
            json!({
                "type": "user", "uuid": "u1", "parentUuid": Value::Null,
                "sessionId": agent_id, "isSidechain": true, "agentId": agent_id,
                "message": {"role": "user", "content": [{"type": "text", "text": "first pass"}]}
            }),
            json!({
                "type": "assistant", "uuid": "a1", "parentUuid": "u1",
                "sessionId": agent_id, "isSidechain": true, "agentId": agent_id,
                "message": {"role": "assistant", "content": [{"type": "text", "text": "first done"}]}
            }),
        ]
        .iter()
        .map(|entry| format!("{entry}\n"))
        .collect::<String>();
        std::fs::write(&transcript, body).unwrap();
        write_agent_metadata(&transcript, "reviewer", &cwd, None).unwrap();

        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        attach_agent_task(&tasks, agent_id, "continue");
        let plan = AgentResumePlan {
            agent_id: agent_id.to_owned(),
            parent_tool_use_id: None,
            prompt: "continue".to_owned(),
            description: Some("bg test".to_owned()),
            roster: vec![definition],
            available_tools: vec!["Read".to_owned()],
            cwd,
            permission_mode: None,
            parent_session_id: "session-1".to_owned(),
            parent_transcript_path: dir
                .path()
                .join("parent.jsonl")
                .to_string_lossy()
                .into_owned(),
            parent_replacements: None,
            budget: ResumeBudget::default(),
            output_file: dir
                .path()
                .join("agent-output")
                .join(format!("{agent_id}.json")),
        };

        let run = runner.resume_background(&plan, &tasks).unwrap();
        run.join().expect("the resumed worker must not panic");

        assert!(
            sentinel.is_file(),
            "the resumed child's Read call must fire the definition's frontmatter PreToolUse hook"
        );
        assert_eq!(
            host.calls.lock().unwrap().len(),
            1,
            "the hook runs, it does not replace the resumed call"
        );
        let task = tasks.get(agent_id).unwrap();
        assert_eq!(
            task.status, "completed",
            "resumed task failed: error={:?} output={:?}",
            task.error, task.output_file
        );
        assert_eq!(
            server.join().unwrap().len(),
            2,
            "the resumed run still drives both scripted turns"
        );
    }

    /// The same registration on the materialised hook set: the caller's
    /// snapshot survives, the agent's `Stop` arrives as `SubagentStop`, and a
    /// second resume (a fresh set, as each resumed run gets) produces the same
    /// one registration rather than accumulating duplicates inside the set.
    #[test]
    fn a_resumed_run_merges_the_agents_frontmatter_stop_hook_as_subagent_stop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reviewer.md");
        std::fs::write(
            &path,
            "---\nname: reviewer\ndescription: Reviews code\nhooks:\n  Stop:\n\
             \x20   - hooks:\n          - type: command\n            command: echo reviewed\n\
             ---\nYou review.",
        )
        .unwrap();
        let definition =
            crate::agents::parse_agent_markdown(&path, crate::agents::AgentSource::Project)
                .unwrap();
        let parent = fixture_hooks(dir.path()).with_command(
            crate::hooks::HookEvent::SubagentStop,
            crate::hooks::HookCommand::new("parent-hook", Vec::<String>::new()),
        );

        let run_hooks = resumed_hook_set(Some(&parent), "agent-resumed", &definition)
            .expect("the frontmatter hooks must reach the resumed run");
        for _ in 0..2 {
            let commands = run_hooks.commands_for(crate::hooks::HookEvent::SubagentStop);
            assert_eq!(commands.len(), 2, "one registration per resume");
            assert_eq!(commands[0].program, "parent-hook");
            assert_eq!(
                commands[1].display_command.as_deref(),
                Some("echo reviewed")
            );
            assert!(
                run_hooks
                    .commands_for(crate::hooks::HookEvent::Stop)
                    .is_empty(),
                "a subagent triggers SubagentStop, never Stop"
            );
        }
        // The caller's own set is not mutated by the fold.
        assert_eq!(
            parent
                .commands_for(crate::hooks::HookEvent::SubagentStop)
                .len(),
            1
        );

        // A definition without a hook document (or one that fails to parse)
        // leaves the caller's set exactly as it was.
        let plain = crate::agents::parse_agent_markdown(
            &{
                let path = dir.path().join("plain.md");
                std::fs::write(
                    &path,
                    "---\nname: plain\ndescription: No hooks\n---\nPlain.",
                )
                .unwrap();
                path
            },
            crate::agents::AgentSource::Project,
        )
        .unwrap();
        let inherited = resumed_hook_set(Some(&parent), "agent-plain", &plain)
            .expect("the caller's snapshot is still the run's set");
        assert_eq!(
            inherited
                .commands_for(crate::hooks::HookEvent::SubagentStop)
                .len(),
            1
        );
    }

    // --- the resumed run's SubagentStart / SubagentStop ----------------------

    /// The resumed definition for the two lifecycle tests: a plain agent with no
    /// frontmatter hooks, so the only `SubagentStart`/`SubagentStop` commands in
    /// play are the ones the fixture installs on the runner's own set.
    fn lifecycle_definition(dir: &Path) -> AgentDefinition {
        let path = dir.join("lifecycle.md");
        std::fs::write(
            &path,
            "---\nname: lifecycle\ndescription: Resumes with lifecycle hooks\n---\nResume me.",
        )
        .unwrap();
        crate::agents::parse_agent_markdown(&path, crate::agents::AgentSource::Project).unwrap()
    }

    /// Drive a fresh request, change the parent and definition, then resume
    /// through the production background entry point and inspect both wires.
    fn resumed_execution_requests(
        original_effort: Option<&str>,
        new_environment_effort: Option<&str>,
        parent_hard_close: bool,
    ) -> Vec<Value> {
        resumed_execution_requests_with_deployment(
            original_effort,
            new_environment_effort,
            parent_hard_close,
            "child-original-model",
        )
    }

    fn resumed_execution_requests_with_deployment(
        original_effort: Option<&str>,
        new_environment_effort: Option<&str>,
        parent_hard_close: bool,
        deployment: &str,
    ) -> Vec<Value> {
        let _serial = crate::test_support::process_env_guard();
        let _restore = crate::test_support::EnvGuard::remove(&[
            "CLAUDE_CODE_EFFORT_LEVEL",
            "CLAUDE_CODE_DISABLE_THINKING",
            "CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING",
            "CLAUDE_CODE_MODEL_CAPABILITIES",
            "CLAUDE_CODE_EXTRA_BODY",
            "CLAUDE_CODE_SUBAGENT_MODEL",
            "MAX_THINKING_TOKENS",
            "CODENESS_LEGACY_MODEL_MIGRATION",
        ]);
        // Give the saved numeric budget a visible wire representation even
        // for a custom model whose default might otherwise be adaptive.
        unsafe { std::env::set_var("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING", "1") };
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let (base_url, server) = scripted_server_with_status_and_window(
            vec![(200, background_done()), (200, background_done())],
            Duration::from_secs(20),
        );
        let mut settings = settings_for(base_url, data_dir.clone());
        settings.max_tokens = Some(8192);
        let routes = AgentModelRoutes::from_settings(
            &json!({"modelSelection":{"quality":deployment}}),
            &settings,
        );
        let mut runner = SubagentRunnerImpl::new(
            settings,
            Arc::new(RecordingHost::new("unused")),
            data_dir,
        ).with_model_routes(routes);
        runner.set_parent_turn("parent-before".into(), &RichOptions {
            thinking_mode: Some("enabled".into()),
            thinking_budget_tokens: Some(1024),
            ..Default::default()
        });
        let agent_id = "agent-resume-execution";
        let mut initial = background_handle(agent_id, dir.path().join("unused"), "first").request;
        initial.agent_type = "lifecycle".into();
        initial.cwd = cwd.clone();
        initial.model = None;
        initial.model_tier = Some(ModelTier::Quality);
        initial.effort = original_effort.map(str::to_owned);
        runner.run(&initial).unwrap();

        runner.set_parent_turn("parent-after".into(), &RichOptions {
            thinking_mode: Some(if parent_hard_close { "disabled" } else { "adaptive" }.into()),
            reasoning_effort: Some("low".into()),
            ..Default::default()
        });
        // Neither a later tier mapping nor an alias that happens to match the
        // saved deployment may reinterpret that deployment during resume.
        let mut changed = json!({"modelSelection":{"quality":"changed-tier"}});
        changed["modelAliases"] = json!({});
        changed["modelAliases"][deployment] = json!("changed-alias");
        runner.model_routes = AgentModelRoutes::from_settings(&changed, &runner.settings);
        if let Some(effort) = new_environment_effort {
            unsafe { std::env::set_var("CLAUDE_CODE_EFFORT_LEVEL", effort) };
        }
        let mut definition = lifecycle_definition(dir.path());
        definition.model = Some("definition-after".into());
        definition.effort = Some("low".into());
        let tasks = BackgroundTasks::new(dir.path().join("tasks")).unwrap();
        attach_agent_task(&tasks, agent_id, "continue");
        let plan = AgentResumePlan {
            agent_id: agent_id.into(),
            parent_tool_use_id: None,
            prompt: "continue".into(),
            description: None,
            roster: vec![definition],
            available_tools: vec!["Read".into()],
            cwd,
            permission_mode: None,
            parent_session_id: "session-1".into(),
            parent_transcript_path: String::new(),
            parent_replacements: None,
            budget: ResumeBudget::default(),
            output_file: tasks.output_path(agent_id),
        };
        runner.resume_background(&plan, &tasks).unwrap().join().unwrap();
        let task = tasks.get(agent_id).unwrap();
        assert_eq!(task.status, "completed", "{:?}", task.error);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        requests.iter().map(|request| {
            serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
        }).collect()
    }

    #[test]
    fn resumed_child_preserves_original_model_effort_and_thinking() {
        let requests = resumed_execution_requests(Some("high"), None, false);
        assert_eq!(requests[0]["model"], "child-original-model");
        assert_eq!(requests[0]["output_config"]["effort"], "high");
        assert_eq!(requests[0]["thinking"], json!({"type":"enabled", "budget_tokens":1024}));
        for key in ["model", "thinking", "output_config"] {
            assert_eq!(requests[1][key], requests[0][key], "resumed {key}");
        }
    }

    #[test]
    fn resumed_child_preserves_automatic_effort_after_definition_changes() {
        let requests = resumed_execution_requests(None, None, false);
        assert!(requests[0]["output_config"]["effort"].is_null());
        assert!(requests[1]["output_config"]["effort"].is_null());
        assert_eq!(requests[1]["model"], requests[0]["model"]);
        assert_eq!(requests[1]["thinking"], requests[0]["thinking"]);
    }

    #[test]
    fn resumed_child_keeps_reserved_family_deployment_selected_by_tier() {
        let requests = resumed_execution_requests_with_deployment(None, None, false, "haiku");
        assert_eq!(requests[0]["model"], "haiku");
        assert_eq!(requests[1]["model"], "haiku");
    }

    #[test]
    fn resumed_child_reapplies_environment_and_parent_hard_close() {
        for (environment, hard_close, expected) in [
            ("medium", false, Some("medium")),
            ("auto", false, None),
            ("high", true, None),
        ] {
            let requests = resumed_execution_requests(Some("high"), Some(environment), hard_close);
            assert_eq!(requests[1]["model"], requests[0]["model"]);
            assert_eq!(requests[1]["output_config"]["effort"].as_str(), expected);
            if hard_close {
                assert!(requests[1].get("thinking").is_none());
            } else {
                assert_eq!(requests[1]["thinking"], requests[0]["thinking"]);
            }
        }
    }

    /// Write the sidechain a resume loads, plus the metadata sidecar that routes
    /// it back to `agent_type`.
    fn lifecycle_transcript(
        runner: &SubagentRunnerImpl,
        cwd: &Path,
        agent_id: &str,
        agent_type: &str,
    ) {
        let transcript = agent_transcript_path_for(&runner.native_root(), cwd, agent_id);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let body = [
            json!({
                "type": "user", "uuid": "u1", "parentUuid": Value::Null,
                "sessionId": agent_id, "isSidechain": true, "agentId": agent_id,
                "message": {"role": "user", "content": [{"type": "text", "text": "first pass"}]}
            }),
            json!({
                "type": "assistant", "uuid": "a1", "parentUuid": "u1",
                "sessionId": agent_id, "isSidechain": true, "agentId": agent_id,
                "message": {"role": "assistant", "content": [{"type": "text", "text": "first done"}]}
            }),
        ]
        .iter()
        .map(|entry| format!("{entry}\n"))
        .collect::<String>();
        std::fs::write(&transcript, body).unwrap();
        write_agent_metadata(&transcript, agent_type, cwd, None).unwrap();
    }

    #[test]
    fn resumed_child_rejects_corrupt_metadata_before_initializing_a_provider() {
        // Include syntax truncation, non-object JSON, broken field types,
        // incomplete execution snapshots, invalid encoding, and a real read
        // error (a directory at the sidecar path). Only NotFound is a fallback.
        let invalid: &[Option<&[u8]>] = &[
            Some(br#"{"agentType":"lifecycle","execution":{"model":"saved""#),
            Some(b"null"),
            Some(b"[]"),
            Some(br#"["lifecycle",null,null]"#),
            Some(br#"{"agentType":17}"#),
            Some(br#"{"agentType":"lifecycle","execution":{"model":17}}"#),
            Some(br#"{"agentType":"lifecycle","execution":{}}"#),
            Some(br#"{"agentType":"lifecycle","execution":["saved",null,null,null]}"#),
            Some(&[0xff, 0xfe, 0xff]),
            None,
        ];
        for contents in invalid {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let initialized = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let runner = SubagentRunnerImpl::new(
                settings_for("http://127.0.0.1:1".into(), dir.path().join("data")),
                Arc::new(RecordingHost::new("unused")),
                dir.path().join("data"),
            ).with_client_factory({
                let initialized = initialized.clone();
                Arc::new(move || {
                    initialized.fetch_add(1, Ordering::SeqCst);
                    bail!("corrupt metadata must fail before provider construction")
                })
            });
            let agent_id = "agent-corrupt-metadata";
            lifecycle_transcript(&runner, &cwd, agent_id, "lifecycle");
            let transcript = agent_transcript_path_for(&runner.native_root(), &cwd, agent_id);
            let sidecar = agent_metadata_path(&transcript);
            let original_transcript = std::fs::read(&transcript).unwrap();
            match contents {
                Some(bytes) => std::fs::write(&sidecar, bytes).unwrap(),
                None => {
                    std::fs::remove_file(&sidecar).unwrap();
                    std::fs::create_dir(&sidecar).unwrap();
                }
            }
            let tasks = BackgroundTasks::new(dir.path().join("tasks")).unwrap();
            let plan = AgentResumePlan {
                agent_id: agent_id.into(),
                parent_tool_use_id: None,
                prompt: "continue".into(),
                description: None,
                roster: vec![lifecycle_definition(dir.path())],
                available_tools: vec!["Read".into()],
                cwd,
                permission_mode: None,
                parent_session_id: "session-1".into(),
                parent_transcript_path: String::new(),
                parent_replacements: None,
                budget: ResumeBudget::default(),
                output_file: tasks.output_path(agent_id),
            };
            let error = runner.resume_background(&plan, &tasks).err()
                .expect("invalid sidecar must fail synchronously at the resume entry point");
            assert!(format!("{error:#}").contains(&sidecar.display().to_string()), "{error:#}");
            assert_eq!(initialized.load(Ordering::SeqCst), 0);
            assert!(tasks.get(agent_id).is_none());
            assert!(!plan.output_file.exists());
            assert_eq!(std::fs::read(&transcript).unwrap(), original_transcript);
        }
    }

    #[test]
    fn resumed_child_enforces_current_allowlist_before_a_provider_request() {
        for kind in [crate::api::ProviderKind::Anthropic, crate::api::ProviderKind::OpenAiChat] {
            assert_resumed_child_current_allowlist(kind);
        }
    }

    fn assert_resumed_child_current_allowlist(kind: crate::api::ProviderKind) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = mpsc::channel();
        // A regression that sends still receives a finite successful response,
        // then fails the request-count/status assertions instead of hanging in
        // retries. Correct policy rejection sends no request and stops at once.
        let server = thread::spawn(move || {
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(15) {
                if stopped.try_recv().is_ok() {
                    return 0;
                }
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_nonblocking(false).unwrap();
                        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                        let _ = read_request(&mut socket);
                        let payload = if kind.is_anthropic_messages() {
                            background_done()
                        } else {
                            json!({"choices":[{"message":{"content":"unexpected request"},"finish_reason":"stop"}]})
                        }.to_string();
                        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()).unwrap();
                        return 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("provider probe accept failed: {error}"),
                }
            }
            0
        });
        let mut settings = settings_for(base_url, dir.path().join("data"));
        settings.provider = Some(kind);
        settings.api_format = if kind.is_anthropic_messages() {
            crate::config::ApiFormat::Anthropic
        } else {
            crate::config::ApiFormat::Openai
        };
        let mut policy = json!({
            "availableModels":["AllowedDeployment"],
            "modelAliases":{"BlockedDeployment":"AllowedDeployment"}
        });
        if !kind.is_anthropic_messages() {
            policy["modelOverrides"] = json!({"BlockedDeployment":"AllowedDeployment"});
        }
        let routes = AgentModelRoutes::from_settings(
            &policy,
            &settings,
        );
        let runner = SubagentRunnerImpl::new(
            settings,
            Arc::new(RecordingHost::new("unused")),
            dir.path().join("data"),
        ).with_model_routes(routes);
        runner.set_parent_turn("current-parent".into(), &RichOptions::default());
        let agent_id = "agent-resume-blocked";
        lifecycle_transcript(&runner, &cwd, agent_id, "lifecycle");
        let transcript = agent_transcript_path_for(&runner.native_root(), &cwd, agent_id);
        write_agent_metadata(&transcript, "lifecycle", &cwd, Some(&ParentTurn {
            model: Some("BlockedDeployment".into()),
            ..Default::default()
        })).unwrap();
        let tasks = BackgroundTasks::new(dir.path().join("tasks")).unwrap();
        attach_agent_task(&tasks, agent_id, "continue");
        let plan = AgentResumePlan {
            agent_id: agent_id.into(),
            parent_tool_use_id: None,
            prompt: "continue".into(),
            description: None,
            roster: vec![lifecycle_definition(dir.path())],
            available_tools: vec!["Read".into()],
            cwd,
            permission_mode: None,
            parent_session_id: "session-1".into(),
            parent_transcript_path: String::new(),
            parent_replacements: None,
            budget: ResumeBudget::default(),
            output_file: tasks.output_path(agent_id),
        };
        let run = runner.resume_background(&plan, &tasks);
        let joined = run.map(|run| run.join());
        let _ = stop.send(());
        let requests = server.join().unwrap();
        joined.unwrap().unwrap();
        let task = tasks.get(agent_id).unwrap();
        assert_eq!(task.status, "failed");
        assert!(task.error.as_deref().is_some_and(|error| error.contains("not allowed by the session's model policy")), "{:?}", task.error);
        assert_eq!(requests, 0, "an alias to an allowed model cannot authorize the saved deployment");
    }

    /// `runAgent.ts:530-555`: every `runAgent` entry fires `SubagentStart`, and
    /// legacy's resume reaches it through the same function
    /// (`resumeAgent.ts:141-178`). A resumed background run that skipped it
    /// would silently drop a hook the fresh path fires.
    ///
    /// Three claims, all end-to-end through the production
    /// `resume_background` entry point:
    ///
    /// 1. the hook actually runs (the sentinel file exists);
    /// 2. it ran with a well-formed payload — the hook only arms itself when
    ///    `hook_event_name`, `agent_id` and the parent `session_id` are the
    ///    ones a resume should send, so a malformed document leaves the
    ///    sentinel absent;
    /// 3. its `additionalContext` reached the child: the transcript carries
    ///    legacy's one `hook_additional_context` meta line, in
    ///    `messages.ts:4121-4133` bytes.
    fn assert_resume_start_hook_cancellation(parent_shutdown: bool) {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let agent_id = if parent_shutdown {
            "agent-resume-start-parent-cancel"
        } else {
            "agent-resume-start-task-stop"
        };
        let definition = lifecycle_definition(dir.path());
        let provider_started = Arc::new(AtomicBool::new(false));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hook_url = format!("http://{}/hook", listener.local_addr().unwrap());
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let hook_server = thread::spawn(move || {
            let Some(mut socket) = accept_or_stop(&listener, Duration::from_secs(12)) else {
                return;
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let _ = read_request(&mut socket);
            let _ = arrived_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        let hooks = fixture_hooks(dir.path()).with_command(
            crate::hooks::HookEvent::SubagentStart,
            crate::hooks::HookCommand::http(hook_url, []).timeout(Duration::from_secs(20)),
        );
        let parent_cancel = CancellationToken::new();
        let (notify, notifications) = mpsc::channel();
        let runner = SubagentRunnerImpl::new(
            settings_for("http://127.0.0.1:1".to_owned(), data_dir.clone()),
            Arc::new(RecordingHost::new("unused")),
            data_dir,
        )
        .with_notification_sink(Arc::new(move |message| {
            let _ = notify.send(message.to_owned());
        }))
        .with_process_hooks(hooks)
        .with_client_factory({
            let provider_started = provider_started.clone();
            Arc::new(move || {
                provider_started.store(true, Ordering::Release);
                bail!("cancelled resume must not initialize a provider")
            })
        })
        .with_cancel({
            let token = parent_cancel.clone();
            Arc::new(move || token.is_cancelled())
        });
        lifecycle_transcript(&runner, &cwd, agent_id, "lifecycle");
        let tasks = BackgroundTasks::new(dir.path().join("tasks")).unwrap();
        let output_file = tasks.output_path(agent_id);
        // A real resume appends to the previous run's mirrored transcript.
        std::fs::copy(
            agent_transcript_path_for(&runner.native_root(), &cwd, agent_id),
            &output_file,
        )
        .unwrap();
        attach_agent_task(&tasks, agent_id, "continue");
        tasks.set_status(agent_id, "completed", None).unwrap();
        let mut replacement = crate::tools::RunningTask::new(
            agent_id.to_owned(),
            "local_agent",
            "resumed",
            "continue",
        );
        replacement.output_file = Some(output_file.clone());
        let reservation = tasks.reserve_agent_resume(replacement).unwrap();
        let plan = AgentResumePlan {
            agent_id: agent_id.to_owned(),
            parent_tool_use_id: None,
            prompt: "continue".to_owned(),
            description: Some("resume cancellation test".to_owned()),
            roster: vec![definition],
            available_tools: vec!["Read".to_owned()],
            cwd,
            permission_mode: None,
            parent_session_id: "session-1".to_owned(),
            parent_transcript_path: dir
                .path()
                .join("parent.jsonl")
                .to_string_lossy()
                .into_owned(),
            parent_replacements: None,
            budget: ResumeBudget::default(),
            output_file,
        };

        let run = runner.resume_background(&plan, &tasks).unwrap();
        let mut reservation = Some(reservation);
        if !parent_shutdown {
            reservation.take().unwrap().commit().unwrap();
        }
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("resume must return and start the hook on its worker");
        let status_before_cancel = tasks.get(agent_id).unwrap().status;
        let (finished_tx, finished_rx) = mpsc::channel();
        let joiner = thread::spawn(move || {
            let _ = finished_tx.send(run.join());
        });
        if parent_shutdown {
            parent_cancel.cancel();
        } else {
            tasks
                .stop(agent_id)
                .expect("TaskStop reaches resumed worker");
        }
        let finished = finished_rx.recv_timeout(Duration::from_secs(3));
        let _ = release_tx.send(());
        hook_server.join().unwrap();
        joiner.join().unwrap();
        finished
            .expect("worker must leave the gated start hook before release")
            .expect("worker thread must not panic");
        assert_eq!(status_before_cancel, "running");
        assert_eq!(tasks.get(agent_id).unwrap().status, "killed");
        if let Some(reservation) = reservation {
            // Parent shutdown can finish the worker before SendMessage commits.
            reservation
                .commit()
                .expect("terminal worker keeps the reservation");
            assert_eq!(tasks.get(agent_id).unwrap().status, "killed");
        }
        assert!(
            !provider_started.load(Ordering::Acquire),
            "cancel prevents provider initialization"
        );
        let messages: Vec<_> = notifications.try_iter().collect();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("<status>killed</status>"));
        assert!(
            !messages[0].contains("<result>"),
            "no output from this run: {}",
            messages[0]
        );
        assert!(!messages[0].contains("<usage>"));
        assert!(
            std::fs::read_to_string(&plan.output_file)
                .unwrap()
                .contains("first done")
        );
        assert!(
            tasks.remove(agent_id).unwrap(),
            "the reservation and worker are released"
        );
    }

    #[test]
    fn task_stop_interrupts_a_resumed_subagent_start_hook() {
        assert_resume_start_hook_cancellation(false);
    }

    #[test]
    fn parent_shutdown_interrupts_a_resumed_subagent_start_hook() {
        assert_resume_start_hook_cancellation(true);
    }

    #[test]
    fn a_resumed_run_fires_subagent_start() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let agent_id = "agent-resume-start";
        let sentinel = dir.path().join("start-fired.txt");
        let definition = lifecycle_definition(dir.path());
        // The hook reads its stdin payload (the only place the document exists),
        // arms the sentinel only for a well-formed `SubagentStart` for THIS
        // agent, then prints one JSON decision document carrying
        // `additionalContext` — the shape `agents.rs`'s own
        // `subagent_start_hooks_inject_context_into_the_request` uses. It runs
        // through `HookShell::default_for_platform`, i.e. the same wrapper a
        // user's `settings.json` command gets.
        let command = if cfg!(windows) {
            format!(
                "$j = [Console]::In.ReadToEnd() | ConvertFrom-Json; \
                 if ($j.hook_event_name -eq 'SubagentStart' -and $j.agent_id -eq '{agent_id}' -and $j.session_id -eq 'session-1') \
                 {{ $null = New-Item -ItemType File -Force -Path '{}' }}; \
                 Write-Output '{{\"hookSpecificOutput\":{{\"hookEventName\":\"SubagentStart\",\"additionalContext\":\"respect the style guide\"}}}}'",
                sentinel.display()
            )
        } else {
            format!(
                "cat > /dev/null; touch '{}'; \
                 printf '%s\\n' '{{\"hookSpecificOutput\":{{\"hookEventName\":\"SubagentStart\",\"additionalContext\":\"respect the style guide\"}}}}'",
                sentinel.display()
            )
        };
        let (base_url, server) = scripted_server_with_status_and_window(
            [(200, assistant_turn()), (200, background_done())].into(),
            Duration::from_secs(30),
        );
        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let hooks = fixture_hooks(dir.path()).with_command(
            crate::hooks::HookEvent::SubagentStart,
            crate::hooks::HookCommand::shell_command(
                command,
                crate::hooks::HookShell::default_for_platform(),
            ),
        );
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, data_dir.clone()),
            host.clone(),
            data_dir,
        )
        .with_process_hooks(hooks);
        lifecycle_transcript(&runner, &cwd, agent_id, "lifecycle");

        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        attach_agent_task(&tasks, agent_id, "continue");
        let plan = AgentResumePlan {
            agent_id: agent_id.to_owned(),
            parent_tool_use_id: None,
            prompt: "continue".to_owned(),
            description: Some("bg test".to_owned()),
            roster: vec![definition],
            available_tools: vec!["Read".to_owned()],
            cwd,
            permission_mode: None,
            parent_session_id: "session-1".to_owned(),
            parent_transcript_path: dir
                .path()
                .join("parent.jsonl")
                .to_string_lossy()
                .into_owned(),
            parent_replacements: None,
            budget: ResumeBudget::default(),
            output_file: dir
                .path()
                .join("agent-output")
                .join(format!("{agent_id}.json")),
        };

        let run = runner.resume_background(&plan, &tasks).unwrap();
        run.join().expect("the resumed worker must not panic");

        assert!(
            sentinel.is_file(),
            "the resumed run must fire the session SubagentStart hook with a payload \
             naming this agent"
        );
        assert_eq!(tasks.get(agent_id).unwrap().status, "completed");
        assert_eq!(
            server.join().unwrap().len(),
            2,
            "the lifecycle hook runs around the loop, it does not replace it"
        );
        // The context reached the child's own transcript as ONE meta turn in
        // `messages.ts:4121-4133` bytes, appended after the new prompt.
        let transcript = std::fs::read_to_string(agent_transcript_path_for(
            &runner.native_root(),
            &plan.cwd,
            agent_id,
        ))
        .expect("the resumed run writes its transcript");
        assert!(
            transcript.contains("SubagentStart hook additional context: respect the style guide"),
            "the hook's additionalContext must reach the resumed child:\n{transcript}"
        );
        assert!(
            transcript.contains("<system-reminder>"),
            "it arrives wrapped as a system reminder, like every hook context:\n{transcript}"
        );
    }

    /// `runAgent.ts:816-822` → `executeStopHooks(…, subagentId, …)`
    /// (`src/utils/hooks.ts:3651-3677`): the resumed child's `SubagentStop`
    /// batch runs when its loop ends, built from the parent session facts with
    /// this run's `agent_id` / `agent_type` and its own transcript path.
    ///
    /// The run is a single scripted turn with no tool call, so there is exactly
    /// one gap in which the hook can run — after the loop, before the task entry
    /// goes terminal. The assertion is on the file the hook writes, and on the
    /// task having actually completed (a hook that ran but crashed the worker
    /// would leave the entry `failed`).
    #[test]
    fn a_resumed_run_fires_subagent_stop_with_the_runs_facts() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let agent_id = "agent-resume-stop";
        let sentinel = dir.path().join("stop-fired.txt");
        let definition = lifecycle_definition(dir.path());
        // Arms only on a payload that names THIS agent, reports its own
        // transcript path and carries the last assistant message — the three
        // fields `stop_subagent` adds beyond the base document.
        let command = if cfg!(windows) {
            format!(
                "$j = [Console]::In.ReadToEnd() | ConvertFrom-Json; \
                 if ($j.hook_event_name -eq 'SubagentStop' -and $j.agent_id -eq '{agent_id}' \
                 -and $j.agent_type -eq 'lifecycle' -and $j.last_assistant_message -eq 'done' \
                 -and $j.agent_transcript_path -like '*{agent_id}.jsonl') \
                 {{ $null = New-Item -ItemType File -Force -Path '{}' }}",
                sentinel.display()
            )
        } else {
            format!("test \"$(cat)\" != \"\" && touch '{}'", sentinel.display())
        };
        let (base_url, server) = scripted_server_with_status_and_window(
            [(200, background_done())].into(),
            Duration::from_secs(30),
        );
        let host = Arc::new(RecordingHost::new("recorded:hello"));
        let hooks = fixture_hooks(dir.path()).with_command(
            crate::hooks::HookEvent::SubagentStop,
            crate::hooks::HookCommand::shell_command(
                command,
                crate::hooks::HookShell::default_for_platform(),
            ),
        );
        let runner = SubagentRunnerImpl::new(
            settings_for(base_url, data_dir.clone()),
            host.clone(),
            data_dir,
        )
        .with_process_hooks(hooks);
        lifecycle_transcript(&runner, &cwd, agent_id, "lifecycle");

        let tasks = BackgroundTasks::new(dir.path().join("tasks").join("list")).unwrap();
        attach_agent_task(&tasks, agent_id, "continue");
        let plan = AgentResumePlan {
            agent_id: agent_id.to_owned(),
            parent_tool_use_id: None,
            prompt: "continue".to_owned(),
            description: Some("bg test".to_owned()),
            roster: vec![definition],
            available_tools: Vec::new(),
            cwd,
            permission_mode: None,
            parent_session_id: "session-1".to_owned(),
            parent_transcript_path: dir
                .path()
                .join("parent.jsonl")
                .to_string_lossy()
                .into_owned(),
            parent_replacements: None,
            budget: ResumeBudget::default(),
            output_file: dir
                .path()
                .join("agent-output")
                .join(format!("{agent_id}.json")),
        };

        let run = runner.resume_background(&plan, &tasks).unwrap();
        run.join().expect("the stopped worker must not panic");

        assert!(
            sentinel.is_file(),
            "the resumed run must fire SubagentStop with this run's agent id, type, \
             last assistant message and transcript path"
        );
        assert_eq!(
            tasks.get(agent_id).unwrap().status,
            "completed",
            "a stop hook must not turn a finished run into a failure"
        );
        assert_eq!(
            server.join().unwrap().len(),
            1,
            "the stop batch runs after the loop, not instead of it"
        );
    }

    /// The context message the `SubagentStart` batch produces is appended
    /// **after** the new prompt, as one meta turn, and its bytes are legacy's:
    /// `wrapInSystemReminder("SubagentStart hook additional context: <joined
    /// with \n>")` (`messages.ts:4121-4133`). Also pins the empty-list guard:
    /// no contexts must produce no message.
    #[test]
    fn a_resumed_runs_subagent_start_context_is_one_meta_message_after_the_prompt() {
        assert_eq!(
            hook_context_message(&[]),
            None,
            "an empty batch must not push an empty message"
        );
        assert_eq!(
            hook_context_message(&["  ".to_owned()]),
            None,
            "a whitespace-only context is not a message either"
        );
        assert_eq!(
            hook_context_message(&["use tabs\n".to_owned(), "and short names".to_owned()])
                .as_deref(),
            Some(
                "<system-reminder>\nSubagentStart hook additional context: use tabs\nand short names\n</system-reminder>"
            ),
            "one reminder, entries joined with a single newline"
        );
    }
}
