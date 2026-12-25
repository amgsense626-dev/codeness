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
use crate::tools::{ToolCall, ToolResult, is_concurrency_safe_call};
use crate::tty::ToolProgressState;
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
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
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    /// The spec for a call the caller has already matched to a tool, deriving
    /// concurrency safety from the input-aware legacy declaration
    /// ([`is_concurrency_safe_call`]):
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
    /// Sum of the per-tool progress queue lengths, excluding channel messages
    /// until they are applied. The stream polls after every `tool_use`, so an
    /// empty poll must not scan a growing batch behind an exclusive barrier.
    pending_progress_count: usize,
    /// Nonempty progress queues in arrival order. A tick from a slow worker
    /// can precede the next result without restarting the result scan.
    progress_slots: BTreeSet<usize>,
    /// Slots in Completed state. Between starts the remaining queue may be
    /// large, but an empty update poll can skip it entirely.
    pending_result_count: usize,
    #[cfg(test)]
    pending_progress_scan_visits: usize,
    #[cfg(test)]
    update_scan_visits: usize,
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
    /// First slot that may be completed or an executing exclusive barrier.
    /// An earlier worker can become ready again, so rewind on either transition.
    result_cursor: usize,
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
            pending_progress_count: 0,
            progress_slots: BTreeSet::new(),
            pending_result_count: 0,
            #[cfg(test)]
            pending_progress_scan_visits: 0,
            #[cfg(test)]
            update_scan_visits: 0,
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
            result_cursor: 0,
            start_cursor: 0,
            executing_total: 0,
            executing_safe: 0,
            max_parallel: DEFAULT_MAX_PARALLEL,
            duplicate_adds: 0,
            preserve_started_results: false,
        }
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
            self.pending_result_count += 1;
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
    #[cfg(test)]
    pub fn cancel(&mut self) {
        self.abort_all();
    }

    /// Stop admission after a provider protocol failure. Calls already running
    /// retain their real completion; calls that never started get an explicit
    /// non-execution result. Unlike cancel/discard this does not replace a
    /// successful worker result with a synthetic interruption.
    pub fn stop_queued(&mut self, reason: &str) {
        self.preserve_started_results = true;
        for (index, tool) in self.tools.iter_mut().enumerate() {
            if tool.status == ToolStatus::Queued {
                self.result_cursor = self.result_cursor.min(index);
                tool.status = ToolStatus::Completed;
                tool.result = Some(ToolResult::failure(&tool.id, reason));
                self.pending_result_count += 1;
            }
        }
    }

    /// Stop admitting calls, request cancellation of in-flight work, and keep
    /// its eventual real result for durable settlement. Calls that never
    /// started receive an explicit non-execution result.
    pub fn cancel_and_preserve_started(&mut self, reason: &str) {
        self.preserve_started_results = true;
        for (index, tool) in self.tools.iter_mut().enumerate() {
            match tool.status {
                ToolStatus::Queued => {
                    self.result_cursor = self.result_cursor.min(index);
                    tool.status = ToolStatus::Completed;
                    tool.result = Some(ToolResult::failure(&tool.id, reason));
                    self.pending_result_count += 1;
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
        if let Some(&slot) = self.tool_index.get(&message.tool_use_id) {
            self.enqueue_progress(slot, message);
        }
    }

    fn enqueue_progress(&mut self, slot: usize, message: ProgressMessage) {
        let queue = &mut self.tools[slot].pending_progress;
        if queue.is_empty() {
            self.progress_slots.insert(slot);
        }
        queue.push_back(message);
        self.pending_progress_count += 1;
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
        self.drain_worker_messages();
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
        self.drain_worker_messages();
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
        self.drain_worker_messages();
        if self.discarded || self.pending_progress_count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.pending_progress_count);
        while let Some(slot) = self.progress_slots.pop_first() {
            #[cfg(test)]
            {
                self.pending_progress_scan_visits += 1;
            }
            out.extend(self.tools[slot].pending_progress.drain(..));
        }
        self.pending_progress_count = 0;
        out
    }

    fn drain_worker_messages(&mut self) {
        self.drain_live_progress();
        while let Ok(completion) = self.rx.try_recv() {
            self.apply_completion(completion);
        }
    }

    fn drain_live_progress(&mut self) {
        while let Ok(message) = self.progress_rx.try_recv() {
            self.apply_progress(message);
        }
    }

    fn apply_progress(&mut self, message: ProgressMessage) {
        if let Some(&slot) = self.tool_index.get(&message.tool_use_id)
            && matches!(
                self.tools[slot].status,
                ToolStatus::Queued | ToolStatus::Executing
            )
        {
            // A late tick from a worker that already reported its result must
            // not produce a frame after the result.
            self.enqueue_progress(slot, message);
        }
    }

    /// The next thing the driver must do.
    pub fn next_action(&mut self) -> ExecutorAction<A> {
        loop {
            // 1. Fold in whatever workers reported since the last call.
            self.drain_worker_messages();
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
        if self.pending_progress_count == 0 && self.pending_result_count == 0 {
            return None;
        }
        while self.yield_cursor < self.tools.len()
            && self.tools[self.yield_cursor].status == ToolStatus::Yielded
        {
            self.yield_cursor += 1;
        }
        self.result_cursor = self.result_cursor.max(self.yield_cursor);
        // Direct pushes to the already-yielded prefix are only visible to
        // take_pending_progress, just as in the original arrival-order scan.
        let start = self
            .progress_slots
            .range(self.yield_cursor..self.result_cursor)
            .next()
            .copied()
            .unwrap_or(self.result_cursor);
        for index in start..self.tools.len() {
            #[cfg(test)]
            {
                self.update_scan_visits += 1;
            }
            let tool = &mut self.tools[index];
            if let Some(progress) = tool.pending_progress.pop_front() {
                self.result_cursor = self.result_cursor.max(index);
                if tool.pending_progress.is_empty() {
                    self.progress_slots.remove(&index);
                }
                self.pending_progress_count -= 1;
                return Some(ExecutorMessage::Progress(progress));
            }
            if tool.status == ToolStatus::Completed {
                self.result_cursor = index + 1;
                tool.status = ToolStatus::Yielded;
                self.pending_result_count -= 1;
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
                self.result_cursor = index;
                break;
            }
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
                self.pending_result_count += 1;
                self.result_cursor = self.result_cursor.min(index);
                return StartOutcome::Synthetic;
            }
            self.tools[index].status = ToolStatus::Executing;
            self.executing_total += 1;
            if concurrency_safe {
                self.executing_safe += 1;
            } else {
                self.result_cursor = self.result_cursor.min(index);
            }
            let abort = Arc::clone(&self.tools[index].abort);
            return StartOutcome::Started(ToolStart { id, call, abort });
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
        // Progress and completions travel on separate channels. A worker can
        // tick after our last poll and then wake recv_timeout with its result.
        // Drain again while the call still accepts ticks, before appending
        // completion progress and closing the slot.
        self.drain_live_progress();
        self.executing_total = self.executing_total.saturating_sub(1);
        if self.tools[index].concurrency_safe {
            self.executing_safe = self.executing_safe.saturating_sub(1);
        }
        for progress in completion.progress {
            self.enqueue_progress(index, progress);
        }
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
        self.pending_result_count += 1;
        self.result_cursor = self.result_cursor.min(index);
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
#[path = "../tests/streaming_progress_regressions.rs"]
mod streaming_progress_regressions;

#[cfg(test)]
mod executor_tests {
    use super::*;

    const READ: ToolSpec = ToolSpec {
        known: true,
        concurrency_safe: true,
        interrupt_behavior: InterruptBehavior::Block,
    };

    fn read(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: "Read".to_owned(),
            input: serde_json::json!({"file_path": "synthetic"}),
        }
    }

    #[test]
    fn reporter_clones_share_first_tick_and_throttle_window() {
        let executor = StreamingToolExecutor::<()>::new();
        let reporter = executor.progress_reporter("a", "Read");
        let clone = reporter.clone();
        assert!(Arc::ptr_eq(&reporter.throttle, &clone.throttle));
        assert!(Arc::ptr_eq(&reporter.reported, &clone.reported));

        let first = reporter.started + Duration::from_secs(2);
        let elapsed = |frame: ProgressMessage| frame.elapsed_seconds;
        assert_eq!(reporter.tick_frame_at(first).map(elapsed), Some(0.0));
        let boundary = first + Duration::from_secs(30);
        let before = boundary - Duration::from_millis(1);
        assert!(clone.tick_frame_at(before).is_none());
        assert_eq!(clone.tick_frame_at(boundary).map(elapsed), Some(32.0));
    }

    #[test]
    fn evicts_least_recently_emitted_key_at_capacity() {
        let mut throttle = ToolProgressState::default();
        let first = Instant::now();
        assert!(throttle.should_emit("first", first));
        let later = first + Duration::from_secs(1);
        for id in 1..100 {
            assert!(throttle.should_emit(&id.to_string(), later));
        }
        assert_eq!(throttle.tracked_keys(), 100);

        // Only the first key is eligible for a refresh. The suppressed poll
        // for key 1 leaves it at the front of the eviction queue.
        let boundary = first + Duration::from_secs(30);
        assert!(throttle.should_emit("first", boundary));
        assert!(!throttle.should_emit("1", boundary));
        assert!(throttle.should_emit("overflow", boundary));
        assert_eq!(throttle.tracked_keys(), 100);
        assert!(!throttle.should_emit("first", boundary));
        assert!(!throttle.should_emit("2", boundary));
        assert!(throttle.should_emit("1", boundary));
    }

    #[test]
    fn dispatching_a_wide_exclusive_batch_scans_only_ready_results() {
        const CALLS: usize = 1024;
        let mut executor = StreamingToolExecutor::<()>::new();
        let exclusive = ToolSpec {
            concurrency_safe: false,
            ..READ
        };
        for index in 0..CALLS {
            executor.add_tool(read(&index.to_string()), exclusive);
        }
        for index in 0..CALLS {
            let ExecutorAction::Start(start) = executor.next_action() else {
                panic!("expected start for call {index}");
            };
            assert_eq!(start.id, index.to_string());
            let expected = ToolResult::success(&start.id, "ok");
            executor.complete(Completion::new(start.id, expected.clone()));
            let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) =
                executor.next_action()
            else {
                panic!("expected result for call {index}");
            };
            assert_eq!(result, expected);
        }
        assert!(matches!(executor.next_action(), ExecutorAction::Done));
        assert_eq!(executor.update_scan_visits, CALLS);
    }

    #[test]
    fn cancelled_tail_drains_once_while_multiple_workers_are_pending() {
        const QUEUED: usize = 1024;
        let mut executor = StreamingToolExecutor::<()>::new();
        let workers = ["a", "b", "c"].map(|id| {
            executor.add_tool(read(id), READ);
            let worker = executor.start_ready_safe().unwrap();
            let sender = executor.sender();
            let (release, resume) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                resume.recv().unwrap();
                assert!(worker.abort.load(Ordering::SeqCst));
                let result = ToolResult::success(&worker.id, "real");
                sender.send(Completion::new(worker.id, result)).unwrap();
            });
            (release, handle)
        });
        for index in 0..QUEUED {
            executor.add_tool(read(&index.to_string()), READ);
        }
        executor.cancel_and_preserve_started("not started");
        for index in 0..QUEUED {
            if index == QUEUED / 2 {
                executor.progress_reporter("b", "Read").tick();
                let ExecutorAction::Update(ExecutorMessage::Progress(frame)) =
                    executor.next_action()
                else {
                    panic!("expected live progress from an earlier worker");
                };
                assert_eq!(frame.tool_use_id, "b");
            }
            let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) =
                executor.next_action()
            else {
                panic!("expected cancellation for call {index}");
            };
            assert_eq!(
                result,
                ToolResult::failure(index.to_string(), "not started")
            );
        }
        assert!(executor.update_scan_visits <= QUEUED + workers.len() + 1);
        assert_eq!(executor.pending_result_count, 0);

        // Complete in reverse order before the next poll. The executor must
        // still hand back each real result in arrival order.
        for (release, handle) in workers.into_iter().rev() {
            release.send(()).unwrap();
            handle.join().unwrap();
        }
        for id in ["a", "b", "c"] {
            let ExecutorAction::Update(ExecutorMessage::Result { result, .. }) =
                executor.next_action()
            else {
                panic!("expected preserved result for {id}");
            };
            assert_eq!(result, ToolResult::success(id, "real"));
        }
        assert_eq!(executor.yielded_count(), QUEUED + 3);
        assert!(matches!(executor.next_action(), ExecutorAction::Done));
    }

    #[test]
    fn exclusive_start_before_a_yielded_slot_blocks_new_cancellations() {
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(
            read("exclusive"),
            ToolSpec {
                concurrency_safe: false,
                ..READ
            },
        );
        executor.add_tool(read("unknown"), ToolSpec::unknown());
        let Some(ExecutorMessage::Result { result, .. }) = executor.take_update() else {
            panic!("a queued exclusive call still allows the unknown result");
        };
        assert_eq!(result.id, "unknown");
        assert!(matches!(executor.next_action(), ExecutorAction::Start(_)));
        executor.add_tool(read("tail"), READ);
        executor.cancel_and_preserve_started("cancelled");
        assert!(executor.finish().is_empty());
        let real = ToolResult::success("exclusive", "done");
        executor.complete(Completion::new("exclusive", real.clone()));
        let messages = executor.finish();
        let [
            ExecutorMessage::Result { result: first, .. },
            ExecutorMessage::Result { result: second, .. },
        ] = messages.as_slice()
        else {
            panic!("expected both results after exclusive completion");
        };
        assert_eq!(*first, real);
        assert_eq!(*second, ToolResult::failure("tail", "cancelled"));
    }

    #[test]
    fn completion_rechecks_live_ticks_sent_after_the_first_progress_poll() {
        let mut executor = StreamingToolExecutor::<()>::new();
        for id in ["a", "b"] {
            executor.add_tool(read(id), READ);
            executor.start_ready_safe().unwrap();
        }
        let sender = executor.sender();
        sender
            .send(Completion::new("a", ToolResult::success("a", "done")))
            .unwrap();
        let reporter = executor.progress_reporter("b", "Read");
        let once = AtomicBool::new(false);
        // While applying A, send B's tick and completion between channel polls.
        let mut executor = executor.with_cancel(Arc::new(move || {
            if !once.swap(true, Ordering::SeqCst) {
                reporter.tick();
                let mut completion = Completion::new("b", ToolResult::success("b", "done"));
                completion.progress.push(ProgressMessage {
                    tool_use_id: "b".into(),
                    tool_name: "Read".into(),
                    elapsed_seconds: 1.0,
                    mcp: None,
                });
                sender.send(completion).unwrap();
            }
            false
        }));
        let progress = executor.take_pending_progress();
        assert_eq!(progress.len(), 2);
        assert_eq!(progress[0].elapsed_seconds, 0.0);
        assert_eq!(progress[1].elapsed_seconds, 1.0);
        assert!(progress.iter().all(|frame| frame.tool_use_id == "b"));
        assert_eq!(executor.finish().len(), 2);
        assert!(matches!(executor.next_action(), ExecutorAction::Done));
    }

    #[test]
    fn finish_drains_live_ticks_before_inline_and_worker_results() {
        let mut executor = StreamingToolExecutor::<()>::new();
        for id in ["inline", "worker", "pending"] {
            executor.add_tool(read(id), READ);
            executor.start_ready_safe().unwrap();
        }
        executor.progress_reporter("inline", "Read").tick();
        executor.complete(Completion::new(
            "inline",
            ToolResult::success("inline", "done"),
        ));
        executor.progress_reporter("worker", "Read").tick();
        executor
            .sender()
            .send(Completion::new(
                "worker",
                ToolResult::success("worker", "done"),
            ))
            .unwrap();
        let mut messages = executor.finish().into_iter();
        for id in ["inline", "worker"] {
            let Some(ExecutorMessage::Progress(frame)) = messages.next() else {
                panic!("expected live progress for {id}");
            };
            assert_eq!(frame.tool_use_id, id);
            let Some(ExecutorMessage::Result { result, .. }) = messages.next() else {
                panic!("expected result for {id}");
            };
            assert_eq!(result.id, id);
        }
        assert!(messages.next().is_none());
        executor.progress_reporter("pending", "Read").tick();
        assert!(
            matches!(executor.finish().as_slice(), [ExecutorMessage::Progress(frame)] if frame.tool_use_id == "pending")
        );
        assert!(executor.take_pending_progress().is_empty());
    }

    #[test]
    fn pending_results_cover_unknown_stopped_and_cancelled_calls_once() {
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(read("running"), READ);
        let running = executor.start_ready_safe().unwrap();
        executor.add_tool(read("unknown"), ToolSpec::unknown());
        executor.add_tool(read("stopped"), READ);
        executor.stop_queued("stopped");
        assert!(!running.abort.load(Ordering::SeqCst));
        assert_eq!(executor.pending_result_count, 2);
        executor.add_tool(read("cancelled"), READ);
        executor.cancel_and_preserve_started("cancelled");
        assert!(running.abort.load(Ordering::SeqCst));
        assert_eq!(executor.pending_result_count, 3);

        // The running safe call can finish after later results have drained.
        for id in ["unknown", "stopped", "cancelled"] {
            let Some(ExecutorMessage::Result { result, .. }) = executor.take_update() else {
                panic!("expected result for {id}");
            };
            assert_eq!(result.id, id);
            assert!(result.is_error);
        }
        assert_eq!(executor.pending_result_count, 0);
        let expected = ToolResult::success(&running.id, "done");
        executor.complete(Completion::new(running.id, expected.clone()));
        let Some(ExecutorMessage::Result { result, .. }) = executor.take_update() else {
            panic!("expected preserved result");
        };
        assert_eq!(result, expected);
        assert_eq!(executor.pending_result_count, 0);
        assert!(matches!(executor.next_action(), ExecutorAction::Done));
    }

    #[test]
    fn duplicate_and_blank_ids_never_start_a_second_call() {
        let mut executor = StreamingToolExecutor::<()>::new();
        executor.add_tool(read("a"), READ);
        assert_eq!(executor.start_ready_safe().unwrap().id, "a");
        for id in ["a", "", "  "] {
            executor.add_tool(read(id), READ);
        }
        assert_eq!(executor.duplicate_adds(), 3);
        assert!(executor.start_ready_safe().is_none());
        executor.complete(Completion::new("a", ToolResult::success("a", "ok")));
        assert_eq!(executor.finish().len(), 1);
        assert!(matches!(executor.next_action(), ExecutorAction::Done));
    }

    #[test]
    fn interrupt_rejects_only_cancel_calls_in_a_mixed_batch() {
        let mut executor = StreamingToolExecutor::<()>::new();
        let cancel = READ.with_interrupt_behavior(InterruptBehavior::Cancel);
        executor.add_tool(read("a"), cancel);
        executor.add_tool(read("b"), READ);
        assert!(!executor.has_interruptible_tool_in_progress());
        assert_eq!(executor.start_ready_safe().unwrap().id, "a");
        assert!(executor.has_interruptible_tool_in_progress());
        assert_eq!(executor.start_ready_safe().unwrap().id, "b");
        assert!(!executor.has_interruptible_tool_in_progress());

        let mut executor = executor.with_cancel_reason(Arc::new(|| Some(CancelReason::Interrupt)));
        let kept = ToolResult::success("b", "kept");
        executor.complete(Completion::new("b", kept.clone()));
        assert!(executor.has_interruptible_tool_in_progress());
        executor.complete(Completion::new("a", ToolResult::success("a", "late")));
        assert!(!executor.has_interruptible_tool_in_progress());
        let messages = executor.finish();
        let [
            ExecutorMessage::Result { result: a, .. },
            ExecutorMessage::Result { result: b, .. },
        ] = messages.as_slice()
        else {
            panic!("expected two results, got {messages:?}");
        };
        let rejected = ToolResult::failure("a", crate::permissions::REJECT_MESSAGE);
        assert_eq!(*a, rejected);
        assert_eq!(*b, kept);
    }
}
