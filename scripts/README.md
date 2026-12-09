# Developer scripts

## Windows: E-drive storage and space protection

`dev.bat`, `test.bat`, `nextest.bat`, `release.bat`, and Cargo operations in
`setup.bat` run through `workspace.ps1`. For this local checkout it pins Cargo
home/install caches to `E:\claudex\cargo-home`, the build target to the checkout's
`target`, temporary files to `E:\claudex\workspace-temp\<checkout-hash>`, and npm
cache to `E:\claudex\npm-cache`. The caller's environment is restored afterwards.
Existing system Rust toolchains are reused; this does not move Rustup itself.
Each checkout has a stable private scratch namespace outside repositories, so
repository-aware test fixtures work without allowing temporary files inside a
checkout. The wrapper rejects scratch with a `.git` ancestor or a reparse point
and does not change ACLs. Existing `target\workspace-temp` evidence is retained.

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\workspace.ps1 status
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\workspace.ps1 run check --locked --all-features --bin codeness
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\workspace.ps1 clean -WhatIf
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\workspace.ps1 clean
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\workspace.ps1 clean -CargoTarget
powershell -NoProfile -ExecutionPolicy Bypass -File tests\workspace_storage.test.ps1
```

The default reserve is 15 GiB. It refuses a build below that reserve, checks
space every second while Cargo runs, and stops only that invocation's process
job if the reserve is exhausted. A storage lock serializes wrapper invocations.
Cargo starts suspended, is assigned to that private job, and resumes only after
assignment succeeds; an assignment failure terminates the unstarted process.
`dev.bat run` uses inherited terminal handles so the TUI retains interactive
input. Output from build/check/test commands is drained from both streams.

Use `workspace.ps1 run -PreserveScratch <cargo-command> ...` when validating a
dirty checkout or retaining failure evidence. This skips automatic scratch
cleanup without updating its schedule marker; storage containment, the build
lease, and free-space protection remain enabled. Place the switch before the
Cargo command. It does not permit explicit cleanup or change Cargo arguments.

Before a normal run, at most once per day, the wrapper removes owned scratch older
than two days. A recent descendant protects its entire containing tree. Cleanup
refuses while Cargo/Rust processes run and rejects reparse-point paths. Explicit
`clean` uses the same retention policy and keeps Cargo's shared registry. To
discard compiled artifacts, use `scripts\workspace.ps1 clean -CargoTarget`,
`scripts\dev.bat clean`, or `scripts\clean.bat`; these run `cargo clean` with the
checkout target pinned under `E:\claudex` and can still free space below the
build reserve. `-WhatIf` reports the target cleanup without starting Cargo.

Storage/toolchain overrides such as `--target-dir`, `--build-dir`, `--root`,
`--config`, and `+nightly` are rejected before Cargo's `--` separator. Application
and test arguments after that separator are passed through unchanged. Raw Cargo
commands, npm scripts, other third-party tools, and a checkout outside
`E:\claudex` do not inherit this local wrapper policy automatically.

`install-local.ps1` installs the exact executable reported by Cargo's
`compiler-artifact` JSON for this checkout, including a configured target-triple
directory. To install an existing build, pass `-NoBuild -SourceBinary <exact-path>`;
the installer requires an explicit path under `E:\claudex` instead of inferring a
possibly stale `release\codeness.exe`.

## Filtered native source release

The GitHub Release workflow generates `codeness-source-<tag>.zip` from the
reviewed allowlist in `export-source.py`, verifies the exact archive contents
against `SOURCE-MANIFEST.json`, and publishes a SHA-256 sidecar. These are the
only explicit release assets; executables are built and checked but are not
uploaded or attached by this workflow. A Windows gate
extracts that ZIP, builds it with `--locked --release --all-features`, and checks
the resulting binary's help and exact version. Publishing depends on this gate
and downloads the same immutable archive artifact; it does not export another
copy after verification. The source ZIP
contains the Rust CLI and its required build inputs; tests, fixtures, caches,
and unrelated checkout files are excluded. `test_export_source.py` and
`test_archive_source.py` run in the release test gate.

## Windows: nextest with a clean environment

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\workspace.ps1 run install cargo-nextest --locked
scripts\nextest.bat            # whole suite
scripts\nextest.bat unit       # codeness binary unit tests (serial groups apply)
scripts\nextest.bat clean      # remove expired workspace-owned scratch
```

`nextest.bat` clears the same host-injected `CLAUDE_*`/`ANTHROPIC_*`/`CODENESS_*`/`OPENAI_*`/`DOGE_*` variables as CI, then runs `cargo nextest run --locked --all-features` through the storage wrapper. Groups, slow-timeouts, and the no-retry policy live in `.config/nextest.toml`; the wrapper never retries a failed test.

Nextest overrides match the full Rust test path, so verify a filter after editing the config. Each command below should list the named test and no other test; no test output means the filter does not match:

