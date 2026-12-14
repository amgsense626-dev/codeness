//! Pure state machine for the unified command queue.
//!
//! Registered development regressions load this file directly from
//! `tests/command-queue`; the root package's disabled test targets are not used.
//!
//! Ports `src/utils/messageQueueManager.ts` (481 lines). The legacy queue is a
//! single module-level array (`commandQueue`, line 53) that every producer —
//! user input, task notifications, orphaned permissions, bridge messages —
//! funnels through. This module owns *only* the array and the predicates that
//! read or reorder it. Legacy's other two responsibilities, the frozen
//! `useSyncExternalStore` snapshot (`queueChanged`/`notifySubscribers`, lines
//! 55-61) and the fire-and-forget JSONL audit trail (`logOperation`, lines
//! 28-38), are deliberately not here: see [`CommandQueue::drain_ops`] for how
//! a wiring commit layers them on without touching a single rule below.
//!
//! ## What legacy actually guarantees about ordering
//!
//! Only [`dequeue`] and [`peek`] consult [`PRIORITY_ORDER`], and they break
//! ties by *array index* — so within one priority level the drain is FIFO, and
//! across levels it is strictly `now` > `next` > `later` (probe trace `2`).
//! [`dequeue_all_matching`], [`remove_by_filter`] and [`get_commands_by_max_priority`]
//! are all plain array-order scans that ignore priority completely (traces
//! `5`/`B`/`C.bylater-arrayorder`): `dequeue_all_matching`'s own doc comment
//! claims it "preserv[es] priority order", and that claim is false as written —
//! it preserves *insertion* order.
//!
//! ## Quirks kept on purpose
//!
//! * `priority` is normalised at **enqueue**, but every reader also applies
//!   `?? 'next'` (`dequeue` line 180, `peek` line 230,
//!   `getCommandsByMaxPriority` line 530), so `enqueue`'s defaulting is
//!   redundant for all three and a hand-built `priority: None` command reads as
//!   `Next` everywhere. Probe 5 confirmed this against the real functions; the
//!   `None` variant is preserved because the *field* really is undefined there,
//!   and `queue-operation` logging reflects it.
//! * [`can_batch_with`] never looks at `head.mode`, so a `bash`/`orphaned-permission`
//!   head passes the predicate (the print.ts caller guards by mode first, and
//!   `dequeue`'s caller throws for `bash` anyway).
//! * [`pop_all_editable`]'s cursor offset counts the *unfiltered* join, so the
//!   empty-string case is off by one. Legacy numbers the images it recovers
//!   from block-array values off `Date.now()`; the caller supplies that base,
//!   so the state machine itself stays clock-free.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// A generous interactive bound: high enough never to affect normal bulk
/// paste/submit flows, low enough that a runaway producer cannot grow the
/// shared queue without limit. Callers that need a different policy can pass an
/// explicit limit to [`TurnQueue::try_enqueue_user_prompt_with_limit`].
pub const MAX_PENDING_TURN_COMMANDS: usize = 512;

/// Hard bound on the queue's in-memory audit buffer. A consumer drains the
/// buffer on every turn boundary, but an idle or wedged session can produce
/// events without one. Once this cap is reached the oldest events are dropped
/// (never the newest, so the live tail survives) and the drop count is exposed
/// through [`TurnQueue::audit_stats`].
pub const MAX_QUEUED_AUDIT_OPS: usize = 512;

/// `PRIORITY_ORDER` (`messageQueueManager.ts:151-155`): `now` 0, `next` 1,
/// `later` 2. Lower number == drained first.
const PRIORITY_NOW: u8 = 0;
const PRIORITY_NEXT: u8 = 1;
const PRIORITY_LATER: u8 = 2;

/// `QueuePriority` (`src/types/textInputTypes.ts:294`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuePriority {
    /// Interrupt and send immediately; aborts an in-flight turn.
    Now,
    /// Mid-turn drain — sent between the tool result and the next round trip.
    Next,
    /// End-of-turn drain.
    Later,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl QueuePriority {
    /// `PRIORITY_ORDER[p]`.
    pub fn rank(self) -> u8 {
        match self {
            Self::Now => PRIORITY_NOW,
            Self::Next => PRIORITY_NEXT,
            Self::Later => PRIORITY_LATER,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn from_legacy(s: &str) -> Option<Self> {
        match s {
            "now" => Some(Self::Now),
            "next" => Some(Self::Next),
            "later" => Some(Self::Later),
            _ => None,
        }
    }

    pub fn as_legacy(self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::Next => "next",
            Self::Later => "later",
        }
    }
}

/// `PromptInputMode` (`src/types/textInputTypes.ts:265-269`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PromptInputMode {
    Bash,
    Prompt,
    OrphanedPermission,
    TaskNotification,
}

impl PromptInputMode {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn from_legacy(s: &str) -> Option<Self> {
        match s {
            "bash" => Some(Self::Bash),
            "prompt" => Some(Self::Prompt),
            "orphaned-permission" => Some(Self::OrphanedPermission),
            "task-notification" => Some(Self::TaskNotification),
            _ => None,
        }
    }

    pub fn as_legacy(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Prompt => "prompt",
            Self::OrphanedPermission => "orphaned-permission",
            Self::TaskNotification => "task-notification",
        }
    }
}

/// `EditablePromptInputMode` = `Exclude<PromptInputMode, `${string}-notification`>`
/// (`src/types/textInputTypes.ts:271-274`), i.e. everything except
/// `TaskNotification`.
pub fn is_prompt_input_mode_editable(mode: PromptInputMode) -> bool {
    mode != PromptInputMode::TaskNotification
}

/// A `ContentBlockParam`, kept as raw JSON. Legacy only inspects `type ===
/// 'text'` (for text extraction) and `type === 'image'` with a base64 source
/// (for paste recovery), so the shape is carried opaquely and handed back
/// byte-identical.
pub type ContentBlock = Value;

/// The `value` field: `string | Array<ContentBlockParam>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PromptValue {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl PromptValue {
    /// `extractTextFromValue` (`messageQueueManager.ts:382-384`). Strings pass
    /// through; block arrays are joined by `extractTextContent(value, '\n')`
    /// (`src/utils/messages.ts:2893-2899`), which concatenates *every* `text`
    /// block with the separator and drops all other block types.
    pub fn extract_text(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| {
                    (b.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| b.get("text").and_then(Value::as_str).unwrap_or_default())
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// `QueuedCommand` (`src/types/textInputTypes.ts:299-358`).
///
/// Every optional field is an `Option` that stays `None` exactly where legacy
/// leaves the key `undefined`. That distinction is load-bearing in two places:
/// [`can_batch_with`] compares `workload`/`is_meta` with `===`, so `false`
/// does *not* batch with `undefined` (probe trace `11.canbatch-isMeta-false-vs-undef`),
/// and `enqueue` normalises `priority` with `??`, which fires for `undefined`
/// but not for an explicit `false`-like value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedCommand {
    pub value: PromptValue,
    pub mode: PromptInputMode,
    /// `priority?`. `enqueue`/`enqueue_pending_notification` overwrite this
    /// with `command.priority ?? default`, so a command that went through them
    /// always has `Some(_)`. A `None` here is only reachable by hand-building
    /// the struct; all three readers apply their own `?? 'next'`, so it still
    /// behaves as `Next` everywhere — probe 5 verified this against the real
    /// functions.
    pub priority: Option<QueuePriority>,
    /// `uuid?`.
    pub uuid: Option<String>,
    /// `workload?` — billing attribution tag; also a batching key.
    pub workload: Option<String>,
    /// `isMeta?`.
    pub is_meta: Option<bool>,
    /// `skipSlashCommands?` — remote messages are text, not commands.
    pub skip_slash_commands: Option<bool>,
    /// `agentId?` — `None` means the main thread.
    pub agent_id: Option<String>,
    /// `origin?` (`MessageOrigin`) as raw JSON. Its kind identifies channel
    /// notifications and the TUI's immediate `/plan` follow-up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<Value>,
    /// `pastedContents?` — the `PastedContent` records (`src/utils/config.ts`)
    /// that produced this command's `[Pasted text #N]` / `[Image #N]`
    /// references. Kept as the prompt-input map's JSON so a restored record
    /// round-trips every field (`filename`, `dimensions`, `sourcePath`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pasted_contents: Vec<Value>,
}

impl QueuedCommand {
    /// A plain user prompt: `priority` defaulted to `Next`, everything else
    /// `undefined` — which is what `enqueue({value, mode:'prompt'})` produces.
    pub fn prompt(value: &str) -> Self {
        Self {
            value: PromptValue::Text(value.to_string()),
            mode: PromptInputMode::Prompt,
            priority: Some(QueuePriority::Next),
            uuid: None,
            workload: None,
            is_meta: None,
            skip_slash_commands: None,
            agent_id: None,
            origin: None,
            pasted_contents: Vec::new(),
        }
    }

    /// Attach the paste records that produced this command's text, matching
    /// legacy's optional `pastedContents` map. The records keep their original
    /// integer ids; the vector is already in prompt-map order.
    pub fn with_pasted_contents(mut self, pasted_contents: Vec<Value>) -> Self {
        self.pasted_contents = pasted_contents;
        self
    }

    /// The effective priority used by [`dequeue`] and [`peek`]
    /// (`PRIORITY_ORDER[cmd.priority ?? 'next']`, line 180).
    pub fn effective_priority(&self) -> QueuePriority {
        self.priority.unwrap_or(QueuePriority::Next)
    }

    /// The drain gate used by every main-thread consumer —
    /// `cmd.agentId === undefined`, spelled identically at
    /// `src/cli/print.ts:1924`, `src/utils/queueProcessor.ts:61` and
    /// `src/query.ts:1574`.
    pub fn is_main_thread(&self) -> bool {
        self.agent_id.is_none()
    }
}

/// The `logOperation` audit event (`messageQueueManager.ts:28-38`) as a value.
///
/// Legacy writes these straight to the session JSONL through
/// `recordQueueOperation`; here they are returned to the caller so the queue
/// stays free of I/O, clocks and globals. Note which mutations leave `content`
/// `None` — `dequeue`/`remove` never carry it, `enqueue`/`popAll` carry it only
/// when `value` is a string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueOperation {
    pub operation: QueueOperationKind,
    pub content: Option<String>,
}

