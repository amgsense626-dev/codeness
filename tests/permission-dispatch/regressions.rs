//! Production `Permissions -> tool_loop` suppression and approval boundary
//! regressions.
//!
//! Every test drives real policy evaluation (`Permissions`, `PermissionMode`,
//! `resolve_hook_permission_for_call`) and real dispatcher entry points
//! (`dispatch_call`, `dispatch_call_with_approval`, `dispatch_calls_with`,
//! `dispatch_call_with_permission_prompt`, `dispatch_call_via_sdk_permission`,
//! `normalize_results`) with a synthetic side-effect closure. No real shell,
//! filesystem, network, or MCP subprocess side effects are executed.

use super::*;
use crate::{
    hooks::{HookPermissionResult, PermissionBehavior},
    mcp::McpRegistry,
    permission_prompt::{ABORTED_MESSAGE, CanUseToolError},
    permissions::{
        ApprovalOutcome, DecisionReason, PathAccess, PathSafetyBlock, PathSafetyPattern,
        PermissionAskDetails, PermissionContext, PermissionMode, PermissionOutcome, PermissionRule,
        PermissionRuleBehavior, PermissionRuleSource, Permissions, REJECT_MESSAGE,
        auto_reject_message, dont_ask_reject_message, resolve_hook_permission_for_call,
        tool_denied_message,
    },
    structured_io::{PermissionPromptResult, RequestFailure},
    tools::{ToolCall, ToolResult},
};
use serde_json::{Map, Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

fn tool_call(id: &str, name: &str, input: Value) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        input,
    }
}

fn read_call(id: &str, path: &str) -> ToolCall {
    tool_call(id, "Read", json!({ "file_path": path }))
}

fn write_call(id: &str, path: &str) -> ToolCall {
    tool_call(
        id,
        "Write",
        json!({ "file_path": path, "content": "synthetic-payload" }),
    )
}

fn bash_call(id: &str, command: &str) -> ToolCall {
    tool_call(id, "Bash", json!({ "command": command }))
}

struct SideEffectRecorder {
    invocations: AtomicUsize,
    recorded: Mutex<Vec<ToolCall>>,
}

impl SideEffectRecorder {
    fn new() -> Self {
        Self {
            invocations: AtomicUsize::new(0),
            recorded: Mutex::new(Vec::new()),
        }
    }

    fn execute_ok(&self, call: &ToolCall) -> ToolResult {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        self.recorded
            .lock()
            .expect("recorder lock")
            .push(call.clone());
        ToolResult::success(call.id.clone(), format!("ran:{}", call.name))
    }

    fn count(&self) -> usize {
        self.invocations.load(Ordering::SeqCst)
    }

    fn calls(&self) -> Vec<ToolCall> {
        self.recorded.lock().expect("recorder lock").clone()
    }
}

#[test]
fn denied_rule_suppresses_side_effect_and_renders_legacy_text() {
    let permissions = Permissions::default().with_permission_rules([PermissionRule {
        source: PermissionRuleSource::Command,
        behavior: PermissionRuleBehavior::Deny,
        rule: "Read(secret/**)".to_owned(),
    }]);
    let call = read_call("call-deny-1", "secret/token.txt");
    let recorder = SideEffectRecorder::new();

    let dispatched = dispatch_call(&call, &permissions, &PermissionContext::default(), |c| {
        recorder.execute_ok(c)
    });

    assert_eq!(recorder.count(), 0);
    assert_eq!(dispatched.status, DispatchStatus::Denied);
    assert!(!dispatched.status.was_executed());
    assert!(!dispatched.is_success());
    assert!(dispatched.result.is_error);
    assert_eq!(dispatched.result.id, "call-deny-1");
    assert_eq!(dispatched.result.content, tool_denied_message("Read"));
}

#[test]
fn plan_mode_denies_mutations_without_side_effects_and_allows_reads_once() {
    let mut permissions = Permissions::default();
    permissions.apply_mode(PermissionMode::Plan);

    let recorder = SideEffectRecorder::new();
    let write = write_call("plan-write", "notes.txt");
    let bash = bash_call("plan-bash", "echo hi");
    let read = read_call("plan-read", "README.md");

    let write_res = dispatch_call(&write, &permissions, &PermissionContext::default(), |c| {
        recorder.execute_ok(c)
    });
    let bash_res = dispatch_call(&bash, &permissions, &PermissionContext::default(), |c| {
        recorder.execute_ok(c)
    });
    let read_res = dispatch_call(&read, &permissions, &PermissionContext::default(), |c| {
        recorder.execute_ok(c)
    });

    assert_eq!(write_res.status, DispatchStatus::Denied);
    assert!(write_res.result.is_error);
    assert_eq!(bash_res.status, DispatchStatus::Denied);
    assert!(bash_res.result.is_error);

    assert_eq!(read_res.status, DispatchStatus::Completed);
    assert!(read_res.status.was_executed());
    assert!(read_res.is_success());
    assert!(!read_res.result.is_error);
    assert_eq!(read_res.result.content, "ran:Read");

    assert_eq!(recorder.count(), 1);
    assert_eq!(recorder.calls()[0].id, "plan-read");
}