```powershell
cargo nextest list --locked --all-features -E "binary(codeness) and test(=commands::tests::status_text_delegates_to_its_own_cwd_lookup)"
cargo nextest list --locked --all-features -E "binary(codeness) and test(=tools::shell_tools::tests::background_command_survives_the_call_and_its_output_file_grows)"
```

## Windows: serial cargo groups

```powershell
scripts\test.bat serial-groups
```

`scripts\serial-groups.txt` is the shared list used by local runs and CI. `scripts\test.bat serial-groups` clears the same host-injected provider variables as CI, then runs each filter with `--test-threads=1`. `scripts\check-serial-groups.ps1` validates the list against the binary's test inventory and fails if a filter matches zero tests.

## Windows: npm package payload

Node 24+ is required. The package ships only `bin\codeness.cjs` and the native `target\release\codeness.exe`; the whole Cargo target tree is not included.

```powershell
node scripts\prepare-package.cjs               # build release and verify the packaged layout
node scripts\prepare-package.cjs --verify-only # verify an already built layout
node --test tests\package_launcher.test.cjs    # launcher-only Node tests
```

`prepare-package.cjs` reads Cargo metadata, so it honors `CARGO_TARGET_DIR` and a target directory configured through Cargo. It copies the built binary into the fixed package layout and compares the launcher with the native executable for `--version`, `--help`, and an invalid option. `npm pack` and `npm publish` run it through `prepack`.

## Windows: fast100 TUI golden frames

Requires Windows (ConPTY), Python 3.8+, and a built `codeness.exe`. The wrapper clears host-injected provider variables, then resolves the binary from the explicit argument, `target\release\codeness.exe`, or `target\debug\codeness.exe`, in that order.

```powershell
cargo build --locked --release --bin codeness
scripts\tui_snapshots.bat check                                  # capture and compare, goldens untouched
scripts\tui_snapshots.bat generate target\release\codeness.exe    # recapture and overwrite the goldens
scripts\tui_snapshots.bat check target\release\codeness.exe --screen model --cols 80
```

The goldens are `tests\golden\fast100\tui_<screen>_<cols>x<rows>.txt` for `main`, `model`, and `config` at 80x24 and 120x30, plus `tui_snapshots.json`. `check` runs `tests\fast100_tui_snapshots.py --check` and compares only the visible grid after the `---` header separator; the header's binary path, exit status (`124` is the expected deadline kill), and byte counts are ignored. A mismatch or missing golden prints a unified diff and exits 1, leaving the fresh capture in `target\fast100-tui\actual\`. Exit 2 means the binary or arguments are invalid. `generate` overwrites the frames and manifest without comparing them, so review the diff before committing; never hand-edit a frame. Captures use a real Windows ConPTY and run serially, so do not run two capture jobs at once.

## Performance benchmarking scripts

### `run-benchmarks.sh`
Runs complete benchmark suite:
- Compilation time (clean, incremental, module change)
- Runtime performance (Criterion benchmarks)
- Command response times (hyperfine)
- Binary size analysis (cargo-bloat)

```bash
./scripts/run-benchmarks.sh
```

Results saved to `results/` directory.

### `record-baseline.sh`
Records benchmark results as baseline data:
- Extracts metrics from result files
- Updates `baseline_data/*.txt` files
- Ready for git commit

```bash
./scripts/record-baseline.sh
```

### `profile-memory.sh`
Monitors memory usage over time:
- Tracks RSS memory usage
- Samples every 5 seconds
- Useful for leak detection

```bash
./scripts/profile-memory.sh
```

## Requirements

Install tools:
```bash
cargo install hyperfine cargo-bloat criterion
```

## CI Integration

See `.github/workflows/benchmarks.yml` for automated benchmark runs on:
- Pull requests (compare against main)
- Main branch (update baselines)
- Nightly (regression detection)

## Disk management (Windows): `disk.ps1`

All lanes share one Cargo target cache at `E:\claudex\cargo-target-codeness`
(see `.cargo/config.toml` — relative `target-dir`, so other clones/CI get a
sibling cache of their own). `scripts/disk.ps1` stewards it:

```powershell
# Report cache sizes and free space on the cache drive (default, deletes nothing)
powershell -File scripts\disk.ps1

# Pre-build space guard: exit 1 when free space drops below the floor (20 GiB)
powershell -File scripts\disk.ps1 -CheckOnly -MinFreeGB 20

# Remove the superseded repo-local target\ and codeness temp dirs older than 7 days
powershell -File scripts\disk.ps1 -Prune

# Full cargo clean of the unified cache (asks first unless -Force)
powershell -File scripts\disk.ps1 -Clean

# Register a weekly scheduled prune (Mondays 04:00, task "CodenessDiskPrune")
powershell -File scripts\disk.ps1 -RegisterWeekly
```
