//! Synthetic, network-free probes for the local hot paths reported by this
//! lane. The probes are tests rather than Criterion targets because this
//! package is a single binary crate: an external benchmark target cannot see
//! the crate's private modules without duplicating them.
//!
//! Run with:
//!
//! ```text
//! cargo test --bin codeness --features hot-path-probes perf::hot_paths -- --nocapture
//! ```
//!
//! Each probe builds its fixture before timing, warms once, then prints the
//! median of a few runs. The assertions pin the semantic result; the printed
//! numbers are the baseline/after comparison. No network, credentials, paid
//! calls, or provider fixtures are involved.

use sha2::Digest;
use std::hint::black_box;
use std::time::{Duration, Instant};

use crate::api::{
    ContentBlock, RichMessage, normalize_tool_input_for_api, normalize_tool_inputs_for_api,
};
use crate::attachments::{
    FileState, FileStateCache, ReminderEnv, TurnMessage, collect_recent_successful_tools,
    get_task_reminder_attachments, get_todo_reminder_attachments, turn_messages_from_rich_history,
};
use crate::collapse_read_search::{
    AssistantBody, AssistantContent, FrameCollapseEnv, Fullscreen, RenderableMessage,
    collapse_read_search_groups,
};
use crate::compact::{EstimatorBlock, estimate_message_tokens, rough_token_count};
use crate::context_breakdown::{
    BreakdownBlock, BreakdownMessage, MessageRole, approximate_message_breakdown,
};
use crate::streaming_tool_executor::{
    Completion, InterruptBehavior, StreamingToolExecutor, ToolSpec,
};
use crate::tools::{ToolCall, ToolResult, tool_result_budget};

fn build_mode() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

fn percentile_sorted(samples: &[Duration], percentile: usize) -> Duration {
    assert!(!samples.is_empty());
    let rank = (samples.len() * percentile).div_ceil(100);
    samples[rank.saturating_sub(1).min(samples.len() - 1)]
}

fn measure(name: &str, iterations: usize, mut operation: impl FnMut()) {
    black_box(operation());
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        operation();
        samples.push(started.elapsed());
    }
    samples.sort_unstable();
    let median = samples[samples.len() / 2];
    let p95 = percentile_sorted(&samples, 95);
    eprintln!(
        "PERF {name}: mode={} p50={:?} p95={:?} min={:?} max={:?} iterations={iterations}",
        build_mode(),
        median,
        p95,
        samples[0],
        samples[samples.len() - 1]
    );
}

fn tool_use(id: String, name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse(ToolCall {
        id,
        name: name.to_owned(),
        input,
    })
}

fn tool_result(id: String, content: &str) -> ContentBlock {
    ContentBlock::ToolResult(ToolResult::success(id, content))
}

#[test]
fn bench_cli_startup_parse() {
    let argv = vec![
        "codeness".to_owned(),
        "-p".to_owned(),
        "synthetic startup probe".to_owned(),
        "--model".to_owned(),
        "claude-sonnet-4-5".to_owned(),
    ];
    assert!(crate::cli_args::parse_with_explicit(&argv).is_ok());
    measure("cli_startup_parse", 100, || {
        let _ = black_box(crate::cli_args::parse_with_explicit(black_box(&argv)));
    });
}

#[test]
fn bench_token_estimation() {
    let messages: Vec<Vec<EstimatorBlock>> = (0..2_000)
        .map(|index| {
            vec![
                EstimatorBlock::Text("x".repeat(512)),
                EstimatorBlock::ToolUse {
                    name: "Read".to_owned(),
                    input: serde_json::json!({
                        "file_path": format!("E:\\repo\\file-{index}.rs"),
                        "offset": index,
                        "limit": 2000
                    }),
                },
                EstimatorBlock::ToolResult(Some(crate::compact::ToolResultContent::Text(
                    "y".repeat(2048),
                ))),
            ]
        })
        .collect();
    let expected = estimate_message_tokens(&messages);
    assert!(expected > 0);
    measure("token_estimation_2k_messages", 10, || {
        assert_eq!(
            black_box(estimate_message_tokens(black_box(&messages))),
            expected
        );
    });
}

#[test]
fn bench_rough_token_count_ascii() {
    let ascii = "x".repeat(1 << 20);
    let expected = 1 << 18;
    assert_eq!(rough_token_count(&ascii), expected);
    measure("rough_token_count_ascii_1m", 50, || {
        assert_eq!(black_box(rough_token_count(black_box(&ascii))), expected);
    });
}

#[test]
fn bench_context_breakdown_scan() {
    let mut messages = Vec::with_capacity(8_000);
    for index in 0..4_000 {
        let id = format!("call-{index}");
        messages.push(BreakdownMessage::blocks(
            MessageRole::Assistant,
            vec![BreakdownBlock::ToolUse {
                id: id.clone(),
                name: "Read".to_owned(),
                input: serde_json::json!({"file_path": format!("/file-{index}.rs")}),
            }],
        ));
        messages.push(BreakdownMessage::blocks(
            MessageRole::User,
            vec![BreakdownBlock::ToolResult {
                tool_use_id: Some(id),
                content: Some(serde_json::Value::String("z".repeat(256))),
            }],
        ));
    }
    let expected = approximate_message_breakdown(&messages);
    assert_eq!(expected.tool_calls_by_type.len(), 1);
    assert!(expected.tool_calls_by_type[0].result_tokens > 0);
    measure("context_breakdown_4k_results", 5, || {
        black_box(approximate_message_breakdown(black_box(&messages)));
    });
}