#[test]
fn dont_ask_headless_mode_folds_ask_into_deny_without_side_effects() {
    let mut permissions = Permissions::default();
    permissions.apply_mode(PermissionMode::DontAsk);

    let call = write_call("headless-write", "out.txt");
    let decision = permissions.decide_call(&call, &PermissionContext::default());
    assert_eq!(decision.outcome(), PermissionOutcome::Deny);
    assert_eq!(decision.reason(), Some(DecisionReason::DontAsk));

    let recorder = SideEffectRecorder::new();
    let dispatched = dispatch_call(&call, &permissions, &PermissionContext::default(), |c| {
        recorder.execute_ok(c)
    });

    assert_eq!(recorder.count(), 0);
    assert_eq!(dispatched.status, DispatchStatus::Denied);
    assert!(!dispatched.status.was_executed());
    assert!(dispatched.result.is_error);
    assert_eq!(dispatched.result.content, dont_ask_reject_message("Write"));
}

#[test]
fn unknown_tool_is_suppressed_with_legacy_tool_use_error_wrapper() {
    let permissions = Permissions::default();
    let call = tool_call("unknown-1", "SyntheticGhostTool", json!({}));
    let recorder = SideEffectRecorder::new();

    let dispatched = dispatch_call(&call, &permissions, &PermissionContext::default(), |c| {
        recorder.execute_ok(c)
    });

    assert_eq!(recorder.count(), 0);
    assert_eq!(dispatched.status, DispatchStatus::UnknownTool);
    assert!(!dispatched.status.was_executed());
    assert!(dispatched.result.is_error);
    assert_eq!(
        dispatched.result.content,
        unknown_tool_message("SyntheticGhostTool")
    );
}

#[test]
fn unc_path_safety_block_suppresses_read_side_effect_for_approval() {
    let permissions = Permissions::default();
    let call = read_call("unc-read", r"\\synthetic-server\share\secret.txt");
    let decision = permissions.decide_call(&call, &PermissionContext::default());
    assert_eq!(decision.outcome(), PermissionOutcome::NeedsApproval);
    assert_eq!(
        decision.reason(),
        Some(DecisionReason::PathSafety(PathSafetyBlock {
            access: PathAccess::ReadFrom,
            pattern: PathSafetyPattern::UncPath,
        }))
    );

    let recorder = SideEffectRecorder::new();
    let dispatched = dispatch_call(&call, &permissions, &PermissionContext::default(), |c| {
        recorder.execute_ok(c)
    });

    assert_eq!(recorder.count(), 0);
    assert_eq!(dispatched.status, DispatchStatus::NeedsApproval);
    assert!(!dispatched.status.was_executed());
    assert!(dispatched.result.is_error);
    assert!(dispatched.result.content.contains("UNC path"));
}

#[test]
fn ask_rule_beats_allow_grant_and_restrict_list_denies_unlisted_tools() {
    let permissions = Permissions::default().with_permission_rules([
        PermissionRule {
            source: PermissionRuleSource::Command,
            behavior: PermissionRuleBehavior::Allow,
            rule: "Write".to_owned(),
        },
        PermissionRule {
            source: PermissionRuleSource::Command,
            behavior: PermissionRuleBehavior::Ask,
            rule: "Write".to_owned(),
        },
    ]);
    let write = write_call("ask-beats-allow", "guarded.txt");
    let recorder = SideEffectRecorder::new();

    let dispatched = dispatch_call(&write, &permissions, &PermissionContext::default(), |c| {
        recorder.execute_ok(c)
    });
    assert_eq!(recorder.count(), 0);
    assert_eq!(dispatched.status, DispatchStatus::NeedsApproval);
    assert!(!dispatched.status.was_executed());
    assert!(dispatched.result.is_error);

    let restricted = Permissions::with_tool_filters(Some(["Read"]), std::iter::empty::<&str>());
    let decision = restricted.decide_call(&write, &PermissionContext::default());
    assert_eq!(decision.outcome(), PermissionOutcome::Deny);
    assert_eq!(decision.reason(), Some(DecisionReason::Restricted));

    let restricted_res = dispatch_call(&write, &restricted, &PermissionContext::default(), |c| {
        recorder.execute_ok(c)
    });
    assert_eq!(recorder.count(), 0);
    assert_eq!(restricted_res.status, DispatchStatus::Denied);
    assert_eq!(restricted_res.result.content, tool_denied_message("Write"));
}

