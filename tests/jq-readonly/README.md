# jq read-only classification regressions (development only)

`harness.rs` loads the complete production `bash_security.rs`,
`readonly_validation.rs`, `bash_semantics.rs`, `path_validation.rs` and
`permission_mode.rs` with `#[path]`.

Coverage: `-nf`/`-rf`/`-cf`, `-nfpayload.jq`, `-rfpayload.jq`, `-nf/path` and
`-nf./payload.jq`; the argv scanner catches `f` before any attached suffix is
examined. Shell-decoded, quoted and escaped option tokens are covered. The
scanner follows option operand state for `--arg`, `--argjson` and `--indent`;
`-L`, `--rawfile`, `--slurpfile`, `--argfile` and library/code-loading options
remain blocked. Tests cover an operand equal to `--`, a
consumed `--` followed by another option, `--args`/`--jsonargs`, and the real
standalone terminator. `--arg`/`--argjson` data values `-f` and `-nf` must not
be reinterpreted as flags, and the composed production read-only gate must
retain the harmless `jq --arg foo -nf '.'` fast path. Complete-validator
coverage includes consumed and post-`--` `--rawfile` tokens, actual `--rawfile`
and `-nf` options, shell-expansion uncertainty, and the `system()` guard.

The production Bash security module also runs checked-in captured-output
fixtures for its validator and shell-helper functions, including
AST-sensitive cases. These tests compare current Rust results with the recorded
fixture values. The suite does not rerun or independently verify the fixtures'
original legacy-runtime capture process.

The scanner is deliberately a bounded classifier, not a jq compatibility
implementation: a missing operand or unknown option spelling fails closed.
Short-option bundles are recognized one character at a time; attached suffixes
after `-f` are classified as unsafe without needing to decide whether jq accepts
them as a path. A `--` argv token ends option parsing only when a value-taking
option has not consumed it. `-L` is blocked at recognition, so the scanner need
not interpret its library-path operand.

The tests call the real security battery, read-only classifier and composed
read-only gate. No Bash/jq process, script, file read, credentials or repository
probe is needed.

The same harness also compiles the production PowerShell mode and path
validators under `crate::tools`, their canonical module owner after the
relocation from `permissions.rs`. Three focused regressions exercise the
unparsed-AST fail-closed branches and system-root removal denial. The harness
stubs only unrelated PowerShell read-only helper predicates that these cases do
not call. The root all-features check verifies the production module wiring.

## Execution boundary

This harness is listed in `tests/run-regressions.ps1`; the standalone package
does not run as part of the root binary test target.

Run this suite through the managed storage wrapper so Cargo cache, target and
temporary files stay under `E:\claudex\test`:

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--offline', '--manifest-path', 'tests/jq-readonly/Cargo.toml') -Confirm:$false
```