#[test]
fn bench_tool_result_budget_scan() {
    let mut messages = Vec::with_capacity(2_000);
    for group in 0..1_000 {
        let mut uses = Vec::with_capacity(8);
        let mut results = Vec::with_capacity(8);
        for offset in 0..8 {
            let id = format!("tool-{group}-{offset}");
            uses.push(tool_use(
                id.clone(),
                "Bash",
                serde_json::json!({"command": "true"}),
            ));
            results.push(tool_result(id, "0123456789abcdef"));
        }
        messages.push(RichMessage {
            role: "assistant".to_owned(),
            content: uses,
            is_meta: None,
        });
        messages.push(RichMessage {
            role: "user".to_owned(),
            content: results,
            is_meta: None,
        });
    }
    let skip = tool_result_budget::skip_tool_names(&["Read"]);
    let expected_candidates = 8_000;
    measure("tool_result_budget_8k_results", 5, || {
        let mut state = tool_result_budget::create_content_replacement_state();
        let report = tool_result_budget::enforce_tool_result_budget(
            &mut messages,
            &mut state,
            &skip,
            200_000,
            None,
        );
        assert_eq!(report.messages_over_budget, 0);
        assert_eq!(state.seen_ids.len(), expected_candidates);
    });
}

#[test]
fn bench_attachment_recent_tool_scan() {
    let mut history = Vec::with_capacity(8_001);
    for index in 0..4_000 {
        let id = format!("recent-{index}");
        history.push(TurnMessage::assistant_tool_use(&id, "Read"));
        history.push(TurnMessage::tool_result(&id, false));
    }
    history.push(TurnMessage::human("latest"));
    let last = history.last().expect("human turn");
    assert_eq!(
        collect_recent_successful_tools(&history, Some(last)),
        vec!["Read".to_owned()]
    );
    measure("attachment_recent_tools_4k", 3, || {
        black_box(collect_recent_successful_tools(
            black_box(&history),
            Some(last),
        ));
    });
}

#[test]
fn bench_attachment_reminder_scans() {
    let mut history = Vec::with_capacity(20_000);
    for index in 0..20_000 {
        history.push(TurnMessage::assistant_tool_use(
            &format!("scan-{index}"),
            "Read",
        ));
    }
    let env = ReminderEnv {
        has_todo_write: true,
        has_task_update: true,
        todo_v2_enabled: true,
        ..ReminderEnv::default()
    };
    let todos = serde_json::Value::Array(Vec::new());
    let tasks: Vec<serde_json::Value> = Vec::new();
    let todo = get_todo_reminder_attachments(&history, &env, &todos);
    let task = get_task_reminder_attachments(&history, &env, &tasks);
    assert_eq!(todo.len(), 1);
    assert_eq!(task.len(), 1);
    measure("attachment_reminder_scans_20k", 20, || {
        black_box(get_todo_reminder_attachments(
            black_box(&history),
            black_box(&env),
            black_box(&todos),
        ));
        black_box(get_task_reminder_attachments(
            black_box(&history),
            black_box(&env),
            black_box(&tasks),
        ));
    });
}

#[test]
fn bench_tool_input_normalization_unchanged() {
    const CALLS: usize = 4_000;
    let input = serde_json::json!({
        "file_path": "/workspace/src/large_fixture.rs",
        "offset": 12_345,
        "limit": 2_000,
        "nested": {"payload": "x".repeat(2_048)},
    });
    let mut messages = vec![RichMessage {
        role: "assistant".to_owned(),
        content: (0..CALLS)
            .map(|index| tool_use(format!("unchanged-{index}"), "Read", input.clone()))
            .collect(),
        is_meta: None,
    }];
    let expected = serde_json::to_vec(&messages).unwrap();
    crate::api::normalize_tool_inputs_for_api(&mut messages);
    assert_eq!(serde_json::to_vec(&messages).unwrap(), expected);
    measure("tool_input_normalization_4k_unchanged", 10, || {
        normalize_tool_inputs_for_api(black_box(&mut messages));
        black_box(&messages);
    });
}

fn old_normalize_tool_inputs_clone_compare(messages: &mut [RichMessage]) {
    for message in messages.iter_mut().filter(|m| m.role == "assistant") {
        for block in &mut message.content {
            let ContentBlock::ToolUse(call) = block else {
                continue;
            };
            let input = normalize_tool_input_for_api(&call.name, &call.input);
            if input != call.input {
                call.input = input;
            }
        }
    }
}

