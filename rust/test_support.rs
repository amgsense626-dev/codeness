// Shared test-support: a scratch root every fixture can write to that is
// **outside any git repository** and **stable across the run**.
//
// (Plain `//` comments, not `//!`, because this file is `include!`d into the
// integration `tests/support/mod.rs` as well as `mod`-declared in the bin.)
//
// ## Why this module exists
//
// `cargo test --all-targets` cannot be run green in one shot on this host
// because of a two-sided trap that several rounds hit independently:
//
// 1. `%TEMP%` (`C:\Users\ADMINI~1\...`) can deny writes to a cwd-scoped child
//    process. The teleport real-git bundle tests and the `tty::prompt_editor`
//    production wrapper fail with `EACCES` / git's
//    `Unable to create '...bundle.lock': Permission denied`.
// 2. A scratch directory **inside** the checkout is writable, but then
//    `teleport::find_git_root` / `skills::is_git_repository` walk up into the
//    real repository, so tests whose whole premise is "this is *not* a repo"
//    (`find_git_root_walks_up_to_git_dir_or_file`'s `bare` case,
//    `is_git_repository(tempdir())` returning `false`) invert and fail as if
//    they had a logic bug.
//
// No single `TEMP` choice satisfies both families, so this helper finds a root
// that does: writable for a spawned child, and with no `.git` on any ancestor
// path. It **fails loudly** with the list of candidates it rejected and why
// when it cannot — this repository's FAIL-not-skip rule forbids a silent skip.
//
// ## How the root is chosen
//
// Candidate order (first that is both writable and outside a repo wins):
//
// 1. `$CODENESS_TEST_ROOT` — explicit override for CI or another host.
// 2. `$TEMP/codeness-tests` — the ordinary temp root. No checkout-local
//    `target` or top-level sibling directory is created.
//
// Both lexical and resolved ancestors must be outside repositories before the
// helper creates anything. The selected location is then probed for writability.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Check both the requested path and the destination of an existing junction.
/// The final scratch directory need not exist yet; do not create it to check.
pub fn inside_git_repository(dir: &Path) -> std::io::Result<bool> {
    fn has_git_ancestor(dir: &Path) -> std::io::Result<bool> {
        for ancestor in dir.ancestors() {
            match std::fs::symlink_metadata(ancestor.join(".git")) {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    let absolute = std::path::absolute(dir)?;
    if has_git_ancestor(&absolute)? {
        return Ok(true);
    }
    for ancestor in absolute.ancestors() {
        match std::fs::canonicalize(ancestor) {
            Ok(actual) => return has_git_ancestor(&actual),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

/// Create the directory and prove it is writable by writing and removing a
/// probe file. Returns the reason it is unusable so [`root`] can report every
/// rejected candidate.
fn writable(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| format!("create_dir_all: {error}"))?;
    use std::io::Write;
    let mut probe =
        tempfile::NamedTempFile::new_in(dir).map_err(|error| format!("create probe: {error}"))?;
    probe
        .write_all(b"ok")
        .map_err(|error| format!("write probe: {error}"))?;
    probe
        .close()
        .map_err(|error| format!("remove probe: {error}"))?;
    Ok(())
}

/// Candidate roots in priority order. See the module docs for the rationale.
fn candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(explicit) = std::env::var_os("CODENESS_TEST_ROOT") {
        out.push(PathBuf::from(explicit));
    }
    // The gate provides an external, isolated temp root. Do not fall back to
    // the checkout or create a top-level sibling work directory.
    out.push(std::env::temp_dir().join("codeness-tests"));
    out
}

fn checked_root(candidate: &Path) -> Result<PathBuf, String> {
    let absolute = std::path::absolute(candidate).map_err(|error| error.to_string())?;
    // Sandboxed hosts (an AppContainer or a path-filtering agent sandbox) can
    // make the checkout the only writable location while still refusing the
    // ordinary `%TEMP%`. On those hosts the outside-repository property is
    // impossible to satisfy, so an explicit opt-in lets the harness use a
    // checkout-local scratch root. The default keeps the CI guarantee: a root
    // inside a repository is still rejected unless the operator asks for it.
    let allow_inside_repo = std::env::var_os("CODENESS_TEST_ROOT_ALLOW_INSIDE_REPO")
        .is_some_and(|value| value == "1" || value == "true");
    if !allow_inside_repo && inside_git_repository(&absolute).map_err(|error| error.to_string())? {
        return Err("inside a git repository".to_owned());
    }
    writable(&absolute)?;
    Ok(absolute)
}

/// A writable, non-repository, run-stable scratch root.
///
/// Panics with a full report if no candidate qualifies — never skips.
pub fn root() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let mut rejected = Vec::new();
        for candidate in candidates() {
            match checked_root(&candidate) {
                Ok(root) => return root,
                Err(reason) => rejected.push(format!("{}: {reason}", candidate.display())),
            }
        }
        panic!(
            "no writable, non-repository test root on this host; set CODENESS_TEST_ROOT to one. \
             Candidates rejected:\n  {}",
            rejected.join("\n  ")
        );
    })
    .clone()
}

/// A scratch directory outside every repository, removed along with its contents on drop.
pub fn tempdir() -> tempfile::TempDir {
    let base = root();
    tempfile::Builder::new()
        .prefix("scratch-")
        .tempdir_in(&base)
        .unwrap_or_else(|error| {
            panic!(
                "could not create a TempDir under {}: {error}",
                base.display()
            )
        })
}

/// The process-wide guard for tests that mutate `CODENESS_CONFIG_DIR` /
/// `CLAUDE_CONFIG_DIR` / any other variable the settings resolver reads.
///
/// Several modules used to declare their **own** `Mutex` for this
/// (`config::PROCESS_ENV_GUARD`, `computer_use::lock::process_guard`,
/// `hooks`, `legacy_config`, `mcp`), which serialises each module against itself
/// and nothing against the others. Two different mutexes around the same
/// environment variable are not a lock: a test in one module can still see
/// another module's temporary `CODENESS_CONFIG_DIR`, which is what made
/// `config::tests::model_resolves_from_every_settings_document_at_the_measured_precedence`
/// and `save_global_config_backs_up_the_pre_write_bytes` fail under
/// `cargo test --bin codeness` while passing alone.
///
/// One static for the whole binary is the only shape that can work, because the
/// resource is the process environment, not a value owned by any module.
pub fn process_env_guard() -> std::sync::MutexGuard<'static, ()> {
    lock_test_env()
}

