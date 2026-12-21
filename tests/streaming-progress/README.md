# Streaming progress regressions (debug only)

This standalone development package loads the real
`rust/streaming_tool_executor.rs`, including
`tests/streaming_progress_regressions.rs`. The standalone package runs its own
harness; root binary tests do not include this package. Running only root tests is
not validation of this suite.

The executor tracks the exact sum of per-tool pending progress queues.
Channel messages are counted only after application. An empty progress poll
still drains both channels, but no longer visits every tool slot. Nonempty polls
retain the existing full scan, tool arrival order and per-tool FIFO. Discard
still suppresses retained queues rather than clearing them. Direct pushes still
accept completed/yielded slots, while live ticks after completion are rejected.
No scheduling, result ordering or cancellation rules were changed.

## Running the suite

Run the standalone harness through the managed storage wrapper. This uses the
shared target with incremental compilation and keeps temporary files under
`E:\claudex\test`.

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--offline', '--manifest-path', 'tests/streaming-progress/Cargo.toml') -Confirm:$false
# Integration check with the real boundary types, also debug-only:
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('check', '--locked', '--offline', '--all-features', '--lib', '--bins') -Confirm:$false
```

The product check is separate from the standalone harness. Root binary tests do
not include this package, so the product check does not run this suite.

## Assertions

- All three queue producers (`push_progress`, live progress application and
  `Completion.progress`) maintain the count, through direct and channel paths.
- Both consumers (`take_update`, including `next_action`/`finish`, and
  `take_pending_progress`) maintain the count and do not lose payloads.
- Channel messages arriving while the count is zero are applied before the
  fast-path check; progress-only drains leave results buffered and start no tool.
- Unknown/duplicate completions, late live ticks, direct late pushes, discard,
  the exclusive update barrier and arrival-order/per-tool FIFO keep their
  existing behavior.
- Four deterministic generated sequences compare the counter to the actual
  queue-length sum after each operation, including cancellation/settlement.
- For a growing queue behind an exclusive call, the old full-scan reference
  visits `N(N+1)/2` slots; production's test-only visit counter must remain zero
  when there is no progress. At N=1024, that is 524800 versus 0 slot visits.
  This is an operation-count assertion, **not a measured speedup or benchmark**.

## Harness limits

The small shims in `harness.rs` provide only the external types and message
helpers needed to compile the executor. Queueing, counters, channel draining,
completion matching, scheduling and update logic come from the production
module. The harness also imports the production `ProgressThrottle`, whose
reporter window and eviction behavior are covered by executor tests. Tests use
explicit `ToolSpec`s and the real reporter sender. Tool-classification shim
methods panic if called. The suite does not cover TTY viewport rendering,
frame serialization, real tool classification, permission text, real tool
execution or the `main.rs` driver.
