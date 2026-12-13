//! Local installation bookkeeping and the source-only update boundary.
//!
//! No authenticated CodeNess binary release transport is configured. The CLI
//! must not query another product's versions, rewrite configuration, or claim
//! an upgrade after copying the running executable onto itself.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

use crate::native_installer::{BaseDirectories, LockEnv};

fn read_global_config() -> serde_json::Value {
    crate::config::SettingsPaths::resolve()
        .map(|paths| {
            crate::config::read_config_document_or_default(
                &paths.native_config_file(),
                &paths.backup_dir(),
            )
        })
        .unwrap_or(serde_json::Value::Null)
}

fn save_install_method(config: &mut serde_json::Value, method: &str) {
    if !config.is_object() {
        *config = serde_json::json!({});
    }
    config["installMethod"] = serde_json::Value::String(method.to_owned());
    if let Ok(paths) = crate::config::SettingsPaths::resolve() {
        let file = paths.native_config_file();
        let _ = crate::config::update_global_config(
            &file,
            &crate::config::default_global_config(),
            Some(&paths.backup_dir()),
            |current| {
                current["installMethod"] = serde_json::Value::String(method.to_owned());
                Ok(())
            },
        );
    }
}

pub(crate) fn record_install_method(method: &str) {
    let mut config = read_global_config();
    save_install_method(&mut config, method);
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn installer_platform() -> String {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    crate::native_installer::get_platform_string("win32", arch, false)
        .unwrap_or_else(|_| format!("win32-{arch}"))
}

/// Keep CodeNess data/cache and locks separate from the legacy installation.
pub(crate) fn install_directories(executable: &Path) -> Option<BaseDirectories> {
    let home = crate::config::home_dir()?;
    let config_dir = match std::env::var_os("CODENESS_CONFIG_DIR") {
        Some(value) => PathBuf::from(value),
        None => home.join(".codeness"),
    };
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("state"));
    let user_bin = executable.parent()?.to_path_buf();
    let mut dirs = BaseDirectories::from_roots(
        &config_dir.join("data"),
        &config_dir.join("cache"),
        &config_dir.join("state"),
        &user_bin,
        &installer_platform(),
    );
    dirs.locks = state_home.join("codeness").join("locks");
    dirs.executable = executable.to_path_buf();
    Some(dirs)
}

/// Copy and verify the requested local image; a no-copy result is successful
/// only when the installed bytes actually match the source.
pub(crate) fn stage_update(
    source: &Path,
    destination: &Path,
    now_ms: i64,
    log_error: &dyn Fn(&str),
) -> Result<()> {
    crate::native_installer::update_executable(destination, source, now_ms, log_error);
    if !crate::native_installer::is_possible_claude_binary(destination) {
        return Err(anyhow!(
            "Failed to create executable at {}. Source file exists: {}. Check write permissions to {}.",
            destination.display(),
            source.is_file(),
            destination.display()
        ));
    }
    match crate::native_installer::files_have_same_contents(destination, source) {
        Ok(true) => Ok(()),
        Ok(false) => Err(anyhow!(
            "Installed executable at {} does not match requested source {}.",
            destination.display(),
            source.display()
        )),
        Err(error) => Err(anyhow!(
            "Could not verify installed executable at {} against source {}: {}",
            destination.display(),
            source.display(),
            error
        )),
    }
}

// LOCAL_IMAGE_VERIFICATION_END

fn cleanup_renamed_executables(directory: &Path, executable: &Path) -> usize {
    let Some(executable_name) = executable.file_name().and_then(|value| value.to_str()) else {
        return 0;
    };
    let prefix = format!("{executable_name}.old.");
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(_) => return 0,
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(suffix) = name.strip_prefix(&prefix) else {
            continue;
        };
        if suffix.is_empty() || !suffix.chars().all(|character| character.is_ascii_digit()) {
            continue;
        }
        if std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn post_install_housekeeping(
    dirs: &BaseDirectories,
    executable: &Path,
    env: &LockEnv<'_>,
    now_ms: i64,
) {
    if let Some(directory) = executable.parent() {
        let _ = cleanup_renamed_executables(directory, executable);
    }
    let _ = crate::native_installer::cleanup_staging_dirs(
        &dirs.staging,
        now_ms,
        crate::native_installer::ORPHAN_AGE_MS,
        env.log,
    );
    if crate::native_installer::is_pid_based_locking_enabled(
        std::env::var("ENABLE_PID_BASED_VERSION_LOCKING")
            .ok()
            .as_deref(),
        false,
    ) {
        crate::native_installer::cleanup_stale_locks(&dirs.locks, env);
    }
    let Ok(scan) = crate::native_installer::scan_version_dir(&dirs.versions) else {
        return;
    };
    if scan.versions.is_empty() {
        return;
    }
    let protected = crate::native_installer::version_cleanup_protected(
        dirs,
        &scan.versions,
        Some(executable),
        env,
    );
    let _ = crate::native_installer::cleanup_old_versions(
        &dirs.versions,
        Some(executable),
        &protected,
        crate::native_installer::VERSION_RETENTION_COUNT as usize,
        now_ms,
        crate::native_installer::ORPHAN_AGE_MS,
        env.log,
    );
}

pub(crate) fn cleanup_after_install(executable: &Path) {
    let Some(dirs) = install_directories(executable) else {
        return;
    };
    let probe = crate::native_installer::SystemProcessProbe;
    let quiet = |_: &str| {};
    let now = now_ms();
    let env = LockEnv {
        probe: &probe,
        current_pid: std::process::id() as i64,
        current_exec_path: executable.display().to_string(),
        now_ms: now,
        log: &quiet,
        log_error: &quiet,
    };
    post_install_housekeeping(&dirs, executable, &env, now);
}

pub fn update_command() -> ! {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(
        stderr,
        "Automatic updates are unavailable for this source-only CodeNess build.\n\
         No CodeNess binary release transport is configured.\n\
         Build the reviewed Rust source, then run the new binary with `install --force`.\n\
         No update was installed."
    );
    let _ = stderr.flush();
    std::process::exit(1);
}
