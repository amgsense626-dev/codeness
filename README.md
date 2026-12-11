# CodeNess native CLI source

This directory contains the reviewed Windows native CLI source and its build
inputs. Builds use the pinned Rust 1.100.1 toolchain and the Windows MSVC build
tools. Rust 1.98 is the declared minimum, but this CI verifies the pinned version.

```powershell
cargo check --locked --all-features --lib --bins
cargo build --locked --release --all-features --bins
$targetDir = (cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json).target_directory
& (Join-Path $targetDir 'release/codeness.exe') --help
& (Join-Path $targetDir 'release/codeness.exe') --version
```

Grep/Glob require ripgrep on PATH, or CODENESS_RIPGREP_PATH pointing to rg.exe.
Runtime configuration and credentials belong in the user's config directory.
The CLI display version follows package.json legacyVersion when present; the
release version is Cargo.toml package.version. SOURCE-MANIFEST.json records the
exported files and their SHA256 hashes. It excludes its own hash.
package.json contains embedded version metadata; this source payload has no npm
launcher or npm publishing entry point, and it does not require Node.js to build.

This production-only payload omits development fixtures and benchmark targets.
Library/binary unit tests and library doctests are disabled; full regression
tests belong to the development checkout. A zero-test Cargo invocation is not
acceptance evidence. Development tests, property tests, and their fixtures must
be run from the separate development checkout before publication.

CI checks the committed file set and hashes, stages those exact files into an
isolated source tree, checks and builds that tree with the pinned toolchain, and
verifies help and the exact display version. This proves the source payload
builds and starts; it does not replace behavioral, provider, or TUI testing.
The workflow does not upload build caches, test materials, or executables.

Use `scripts/disk.ps1 -Initialize -PersistEnvironment -CheckOnly` to route
Cargo artifacts, dependency caches, compiler caches, and temporary files to
`E:\claudex`. Run builds with `-RunCargo` for the free-space guard. Daily
`-SchedulePrune` only removes expired, explicitly owned scratch directories;
clearing the build cache requires the separate `-Clean -Force` operation.

Remote Control currently supports `--spawn=same-dir` and `--spawn=session`.
Worktree mode fails explicitly until per-session checkout creation is wired.
Remote executable plugin bundles require HTTPS, including redirects; use a
local bundle file for development.
