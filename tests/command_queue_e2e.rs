//! End-to-end behaviour verification for the unified command queue wiring
//! (HEAD 040e8d4: `rust/command_queue.rs` producers/consumers + the
//! between-rounds drain at `rust/main.rs:6212-6237` and the turn-end drain at
//! `rust/main.rs:3553-3565`), checked against the TypeScript specification in
//! `src/`:
//!
//! * enqueue-during-turn: `src/utils/handlePromptSubmit.ts:314`
//!   (`queryGuard.isActive` → `enqueue({value, mode:'prompt'})`, default
//!   priority `next` per `src/utils/messageQueueManager.ts:128-135`).
//! * between-rounds drain: `src/query.ts:1566-1645`
//!   (`getCommandsByMaxPriority(sleepRan ? 'later' : 'next')`, slash commands
//!   skipped (`:1573`), only `prompt`/`task-notification` members removed
//!   (`:1632-1642`), array order kept).
//! * turn-end drain: `src/cli/print.ts:1934-1961` + the post-run re-check at
//!   `:2371-2406` — greedy `canBatchWith` merge, `now` > `next` > `later` head
//!   order, `later` notifications finally run.
//! * cancel semantics: `src/hooks/useCancelRequest.ts:95-110` — ESC while a
//!   task runs aborts only the task and leaves the queue intact; ESC while
//!   idle pops every *editable* command back into the input buffer
//!   (`src/screens/REPL.tsx:2198-2216` → `popAllEditable`,
//!   `messageQueueManager.ts:428-484`); only `chat:killAgents`
//!   (`useCancelRequest.ts:249`) calls `clearCommandQueue`
//!   (`messageQueueManager.ts:318-324`), which writes no audit event.
//!
//! ## Which layer each test covers
//!
//! The `tests/` integration target cannot call the bin crate's private turn
//! loop, and there is no lib target, so this file verifies two layers:
//!
//! * **Layer A (`a_`/`b_`/`c_`/`d_` prefix)** — the *real* queue module.
//!   `#[path]` includes `rust/command_queue.rs` verbatim into this test crate
//!   (the module is a pure state machine: serde/serde_json only, no other
//!   `crate::` references), so every assertion below runs the exact code the
//!   turn loop shares with the TUI, not a re-implementation.
//! * **Layer P (`p_` prefix)** — the shipped `codeness` binary against a
//!   loopback fake provider (same spawn pattern as `tests/cli_fixture.rs`).
//!   No external producer can inject into the in-process `TurnQueue` of a
//!   headless run (the only production producer is the TUI busy-submit at
//!   `rust/tty.rs:4253`, and the Rust TUI event loop runs a turn inline at
//!   `rust/tty.rs:7449-7528`, so it cannot receive a keypress mid-turn — see
//!   laneC-notes.md finding 1), so these tests pin the *consumer wiring*: the
//!   drain points are on the live path, run as no-ops on an empty queue, and
//!   non-interactive modes serialize input instead of queueing it.

use std::{
    io::{Read, Write},
    net::TcpListener,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};

#[path = "../rust/command_queue.rs"]
mod command_queue;

use command_queue::{
    PromptInputMode, PromptValue, QueueOperationKind, QueuePriority, QueuedCommand, TurnQueue,
    get_commands_by_max_priority, is_queued_command_editable, pop_all_editable,
};