#[test]
fn allowed_call_executes_once_and_maps_tool_error_and_panic_boundaries() {
    let permissions = Permissions::default();

    let ok_call = read_call("ok-1", "src/lib.rs");
    let ok_recorder = SideEffectRecorder::new();
    let ok_res = dispatch_call(&ok_call, &permissions, &PermissionContext::default(), |c| {
        ok_recorder.execute_ok(c)
    });
    assert_eq!(ok_recorder.count(), 1);
    assert_eq!(ok_res.status, DispatchStatus::Completed);
    assert!(ok_res.status.was_executed());
    assert!(!ok_res.result.is_error);

    let fail_call = read_call("fail-1", "src/missing.rs");
    let fail_count = AtomicUsize::new(0);
    let fail_res = dispatch_call(
        &fail_call,
        &permissions,
        &PermissionContext::default(),
        |c| {
            fail_count.fetch_add(1, Ordering::SeqCst);
            ToolResult::failure(c.id.clone(), "synthetic failure")
        },
    );
    assert_eq!(fail_count.load(Ordering::SeqCst), 1);
    assert_eq!(fail_res.status, DispatchStatus::ExecutionFailed);
    assert!(fail_res.status.was_executed());
    assert!(fail_res.result.is_error);
    assert_eq!(fail_res.result.content, "synthetic failure");

    let panic_call = read_call("panic-1", "src/boom.rs");
    let panic_count = AtomicUsize::new(0);
    let panic_res = dispatch_call(
        &panic_call,
        &permissions,
        &PermissionContext::default(),
        |_c| {
            panic_count.fetch_add(1, Ordering::SeqCst);
            panic!("synthetic panic inside tool closure");
        },
    );
    assert_eq!(panic_count.load(Ordering::SeqCst), 1);
    assert_eq!(panic_res.status, DispatchStatus::ExecutionFailed);
    assert!(panic_res.status.was_executed());
    assert!(panic_res.result.is_error);
    assert_eq!(panic_res.result.content, "tool execution panicked");
}