/// `QueueOperation` — the `operation` field of a `queue-operation` JSONL line.
///
/// NOT PORTED (no production caller, verified across the whole tree, `.ts` and
/// `.tsx`): `dequeue_all`, which logs one `Dequeue` per command, and
/// `clear_command_queue` / `reset_command_queue`, which log nothing at all
/// despite emptying the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueOperationKind {
    /// `operation: 'enqueue'` — from [`enqueue`] / [`enqueue_pending_notification`].
    Enqueue,
    /// `operation: 'dequeue'` — from [`dequeue`] / [`dequeue_all_matching`].
    Dequeue,
    /// `operation: 'remove'` — from [`remove`] / [`remove_by_filter`].
    Remove,
    /// `operation: 'popAll'` — from [`pop_all_editable`], once per drained command.
    PopAll,
}

impl QueueOperationKind {
    pub fn as_legacy(self) -> &'static str {
        match self {
            Self::Enqueue => "enqueue",
            Self::Dequeue => "dequeue",
            Self::Remove => "remove",
            Self::PopAll => "popAll",
        }
    }
}

/// Snapshot of the queue's audit buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct QueueAuditStats {
    pub pending: usize,
    /// Events evicted because the bounded buffer was full.
    pub dropped: u64,
}

/// Counters reported by an installed audit sink. The sink runs on its own
/// worker, so these are the only way its failures become visible to the queue
/// caller without letting persistence errors propagate into queue operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueAuditSinkMetrics {
    pub persisted: u64,
    /// Batches or events rejected by the sink's buffer or the durable audit
    /// sidecar's size bound.
    pub dropped: u64,
    /// Events whose write failed.
    pub failed: u64,
}

/// Non-blocking drain destination for [`QueueOperation`] events.
///
/// Implementations must not perform unbounded blocking work in [`record`]:
/// queue producers and the turn loop call it while holding the queue lock.
/// [`flush`](QueueAuditSink::flush) is the explicit durability checkpoint and
/// may wait for already-queued work.
pub trait QueueAuditSink: Send + Sync + std::fmt::Debug {
    fn record(&self, ops: Vec<QueueOperation>);

    /// Wait for the events accepted so far to be persisted. The default is a
    /// no-op for recording-only tests.
    fn flush(&self) -> QueueAuditSinkMetrics {
        self.metrics()
    }

    fn metrics(&self) -> QueueAuditSinkMetrics {
        QueueAuditSinkMetrics::default()
    }
}

/// Outcome of moving the queue's current audit events into the installed sink.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueAuditFlush {
    pub sent: usize,
    /// Previously evicted events included in this flush's accounting.
    pub dropped: u64,
}

/// Owns the queue. The free functions below take `&mut Vec<QueuedCommand>`
/// directly so a caller that keeps the storage elsewhere (a React-equivalent
/// state cell, a test) can use them too; this is just the ergonomic shell.
#[derive(Clone, Debug, Default)]
pub struct CommandQueue {
    commands: Vec<QueuedCommand>,
    ops: Vec<QueueOperation>,
    audit_dropped: u64,
    audit_sink: Option<Arc<dyn QueueAuditSink>>,
    notification_session: Arc<u8>,
}