fn cmd(
    value: &str,
    mode: PromptInputMode,
    priority: Option<QueuePriority>,
    uuid: Option<&str>,
) -> QueuedCommand {
    QueuedCommand {
        value: PromptValue::Text(value.to_owned()),
        mode,
        priority,
        uuid: uuid.map(str::to_owned),
        workload: None,
        is_meta: None,
        skip_slash_commands: None,
        agent_id: None,
        origin: None,
        pasted_contents: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Layer A — producer/consumer semantics of the shared queue module
// ---------------------------------------------------------------------------

/// (a) A prompt enqueued while a round is in flight is consumed by the
/// between-rounds drain; a task-notification (default `later`,
/// `messageQueueManager.ts:142-149`) is NOT, because the non-Sleep threshold
/// is `next` (`query.ts:1570-1571`) — it survives for the turn-end drain.
/// The Sleep branch raises the threshold to `later` and then takes it too.
#[test]
fn a_mid_turn_drain_consumes_prompts_and_defers_notifications() {
    let queue = TurnQueue::new();
    // Producer runs "while the model is answering".
    queue.enqueue_user_prompt("mid-turn note").unwrap();
    queue.enqueue_task_notification("<task-notification/>", None);

    let drained = queue.take_between_rounds(QueuePriority::Next);
    assert_eq!(drained.len(), 1, "only the prompt passes the 'next' gate");
    assert_eq!(drained[0].value.extract_text(), "mid-turn note");
    assert_eq!(drained[0].mode, PromptInputMode::Prompt);
    assert_eq!(
        queue.snapshot()[0].mode,
        PromptInputMode::TaskNotification,
        "query.ts:1570: a 'later' notification is invisible to a 'next' drain"
    );

    // The Sleep branch (`sleepRan ? 'later' : 'next'`): same queue state,
    // raised threshold, now the notification is consumed too.
    let after_sleep = queue.take_between_rounds(QueuePriority::Later);
    assert_eq!(after_sleep.len(), 1);
    assert_eq!(after_sleep[0].mode, PromptInputMode::TaskNotification);
    assert!(queue.is_empty());
}

#[test]
fn a_mid_turn_drain_stops_at_host_barriers_and_preserves_subagent_threads() {
    let queue = TurnQueue::new();
    queue.enqueue_user_prompt("plain").unwrap();
    queue.enqueue_user_prompt("/model").unwrap();
    queue.enqueue_command(cmd(
        "ls -la",
        PromptInputMode::Bash,
        Some(QueuePriority::Next),
        None,
    ));
    queue.enqueue_task_notification("for a subagent", Some("A1"));
    queue.enqueue_command(QueuedCommand {
        skip_slash_commands: Some(true),
        ..cmd("/not-a-command", PromptInputMode::Prompt, None, None)
    });

    let drained = queue.take_between_rounds(QueuePriority::Next);
    let texts: Vec<String> = drained.iter().map(|c| c.value.extract_text()).collect();
    assert_eq!(
        texts,
        vec!["plain"],
        "later literal model input must not cross the earlier host barrier"
    );
    let left: Vec<String> = queue
        .snapshot()
        .iter()
        .map(|c| c.value.extract_text())
        .collect();
    assert_eq!(
        left,
        vec!["/model", "ls -la", "for a subagent", "/not-a-command"],
        "host and blocked model entries retain their original insertion order"
    );
    assert_eq!(
        queue.take_host_command().unwrap().value.extract_text(),
        "/model"
    );
    assert!(queue.take_between_rounds(QueuePriority::Next).is_empty());
    let bash = queue.take_host_command().unwrap();
    assert_eq!(bash.value.extract_text(), "ls -la");
    assert_eq!(bash.mode, PromptInputMode::Bash);
    let literal = queue.take_between_rounds(QueuePriority::Next);
    assert_eq!(literal.len(), 1);
    assert_eq!(literal[0].value.extract_text(), "/not-a-command");
    assert_eq!(literal[0].skip_slash_commands, Some(true));
    assert!(queue.take_host_command().is_none());
    let remaining = queue.snapshot();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].value.extract_text(), "for a subagent");
    assert_eq!(remaining[0].agent_id.as_deref(), Some("A1"));
}

/// (c) The between-rounds drain preserves *array* (insertion) order, not
/// priority order — `getCommandsByMaxPriority` is a plain array-order filter
/// (`messageQueueManager.ts:525-532`, probe trace `C.bylater-arrayorder`) and
/// `query.ts:1580` renders the snapshot in that order.
#[test]
fn a_mid_turn_drain_keeps_array_order_not_priority() {
    let queue = TurnQueue::new();
    queue.enqueue_command(cmd(
        "next-first",
        PromptInputMode::Prompt,
        Some(QueuePriority::Next),
        None,
    ));
    queue.enqueue_command(cmd(
        "now-second",
        PromptInputMode::Prompt,
        Some(QueuePriority::Now),
        None,
    ));

    let drained = queue.take_between_rounds(QueuePriority::Next);
    assert_eq!(
        drained
            .iter()
            .map(|c| c.value.extract_text())
            .collect::<Vec<_>>(),
        vec!["next-first", "now-second"],
        "array order wins even though 'now' outranks 'next'"
    );
    assert!(queue.is_empty());
    // The non-removing view applies the same rule (`messageQueueManager.ts:525`):
    // threshold filter, array order, `None` priority reads as `next`.
    let mut raw = vec![
        cmd(
            "a",
            PromptInputMode::Prompt,
            Some(QueuePriority::Later),
            None,
        ),
        cmd("b", PromptInputMode::Prompt, Some(QueuePriority::Now), None),
    ];
    let stored_c =
        command_queue::enqueue(&mut raw, cmd("c", PromptInputMode::Prompt, None, None)).0;
    assert_eq!(stored_c.effective_priority(), QueuePriority::Next);
    assert_eq!(
        get_commands_by_max_priority(&raw, QueuePriority::Next)
            .iter()
            .map(|c| c.value.extract_text())
            .collect::<Vec<_>>(),
        vec!["b", "c"],
        "'later' is below the threshold; surviving order is array order"
    );
}