#[test]
fn bench_tool_input_normalization_old_vs_in_place() {
    const SAMPLES: usize = 31;

    // 1) Unchanged large-history workload (4,000 Read calls with ~2 KiB payloads).
    const UNCHANGED_CALLS: usize = 4_000;
    let unchanged_input = serde_json::json!({
        "file_path": "/workspace/src/large_fixture.rs",
        "offset": 12_345,
        "limit": 2_000,
        "nested": {"payload": "x".repeat(2_048)},
    });
    let mut unchanged_messages = vec![RichMessage {
        role: "assistant".to_owned(),
        content: (0..UNCHANGED_CALLS)
            .map(|index| {
                tool_use(
                    format!("unchanged-{index}"),
                    "Read",
                    unchanged_input.clone(),
                )
            })
            .collect(),
        is_meta: None,
    }];
    let unchanged_bytes = serde_json::to_vec(&unchanged_messages).unwrap();
    let unchanged_sha256 = format!("{:x}", sha2::Sha256::digest(&unchanged_bytes));

    let mut old_check = unchanged_messages.clone();
    old_normalize_tool_inputs_clone_compare(&mut old_check);
    let mut new_check = unchanged_messages.clone();
    normalize_tool_inputs_for_api(&mut new_check);
    assert_eq!(serde_json::to_vec(&old_check).unwrap(), unchanged_bytes);
    assert_eq!(serde_json::to_vec(&new_check).unwrap(), unchanged_bytes);

    old_normalize_tool_inputs_clone_compare(black_box(&mut unchanged_messages));
    normalize_tool_inputs_for_api(black_box(&mut unchanged_messages));

    let mut old_unchanged = Vec::with_capacity(SAMPLES);
    let mut new_unchanged = Vec::with_capacity(SAMPLES);
    for index in 0..SAMPLES {
        if index % 2 == 0 {
            let started = Instant::now();
            old_normalize_tool_inputs_clone_compare(black_box(&mut unchanged_messages));
            old_unchanged.push(started.elapsed());

            let started = Instant::now();
            normalize_tool_inputs_for_api(black_box(&mut unchanged_messages));
            new_unchanged.push(started.elapsed());
        } else {
            let started = Instant::now();
            normalize_tool_inputs_for_api(black_box(&mut unchanged_messages));
            new_unchanged.push(started.elapsed());

            let started = Instant::now();
            old_normalize_tool_inputs_clone_compare(black_box(&mut unchanged_messages));
            old_unchanged.push(started.elapsed());
        }
    }
    old_unchanged.sort_unstable();
    new_unchanged.sort_unstable();
    let old_u_p50 = old_unchanged[SAMPLES / 2];
    let old_u_p95 = percentile_sorted(&old_unchanged, 95);
    let new_u_p50 = new_unchanged[SAMPLES / 2];
    let new_u_p95 = percentile_sorted(&new_unchanged, 95);
    eprintln!(
        "PERF tool_input_normalization_ab_unchanged: mode={} calls={} input_bytes={} input_sha256={} samples={} old_p50={:?} old_p95={:?} old_min={:?} old_max={:?} new_p50={:?} new_p95={:?} new_min={:?} new_max={:?} speedup_p50={:.2}x",
        build_mode(),
        UNCHANGED_CALLS,
        unchanged_bytes.len(),
        unchanged_sha256,
        SAMPLES,
        old_u_p50,
        old_u_p95,
        old_unchanged[0],
        old_unchanged[SAMPLES - 1],
        new_u_p50,
        new_u_p95,
        new_unchanged[0],
        new_unchanged[SAMPLES - 1],
        old_u_p50.as_secs_f64() / new_u_p50.as_secs_f64().max(1e-12),
    );

    // 2) Mixed mutating workload (2,000 tool calls across Read/Edit/ExitPlanMode + user turn).
    const MIXED_GROUPS: usize = 400;
    let payload_1k = "p".repeat(1_024);
    let mut mixed_template = Vec::with_capacity(MIXED_GROUPS + 1);
    mixed_template.push(RichMessage {
        role: "user".to_owned(),
        content: vec![tool_use(
            "user-preserved".to_owned(),
            "Edit",
            serde_json::json!({
                "file_path": "user.rs",
                "old_string": "keep",
                "edits": [],
            }),
        )],
        is_meta: None,
    });
    for group in 0..MIXED_GROUPS {
        mixed_template.push(RichMessage {
            role: "assistant".to_owned(),
            content: vec![
                tool_use(
                    format!("read-{group}"),
                    "Read",
                    serde_json::json!({
                        "file_path": format!("/workspace/src/mod_{group}.rs"),
                        "body": payload_1k,
                    }),
                ),
                tool_use(
                    format!("edit-resumed-{group}"),
                    "Edit",
                    serde_json::json!({
                        "file_path": format!("/workspace/src/edit_{group}.rs"),
                        "old_string": payload_1k,
                        "new_string": payload_1k,
                        "replace_all": false,
                        "edits": [{"start": 1, "end": 2}],
                        "tail": "🙂",
                    }),
                ),
                tool_use(
                    format!("edit-modern-{group}"),
                    "Edit",
                    serde_json::json!({
                        "file_path": format!("/workspace/src/modern_{group}.rs"),
                        "edits": [{"start": 1, "end": 2, "text": payload_1k}],
                    }),
                ),
                tool_use(
                    format!("exit-plan-{group}"),
                    "ExitPlanMode",
                    serde_json::json!({
                        "allowedPrompts": ["inspect"],
                        "plan": payload_1k,
                        "planFilePath": "plan.md",
                        "middle": group,
                        "after": {"emoji": "🙂"},
                    }),
                ),
                tool_use(
                    format!("edit-array-{group}"),
                    "Edit",
                    serde_json::json!(["non-object", group]),
                ),
            ],
            is_meta: None,
        });
    }
    let mixed_calls = MIXED_GROUPS * 5 + 1;
    let mixed_input_bytes = serde_json::to_vec(&mixed_template).unwrap();
    let mixed_sha256 = format!("{:x}", sha2::Sha256::digest(&mixed_input_bytes));

    let mut mixed_old_expected = mixed_template.clone();
    old_normalize_tool_inputs_clone_compare(&mut mixed_old_expected);
    let expected_bytes = serde_json::to_vec(&mixed_old_expected).unwrap();
    let mut mixed_new_actual = mixed_template.clone();
    normalize_tool_inputs_for_api(&mut mixed_new_actual);
    assert_eq!(
        serde_json::to_vec(&mixed_new_actual).unwrap(),
        expected_bytes
    );
    assert_ne!(expected_bytes, mixed_input_bytes);

    let mut old_mixed = Vec::with_capacity(SAMPLES);
    let mut new_mixed = Vec::with_capacity(SAMPLES);
    for index in 0..SAMPLES {
        let mut run_old = || {
            let mut work = mixed_template.clone();
            let started = Instant::now();
            old_normalize_tool_inputs_clone_compare(black_box(&mut work));
            old_mixed.push(started.elapsed());
            black_box(work);
        };
        let mut run_new = || {
            let mut work = mixed_template.clone();
            let started = Instant::now();
            normalize_tool_inputs_for_api(black_box(&mut work));
            new_mixed.push(started.elapsed());
            black_box(work);
        };
        if index % 2 == 0 {
            run_old();
            run_new();
        } else {
            run_new();
            run_old();
        }
    }
    old_mixed.sort_unstable();
    new_mixed.sort_unstable();
    let old_m_p50 = old_mixed[SAMPLES / 2];
    let old_m_p95 = percentile_sorted(&old_mixed, 95);
    let new_m_p50 = new_mixed[SAMPLES / 2];
    let new_m_p95 = percentile_sorted(&new_mixed, 95);
    eprintln!(
        "PERF tool_input_normalization_ab_mixed: mode={} calls={} input_bytes={} input_sha256={} samples={} old_p50={:?} old_p95={:?} old_min={:?} old_max={:?} new_p50={:?} new_p95={:?} new_min={:?} new_max={:?} speedup_p50={:.2}x",
        build_mode(),
        mixed_calls,
        mixed_input_bytes.len(),
        mixed_sha256,
        SAMPLES,
        old_m_p50,
        old_m_p95,
        old_mixed[0],
        old_mixed[SAMPLES - 1],
        new_m_p50,
        new_m_p95,
        new_mixed[0],
        new_mixed[SAMPLES - 1],
        old_m_p50.as_secs_f64() / new_m_p50.as_secs_f64().max(1e-12),
    );
}