/// Opaque capability bound to the queue's active session generation.
#[derive(Clone, Debug)]
pub(crate) struct TaskNotificationSession(Arc<u8>);

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl CommandQueue {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn commands(&self) -> &[QueuedCommand] {
        &self.commands
    }

    fn commands_mut(&mut self) -> &mut Vec<QueuedCommand> {
        &mut self.commands
    }

    fn append_ops(&mut self, mut ops: Vec<QueueOperation>) {
        if ops.is_empty() {
            return;
        }
        let total = self.ops.len().saturating_add(ops.len());
        if total > MAX_QUEUED_AUDIT_OPS {
            let excess = total - MAX_QUEUED_AUDIT_OPS;
            let from_existing = excess.min(self.ops.len());
            self.ops.drain(0..from_existing);
            let from_new = excess - from_existing;
            ops.drain(0..from_new);
            let first_drop = self.audit_dropped == 0;
            self.audit_dropped += excess as u64;
            if first_drop {
                eprintln!(
                    "codeness: queue audit buffer full (cap {MAX_QUEUED_AUDIT_OPS}); dropping oldest events"
                );
            }
        }
        self.ops.extend(ops);
    }

    fn push_op(&mut self, op: QueueOperation) {
        self.append_ops(vec![op]);
    }

    /// Take the audit events accumulated since the last call. This is the seam
    /// a wiring commit drains into its durable sink — see the module docs.
    pub fn drain_ops(&mut self) -> Vec<QueueOperation> {
        std::mem::take(&mut self.ops)
    }

    pub fn audit_stats(&self) -> QueueAuditStats {
        QueueAuditStats {
            pending: self.ops.len(),
            dropped: self.audit_dropped,
        }
    }

    pub fn replace_audit_sink(&mut self, sink: Option<Arc<dyn QueueAuditSink>>) {
        if let Some(previous) = self.audit_sink.take() {
            let ops = self.drain_ops();
            if !ops.is_empty() {
                previous.record(ops);
            }
        }
        self.audit_sink = sink;
    }

    /// Hand the current events to the installed sink without blocking on I/O.
    /// Returns `None` when no sink is installed, leaving the events queued so a
    /// later [installation](Self::replace_audit_sink) cannot lose them.
    pub fn flush_audit(&mut self) -> Option<QueueAuditFlush> {
        let sink = self.audit_sink.clone()?;
        let ops = self.drain_ops();
        let sent = ops.len();
        if sent > 0 {
            sink.record(ops);
        }
        Some(QueueAuditFlush {
            sent,
            dropped: self.audit_dropped,
        })
    }

    pub fn enqueue(&mut self, command: QueuedCommand) {
        // The free function already pushed; only the audit event is collected.
        let (_, op) = enqueue(&mut self.commands, command);
        self.push_op(op);
    }

    pub fn enqueue_pending_notification(&mut self, command: QueuedCommand) {
        let (_, op) = enqueue_pending_notification(&mut self.commands, command);
        self.push_op(op);
    }

    pub fn dequeue(
        &mut self,
        filter: Option<&dyn Fn(&QueuedCommand) -> bool>,
    ) -> Option<QueuedCommand> {
        let (cmd, op) = dequeue(&mut self.commands, filter);
        if let Some(op) = op {
            self.push_op(op);
        }
        cmd
    }

    pub fn peek(&self, filter: Option<&dyn Fn(&QueuedCommand) -> bool>) -> Option<&QueuedCommand> {
        peek(&self.commands, filter)
    }

    pub fn has_commands(&self) -> bool {
        has_commands_in_queue(&self.commands)
    }

    pub fn len(&self) -> usize {
        self.commands.len()
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    /// Mid-turn consumption, the port of `src/query.ts:1570-1645`.
    ///
    /// Legacy snapshots every command at or above `max_priority`
    /// (`getCommandsByMaxPriority(sleepRan ? 'later' : 'next')`), drops slash
    /// commands (`isSlashCommand`), and then removes only the `prompt` /
    /// `task-notification` members it rendered as attachments (`:1632-1642`).
    /// The survivors — `bash` and `orphaned-permission` — stay queued for the
    /// host. Array order is kept because both the snapshot and the removal are
    /// plain array scans, not priority sorts.
    pub fn take_mid_turn(&mut self, max_priority: QueuePriority) -> Vec<QueuedCommand> {
        self.take_model_prefix(max_priority)
    }

    fn take_model_prefix(&mut self, max_priority: QueuePriority) -> Vec<QueuedCommand> {
        let barrier = self
            .commands
            .iter()
            .enumerate()
            .filter(|(_, command)| is_host_command(command))
            .map(|(index, command)| (command.effective_priority().rank(), index))
            .min();
        let mut ready = Vec::new();
        let mut retained = Vec::new();
        let mut operations = Vec::new();
        for (index, command) in std::mem::take(&mut self.commands).into_iter().enumerate() {
            let key = (command.effective_priority().rank(), index);
            if is_model_turn_command(&command)
                && key.0 <= max_priority.rank()
                && barrier.is_none_or(|barrier| key < barrier)
            {
                operations.push(QueueOperation {
                    operation: QueueOperationKind::Dequeue,
                    content: None,
                });
                ready.push(command);
            } else {
                retained.push(command);
            }
        }
        self.commands = retained;
        self.append_ops(operations);
        ready
    }

    /// Turn-end consumption, the port of `src/print.ts:1934-1961`'s
    /// `drainCommandQueue`. Every main-thread prompt / task-notification is
    /// taken — regardless of priority, so `later` notifications finally run —
    /// and greedy batching is applied by [`drain_all_batched`], which is
    /// exactly the `dequeue` + `canBatchWith(peek())` loop at `:1935-1961`.
    ///
    /// Slash commands and `bash` mode are deliberately left in the queue: in
    /// legacy those leave the model path and re-enter `processSlashCommand` /
    /// the shell handler through the host's queue processor
    /// (`src/utils/queueProcessor.ts:66-92`), which this module cannot invoke.
    pub fn take_turn_end(&mut self) -> Vec<BatchedDrain> {
        let mut batches = Vec::new();
        while let Some(batch) = self.take_next_turn_end() {
            batches.push(batch);
        }
        batches
    }

    fn take_next_turn_end(&mut self) -> Option<BatchedDrain> {
        if !self
            .peek(Some(&is_interactive_command))
            .is_some_and(is_model_turn_command)
        {
            return None;
        }
        let head = self.dequeue(Some(&is_interactive_command))?;
        let mut batch = vec![head.clone()];
        if head.mode == PromptInputMode::Prompt {
            while self
                .peek(Some(&is_interactive_command))
                .is_some_and(|next| {
                    is_model_turn_command(next) && can_batch_with(&head, Some(next))
                })
            {
                batch.push(self.dequeue(Some(&is_interactive_command))?);
            }
        }
        Some(BatchedDrain {
            command: merge_batch(&head, &batch),
            batch,
        })
    }

    /// `clearCommandQueue` (`messageQueueManager.ts:318-324`): empty the queue,
    /// write no audit event.
    pub fn clear(&mut self) {
        self.commands.clear();
    }

    /// `popAllEditable` (`messageQueueManager.ts:428-484`) against this queue:
    /// drain every *editable* command and return the merged text for the
    /// caller's input buffer, or `None` when the queue holds no editable
    /// entry (leaving the non-editable members in place, per the free
    /// function). The `PopAll` audit events join [`Self::drain_ops`].
    pub fn pop_all_editable(
        &mut self,
        current_input: &str,
        current_cursor_offset: usize,
        image_id_base: u64,
    ) -> Option<PopAllEditableResult> {
        let (result, ops) = pop_all_editable(
            &mut self.commands,
            current_input,
            current_cursor_offset,
            image_id_base,
        )?;
        self.append_ops(ops);
        Some(result)
    }
}

/// The producer/consumer handle the turn loop and the TUI share.
///
/// Legacy's queue is a module-level singleton (`commandQueue`,
/// `messageQueueManager.ts:53`) that every producer pushes into and every
/// consumer drains. This is the same shape with Rust's aliasing rules: a
/// `TurnQueue` is a cheap clone of one `Mutex<CommandQueue>`, so a submit
/// handler (TUI), a background task notifier, or a bridge thread can enqueue
/// while [`crate::main`]'s turn loop drains between tool rounds and at turn
/// end. It owns no clock, no I/O and no feature state, so a test can construct
/// one per case instead of sharing process state.
#[derive(Clone, Debug, Default)]
pub struct TurnQueue {
    inner: Arc<Mutex<CommandQueue>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TurnQueue {
    pub fn new() -> Self {
        Self::default()
    }

    fn with<R>(&self, f: impl FnOnce(&mut CommandQueue) -> R) -> R {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut guard)
    }

    /// Enqueue one user prompt the way `handlePromptSubmit.ts:302-337` does
    /// while a query is active: trimmed, `mode: 'prompt'`, default priority
    /// `next`. Empty input is a no-op — the prompt input never submits it.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn enqueue_user_prompt(&self, value: &str) -> Option<QueuedCommand> {
        self.enqueue_user_prompt_with_pasted_contents(value, Vec::new())
    }

    /// [`Self::enqueue_user_prompt`] with the paste records that produced the
    /// text, legacy's `pastedContents: hasImages ? pastedContents : undefined`
    /// (`handlePromptSubmit.ts:341`). The records ride through to the
    /// between-round attachment renderer, which turns them into image blocks.
    pub fn enqueue_user_prompt_with_pasted_contents(
        &self,
        value: &str,
        pasted_contents: Vec<Value>,
    ) -> Option<QueuedCommand> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(self.with(|queue| {
            let (stored, op) = enqueue(
                queue.commands_mut(),
                QueuedCommand::prompt(trimmed).with_pasted_contents(pasted_contents),
            );
            queue.push_op(op);
            stored
        }))
    }

    const PLAN_DESCRIPTION: &str = "plan-description";

    pub(crate) fn enqueue_plan_description(&self, description: &str) {
        let mut command = QueuedCommand::prompt(description);
        command.origin = Some(serde_json::json!({"kind": Self::PLAN_DESCRIPTION}));
        self.enqueue_command(command);
    }

    pub(crate) fn take_plan_description(&self, description: &str) -> Option<QueuedCommand> {
        self.with(|queue| {
            queue.dequeue(Some(&|cmd| {
                cmd.is_main_thread()
                    && cmd.mode == PromptInputMode::Prompt
                    && cmd.origin.as_ref().and_then(|o| o["kind"].as_str())
                        == Some(Self::PLAN_DESCRIPTION)
                    && matches!(&cmd.value, PromptValue::Text(text) if text == description)
            }))
        })
    }

    /// Enqueue an already-shaped command. The priority field keeps its explicit
    /// value and defaults to `next` exactly as [`enqueue`] specifies.
    pub fn enqueue_command(&self, command: QueuedCommand) -> QueuedCommand {
        self.with(|queue| {
            let (stored, op) = enqueue(queue.commands_mut(), command);
            queue.push_op(op);
            stored
        })
    }

    /// The task-notification producer: `enqueuePendingNotification`
    /// (`messageQueueManager.ts:142-149`), so the default priority is `later`
    /// and user input is never starved. `agent_id` addresses the notification
    /// to a subagent; `None` is the main thread, which is what the turn loop
    /// drains.
    pub fn enqueue_task_notification(&self, value: &str, agent_id: Option<&str>) -> QueuedCommand {
        let command = QueuedCommand {
            mode: PromptInputMode::TaskNotification,
            agent_id: agent_id.map(str::to_string),
            priority: None,
            ..QueuedCommand::prompt(value)
        };
        self.with(|queue| {
            let (stored, op) = enqueue_pending_notification(queue.commands_mut(), command);
            queue.push_op(op);
            stored
        })
    }

    /// Capture the active session identity for detached notification
    /// producers. Reset replaces this identity under the queue lock.
    pub(crate) fn notification_session(&self) -> TaskNotificationSession {
        self.with(|queue| TaskNotificationSession(queue.notification_session.clone()))
    }

    /// Enqueue only while the captured session identity remains active.
    /// Returns false when a reset invalidated this producer.
    pub(crate) fn enqueue_task_notification_for_session(
        &self,
        session: &TaskNotificationSession,
        value: &str,
        agent_id: Option<&str>,
    ) -> bool {
        let command = QueuedCommand {
            mode: PromptInputMode::TaskNotification,
            agent_id: agent_id.map(str::to_string),
            priority: None,
            ..QueuedCommand::prompt(value)
        };
        self.with(|queue| {
            if !Arc::ptr_eq(&queue.notification_session, &session.0) {
                return false;
            }
            let (_, op) = enqueue_pending_notification(queue.commands_mut(), command);
            queue.push_op(op);
            true
        })
    }

    pub fn len(&self) -> usize {
        self.with(|queue| queue.len())
    }

    pub fn is_empty(&self) -> bool {
        self.with(|queue| queue.is_empty())
    }

    /// Non-removing view, for the TUI footer and for assertions.
    pub fn snapshot(&self) -> Vec<QueuedCommand> {
        self.with(|queue| queue.commands().to_vec())
    }

    /// Take the audit events accumulated since the last call, the seam
    /// [`CommandQueue::drain_ops`] documents.
    pub fn drain_ops(&self) -> Vec<QueueOperation> {
        self.with(|queue| queue.drain_ops())
    }

    pub fn audit_stats(&self) -> QueueAuditStats {
        self.with(|queue| queue.audit_stats())
    }

    /// Install (or clear) the durable audit destination. Replacing a live sink
    /// first hands it any events already accumulated, so a session switch does
    /// not lose the old session's tail.
    pub fn replace_audit_sink(&self, sink: Option<Arc<dyn QueueAuditSink>>) {
        self.with(|queue| queue.replace_audit_sink(sink));
    }

    /// Drain the in-memory audit buffer into the installed sink. This is the
    /// cadence call: it takes the queue lock only for the move and the sink's
    /// non-blocking enqueue, never for file I/O.
    pub fn flush_audit(&self) -> Option<QueueAuditFlush> {
        self.with(|queue| queue.flush_audit())
    }

    /// Wait for the sink's accepted events to reach disk (or its own bounded
    /// buffer to drain), then report its counters.
    pub fn flush_audit_sink(&self) -> Option<QueueAuditSinkMetrics> {
        let sink = self.with(|queue| queue.audit_sink.clone())?;
        Some(sink.flush())
    }

    /// Session-end/reset half of the wiring: flush the events that belong to
    /// the session being abandoned, then drop both the commands and any
    /// remaining buffer. Unlike [`Self::reset_for_session`], this never returns
    /// events to a caller that could forget to persist them.
    pub fn flush_and_reset_for_session(&self) -> QueueAuditFlush {
        self.with(|queue| {
            let flushed = queue.flush_audit().unwrap_or_default();
            // A queue with no sink cannot persist its tail. Drop it with the
            // commands rather than leaking events into the next session, and
            // count the loss in the same visible counter as a full buffer.
            queue.audit_dropped += queue.ops.len() as u64;
            queue.ops.clear();
            queue.commands.clear();
            queue.notification_session = Arc::new(0);
            QueueAuditFlush {
                sent: flushed.sent,
                dropped: queue.audit_dropped,
            }
        })
    }

    /// The between-tool-round drain (`src/query.ts:1570-1645`).
    pub fn take_between_rounds(&self, max_priority: QueuePriority) -> Vec<QueuedCommand> {
        self.with(|queue| queue.take_mid_turn(max_priority))
    }

    /// The turn-end drain (`src/print.ts:1934-1961`).
    pub fn take_turn_end(&self) -> Vec<BatchedDrain> {
        self.with(|queue| queue.take_turn_end())
    }

    pub(crate) fn take_next_turn_end(&self) -> Option<BatchedDrain> {
        self.with(CommandQueue::take_next_turn_end)
    }

    pub(crate) fn take_host_command(&self) -> Option<QueuedCommand> {
        self.with(|queue| {
            if !queue
                .peek(Some(&is_interactive_command))
                .is_some_and(is_host_command)
            {
                return None;
            }
            queue.dequeue(Some(&is_interactive_command))
        })
    }

    pub(crate) fn take_interactive_command(&self) -> Option<QueuedCommand> {
        self.with(|queue| queue.dequeue(Some(&is_interactive_command)))
    }

    /// `clearCommandQueue`: ESC cancellation discards queued work.
    pub fn clear(&self) {
        self.with(CommandQueue::clear);
    }

    /// Remove queued commands matching `predicate`, preserving the order of
    /// both the queue and the returned commands. Audit events are collected for
    /// the next [`Self::drain_ops`].
    pub fn cancel_matching(
        &self,
        predicate: &dyn Fn(&QueuedCommand) -> bool,
    ) -> Vec<QueuedCommand> {
        self.with(|queue| {
            let (removed, ops) = remove_by_filter(queue.commands_mut(), predicate);
            queue.append_ops(ops);
            removed
        })
    }

    /// Cancel every queued command with `uuid`. Returns the removed commands in
    /// queue order; an unknown/stale uuid is a no-op.
    pub fn cancel_uuid(&self, uuid: &str) -> Vec<QueuedCommand> {
        self.cancel_matching(&|command| command.uuid.as_deref() == Some(uuid))
    }

    /// Drop all queued work and all queued audit events when switching
    /// sessions. The events are returned so the caller can flush them to the
    /// session that produced them before discarding the queue.
    pub fn reset_for_session(&self) -> Vec<QueueOperation> {
        self.with(|queue| {
            queue.commands.clear();
            queue.notification_session = Arc::new(0);
            std::mem::take(&mut queue.ops)
        })
    }

    /// Queue a user prompt only when it is non-empty, not already pending, and
    /// the queue is below `limit`. This is the admission-controlled companion to
    /// [`Self::enqueue_user_prompt_with_pasted_contents`], whose legacy
    /// behaviour intentionally has no cap or deduplication.
    pub fn try_enqueue_user_prompt_with_limit(
        &self,
        value: &str,
        pasted_contents: Vec<Value>,
        limit: usize,
    ) -> PromptEnqueueOutcome {
        self.try_enqueue_user_prompt_with_routing(value, pasted_contents, limit, false)
    }

    pub(crate) fn try_enqueue_user_prompt_with_routing(
        &self,
        value: &str,
        pasted_contents: Vec<Value>,
        limit: usize,
        skip_slash_commands: bool,
    ) -> PromptEnqueueOutcome {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return PromptEnqueueOutcome::Empty;
        }
        self.with(|queue| {
            if queue.len() >= limit {
                return PromptEnqueueOutcome::Full;
            }
            let duplicate = queue.commands().iter().any(|command| {
                command.is_main_thread()
                    && command.mode == PromptInputMode::Prompt
                    && command.origin.is_none()
                    && command.skip_slash_commands.unwrap_or(false) == skip_slash_commands
                    && command.pasted_contents == pasted_contents
                    && matches!(&command.value, PromptValue::Text(text) if text == trimmed)
            });
            if duplicate {
                return PromptEnqueueOutcome::Duplicate;
            }
            let mut command = QueuedCommand::prompt(trimmed).with_pasted_contents(pasted_contents);
            command.skip_slash_commands = skip_slash_commands.then_some(true);
            let (stored, op) = enqueue(queue.commands_mut(), command);
            queue.push_op(op);
            PromptEnqueueOutcome::Enqueued(stored)
        })
    }

    /// [`Self::try_enqueue_user_prompt_with_limit`] with
    /// [`MAX_PENDING_TURN_COMMANDS`].
    pub fn try_enqueue_user_prompt(&self, value: &str) -> PromptEnqueueOutcome {
        self.try_enqueue_user_prompt_with_limit(value, Vec::new(), MAX_PENDING_TURN_COMMANDS)
    }

    /// `popAllEditable` (`messageQueueManager.ts:428-484`) through the shared
    /// handle: the idle-Esc branch of `useCancelRequest.ts:104-110` merges
    /// every editable entry back into the live prompt (the consumer side of
    /// this port's busy-enqueue producer). `None` when nothing editable is
    /// queued; the non-editable members (task notifications) stay.
    pub fn pop_all_editable(
        &self,
        current_input: &str,
        current_cursor_offset: usize,
        image_id_base: u64,
    ) -> Option<PopAllEditableResult> {
        self.with(|queue| {
            queue.pop_all_editable(current_input, current_cursor_offset, image_id_base)
        })
    }
}