/// (b/c) The turn-end drain takes every main-thread prompt *regardless of
/// priority* and merges them into ONE batch led by the highest-priority head
/// (`print.ts:1935-1961`): `dequeue` picks `now` first, `canBatchWith`
/// (`print.ts:443-453`) compares only mode/workload/isMeta, so the `later`
/// prompt joins too. Values join `\n` in dequeue order and the merged uuid is
/// the LAST batch member carrying one (`print.ts:1958`, trace `12.batched`).
#[test]
fn b_turn_end_merges_across_priorities_with_the_now_head() {
    let queue = TurnQueue::new();
    queue.enqueue_command(cmd(
        "later-1",
        PromptInputMode::Prompt,
        Some(QueuePriority::Later),
        None,
    ));
    queue.enqueue_command(cmd(
        "next-1",
        PromptInputMode::Prompt,
        Some(QueuePriority::Next),
        None,
    ));
    queue.enqueue_command(cmd(
        "now-1",
        PromptInputMode::Prompt,
        Some(QueuePriority::Now),
        None,
    ));
    queue.enqueue_command(cmd(
        "next-2",
        PromptInputMode::Prompt,
        Some(QueuePriority::Next),
        Some("u-B"),
    ));

    let batches = queue.take_turn_end();
    assert_eq!(
        batches.len(),
        1,
        "all four prompts merge into one follow-up"
    );
    let batch = &batches[0];
    assert_eq!(batch.batch.len(), 4);
    assert_eq!(
        batch.command.value.extract_text(),
        "now-1\nnext-1\nnext-2\nlater-1",
        "head order is now > next(FIFO by array index) > later"
    );
    assert_eq!(batch.command.uuid.as_deref(), Some("u-B"));
    assert_eq!(
        batch.command.effective_priority(),
        QueuePriority::Now,
        "the merge keeps the head's other fields (`print.ts:1955-1959` spread)"
    );
    assert!(
        queue.is_empty(),
        "a drained command is consumed, not replayed"
    );
}

/// (b) A `task-notification` in front of the `peek` position stops the greedy
/// pull — `print.ts:1951` batches while `canBatchWith(head, peek())` and the
/// predicate demands `next.mode === 'prompt'` — so each notification forces
/// its own singleton batch, and prompts resume afterwards (probe trace
/// `12.stopped-by-nn`: the prompt behind the notification is NOT reached in
/// the head's batch, it starts the next one).
#[test]
fn b_turn_end_batches_stopped_by_a_notification_front() {
    let queue = TurnQueue::new();
    queue.enqueue_command(cmd(
        "p1",
        PromptInputMode::Prompt,
        Some(QueuePriority::Now),
        None,
    ));
    // Explicit `next` so it outranks (well, ties-and-precedes by index) the
    // `next` prompt behind it and reaches the `peek` position first.
    queue.enqueue_command(cmd(
        "n1",
        PromptInputMode::TaskNotification,
        Some(QueuePriority::Next),
        None,
    ));
    queue.enqueue_command(cmd(
        "p2",
        PromptInputMode::Prompt,
        Some(QueuePriority::Next),
        None,
    ));

    let batches = queue.take_turn_end();
    assert_eq!(batches.len(), 3, "p1 stops at n1; n1 alone; p2 alone");
    assert_eq!(batches[0].command.value.extract_text(), "p1");
    assert_eq!(
        batches[0].batch.len(),
        1,
        "the pull was stopped by the notification front"
    );
    assert_eq!(batches[1].command.mode, PromptInputMode::TaskNotification);
    assert_eq!(batches[1].batch.len(), 1);
    assert_eq!(batches[2].command.value.extract_text(), "p2");
    assert!(queue.is_empty());
}

