//! A stable sibling lock for cooperating configuration writers.
//!
//! The lock is separate from the document, because an atomic replacement
//! changes the document's file identity. Hold it across read, edit, backup and
//! commit. Never unlink the lock file: doing so would split waiting writers.

use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use fs4::{FileExt, TryLockError};

const LOCK_WAIT: Duration = Duration::from_secs(5);
const MAX_SYMLINK_DEPTH: usize = 40;

pub(super) fn run<T>(path: &Path, action: impl FnOnce() -> Result<T>) -> Result<T> {
    let _guard = acquire(path, LOCK_WAIT)?;
    action()
}

/// Lock the resolved final target and pass that exact target to the action.
/// This is for writers that must not resolve an alias a second time between
/// acquiring its lock and committing the document.
pub(super) fn run_resolved_target<T>(
    path: &Path,
    action: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    run_resolved_target_with_observer(path, action, |_| {})
}

fn run_resolved_target_with_observer<T>(
    path: &Path,
    action: impl FnOnce(&Path) -> Result<T>,
    observer: impl FnOnce(&Path),
) -> Result<T> {
    create_path_parent(path)?;
    let target = canonical_target(path)?;
    observer(&target);
    let _guard = acquire_target(&target, LOCK_WAIT)?;

    // The alias may have changed while this caller waited for the target lock.
    // Fail closed rather than committing while holding A's lock if `path` now
    // names B. The action receives `target`, not `path`, so it cannot resolve a
    // different target after this check.
    if canonical_target(path)? != target {
        bail!(
            "config path changed while waiting for config lock {}",
            path.display()
        );
    }
    action(&target)
}

/// Read/edit/commit all happen while the stable sibling lock is held. Load and
/// commit receive the same resolved target, so a leaf symlink cannot replace
/// the alias or split the lock. A no-op never calls commit, and a failed edit
/// leaves the document untouched.
pub(super) fn update<T>(
    path: &Path,
    load: impl FnOnce(&Path) -> Result<serde_json::Value>,
    edit: impl FnOnce(&mut serde_json::Value) -> Result<T>,
    commit: impl FnOnce(&Path, &serde_json::Value) -> Result<()>,
) -> Result<T> {
    run_resolved_target(path, |target| {
        let mut config = load(target)?;
        let before = config.clone();
        let result = edit(&mut config)?;
        if config != before {
            commit(target, &config)?;
        }
        Ok(result)
    })
}

/// Tolerant readers may substitute defaults, but a writer must distinguish a
/// missing document from unreadable, malformed or non-object data.
pub(super) fn read_object(path: &Path) -> Result<Option<serde_json::Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read config {}", path.display()));
        }
    };
    let config: serde_json::Value =
        serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))
            .with_context(|| format!("cannot update malformed configuration {}", path.display()))?;
    if !config.is_object() {
        bail!("cannot update non-object configuration {}", path.display());
    }
    Ok(Some(config))
}

fn acquire(path: &Path, timeout: Duration) -> Result<File> {
    create_path_parent(path)?;
    let target = canonical_target(path)?;
    acquire_target(&target, timeout)
}

fn create_path_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("could not create {}", parent.display()))
}

fn canonical_target(path: &Path) -> Result<PathBuf> {
    let resolved = resolve_symlink_chain(path)?;
    let resolved_parent = resolved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(fs::canonicalize(resolved_parent)?.join(
        resolved
            .file_name()
            .context("config path has no file name")?,
    ))
}

fn acquire_target(target: &Path, timeout: Duration) -> Result<File> {
    let lock = lock_path(target)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock)
        .with_context(|| format!("could not open config lock {}", lock.display()))?;
    let start = Instant::now();
    loop {
        match FileExt::try_lock(&file) {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if start.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => {
                bail!("timed out waiting for config lock {}", lock.display())
            }
            Err(error) => return Err(error).context("could not lock configuration"),
        }
    }
}

/// Resolve the final file symlink without replacing any link in the chain.
/// Dangling links resolve to their (possibly not-yet-existing) final target;
/// malformed or excessively deep chains fail closed.
pub(super) fn resolve_symlink_chain(path: &Path) -> Result<PathBuf> {
    let mut resolved = path.to_path_buf();
    let mut links_followed = 0;
    loop {
        let metadata = match fs::symlink_metadata(&resolved) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(resolved),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("could not inspect config path {}", resolved.display())
                });
            }
        };
        if !metadata.file_type().is_symlink() {
            return Ok(resolved);
        }

        links_followed += 1;
        if links_followed > MAX_SYMLINK_DEPTH {
            bail!("too many symbolic links in config path {}", path.display());
        }
        let link = fs::read_link(&resolved)
            .with_context(|| format!("could not read config symlink {}", resolved.display()))?;
        if link.is_absolute() {
            resolved = link;
        } else {
            let parent = resolved
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            resolved = parent.join(link);
        }
    }
}

fn lock_path(path: &Path) -> Result<PathBuf> {
    let mut name = path
        .file_name()
        .context("config path has no file name")?
        .to_os_string();
    name.push(".lock");
    Ok(path.with_file_name(name))
}

#[cfg(test)]
#[path = "../tests/config_transaction_regressions.rs"]
mod tests;