/// Admission result for [`TurnQueue::try_enqueue_user_prompt_with_limit`].
#[derive(Clone, Debug, PartialEq)]
pub enum PromptEnqueueOutcome {
    Enqueued(QueuedCommand),
    Empty,
    Duplicate,
    Full,
}

/// `enqueue` (`messageQueueManager.ts:128-135`).
///
/// Pushes `{ ...command, priority: command.priority ?? 'next' }`. The push is
/// unconditional: no capacity check, no dedup, no coalescing with a pending
/// identical command (`.length` is only ever compared against `0`). Returns the
/// stored command (so the caller can see the defaulted priority) and the
/// `enqueue` audit event whose `content` is the value only when it is a string.
pub fn enqueue(
    queue: &mut Vec<QueuedCommand>,
    command: QueuedCommand,
) -> (QueuedCommand, QueueOperation) {
    let stored = QueuedCommand {
        priority: Some(command.priority.unwrap_or(QueuePriority::Next)),
        ..command
    };
    let op = QueueOperation {
        operation: QueueOperationKind::Enqueue,
        content: match &stored.value {
            PromptValue::Text(s) => Some(s.clone()),
            PromptValue::Blocks(_) => None,
        },
    };
    queue.push(stored.clone());
    (stored, op)
}

/// `enqueuePendingNotification` (`messageQueueManager.ts:142-149`).
///
/// Identical to [`enqueue`] except the default is `Later` "so user input is
/// never starved by system messages". The default is a *default*, not a floor:
/// a caller that explicitly passes `priority: Next` keeps it.
pub fn enqueue_pending_notification(
    queue: &mut Vec<QueuedCommand>,
    command: QueuedCommand,
) -> (QueuedCommand, QueueOperation) {
    let stored = QueuedCommand {
        priority: Some(command.priority.unwrap_or(QueuePriority::Later)),
        ..command
    };
    let op = QueueOperation {
        operation: QueueOperationKind::Enqueue,
        content: match &stored.value {
            PromptValue::Text(s) => Some(s.clone()),
            PromptValue::Blocks(_) => None,
        },
    };
    queue.push(stored.clone());
    (stored, op)
}

