# Codeness transaction candidate checks

This development-only package compiles the real `rust/codeness_config.rs` and
`rust/legacy_config.rs` provider code. External filesystem, credential, locking
and atomic-writer seams panic if used; these tests do not simulate successful
persistence.

The pure regressions in `../codeness_transaction_regressions.rs` and
`../legacy_config_import_regressions.rs` cover in-memory selection/list patches,
public key omission, validation, import projection and byte-compensation branch
choice. They do not validate lock order, filesystem aliases, DPAPI, real writes
or concurrency.

The read-only source-wiring check is:

```text
python -B tests/codeness-transaction/check_source_wiring.py
```

It verifies the current narrow source shape, including locked selection, CRUD
and key-edit entry points. It is not a Rust parser, behavioral test or dynamic
acceptance receipt.

Run the real Rust suite from the repository root:

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--offline', '--manifest-path', 'tests/codeness-transaction/Cargo.toml') -Confirm:$false
```

Dynamic filesystem and DPAPI acceptance remains a separate gate. It must cover
all locked entry points, competing writers, second-store failure compensation,
exact byte restoration and lock release without weakening host permissions.
