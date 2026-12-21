# Persistence regressions

This development-only Cargo package compiles the actual production modules
`rust/credential_document.rs`, `rust/config_transaction.rs`,
`rust/fs_atomic.rs`, `rust/startup_settings.rs`, `rust/tip_persistence.rs`, and
`rust/pty.rs`, rather than copies or mocked implementations. Coverage includes
the subprocess worker helper, controlled ConPTY lifecycle acceptance, and PTY
descendant lifecycle regression.

From the project root on Windows (Rust 1.100.1), run the suite through the
storage wrapper so Cargo's home, target, and temporary files stay under
`E:\claudex\test` and the disk-space guard and storage lease apply:

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--manifest-path', 'tests/persistence/Cargo.toml') -Confirm:$false
```

Use `--offline` if the locked dependencies are cached. Every dependency's
version and checksum matches the root lockfile; no production dependency was
added. DPAPI-specific tests run only on Windows. The tests never use real keys,
read the developer's configuration, or call a model/OAuth service.

For an offline run, add `--offline` to the Cargo arguments:

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--offline', '--manifest-path', 'tests/persistence/Cargo.toml') -Confirm:$false
```

## Coverage

- Current-user DPAPI round trips and ciphertext randomization.
- Legacy OAuth document and legacy DPAPI-entropy compatibility.
- Missing values vs malformed/unsupported/tampered encrypted envelopes.
- Managed-key size bounds and raw short-key approval cleanup.
- Config backup redaction; unrelated config fields and clean bytes survive.
- Strict object reads: absent vs malformed, non-object or unreadable input.
- Transaction no-op and edit-error paths do not commit partial changes.
- Stable sibling locks, timeout, error/panic release, parent path aliases.
- Four threads and three independent processes update separate fields with no
  lost updates, using the real transaction and atomic writer.
- Trust -> conditional environment apply -> session snapshot ordering; demo/no-apply,
  headless, cancellation and resolver-error branches without mutating global env.
- Tip history merges only the shown id, never rewinds a newer session, and never
  writes a cached startup clock; concurrent counter increments are not lost.
- Atomic writer rejection leaves the original intact, uses unique staging names,
  and does not delete a read-only destination after a failed Windows replace.
- Decoded private-store parsing rejects malformed/non-object documents, preserves
  unrelated fields, and bounds the protected envelope including encryption overhead.

The process worker test is a helper: it does nothing in the parent suite and is
spawned by the multi-process test. Child processes have a 15-second deadline.

These are focused regressions, not a claim of full authentication/UI coverage.
To run the Windows CLI integration check with the same managed storage root:

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('check', '--locked', '--all-features', '--lib', '--bins') -Confirm:$false
```

Legacy whole-document snapshot writers that have not migrated to
`update_global_config` can still overwrite fields captured before their lock
was acquired. The lock coordinates cooperating new binaries, not old releases
or programs that ignore it, and is not a filesystem-tampering boundary.

## Run all development checks

From the project root on Windows:

```powershell
.\tests\run-regressions.ps1 -StorageRoot E:\claudex\test -Offline
```

Omit `-Offline` when the locked dependencies are not cached. The runner executes
all registered Rust suites, the full all-features CLI type check and Python
regressions under the selected storage root. `-SkipRootCheck` runs the focused
suites only. Process environment overrides are restored on success or failure.
This does not enable the root package's library unit-test/doctest targets or modify the
source-only publication workflow.

`tests/test_startup_wiring.py` checks source integration placement as a separate
kind of evidence, not as a replacement for executable regressions or TUI E2E.