/// `peek` (`messageQueueManager.ts:219-238`).
///
/// Lowest-rank passing candidate by array order, without removing it. Returns
/// `None` on an empty queue *and* on a queue where nothing passes the filter —
/// legacy cannot distinguish those, which is why `queueProcessor.ts:56-60`
/// warns that an unfiltered `peek` can select a mode that the filtered
/// `dequeue_all_matching` then finds nothing for.
pub fn peek<'a>(
    queue: &'a [QueuedCommand],
    filter: Option<&dyn Fn(&QueuedCommand) -> bool>,
) -> Option<&'a QueuedCommand> {
    if queue.is_empty() {
        return None;
    }
    let mut best: Option<(usize, u8)> = None;
    for (i, cmd) in queue.iter().enumerate() {
        if filter.is_some_and(|f| !f(cmd)) {
            continue;
        }
        let rank = cmd.effective_priority().rank();
        if best.is_none_or(|(_, br)| rank < br) {
            best = Some((i, rank));
        }
    }
    best.map(|(i, _)| &queue[i])
}

/// `dequeue` (`messageQueueManager.ts:167-193`).
///
/// Removes and returns the highest-priority passing command; ties go to the
/// lowest array index (FIFO within a priority level). Non-matching commands
/// stay untouched and keep their indices.
pub fn dequeue(
    queue: &mut Vec<QueuedCommand>,
    filter: Option<&dyn Fn(&QueuedCommand) -> bool>,
) -> (Option<QueuedCommand>, Option<QueueOperation>) {
    let Some(idx) = best_index(queue, filter) else {
        return (None, None);
    };
    let cmd = queue.remove(idx);
    (
        Some(cmd.clone()),
        Some(QueueOperation {
            operation: QueueOperationKind::Dequeue,
            content: None,
        }),
    )
}

/// Shared scan for [`peek`] / [`dequeue`]: `bestIdx` starts at `-1` and is
/// replaced only on a *strictly* lower rank, so the earliest index wins ties.
fn best_index(
    queue: &[QueuedCommand],
    filter: Option<&dyn Fn(&QueuedCommand) -> bool>,
) -> Option<usize> {
    if queue.is_empty() {
        return None;
    }
    let mut best: Option<(usize, u8)> = None;
    for (i, cmd) in queue.iter().enumerate() {
        if filter.is_some_and(|f| !f(cmd)) {
            continue;
        }
        let rank = cmd.effective_priority().rank();
        if best.is_none_or(|(_, br)| rank < br) {
            best = Some((i, rank));
        }
    }
    best.map(|(i, _)| i)
}

/// `getCommandsByMaxPriority` (`messageQueueManager.ts:525-532`).
///
/// Non-removing filter of everything at or above `max_priority`, in array
/// order. Priority is read through [`QueuedCommand::effective_priority`]
/// because line 530 is `PRIORITY_ORDER[cmd.priority ?? 'next']` — the same
/// `next` default `dequeue`/`peek` use, so all three readers agree (verified
/// against the real function by probe 5, traces `2.loose-at-*` / `3.at-*`).
///
/// Two things it does NOT do: it ignores `agentId` (the caller in
/// `query.ts:1572-1578` applies the thread/agent filter afterwards), and it
/// never sorts — `3.at-later` came back `now, unset, later`, i.e. array order,
/// not rank order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_commands_by_max_priority(
    queue: &[QueuedCommand],
    max_priority: QueuePriority,
) -> Vec<QueuedCommand> {
    let threshold = max_priority.rank();
    queue
        .iter()
        .filter(|cmd| cmd.effective_priority().rank() <= threshold)
        .cloned()
        .collect()
}

/// `remove` (`messageQueueManager.ts:273-292`).
///
/// Legacy removes by **reference identity** (`commandsToRemove.includes(...)`),
/// which is why `query.ts:74` can only feed it objects from
/// [`get_commands_by_max_priority`] — a copy of a command would silently remove
/// nothing. Rust has no shared object identity, so this keys on `uuid`: sound
/// for the one production caller (whose snapshots are `user` messages, each
/// carrying a fresh `randomUUID()`), and it makes a stale-copy no-op explicit
/// as `None` rather than silent. Commands with no `uuid` can never be removed
/// by reference in this port; legacy had the same practical blind spot for
/// them, since a uuid-less snapshot member is never handed back by
/// `removeFromQueue`'s consumer.
///
/// Returns the removed commands in **queue order** (legacy splices back-to-front
/// and returns nothing; the audit log fires once per *requested* command,
/// including requests that matched nothing — see the count in
/// [`remove_ops`]).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remove(queue: &mut Vec<QueuedCommand>, uuids: &[String]) -> Vec<QueuedCommand> {
    if uuids.is_empty() {
        return Vec::new();
    }
    let mut removed = Vec::new();
    let mut i = queue.len();
    while i > 0 {
        i -= 1;
        if queue[i]
            .uuid
            .as_ref()
            .is_some_and(|u| uuids.iter().any(|w| w == u))
        {
            removed.insert(0, queue.remove(i));
        }
    }
    removed
}