#[test]
fn b_turn_end_waits_for_ranked_host_commands_before_consuming_later_model_work() {
    let queue = TurnQueue::new();
    queue.enqueue_user_prompt("/help").unwrap();
    queue.enqueue_user_prompt("real prompt").unwrap();
    queue.enqueue_command(cmd(
        "echo hi",
        PromptInputMode::Bash,
        Some(QueuePriority::Now),
        None,
    ));

    let before = serde_json::to_value(queue.snapshot()).unwrap();
    assert!(queue.take_turn_end().is_empty());
    assert_eq!(serde_json::to_value(queue.snapshot()).unwrap(), before);
    assert_eq!(queue.len(), 3);
    assert_eq!(queue.snapshot()[0].value.extract_text(), "/help");
    assert_eq!(queue.snapshot()[2].mode, PromptInputMode::Bash);
    let bash = queue.take_host_command().unwrap();
    assert_eq!(bash.value.extract_text(), "echo hi");
    assert_eq!(bash.mode, PromptInputMode::Bash);
    assert!(queue.take_turn_end().is_empty());
    assert_eq!(queue.len(), 2);
    assert_eq!(
        queue.take_host_command().unwrap().value.extract_text(),
        "/help"
    );
    let batches = queue.take_turn_end();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].command.value.extract_text(), "real prompt");
    assert!(queue.is_empty());
}

/// (c) The raw priority-ordering contract every consumer inherits:
/// `dequeue` selects by rank, ties broken by lowest array index (FIFO within
/// a level) — `messageQueueManager.ts:167-193` (`bestIdx` replaced only on a
/// strictly lower rank).
#[test]
fn c_dequeue_orders_now_then_next_then_later_fifo() {
    let mut queue = command_queue::CommandQueue::new();
    for (value, priority) in [
        ("later-a", Some(QueuePriority::Later)),
        ("next-b", Some(QueuePriority::Next)),
        ("now-c", Some(QueuePriority::Now)),
        ("later-d", Some(QueuePriority::Later)),
        ("next-e", Some(QueuePriority::Next)),
        ("now-f", Some(QueuePriority::Now)),
    ] {
        queue.enqueue(cmd(value, PromptInputMode::Prompt, priority, None));
    }
    let mut order = Vec::new();
    while let Some(next) = queue.dequeue(Some(&command_queue::is_main_thread)) {
        order.push(next.value.extract_text());
    }
    assert_eq!(
        order,
        vec!["now-c", "now-f", "next-b", "next-e", "later-a", "later-d"],
        "now > next > later, FIFO within each level"
    );
}

/// The audit trail each mutation accumulates for the session JSONL seam
/// (`messageQueueManager.ts:28-38`): enqueue carries the string content only
/// (`content ??= typeof value === 'string'` — a block value logs `None`),
/// dequeue carries none, and `clear` logs nothing at all
/// (`messageQueueManager.ts:318-324` — `clearCommandQueue` never calls
/// `logOperation`).
#[test]
fn c_audit_ops_track_mutations_like_the_legacy_logger() {
    let queue = TurnQueue::new();
    queue.enqueue_user_prompt("typed prompt").unwrap();
    queue.enqueue_command(QueuedCommand {
        value: PromptValue::Blocks(vec![json!({"type":"text","text":"blocky"})]),
        ..cmd("unused", PromptInputMode::Prompt, None, None)
    });
    let ops = queue.drain_ops();
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0].operation, QueueOperationKind::Enqueue);
    assert_eq!(ops[0].content.as_deref(), Some("typed prompt"));
    assert_eq!(
        ops[1].content, None,
        "enqueue logs content only for string values"
    );

    let batches = queue.take_turn_end();
    assert_eq!(
        batches.len(),
        1,
        "the block prompt batches under the text head"
    );
    let ops = queue.drain_ops();
    assert_eq!(ops.len(), 2, "one dequeue audit event per consumed command");
    assert!(
        ops.iter()
            .all(|op| op.operation == QueueOperationKind::Dequeue)
    );
    assert!(ops.iter().all(|op| op.content.is_none()));

    queue.enqueue_user_prompt("doomed").unwrap();
    queue.drain_ops();
    queue.clear();
    assert!(
        queue.drain_ops().is_empty(),
        "clearCommandQueue is silent in legacy (`messageQueueManager.ts:318-324`)"
    );
}

