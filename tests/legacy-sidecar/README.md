# Legacy sidecar import regressions

This development-only crate loads the exact production `rust/legacy_sidecar.rs`
pure edit, not a replacement transaction or an auth/config mock. The tests use
only synthetic in-memory JSON and no credentials, environment changes, sockets,
temp directories, DPAPI or Windows file operations.

The import owns the entire `customApiEndpoint.providers` list: replace it with
the input's `{id, apiKey}` projection, keeping order and duplicate IDs. There is
no same-ID merge. Empty input explicitly clears/installs `[]`, rather than
silently skipping the import. Other root/endpoint fields survive unchanged;
an existing non-object root/endpoint is rejected without mutation. Equal output
remains Value-equal so the shared private transaction can skip a rewrite.

`tests/test_legacy_sidecar_transaction.py` provides source-wiring checks for the
real `auth::update_private_credential_document` call and its existing lock,
decode-before-edit, changed-only commit and private-writer path. Static wiring
and pure tests do **not** prove Windows locking, encrypted I/O, symlink races,
ACL enforcement or private-file no-op byte preservation at runtime.

The settings and credential sidecar remain two separately written documents.
If the second write fails, the first may already have committed. The import does
not provide cross-document atomicity.

## Running the suite

Run the standalone harness through the managed storage wrapper, which keeps
Cargo cache, target and temporary files under `E:\claudex\test`:

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--offline', '--manifest-path', 'tests/legacy-sidecar/Cargo.toml') -Confirm:$false
```