/// The audit events `remove` would emit: one `remove` per *requested* command
/// (`messageQueueManager.ts:289-291` iterates `commandsToRemove`, not the
/// actually-removed ones), and none at all when the request list is empty.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remove_ops(requested: &[String]) -> Vec<QueueOperation> {
    requested
        .iter()
        .map(|_| QueueOperation {
            operation: QueueOperationKind::Remove,
            content: None,
        })
        .collect()
}

/// `removeByFilter` (`messageQueueManager.ts:298-316`).
///
/// Same predicate-driven removal as [`remove`] but decided per command, so no
/// identity problem. Scans back-to-front and `unshift`s, so the returned vector
/// is in **queue order**. Emits one `remove` per removed command — unlike
/// `remove`, it never logs for commands that were not there.
pub fn remove_by_filter(
    queue: &mut Vec<QueuedCommand>,
    predicate: &dyn Fn(&QueuedCommand) -> bool,
) -> (Vec<QueuedCommand>, Vec<QueueOperation>) {
    let mut removed = Vec::new();
    let mut i = queue.len();
    while i > 0 {
        i -= 1;
        if predicate(&queue[i]) {
            removed.insert(0, queue.remove(i));
        }
    }
    let ops = removed
        .iter()
        .map(|_| QueueOperation {
            operation: QueueOperationKind::Remove,
            content: None,
        })
        .collect();
    (removed, ops)
}

/// `dequeueAllMatching` (`messageQueueManager.ts:244-266`).
///
/// Splits the queue in one pass. Both halves keep their relative array order —
/// priority plays **no** part, whatever the doc comment claims (trace `5`:
/// `L1`,`L2` came back as `L-first:later`, `N-second:next`, `L-third:later` for
/// an all-`prompt` predicate, i.e. insertion order, not rank order). Returns
/// `([], [])` when nothing matches, which is what lets `queueProcessor.ts:81-83`
/// report "not processed".
pub fn dequeue_all_matching(
    queue: &mut Vec<QueuedCommand>,
    predicate: &dyn Fn(&QueuedCommand) -> bool,
) -> (Vec<QueuedCommand>, Vec<QueueOperation>) {
    let mut matched = Vec::new();
    let mut remaining = Vec::new();
    for cmd in queue.drain(..) {
        if predicate(&cmd) {
            matched.push(cmd);
        } else {
            remaining.push(cmd);
        }
    }
    if matched.is_empty() {
        *queue = remaining;
        return (Vec::new(), Vec::new());
    }
    *queue = remaining;
    let ops = matched
        .iter()
        .map(|_| QueueOperation {
            operation: QueueOperationKind::Dequeue,
            content: None,
        })
        .collect();
    (matched, ops)
}

/// `isQueuedCommandEditable` (`messageQueueManager.ts:359-361`).
///
/// `isPromptInputModeEditable(mode) && !isMeta`. Because `isMeta` is
/// `undefined` for ordinary user input, `!cmd.isMeta` is `true` there; the
/// field is `Option<bool>` in this port, so the check is `!= Some(true)`.
/// `NON_EDITABLE_MODES` (`:343-345`) holds exactly `task-notification`, and the
/// `satisfies Permutations<Exclude<...>>` clause proves at compile time in
/// legacy that no other mode is missing — nothing else is ever non-editable.
pub fn is_queued_command_editable(cmd: &QueuedCommand) -> bool {
    is_prompt_input_mode_editable(cmd.mode) && cmd.is_meta != Some(true)
}

/// `isQueuedCommandVisible` (`messageQueueManager.ts:368-375`).
///
/// `(feature('KAIROS') || feature('KAIROS_CHANNELS')) && origin.kind ===
/// 'channel'` short-circuits to `true`, otherwise falls back to editability.
/// The feature flags are **off in this build** — `bun:bundle`'s `feature()`
/// returns `false`, verified by probe (`E.channel-NN-visible` = `false` for a
/// `task-notification` carrying `origin.kind === 'channel'`) — so the
/// channel-only path is dead code today. The map's claim that a channel
/// command is "visible but not editable" therefore does not describe this
/// tree; it needs `KAIROS_CHANNELS` switched on.
pub fn is_queued_command_visible(cmd: &QueuedCommand) -> bool {
    if KAIROS_CHANNELS_FEATURE_ON
        && cmd
            .origin
            .as_ref()
            .and_then(|o| o.get("kind"))
            .and_then(Value::as_str)
            == Some("channel")
    {
        return true;
    }
    is_queued_command_editable(cmd)
}

/// Gate for the channel branch above. `false` matches this restored tree
/// (`bun:bundle` feature flags resolve off); flipping it is the only change a
/// KAIROS build needs.
pub const KAIROS_CHANNELS_FEATURE_ON: bool = false;

/// The result of `popAllEditable` (`messageQueueManager.ts:415-419`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PopAllEditableResult {
    /// Queued texts plus `current_input`, each non-empty part joined by `'\n'`.
    pub text: String,
    /// `queuedTexts.join('\n').length + 1 + current_cursor_offset`.
    pub cursor_offset: usize,
    /// `images` (`:452-469`): every `PastedContent` record carried by a drained
    /// command, plus one record per base64 `image` block embedded in a
    /// block-array value. Records keep their original id; block-derived
    /// records are numbered from the caller's `image_id_base`, which is how
    /// legacy avoids colliding with the prompt's existing paste ids without
    /// this state machine reading a clock.
    pub images: Vec<Value>,
}

/// `popAllEditable` (`messageQueueManager.ts:428-484`).
///
/// Drains every *editable* command, leaving the rest in place in their original
/// order, and folds the drained text into the caller's input buffer. Returns
/// `None` (queue untouched) when the queue is empty or holds no editable
/// command. Two quirks kept:
/// * `newInput` is built from `.filter(Boolean)`, so an empty queued value is
///   dropped from the text, while `cursorOffset` is built from the *unfiltered*
///   join — the two disagree by exactly the dropped separators (trace
///   `8.empty-string-quirk`: text `"B\nCUR"`, cursor `3`, not `2`).
/// * The `1 +` in the cursor formula is a hardcoded separator, not a measured
///   one, so with no current input legacy points one past the text (trace
///   `8.solo-cursor`: `"solo"`/`5`).
pub fn pop_all_editable(
    queue: &mut Vec<QueuedCommand>,
    current_input: &str,
    current_cursor_offset: usize,
    image_id_base: u64,
) -> Option<(PopAllEditableResult, Vec<QueueOperation>)> {
    if queue.is_empty() {
        return None;
    }
    let mut editable = Vec::new();
    let mut non_editable = Vec::new();
    for cmd in queue.drain(..) {
        if is_queued_command_editable(&cmd) {
            editable.push(cmd);
        } else {
            non_editable.push(cmd);
        }
    }
    if editable.is_empty() {
        *queue = non_editable;
        return None;
    }

    let mut images = Vec::new();
    let mut used_ids: std::collections::BTreeSet<u64> =
        paste_reference_ids(current_input).into_iter().collect();
    let mut next_image_id = image_id_base.max(1);
    let mut queued_texts = Vec::new();
    for command in &editable {
        let mut replacements = std::collections::BTreeMap::new();
        let mut extra_chips = Vec::new();
        for image in &command.pasted_contents {
            if image["type"] != "image" {
                continue;
            }
            let Some(original_id) = image.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let id = if original_id > 0 && used_ids.insert(original_id) {
                original_id
            } else {
                reserve_image_id(&mut next_image_id, &mut used_ids)
            };
            let mut image = image.clone();
            image["id"] = serde_json::json!(id);
            if let std::collections::btree_map::Entry::Vacant(entry) =
                replacements.entry(original_id)
            {
                entry.insert(id);
            } else {
                extra_chips.push(format!("[Image #{id}]"));
            }
            images.push(image);
        }
        let source = command.value.extract_text();
        let mut text = remap_image_references(&source, &replacements);
        for mut image in extract_images_from_value(&command.value, 1).0 {
            let id = reserve_image_id(&mut next_image_id, &mut used_ids);
            image["id"] = serde_json::json!(id);
            extra_chips.push(format!("[Image #{id}]"));
            images.push(image);
        }
        if !extra_chips.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&extra_chips.join("\n"));
        }
        queued_texts.push(text);
    }
    let mut parts: Vec<&str> = queued_texts.iter().map(String::as_str).collect();
    parts.push(current_input);
    let text = parts
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    // Legacy measures with JS `String.length` = UTF-16 code units, not
    // characters: an astral-plane emoji counts 2 here and 1 in `chars()`.
    let cursor_offset = queued_texts.join("\n").encode_utf16().count() + 1 + current_cursor_offset;

    let ops = editable
        .iter()
        .map(|c| QueueOperation {
            operation: QueueOperationKind::PopAll,
            content: match &c.value {
                PromptValue::Text(s) => Some(s.clone()),
                PromptValue::Blocks(_) => None,
            },
        })
        .collect();

    let mut remaining = non_editable;
    std::mem::swap(queue, &mut remaining);
    Some((
        PopAllEditableResult {
            text,
            cursor_offset,
            images,
        },
        ops,
    ))
}

