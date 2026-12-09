//! Streaming tool executor: the port of
//! `src/services/tools/StreamingToolExecutor.ts` (530 lines).
//!
//! Legacy starts a tool the moment its `tool_use` block arrives in the
//! provider stream, instead of waiting for the whole assistant message. That
//! gives it three things the sequential Rust loop did not have:
//!
//! * **Concurrency with an explicit exclusivity rule.** A concurrency-safe call
//!   (legacy's `isConcurrencySafe(input)`; here [`crate::tools::is_parallel_batchable`])
//!   may run beside other concurrency-safe calls, up to four by default.
//!   Every other call runs alone:
//!   it can only start when nothing is executing, and once it starts no later
//!   call may begin (`StreamingToolExecutor.ts:129-151`).
//! * **Legacy completion order.** [`Self::next_action`] scans the calls in
//!   arrival order and yields whatever is ready. A call that is still executing
//!   does not hold back a later *completed* call **unless** that executing call
//!   is exclusive, in which case the scan stops there (`:412-440`). Progress is
//!   yielded immediately, before results, whatever the tool's status (`:417-422`).
//! * **A discard path.** After [`Self::discard`] the executor yields nothing at
//!   all (`:412-415`, `:453-456`), so an abandoned stream attempt cannot leak a
//!   `tool_result` for a `tool_use` the caller is about to tombstone.
//!
//! ## Shape
//!
//! Rust has no async generators, so the executor is a synchronous state machine
//! driven by its caller: [`Self::next_action`] hands back either a message to
//! yield or a [`ToolStart`] the caller must execute and report through
//! [`Self::complete`]. Concurrency is therefore the caller's choice of *where*
//! to run a `Start`: legacy's caller cannot choose (its worker is a promise),
//! ours can run a `Start` inline on the main thread or on a worker. The
//! executor only decides *whether* and *when* a call may start, which is the
//! part that carries legacy's semantics.
//!
//! Completions are posted through an internal channel, so a worker can report
//! from any thread while the driver keeps calling [`Self::next_action`]. The
//! generic `A` is the caller's per-call attachment (the Rust production path
//! uses it to carry a worker's [`crate::tools::LocalTools`] fork and its
//! `isMeta` notes back to the thread that owns the registry).
//!
//! ## Interrupts and discard
//!
//! * [`InterruptBehavior`] is legacy's `Tool.interruptBehavior()`. Only an
//!   `'interrupt'` signal (a new user message submitted while tools run)
//!   consults it: `'cancel'` calls answer `REJECT_MESSAGE`, `'block'` calls keep
//!   running and deliver their real result (`StreamingToolExecutor.ts:219-241`).
//!   The caller supplies the reason through [`StreamingToolExecutor::with_cancel_reason`];
//!   the older boolean [`StreamingToolExecutor::with_cancel`] means a plain
//!   abort, which cancels everything as legacy does.
//! * [`Self::discard`] has a live producer: the rich transport emits
//!   [`crate::api::RichEvent::StreamingFallback`] at the point legacy calls
//!   `onStreamingFallback` (`claude.ts:2647-2649`, `:2767-2769`), and the turn
//!   loop discards the failed stream attempt's batch (`query.ts:712-736`).
//!   Tool calls reach the queue while the stream is still arriving, because the
//!   transport now surfaces a completed `tool_use` block at
//!   `content_block_stop` — the same boundary at which legacy yields the
//!   assistant message (`claude.ts:2309-2372`).
//!
//! ## Known edges
//!
//! * Legacy's per-tool abort controller aborts a *running subprocess* on a
//!   sibling Bash error. The executor exposes the same signal as
//!   [`ToolStart::abort`] (an [`AtomicBool`] the runner folds into its
//!   cooperative cancellation predicate), because a Rust `ToolResult` cannot be
//!   interrupted from outside. A runner that never checks the flag runs to
//!   completion; its result is then replaced by the synthetic cancellation when
//!   [`Self::complete`] observes the abort.
//! ## Mid-stream starts
//!
//! [`Self::start_ready_safe`] is the seam that lets the stream consumer start a
//! concurrency-safe call as soon as its `tool_use` block closes, the moment
//! legacy's `processQueue()` runs from `addTool` (`StreamingToolExecutor.ts:121-123`).
//! It starts safe calls only and stops at the first *queued exclusive* call:
//! this port cannot run an exclusive call on a worker (it needs the thread that
//! owns the registry, prompts and hooks), so an exclusive call starts after the
//! turn returns and nothing behind it may jump ahead. Results keep their legacy
//! scan order because the caller drains them through [`Self::next_action`].
//!
//! ## Live progress
//!
//! [`Self::progress_reporter`] hands a running call a [`ProgressReporter`]: a
//! sendable handle that pushes into the same per-call progress queue as
//! [`Self::push_progress`] and [`Completion::progress`], throttled by the shared
//! [`crate::tty::ToolProgressState`] (one frame per key per 30 s). The queue is
//! drained by [`Self::next_action`] and [`Self::take_pending_progress`], so the
//! driver's existing `tool_progress` arm needs no second channel.
//!
//! ## Known edges
//!
//! * Legacy's per-tool abort controller aborts a *running subprocess* on a
//!   sibling Bash error. The executor exposes the same signal as
//!   [`ToolStart::abort`] (an [`AtomicBool`] the runner folds into its
//!   cooperative cancellation predicate), because a Rust `ToolResult` cannot be
//!   interrupted from outside. A runner that never checks the flag runs to
//!   completion; its result is then replaced by the synthetic cancellation when
//!   [`Self::complete`] observes the abort.
//! * An exclusive call still starts only after the provider turn returns. That
//!   is a scheduling difference, not a semantic one: it keeps legacy's
//!   exclusivity (nothing starts beside it) and arrival order (nothing behind a
//!   queued exclusive starts early), but it does not overlap the remaining
//!   provider frames the way legacy's promise does.
//! * Results are buffered until the caller drains them after the turn. The
//!   provider stream itself is therefore not where a safe result is *observed*;
//!   its execution and progress can be. Legacy yields results from
//!   `getCompletedResults()` inside its stream loop.
//! * Legacy's context modifiers are carried by `getUpdatedContext()`. The Rust
//!   tool loop applies the one producer (a skill's `allowed-tools` grant) after
//!   the result is yielded, so no modifier vector is tracked here.
use crate::tools::{ToolCall, ToolResult, is_concurrency_safe_call, is_parallel_batchable};
use crate::tty::ToolProgressState;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

/// How long [`StreamingToolExecutor::next_action`] blocks for a worker before
/// returning [`ExecutorAction::Wait`] so the driver can check cancellation.
const WAIT_SLICE: Duration = Duration::from_millis(50);
const DEFAULT_MAX_PARALLEL: usize = 4;

/// `TrackedTool.status` (`StreamingToolExecutor.ts:19`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Queued,
    Executing,
    Completed,
    Yielded,
}

/// One progress message. Legacy's `Message` of type `progress`; the Rust
/// production path renders it as an SDK `tool_progress` frame.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressMessage {
    pub tool_use_id: String,
    pub tool_name: String,
    pub elapsed_seconds: f64,
    /// Legacy's `ProgressMessage.data` when the producer is an MCP server: the
    /// whole `{type:'mcp_progress', status, serverName, toolName, progress,
    /// total?, progressMessage?}` object (`client.ts:3095-3110`,
    /// [`crate::mcp::McpProgressEvent::to_legacy_data`]).
    ///
    /// `None` for every shell tick and for every MCP call made while
    /// [`crate::mcp::McpRegistry::set_progress_enabled`] is off, which is the
    /// default — so the frame it renders as stays the legacy
    /// `tool_progress` envelope with no extra key.
    pub mcp: Option<serde_json::Value>,
}

impl ProgressMessage {
    /// The live `tool_progress` frame this message renders as.
    ///
    /// `parent_tool_use_id`/`task_id` are session fields rather than message
    /// fields, and every producer today is a top-level call, so both stay in
    /// legacy's top-level shape (`None`); the payload is carried verbatim.
    pub fn to_frame(&self) -> crate::output::ToolProgressFrame {
        crate::output::ToolProgressFrame {
            tool_use_id: self.tool_use_id.clone(),
            tool_name: self.tool_name.clone(),
            parent_tool_use_id: None,
            elapsed_time_seconds: self.elapsed_seconds,
            task_id: None,
            mcp: self.mcp.clone(),
        }
    }
}

/// A sendable handle a running call uses to report progress while it is in
/// flight.
///
/// It is created by [`StreamingToolExecutor::progress_reporter`], so every
/// frame lands in the executor's per-call queue (the same queue as
/// [`StreamingToolExecutor::push_progress`] and [`Completion::progress`]) and is
/// throttled by the executor's shared [`ToolProgressState`] — legacy's one
/// frame per key per 30 s. Nothing here invents a channel: `next_action` drains
/// the queue and the driver's existing `tool_progress` arm renders it.
#[derive(Clone)]
pub struct ProgressReporter {
    tx: Sender<ProgressMessage>,
    throttle: Arc<Mutex<ToolProgressState>>,
    tool_use_id: String,
    tool_name: String,
    started: Instant,
    /// Shared by every clone for one call: the first frame reports `0.0` — the
    /// value the SDK fixture pins — and later frames report the measured
    /// elapsed time.
    reported: Arc<AtomicBool>,
}

impl ProgressReporter {
    /// Report that the call is still running. The first call emits elapsed
    /// `0.0`; later calls carry the measured time. Throttled by the shared
    /// state, so a poll loop can call this cheaply.
    pub fn tick(&self) {
        if let Some(message) = self.frame_at(Instant::now()) {
            let _ = self.tx.send(message);
        }
    }

    /// [`Self::tick`] as a frame instead of a channel send, for a caller that
    /// can emit it immediately (the inline driver runs on the stream thread).
    pub fn tick_frame(&self) -> Option<ProgressMessage> {
        self.frame_at(Instant::now())
    }

    /// [`Self::tick_frame`] with an explicit clock, so the throttle window is
    /// testable without sleeping 30 s.
    #[cfg_attr(not(test), allow(dead_code))] // asserted by this module's tests
    pub fn tick_frame_at(&self, now: Instant) -> Option<ProgressMessage> {
        self.frame_at(now)
    }

    fn frame_at(&self, now: Instant) -> Option<ProgressMessage> {
        let allowed = self
            .throttle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_emit(&self.tool_use_id, now);
        if !allowed {
            return None;
        }
        let elapsed_seconds = if self.reported.swap(true, Ordering::SeqCst) {
            now.saturating_duration_since(self.started).as_secs_f64()
        } else {
            0.0
        };
        Some(ProgressMessage {
            tool_use_id: self.tool_use_id.clone(),
            tool_name: self.tool_name.clone(),
            elapsed_seconds,
            mcp: None,
        })
    }
}

/// `Tool.interruptBehavior` (`src/Tool.ts:410-417`): what a running call does
/// when the user submits a new message.
///
/// Legacy's default is `'block'` (`StreamingToolExecutor.ts:233-241`): a tool
/// that does not declare a behavior keeps running and the new message waits.
/// Only an `'interrupt'` abort (new message submitted) consults this; every
/// other abort reason cancels all calls regardless (`:219-230`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InterruptBehavior {
    /// `'cancel'`: stop the call and answer it with `REJECT_MESSAGE`.
    Cancel,
    /// `'block'`: keep running; the new message waits.
    #[default]
    Block,
}

/// Why the executor's cancellation signal fired.
///
/// Legacy's `AbortController` carries a `reason`; `'interrupt'` means the user
/// typed a new message while tools were running, and only that reason consults
/// [`InterruptBehavior`] (`StreamingToolExecutor.ts:219-230`). Every other
/// abort — Escape, shutdown, permission cancellation — cancels every call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    /// No production producer today: the Rust `CancellationToken` carries no
    /// reason, so the live driver maps every cancel to `Abort`. The executor
    /// accepts it so the distinction is real for the caller that gains one.
    #[cfg_attr(not(test), allow(dead_code))]
    Interrupt,
    Abort,
}

