# Permission-to-dispatch regression suite

This development-only Cargo package compiles the production CLI module tree
(`../../rust/main.rs`) and runs the focused `Permissions -> tool_loop`
suppression and approval boundary regressions mounted via `#[cfg(test)]` in
`rust/tool_loop.rs` (`tests/permission-dispatch/regressions.rs`).

## Acceptance scope

Every test executes production `Permissions`, `PermissionMode`,
`resolve_hook_permission_for_call`, and `tool_loop` dispatch functions against
a synthetic in-memory side-effect recorder (`SideEffectRecorder`):

- Rule denials, `PermissionMode::Plan`, `PermissionMode::DontAsk` (headless),
  `--tools` restrict lists, `ask`-over-`allow` precedence, unknown tools, and
  UNC path-safety blocks suppress execution (0 side effects) and render legacy
  messages.
- Allowed calls execute exactly once and map tool errors and execution panics
  (`execute_safely`) to `DispatchStatus::ExecutionFailed`.
- `dispatch_call_with_approval` consults the approver only for `NeedsApproval`,
  never reopens `Allow`/`Deny`/`Unknown`, and enforces `Approved` (1 execution),
  `Rejected` (0 executions + `REJECT_MESSAGE`), and `Unavailable` headless
  auto-reject (0 executions + `auto_reject_message`).
- `dispatch_calls_with` preserves model order across mixed outcomes and runs
  only allowed calls.
- `dispatch_call_with_permission_prompt` and `dispatch_call_via_sdk_permission`
  enforce policy short-circuiting, lazy tool lookup failure/caching, input
  rewriting, permission update propagation, pre-/post-round-trip abort
  precedence, `interrupt` session abort, and fail-closed transport errors.
- `resolve_hook_permission_for_call` preserves PreToolUse hook deny/ask
  precedence, rewritten-input re-evaluation against settings deny rules, and
  `requires_interaction` guards.
- `normalize_results` and `parse_anthropic_calls` enforce ordering, deduplication,
  missing-result failure synthesis, and input validation.

No real shell commands, filesystem writes, network requests, or MCP child
processes are executed by this suite.

## Invocation and runner registration note

The default regression runner executes this suite through the root `codeness`
binary, so it does not build this duplicate standalone manifest. Its focused
`tool_loop::permission_dispatch_regressions::` filter is recorded in
`13-permission-dispatch.log`; `summary.json` maps each command to its log file.

To run only the permission-dispatch regressions manually, route the build through
the managed storage root:

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--manifest-path', 'tests/permission-dispatch/Cargo.toml', 'tool_loop::permission_dispatch_regressions::', '--', '--nocapture') -Confirm:$false
```

Because `[lib]` points directly at `../../rust/main.rs` (required because
`rust/permissions.rs` and `rust/tool_loop.rs` are private modules coupled to the
CLI module tree), an **unfiltered** `cargo test --locked --manifest-path
tests/permission-dispatch/Cargo.toml` compiles and executes every `#[cfg(test)]`
unit test in `rust/main.rs` rather than only this suite.

The runner's manifest classification and focused root filter are covered by
`tests/test_regression_runner.py`. The runner requires a recognized test summary
with at least one executed test and does not pin a fixed case count.
