# CodeNess native CLI source

This directory contains the reviewed Windows native CLI source and its build
inputs. Requires Rust 1.98+ and the Windows MSVC build tools.

```powershell
cargo check --locked --all-features --bins
cargo build --locked --release --all-features --bins
.\target\release\codeness.exe --help
```

Grep/Glob require ripgrep on PATH, or CODENESS_RIPGREP_PATH pointing to rg.exe.
Runtime configuration and credentials belong in the user's config directory.
The CLI display version follows package.json legacyVersion when present; the
release version is Cargo.toml package.version. SOURCE-MANIFEST.json records the
exported files and their SHA256 hashes. It excludes its own hash.