#[test]
fn bench_turn_history_conversion() {
    let mut history = Vec::with_capacity(20_000);
    for index in 0..10_000 {
        history.push(RichMessage::user(format!("prompt {index}")));
        history.push(RichMessage {
            role: "assistant".to_owned(),
            content: vec![
                tool_use(
                    format!("call-{index}"),
                    "Read",
                    serde_json::json!({"file_path": format!("/file-{index}.rs")}),
                ),
                tool_result(format!("call-{index}"), "ok"),
            ],
            is_meta: None,
        });
    }
    let turns = turn_messages_from_rich_history(&history);
    assert_eq!(turns.len(), history.len());
    measure("turn_history_conversion_20k", 10, || {
        black_box(turn_messages_from_rich_history(black_box(&history)));
    });
}

#[test]
fn bench_tool_pairing_wide_turn() {
    const CALLS: usize = 4_000;
    let mut history = Vec::with_capacity(2);
    history.push(RichMessage {
        role: "assistant".to_owned(),
        content: (0..CALLS)
            .map(|index| tool_use(format!("pair-{index}"), "Read", serde_json::json!({})))
            .collect(),
        is_meta: None,
    });
    history.push(RichMessage {
        role: "user".to_owned(),
        content: (0..CALLS)
            .map(|index| tool_result(format!("pair-{index}"), "ok"))
            .collect(),
        is_meta: None,
    });
    let (repaired, repair) = crate::tool_pairing::ensure_tool_result_pairing(history);
    assert_eq!(repaired.len(), 2);
    assert!(!repair.any());
    history = repaired;
    measure("tool_pairing_4k_parallel", 10, || {
        let (repaired, repair) = crate::tool_pairing::ensure_tool_result_pairing(black_box(
            std::mem::take(&mut history),
        ));
        assert_eq!(repaired.len(), 2);
        assert!(!repair.any());
        history = repaired;
    });
}