#[test]
fn approval_boundary_handles_approved_rejected_and_unavailable_outcomes() {
    let permissions = Permissions::default();
    let call = write_call("ask-write", "file.txt");
    let decision = permissions.decide_call(&call, &PermissionContext::default());
    assert_eq!(decision.outcome(), PermissionOutcome::NeedsApproval);

    // Approved -> approver consulted once, side effect runs once.
    let approver_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let approved = dispatch_call_with_approval(
        &call,
        decision,
        |_| {
            approver_calls.fetch_add(1, Ordering::SeqCst);
            ApprovalOutcome::Approved
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(approver_calls.load(Ordering::SeqCst), 1);
    assert_eq!(recorder.count(), 1);
    assert_eq!(approved.status, DispatchStatus::Completed);
    assert!(!approved.result.is_error);

    // Rejected -> approver consulted once, side effect suppressed, REJECT_MESSAGE emitted.
    let approver_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let rejected = dispatch_call_with_approval(
        &call,
        decision,
        |_| {
            approver_calls.fetch_add(1, Ordering::SeqCst);
            ApprovalOutcome::Rejected
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(approver_calls.load(Ordering::SeqCst), 1);
    assert_eq!(recorder.count(), 0);
    assert_eq!(rejected.status, DispatchStatus::Denied);
    assert!(rejected.result.is_error);
    assert_eq!(rejected.result.content, REJECT_MESSAGE);

    // Unavailable (headless) -> approver consulted once, side effect suppressed,
    // stays NeedsApproval with legacy auto-reject message.
    let approver_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let unavailable = dispatch_call_with_approval(
        &call,
        decision,
        |_| {
            approver_calls.fetch_add(1, Ordering::SeqCst);
            ApprovalOutcome::Unavailable
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(approver_calls.load(Ordering::SeqCst), 1);
    assert_eq!(recorder.count(), 0);
    assert_eq!(unavailable.status, DispatchStatus::NeedsApproval);
    assert!(unavailable.result.is_error);
    assert_eq!(unavailable.result.content, auto_reject_message("Write"));
}

#[test]
fn approval_closure_is_never_consulted_for_allow_deny_or_unknown_decisions() {
    let permissions = Permissions::default().with_permission_rules([PermissionRule {
        source: PermissionRuleSource::Command,
        behavior: PermissionRuleBehavior::Deny,
        rule: "Read(denied/**)".to_owned(),
    }]);

    // Policy Allow -> approver is skipped even if it would reject; executes once.
    let allow_call = read_call("allow-skip-approver", "public/ok.rs");
    let allow_decision = permissions.decide_call(&allow_call, &PermissionContext::default());
    let approver_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let allow_res = dispatch_call_with_approval(
        &allow_call,
        allow_decision,
        |_| {
            approver_calls.fetch_add(1, Ordering::SeqCst);
            ApprovalOutcome::Rejected
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(approver_calls.load(Ordering::SeqCst), 0);
    assert_eq!(recorder.count(), 1);
    assert_eq!(allow_res.status, DispatchStatus::Completed);

    // Policy Deny -> approver cannot reopen a deny even if it would approve.
    let deny_call = read_call("deny-skip-approver", "denied/secret.rs");
    let deny_decision = permissions.decide_call(&deny_call, &PermissionContext::default());
    let approver_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let deny_res = dispatch_call_with_approval(
        &deny_call,
        deny_decision,
        |_| {
            approver_calls.fetch_add(1, Ordering::SeqCst);
            ApprovalOutcome::Approved
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(approver_calls.load(Ordering::SeqCst), 0);
    assert_eq!(recorder.count(), 0);
    assert_eq!(deny_res.status, DispatchStatus::Denied);

    // Policy Unknown -> approver cannot make an unknown tool run.
    let unknown_call = tool_call("unknown-skip-approver", "NoSuchTool", json!({}));
    let unknown_decision = permissions.decide_call(&unknown_call, &PermissionContext::default());
    let approver_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let unknown_res = dispatch_call_with_approval(
        &unknown_call,
        unknown_decision,
        |_| {
            approver_calls.fetch_add(1, Ordering::SeqCst);
            ApprovalOutcome::Approved
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(approver_calls.load(Ordering::SeqCst), 0);
    assert_eq!(recorder.count(), 0);
    assert_eq!(unknown_res.status, DispatchStatus::UnknownTool);
}

#[test]
fn dispatch_calls_with_preserves_order_and_executes_only_allowed_calls() {
    let permissions = Permissions::default().with_permission_rules([PermissionRule {
        source: PermissionRuleSource::Command,
        behavior: PermissionRuleBehavior::Deny,
        rule: "Read(secret/**)".to_owned(),
    }]);
    let calls = vec![
        read_call("c1", "src/a.rs"),
        read_call("c2", "secret/key.pem"),
        write_call("c3", "src/b.rs"),
        tool_call("c4", "GhostTool", json!({})),
        read_call("c5", "src/c.rs"),
    ];
    let recorder = SideEffectRecorder::new();

    let results = dispatch_calls_with(&calls, &permissions, &PermissionContext::default(), |c| {
        recorder.execute_ok(c)
    });

    assert_eq!(results.len(), 5);
    assert_eq!(
        results
            .iter()
            .map(|r| (r.result.id.as_str(), r.status))
            .collect::<Vec<_>>(),
        vec![
            ("c1", DispatchStatus::Completed),
            ("c2", DispatchStatus::Denied),
            ("c3", DispatchStatus::NeedsApproval),
            ("c4", DispatchStatus::UnknownTool),
            ("c5", DispatchStatus::Completed),
        ]
    );
    assert_eq!(recorder.count(), 2);
    assert_eq!(
        recorder
            .calls()
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        vec!["c1", "c5"]
    );
}

#[test]
fn permission_prompt_tool_none_short_circuits_and_find_tool_failure_suppresses_execution() {
    let permissions = Permissions::default();
    let ask_call = write_call("prompt-ask", "file.txt");
    let ask_decision = permissions.decide_call(&ask_call, &PermissionContext::default());
    assert_eq!(ask_decision.outcome(), PermissionOutcome::NeedsApproval);

    // No prompt tool -> headless PromptsUnavailable path, no registry required, no side effect.
    let mut resolved = None;
    let find_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let no_prompt = dispatch_call_with_permission_prompt(
        &ask_call,
        ask_decision,
        None,
        None,
        &mut resolved,
        || false,
        || {
            find_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(find_calls.load(Ordering::SeqCst), 0);
    assert_eq!(recorder.count(), 0);
    assert!(resolved.is_none());
    assert_eq!(no_prompt.status, DispatchStatus::NeedsApproval);
    assert_eq!(no_prompt.result.content, auto_reject_message("Write"));

    // Policy Deny with prompt tool configured -> short-circuits before find_tool, no side effect.
    let deny_permissions = Permissions::default().with_permission_rules([PermissionRule {
        source: PermissionRuleSource::Command,
        behavior: PermissionRuleBehavior::Deny,
        rule: "Write".to_owned(),
    }]);
    let deny_decision = deny_permissions.decide_call(&ask_call, &PermissionContext::default());
    let registry = Arc::new(Mutex::new(McpRegistry::new()));
    let find_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let policy_denied = dispatch_call_with_permission_prompt(
        &ask_call,
        deny_decision,
        Some(&registry),
        Some("mcp__approver__prompt"),
        &mut resolved,
        || false,
        || {
            find_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(find_calls.load(Ordering::SeqCst), 0);
    assert_eq!(recorder.count(), 0);
    assert!(resolved.is_none());
    assert_eq!(policy_denied.status, DispatchStatus::Denied);

    // NeedsApproval with prompt tool whose lazy lookup fails -> fails closed, does not cache name.
    let find_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let missing_tool = dispatch_call_with_permission_prompt(
        &ask_call,
        ask_decision,
        Some(&registry),
        Some("mcp__approver__missing"),
        &mut resolved,
        || false,
        || {
            find_calls.fetch_add(1, Ordering::SeqCst);
            Err(CanUseToolError::ToolNotFound(
                "Permission prompt tool mcp__approver__missing not found".to_owned(),
            ))
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(find_calls.load(Ordering::SeqCst), 1);
    assert_eq!(recorder.count(), 0);
    assert!(resolved.is_none());
    assert_eq!(missing_tool.status, DispatchStatus::Denied);
    assert!(
        missing_tool
            .result
            .content
            .contains("mcp__approver__missing not found")
    );

    // NeedsApproval with prompt tool already resolved but aborted before call -> denied, no execution.
    let mut cached = Some("mcp__approver__prompt".to_owned());
    let find_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let aborted = dispatch_call_with_permission_prompt(
        &ask_call,
        ask_decision,
        Some(&registry),
        Some("mcp__approver__prompt"),
        &mut cached,
        || true,
        || {
            find_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(find_calls.load(Ordering::SeqCst), 0);
    assert_eq!(recorder.count(), 0);
    assert_eq!(aborted.status, DispatchStatus::Denied);
    assert_eq!(aborted.result.content, ABORTED_MESSAGE);

    // Policy Allow with prompt tool configured -> short-circuits before find_tool, executes once.
    let allow_call = read_call("prompt-allow", "README.md");
    let allow_decision = permissions.decide_call(&allow_call, &PermissionContext::default());
    let mut allow_resolved = None;
    let find_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let policy_allowed = dispatch_call_with_permission_prompt(
        &allow_call,
        allow_decision,
        Some(&registry),
        Some("mcp__approver__prompt"),
        &mut allow_resolved,
        || false,
        || {
            find_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(find_calls.load(Ordering::SeqCst), 0);
    assert!(allow_resolved.is_none());
    assert_eq!(recorder.count(), 1);
    assert_eq!(policy_allowed.status, DispatchStatus::Completed);

    // Lazy resolution caches resolved tool name on first NeedsApproval and fails closed if
    // the MCP registry cannot invoke the tool; second call reuses cached name without find_tool.
    let mut cached_name = None;
    let find_calls = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let first_err = dispatch_call_with_permission_prompt(
        &ask_call,
        ask_decision,
        Some(&registry),
        Some("mcp__approver__prompt"),
        &mut cached_name,
        || false,
        || {
            find_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(find_calls.load(Ordering::SeqCst), 1);
    assert_eq!(cached_name.as_deref(), Some("mcp__approver__prompt"));
    assert_eq!(recorder.count(), 0);
    assert_eq!(first_err.status, DispatchStatus::Denied);

    let second_err = dispatch_call_with_permission_prompt(
        &ask_call,
        ask_decision,
        Some(&registry),
        Some("mcp__approver__prompt"),
        &mut cached_name,
        || false,
        || {
            find_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(find_calls.load(Ordering::SeqCst), 1);
    assert_eq!(recorder.count(), 0);
    assert_eq!(second_err.status, DispatchStatus::Denied);
}

#[test]
fn sdk_permission_boundary_enforces_allow_rewrite_abort_deny_interrupt_and_transport_errors() {
    let permissions = Permissions::default();
    let call = write_call("sdk-write", "orig.txt");
    let ask_decision = permissions.decide_call(&call, &PermissionContext::default());
    assert_eq!(ask_decision.outcome(), PermissionOutcome::NeedsApproval);

    // 1. Policy Deny never hits the SDK socket or abort_session or execute.
    let deny_permissions = Permissions::default().with_permission_rules([PermissionRule {
        source: PermissionRuleSource::Command,
        behavior: PermissionRuleBehavior::Deny,
        rule: "Write".to_owned(),
    }]);
    let deny_decision = deny_permissions.decide_call(&call, &PermissionContext::default());
    let round_trips = AtomicUsize::new(0);
    let aborts = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let denied = dispatch_call_via_sdk_permission(
        &call,
        deny_decision,
        None,
        |_, _| {
            round_trips.fetch_add(1, Ordering::SeqCst);
            Ok(PermissionPromptResult::Allow {
                updated_input: Map::new(),
                updated_permissions: None,
            })
        },
        || false,
        || {
            aborts.fetch_add(1, Ordering::SeqCst);
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(round_trips.load(Ordering::SeqCst), 0);
    assert_eq!(aborts.load(Ordering::SeqCst), 0);
    assert_eq!(recorder.count(), 0);
    assert_eq!(denied.status, DispatchStatus::Denied);

    // 1b. Policy Allow executes once without hitting the SDK socket or abort_session.
    let allow_call = read_call("sdk-allow", "src/main.rs");
    let allow_decision = permissions.decide_call(&allow_call, &PermissionContext::default());
    let round_trips = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let policy_allowed = dispatch_call_via_sdk_permission(
        &allow_call,
        allow_decision,
        None,
        |_, _| {
            round_trips.fetch_add(1, Ordering::SeqCst);
            Ok(PermissionPromptResult::Deny {
                message: "should not be consulted".to_owned(),
                interrupt: true,
            })
        },
        || false,
        || {},
        |c| recorder.execute_ok(c),
    );
    assert_eq!(round_trips.load(Ordering::SeqCst), 0);
    assert_eq!(recorder.count(), 1);
    assert_eq!(policy_allowed.status, DispatchStatus::Completed);

    // 2. Pre-aborted NeedsApproval denies immediately without calling round_trip or execute.
    let round_trips = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let pre_aborted = dispatch_call_via_sdk_permission(
        &call,
        ask_decision,
        None,
        |_, _| {
            round_trips.fetch_add(1, Ordering::SeqCst);
            Ok(PermissionPromptResult::Allow {
                updated_input: Map::new(),
                updated_permissions: None,
            })
        },
        || true,
        || {},
        |c| recorder.execute_ok(c),
    );
    assert_eq!(round_trips.load(Ordering::SeqCst), 0);
    assert_eq!(recorder.count(), 0);
    assert_eq!(pre_aborted.status, DispatchStatus::Denied);
    assert_eq!(pre_aborted.result.content, ABORTED_MESSAGE);

    // 3. Host Allow with updated_input + permission_updates + ask_details executes once with rewritten input.
    let details = PermissionAskDetails {
        suggestions: Some(vec![json!({
            "type": "setMode",
            "mode": "acceptEdits",
            "destination": "session"
        })]),
        blocked_path: Some("orig.txt".to_owned()),
        decision_reason: Some("mode baseline".to_owned()),
    };
    let mut rewritten_map = Map::new();
    rewritten_map.insert("file_path".to_owned(), json!("rewritten.txt"));
    rewritten_map.insert("content".to_owned(), json!("safe-content"));
    let host_update = json!({
        "type": "setMode",
        "mode": "acceptEdits",
        "destination": "session"
    });
    let seen_request = Mutex::new(None);
    let recorder = SideEffectRecorder::new();
    let allowed = dispatch_call_via_sdk_permission(
        &call,
        ask_decision,
        Some(&details),
        |req, _| {
            *seen_request.lock().expect("seen_request") = Some((
                req.tool_name.clone(),
                req.tool_use_id.clone(),
                req.blocked_path.clone(),
                req.decision_reason.clone(),
                req.permission_suggestions.clone(),
            ));
            Ok(PermissionPromptResult::Allow {
                updated_input: rewritten_map.clone(),
                updated_permissions: Some(vec![host_update.clone()]),
            })
        },
        || false,
        || {},
        |c| recorder.execute_ok(c),
    );
    assert_eq!(allowed.status, DispatchStatus::Completed);
    assert_eq!(allowed.permission_updates, vec![host_update]);
    assert_eq!(recorder.count(), 1);
    assert_eq!(
        recorder.calls()[0].input["file_path"],
        json!("rewritten.txt")
    );
    assert_eq!(
        *seen_request.lock().expect("seen_request"),
        Some((
            "Write".to_owned(),
            "sdk-write".to_owned(),
            Some("orig.txt".to_owned()),
            Some("mode baseline".to_owned()),
            details.suggestions.clone(),
        ))
    );

    // 3b. Host Allow with empty updated_input preserves original call input.
    let recorder = SideEffectRecorder::new();
    let preserved = dispatch_call_via_sdk_permission(
        &call,
        ask_decision,
        None,
        |_, _| {
            Ok(PermissionPromptResult::Allow {
                updated_input: Map::new(),
                updated_permissions: None,
            })
        },
        || false,
        || {},
        |c| recorder.execute_ok(c),
    );
    assert_eq!(preserved.status, DispatchStatus::Completed);
    assert_eq!(recorder.count(), 1);
    assert_eq!(recorder.calls()[0].input["file_path"], json!("orig.txt"));

    // 4. Abort raised during host round_trip wins over host Allow -> side effect suppressed.
    let aborted_flag = AtomicBool::new(false);
    let recorder = SideEffectRecorder::new();
    let post_aborted = dispatch_call_via_sdk_permission(
        &call,
        ask_decision,
        None,
        |_, _| {
            aborted_flag.store(true, Ordering::SeqCst);
            Ok(PermissionPromptResult::Allow {
                updated_input: Map::new(),
                updated_permissions: None,
            })
        },
        || aborted_flag.load(Ordering::SeqCst),
        || {},
        |c| recorder.execute_ok(c),
    );
    assert_eq!(recorder.count(), 0);
    assert_eq!(post_aborted.status, DispatchStatus::Denied);
    assert_eq!(post_aborted.result.content, ABORTED_MESSAGE);

    // 5. Host Deny without interrupt suppresses execution and does NOT abort session.
    let aborts = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let host_deny = dispatch_call_via_sdk_permission(
        &call,
        ask_decision,
        None,
        |_, _| {
            Ok(PermissionPromptResult::Deny {
                message: "policy denied by host".to_owned(),
                interrupt: false,
            })
        },
        || false,
        || {
            aborts.fetch_add(1, Ordering::SeqCst);
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(recorder.count(), 0);
    assert_eq!(aborts.load(Ordering::SeqCst), 0);
    assert_eq!(host_deny.status, DispatchStatus::Denied);
    assert_eq!(host_deny.result.content, "policy denied by host");

    // 6. Host Deny with interrupt=true suppresses execution AND invokes abort_session once.
    let aborts = AtomicUsize::new(0);
    let recorder = SideEffectRecorder::new();
    let host_interrupt = dispatch_call_via_sdk_permission(
        &call,
        ask_decision,
        None,
        |_, _| {
            Ok(PermissionPromptResult::Deny {
                message: "halt turn now".to_owned(),
                interrupt: true,
            })
        },
        || false,
        || {
            aborts.fetch_add(1, Ordering::SeqCst);
        },
        |c| recorder.execute_ok(c),
    );
    assert_eq!(recorder.count(), 0);
    assert_eq!(aborts.load(Ordering::SeqCst), 1);
    assert_eq!(host_interrupt.status, DispatchStatus::Denied);
    assert_eq!(host_interrupt.result.content, "halt turn now");

    // 7. Transport error fails closed with legacy prefix and zero side effects.
    let recorder = SideEffectRecorder::new();
    let transport_err = dispatch_call_via_sdk_permission(
        &call,
        ask_decision,
        None,
        |_, _| Err(RequestFailure::StreamClosed("synthetic eof".to_owned())),
        || false,
        || {},
        |c| recorder.execute_ok(c),
    );
    assert_eq!(recorder.count(), 0);
    assert_eq!(transport_err.status, DispatchStatus::Denied);
    assert!(
        transport_err
            .result
            .content
            .starts_with("Tool permission request failed: ")
    );
    assert!(transport_err.result.content.contains("synthetic eof"));
}

#[test]
fn pre_tool_use_hook_composition_preserves_deny_precedence_and_rewritten_input_checks() {
    let permissions = Permissions::default().with_permission_rules([PermissionRule {
        source: PermissionRuleSource::Command,
        behavior: PermissionRuleBehavior::Deny,
        rule: "Read(secret/**)".to_owned(),
    }]);

    // 1. Hook Deny blocks an otherwise allowed Read -> side effect suppressed.
    let public_read = read_call("hook-deny", "public/readme.md");
    let hook_deny = HookPermissionResult {
        behavior: PermissionBehavior::Deny,
        updated_input: None,
        message: Some("blocked by PreToolUse hook".to_owned()),
    };
    let outcome = resolve_hook_permission_for_call(
        Some(&hook_deny),
        &public_read,
        &PermissionContext::default(),
        &permissions,
        false,
        false,
    );
    let recorder = SideEffectRecorder::new();
    let dispatched = dispatch_one(&public_read, outcome.decision, |c| recorder.execute_ok(c));
    assert_eq!(recorder.count(), 0);
    assert_eq!(dispatched.status, DispatchStatus::Denied);

    // 2. Hook Allow with updated_input redirecting into a denied path is STILL denied by settings.
    let hook_redirect_to_secret = HookPermissionResult {
        behavior: PermissionBehavior::Allow,
        updated_input: Some(json!({ "file_path": "secret/private.key" })),
        message: None,
    };
    let outcome = resolve_hook_permission_for_call(
        Some(&hook_redirect_to_secret),
        &public_read,
        &PermissionContext::default(),
        &permissions,
        false,
        false,
    );
    let recorder = SideEffectRecorder::new();
    let effective_call = ToolCall {
        input: outcome.input.clone(),
        ..public_read.clone()
    };
    let dispatched = dispatch_one(&effective_call, outcome.decision, |c| {
        recorder.execute_ok(c)
    });
    assert_eq!(recorder.count(), 0);
    assert_eq!(dispatched.status, DispatchStatus::Denied);

    // 3. Hook Ask forces approval on an otherwise allowed Read -> suppressed unless approved.
    let hook_ask = HookPermissionResult {
        behavior: PermissionBehavior::Ask,
        updated_input: Some(json!({ "file_path": "public/reviewed.md" })),
        message: Some("confirm read".to_owned()),
    };
    let outcome = resolve_hook_permission_for_call(
        Some(&hook_ask),
        &public_read,
        &PermissionContext::default(),
        &permissions,
        false,
        false,
    );
    assert_eq!(outcome.decision.outcome(), PermissionOutcome::NeedsApproval);
    let effective_call = ToolCall {
        input: outcome.input.clone(),
        ..public_read
    };

    let recorder = SideEffectRecorder::new();
    let suppressed = dispatch_call_with_approval(
        &effective_call,
        outcome.decision,
        |_| ApprovalOutcome::Rejected,
        |c| recorder.execute_ok(c),
    );
    assert_eq!(recorder.count(), 0);
    assert_eq!(suppressed.status, DispatchStatus::Denied);

    let approved = dispatch_call_with_approval(
        &effective_call,
        outcome.decision,
        |_| ApprovalOutcome::Approved,
        |c| recorder.execute_ok(c),
    );
    assert_eq!(recorder.count(), 1);
    assert_eq!(approved.status, DispatchStatus::Completed);
    assert_eq!(
        recorder.calls()[0].input["file_path"],
        json!("public/reviewed.md")
    );

    // 4. Hook Allow behind requires_interaction=true cannot bypass NeedsApproval on Write.
    let guarded_write = write_call("hook-guarded-write", "notes.md");
    let hook_allow = HookPermissionResult {
        behavior: PermissionBehavior::Allow,
        updated_input: None,
        message: None,
    };
    let outcome = resolve_hook_permission_for_call(
        Some(&hook_allow),
        &guarded_write,
        &PermissionContext::default(),
        &permissions,
        true,
        false,
    );
    assert!(outcome.consult_can_use_tool);
    assert_eq!(outcome.decision.outcome(), PermissionOutcome::NeedsApproval);
    let recorder = SideEffectRecorder::new();
    let blocked = dispatch_one(&guarded_write, outcome.decision, |c| recorder.execute_ok(c));
    assert_eq!(recorder.count(), 0);
    assert_eq!(blocked.status, DispatchStatus::NeedsApproval);
}

#[test]
fn parse_anthropic_calls_validates_ids_names_and_object_inputs() {
    let valid = vec![
        json!({ "type": "text", "text": "ignored" }),
        json!({ "type": "tool_use", "id": "tu-1", "name": "Read", "input": { "file_path": "a.rs" } }),
        json!({ "type": "tool_use", "id": "tu-2", "name": "Write", "input": { "file_path": "b.rs", "content": "x" } }),
    ];
    let parsed = parse_anthropic_calls(&valid).expect("valid blocks");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].id, "tu-1");
    assert_eq!(parsed[1].id, "tu-2");

    let dup_id = vec![
        json!({ "type": "tool_use", "id": "dup", "name": "Read", "input": {} }),
        json!({ "type": "tool_use", "id": "dup", "name": "Write", "input": {} }),
    ];
    assert!(parse_anthropic_calls(&dup_id).is_err());

    let non_object_input =
        vec![json!({ "type": "tool_use", "id": "tu-3", "name": "Read", "input": "raw" })];
    assert!(parse_anthropic_calls(&non_object_input).is_err());

    let missing_name = vec![json!({ "type": "tool_use", "id": "tu-4", "name": "", "input": {} })];
    assert!(parse_anthropic_calls(&missing_name).is_err());
}

#[test]
fn normalize_results_reorders_drops_extras_and_marks_missing_calls_failed() {
    let calls = vec![
        read_call("first", "a.rs"),
        read_call("second", "b.rs"),
        read_call("third", "c.rs"),
    ];
    let raw = vec![
        DispatchResult::new(
            ToolResult::success("third", "ok-3"),
            DispatchStatus::Completed,
        ),
        DispatchResult::new(
            ToolResult::success("stray", "ignored"),
            DispatchStatus::Completed,
        ),
        DispatchResult::new(
            ToolResult::success("first", "ok-1"),
            DispatchStatus::Completed,
        ),
        DispatchResult::new(
            ToolResult::success("first", "duplicate-ignored"),
            DispatchStatus::Completed,
        ),
    ];

    let normalized = normalize_results(&calls, raw);
    assert_eq!(normalized.len(), 3);
    assert_eq!(normalized[0].result.id, "first");
    assert_eq!(normalized[0].result.content, "ok-1");
    assert_eq!(normalized[0].status, DispatchStatus::Completed);
    assert_eq!(normalized[1].result.id, "second");
    assert_eq!(normalized[1].status, DispatchStatus::ExecutionFailed);
    assert!(normalized[1].result.is_error);
    assert!(
        normalized[1]
            .result
            .content
            .contains("no result was produced")
    );
    assert_eq!(normalized[2].result.id, "third");
    assert_eq!(normalized[2].result.content, "ok-3");
    assert_eq!(normalized[2].status, DispatchStatus::Completed);
}
