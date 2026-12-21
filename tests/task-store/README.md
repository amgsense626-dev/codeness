# Task-store and team creation regressions

This Windows-only harness imports the production `rust/tools/task_store.rs`
and `rust/tools/team.rs`. It exercises task allocation, dependency repair,
deletion, reset, and team creation in temporary directories. The team tests
hold actual file locks and check that failed creation leaves the session bound
to its original task list and permits a same-name retry. Only unrelated host
services such as workspace validation, hooks and team memory scanning use shims.

Run from the repository root with the locked dependencies cached.

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--offline', '--manifest-path', 'tests/task-store/Cargo.toml') -Confirm:$false
```

The development runner `tests/run-regressions.ps1 -Offline` runs this package
alongside the other Rust suites and the Python tests. Use `-CheckInputsOnly`
to check the manifests, locks and module declarations before running the suite.