/// The one process-wide test-environment lock.
///
/// This lives here, not in `env_guard`, because this file is also `include!`d
/// into integration-test crates, whose root has no `env_guard` module. The
/// bin's `env_guard::EnvGuard` delegates to this function under `cfg(test)` so
/// both helper families still serialise against the same mutex.
pub fn lock_test_env() -> std::sync::MutexGuard<'static, ()> {
    static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The process-wide guard for tests that change (or depend on) the process
/// current directory.
///
/// The cwd is process state exactly like the environment: a test thread that
/// calls `set_current_dir` moves the ground under every other test that
/// resolves a relative path. It therefore takes the **same** lock as
/// [`process_env_guard`] and snapshots the directory when created, restoring it
/// on drop (during a panic unwind too). Declare it before any fixture whose
/// `Drop` restores the environment so the lock outlives those restores.
///
/// Two shapes cover the two ways a test touches the cwd:
///
/// * [`CwdGuard::hold`] for a test that calls something which chdirs
///   internally (`ExitWorktree`, `cleanupWorktree`) but wants to keep running
///   from the current directory until then;
/// * [`CwdGuard::enter`] for a test whose subject resolves relative paths and
///   that must run inside a fixture directory.
pub struct CwdGuard {
    previous: PathBuf,
    /// Declared last so the directory (and the lock) outlive every other field.
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl CwdGuard {
    /// Take the process lock and restore the current directory on drop without
    /// changing it.
    ///
    /// Use this for a test that calls a path which chdirs internally: the guard
    /// owns the process cwd for the test's lifetime so the chdir cannot leak
    /// into a parallel test or a later one.
    pub fn hold() -> Self {
        let lock = process_env_guard();
        let previous = std::env::current_dir().expect("the process cwd is readable");
        Self {
            previous,
            _lock: lock,
        }
    }

    /// Take the process lock, change into `path`, and restore the previous
    /// directory on drop.
    ///
    /// Use this for a test whose subject resolves relative paths from the
    /// process cwd. A failed entry panics loudly (this repository's
    /// FAIL-not-skip rule) and still restores the directory.
    pub fn enter(path: &Path) -> Self {
        let guard = Self::hold();
        std::env::set_current_dir(path).unwrap_or_else(|error| {
            panic!(
                "could not enter the fixture cwd {}: {error}",
                path.display()
            )
        });
        guard
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        // Still holding the process lock: put the directory back before any
        // other test can observe it.
        std::env::set_current_dir(&self.previous).unwrap_or_else(|error| {
            panic!(
                "could not restore the process cwd {}: {error}",
                self.previous.display()
            )
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_fixture_under_a_worktree_git_file_is_detected_without_creation() {
        let worktree = super::tempdir();
        let candidate = worktree.path().join("missing").join("scratch");
        assert!(!super::inside_git_repository(&candidate).unwrap());
        std::fs::write(worktree.path().join(".git"), b"gitdir: synthetic\n").unwrap();
        assert!(super::inside_git_repository(&candidate).unwrap());
        assert!(!worktree.path().join("missing").try_exists().unwrap());
    }

    #[test]
    fn fixture_root_is_writable_outside_the_checkout_and_any_repository() {
        let root = super::root();
        let checkout = std::fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap();
        let actual = std::fs::canonicalize(&root).unwrap();
        assert!(
            !actual.starts_with(&checkout),
            "fixtures must not write into {}: {}",
            checkout.display(),
            actual.display()
        );
        assert!(!super::inside_git_repository(&actual).unwrap());
        let scratch = super::tempdir();
        let created = std::fs::canonicalize(scratch.path()).unwrap();
        assert_eq!(created.parent(), Some(actual.as_path()));
        let marker = created.join("write-test");
        std::fs::write(&marker, b"isolated").unwrap();
        assert_eq!(std::fs::read(marker).unwrap(), b"isolated");
        drop(scratch);
        assert!(!created.exists());
    }
}