#[test]
fn bench_streaming_executor_add_and_drain() {
    const TOOLS: usize = 2_000;
    let spec = ToolSpec {
        known: true,
        concurrency_safe: true,
        interrupt_behavior: InterruptBehavior::Block,
    };
    measure("streaming_executor_2k_add_start_drain", 5, || {
        let mut executor = StreamingToolExecutor::<()>::new();
        for index in 0..TOOLS {
            executor.add_tool(
                ToolCall {
                    id: format!("exec-{index}"),
                    name: "Read".to_owned(),
                    input: serde_json::json!({}),
                },
                spec,
            );
        }
        for _ in 0..TOOLS {
            let start = executor.start_ready_safe().expect("safe tool starts");
            executor.complete(Completion::new(
                start.id.clone(),
                ToolResult::success(&start.id, "ok"),
            ));
        }
        let drained = executor.finish();
        assert_eq!(drained.len(), TOOLS);
    });
}

#[test]
fn bench_collapse_read_search_grouping() {
    let messages: Vec<RenderableMessage> = (0..4_000)
        .map(|index| RenderableMessage::Assistant {
            uuid: format!("assistant-{index}"),
            timestamp: serde_json::Value::Null,
            message: AssistantBody {
                content: vec![AssistantContent {
                    r#type: "tool_use".to_owned(),
                    id: format!("read-{index}"),
                    name: "Read".to_owned(),
                    input: serde_json::json!({"file_path": format!("/file-{index}.rs")}),
                    text: String::new(),
                }],
            },
        })
        .collect();
    let env = FrameCollapseEnv::default();
    let outputs = collapse_read_search_groups(&messages, &env, Fullscreen(false));
    assert_eq!(outputs.len(), 1);
    assert!(matches!(
        outputs.first(),
        Some(crate::collapse_read_search::CollapseOutput::Group(group))
            if group.messages.len() == messages.len()
    ));
    measure("collapse_read_search_4k", 10, || {
        black_box(collapse_read_search_groups(
            black_box(&messages),
            black_box(&env),
            Fullscreen(false),
        ));
    });
}

#[test]
fn bench_file_state_cache_bounds() {
    let keys: Vec<String> = (0..5_000)
        .map(|index| format!("perf/cache-{index}.txt"))
        .collect();
    measure("file_state_cache_5k_sets_gets", 5, || {
        let mut cache = FileStateCache::new();
        for (index, key) in keys.iter().enumerate() {
            cache.set(
                key,
                FileState {
                    content: format!("{index:08}"),
                    timestamp: index as f64,
                    offset: None,
                    limit: None,
                    is_partial_view: None,
                },
            );
        }
        for key in &keys {
            black_box(cache.get(key));
        }
        assert_eq!(cache.len(), crate::attachments::READ_FILE_STATE_CACHE_SIZE);
    });
}

#[test]
fn hot_path_probe_duration_stays_bounded() {
    let started = Instant::now();
    let messages: Vec<Vec<EstimatorBlock>> = vec![vec![EstimatorBlock::Text("x".repeat(4096))]];
    black_box(estimate_message_tokens(&messages));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "a single small token estimate should not take a second"
    );
}

// Local-only Round 3 probes: this file is untracked and omitted from exports.
fn old_request_estimate_oracle(history: &[RichMessage]) -> i64 {
    let mut copied = history.to_vec();
    for message in &mut copied {
        if message.role == "system" {
            message.role = "user".into();
        }
    }
    crate::compact::estimate_rich_messages_tokens(&copied)
}

fn estimator_variant_grid(seed: usize) -> Vec<ContentBlock> {
    let text = [
        "",
        "a",
        "ab",
        "abc",
        "abcd",
        "abcde",
        "é",
        "🙂",
        "e\u{301}",
        "汉🙂\n",
    ][seed % 10];
    let mut structured_empty = ToolResult::success(format!("empty-{seed}"), "ignored fallback");
    structured_empty.content_blocks = Some(Vec::new());
    let mut structured = ToolResult::success(format!("structured-{seed}"), "ignored fallback");
    structured.content_blocks = Some(vec![
        serde_json::json!({"type":"text","text":text}),
        serde_json::json!({"type":"image","source":{"data":"AA=="}}),
        serde_json::json!({"type":"document","source":{"data":"AA=="}}),
        serde_json::json!({"type":"unknown","text":"ignored"}),
        serde_json::json!({"type":"text","text":null}),
    ]);
    let native = crate::api::ResponsesReasoningItem::received(&serde_json::json!({
        "type":"reasoning", "id":format!("rs-{seed}"),
        "encrypted_content":format!("fixture-{text}"),
        "summary":[{"type":"summary_text","text":text}],
    }))
    .unwrap();
    vec![
        ContentBlock::Text(text.into()),
        ContentBlock::Image(format!("data:image/png;base64,{text}")),
        ContentBlock::Document {
            media_type: "application/pdf".into(),
            data: text.into(),
        },
        tool_use(
            format!("use-{seed}"),
            "Read🙂",
            serde_json::json!({"path":text,"nested":[null,true,1,1.5,{"x":"汉🙂"}]}),
        ),
        tool_result(format!("result-{seed}"), text),
        tool_result(format!("empty-string-{seed}"), ""),
        ContentBlock::ToolResult(structured_empty),
        ContentBlock::ToolResult(structured),
        ContentBlock::ToolReferences {
            id: format!("refs-{seed}"),
            names: vec!["Read".into()],
        },
        ContentBlock::InstructionAttachment {
            path: "E:\\fixture\\MEMORY.md".into(),
            content: text.into(),
        },
        ContentBlock::Reasoning(text.into()),
        ContentBlock::ResponsesReasoning(native),
        ContentBlock::Thinking {
            thinking: text.into(),
            signature: "fixture-signature".into(),
        },
        ContentBlock::RedactedThinking { data: text.into() },
    ]
}

