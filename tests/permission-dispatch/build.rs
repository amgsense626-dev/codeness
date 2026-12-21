fn main() {
    println!("cargo:rerun-if-changed=../../build.rs");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-env-changed=CODENESS_SOURCE_REVISION");
    println!("cargo:rerun-if-env-changed=CODENESS_SOURCE_DIRTY");
    println!(
        "cargo:rustc-env=CODENESS_BUILD_TARGET={}",
        env_value("TARGET")
    );
    println!(
        "cargo:rustc-env=CODENESS_SOURCE_REVISION={}",
        source_revision()
    );
    println!("cargo:rustc-env=CODENESS_SOURCE_DIRTY={}", source_dirty());
}

fn env_value(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| "unknown".to_owned())
}

fn source_revision() -> String {
    let value = std::env::var("CODENESS_SOURCE_REVISION")
        .ok()
        .or_else(|| std::env::var("GITHUB_SHA").ok());
    if let Some(value) = value.filter(|value| valid_revision(value)) {
        return value;
    }

    let Ok(output) = std::process::Command::new("git")
        .args(["-C", "../..", "rev-parse", "--verify", "HEAD"])
        .output()
    else {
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

    let Ok(output) = std::process::Command::new("git")
        .args([
            "-C",
            "../..",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ])
        .output()
    else {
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
