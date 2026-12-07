# Iteration run state (library foundation)

Status: implementation under independent review and test validation. This is **bookkeeping only**, not a working autonomous scheduler. There is currently no claim that `codeness iterate start/status/resume` exists or that a 24-hour live run has passed.

## What this module does

`codeness::iteration::{RunStore, RunManifest, Phase, Status}` records a bounded run under a caller-supplied config home:

```text
<config home>/iteration/runs/<run id>/state.json
<config home>/iteration/runs/<run id>/.lock
```

It references the existing task-list ID and task IDs. It does not duplicate TaskStore task records or execute their contents. Run IDs are ASCII letters/digits, hyphen or underscore, 1–64 bytes. New runs refuse an existing state document; malformed, oversized or unknown-schema state is rejected rather than replaced.

Cooperating updates take one per-run OS file lock and use the existing atomic writer. The caller owns the config directory and must not replace run directories or lock files while handles are live. This lock is not a containment boundary against a process that can tamper with that directory.

## Bounds

Creation requires an explicit positive token budget, a duration between 1 millisecond and 24 hours, and a maximum round count between 1 and 10,000. Deadline arithmetic and token additions are checked for overflow. Invalid operations leave the state document unchanged.

The API accepts caller-injected epoch milliseconds. It checks the recorded time ordering but does not independently prove wall-clock truth. Real orchestration must supply a trusted clock and reserve/account for aggregate model usage before making model requests; this module makes no requests and does not measure billed tokens or USD itself.

## Phases and transitions

```text
scan → audit → plan → develop → review → test → integrate → report
```

- `advance_phase(now_ms)` advances one phase while running and within bounds.
- `finish_round(now_ms, true)` starts the next allowed round at `scan`.
- `finish_round(now_ms, false)` ends the bookkeeping run at `completed`.
- `pause(now_ms)` and `resume(now_ms)` operate on running/paused runs respectively; resumption cannot extend the deadline or replenish an exhausted token budget.
- `stop(now_ms)` also works after deadline expiry and never schedules work.
- `record_usage(now_ms, tokens)` adds a checked usage delta.

Advancing a phase or finishing a round is **not proof** that reviews/tests passed. A future coordinator must gather actual acceptance evidence and enforce hard blockers before invoking these transitions. `completed` is a bookkeeping terminal status, not an independent quality verdict.

## Recovery

`load` and `open` are read-only and do not create directories. The caller must explicitly invoke `recover` before deciding how to handle prior running work. Recovery changes a previously running run to `needs_reconciliation`; paused and terminal runs are left unchanged. It never replays tasks, starts agents, retries a tool, merges code or signals a process.

The current foundation intentionally does not provide automatic continuation from `needs_reconciliation`. An executor/coordinator integration must reconcile actual task, Git/worktree and acceptance state before a reviewed continuation mechanism is added. No recovery entry point should be described as implemented autonomous resume until that integration exists and is tested.

## Integration still required

- Bind references to existing TaskStore/BackgroundTasks/subagent execution.
- Implement DAG/file ownership/concurrency orchestration through existing infrastructure.
- Separate implementation from independent review and enforce acceptance evidence.
- Aggregate token/cost reservation, per-task timeouts and run deadline handling.
- Wire a real CLI and continuous worker with pause/stop/resume semantics.
- Verify crash recovery, real multi-round execution and a live 24-hour window.

No model or shell calls, credential reads, Git mutations, permission escalation, or task execution are performed by this module. Existing Session and TaskStore file formats remain unchanged.