fn assert_request_estimator_conservation(history: &[RichMessage]) {
    let before = serde_json::to_vec(history).unwrap();
    let oracle = old_request_estimate_oracle(history);
    assert_eq!(
        crate::compact::estimate_request_messages_tokens(history),
        oracle
    );
    assert_eq!(crate::estimate_request_history_tokens(history), oracle);
    let countable: Vec<_> = history
        .iter()
        .filter(|m| matches!(m.role.as_str(), "user" | "assistant"))
        .cloned()
        .collect();
    assert_eq!(
        crate::compact::estimate_rich_messages_tokens(history),
        crate::compact::estimate_rich_messages_tokens(&countable)
    );
    assert_eq!(
        serde_json::to_vec(history).unwrap(),
        before,
        "history metadata/content changed"
    );
}

#[test]
fn request_estimator_equality_and_conservation() {
    let roles = ["user", "assistant", "system", "unknown", "developer", ""];
    let meta = [None, Some(false), Some(true)];
    let variant_count = estimator_variant_grid(0).len();
    assert_eq!(variant_count, 14);
    let mut cases = 1;
    assert_request_estimator_conservation(&[]);
    for seed in 0..10 {
        let variants = estimator_variant_grid(seed);
        for role in roles {
            for is_meta in meta {
                assert_request_estimator_conservation(&[RichMessage {
                    role: role.into(),
                    content: vec![],
                    is_meta,
                }]);
                cases += 1;
                for block in &variants {
                    assert_request_estimator_conservation(&[RichMessage {
                        role: role.into(),
                        content: vec![block.clone()],
                        is_meta,
                    }]);
                    cases += 1;
                }
            }
        }
    }
    // Deterministic bounded mixed histories exercise per-block rounding before
    // final padding, role filtering, and metadata permutations together.
    let mut rng = 0x8c612f540a9du64;
    for seed in 0..2048 {
        let variants = estimator_variant_grid(seed);
        let mut history = Vec::new();
        for index in 0..(seed % 13) {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let count = (rng as usize % variants.len()) + 1;
            let content = (0..count)
                .map(|n| variants[(index + n + seed) % variants.len()].clone())
                .collect();
            history.push(RichMessage {
                role: roles[rng as usize % roles.len()].into(),
                content,
                is_meta: meta[(rng >> 8) as usize % meta.len()],
            });
        }
        assert_request_estimator_conservation(&history);
        cases += 1;
    }
    for text in [
        "a", "ab", "abc", "abcd", "abcde", "abcdef", "é", "🙂", "🙂a", "e\u{301}", "汉🙂",
    ] {
        let units = text.encode_utf16().count() as i64;
        let raw = (2 * units + 4) / 8;
        let expected = (4 * raw + 2) / 3;
        let history = [RichMessage {
            role: "system".into(),
            content: vec![ContentBlock::Text(text.into())],
            is_meta: Some(true),
        }];
        assert_eq!(crate::compact::estimate_rich_messages_tokens(&history), 0);
        assert_eq!(
            crate::compact::estimate_request_messages_tokens(&history),
            expected,
            "UTF16 rounding mismatch"
        );
        cases += 1;
    }
    eprintln!(
        "EQUALITY request_estimator: cases={} all_content_variants={} roles=6 meta=3; parent/helper/oracle equal; serialized history unchanged; default omits system; UTF16 rounding pinned",
        cases, variant_count
    );
}

