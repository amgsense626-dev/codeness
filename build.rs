// Windows' default executable stack is 1 MiB. The interactive TUI's startup
// path (config/plugin discovery + terminal setup) occasionally exceeds it in
// debug builds, which surfaced as a flaky `thread 'main' has overflowed its
// stack` in `tui_pty_acceptance` (1 of 30 tests, varying by run). Relinking
// the binary with a 16 MiB main-thread stack made two consecutive full PTY
// runs 30/30; the same flag is safe for release builds and does not change
// behaviour.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-env-changed=CODENESS_SOURCE_REVISION");
    println!("cargo:rerun-if-env-changed=CODENESS_SOURCE_DIRTY");
    emit_source_metadata_rerun_triggers();
    println!(
        "cargo:rustc-env=CODENESS_BUILD_TARGET={}",
        env_value("TARGET")
    );
    println!(
        "cargo:rustc-env=CODENESS_SOURCE_REVISION={}",
        source_revision()
    );
    println!("cargo:rustc-env=CODENESS_SOURCE_DIRTY={}", source_dirty());

    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os != "windows" {
        return;
    }
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if env == "msvc" {
        println!("cargo:rustc-link-arg-bins=/STACK:16777216");
    } else {
        println!("cargo:rustc-link-arg-bins=-Wl,--stack,16777216");
    }
}

fn emit_source_metadata_rerun_triggers() {
    let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR").map(std::path::PathBuf::from)
    else {
        return;
    };

    let git_entry = manifest_dir.join(".git");
    if git_entry.is_file() {
        println!("cargo:rerun-if-changed={}", git_entry.display());
    }

    if let Some((git_dir, common_dir)) = git_directories(&manifest_dir, &git_entry) {
        let head = git_dir.join("HEAD");
        let reference_dir = common_dir.as_ref().unwrap_or(&git_dir);
        for path in [
            head.clone(),
            git_dir.join("index"),
            git_dir.join("commondir"),
            reference_dir.join("packed-refs"),
        ] {
            if path.is_file() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }

        if let Ok(head_contents) = std::fs::read_to_string(&head)
            && let Some(reference) = head_contents.trim().strip_prefix("ref: ")
        {
            let reference_dir = if reference.starts_with("refs/bisect/")
                || reference.starts_with("refs/worktree/")
                || reference.starts_with("refs/rewritten/")
            {
                &git_dir
            } else {
                reference_dir
            };
            // A packed reference has no loose file. Watching that missing path
            // makes Cargo rerun this build script on every invocation. Its
            // existing parent also detects a future loose reference.
            let mut path = reference_dir.join(reference);
            while !path.exists() && path.pop() {}
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }

        emit_worktree_rerun_triggers(&manifest_dir);
    }
}

fn git_directories(
    manifest_dir: &std::path::Path,
    git_entry: &std::path::Path,
) -> Option<(std::path::PathBuf, Option<std::path::PathBuf>)> {
    let git_dir = if git_entry.is_dir() {
        git_entry.to_path_buf()
    } else {
        let contents = std::fs::read_to_string(git_entry).ok()?;
        let path = contents.trim().strip_prefix("gitdir:")?.trim();
        let path = std::path::PathBuf::from(path);
        if path.is_absolute() {
            path
        } else {
            manifest_dir.join(path)
        }
    };

    let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|contents| {
            let path = std::path::PathBuf::from(contents.trim());
            if path.is_absolute() {
                path
            } else {
                git_dir.join(path)
            }
        });

    Some((git_dir, common_dir))
}

fn emit_worktree_rerun_triggers(manifest_dir: &std::path::Path) {
    let output = std::process::Command::new("git")
        .args(["-C"])
        .arg(manifest_dir)
        .args(["ls-files", "-co", "--exclude-standard", "-z"])
        .output();
    let Ok(output) = output else {
        return;
    };
    if !output.status.success() {
        return;
    }

    let mut directories = std::collections::BTreeSet::new();
    for relative in output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let relative = std::path::PathBuf::from(String::from_utf8_lossy(relative).as_ref());
        let path = manifest_dir.join(&relative);
        if !path.is_file() {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
        let mut parent = relative.parent();
        while let Some(directory) = parent {
            if directory.as_os_str().is_empty() {
                break;
            }
            directories.insert(manifest_dir.join(directory));
            parent = directory.parent();
        }
    }

    for directory in directories {
        println!("cargo:rerun-if-changed={}", directory.display());
    }
}

fn env_value(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| "unknown".to_owned())
}

fn source_revision() -> String {
    let from_environment = std::env::var("CODENESS_SOURCE_REVISION")
        .ok()
        .or_else(|| std::env::var("GITHUB_SHA").ok());
    if let Some(revision) = from_environment.filter(|value| valid_revision(value)) {
        return revision;
    }

    let output = std::process::Command::new("git")
        .args(["-C"])
        .arg(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_else(|| ".".into()))
        .args(["rev-parse", "--verify", "HEAD"])
        .output();
    let Ok(output) = output else {
        return "unknown".to_owned();
    };
    let revision = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if output.status.success() && valid_revision(&revision) {
        revision
    } else {
        "unknown".to_owned()
    }
}

fn valid_revision(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn source_dirty() -> String {
    if let Ok(value) = std::env::var("CODENESS_SOURCE_DIRTY")
        && matches!(value.as_str(), "true" | "false" | "unknown")
    {
        return value;
    }

    let output = std::process::Command::new("git")
        .args(["-C"])
        .arg(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_else(|| ".".into()))
        .args(["status", "--porcelain=v1", "--untracked-files=all"])
        .output();
    let Ok(output) = output else {
        return "unknown".to_owned();
    };
    if !output.status.success() {
        return "unknown".to_owned();
    }
    if output.stdout.is_empty() {
        "false".to_owned()
    } else {
        "true".to_owned()
    }
}