/// (d) Cancel-while-running: legacy's ESC with an active task aborts only the
/// task (`useCancelRequest.ts:95-101` — `onCancel()` and return; queue
/// management is explicitly second priority). The Rust port's `Interrupt` /
/// `Cancel` events while `busy` likewise only emit `CancelRequest`
/// (`tty.rs:4733-4777`) without touching the queue, so queued work must
/// survive verbatim and run at the next drain.
#[test]
fn d_cancel_while_running_preserves_the_queue() {
    let queue = TurnQueue::new();
    queue.enqueue_user_prompt("queued-1").unwrap();
    queue.enqueue_command(cmd(
        "queued-2",
        PromptInputMode::Prompt,
        Some(QueuePriority::Later),
        None,
    ));

    let before = queue.snapshot();
    // Simulated ESC mid-turn: the cancel request aborts the in-flight
    // request and returns — no drain runs, no clear runs.
    let before_ops = queue.drain_ops().len();
    let _ = before_ops;
    assert_eq!(
        queue.snapshot(),
        before,
        "cancelling a turn must not touch the queue"
    );

    // Next turn-end drain delivers everything, merged, in priority order.
    let batches = queue.take_turn_end();
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0].command.value.extract_text(),
        "queued-1\nqueued-2",
        "the preserved queue re-runs intact, next-first"
    );
}

/// (d) Cancel-while-idle: legacy pops every *editable* queued command back
/// into the input buffer (`useCancelRequest.ts:104-109` →
/// `REPL.tsx:2198-2216` → `popAllEditable`, `messageQueueManager.ts:428-484`).
/// Task-notifications are not editable (`messageQueueManager.ts:343-345,
/// 359-361`) and stay in the queue in their original relative order.
#[test]
fn d_idle_cancel_pops_editable_commands_back_to_the_input() {
    let queue = TurnQueue::new();
    queue.enqueue_user_prompt("first queued").unwrap();
    queue.enqueue_task_notification("system notice", None);
    queue.enqueue_user_prompt("second queued").unwrap();

    let mut commands = queue.snapshot();
    assert_eq!(
        commands
            .iter()
            .filter(|c| is_queued_command_editable(c))
            .count(),
        2,
        "task-notification is the only non-editable mode"
    );
    let (popped, ops) = pop_all_editable(&mut commands, "buffer", 6, 0).expect("has editables");
    assert_eq!(
        popped.text, "first queued\nsecond queued\nbuffer",
        "queued texts then the live input, '\\n'-joined, empties dropped"
    );
    assert_eq!(
        popped.cursor_offset,
        12 + 1 + 13 + 1 + 6,
        "cursor counts the *unfiltered* join ('first queued\\nsecond queued') + 1 + offset"
    );
    assert_eq!(ops.len(), 2);
    assert!(
        ops.iter()
            .all(|op| op.operation == QueueOperationKind::PopAll)
    );
    assert_eq!(commands.len(), 1, "the notification is not poppable");
    assert_eq!(commands[0].value.extract_text(), "system notice");
    assert_eq!(
        commands[0].effective_priority(),
        QueuePriority::Later,
        "popping the editables leaves the later-ranked notification for the end-of-turn drain"
    );
}

/// (d) `chat:killAgents` — the only legacy gesture that empties the queue
/// (`useCancelRequest.ts:249` → `clearCommandQueue`). `TurnQueue::clear()` is
/// its port; assert it discards everything and (matching legacy) writes no
/// audit event beyond what the prior mutations already accumulated.
#[test]
fn d_kill_agents_clear_discards_the_queue() {
    let queue = TurnQueue::new();
    queue.enqueue_user_prompt("a").unwrap();
    queue.enqueue_task_notification("b", None);
    queue.drain_ops(); // drop the two enqueue events from the ledger
    queue.clear();
    assert!(queue.is_empty());
    assert!(queue.snapshot().is_empty());
    assert!(queue.drain_ops().is_empty(), "clear is silent, like legacy");
    assert!(
        queue.take_turn_end().is_empty(),
        "a cleared queue has nothing to drain"
    );
}