#[test]
fn request_estimator_large_history_perf() {
    let history: Vec<RichMessage> = (0..16)
        .map(|index| RichMessage {
            role: ["user", "system", "assistant", "unknown"][index % 4].into(),
            content: vec![
                ContentBlock::Text("x".repeat(256 * 1024)),
                ContentBlock::Image(format!("data:image/png;base64,{}", "A".repeat(128 * 1024))),
                ContentBlock::Document {
                    media_type: "application/pdf".into(),
                    data: "A".repeat(128 * 1024),
                },
                tool_result(format!("large-{index}"), &"y".repeat(256 * 1024)),
                ContentBlock::Thinking {
                    thinking: "汉🙂".repeat(37_449),
                    signature: "fixture-signature".into(),
                },
            ],
            is_meta: [None, Some(false), Some(true)][index % 3],
        })
        .collect();
    assert_request_estimator_conservation(&history);
    let input = serde_json::to_vec(&history).unwrap();
    assert!((15 * 1024 * 1024..18 * 1024 * 1024).contains(&input.len()));
    let input_sha256 = format!("{:x}", sha2::Sha256::digest(&input));
    let expected = old_request_estimate_oracle(&history);
    black_box(old_request_estimate_oracle(black_box(&history)));
    black_box(crate::compact::estimate_request_messages_tokens(black_box(
        &history,
    )));
    let mut old = Vec::new();
    let mut new = Vec::new();
    for index in 0..31 {
        let mut measure_old = || {
            let start = Instant::now();
            assert_eq!(
                black_box(old_request_estimate_oracle(black_box(&history))),
                expected
            );
            old.push(start.elapsed());
        };
        let mut measure_new = || {
            let start = Instant::now();
            assert_eq!(
                black_box(crate::compact::estimate_request_messages_tokens(black_box(
                    &history
                ))),
                expected
            );
            new.push(start.elapsed());
        };
        // Alternate first position to avoid consistently favoring one cache state.
        if index % 2 == 0 {
            measure_old();
            measure_new();
        } else {
            measure_new();
            measure_old();
        }
    }
    old.sort_unstable();
    new.sort_unstable();
    let old_p95 = percentile_sorted(&old, 95);
    let new_p95 = percentile_sorted(&new, 95);
    assert_eq!(serde_json::to_vec(&history).unwrap(), input);
    eprintln!(
        "PERF request_estimator_same_history: mode={} input_bytes={} input_sha256={} turns={} tokens={} samples=31 old_clone_relabel_p50={:?} old_p95={:?} old_min={:?} old_max={:?} new_borrowed_p50={:?} new_p95={:?} new_min={:?} new_max={:?} speedup_p50={:.3}x",
        build_mode(),
        input.len(),
        input_sha256,
        history.len(),
        expected,
        old[15],
        old_p95,
        old[0],
        old[30],
        new[15],
        new_p95,
        new[0],
        new[30],
        old[15].as_secs_f64() / new[15].as_secs_f64()
    );
}

struct BenchSha256Signer;

impl crate::api::RequestSigner for BenchSha256Signer {
    fn name(&self) -> &'static str {
        "bench-sha256-signer"
    }

    fn authorization(
        &self,
        request: &crate::api::SigningRequest<'_>,
        payload: &[u8],
    ) -> anyhow::Result<String> {
        let digest = format!("{:x}", sha2::Sha256::digest(payload));
        Ok(format!(
            "SIGV4-BENCH {}:{} {digest}",
            request.host, request.path
        ))
    }
}

fn bench_client_settings(
    format: crate::api::ApiFormat,
    base_url: &str,
    model: &str,
) -> crate::config::Settings {
    crate::config::Settings {
        api_format: format,
        provider: None,
        base_url: base_url.to_owned(),
        model: model.to_owned(),
        max_tokens: Some(4096),
        api_key: "sk-bench-fixture-not-a-secret".to_owned(),
        bearer_auth: false,
        headers: std::collections::BTreeMap::new(),
        config_dir: std::path::PathBuf::from("nonexistent-codeness-bench-config"),
        state_dir: std::path::PathBuf::from("nonexistent-codeness-bench-state"),
        data_dir: std::path::PathBuf::from("nonexistent-codeness-bench-data"),
    }
}