fn paste_reference_ids(text: &str) -> Vec<u64> {
    let mut ids = Vec::new();
    for prefix in ["[Image #", "[Pasted text #", "[...Truncated text #"] {
        let mut remaining = text;
        while let Some(start) = remaining.find(prefix) {
            remaining = &remaining[start + prefix.len()..];
            let end = remaining.bytes().take_while(u8::is_ascii_digit).count();
            if let Ok(id) = remaining[..end].parse() {
                ids.push(id);
            }
            remaining = &remaining[end..];
        }
    }
    ids
}

fn reserve_image_id(next: &mut u64, used: &mut std::collections::BTreeSet<u64>) -> u64 {
    while !used.insert(*next) {
        *next = next.wrapping_add(1).max(1);
    }
    let id = *next;
    *next = next.wrapping_add(1).max(1);
    id
}

fn remap_image_references(
    text: &str,
    replacements: &std::collections::BTreeMap<u64, u64>,
) -> String {
    let mut remaining = text;
    let mut result = String::new();
    while let Some(start) = remaining.find("[Image #") {
        result.push_str(&remaining[..start]);
        remaining = &remaining[start..];
        let Some(end) = remaining.find(']') else {
            break;
        };
        let chip = &remaining[..=end];
        if let Some(id) = chip["[Image #".len()..chip.len() - 1]
            .parse::<u64>()
            .ok()
            .and_then(|id| replacements.get(&id))
        {
            result.push_str(&format!("[Image #{id}]"));
        } else {
            result.push_str(chip);
        }
        remaining = &remaining[end + 1..];
    }
    result.push_str(remaining);
    result
}

/// `extractImagesFromValue` (`messageQueueManager.ts:387-411`): the base64
/// `image` blocks of a block-array value as `PastedContent` records, numbered
/// from `start_id`. Strings and non-base64 image blocks contribute nothing.
/// Returns the records and the next free id.
fn extract_images_from_value(value: &PromptValue, start_id: u64) -> (Vec<Value>, u64) {
    let PromptValue::Blocks(blocks) = value else {
        return (Vec::new(), start_id);
    };
    let mut images = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let Some(source) = block.get("source") else {
            continue;
        };
        if source.get("type").and_then(Value::as_str) != Some("base64") {
            continue;
        }
        let Some(data) = source.get("data").and_then(Value::as_str) else {
            continue;
        };
        let mut record = serde_json::Map::new();
        record.insert(
            "id".to_owned(),
            serde_json::json!(start_id + images.len() as u64),
        );
        record.insert("type".to_owned(), serde_json::json!("image"));
        record.insert("content".to_owned(), serde_json::json!(data));
        if let Some(media_type) = source.get("media_type").and_then(Value::as_str) {
            record.insert("mediaType".to_owned(), serde_json::json!(media_type));
        }
        record.insert(
            "filename".to_owned(),
            serde_json::json!(format!("image{}", images.len() + 1)),
        );
        images.push(Value::Object(record));
    }
    let next_id = start_id + images.len() as u64;
    (images, next_id)
}