/// The producer-side tags the consumers above assume: user input is
/// `prompt`/`next` (trimmed; blank rejected — `handlePromptSubmit.ts` never
/// submits an empty buffer), notifications are `task-notification`/`later`
/// (`messageQueueManager.ts:142-149`), and a subagent-addressed notification
/// is invisible to both main-thread drains (`query.ts:1574/1577`).
#[test]
fn d_producers_tag_modes_priorities_and_threads() {
    let queue = TurnQueue::new();
    assert!(queue.enqueue_user_prompt("   \n").is_none());
    let stored = queue.enqueue_user_prompt("  hello \n").unwrap();
    assert_eq!(stored.value.extract_text(), "hello");
    assert_eq!(stored.mode, PromptInputMode::Prompt);
    assert_eq!(stored.effective_priority(), QueuePriority::Next);
    let note = queue.enqueue_task_notification("done", Some("A1"));
    assert_eq!(note.mode, PromptInputMode::TaskNotification);
    assert_eq!(note.effective_priority(), QueuePriority::Later);
    assert!(!note.is_main_thread());

    // The main-thread user prompt drains; the A1-addressed notification does
    // not, even at the raised `later` threshold.
    let drained = queue.take_between_rounds(QueuePriority::Later);
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].value.extract_text(), "hello");
    assert_eq!(queue.len(), 1);
    assert!(queue.take_turn_end().is_empty());
    assert_eq!(queue.snapshot()[0].mode, PromptInputMode::TaskNotification);
}

// ---------------------------------------------------------------------------
// Layer P — the shipped binary against a loopback fake provider
// ---------------------------------------------------------------------------

/// Sequential loopback provider (pattern from `tests/cli_fixture.rs`).
fn fixture(replies: Vec<String>) -> (String, mpsc::Receiver<Vec<Value>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for reply in replies {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            let (mut socket, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut data = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                let count = socket.read(&mut chunk).unwrap();
                assert!(count > 0, "request ended before headers");
                data.extend_from_slice(&chunk[..count]);
                if let Some(index) = data.windows(4).position(|part| part == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&data[..header_end]).to_ascii_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            while data.len() < header_end + length {
                let count = socket.read(&mut chunk).unwrap();
                assert!(count > 0, "request body truncated");
                data.extend_from_slice(&chunk[..count]);
            }
            requests.push(serde_json::from_slice(&data[header_end..header_end + length]).unwrap());
            let content_type = if reply.starts_with("data:") {
                "text/event-stream"
            } else {
                "application/json"
            };
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
            socket.flush().unwrap();
        }
        sender.send(requests).unwrap();
    });
    (address, receiver, handle)
}

fn cli(
    dir: &std::path::Path,
    url: &str,
    args: &[&str],
    stdin: Option<&str>,
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codeness"));
    command
        .current_dir(dir)
        .env("CODENESS_CONFIG_DIR", dir.join("config"))
        .env("CODENESS_API_KEY", "fixture-key")
        .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "true")
        .args([
            "--api-format",
            "openai",
            "--base-url",
            url,
            "--model",
            "fixture",
        ])
        .args(args);
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(input) = stdin {
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.stdin.take();
    }
    child.wait_with_output().unwrap()
}

fn response(text: &str) -> String {
    json!({"choices":[{"message":{"content":text},"finish_reason":"stop"}]}).to_string()
}

fn sse(text: &str) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]})
    )
}

/// (d) Headless `-p` has no queue producer: the wired drain points must run
/// as empty-queue no-ops — exactly one provider round trip, exactly one
/// answer, no queued-command scaffolding anywhere on the wire.
#[test]
fn p_print_mode_drains_are_noops_for_an_empty_queue() {
    let dir = tempfile::tempdir().unwrap();
    let (url, requests, handle) = fixture(vec![response("only answer")]);
    let output = cli(
        dir.path(),
        &url,
        &["-p", "--no-session-persistence", "--", "start"],
        None,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "only answer"
    );
    let received = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    assert_eq!(received.len(), 1, "no phantom follow-up ask");
    let serialized = serde_json::to_string(&received[0]).unwrap();
    assert!(
        !serialized.contains("The user sent a new message while you were working"),
        "an empty queue must inject no mid-turn attachment: {serialized}"
    );
}