#[test]
fn request_prep_e2e_large_history_perf() {
    const TURNS: usize = 200;
    const SAMPLES: usize = 31;

    // Build a realistic 200-turn (~1+ MiB) clean tool-use conversation:
    // 1 system prompt + 1 opening user turn + 99 (assistant tool_use + user tool_result)
    // pairs + 1 final assistant/user exchange = 200 turns.
    let mut history: Vec<RichMessage> = Vec::with_capacity(TURNS + 1);
    history.push(RichMessage {
        role: "system".to_owned(),
        content: vec![ContentBlock::Text("s".repeat(16 * 1024))],
        is_meta: None,
    });
    history.push(RichMessage::user(
        "Audit the workspace hot paths and prepare a minimal optimization patch.",
    ));
    let file_chunk = "pub fn sample_line(x: usize) -> usize { x.wrapping_add(1) }\n".repeat(140);
    for turn in 0..99 {
        let id_a = format!("toolu_perf_{turn:03}_a");
        let id_b = format!("toolu_perf_{turn:03}_b");
        history.push(RichMessage {
            role: "assistant".to_owned(),
            content: vec![
                ContentBlock::Text(format!(
                    "Inspecting module {turn} for unnecessary allocations and clones."
                )),
                tool_use(
                    id_a.clone(),
                    "Read",
                    serde_json::json!({
                        "file_path": format!("/workspace/rust/module_{turn:03}.rs"),
                        "offset": turn * 50,
                        "limit": 200
                    }),
                ),
                tool_use(
                    id_b.clone(),
                    "Grep",
                    serde_json::json!({
                        "pattern": "request_with_source",
                        "path": format!("/workspace/rust/module_{turn:03}.rs")
                    }),
                ),
            ],
            is_meta: None,
        });
        history.push(RichMessage {
            role: "user".to_owned(),
            content: vec![
                tool_result(id_a, &file_chunk),
                tool_result(
                    id_b,
                    &format!(
                        "/workspace/rust/module_{turn:03}.rs:42: let wire = body.clone();\n{}",
                        "context_line\n".repeat(160)
                    ),
                ),
            ],
            is_meta: None,
        });
    }
    history.push(RichMessage {
        role: "assistant".to_owned(),
        content: vec![ContentBlock::Text(
            "Completed analysis across all 99 modules; ready to apply the patch.".to_owned(),
        )],
        is_meta: None,
    });
    assert_eq!(history.len(), TURNS + 1);

    let history_bytes = serde_json::to_vec(&history).unwrap().len();
    assert!(
        history_bytes >= 1024 * 1024,
        "expected >= 1 MiB history fixture, got {history_bytes} bytes"
    );

    let options = crate::api::RichOptions {
        tools: vec![
            crate::tools::ToolDefinition {
                name: "Read".to_owned(),
                description: "Read a file from disk.".to_owned(),
                function_description: None,
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file_path": {"type": "string"},
                        "offset": {"type": "integer"},
                        "limit": {"type": "integer"}
                    },
                    "required": ["file_path"]
                }),
                defer_loading: false,
                search_hint: None,
            },
            crate::tools::ToolDefinition {
                name: "Grep".to_owned(),
                description: "Search file contents with regex.".to_owned(),
                function_description: None,
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string"},
                        "path": {"type": "string"}
                    },
                    "required": ["pattern"]
                }),
                defer_loading: false,
                search_hint: None,
            },
        ],
        ..crate::api::RichOptions::default()
    };

    let run_ab = |label: &str, client: &crate::api::ApiClient| {
        let (old_bytes, old_auth) = client
            .prepare_rich_wire_bytes_old(&history, &options, true)
            .unwrap();
        let (new_bytes, new_auth) = client
            .prepare_rich_wire_bytes_fast(&history, &options, true)
            .unwrap();
        let old_sha256 = format!("{:x}", sha2::Sha256::digest(&old_bytes));
        let new_sha256 = format!("{:x}", sha2::Sha256::digest(&new_bytes));
        assert_eq!(
            old_sha256, new_sha256,
            "{label}: SHA-256 mismatch between old and new wire JSON"
        );
        assert_eq!(
            old_bytes, new_bytes,
            "{label}: byte-for-byte wire JSON mismatch"
        );
        assert_eq!(old_auth, new_auth, "{label}: authorization header mismatch");

        let mut old_samples = Vec::with_capacity(SAMPLES);
        let mut new_samples = Vec::with_capacity(SAMPLES);
        for index in 0..SAMPLES {
            let mut run_old = || {
                let start = Instant::now();
                let (bytes, _) = client
                    .prepare_rich_wire_bytes_old(black_box(&history), black_box(&options), true)
                    .unwrap();
                assert_eq!(bytes.len(), old_bytes.len());
                black_box(bytes);
                old_samples.push(start.elapsed());
            };
            let mut run_new = || {
                let start = Instant::now();
                let (bytes, _) = client
                    .prepare_rich_wire_bytes_fast(black_box(&history), black_box(&options), true)
                    .unwrap();
                assert_eq!(bytes.len(), new_bytes.len());
                black_box(bytes);
                new_samples.push(start.elapsed());
            };
            if index % 2 == 0 {
                run_old();
                run_new();
            } else {
                run_new();
                run_old();
            }
        }
        old_samples.sort_unstable();
        new_samples.sort_unstable();
        let old_p50 = old_samples[SAMPLES / 2];
        let old_p95 = percentile_sorted(&old_samples, 95);
        let new_p50 = new_samples[SAMPLES / 2];
        let new_p95 = percentile_sorted(&new_samples, 95);
        eprintln!(
            "PERF {label}: mode={} turns={TURNS} history_bytes={history_bytes} wire_bytes={} wire_sha256={new_sha256} samples={SAMPLES} old_p50={:?} old_p95={:?} old_min={:?} old_max={:?} new_p50={:?} new_p95={:?} new_min={:?} new_max={:?} speedup_p50={:.2}x",
            build_mode(),
            new_bytes.len(),
            old_p50,
            old_p95,
            old_samples[0],
            old_samples[SAMPLES - 1],
            new_p50,
            new_p95,
            new_samples[0],
            new_samples[SAMPLES - 1],
            old_p50.as_secs_f64() / new_p50.as_secs_f64().max(1e-12),
        );
    };

    let anthropic = crate::api::ApiClient::new_for_provider(
        bench_client_settings(
            crate::api::ApiFormat::Anthropic,
            "https://api.anthropic.com",
            "claude-sonnet-4-5",
        ),
        crate::api::ProviderKind::Anthropic,
    )
    .unwrap();
    run_ab("request_prep_e2e_large_history_anthropic", &anthropic);

    let bedrock = crate::api::ApiClient::new_for_provider(
        bench_client_settings(
            crate::api::ApiFormat::Anthropic,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
        ),
        crate::api::ProviderKind::Bedrock,
    )
    .unwrap()
    .with_test_signer(std::sync::Arc::new(BenchSha256Signer));
    run_ab("request_prep_e2e_large_history_bedrock_signed", &bedrock);
}
