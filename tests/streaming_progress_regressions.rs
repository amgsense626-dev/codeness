use super::*;
use serde_json::json;
use std::sync::atomic::AtomicUsize;

type Executor = StreamingToolExecutor<()>;

fn add<A>(executor: &mut StreamingToolExecutor<A>, id: &str, concurrency_safe: bool) {
    executor.add_tool(
        ToolCall {
            id: id.to_owned(),
            name: "Read".to_owned(),
            input: json!({"file_path": "synthetic"}),
        },
        ToolSpec {
            known: true,
            concurrency_safe,
            interrupt_behavior: InterruptBehavior::Block,
        },
    );
}

fn progress(id: &str, sequence: usize) -> ProgressMessage {
    ProgressMessage {
        tool_use_id: id.to_owned(),
        tool_name: "Read".to_owned(),
        elapsed_seconds: sequence as f64,
        mcp: Some(json!({"sequence": sequence, "message": "保留 payload"})),
    }
}

fn completion(id: &str, progress: Vec<ProgressMessage>) -> Completion<()> {
    let mut completion = Completion::new(id, ToolResult::success(id, "synthetic result"));
    completion.progress = progress;
    completion
}

fn assert_count<A>(executor: &StreamingToolExecutor<A>) {
    let actual: usize = executor
        .tools
        .iter()
        .map(|tool| tool.pending_progress.len())
        .sum();
    assert_eq!(executor.pending_progress_count, actual);
}

// The old full scan's observable output, without mutating the production
// queues. This also covers queues in yielded slots before yield_cursor.
fn pending_snapshot(executor: &Executor) -> Vec<ProgressMessage> {
    executor
        .tools
        .iter()
        .flat_map(|tool| tool.pending_progress.iter().cloned())
        .collect()
}

fn assert_progress<A: std::fmt::Debug>(
    message: Option<ExecutorMessage<A>>,
    expected: ProgressMessage,
) {
    match message {
        Some(ExecutorMessage::Progress(actual)) => assert_eq!(actual, expected),
        other => panic!("expected progress, got {other:?}"),
    }
}

fn assert_result(message: Option<ExecutorMessage<()>>, id: &str) {
    match message {
        Some(ExecutorMessage::Result { result, attachment }) => {
            assert_eq!(result, ToolResult::success(id, "synthetic result"));
            assert!(attachment.is_none());
        }
        other => panic!("expected result for {id}, got {other:?}"),
    }
}

// Deliberately not Clone: the production executor must move this nonempty
// caller-owned payload, keep it alive during progress drains, and hand it back
// exactly once. The shared counter also identifies the original attachment.
#[derive(Debug)]
struct PayloadAttachment {
    tool_id: String,
    bytes: Vec<u8>,
    drops: Arc<AtomicUsize>,
}