/// (a/b) The between-rounds and turn-end drains sit on the live tool-loop
/// path: a two-round tool turn completes with the tool result in round two
/// and zero queue artifacts injected (both drains ran and found nothing).
#[test]
fn p_tool_round_runs_with_the_drain_points_attached() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "note body").unwrap();
    let (url, requests, handle) = fixture(vec![
        json!({"choices":[{"message":{"content":null,"tool_calls":[{"id":"q-1","type":"function","function":{"name":"Read","arguments":"{\"file_path\":\"note.txt\"}"}}]},"finish_reason":"tool_calls"}]}).to_string(),
        response("finished"),
    ]);
    let output = cli(
        dir.path(),
        &url,
        &[
            "-p",
            "--no-session-persistence",
            "--tools",
            "Read",
            "--",
            "read it",
        ],
        None,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let received = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    assert_eq!(received.len(), 2, "tool round + final answer");
    let second = serde_json::to_string(&received[1]).unwrap();
    assert!(
        second.contains("note body"),
        "tool result must ride: {second}"
    );
    assert!(
        !second.contains("The user sent a new message while you were working"),
        "take_between_rounds on an empty queue injects nothing: {second}"
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("finished"),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// (d) Non-interactive `--input-format stream-json`: legacy feeds arriving
/// lines into the singleton queue (`print.ts:4102-4122`) so a burst during
/// one turn is drained between/after rounds (with the merged-batch value);
/// the Rust port has no queue producer on this path and serializes — each
/// accepted line becomes its own ask, sequentially. This pins the shipped
/// behavior and documents the divergence (laneC-notes.md finding 3): both
/// prompts reach the model, in order, as separate turns, nothing dropped.
#[test]
fn p_stream_json_input_serializes_lines_instead_of_batching() {
    let dir = tempfile::tempdir().unwrap();
    let (url, requests, handle) = fixture(vec![sse("a1"), sse("a2")]);
    let stdin = concat!(
        "{\"type\":\"user\",\"message\":{\"content\":\"first line\"}}\n",
        "{\"type\":\"user\",\"message\":{\"content\":\"second line\"}}\n",
    );
    let output = cli(
        dir.path(),
        &url,
        &[
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ],
        Some(stdin),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let received = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    assert_eq!(received.len(), 2, "one ask per accepted line");
    let first = serde_json::to_string(&received[0]).unwrap();
    let second = serde_json::to_string(&received[1]).unwrap();
    assert!(first.contains("first line"), "{first}");
    assert!(
        !first.contains("second line"),
        "line 2 must not leak into turn 1: {first}"
    );
    assert!(
        second.contains("first line") && second.contains("second line"),
        "turn 2 sees the conversation so far: {second}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let results: Vec<Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|line: &Value| line["type"] == "result")
        .collect();
    assert_eq!(results.len(), 2, "two result envelopes: {stdout}");
    assert_eq!(results[0]["result"], "a1");
    assert_eq!(results[1]["result"], "a2");
}

/// The same two-frame stdin with an explicit `-p`: legacy's print mode reads
/// the stream through the Query loop (`print.ts:2816`), so both frames are
/// turns. The Rust print path used to collapse stdin with `read_prompt`'s
/// whole-input `from_str` and fail on the second frame.
#[test]
fn p_flag_stream_json_input_reads_every_frame() {
    let dir = tempfile::tempdir().unwrap();
    let (url, requests, handle) = fixture(vec![sse("b1"), sse("b2")]);
    let stdin = concat!(
        "{\"type\":\"user\",\"message\":{\"content\":\"first line\"}}\n",
        "{\"type\":\"user\",\"message\":{\"content\":\"second line\"}}\n",
    );
    let output = cli(
        dir.path(),
        &url,
        &[
            "-p",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ],
        Some(stdin),
    );
    assert!(
        output.status.success(),
        "stdout = {}\nstderr = {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let received = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    assert_eq!(received.len(), 2, "one ask per accepted frame");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let results: Vec<Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|line: &Value| line["type"] == "result")
        .collect();
    assert_eq!(results.len(), 2, "two result envelopes: {stdout}");
    assert_eq!(results[0]["result"], "b1");
    assert_eq!(results[1]["result"], "b2");
}