/// `joinPromptValues` (`src/cli/print.ts:428-434`).
///
/// One value passes through unchanged — even a block array, so no copy and no
/// normalization. All-strings are `'\n'`-joined. Otherwise every value is
/// normalized through `toBlocks` (`:419-421`, wrapping a string as a single
/// `text` block) and concatenated, so a batch mixing text and an image yields
/// `[text, image]`.
pub fn join_prompt_values(values: &[PromptValue]) -> PromptValue {
    if values.len() == 1 {
        return values[0].clone();
    }
    if values.iter().all(|v| matches!(v, PromptValue::Text(_))) {
        return PromptValue::Text(
            values
                .iter()
                .map(|v| match v {
                    PromptValue::Text(s) => s.as_str(),
                    PromptValue::Blocks(_) => "",
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    let mut blocks = Vec::new();
    for v in values {
        match v {
            PromptValue::Text(s) => blocks.push(serde_json::json!({ "type": "text", "text": s })),
            PromptValue::Blocks(b) => blocks.extend(b.iter().cloned()),
        }
    }
    PromptValue::Blocks(blocks)
}

/// `canBatchWith` (`src/cli/print.ts:443-453`).
///
/// `next` may join `head`'s turn only if it is a `prompt` with the same
/// `workload` and the same `is_meta`. Deliberately NOT checked, each with a
/// probe trace:
/// * `head.mode` — a `bash` head returns `true` (`11.canbatch-headmode`). Only
///   the caller's `command.mode === 'prompt'` gate (`print.ts:1950`) stops that.
/// * `agentId` — a subagent's prompt could batch into the main turn if it ever
///   passed a main-thread filter, which it cannot.
/// * `value` type — a string head and a block-array `next` batch happily and
///   are flattened together.
///
/// `workload`/`is_meta` use JS `===`, so `None`/`None` batches but
/// `Some(false)`/`None` does not (`11.canbatch-isMeta-false-vs-undef`).
pub fn can_batch_with(head: &QueuedCommand, next: Option<&QueuedCommand>) -> bool {
    let Some(next) = next else {
        return false;
    };
    next.mode == PromptInputMode::Prompt
        && next.workload == head.workload
        && next.is_meta == head.is_meta
}

/// `isSlashCommand` (`messageQueueManager.ts:541-547`) — the manager's version,
/// which `query.ts:1573` uses. A block-array value is **never** a slash
/// command, no matter what its first text block says (`10.slash-blocks`).
///
/// Beware two divergent siblings in legacy, both unexported:
/// `src/utils/queueProcessor.ts:20-31` *does* look inside block arrays (first
/// `text` block only), and ignores `skipSlashCommands` entirely;
/// `src/utils/handlePromptSubmit.ts` has its own routing. This port exposes the
/// manager's semantics and names the others in the caller's comments.
pub fn is_slash_command(cmd: &QueuedCommand) -> bool {
    let PromptValue::Text(value) = &cmd.value else {
        return false;
    };
    value.trim_start().starts_with('/') && cmd.skip_slash_commands != Some(true)
}

pub(crate) fn is_host_command(command: &QueuedCommand) -> bool {
    command.is_main_thread()
        && command.is_meta != Some(true)
        && (command.mode == PromptInputMode::Bash
            || (command.mode == PromptInputMode::Prompt
                && command.skip_slash_commands != Some(true)
                && (is_slash_command(command)
                    || matches!(&command.value, PromptValue::Text(text) if text.trim_start().starts_with('!')))))
}

fn is_model_turn_command(command: &QueuedCommand) -> bool {
    command.is_main_thread()
        && !is_host_command(command)
        && matches!(
            command.mode,
            PromptInputMode::Prompt | PromptInputMode::TaskNotification
        )
}

fn is_interactive_command(command: &QueuedCommand) -> bool {
    is_host_command(command) || is_model_turn_command(command)
}

/// `hasCommandsInQueue` (`messageQueueManager.ts:104-106`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_commands_in_queue(queue: &[QueuedCommand]) -> bool {
    !queue.is_empty()
}

/// `getCommandQueueLength` (`messageQueueManager.ts:97-99`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_command_queue_length(queue: &[QueuedCommand]) -> usize {
    queue.len()
}

/// The `isMainThread` predicate every main-thread consumer passes
/// (`print.ts:1924`, `queueProcessor.ts:61`, `query.ts:1574`).
pub fn is_main_thread(cmd: &QueuedCommand) -> bool {
    cmd.agent_id.is_none()
}

/// The subagent drain predicate, `query.ts:1577`.
///
/// A subagent drains *only* `task-notification` commands addressed to it —
/// never a user prompt, "even if someone stamps an agentId on one"
/// (`query.ts:1575-1576`). Combined with the caller's
/// `getCommandsByMaxPriority(sleepRan ? 'later' : 'next')`
/// (`query.ts:1570-1572`), this is the sharp edge the port must not sand down:
/// `enqueue_pending_notification` defaults to `Later`, so a task notification is
/// **invisible** to a mid-turn drain (threshold `Next`, probe trace
/// `C.A1-at-next` = `[]`) and is only picked up on a turn whose tool calls
/// included `Sleep`, or at the end-of-turn re-check.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_subagent_drainable(cmd: &QueuedCommand, current_agent_id: &str) -> bool {
    cmd.mode == PromptInputMode::TaskNotification
        && cmd.agent_id.as_deref() == Some(current_agent_id)
}

/// The merged command a batch collapses into, replicating
/// `print.ts:1954-1960` exactly.
///
/// Only reached when `batch.len() > 1`; a single-command batch keeps its own
/// `value`/`uuid`. The merged command is `{...head}` with two fields replaced:
/// * `value` = [`join_prompt_values`] over the batch in dequeue order;
/// * `uuid` = the **last** batch member that has one (`batch.findLast(c =>
///   c.uuid)?.uuid ?? command.uuid`) — trace `12.batched` merged `A`,`B`,`C`
///   (uuids `u-A`,`u-B`,none) and reported `u-B`, not the head's `u-A`. The
///   fallback covers "no member has a uuid" (trace `12.no-trailing-uuid` kept
///   the head's `u-H`).
///
/// Everything else — `mode`, `workload`, `is_meta`, `agent_id`, `priority` — is
/// the head's, which is why `can_batch_with` insists `is_meta` match first: a
/// proactive tick merged under a human head would silently lose its
/// hidden-in-transcript marking.
pub fn merge_batch(head: &QueuedCommand, batch: &[QueuedCommand]) -> QueuedCommand {
    debug_assert!(!batch.is_empty());
    if batch.len() < 2 {
        return head.clone();
    }
    let mut used_ids = std::collections::BTreeSet::new();
    let mut next_id = batch
        .iter()
        .flat_map(|command| &command.pasted_contents)
        .filter_map(|paste| paste["id"].as_u64())
        .max()
        .unwrap_or(0)
        .wrapping_add(1)
        .max(1);
    let normalized: Vec<_> = batch
        .iter()
        .map(|command| {
            let mut command = command.clone();
            let mut replacements = std::collections::BTreeMap::new();
            let mut extra_chips = Vec::new();
            for paste in &mut command.pasted_contents {
                if paste["type"] != "image" {
                    continue;
                }
                let Some(original_id) = paste["id"].as_u64() else {
                    continue;
                };
                let id = if original_id > 0 && used_ids.insert(original_id) {
                    original_id
                } else {
                    reserve_image_id(&mut next_id, &mut used_ids)
                };
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    replacements.entry(original_id)
                {
                    entry.insert(id);
                } else {
                    extra_chips.push(format!("[Image #{id}]"));
                }
                paste["id"] = serde_json::json!(id);
            }
            match &mut command.value {
                PromptValue::Text(text) => *text = remap_image_references(text, &replacements),
                PromptValue::Blocks(blocks) => {
                    for block in blocks {
                        if block["type"] == "text"
                            && let Some(text) = block["text"].as_str()
                        {
                            block["text"] =
                                serde_json::json!(remap_image_references(text, &replacements));
                        }
                    }
                }
            }
            if !extra_chips.is_empty() {
                let chips = extra_chips.join("\n");
                match &mut command.value {
                    PromptValue::Text(text) => {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&chips);
                    }
                    PromptValue::Blocks(blocks) => {
                        blocks.push(serde_json::json!({"type":"text","text":chips}))
                    }
                }
            }
            command
        })
        .collect();
    let values: Vec<PromptValue> = normalized
        .iter()
        .map(|command| command.value.clone())
        .collect();
    let last_uuid = batch.iter().rev().find_map(|c| c.uuid.clone());
    QueuedCommand {
        value: join_prompt_values(&values),
        uuid: last_uuid.or_else(|| head.uuid.clone()),
        pasted_contents: normalized
            .iter()
            .flat_map(|command| command.pasted_contents.iter().cloned())
            .collect(),
        ..head.clone()
    }
}

/// One iteration of `print.ts:1935-1961`'s drain loop.
#[derive(Clone, Debug, PartialEq)]
pub struct BatchedDrain {
    /// The command to run: the head, or the merge when `batch.len() > 1`.
    pub command: QueuedCommand,
    /// Every command consumed by this iteration, in dequeue order. Used for
    /// the per-uuid replay fan-out at `print.ts:1962-1982`.
    pub batch: Vec<QueuedCommand>,
}

/// `print.ts:1936-1944`: streaming mode accepts `prompt`,
/// `orphaned-permission` and `task-notification`; anything else (i.e. `bash`)
/// throws *after* the head was already dequeued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainError {
    UnsupportedMode(PromptInputMode),
}

/// Take the next head (thread-filtered) and greedily pull its batch followers.
///
/// The greedy pull is `while (canBatchWith(command, peek(isMainThread)))` at
/// `print.ts:1951`, where `command` is the **head**, not the last-pulled
/// follower. Batching therefore stops the moment a non-`prompt` command (or one
/// with a different `workload`/`is_meta`) reaches the front of the passing
/// candidates — which is what probe trace `12.stopped-by-nn` shows, and note
/// that a *third* prompt behind the notification is not reached, because
/// `peek` only ever sees the front.
pub fn drain_next_batched(
    queue: &mut Vec<QueuedCommand>,
    thread_filter: &dyn Fn(&QueuedCommand) -> bool,
) -> Result<Option<BatchedDrain>, DrainError> {
    let Some(head) = dequeue(queue, Some(thread_filter)).0 else {
        return Ok(None);
    };
    if !matches!(
        head.mode,
        PromptInputMode::Prompt
            | PromptInputMode::OrphanedPermission
            | PromptInputMode::TaskNotification
    ) {
        return Err(DrainError::UnsupportedMode(head.mode));
    }
    let mut batch = vec![head.clone()];
    if head.mode == PromptInputMode::Prompt {
        while can_batch_with(&head, peek(queue, Some(thread_filter))) {
            match dequeue(queue, Some(thread_filter)).0 {
                Some(next) => batch.push(next),
                None => break,
            }
        }
    }
    let command = merge_batch(&head, &batch);
    Ok(Some(BatchedDrain { command, batch }))
}

/// Drain everything, one batch at a time, stopping at the first unsupported
/// mode — which is legacy's behaviour too: the throw escapes `drainCommandQueue`
/// and the remaining queue is left as-is.
pub fn drain_all_batched(
    queue: &mut Vec<QueuedCommand>,
    thread_filter: &dyn Fn(&QueuedCommand) -> bool,
) -> (Vec<BatchedDrain>, Option<DrainError>) {
    let mut out = Vec::new();
    loop {
        match drain_next_batched(queue, thread_filter) {
            Ok(None) => return (out, None),
            Ok(Some(d)) => out.push(d),
            Err(e) => return (out, Some(e)),
        }
    }
}






















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