/// A cancellation probe returning the abort reason, or `None` while running.
pub type CancelProbe = Arc<dyn Fn() -> Option<CancelReason> + Send + Sync>;

/// What the caller learns about a call at [`StreamingToolExecutor::add_tool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolSpec {
    /// False for a name no active tool answers. Legacy's `findToolByName`
    /// failure completes the call immediately with the
    /// `<tool_use_error>…No such tool available…</tool_use_error>` result
    /// (`StreamingToolExecutor.ts:77-102`), in the call's arrival slot.
    pub known: bool,
    /// Legacy's `isConcurrencySafe(parsedInput)`; `false` when the input fails
    /// schema validation or the predicate throws (`:104-113`).
    pub concurrency_safe: bool,
    /// Legacy's `interruptBehavior()`, defaulting to `'block'` (`:233-241`).
    pub interrupt_behavior: InterruptBehavior,
}

impl ToolSpec {
    /// The spec for a call the caller has already matched to a tool: derive
    /// concurrency safety from the shipped [`is_parallel_batchable`] predicate
    /// and use legacy's `'block'` default for the interrupt behavior.
    pub fn known_call(name: &str) -> Self {
        Self {
            known: true,
            concurrency_safe: is_parallel_batchable(name),
            interrupt_behavior: InterruptBehavior::Block,
        }
    }

    /// Like [`Self::known_call`] but deriving concurrency safety from the
    /// input-aware legacy declaration ([`is_concurrency_safe_call`]):
    /// Agent fan-out, LSP, ToolSearch, task reads and MCP resource reads
    /// may overlap in the executor's scheduling instead of serializing
    /// behind the 5-tool fork-safety allowlist. Actual fork execution
    /// stays gated by `is_parallel_batchable` at the runner, so widening
    /// the *scheduling* declaration cannot fork a tool whose execution
    /// mutates the owner executor.
    pub fn known_call_with_input(name: &str, input: &serde_json::Value) -> Self {
        Self {
            known: true,
            concurrency_safe: is_concurrency_safe_call(name, input),
            interrupt_behavior: InterruptBehavior::Block,
        }
    }

    /// The spec for a name no active tool answers.
    pub fn unknown() -> Self {
        Self {
            known: false,
            concurrency_safe: false,
            interrupt_behavior: InterruptBehavior::Block,
        }
    }

    /// Declare the tool's `interruptBehavior()` (legacy's optional method).
    ///
    /// No shipped Rust tool declares one (the restored legacy tree implements
    /// none), so the production caller keeps the `Block` default; this is the
    /// entry point for a tool definition that does.
    #[cfg_attr(not(test), allow(dead_code))] // asserted by this module's tests
    pub fn with_interrupt_behavior(mut self, behavior: InterruptBehavior) -> Self {
        self.interrupt_behavior = behavior;
        self
    }
}

/// What a caller reports back after running a [`ToolStart`].
#[derive(Debug)]
pub struct Completion<A> {
    pub id: String,
    pub result: ToolResult,
    /// Progress observed while the call ran. Yielded immediately, in arrival
    /// order, regardless of the call's status — legacy's `pendingProgress`.
    pub progress: Vec<ProgressMessage>,
    /// Caller-owned payload, handed back with the result at yield time.
    pub attachment: Option<A>,
}

impl<A> Completion<A> {
    pub fn new(id: impl Into<String>, result: ToolResult) -> Self {
        Self {
            id: id.into(),
            result,
            progress: Vec::new(),
            attachment: None,
        }
    }
}

/// A queued call the driver must execute now.
#[derive(Debug)]
pub struct ToolStart {
    pub id: String,
    pub call: ToolCall,
    pub concurrency_safe: bool,
    /// Set when the call is aborted by a sibling error, the user or a discard.
    /// Runners should fold it into their cooperative cancellation predicate.
    pub abort: Arc<AtomicBool>,
}

/// One item [`StreamingToolExecutor::next_action`] asks its driver to handle.
#[derive(Debug)]
pub enum ExecutorAction<A> {
    /// Execute this call, then report a [`Completion`]. A concurrency-safe
    /// start may run on a worker; an exclusive start must run alone.
    Start(ToolStart),
    /// Yield this message now.
    Update(ExecutorMessage<A>),
    /// Nothing is ready; a worker is still running. The driver should check its
    /// own cancellation and call again.
    Wait,
    /// Every call is yielded, or the executor was discarded.
    Done,
}

/// A message the model (or the SDK stream) receives from the executor.
#[derive(Debug)]
pub enum ExecutorMessage<A> {
    Progress(ProgressMessage),
    Result {
        result: ToolResult,
        attachment: Option<A>,
    },
}

/// Why a call was cancelled (`StreamingToolExecutor.ts:210-231`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbortReason {
    /// A sibling Bash call failed (`:189-192`).
    SiblingError,
    /// The user interrupted the run (`:219-230`).
    UserInterrupted,
    /// The batch was discarded because its assistant message will be
    /// tombstoned (`:213-215`).
    StreamingFallback,
}

struct TrackedTool<A> {
    id: String,
    call: ToolCall,
    status: ToolStatus,
    concurrency_safe: bool,
    interrupt_behavior: InterruptBehavior,
    abort: Arc<AtomicBool>,
    pending_progress: VecDeque<ProgressMessage>,
    result: Option<ToolResult>,
    attachment: Option<A>,
}

/// `StreamingToolExecutor` as a synchronous state machine.
pub struct StreamingToolExecutor<A> {
    tools: Vec<TrackedTool<A>>,
    /// Stable `tool_use_id -> tools` index. Slots are never removed, so the
    /// index stays valid for the lifetime of the batch. This turns add,
    /// completion and progress matching from a scan of every call into a
    /// constant-time lookup.
    tool_index: HashMap<String, usize>,
    discarded: bool,
    has_errored: bool,
    errored_tool_description: String,
    /// Legacy's `toolUseContext.abortController.signal` (`:219`), carrying the
    /// abort reason so an `'interrupt'` can consult [`InterruptBehavior`].
    cancelled: Option<CancelProbe>,
    tx: Sender<Completion<A>>,
    rx: Receiver<Completion<A>>,
    progress_tx: Sender<ProgressMessage>,
    progress_rx: Receiver<ProgressMessage>,
    /// The throttle every [`ProgressReporter`] shares. The driver lends its own
    /// state so a start frame and the call's live ticks cannot double-emit.
    progress_throttle: Arc<Mutex<ToolProgressState>>,
    /// The transcript description of the call that failed most recently, used
    /// by [`Self::synthetic_result`]'s sibling-error text.
    yielded_count: usize,
    /// First slot that may still produce an update. Every earlier slot is
    /// `Yielded`; `take_update` advances this so draining N results is O(N)
    /// rather than rescanning the already-emitted prefix each time.
    yield_cursor: usize,
    /// First slot that may still be `Queued`. Starts advance this cursor for
    /// the same reason, while leaving a blocked safe call in place.
    start_cursor: usize,
    /// Executing counts keep `can_execute` and `has_executing` O(1).
    executing_total: usize,
    executing_safe: usize,
    /// A wide provider batch must not create an unbounded number of native
    /// workers. Streamed starts and end-of-turn starts share this budget.
    max_parallel: usize,
    /// How many [`Self::add_tool`] calls were ignored because their `tool_use`
    /// id was already tracked (or empty). See `add_tool` for why an id may only
    /// own one slot.
    duplicate_adds: usize,
    /// Durable settlement keeps what an already-started worker actually
    /// reports, even if cancellation arrives before the driver observes it.
    preserve_started_results: bool,
}

