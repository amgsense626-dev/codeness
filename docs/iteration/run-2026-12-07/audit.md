# Initial orchestration audit

Evidence: read-only workflow `wf_41320a57-965`, four agents. Recommendations are not implementation/acceptance evidence.

## Reusable mechanisms

| Concern | Existing owner | Constraint |
| --- | --- | --- |
| Persistent work items / dependency links | rust/tools/task_store.rs | Retain task file format and tool API; no second task queue |
| Live child and agent tasks | rust/tools/background_tasks.rs | Process/session-scoped registry; not durable scheduling |
| Subagent execution and recovery | rust/subagent_runner.rs | Reuse foreground/background, transcript/resume, cancellation and worktree retention |
| Runtime limits | rust/agent_execution.rs | Existing per-agent limits do not establish aggregate 24-hour budget |
| Agent health | rust/agent_diagnostics.rs | Existing diagnostics; no new competing registry needed |
| Session persistence | rust/session.rs, rust/session_jsonl.rs | Preserve existing format |
| Atomic documents | rust/fs_atomic.rs | Reuse temp/write/fsync/replace semantics |
| Git/worktree operations | rust/agents.rs, rust/tools/worktree_session.rs | Preserve dirty/ahead/uncertain trees; no destructive cleanup expansion |
| Scheduled prompts | rust/tools/cron.rs | Scheduler state core requires hosting/ticks; not a durable iteration manager |
| Follow-up turns | rust/command_queue.rs and main turn loop | Existing queue route; don't add a second tool loop |
| Background session lifecycle | rust/lifecycle.rs | Existing durable records and OS/process identity checks |

## Confirmed narrow defects selected for implementation

- R001-T01: `TaskStore::block` reads dependency vectors before locks, then writes stale replacement vectors. Concurrent additive operations can lose links. Deterministic reproduction/independent review required before acceptance.
- R001-T02: `python -I scripts/test_quality_pair.py` initially ran 10 tests with one `NameError` in `_write_report`: missing `os` import. Import repair exposed the next independent test-harness issue, missing explicit `unittest.mock` import; repair/review in progress. No assertion may be weakened.
- R001-T03: background launcher stores `Starting` before worker identity registration. Existing refresh skips a `Starting` record without a PID, leaving interrupted registration indefinitely active. Conservative timeout must recheck the latest state under lock, never signal/restart an unknown process or claim a crash proved by elapsed time.

## Product-level gap

No complete persistent iteration coordinator/24-hour worker or `iterate` CLI has been established. The internal task system, lifecycle and cron primitives do not themselves satisfy that requirement. R001-T04 adds only a versioned bounded run-state foundation as a library API; it must not be advertised as a functioning continuous orchestration engine.

## Safety findings / limitations

- Windows shell sandbox runtime was not found active; permissions and command validation remain primary controls. Do not assume sandbox containment.
- Worktree cleanup force-removal/branch deletion requires conservative retained-tree checks. This audit did not establish every ignored-file/race outcome; not fixed by this round.
- A credential scanner exists, but universal sink coverage was not established. Do not claim that all logs, transcripts, reports or metadata are scrubbed.
- Workspace snapshot/path locks are process-local; cross-process read/check/write races require separate investigation.
- The top-level task CLI is documented as a stub even though internal task tools are implemented. No unrelated CLI replacement is part of this round.

## Baseline evidence

- Locked cargo check: PASS with warnings.
- Original TaskStore tests: 48 passed, zero failed.
- Library tests: 101 passed, zero failed.
- Dependency policy: PASS with warnings, including duplicate crates and an unused license allowance; existing advisory ignore remains unchanged.
- Strict all-feature/all-target Clippy: FAIL, exit 101; 153 library and 188 library-test lint errors reported. This is not a green quality gate.
- Global formatting: FAIL in pre-existing dirty file_tools.rs. No blanket formatting applied.
- cargo-audit / cargo-nextest: NOT RUN, tools absent.
- Broad binary/lib tests: pending; integration suite not yet run.

## Priority of next work

Finish independent review and actual tests for each current task before acceptance. Then wire a reviewed run-state API to existing command/task/execution seams in a new round; preserve the permission boundary and require evidence-based reconciliation after interruption. Real multi-round and 24-hour acceptance remain unfulfilled until run and observed.