impl Drop for PayloadAttachment {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

type PayloadExecutor = StreamingToolExecutor<PayloadAttachment>;

const ATTACHMENT_BYTES: &[u8] = b"caller-owned\0\xff\nattachment";

fn payload_completion(
    id: &str,
    is_error: bool,
    drops: &Arc<AtomicUsize>,
) -> Completion<PayloadAttachment> {
    let content = format!("{id}: result payload 错误={is_error}\nsecond line\0tail");
    let mut result = if is_error {
        ToolResult::failure(id, content)
    } else {
        ToolResult::success(id, content)
    };
    // These are existing ToolResult fields, not harness-only extensions. Their
    // byte/value preservation is checked in memory, not via serialization.
    result.content_blocks = Some(vec![json!({
        "type": "text", "text": format!("{id}: structured payload 保留\n")
    })]);
    result.data = Some(json!({
        "tool_id": id, "is_error": is_error, "nested": {"bytes": [0, 127, 255]}
    }));
    let mut completion = Completion::new(id, result);
    completion.progress = vec![progress(id, 1), progress(id, 2)];
    completion.attachment = Some(PayloadAttachment {
        tool_id: id.to_owned(),
        bytes: ATTACHMENT_BYTES.to_vec(),
        drops: Arc::clone(drops),
    });
    completion
}

fn assert_attachment(attachment: &PayloadAttachment, id: &str, drops: &Arc<AtomicUsize>) {
    assert_eq!(attachment.tool_id, id);
    assert_eq!(attachment.bytes.as_slice(), ATTACHMENT_BYTES);
    assert!(Arc::ptr_eq(&attachment.drops, drops));
    assert_eq!(drops.load(Ordering::SeqCst), 0);
}

fn assert_payload_buffered(
    executor: &PayloadExecutor,
    expected: &ToolResult,
    drops: &Arc<AtomicUsize>,
) {
    let slot = executor.tool_index[&expected.id];
    let tool = &executor.tools[slot];
    assert_eq!(tool.status, ToolStatus::Completed);
    assert_eq!(tool.result.as_ref(), Some(expected));
    assert_attachment(
        tool.attachment.as_ref().expect("buffered attachment"),
        &expected.id,
        drops,
    );
    assert_eq!(executor.executing_total, 0);
    assert_eq!(executor.yielded_count(), 0);
    assert_count(executor);
}

fn take_payload_result(
    message: Option<ExecutorMessage<PayloadAttachment>>,
    expected: &ToolResult,
    drops: &Arc<AtomicUsize>,
) -> PayloadAttachment {
    match message {
        Some(ExecutorMessage::Result { result, attachment }) => {
            assert_eq!(&result, expected); // every real ToolResult field
            let attachment = attachment.expect("nonempty attachment must survive");
            assert_attachment(&attachment, &expected.id, drops);
            attachment
        }
        other => panic!(
            "expected result with attachment for {}, got {other:?}",
            expected.id
        ),
    }
}

fn assert_payload_consumed_once(
    executor: &mut PayloadExecutor,
    expected: &ToolResult,
    attachment: PayloadAttachment,
    drops: &Arc<AtomicUsize>,
) {
    let slot = executor.tool_index[&expected.id];
    assert_eq!(executor.tools[slot].status, ToolStatus::Yielded);
    assert!(executor.tools[slot].result.is_none());
    assert!(executor.tools[slot].attachment.is_none());
    assert_eq!(executor.yielded_count(), 1);
    for _ in 0..2 {
        assert!(executor.take_pending_progress().is_empty());
        assert!(executor.finish().is_empty());
        assert!(matches!(executor.next_action(), ExecutorAction::Done));
        assert!(executor.take_update().is_none());
        assert_eq!(executor.pending_progress_count, 0);
        assert_eq!(executor.yielded_count(), 1);
        assert_count(executor);
        assert_attachment(&attachment, &expected.id, drops);
    }
    drop(attachment);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert!(executor.finish().is_empty());
    assert!(matches!(executor.next_action(), ExecutorAction::Done));
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn pending_only_drains_keep_result_and_attachment_for_next_action_or_finish() {
    // Both completion ingress paths and both result consumers, for successes
    // and failures. No tool body or TTY throttle is executed.
    for is_error in [false, true] {
        for via_channel in [false, true] {
            for use_finish in [false, true] {
                let mut executor = PayloadExecutor::new();
                add(&mut executor, "payload", true);
                assert_eq!(executor.start_ready_safe().unwrap().id, "payload");
                let drops = Arc::new(AtomicUsize::new(0));
                let completion = payload_completion("payload", is_error, &drops);
                let expected = completion.result.clone();
                assert!(!expected.content.is_empty());
                assert_eq!(expected.is_error, is_error);
                assert_eq!(expected.error_flag, is_error.then_some(true));
                if via_channel {
                    executor.sender().send(completion).unwrap();
                    assert_eq!(executor.pending_progress_count, 0);
                } else {
                    executor.complete(completion);
                    assert_payload_buffered(&executor, &expected, &drops);
                }
                assert_eq!(
                    executor.take_pending_progress(),
                    vec![progress("payload", 1), progress("payload", 2)]
                );
                assert_payload_buffered(&executor, &expected, &drops);
                assert_eq!(executor.pending_progress_count, 0);
                // Repeated zero-count fast paths must not take either payload.
                for _ in 0..2 {
                    assert!(executor.take_pending_progress().is_empty());
                    assert_payload_buffered(&executor, &expected, &drops);
                }
                let message = if use_finish {
                    let mut messages = executor.finish().into_iter();
                    let message = messages.next();
                    assert!(messages.next().is_none());
                    message
                } else {
                    match executor.next_action() {
                        ExecutorAction::Update(message) => Some(message),
                        other => panic!("expected buffered result, got {other:?}"),
                    }
                };
                let attachment = take_payload_result(message, &expected, &drops);
                assert_payload_consumed_once(&mut executor, &expected, attachment, &drops);
                drop(executor);
                assert_eq!(drops.load(Ordering::SeqCst), 1);
            }
        }
    }
}

#[test]
fn completion_payload_survives_progress_updates_and_is_yielded_once() {
    for is_error in [false, true] {
        for via_channel in [false, true] {
            for use_finish in [false, true] {
                let mut executor = PayloadExecutor::new();
                add(&mut executor, "payload", true);
                assert_eq!(executor.start_ready_safe().unwrap().id, "payload");
                let drops = Arc::new(AtomicUsize::new(0));
                let completion = payload_completion("payload", is_error, &drops);
                let expected = completion.result.clone();
                if via_channel {
                    executor.sender().send(completion).unwrap();
                } else {
                    executor.complete(completion);
                }
                let message = if use_finish {
                    // finish itself must fold the completion channel and return
                    // both progress frames before the untouched result payload.
                    let mut messages = executor.finish().into_iter();
                    assert_progress(messages.next(), progress("payload", 1));
                    assert_progress(messages.next(), progress("payload", 2));
                    let message = messages.next();
                    assert!(messages.next().is_none());
                    message
                } else {
                    for sequence in 1..=2 {
                        match executor.next_action() {
                            ExecutorAction::Update(message) => {
                                assert_progress(Some(message), progress("payload", sequence));
                            }
                            other => panic!("expected progress, got {other:?}"),
                        }
                        assert_eq!(executor.pending_progress_count, 2 - sequence);
                        assert_payload_buffered(&executor, &expected, &drops);
                    }
                    match executor.next_action() {
                        ExecutorAction::Update(message) => Some(message),
                        other => panic!("expected result after progress, got {other:?}"),
                    }
                };
                let attachment = take_payload_result(message, &expected, &drops);
                assert_payload_consumed_once(&mut executor, &expected, attachment, &drops);
                drop(executor);
                assert_eq!(drops.load(Ordering::SeqCst), 1);
            }
        }
    }
}

#[test]
fn empty_polls_behind_queued_exclusive_do_not_visit_tool_slots() {
    for size in [1, 16, 128, 1024] {
        let mut executor = Executor::new();
        let mut reference_scan_visits = 0;
        for slot in 0..size {
            add(&mut executor, &format!("tool-{slot}"), slot != 0);
            assert!(executor.start_ready_safe().is_none());
            // Operation-count reference for the old unconditional scan. This
            // is not a timing benchmark and does not execute tool bodies.
            for tool in &executor.tools {
                reference_scan_visits += 1;
                assert!(tool.pending_progress.is_empty());
            }
            assert!(executor.take_pending_progress().is_empty());
            assert_count(&executor);
        }
        assert_eq!(reference_scan_visits, size * (size + 1) / 2);
        assert_eq!(executor.pending_progress_scan_visits, 0);
        assert_eq!(executor.executing_total, 0);
        assert_eq!(executor.yielded_count(), 0);
        assert!(
            executor
                .tools
                .iter()
                .all(|tool| tool.status == ToolStatus::Queued)
        );
        match executor.next_action() {
            ExecutorAction::Start(start) => assert_eq!(start.id, "tool-0"),
            other => panic!("the exclusive call must remain queued until requested: {other:?}"),
        }
    }
}

#[test]
fn pending_drain_keeps_arrival_order_fifo_and_payload_without_starting_calls() {
    let mut executor = Executor::new();
    add(&mut executor, "a", false);
    add(&mut executor, "b", true);
    add(&mut executor, "c", true);
    executor.push_progress(progress("c", 1));
    executor.push_progress(progress("b", 1));
    executor.apply_progress(progress("a", 1));
    executor.push_progress(progress("b", 2));
    executor.apply_progress(progress("a", 2));
    assert_count(&executor);
    assert_eq!(executor.pending_progress_count, 5);
    assert_eq!(
        executor.take_pending_progress(),
        vec![
            progress("a", 1),
            progress("a", 2),
            progress("b", 1),
            progress("b", 2),
            progress("c", 1),
        ]
    );
    assert_count(&executor);
    assert_eq!(executor.pending_progress_scan_visits, 3);
    assert!(executor.take_pending_progress().is_empty());
    assert_eq!(executor.pending_progress_scan_visits, 3);
    assert!(executor.start_ready_safe().is_none());
    assert_eq!(executor.executing_total, 0);
    assert_eq!(executor.yielded_count(), 0);
    assert!(
        executor
            .tools
            .iter()
            .all(|tool| tool.status == ToolStatus::Queued)
    );
}

#[test]
fn all_enqueue_routes_and_both_consumers_keep_an_exact_count() {
    let mut executor = Executor::new();
    add(&mut executor, "a", true);
    add(&mut executor, "b", true);
    assert_eq!(executor.start_ready_safe().unwrap().id, "a");
    assert_eq!(executor.start_ready_safe().unwrap().id, "b");
    executor.push_progress(progress("a", 1));
    executor.apply_progress(progress("b", 1));
    // Use the real reporter's sender, but bypass the unrelated TTY throttle.
    executor
        .progress_reporter("a", "Read")
        .tx
        .send(progress("a", 2))
        .unwrap();
    executor
        .sender()
        .send(completion("b", vec![progress("b", 2), progress("b", 3)]))
        .unwrap();
    assert_eq!(executor.pending_progress_count, 2); // channels are not applied yet
    assert_count(&executor);
    assert!(executor.start_ready_safe().is_none()); // folds in both channels
    assert_eq!(executor.pending_progress_count, 5);
    assert_count(&executor);
    assert_progress(executor.take_update(), progress("a", 1));
    assert_eq!(executor.pending_progress_count, 4);
    assert_eq!(
        executor.take_pending_progress(),
        vec![
            progress("a", 2),
            progress("b", 1),
            progress("b", 2),
            progress("b", 3),
        ]
    );
    assert_count(&executor);
    assert_eq!(executor.status("b"), Some(ToolStatus::Completed));
    assert_result(executor.take_update(), "b");
    executor.complete(completion("a", vec![progress("a", 3)]));
    assert_eq!(executor.pending_progress_count, 1);
    let mut messages = executor.finish().into_iter();
    assert_progress(messages.next(), progress("a", 3));
    assert_result(messages.next(), "a");
    assert!(messages.next().is_none());
    assert_count(&executor);
    assert_eq!(executor.pending_progress_count, 0);
    assert_eq!(executor.yielded_count(), 2);
}

#[test]
fn zero_fast_path_still_applies_live_and_completion_channels() {
    let mut executor = Executor::new();
    add(&mut executor, "a", true);
    assert_eq!(executor.start_ready_safe().unwrap().id, "a");
    executor
        .progress_reporter("a", "Read")
        .tx
        .send(progress("a", 1))
        .unwrap();
    executor
        .sender()
        .send(completion("a", vec![progress("a", 2)]))
        .unwrap();
    assert_eq!(executor.pending_progress_count, 0);
    assert_eq!(
        executor.take_pending_progress(),
        vec![progress("a", 1), progress("a", 2)]
    );
    assert_count(&executor);
    assert_eq!(executor.status("a"), Some(ToolStatus::Completed));
    assert_result(executor.take_update(), "a");
    assert!(executor.take_pending_progress().is_empty());
    assert_eq!(executor.pending_progress_scan_visits, 1);
}

#[test]
fn next_action_consumes_progress_count_before_yielding_the_result() {
    let mut executor = Executor::new();
    add(&mut executor, "a", true);
    assert_eq!(executor.start_ready_safe().unwrap().id, "a");
    executor.complete(completion("a", vec![progress("a", 1), progress("a", 2)]));
    for sequence in 1..=2 {
        match executor.next_action() {
            ExecutorAction::Update(message) => {
                assert_progress(Some(message), progress("a", sequence));
            }
            other => panic!("expected progress, got {other:?}"),
        }
        assert_eq!(executor.pending_progress_count, 2 - sequence);
        assert_count(&executor);
    }
    match executor.next_action() {
        ExecutorAction::Update(message) => assert_result(Some(message), "a"),
        other => panic!("expected result, got {other:?}"),
    }
    assert!(matches!(executor.next_action(), ExecutorAction::Done));
    assert!(executor.take_pending_progress().is_empty());
    assert_eq!(executor.pending_progress_scan_visits, 0);
}

#[test]
fn rejected_and_late_progress_preserve_the_existing_producer_rules() {
    let mut executor = Executor::new();
    add(&mut executor, "a", true);
    executor.push_progress(progress("unknown", 1));
    executor.apply_progress(progress("unknown", 1));
    executor.complete(completion("a", vec![progress("a", 99)])); // not started
    assert_eq!(executor.pending_progress_count, 0);
    assert_eq!(executor.start_ready_safe().unwrap().id, "a");
    executor.complete(completion("unknown", vec![progress("a", 99)]));
    executor.complete(completion("a", vec![]));
    executor.complete(completion("a", vec![progress("a", 99)])); // duplicate
    executor.apply_progress(progress("a", 99)); // completed live tick
    executor
        .progress_reporter("a", "Read")
        .tx
        .send(progress("a", 99))
        .unwrap();
    assert!(executor.take_pending_progress().is_empty());
    assert_eq!(executor.pending_progress_count, 0);
    executor.push_progress(progress("a", 1)); // direct pushes still accept completed calls
    assert_progress(executor.take_update(), progress("a", 1));
    assert_result(executor.take_update(), "a");
    assert!(executor.take_update().is_none()); // advance yield_cursor beyond a
    executor.apply_progress(progress("a", 99)); // yielded live tick
    executor.push_progress(progress("a", 2)); // direct pushes also accept yielded calls
    assert_eq!(executor.pending_progress_count, 1);
    assert_eq!(executor.take_pending_progress(), vec![progress("a", 2)]);
    assert_count(&executor);
    assert_eq!(executor.pending_progress_count, 0);
}

#[test]
fn exclusive_update_barrier_and_pending_only_drain_remain_distinct() {
    let mut executor = Executor::new();
    add(&mut executor, "exclusive", false);
    add(&mut executor, "safe", true);
    assert!(matches!(executor.next_action(), ExecutorAction::Start(_)));
    executor.push_progress(progress("safe", 1));
    assert!(executor.take_update().is_none()); // executing exclusive blocks later updates
    assert_eq!(executor.pending_progress_count, 1);
    assert_eq!(executor.take_pending_progress(), vec![progress("safe", 1)]);
    assert_count(&executor);
    assert!(executor.start_ready_safe().is_none());
    assert_eq!(executor.status("safe"), Some(ToolStatus::Queued));
    executor.complete(completion("exclusive", vec![]));
    assert_result(executor.take_update(), "exclusive");
    assert_eq!(executor.start_ready_safe().unwrap().id, "safe");
}

#[test]
fn discard_suppresses_all_output_without_corrupting_retained_queue_counts() {
    let mut executor = Executor::new();
    add(&mut executor, "a", true);
    add(&mut executor, "exclusive", false);
    let started = executor.start_ready_safe().unwrap();
    executor.push_progress(progress("a", 1));
    executor.discard();
    assert!(started.abort.load(Ordering::SeqCst));
    executor.push_progress(progress("exclusive", 1));
    executor
        .progress_reporter("a", "Read")
        .tx
        .send(progress("a", 2))
        .unwrap();
    executor
        .sender()
        .send(completion("a", vec![progress("a", 3)]))
        .unwrap();
    assert!(executor.take_pending_progress().is_empty());
    assert_count(&executor); // discard suppresses queues; it does not clear them
    assert_eq!(executor.pending_progress_count, 4);
    assert_eq!(executor.pending_progress_scan_visits, 0);
    assert!(executor.start_ready_safe().is_none());
    assert!(executor.finish().is_empty());
    assert!(matches!(executor.next_action(), ExecutorAction::Done));
    assert_eq!(executor.yielded_count(), 0);
    assert_eq!(executor.status("exclusive"), Some(ToolStatus::Queued));
    assert_count(&executor);
}

#[test]
fn generated_operation_sequences_preserve_the_queue_sum_invariant() {
    // Deterministic property-style coverage without a new test dependency.
    for seed in [1_u64, 7, 29, 113] {
        let mut state = seed;
        let mut executor = Executor::new();
        for slot in 0..12 {
            add(&mut executor, &format!("tool-{slot}"), slot % 4 != 3);
        }
        for step in 0..1024 {
            if step % 32 == 0 {
                let slot = executor.tools.len();
                add(&mut executor, &format!("tool-{slot}"), slot % 4 != 3);
            }
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let id = format!(
                "tool-{}",
                (state >> 32) as usize % (executor.tools.len() + 2)
            );
            if step == 900 {
                executor.discard();
            }
            match (state >> 16) % 10 {
                0 => executor.push_progress(progress(&id, step)),
                1 => executor.apply_progress(progress(&id, step)),
                2 => executor.complete(completion(&id, vec![progress(&id, step)])),
                3 => {
                    if executor.discarded {
                        assert!(executor.finish().is_empty());
                    } else {
                        let _ = executor.take_update();
                    }
                }
                4 => {
                    executor.drain_live_progress();
                    let expected = if executor.discarded {
                        Vec::new()
                    } else {
                        pending_snapshot(&executor)
                    };
                    assert_eq!(executor.take_pending_progress(), expected);
                }
                5 => {
                    let _ = executor.start_ready_safe();
                }
                6 => {
                    executor
                        .progress_reporter(&id, "Read")
                        .tx
                        .send(progress(&id, step))
                        .unwrap();
                    assert_count(&executor); // unapplied channel frames do not count
                    executor.drain_live_progress();
                }
                7 => {
                    executor
                        .sender()
                        .send(completion(&id, vec![progress(&id, step)]))
                        .unwrap();
                    let _ = executor.finish();
                }
                8 => {
                    if step >= 700 {
                        executor.cancel();
                    } else {
                        let _ = executor.start_next();
                    }
                }
                _ => {
                    if step < 800 {
                        let _ = executor.start_ready_safe();
                    } else if step % 2 == 0 {
                        executor.stop_queued("synthetic protocol failure");
                    } else {
                        executor.cancel_and_preserve_started("synthetic cancellation");
                    }
                }
            }
            assert_count(&executor);
        }
    }
}