impl<A> Default for StreamingToolExecutor<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A> StreamingToolExecutor<A> {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let (progress_tx, progress_rx) = mpsc::channel();
        Self {
            tools: Vec::new(),
            tool_index: HashMap::new(),
            discarded: false,
            has_errored: false,
            errored_tool_description: String::new(),
            cancelled: None,
            tx,
            rx,
            progress_tx,
            progress_rx,
            progress_throttle: Arc::new(Mutex::new(ToolProgressState::default())),
            yielded_count: 0,
            yield_cursor: 0,
            start_cursor: 0,
            executing_total: 0,
            executing_safe: 0,
            max_parallel: DEFAULT_MAX_PARALLEL,
            duplicate_adds: 0,
            preserve_started_results: false,
        }
    }

    /// Limit simultaneous safe calls. Zero selects one worker so the queue can
    /// always make progress; exclusive calls still run alone in arrival order.
    pub fn with_max_parallel(mut self, max_parallel: usize) -> Self {
        self.max_parallel = max_parallel.max(1);
        self
    }

    /// Keep real completions from started calls even if the external cancel
    /// probe changes before the driver can enter its settlement path. Durable
    /// callers must enable this before starting work: enabling preservation
    /// only after observing cancellation cannot recover a result that
    /// `apply_completion` already replaced. Queued calls still obey cancellation
    /// and an explicitly discarded batch still yields nothing.
    pub fn with_preserved_started_results(mut self) -> Self {
        self.preserve_started_results = true;
        self
    }

    /// Lend the executor the throttle state the driver already uses for
    /// `tool_progress` frames, so a start frame it emits through
    /// [`Self::progress_reporter`] and the call's own live ticks share one
    /// 30 s window per `tool_use_id`.
    pub fn with_progress_throttle(mut self, throttle: Arc<Mutex<ToolProgressState>>) -> Self {
        self.progress_throttle = throttle;
        self
    }

    /// A progress handle for one call. The handle is `Send`, so a worker can
    /// keep reporting while the driver reads the provider stream.
    pub fn progress_reporter(&self, tool_use_id: &str, tool_name: &str) -> ProgressReporter {
        ProgressReporter {
            tx: self.progress_tx.clone(),
            throttle: Arc::clone(&self.progress_throttle),
            tool_use_id: tool_use_id.to_owned(),
            tool_name: tool_name.to_owned(),
            started: Instant::now(),
            reported: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A cancellation signal without a reason. Legacy's non-`'interrupt'` abort
    /// cancels every call regardless of its `interruptBehavior`
    /// (`StreamingToolExecutor.ts:228`), so this is the conservative meaning and
    /// the right one for a token that carries no reason.
    pub fn with_cancel(self, cancelled: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        let probe: CancelProbe = Arc::new(move || {
            if cancelled() {
                Some(CancelReason::Abort)
            } else {
                None
            }
        });
        self.with_cancel_reason(probe)
    }

    /// A cancellation signal that distinguishes legacy's `abort('interrupt')`
    /// (new message submitted) from every other abort.
    pub fn with_cancel_reason(mut self, cancelled: CancelProbe) -> Self {
        self.cancelled = Some(cancelled);
        self
    }

    /// The channel a worker uses to report a [`Completion`].
    pub fn sender(&self) -> Sender<Completion<A>> {
        self.tx.clone()
    }

    /// Queue one `tool_use` block as it arrives.
    ///
    /// An unknown tool is completed immediately, in its arrival slot, with the
    /// legacy `No such tool available` error and no execution
    /// (`StreamingToolExecutor.ts:77-102`).
    ///
    /// **One slot per `tool_use` id.** Every completion is matched to a slot by
    /// id ([`Self::apply_completion`]) and [`Self::next_action`] only reports
    /// [`ExecutorAction::Done`] once nothing is left executing, so a second slot
    /// sharing an id could never be completed: the tool would run TWICE (both
    /// starts go out, one result lands) and the driver would then block on
    /// `Wait` forever — a hang, not an error. A repeated id is therefore not
    /// queued: a transport that replays a `content_block_stop` after a retry, or
    /// a provider that re-emits a block, gets one execution and one paired
    /// result. An empty id is treated the same way, because it cannot be paired
    /// with anything the model sent. [`Self::duplicate_adds`] counts both.
    pub fn add_tool(&mut self, call: ToolCall, spec: ToolSpec) {
        let abort = Arc::new(AtomicBool::new(false));
        if call.id.trim().is_empty() || self.tool_index.contains_key(&call.id) {
            self.duplicate_adds += 1;
            return;
        }
        let slot = self.tools.len();
        self.tool_index.insert(call.id.clone(), slot);
        if !spec.known {
            let result =
                ToolResult::failure(&call.id, crate::tool_loop::unknown_tool_message(&call.name));
            self.tools.push(TrackedTool {
                id: call.id.clone(),
                call,
                status: ToolStatus::Completed,
                concurrency_safe: true,
                interrupt_behavior: InterruptBehavior::Block,
                abort,
                pending_progress: VecDeque::new(),
                result: Some(result),
                attachment: None,
            });
            return;
        }
        self.tools.push(TrackedTool {
            id: call.id.clone(),
            call,
            status: ToolStatus::Queued,
            concurrency_safe: spec.concurrency_safe,
            interrupt_behavior: spec.interrupt_behavior,
            abort,
            pending_progress: VecDeque::new(),
            result: None,
            attachment: None,
        });
    }

    /// Abandon the whole batch (`StreamingToolExecutor.ts:69-71`).
    ///
    /// Queued calls never start, running calls see their abort flag, and
    /// [`Self::next_action`] yields nothing afterwards — not even results that
    /// were already buffered.
    ///
    /// The live producer is legacy's streaming fallback: the rich transport
    /// emits [`crate::api::RichEvent::StreamingFallback`] where legacy calls
    /// `onStreamingFallback`, and `query.ts:712-736` answers by discarding the
    /// failed attempt's executor and creating a fresh one. The Rust turn loop
    /// does the same (`main.rs`, the `ask_rich` request site).
    pub fn discard(&mut self) {
        self.discarded = true;
        self.abort_all();
    }

    /// Mark the run cancelled so queued calls synthesize legacy's rejection.
    ///
    /// This is not legacy's API: there, the abort controller is external. The
    /// executor accepts an explicit signal too so a caller that owns the
    /// cancellation token can drive the synthetic results before the run ends.
    pub fn cancel(&mut self) {
        self.abort_all();
    }

    /// Stop admission after a provider protocol failure. Calls already running
    /// retain their real completion; calls that never started get an explicit
    /// non-execution result. Unlike cancel/discard this does not replace a
    /// successful worker result with a synthetic interruption.
    pub fn stop_queued(&mut self, reason: &str) {
        self.preserve_started_results = true;
        for tool in &mut self.tools {
            if tool.status == ToolStatus::Queued {
                tool.status = ToolStatus::Completed;
                tool.result = Some(ToolResult::failure(&tool.id, reason));
            }
        }
    }

    /// Stop admitting calls, request cancellation of in-flight work, and keep
    /// its eventual real result for durable settlement. Calls that never
    /// started receive an explicit non-execution result.
    pub fn cancel_and_preserve_started(&mut self, reason: &str) {
        self.preserve_started_results = true;
        for tool in &mut self.tools {
            match tool.status {
                ToolStatus::Queued => {
                    tool.status = ToolStatus::Completed;
                    tool.result = Some(ToolResult::failure(&tool.id, reason));
                }
                ToolStatus::Executing => tool.abort.store(true, Ordering::SeqCst),
                ToolStatus::Completed | ToolStatus::Yielded => {}
            }
        }
    }

    /// Validated calls admitted by the stream, in arrival order. The caller
    /// uses this snapshot to pair results when no completed provider turn exists.
    pub fn calls(&self) -> Vec<ToolCall> {
        self.tools.iter().map(|tool| tool.call.clone()).collect()
    }

    /// Queue a progress message for a call.
    ///
    /// Legacy's progress arrives from inside `runToolUse`; a runner here can
    /// report progress either through [`ToolStart`]-time pushes like this one or
    /// through [`Completion::progress`]. Both land in the same queue and are
    /// yielded before results.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn push_progress(&mut self, message: ProgressMessage) {
        if let Some(&slot) = self.tool_index.get(&message.tool_use_id)
            && let Some(tool) = self.tools.get_mut(slot)
        {
            tool.pending_progress.push_back(message);
        }
    }

    /// Report that a [`ToolStart`] finished.
    ///
    /// The result is kept (or replaced by a synthetic cancellation) and yielded
    /// by a later [`Self::next_action`]. A completion for an id the executor did
    /// not start — or one that arrives after a discard — is dropped.
    pub fn complete(&mut self, completion: Completion<A>) {
        self.apply_completion(completion);
    }

    /// Drain everything already buffered without starting anything.
    ///
    /// The synchronous counterpart of legacy's `getCompletedResults()`
    /// (`:412-440`): progress and completed results in scan order, no queued
    /// call is started. A driver should normally keep calling
    /// [`Self::next_action`]; this exists for the end-of-batch drain once every
    /// `Start` has been reported.
    #[cfg_attr(not(test), allow(dead_code))] // asserted by this module's tests
    pub fn finish(&mut self) -> Vec<ExecutorMessage<A>> {
        while let Ok(completion) = self.rx.try_recv() {
            self.apply_completion(completion);
        }
        if self.discarded {
            return Vec::new();
        }
        let mut out = Vec::new();
        while let Some(message) = self.take_update() {
            out.push(message);
        }
        out
    }

    /// Start the next concurrency-safe call if one may run now.
    ///
    /// This is legacy's `processQueue()` (`:140-151`) as driven from
    /// `addTool` (`:121-123`): the stream consumer calls it as each `tool_use`
    /// block closes, so a safe call overlaps the remaining provider frames.
    /// Two limits keep the semantics honest:
    ///
    /// * only a concurrency-safe call is started. An exclusive call needs the
    ///   driver thread (hooks, prompts, `&mut` registry), so it waits for
    ///   [`Self::next_action`] after the turn;
    /// * a queued exclusive call is a hard stop. Legacy would start that call
    ///   now and let nothing behind it begin, so stopping here preserves both
    ///   arrival order and exclusivity (nothing behind it starts early).
    ///
    /// A synthetic cancellation is materialized in place, exactly like
    /// [`Self::next_action`] does.
    pub fn start_ready_safe(&mut self) -> Option<ToolStart> {
        self.drain_live_progress();
        while let Ok(completion) = self.rx.try_recv() {
            self.apply_completion(completion);
        }
        loop {
            match self.start_next_filtered(true) {
                StartOutcome::Started(start) => return Some(start),
                StartOutcome::Synthetic => continue,
                StartOutcome::None => return None,
            }
        }
    }

    /// Drain everything the executor can yield right now: pending progress in
    /// arrival order, with completed results left buffered for
    /// [`Self::next_action`].
    ///
    /// The stream consumer uses this to emit live `tool_progress` frames while
    /// the provider turn is still open. Results are deliberately not taken:
    /// they need the assistant message the driver emits after the turn.
    pub fn take_pending_progress(&mut self) -> Vec<ProgressMessage> {
        self.drain_live_progress();
        while let Ok(completion) = self.rx.try_recv() {
            self.apply_completion(completion);
        }
        if self.discarded {
            return Vec::new();
        }
        let mut out = Vec::new();
        for tool in &mut self.tools {
            while let Some(progress) = tool.pending_progress.pop_front() {
                out.push(progress);
            }
        }
        out
    }

    fn drain_live_progress(&mut self) {
        while let Ok(message) = self.progress_rx.try_recv() {
            self.apply_progress(message);
        }
    }

    fn apply_progress(&mut self, message: ProgressMessage) {
        if let Some(&slot) = self.tool_index.get(&message.tool_use_id)
            && let Some(tool) = self.tools.get_mut(slot)
            && matches!(tool.status, ToolStatus::Queued | ToolStatus::Executing)
        {
            // A late tick from a worker that already reported its result must
            // not produce a frame after the result.
            tool.pending_progress.push_back(message);
        }
    }

    /// The next thing the driver must do.
    pub fn next_action(&mut self) -> ExecutorAction<A> {
        loop {
            // 1. Fold in whatever workers reported since the last call.
            self.drain_live_progress();
            while let Ok(completion) = self.rx.try_recv() {
                self.apply_completion(completion);
            }
            if self.discarded {
                // `getCompletedResults` returns before yielding anything, and
                // `getRemainingResults` returns immediately (`:412-415`,
                // `:453-456`).
                return ExecutorAction::Done;
            }

            // 2. Yield progress and completed results in legacy scan order.
            if let Some(message) = self.take_update() {
                return ExecutorAction::Update(message);
            }

            // 3. Start every call that the current concurrency state allows.
            //    A synthetic cancellation is materialized as a completed call,
            //    so the loop re-scans and yields it in place.
            match self.start_next() {
                StartOutcome::Started(start) => return ExecutorAction::Start(start),
                StartOutcome::Synthetic => continue,
                StartOutcome::None => {}
            }

            // 4. Nothing else can run; wait for a worker (or give the driver a
            //    chance to observe its own cancellation).
            if self.has_executing() {
                match self.rx.recv_timeout(WAIT_SLICE) {
                    Ok(completion) => {
                        self.apply_completion(completion);
                        continue;
                    }
                    Err(RecvTimeoutError::Timeout) => return ExecutorAction::Wait,
                    Err(RecvTimeoutError::Disconnected) => return ExecutorAction::Done,
                }
            }
            return ExecutorAction::Done;
        }
    }

    /// Legacy's `getCompletedResults()` (`:412-440`) as a one-item step.
    fn take_update(&mut self) -> Option<ExecutorMessage<A>> {
        while self.yield_cursor < self.tools.len()
            && self.tools[self.yield_cursor].status == ToolStatus::Yielded
        {
            self.yield_cursor += 1;
        }
        for index in self.yield_cursor..self.tools.len() {
            let tool = &mut self.tools[index];
            if let Some(progress) = tool.pending_progress.pop_front() {
                return Some(ExecutorMessage::Progress(progress));
            }
            if tool.status == ToolStatus::Yielded {
                continue;
            }
            if tool.status == ToolStatus::Completed {
                tool.status = ToolStatus::Yielded;
                self.yielded_count += 1;
                let result = tool.result.take().unwrap_or_else(|| {
                    ToolResult::failure(
                        &tool.id,
                        format!("no result was produced for tool {}", tool.call.name),
                    )
                });
                return Some(ExecutorMessage::Result {
                    result,
                    attachment: tool.attachment.take(),
                });
            }
            if tool.status == ToolStatus::Executing && !tool.concurrency_safe {
                // `:436-438`: an exclusive call in flight blocks everything
                // after it, so no later result can be observed early.
                break;
            }
        }
        while self.yield_cursor < self.tools.len()
            && self.tools[self.yield_cursor].status == ToolStatus::Yielded
        {
            self.yield_cursor += 1;
        }
        None
    }

    /// Legacy's `processQueue()` (`:140-151`), one start per call.
    fn start_next(&mut self) -> StartOutcome {
        self.start_next_filtered(false)
    }

    /// [`Self::start_next`] with the mid-stream restriction: when `safe_only`,
    /// the first queued exclusive call stops the scan instead of starting.
    fn start_next_filtered(&mut self, safe_only: bool) -> StartOutcome {
        while self.start_cursor < self.tools.len()
            && self.tools[self.start_cursor].status != ToolStatus::Queued
        {
            self.start_cursor += 1;
        }
        let mut index = self.start_cursor;
        while index < self.tools.len() {
            if !matches!(self.tools[index].status, ToolStatus::Queued) {
                index += 1;
                continue;
            }
            let concurrency_safe = self.tools[index].concurrency_safe;
            if safe_only && !concurrency_safe {
                // `:147-149` stops at an exclusive call because order matters;
                // mid-stream the driver also cannot run it, so everything
                // behind it waits for the turn. Starting it here would mark it
                // `Executing` with no one able to execute it.
                break;
            }
            if !self.can_execute(concurrency_safe) {
                // A full safe group cannot admit any later safe call either.
                // Stop here so queued calls keep their arrival order and no
                // call behind an exclusive barrier can jump ahead.
                break;
            }
            let id = self.tools[index].id.clone();
            let call = self.tools[index].call.clone();
            // `executeTool` checks the abort reason before running anything and
            // completes with a synthetic error instead (`:276-292`).
            if let Some(reason) = self.abort_reason(index) {
                let result = self.synthetic_result(index, reason);
                let tool = &mut self.tools[index];
                tool.status = ToolStatus::Completed;
                tool.result = Some(result);
                return StartOutcome::Synthetic;
            }
            self.tools[index].status = ToolStatus::Executing;
            self.executing_total += 1;
            if concurrency_safe {
                self.executing_safe += 1;
            }
            let abort = Arc::clone(&self.tools[index].abort);
            return StartOutcome::Started(ToolStart {
                id,
                call,
                concurrency_safe,
                abort,
            });
        }
        StartOutcome::None
    }

    fn can_execute(&self, concurrency_safe: bool) -> bool {
        self.executing_total == 0
            || (concurrency_safe
                && self.executing_total == self.executing_safe
                && self.executing_total < self.max_parallel)
    }

    fn apply_completion(&mut self, completion: Completion<A>) {
        let Some(&index) = self.tool_index.get(&completion.id) else {
            return;
        };
        if self.tools[index].status != ToolStatus::Executing {
            return;
        }
        self.executing_total = self.executing_total.saturating_sub(1);
        if self.tools[index].concurrency_safe {
            self.executing_safe = self.executing_safe.saturating_sub(1);
        }
        self.tools[index]
            .pending_progress
            .extend(completion.progress);
        // A sibling Bash error cascades (`:347-364`). The failing call keeps its
        // own error result ("`thisToolErrored`", `:330-345`); every other call
        // is cancelled by the synthetic message in `synthetic_result`.
        let cascade = completion.result.is_error && self.tools[index].call.name == "Bash";
        let result = match self.abort_reason(index) {
            Some(reason) if !completion.result.is_error && !self.preserve_started_results => {
                self.synthetic_result(index, reason)
            }
            _ => completion.result,
        };
        let description = describe_call(&self.tools[index].call);
        let tool = &mut self.tools[index];
        tool.result = Some(result);
        tool.attachment = completion.attachment;
        tool.status = ToolStatus::Completed;
        if cascade && !self.has_errored {
            self.has_errored = true;
            self.errored_tool_description = description;
            self.abort_all();
        }
    }

    /// `getAbortReason` (`:210-231`). The order matters: discard, then a
    /// sibling error, then the external cancellation signal.
    ///
    /// An `'interrupt'` abort (new message submitted) consults the call's
    /// [`InterruptBehavior`]: only a `'cancel'` call is abandoned; a `'block'`
    /// call keeps running and its real result is delivered (`:219-228`). Every
    /// other abort cancels every call.
    fn abort_reason(&self, index: usize) -> Option<AbortReason> {
        if self.discarded {
            return Some(AbortReason::StreamingFallback);
        }
        if self.has_errored {
            return Some(AbortReason::SiblingError);
        }
        if self.abort_flag(index).load(Ordering::SeqCst) {
            return Some(AbortReason::UserInterrupted);
        }
        match self.cancelled.as_ref().and_then(|cancelled| cancelled()) {
            Some(CancelReason::Interrupt) => (self.tools[index].interrupt_behavior
                == InterruptBehavior::Cancel)
                .then_some(AbortReason::UserInterrupted),
            Some(CancelReason::Abort) => Some(AbortReason::UserInterrupted),
            None => None,
        }
    }

    fn abort_flag(&self, index: usize) -> Arc<AtomicBool> {
        Arc::clone(&self.tools[index].abort)
    }

    fn abort_all(&mut self) {
        for tool in &self.tools {
            tool.abort.store(true, Ordering::SeqCst);
        }
    }

    /// `createSyntheticErrorMessage` (`:153-205`).
    ///
    /// The `toolUseResult` half of the legacy message has no Rust counterpart
    /// (the transcript reads `ToolResult.content`), so only the model-facing
    /// bytes are produced here. `user_interrupted` renders `REJECT_MESSAGE`
    /// without the memory-correction suffix: legacy appends it only when auto
    /// memory is on and `tengu_amber_prism` is cached true, and this build has
    /// no GrowthBook client — the offline default
    /// ([`crate::permissions::with_memory_correction_hint`]).
    fn synthetic_result(&self, index: usize, reason: AbortReason) -> ToolResult {
        let tool = &self.tools[index];
        let content = match reason {
            AbortReason::UserInterrupted => {
                crate::permissions::with_memory_correction_hint(
                    crate::permissions::REJECT_MESSAGE,
                    false,
                    false,
                )
            }
            AbortReason::StreamingFallback => {
                "<tool_use_error>Error: Streaming fallback - tool execution discarded</tool_use_error>"
                    .to_owned()
            }
            AbortReason::SiblingError => {
                let message = if self.errored_tool_description.is_empty() {
                    "Cancelled: parallel tool call errored".to_owned()
                } else {
                    format!(
                        "Cancelled: parallel tool call {} errored",
                        self.errored_tool_description
                    )
                };
                format!("<tool_use_error>{message}</tool_use_error>")
            }
        };
        ToolResult::failure(&tool.id, content)
    }

    // -- introspection, for the driver and its tests ----------------------

    /// The status of one call, by `tool_use` id.
    #[cfg_attr(not(test), allow(dead_code))] // asserted by this module's tests
    pub fn status(&self, id: &str) -> Option<ToolStatus> {
        self.tool_index
            .get(id)
            .and_then(|&slot| self.tools.get(slot))
            .map(|tool| tool.status)
    }

    /// Count of results already yielded; the discard test asserts it stays 0.
    #[cfg_attr(not(test), allow(dead_code))] // asserted by this module's tests
    pub fn yielded_count(&self) -> usize {
        self.yielded_count
    }

    /// How many adds were refused because the `tool_use` id was already tracked
    /// (or empty). Non-zero means the transport or the provider repeated a
    /// block; the executor ran it once. See [`Self::add_tool`].
    #[cfg_attr(not(test), allow(dead_code))] // asserted by this module's tests
    pub fn duplicate_adds(&self) -> usize {
        self.duplicate_adds
    }

    /// Legacy's `setHasInterruptibleToolInProgress` (`:254-260`): true when at
    /// least one call is executing and every executing call is `'cancel'`.
    ///
    /// The prompt-submit path reads this to decide whether a new message should
    /// abort the running turn at all (`handlePromptSubmit.ts:318-325`). A
    /// `'block'` call in flight makes the turn non-interruptible, so submitting
    /// waits instead. It is exposed here for that caller; this port's
    /// `-p`/stream loop has no prompt-while-running path to wire it into.
    #[cfg_attr(not(test), allow(dead_code))] // asserted by this module's tests
    pub fn has_interruptible_tool_in_progress(&self) -> bool {
        let mut executing = self
            .tools
            .iter()
            .filter(|tool| tool.status == ToolStatus::Executing);
        let Some(first) = executing.next() else {
            return false;
        };
        first.interrupt_behavior == InterruptBehavior::Cancel
            && executing.all(|tool| tool.interrupt_behavior == InterruptBehavior::Cancel)
    }

    fn has_executing(&self) -> bool {
        self.executing_total > 0
    }
}

