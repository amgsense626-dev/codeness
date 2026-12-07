# Round 001: task dependency integrity

Run started: 2026-12-07T10:04:12+08:00. Status: DEVELOP (not accepted).

## Task R001-T01

- Problem: TaskStore::block reads existing dependency vectors before acquiring the per-task update lock, then writes replacement vectors. Concurrent additions sharing a source or target can overwrite a new edge with stale data.
- Classification: correctness/stability; provisional P1 until reproduction is confirmed.
- Scope: existing file-backed task dependencies used by multi-agent planning.
- Owner: A2-task-dependency-writer. Exclusive write ownership: rust/tools/task_store.rs.
- Dependencies: baseline mapping and inspection of existing TaskStore locking.
- Expected result: concurrent additive dependencies retain all edges without changing the task JSON schema, Session format, tool API, or existing self-edge/cycle behavior.
- Tests: actual lost-update reproduction, shared source, shared target, duplicate additions, reciprocal relationships, self-edge compatibility, existing task-store tests. Avoid timing-only tests.
- Acceptance: implementation-backed regression evidence, existing focused tests pass, owned-file formatting passes, independent A6 review passes; no unrelated files changed.
- Rollback: reverse only the reviewed round diff in the originally clean task_store.rs; never restore or reset the user's pre-existing dirty files. No automatic rollback of unreviewed work.
- Failure policy: at most three repair/review attempts; preserve logs and mark BLOCKED if unresolved.

## Task R001-T04

- Goal: implement bounded persistent run bookkeeping as a library API; not yet an autonomous execution engine or CLI.
- Owner: A2-iteration-run-state. Exclusive files: new rust/iteration.rs, minimal rust/lib.rs module export, optional new tests/iteration_state.rs.
- Reuse: fs_atomic and fs4. Existing TaskStore task IDs/list IDs are references, not duplicated task records. No alternate agent executor, scheduler, or Worktree manager.
- State: version, run identity, round/phase/status, hard duration/round/token bounds, consumed tokens, checkpoint hash, existing task references.
- Acceptance: real filesystem tests for atomicity, corruption/schema rejection, OS-lock serialized updates, hard-bound enforcement, recovery requiring reconciliation, valid phase transitions and idempotent round completion. Independent review required.
- Safety: no model calls, subprocesses, Git mutations, prompts, commands or credentials persisted. Caller supplies config home. New run refuses overwrite. Invalid/expired/exhausted transitions must not mutate state.
- Workflow: wf_32789759-35a.
- Rollback: remove only newly introduced files and the single library module export, after review; never overwrite other edits.

## Task R001-T03

- Problem: background launch reserves a durable `Starting` record before spawning and publishing the worker identity. If the parent crashes in that gap, refresh skips the no-PID record indefinitely.
- Classification: stability/recovery; P2. No evidence indicates data loss or active worker execution.
- Owner: A2-launch-registration-recovery. Exclusive file: rust/lifecycle.rs.
- Scope: existing per-record lock and atomic lifecycle store only; no schema change, no process signals/restarts, no other subsystems.
- Acceptance: deterministic tests for fresh/expired/boundary/future timestamps, re-read under lock preserving intervening states, idempotent durable Failed result, failure-write preservation, late registration not reviving terminal state; focused lifecycle tests and independent review.
- Rollback: revert only this reviewed diff in originally clean lifecycle.rs.
- Workflow: wf_21a0703e-8d6.

## Task R001-T02

- Problem: existing offline test run (`python -I scripts/test_quality_pair.py`) fails one of 10 tests with `NameError: name 'os' is not defined` when writing a report.
- Priority: P2; reporting failure, not a security bypass.
- Owner: A2-quality-report-import. File: scripts/quality_pair.py (existing user-owned untracked content).
- Allowed change: ONLY add the missing `import os`. Never replace, reformat, or otherwise rewrite the user's file.
- Dependencies: none on R001-T01; separate file permits parallel execution.
- Acceptance: all 10 offline tests pass and a separate non-writing reviewer independently reruns them.
- Rollback: remove only the added import; preserve all other content.
- Workflow: wf_27d6cb10-cc7.

## Independent review

A6-task-dependency-review must inspect actual code/diff, not trust the writer report. Check lock ordering, deadlock, compatibility, error paths and test discrimination. No implementation by the reviewer.

## Execution

Workflow: wf_9c1e0ca0-b1a. Development followed by independent review (dependency requires sequencing). Architecture/security discovery remains in workflow wf_41320a57-965; neither reads nor findings count as a completed implementation.

## Baseline gates

- cargo check --locked: PASS, with existing warnings.
- cargo fmt -- --check: FAIL in pre-existing file_tools.rs edits; no blanket formatting.
- cargo deny check: PASS with warnings.
- cargo audit: NOT RUN (tool unavailable).
- Strict all-feature/all-target Clippy: IN PROGRESS.
- Existing task-store tests: IN PROGRESS.
- Full test suite: not yet run.

This round is not stable-branch accepted while core validation is incomplete. No commit/push/release has been made.