enum StartOutcome {
    Started(ToolStart),
    Synthetic,
    None,
}

/// `getToolDescription` (`StreamingToolExecutor.ts:243-252`): the call's short
/// subject, truncated to 40 characters with a `…`.
fn describe_call(call: &ToolCall) -> String {
    let input = call.input.as_object();
    let summary = ["command", "file_path", "pattern"]
        .iter()
        .find_map(|key| {
            input
                .and_then(|map| map.get(*key))
                .and_then(|value| value.as_str())
        })
        .unwrap_or_default();
    if summary.is_empty() {
        return call.name.clone();
    }
    let summary = if summary.chars().count() > 40 {
        let truncated: String = summary.chars().take(40).collect();
        format!("{truncated}\u{2026}")
    } else {
        summary.to_owned()
    };
    format!("{}({})", call.name, summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ContentBlock;
    use crate::tools::{LocalTools, ToolCall};
    use serde_json::json;
    use std::sync::{Mutex, atomic::AtomicUsize};
    use std::time::Instant;

    fn call(id: &str, name: &str, input: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            input,
        }
    }

    mod durable_receipt_properties {
        use super::*;
        use proptest::prelude::*;
        use std::collections::VecDeque;

        type Tag = (usize, u64);
        const FROZEN: &str = "not executed: property driver froze admission";
        #[derive(Default)]
        struct Receipt {
            started: bool,
            yielded: bool,
            safe: bool,
            first: Option<(ToolResult, Option<Tag>)>,
        }
        struct Model {
            executor: StreamingToolExecutor<Tag>,
            slots: Vec<Receipt>,
            mailbox: VecDeque<(usize, ToolResult, Option<Tag>)>,
            cancelled: Arc<AtomicBool>,
            frozen: bool,
            limit: usize,
        }
        impl Model {
            fn new(safe: &[bool], limit: usize) -> Self {
                let cancelled = Arc::new(AtomicBool::new(false));
                let probe = Arc::clone(&cancelled);
                let mut executor = StreamingToolExecutor::new()
                    .with_preserved_started_results()
                    .with_max_parallel(limit)
                    .with_cancel(Arc::new(move || probe.load(Ordering::SeqCst)));
                for (i, safe) in safe.iter().enumerate() {
                    let name = if *safe { "Read" } else { "Write" };
                    executor.add_tool(call(&format!("receipt-{i}"), name, json!({})), ToolSpec::known_call(name));
                }
                Self { executor, slots: safe.iter().map(|safe| Receipt { safe: *safe, ..Default::default() }).collect(), mailbox: VecDeque::new(), cancelled, frozen: false, limit }
            }
            // Receipt oracle: first delivery accepted only after admission.
            // It has no cursor, priority rule, or expected start/yield ordering.
            fn accept(&mut self, i: usize, result: ToolResult, tag: Option<Tag>) {
                if let Some(slot) = self.slots.get_mut(i) {
                    if slot.started && !slot.yielded && slot.first.is_none() {
                        slot.first = Some((result, tag));
                    }
                }
            }
            fn submit(&mut self, i: usize, serial: u64, failed: bool, channel: bool) {
                let id = format!("receipt-{i}");
                let mut result = if failed {
                    ToolResult::failure(&id, format!("real failure {serial}"))
                } else {
                    ToolResult::success(&id, format!("real success {serial}"))
                };
                result.error_flag = Some(failed);
                result.content_blocks = Some(vec![json!({"type":"text", "text":format!("payload {serial}")})]);
                let tag = Some((i, serial));
                let completion = Completion { id, result: result.clone(), progress: Vec::new(), attachment: tag };
                if channel {
                    self.mailbox.push_back((i, result, tag));
                    self.executor.sender().send(completion).unwrap();
                } else {
                    self.accept(i, result, tag);
                    self.executor.complete(completion);
                }
            }
            fn observe(&mut self, message: ExecutorMessage<Tag>) {
                let ExecutorMessage::Result { result, attachment } = message else {
                    panic!("this receipt-only model never sends progress");
                };
                let i: usize = result.id.strip_prefix("receipt-").unwrap().parse().unwrap();
                let cancelled = self.cancelled.load(Ordering::SeqCst);
                let slot = self.slots.get_mut(i).expect("unknown IDs cannot yield");
                assert!(!slot.yielded, "a receipt yielded twice: {i}");
                if slot.started {
                    let expected = slot.first.as_ref().expect("started calls require real receipts");
                    assert_eq!((&result, &attachment), (&expected.0, &expected.1));
                } else {
                    assert!(result.is_error, "an unstarted call cannot claim success");
                    assert_eq!(attachment, None);
                    assert!((cancelled && result == ToolResult::failure(&result.id, crate::permissions::REJECT_MESSAGE))
                        || (self.frozen && result == ToolResult::failure(&result.id, FROZEN)));
                }
                slot.yielded = true;
            }
            fn started(&mut self, start: ToolStart) {
                let i: usize = start.id.strip_prefix("receipt-").unwrap().parse().unwrap();
                assert!(!self.frozen && !self.cancelled.load(Ordering::SeqCst));
                let active: Vec<_> = self.slots.iter().filter(|s| s.started && s.first.is_none() && !s.yielded).collect();
                assert!(active.is_empty() || (start.concurrency_safe && active.iter().all(|s| s.safe) && active.len() < self.limit));
                let slot = &mut self.slots[i];
                assert!(!slot.started && !slot.yielded, "a call started twice");
                assert_eq!(start.concurrency_safe, slot.safe);
                slot.started = true;
            }
            fn flush(&mut self) {
                while let Some((i, result, tag)) = self.mailbox.pop_front() {
                    self.accept(i, result, tag);
                }
                for message in self.executor.finish() {
                    self.observe(message);
                }
            }
            fn pump(&mut self) {
                self.flush();
                // Never enter next_action's 50ms wait: the random schedule
                // uses the nonblocking safe pump while a receipt is owed.
                if self.slots.iter().any(|s| s.started && s.first.is_none() && !s.yielded) {
                    if let Some(start) = self.executor.start_ready_safe() {
                        self.started(start);
                    }
                } else {
                    match self.executor.next_action() {
                        ExecutorAction::Start(start) => self.started(start),
                        ExecutorAction::Update(message) => self.observe(message),
                        ExecutorAction::Done => assert!(self.slots.iter().all(|s| s.yielded)),
                        ExecutorAction::Wait => panic!("no admitted call owes a receipt"),
                    }
                }
            }
            fn cancel(&mut self) {
                self.cancelled.store(true, Ordering::SeqCst);
            }
            fn freeze(&mut self) {
                self.frozen = true;
                self.executor.cancel_and_preserve_started(FROZEN);
            }
            fn finish_case(mut self) {
                // Fair tail: stop remaining admission, consume buffered FIFO
                // deliveries, then ensure every started worker reports once.
                self.freeze();
                self.flush();
                for i in 0..self.slots.len() {
                    if self.slots[i].started && self.slots[i].first.is_none() && !self.slots[i].yielded {
                        self.submit(i, 10_000 + i as u64, false, false);
                    }
                }
                self.flush();
                assert!(self.slots.iter().all(|s| s.yielded));
                // Late duplicates and unknown IDs cannot reopen terminal calls.
                for i in 0..self.slots.len() + 1 {
                    self.submit(i, 20_000 + i as u64, true, i % 2 == 0);
                }
                self.flush();
                for _ in 0..2 {
                    assert!(matches!(self.executor.next_action(), ExecutorAction::Done));
                    assert!(self.executor.finish().is_empty());
                }
            }
        }

        proptest! {
            #![proptest_config(proptest::test_runner::Config::with_cases(128))]
            #[test]
            fn started_receipts_survive_cancel_freeze_and_delivery_interleavings(
                rest in prop::collection::vec(any::<bool>(), 0..6),
                limit in 1usize..5,
                events in prop::collection::vec((0u8..8, any::<u8>(), any::<bool>()), 0..32),
            ) {
                let safe: Vec<_> = std::iter::once(true).chain(rest).collect();
                let orders = [[0,1,2], [0,2,1], [1,0,2], [1,2,0], [2,0,1], [2,1,0]];
                // Every generated case covers both receipt routes and every
                // cancel/freeze vs completion vs pump permutation after Start.
                for freeze in [false, true] {
                    for channel in [false, true] {
                        for order in orders {
                            let mut model = Model::new(&safe, limit);
                            model.submit(safe.len(), 0, false, false);
                            model.submit(safe.len() + 1, 1, true, true);
                            model.pump(); // First Read is admitted, no real I/O.
                            for action in order {
                                match action {
                                    0 if freeze => model.freeze(),
                                    0 => model.cancel(),
                                    1 => {
                                        model.submit(0, 2, false, channel);
                                        model.submit(0, 3, true, channel); // contradictory duplicate
                                    }
                                    _ => model.pump(),
                                }
                            }
                            for (step, &(kind, raw, failed)) in events.iter().enumerate() {
                                let i = usize::from(raw) % (safe.len() + 2);
                                let serial = 10 + step as u64 * 2;
                                match kind {
                                    0..=3 => {
                                        model.submit(i, serial, failed, kind % 2 != 0);
                                        if kind >= 2 { model.submit(i, serial + 1, !failed, kind % 2 != 0); }
                                    }
                                    4 => model.cancel(),
                                    5 => model.freeze(),
                                    6 => model.pump(),
                                    _ => model.flush(),
                                }
                            }
                            model.finish_case();
                        }
                    }
                }
            }
        }
    }

    fn tools(dir: &std::path::Path) -> LocalTools {
        LocalTools::new(dir).unwrap()
    }

    /// Drive an inline executor to completion: run every `Start` synchronously
    /// through `runner`, report it, and collect the messages in yield order.
    fn drive_inline(
        executor: &mut StreamingToolExecutor<()>,
        mut runner: impl FnMut(&ToolStart) -> Completion<()>,
    ) -> Vec<ExecutorMessage<()>> {
        let mut out = Vec::new();
        loop {
            match executor.next_action() {
                ExecutorAction::Start(start) => executor.complete(runner(&start)),
                ExecutorAction::Update(message) => out.push(message),
                ExecutorAction::Wait => continue,
                ExecutorAction::Done => return out,
            }
        }
    }

    /// A real `LocalTools` execution, reported as a completion. No stubs: the
    /// Read arm touches the scratch file it names.
    fn run_inline(dir: &std::path::Path, start: &ToolStart) -> Completion<()> {
        let mut local = tools(dir);
        let result = local.execute(&start.call);
        Completion::new(&start.id, result)
    }

    fn result_ids(messages: &[ExecutorMessage<()>]) -> Vec<String> {
        messages
            .iter()
            .filter_map(|message| match message {
                ExecutorMessage::Result { result, .. } => Some(result.id.clone()),
                ExecutorMessage::Progress(_) => None,
            })
            .collect()
    }

    #[test]
    fn unknown_tools_complete_in_place_with_the_legacy_text() {
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(call("u", "NotARealTool", json!({})), ToolSpec::unknown());
        let messages = drive_inline(&mut executor, |_| panic!("unknown tools never start"));
        assert_eq!(result_ids(&messages), ["u"]);
        let ExecutorMessage::Result { result, .. } = &messages[0] else {
            panic!("a result was expected, got {messages:?}");
        };
        assert!(result.is_error);
        assert_eq!(
            result.content,
            "<tool_use_error>Error: No such tool available: NotARealTool</tool_use_error>"
        );
        assert_eq!(executor.status("u"), Some(ToolStatus::Yielded));
    }

    #[test]
    fn a_read_then_a_write_yields_in_arrival_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("read", "Read", json!({"file_path":"a.txt"})),
            ToolSpec::known_call("Read"),
        );
        executor.add_tool(
            call(
                "write",
                "Write",
                json!({"file_path":"b.txt","content":"beta"}),
            ),
            ToolSpec::known_call("Write"),
        );
        let messages = drive_inline(&mut executor, |start| run_inline(dir.path(), start));
        assert_eq!(result_ids(&messages), ["read", "write"]);
        // Both really ran: the Read saw the bytes and the Write created a file.
        let ExecutorMessage::Result { result, .. } = &messages[0] else {
            panic!("read result missing");
        };
        assert!(result.content.contains("alpha"), "{}", result.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "beta"
        );
    }

    #[test]
    fn an_exclusive_call_never_starts_while_a_safe_call_is_executing() {
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("read", "Read", json!({"file_path":"a"})),
            ToolSpec::known_call("Read"),
        );
        executor.add_tool(
            call("write", "Write", json!({"file_path":"b","content":"x"})),
            ToolSpec::known_call("Write"),
        );
        // Start the safe call but do not complete it.
        let ExecutorAction::Start(first) = executor.next_action() else {
            panic!("the safe call must start first");
        };
        assert_eq!(first.id, "read");
        assert!(first.concurrency_safe);
        // The write is queued behind it: nothing new can start.
        assert!(matches!(executor.next_action(), ExecutorAction::Wait));
        // Complete the read: the write may now start.
        executor.complete(Completion::new("read", ToolResult::success("read", "a")));
        let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) = executor.next_action()
        else {
            panic!("the read result must be yielded first");
        };
        assert_eq!(result.id, "read");
        let ExecutorAction::Start(second) = executor.next_action() else {
            panic!("the write must start once the read is done");
        };
        assert_eq!(second.id, "write");
        assert!(!second.concurrency_safe);
    }

    #[test]
    fn malformed_tool_arguments_stop_admission_without_erasing_running_results() {
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("running", "Read", json!({"file_path":"a"})),
            ToolSpec::known_call("Read"),
        );
        executor.add_tool(
            call("queued", "Write", json!({"file_path":"b","content":"x"})),
            ToolSpec::known_call("Write"),
        );
        let start = executor.start_ready_safe().expect("the safe call starts early");
        executor.stop_queued("not executed: provider supplied invalid tool arguments");
        assert!(!start.abort.load(Ordering::SeqCst));
        assert!(executor.start_ready_safe().is_none());
        assert_eq!(executor.calls().iter().map(|call| call.id.as_str()).collect::<Vec<_>>(), ["running", "queued"]);
        // Cancellation during settlement cannot rewrite an action that the
        // worker already completed into a fictional non-execution result.
        executor.cancel();
        executor.complete(Completion::new("running", ToolResult::success("running", "actual file bytes")));
        let messages = drive_inline(&mut executor, |_| panic!("no new call may start"));
        assert_eq!(result_ids(&messages), ["running", "queued"]);
        let ExecutorMessage::Result { result: running, .. } = &messages[0] else { panic!("running result missing") };
        assert!(!running.is_error);
        assert_eq!(running.content, "actual file bytes");
        let ExecutorMessage::Result { result: queued, .. } = &messages[1] else { panic!("queued result missing") };
        assert!(queued.is_error);
        assert!(queued.content.contains("not executed"));
    }

    #[test]
    fn a_safe_call_may_start_beside_another_safe_call() {
        let mut executor = StreamingToolExecutor::<()>::new();
        for id in ["a", "b"] {
            executor.add_tool(
                call(id, "Read", json!({"file_path":"x"})),
                ToolSpec::known_call("Read"),
            );
        }
        let ExecutorAction::Start(first) = executor.next_action() else {
            panic!("first safe call starts");
        };
        assert_eq!(first.id, "a");
        let ExecutorAction::Start(second) = executor.next_action() else {
            panic!("the second safe call must start beside the first");
        };
        assert_eq!(second.id, "b");
    }

    #[test]
    fn a_wide_streamed_batch_uses_four_slots_and_refills_after_completion() {
        let mut executor = StreamingToolExecutor::<()>::new();
        for index in 0..20 {
            executor.add_tool(
                call(&format!("read-{index}"), "Read", json!({"file_path":"x"})),
                ToolSpec::known_call("Read"),
            );
        }
        for index in 0..4 {
            let start = executor.start_ready_safe().expect("a slot is available");
            assert_eq!(start.id, format!("read-{index}"));
        }
        assert!(executor.start_ready_safe().is_none());
        assert_eq!(executor.status("read-4"), Some(ToolStatus::Queued));
        assert!(matches!(executor.next_action(), ExecutorAction::Wait));
        executor
            .sender()
            .send(Completion::new(
                "read-1",
                ToolResult::success("read-1", "done"),
            ))
            .unwrap();
        assert_eq!(
            executor.start_ready_safe().map(|start| start.id),
            Some("read-4".to_owned()),
            "one completion releases exactly one slot, including mid-stream"
        );
        assert!(executor.start_ready_safe().is_none());
        assert_eq!(executor.executing_total, 4);
        assert_eq!(executor.status("read-5"), Some(ToolStatus::Queued));
    }

    #[test]
    fn configured_parallel_slots_preserve_exclusive_barriers() {
        let mut executor = StreamingToolExecutor::<()>::new().with_max_parallel(2);
        for (id, name) in [
            ("a", "Read"),
            ("b", "Read"),
            ("c", "Read"),
            ("write", "Write"),
            ("after", "Read"),
        ] {
            executor.add_tool(call(id, name, json!({})), ToolSpec::known_call(name));
        }
        assert_eq!(executor.start_ready_safe().unwrap().id, "a");
        assert_eq!(executor.start_ready_safe().unwrap().id, "b");
        assert!(executor.start_ready_safe().is_none());
        executor.complete(Completion::new("a", ToolResult::success("a", "done")));
        assert_eq!(executor.start_ready_safe().unwrap().id, "c");
        assert!(executor.start_ready_safe().is_none());
        executor.complete(Completion::new("b", ToolResult::success("b", "done")));
        assert!(executor.start_ready_safe().is_none());
        assert_eq!(executor.status("after"), Some(ToolStatus::Queued));
        executor.complete(Completion::new("c", ToolResult::success("c", "done")));
        let write = loop {
            match executor.next_action() {
                ExecutorAction::Update(_) => {}
                ExecutorAction::Start(start) => break start,
                other => panic!("the exclusive call must start next: {other:?}"),
            }
        };
        assert_eq!(write.id, "write");
        assert_eq!(executor.executing_total, 1);
        assert!(executor.start_ready_safe().is_none());
        executor.complete(Completion::new(
            "write",
            ToolResult::success("write", "done"),
        ));
        assert_eq!(executor.start_ready_safe().unwrap().id, "after");
    }

    #[test]
    fn a_zero_parallel_limit_still_allows_one_call_to_make_progress() {
        let mut executor = StreamingToolExecutor::<()>::new().with_max_parallel(0);
        for id in ["a", "b"] {
            executor.add_tool(call(id, "Read", json!({})), ToolSpec::known_call("Read"));
        }
        assert_eq!(executor.start_ready_safe().unwrap().id, "a");
        assert!(executor.start_ready_safe().is_none());
        executor.complete(Completion::new("a", ToolResult::success("a", "done")));
        assert_eq!(executor.start_ready_safe().unwrap().id, "b");
    }

    #[test]
    fn completion_order_lets_a_later_safe_result_jump_a_running_safe_call() {
        // `getCompletedResults` only breaks at an EXECUTING non-safe call, so a
        // finished safe call is yielded even when an earlier safe call is still
        // running (`StreamingToolExecutor.ts:424-439`).
        let mut executor = StreamingToolExecutor::<()>::new();
        for id in ["a", "b"] {
            executor.add_tool(
                call(id, "Read", json!({"file_path":"x"})),
                ToolSpec::known_call("Read"),
            );
        }
        assert!(matches!(executor.next_action(), ExecutorAction::Start(_)));
        assert!(matches!(executor.next_action(), ExecutorAction::Start(_)));
        executor.complete(Completion::new("b", ToolResult::success("b", "second")));
        let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) = executor.next_action()
        else {
            panic!("b completed and a is safe, so b is yielded");
        };
        assert_eq!(result.id, "b");
    }

    #[test]
    fn progress_is_yielded_immediately_and_before_results() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("read", "Read", json!({"file_path":"a.txt"})),
            ToolSpec::known_call("Read"),
        );
        let ExecutorAction::Start(start) = executor.next_action() else {
            panic!("read starts");
        };
        executor.push_progress(ProgressMessage {
            tool_use_id: start.id.clone(),
            tool_name: start.call.name.clone(),
            elapsed_seconds: 0.0,
            mcp: None,
        });
        // Progress comes out while the call is still executing.
        let ExecutorAction::Update(ExecutorMessage::Progress(frame)) = executor.next_action()
        else {
            panic!("progress must be yielded before the result");
        };
        assert_eq!(frame.tool_use_id, "read");
        assert_eq!(executor.status("read"), Some(ToolStatus::Executing));
        executor.complete(Completion::new(
            "read",
            executor_execute(dir.path(), &start.call),
        ));
        let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) = executor.next_action()
        else {
            panic!("result follows the progress");
        };
        assert_eq!(result.id, "read");
        assert!(!result.is_error);
    }

    /// Legacy hands each server `notifications/progress` frame to the tool
    /// loop's `onProgress` as `{type:'mcp_progress', …}` (`client.ts:3095-3110`);
    /// the port carries the same object on the progress message and renders it
    /// onto the `tool_progress` frame unchanged.
    #[test]
    fn mcp_progress_payload_survives_the_message_to_frame_hop() {
        let payload = json!({
            "type": "mcp_progress",
            "status": "progress",
            "serverName": "remote",
            "toolName": "slow",
            "progress": 2.0,
            "total": 5.0,
            "progressMessage": "halfway",
        });
        let message = ProgressMessage {
            tool_use_id: "toolu-1".into(),
            tool_name: "mcp__remote__slow".into(),
            elapsed_seconds: 1.5,
            mcp: Some(payload.clone()),
        };
        let frame = message.to_frame();
        assert_eq!(frame.tool_use_id, "toolu-1");
        assert_eq!(frame.tool_name, "mcp__remote__slow");
        assert_eq!(frame.elapsed_time_seconds, 1.5);
        assert_eq!(frame.mcp.as_ref(), Some(&payload));

        // Disabled default (and every shell tick): no payload, so the frame is
        // the plain legacy envelope.
        let plain = ProgressMessage {
            mcp: None,
            ..message
        };
        assert_eq!(plain.to_frame().mcp, None);
    }

    /// The payload must also survive the executor's queue, which is how the
    /// live driver receives it: MCP progress is attached to the call's
    /// `Completion` and yielded before the result.
    #[test]
    fn mcp_progress_payload_survives_the_executor_queue() {
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("mcp", "mcp__remote__slow", json!({})),
            ToolSpec::known_call("mcp__remote__slow"),
        );
        let ExecutorAction::Start(start) = executor.next_action() else {
            panic!("mcp call starts");
        };
        let payload = json!({
            "type": "mcp_progress",
            "status": "progress",
            "serverName": "remote",
            "toolName": "slow",
            "progress": 1.0,
        });
        executor.complete(Completion {
            id: start.id.clone(),
            result: ToolResult::success(start.id.clone(), "done"),
            progress: vec![ProgressMessage {
                tool_use_id: start.id.clone(),
                tool_name: start.call.name.clone(),
                elapsed_seconds: 0.25,
                mcp: Some(payload.clone()),
            }],
            attachment: None,
        });
        let ExecutorAction::Update(ExecutorMessage::Progress(message)) = executor.next_action()
        else {
            panic!("progress must be yielded before the result");
        };
        assert_eq!(message.mcp.as_ref(), Some(&payload));
        assert_eq!(message.to_frame().mcp.as_ref(), Some(&payload));
    }

    fn executor_execute(dir: &std::path::Path, call: &ToolCall) -> ToolResult {
        tools(dir).execute(call)
    }

    #[test]
    fn discard_suppresses_buffered_results_and_never_starts_queued_calls() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("one", "Read", json!({"file_path":"a.txt"})),
            ToolSpec::known_call("Read"),
        );
        executor.add_tool(
            call("two", "Write", json!({"file_path":"b.txt","content":"x"})),
            ToolSpec::known_call("Write"),
        );
        let ExecutorAction::Start(start) = executor.next_action() else {
            panic!("first call starts");
        };
        // The first call finishes and its result is buffered but not yet yielded.
        executor.complete(Completion::new(
            "one",
            executor_execute(dir.path(), &start.call),
        ));
        executor.discard();
        // But a real execution may still be in flight; the abort flag is set.
        assert!(start.abort.load(Ordering::SeqCst));
        assert!(matches!(executor.next_action(), ExecutorAction::Done));
        assert_eq!(executor.yielded_count(), 0);
        assert!(!dir.path().join("b.txt").exists());

        // Even `finish` (legacy's `getRemainingResults`) yields nothing.
        assert!(executor.finish().is_empty());
    }

    #[test]
    fn interrupt_abandons_cancel_calls_but_a_block_call_keeps_its_real_result() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cancel.txt"), "cancel bytes").unwrap();
        std::fs::write(dir.path().join("block.txt"), "block bytes").unwrap();
        let interrupted = Arc::new(AtomicBool::new(false));
        let probe = Arc::clone(&interrupted);
        let mut executor =
            StreamingToolExecutor::<()>::new().with_cancel_reason(Arc::new(move || {
                probe
                    .load(Ordering::SeqCst)
                    .then_some(CancelReason::Interrupt)
            }));
        executor.add_tool(
            call("cancel", "Read", json!({"file_path":"cancel.txt"})),
            ToolSpec::known_call("Read").with_interrupt_behavior(InterruptBehavior::Cancel),
        );
        executor.add_tool(
            call("block", "Read", json!({"file_path":"block.txt"})),
            ToolSpec::known_call("Read").with_interrupt_behavior(InterruptBehavior::Block),
        );
        // Both are concurrency-safe, so both are executing when the interrupt
        // arrives. One block tool in flight makes the turn non-interruptible
        // (`StreamingToolExecutor.ts:254-260`).
        let ExecutorAction::Start(cancel_start) = executor.next_action() else {
            panic!("the cancelling call starts");
        };
        let ExecutorAction::Start(block_start) = executor.next_action() else {
            panic!("the blocking call starts beside it");
        };
        assert!(!executor.has_interruptible_tool_in_progress());
        interrupted.store(true, Ordering::SeqCst);

        // The blocking call finishes for real: an 'interrupt' does not cancel it.
        executor.complete(Completion::new(
            "block",
            executor_execute(dir.path(), &block_start.call),
        ));
        // The cancelling call's successful result is replaced by REJECT_MESSAGE.
        let cancel_result = executor_execute(dir.path(), &cancel_start.call);
        assert!(cancel_result.content.contains("cancel bytes"));
        executor.complete(Completion::new("cancel", cancel_result));

        let messages = drive_inline(&mut executor, |start| {
            panic!("both calls already started, got {}", start.id)
        });
        // Arrival order, not completion order: the cancelling call was queued
        // first, so its synthetic result is yielded first.
        assert_eq!(result_ids(&messages), ["cancel", "block"]);
        let ExecutorMessage::Result { result, .. } = &messages[0] else {
            panic!("cancel result expected");
        };
        assert!(result.is_error);
        assert_eq!(result.content, crate::permissions::REJECT_MESSAGE);
        let ExecutorMessage::Result { result, .. } = &messages[1] else {
            panic!("block result expected");
        };
        assert!(!result.is_error);
        assert!(result.content.contains("block bytes"));
    }

    #[test]
    fn a_plain_abort_cancels_every_call_even_a_block_one() {
        // Legacy only consults `interruptBehavior` for the 'interrupt' reason;
        // any other abort cancels everything (`StreamingToolExecutor.ts:228`).
        let interrupted = Arc::new(AtomicBool::new(true));
        let probe = Arc::clone(&interrupted);
        let mut executor =
            StreamingToolExecutor::<()>::new().with_cancel_reason(Arc::new(move || {
                probe.load(Ordering::SeqCst).then_some(CancelReason::Abort)
            }));
        executor.add_tool(
            call("block", "Read", json!({"file_path":"a"})),
            ToolSpec::known_call("Read").with_interrupt_behavior(InterruptBehavior::Block),
        );
        let messages = drive_inline(&mut executor, |_| panic!("an aborted call never starts"));
        assert_eq!(result_ids(&messages), ["block"]);
        let ExecutorMessage::Result { result, .. } = &messages[0] else {
            panic!("result expected");
        };
        assert!(result.is_error);
        assert_eq!(result.content, crate::permissions::REJECT_MESSAGE);
    }

    #[test]
    fn an_interrupt_releases_a_queued_block_call_after_the_cancel_call_abandons() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "queued block ran").unwrap();
        let interrupted = Arc::new(AtomicBool::new(false));
        let probe = Arc::clone(&interrupted);
        let mut executor =
            StreamingToolExecutor::<()>::new().with_cancel_reason(Arc::new(move || {
                probe
                    .load(Ordering::SeqCst)
                    .then_some(CancelReason::Interrupt)
            }));
        // The exclusive Bash keeps the Read queued while it executes.
        executor.add_tool(
            call("bash", "Bash", json!({"command":"echo hi"})),
            ToolSpec::known_call("Bash").with_interrupt_behavior(InterruptBehavior::Cancel),
        );
        executor.add_tool(
            call("block", "Read", json!({"file_path":"a.txt"})),
            ToolSpec::known_call("Read").with_interrupt_behavior(InterruptBehavior::Block),
        );
        let ExecutorAction::Start(_) = executor.next_action() else {
            panic!("the exclusive call starts");
        };
        // The interrupt arrives while Bash runs; its success is replaced and the
        // queued blocking Read is released.
        interrupted.store(true, Ordering::SeqCst);
        executor.complete(Completion::new("bash", ToolResult::success("bash", "hi")));
        assert_eq!(executor.status("bash"), Some(ToolStatus::Completed));
        let messages = drive_inline(&mut executor, |start| {
            assert_eq!(start.id, "block", "only the blocking call may start");
            run_inline(dir.path(), start)
        });
        assert_eq!(result_ids(&messages), ["bash", "block"]);
        let ExecutorMessage::Result { result, .. } = &messages[0] else {
            panic!("bash result expected");
        };
        assert!(result.is_error, "the cancelling Bash is abandoned");
        assert_eq!(result.content, crate::permissions::REJECT_MESSAGE);
        let ExecutorMessage::Result { result, .. } = &messages[1] else {
            panic!("block result expected");
        };
        assert!(!result.is_error);
        assert!(result.content.contains("queued block ran"));
    }

    #[test]
    fn interruptible_state_is_true_only_while_every_executing_call_cancels() {
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("cancel", "Read", json!({"file_path":"a"})),
            ToolSpec::known_call("Read").with_interrupt_behavior(InterruptBehavior::Cancel),
        );
        assert!(!executor.has_interruptible_tool_in_progress());
        assert!(matches!(executor.next_action(), ExecutorAction::Start(_)));
        assert!(executor.has_interruptible_tool_in_progress());

        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("block", "Read", json!({"file_path":"a"})),
            ToolSpec::known_call("Read").with_interrupt_behavior(InterruptBehavior::Block),
        );
        assert!(matches!(executor.next_action(), ExecutorAction::Start(_)));
        assert!(!executor.has_interruptible_tool_in_progress());
    }

    #[test]
    fn the_interrupt_behavior_defaults_to_block() {
        assert_eq!(
            ToolSpec::known_call("Read").interrupt_behavior,
            InterruptBehavior::Block
        );
        assert_eq!(
            ToolSpec::unknown().interrupt_behavior,
            InterruptBehavior::Block
        );
    }

    #[test]
    fn cancel_synthesizes_the_legacy_reject_message_for_queued_calls() {
        let mut executor = StreamingToolExecutor::<()>::new().with_cancel(Arc::new(|| true));
        executor.add_tool(
            call("queued", "Write", json!({"file_path":"b","content":"x"})),
            ToolSpec::known_call("Write"),
        );
        let messages = drive_inline(&mut executor, |_| panic!("a cancelled call never starts"));
        assert_eq!(result_ids(&messages), ["queued"]);
        let ExecutorMessage::Result { result, .. } = &messages[0] else {
            panic!("result expected");
        };
        assert!(result.is_error);
        assert_eq!(result.content, crate::permissions::REJECT_MESSAGE);
    }

    #[test]
    fn cancellation_stops_queued_calls_but_preserves_started_results() {
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("started", "Read", json!({"file_path":"a"})),
            ToolSpec::known_call("Read"),
        );
        executor.add_tool(
            call("queued", "Write", json!({"file_path":"b","content":"x"})),
            ToolSpec::known_call("Write"),
        );
        let ExecutorAction::Start(start) = executor.next_action() else {
            panic!("the first call should start before cancellation");
        };

        executor.cancel_and_preserve_started("not executed: request cancelled");
        assert!(start.abort.load(Ordering::SeqCst));
        // The worker may have crossed its side-effect boundary before seeing
        // cancellation. Its real completion must remain paired with the call.
        executor.complete(Completion::new(
            "started",
            ToolResult::success("started", "side effect completed"),
        ));

        let messages = drive_inline(&mut executor, |start| {
            panic!("a queued call must not start after cancellation: {}", start.id)
        });
        assert_eq!(result_ids(&messages), ["started", "queued"]);
        let ExecutorMessage::Result { result, .. } = &messages[0] else {
            panic!("started result expected");
        };
        assert!(!result.is_error);
        assert_eq!(result.content, "side effect completed");
        let ExecutorMessage::Result { result, .. } = &messages[1] else {
            panic!("queued result expected");
        };
        assert!(result.is_error);
        assert_eq!(result.content, "not executed: request cancelled");
    }

    #[test]
    fn preserved_result_survives_external_cancel_before_inline_completion() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let probe = Arc::clone(&cancelled);
        let mut executor = StreamingToolExecutor::<&str>::new()
            .with_preserved_started_results()
            .with_cancel(Arc::new(move || probe.load(Ordering::SeqCst)));
        executor.add_tool(
            call("started", "Read", json!({"file_path":"a"})),
            ToolSpec::known_call("Read"),
        );
        executor.add_tool(
            call("queued", "Write", json!({"file_path":"b","content":"x"})),
            ToolSpec::known_call("Write"),
        );
        let ExecutorAction::Start(_) = executor.next_action() else {
            panic!("the first call starts before cancellation");
        };

        // The driver's previous cancellation check saw false. The tool has
        // crossed its side-effect boundary when the token changes, and inline
        // completion reaches apply_completion before the next driver check.
        cancelled.store(true, Ordering::SeqCst);
        executor.complete(Completion {
            id: "started".into(),
            result: ToolResult::success("started", "actual inline result"),
            progress: Vec::new(),
            attachment: Some("inline attachment"),
        });
        executor.cancel_and_preserve_started("not executed: request cancelled");

        let ExecutorAction::Update(ExecutorMessage::Result { result, attachment }) =
            executor.next_action()
        else {
            panic!("the started call must retain its result");
        };
        assert_eq!(result.id, "started");
        assert!(!result.is_error);
        assert_eq!(result.content, "actual inline result");
        assert_eq!(attachment, Some("inline attachment"));
        let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) = executor.next_action()
        else {
            panic!("the queued call must receive a non-execution result");
        };
        assert_eq!(result.id, "queued");
        assert!(result.is_error);
        assert_eq!(result.content, "not executed: request cancelled");
        assert!(matches!(executor.next_action(), ExecutorAction::Done));
    }

    #[test]
    fn preserved_result_survives_external_cancel_before_channel_drain() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let probe = Arc::clone(&cancelled);
        let mut executor = StreamingToolExecutor::<&str>::new()
            .with_preserved_started_results()
            .with_cancel(Arc::new(move || probe.load(Ordering::SeqCst)));
        executor.add_tool(
            call("started", "Read", json!({"file_path":"a"})),
            ToolSpec::known_call("Read"),
        );
        executor.add_tool(
            call("queued", "Write", json!({"file_path":"b","content":"x"})),
            ToolSpec::known_call("Write"),
        );
        let ExecutorAction::Start(_) = executor.next_action() else {
            panic!("the first call starts before cancellation");
        };
        executor
            .sender()
            .send(Completion {
                id: "started".into(),
                result: ToolResult::success("started", "actual worker result"),
                progress: Vec::new(),
                attachment: Some("worker attachment"),
            })
            .unwrap();

        // A worker already reported success, but next_action has not consumed
        // its channel yet. Cancellation changes after the driver's check and
        // before next_action folds that completion into executor state.
        cancelled.store(true, Ordering::SeqCst);
        let ExecutorAction::Update(ExecutorMessage::Result { result, attachment }) =
            executor.next_action()
        else {
            panic!("the worker completion must retain its result");
        };
        assert_eq!(result.id, "started");
        assert!(!result.is_error);
        assert_eq!(result.content, "actual worker result");
        assert_eq!(attachment, Some("worker attachment"));

        // The later driver check may now request settlement. It must not be
        // needed to save the already-consumed real completion above.
        executor.cancel_and_preserve_started("not executed: request cancelled");
        let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) = executor.next_action()
        else {
            panic!("the queued call must receive a non-execution result");
        };
        assert_eq!(result.id, "queued");
        assert!(result.is_error);
        assert_eq!(result.content, "not executed: request cancelled");
        assert!(matches!(executor.next_action(), ExecutorAction::Done));
    }

    #[test]
    fn a_bash_error_cancels_siblings_with_the_legacy_text() {
        let mut executor = StreamingToolExecutor::<()>::new();
        // A safe call and an exclusive one cannot run together, so model the
        // cascade the way it is reachable: the Bash call completes with an
        // error while a later queued call waits behind it.
        executor.add_tool(
            call("bash", "Bash", json!({"command":"exit 1"})),
            ToolSpec::known_call("Bash"),
        );
        executor.add_tool(
            call("later", "Read", json!({"file_path":"a"})),
            ToolSpec::known_call("Read"),
        );
        let ExecutorAction::Start(start) = executor.next_action() else {
            panic!("bash starts");
        };
        executor.complete(Completion::new(
            "bash",
            ToolResult::failure("bash", "command failed"),
        ));
        let messages = drive_inline(&mut executor, |start| {
            panic!("the cancelled sibling must not start: {}", start.id)
        });
        assert_eq!(result_ids(&messages), ["bash", "later"]);
        let ExecutorMessage::Result { result, .. } = &messages[1] else {
            panic!("sibling result expected");
        };
        assert!(result.is_error);
        assert_eq!(
            result.content,
            "<tool_use_error>Cancelled: parallel tool call Bash(exit 1) errored</tool_use_error>"
        );
        assert!(start.abort.load(Ordering::SeqCst));
    }

    #[test]
    fn a_failing_read_does_not_cancel_its_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let mut executor = StreamingToolExecutor::<()>::new();
        for id in ["a", "b"] {
            executor.add_tool(
                call(id, "Read", json!({"file_path":"missing"})),
                ToolSpec::known_call("Read"),
            );
        }
        assert!(matches!(executor.next_action(), ExecutorAction::Start(_)));
        assert!(matches!(executor.next_action(), ExecutorAction::Start(_)));
        executor.complete(Completion::new(
            "a",
            ToolResult::failure("a", "file not found"),
        ));
        executor.complete(Completion::new("b", ToolResult::success("b", "second")));
        // The pipelined order: `a`'s buffered result, then `b`'s.
        let first = executor.next_action();
        let second = executor.next_action();
        let ids = [first, second]
            .iter()
            .filter_map(|action| match action {
                ExecutorAction::Update(ExecutorMessage::Result { result, .. }) => {
                    Some(result.id.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, ["a", "b"]);
        assert!(
            !matches!(
                executor.next_action(),
                ExecutorAction::Update(ExecutorMessage::Result { result, .. })
                    if result.content.contains("Cancelled")
            ),
            "reads are independent; only Bash cascades"
        );
    }

    #[test]
    fn worker_completions_arrive_through_the_channel() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "channel").unwrap();
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("read", "Read", json!({"file_path":"a.txt"})),
            ToolSpec::known_call("Read"),
        );
        let ExecutorAction::Start(start) = executor.next_action() else {
            panic!("read starts");
        };
        let sender = executor.sender();
        let work = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let mut local = LocalTools::new(&work).unwrap();
            let result = local.execute(&start.call);
            sender
                .send(Completion::new("read", result))
                .expect("the executor outlives its worker");
        });
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match executor.next_action() {
                ExecutorAction::Update(ExecutorMessage::Result { result, .. }) => {
                    seen.push(result);
                    break;
                }
                ExecutorAction::Wait => continue,
                other => panic!("unexpected action {other:?}"),
            }
        }
        assert_eq!(seen.len(), 1);
        assert!(seen[0].content.contains("channel"));
    }

    #[test]
    fn a_start_that_ignores_its_abort_flag_is_replaced_by_the_synthetic_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("one", "Read", json!({"file_path":"a.txt"})),
            ToolSpec::known_call("Read"),
        );
        let ExecutorAction::Start(start) = executor.next_action() else {
            panic!("read starts");
        };
        executor.cancel();
        // The worker ran to completion and reports a success anyway.
        let result = executor_execute(dir.path(), &start.call);
        assert!(!result.is_error);
        executor.complete(Completion::new("one", result));
        let messages = executor.finish();
        let ExecutorMessage::Result { result, .. } = &messages[0] else {
            panic!("result expected");
        };
        assert!(result.is_error);
        assert_eq!(result.content, crate::permissions::REJECT_MESSAGE);
    }

    #[test]
    fn attachments_ride_with_the_result() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let mut executor = StreamingToolExecutor::<Vec<ContentBlock>>::new();
        executor.add_tool(
            call("read", "Read", json!({"file_path":"a.txt"})),
            ToolSpec::known_call("Read"),
        );
        let ExecutorAction::Start(start) = executor.next_action() else {
            panic!("read starts");
        };
        let mut completion = Completion::new("read", ToolResult::success("read", "a"));
        completion.attachment = Some(vec![ContentBlock::Text("[Image: original 1x1]".into())]);
        executor.complete(completion);
        let ExecutorAction::Update(ExecutorMessage::Result { attachment, .. }) =
            executor.next_action()
        else {
            panic!("result expected");
        };
        let Some(attachment) = attachment else {
            panic!("the attachment must ride with the result");
        };
        assert_eq!(attachment.len(), 1);
        match &attachment[0] {
            ContentBlock::Text(text) => assert_eq!(text, "[Image: original 1x1]"),
            other => panic!("unexpected attachment block {other:?}"),
        }
    }

    #[test]
    fn safe_calls_really_run_concurrently() {
        // Two safe calls whose runners each wait until BOTH have started. A
        // driver that ran them sequentially would hit the deadline and fail.
        let count = Arc::new(AtomicUsize::new(0));
        let mut executor = StreamingToolExecutor::<()>::new();
        for id in ["a", "b"] {
            executor.add_tool(
                call(id, "Read", json!({"file_path":"x"})),
                ToolSpec::known_call("Read"),
            );
        }
        let mut workers = Vec::new();
        let mut starts = Vec::new();
        for _ in 0..2 {
            let ExecutorAction::Start(start) = executor.next_action() else {
                panic!("both safe calls must be startable");
            };
            starts.push(start.id.clone());
            let sender = executor.sender();
            let count = Arc::clone(&count);
            workers.push(std::thread::spawn(move || {
                count.fetch_add(1, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(5);
                while count.load(Ordering::SeqCst) < 2 {
                    assert!(Instant::now() < deadline, "calls did not overlap");
                    std::thread::sleep(Duration::from_millis(5));
                }
                sender
                    .send(Completion::new(start.id, ToolResult::success("id", "ran")))
                    .unwrap();
            }));
        }
        let mut results = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        while results < 2 && Instant::now() < deadline {
            match executor.next_action() {
                ExecutorAction::Update(ExecutorMessage::Result { .. }) => results += 1,
                ExecutorAction::Update(ExecutorMessage::Progress(_)) => {}
                ExecutorAction::Wait => continue,
                ExecutorAction::Done => break,
                ExecutorAction::Start(start) => panic!("extra start {}", start.id),
            }
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(results, 2, "both concurrent workers completed");
        assert_eq!(starts.len(), 2);
    }

    #[test]
    fn the_driver_sees_calls_that_overlap() {
        // The scheduler's half of the concurrency guarantee, without threads:
        // two safe calls are both Executing before either completes.
        let mut executor = StreamingToolExecutor::<()>::new();
        for id in ["a", "b"] {
            executor.add_tool(
                call(id, "Read", json!({"file_path":"x"})),
                ToolSpec::known_call("Read"),
            );
        }
        assert!(matches!(executor.next_action(), ExecutorAction::Start(_)));
        assert!(matches!(executor.next_action(), ExecutorAction::Start(_)));
        assert_eq!(executor.status("a"), Some(ToolStatus::Executing));
        assert_eq!(executor.status("b"), Some(ToolStatus::Executing));
    }

    #[test]
    fn start_ready_safe_starts_a_safe_call_and_stops_at_a_queued_exclusive_one() {
        // The mid-stream pump: the Read may begin while the provider stream is
        // still open, but the Write behind it may not, and neither may the
        // second Read that sits behind the Write.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("read1", "Read", json!({"file_path":"a.txt"})),
            ToolSpec::known_call("Read"),
        );
        executor.add_tool(
            call(
                "write",
                "Write",
                json!({"file_path":"b.txt","content":"beta"}),
            ),
            ToolSpec::known_call("Write"),
        );
        executor.add_tool(
            call("read2", "Read", json!({"file_path":"a.txt"})),
            ToolSpec::known_call("Read"),
        );
        let first = executor
            .start_ready_safe()
            .expect("the first safe call starts mid-stream");
        assert_eq!(first.id, "read1");
        assert!(first.concurrency_safe);
        assert_eq!(executor.status("read1"), Some(ToolStatus::Executing));
        assert!(
            executor.start_ready_safe().is_none(),
            "a queued exclusive call stops the mid-stream pump"
        );
        assert_eq!(executor.status("write"), Some(ToolStatus::Queued));
        assert_eq!(
            executor.status("read2"),
            Some(ToolStatus::Queued),
            "nothing behind a queued exclusive call may start early"
        );

        // The safe call finishes during the stream; its result is buffered and
        // yielded first after the turn, before the exclusive call starts.
        executor.complete(Completion::new(
            "read1",
            executor_execute(dir.path(), &first.call),
        ));
        let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) = executor.next_action()
        else {
            panic!("the buffered read result must be yielded first");
        };
        assert_eq!(result.id, "read1");
        assert!(result.content.contains("alpha"));
        let ExecutorAction::Start(write) = executor.next_action() else {
            panic!("the exclusive call starts after the turn");
        };
        assert_eq!(write.id, "write");
        assert!(!write.concurrency_safe);
    }

    #[test]
    fn start_ready_safe_starts_the_whole_safe_group() {
        let mut executor = StreamingToolExecutor::<()>::new();
        for id in ["a", "b"] {
            executor.add_tool(
                call(id, "Read", json!({"file_path":"x"})),
                ToolSpec::known_call("Read"),
            );
        }
        assert_eq!(
            executor.start_ready_safe().map(|start| start.id),
            Some("a".into())
        );
        assert_eq!(
            executor.start_ready_safe().map(|start| start.id),
            Some("b".into())
        );
        assert!(executor.start_ready_safe().is_none());
        assert_eq!(executor.status("a"), Some(ToolStatus::Executing));
        assert_eq!(executor.status("b"), Some(ToolStatus::Executing));
    }

    #[test]
    fn live_progress_shares_the_start_frames_throttle_window() {
        let throttle = Arc::new(Mutex::new(ToolProgressState::default()));
        let mut executor =
            StreamingToolExecutor::<()>::new().with_progress_throttle(Arc::clone(&throttle));
        executor.add_tool(
            call("read", "Read", json!({"file_path":"x"})),
            ToolSpec::known_call("Read"),
        );
        let start = executor.start_ready_safe().expect("read starts");
        let reporter = executor.progress_reporter(&start.id, &start.call.name);
        reporter.tick();
        let frames = executor.take_pending_progress();
        assert_eq!(frames.len(), 1, "the first live tick is the start frame");
        assert_eq!(frames[0].elapsed_seconds, 0.0);
        assert_eq!(frames[0].tool_use_id, "read");

        // A live tick inside the 30 s window is suppressed by the same state.
        reporter.tick_frame_at(Instant::now() + Duration::from_secs(1));
        assert!(executor.take_pending_progress().is_empty());

        // After the window the tick is forwarded through the same queue.
        let frame = reporter
            .tick_frame_at(Instant::now() + Duration::from_secs(31))
            .expect("a tick after the throttle window passes");
        assert_eq!(frame.tool_use_id, "read");
        assert!(
            frame.elapsed_seconds >= 30.0,
            "the live frame carries the measured elapsed time: {}",
            frame.elapsed_seconds
        );
        // A tick inside the new window is suppressed too.
        assert!(
            reporter
                .tick_frame_at(Instant::now() + Duration::from_secs(32))
                .is_none()
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_running_shell_reports_progress_through_the_local_tools_seam() {
        // Real execution, real process: the shell poll loop must call the
        // progress callback while the child is alive. The executor-side
        // throttle is not involved here; this pins the LocalTools seam.
        let dir = tempfile::tempdir().unwrap();
        let mut local = tools(dir.path());
        let slow = call(
            "slow",
            "Bash",
            json!({"command":"powershell -NoProfile -Command \"Start-Sleep -Seconds 2\"","description":"slow"}),
        );
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&ticks);
        let result = local.execute_with_cancel_progress(&slow, || false, &mut move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        assert!(!result.is_error, "{}", result.content);
        assert!(
            ticks.load(Ordering::SeqCst) >= 2,
            "the poll loop must report progress while the shell runs (saw {})",
            ticks.load(Ordering::SeqCst)
        );
    }

    /// A repeated `tool_use` id must own exactly one slot.
    ///
    /// A second slot with the same id can never be completed — completions are
    /// matched by id — so before this guard the call ran twice (both starts went
    /// out, one result landed) and the driver then waited on the orphaned
    /// `Executing` slot forever. Here: one start, one result, and `Done`.
    #[test]
    fn a_repeated_tool_use_id_starts_once_and_still_reaches_done() {
        let mut executor = StreamingToolExecutor::<()>::new();
        let spec = ToolSpec::known_call("Read");
        executor.add_tool(call("dup", "Read", json!({"file_path":"a"})), spec);
        executor.add_tool(call("dup", "Read", json!({"file_path":"a"})), spec);
        assert_eq!(executor.duplicate_adds(), 1);
        assert_eq!(executor.status("dup"), Some(ToolStatus::Queued));

        let mut starts = 0;
        let messages = drive_inline(&mut executor, |start| {
            starts += 1;
            Completion::new(&start.id, ToolResult::success(&start.id, "once"))
        });
        assert_eq!(starts, 1, "a duplicate id must not execute twice");
        assert_eq!(result_ids(&messages), ["dup"]);
        assert_eq!(executor.status("dup"), Some(ToolStatus::Yielded));
        // `drive_inline` only returns on `Done`: the orphaned slot that used to
        // keep `next_action` in `Wait` is gone.
    }

    /// An id that cannot pair with anything the model sent is not queued, and it
    /// must not leave a slot behind that stops the driver from finishing.
    #[test]
    fn a_blank_tool_use_id_is_ignored_and_the_executor_still_finishes() {
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            call("", "Read", json!({"file_path":"a"})),
            ToolSpec::known_call("Read"),
        );
        assert_eq!(executor.duplicate_adds(), 1);
        assert!(matches!(executor.next_action(), ExecutorAction::Done));
        assert!(executor.finish().is_empty());
    }

    #[test]
    fn describe_call_uses_the_legacy_subject_and_truncation() {
        assert_eq!(
            describe_call(&call("x", "Bash", json!({"command":"npm install"}))),
            "Bash(npm install)"
        );
        assert_eq!(
            describe_call(&call("x", "Read", json!({"file_path":"/a/b.txt"}))),
            "Read(/a/b.txt)"
        );
        assert_eq!(
            describe_call(&call("x", "TodoWrite", json!({}))),
            "TodoWrite"
        );
        let long = "x".repeat(60);
        let described = describe_call(&call("x", "Bash", json!({"command": long})));
        assert_eq!(described, format!("Bash({}\u{2026})", "x".repeat(40)));
    }
}
