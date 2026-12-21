//! Filesystem and Git primitives for managed worktrees.
//!
//! This std-only leaf is shared by lifecycle and tool sessions, and is exercised
//! directly by the isolated regression harness in `tests/worktree-session`.

use std::{
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
    process::{Command, Output},
};

const MAX_WORKTREE_SLUG_LENGTH: usize = 64;

fn validate_slug(slug: &str) -> Result<(), String> {
    if slug.len() > MAX_WORKTREE_SLUG_LENGTH {
        return Err(format!(
            "Invalid worktree name: must be {MAX_WORKTREE_SLUG_LENGTH} characters or fewer (got {})",
            slug.len()
        ));
    }
    for segment in slug.split('/') {
        if segment == "." || segment == ".." {
            return Err(format!(
                "Invalid worktree name \"{slug}\": must not contain \".\" or \"..\" path segments"
            ));
        }
        if segment.is_empty()
            || !segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err(format!(
                "Invalid worktree name \"{slug}\": each \"/\"-separated segment must be non-empty and contain only letters, digits, dots, underscores, and dashes"
            ));
        }
    }
    Ok(())
}

fn flatten_slug(slug: &str) -> String {
    slug.replace('/', "+")
}

fn display_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    PathBuf::from(text.as_ref())
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn absolute_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    normalize_path(&display_path(&joined))
}

/// Resolve existing links; for a stale (missing) worktree, resolve its nearest
/// existing ancestor and append the missing tail. A dangling link or an
/// inaccessible component is an error rather than a lexical containment pass.
fn resolved_path(path: &Path) -> io::Result<PathBuf> {
    let absolute = absolute_path(path);
    match fs::canonicalize(&absolute) {
        Ok(path) => return Ok(normalize_path(&display_path(&path))),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        Err(_) => {}
    }

    let mut cursor = absolute;
    let mut missing = Vec::<OsString>::new();
    loop {
        match fs::symlink_metadata(&cursor) {
            Ok(_) => {
                // This includes dangling symlinks and other reparse points that
                // canonicalize could not resolve. Do not treat them as missing.
                let resolved = fs::canonicalize(&cursor)?;
                let mut resolved = normalize_path(&display_path(&resolved));
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return Ok(normalize_path(&resolved));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let Some(name) = cursor.file_name().map(OsString::from) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no existing ancestor for managed worktree path",
            ));
        };
        missing.push(name);
        if !cursor.pop() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no existing ancestor for managed worktree path",
            ));
        }
    }
}

/// Require the record to name exactly the slug-derived managed path and ensure
/// its real location remains under the canonical repository root. This also
/// checks stale paths through their nearest existing parent, so a junction in a
/// managed parent cannot turn a missing path into an escape.
pub fn ensure_contained_worktree(repository: &Path, name: &str, path: &Path) -> Result<(), String> {
    validate_slug(name)?;
    let repository = fs::canonicalize(repository).map_err(|error| {
        format!(
            "could not resolve repository {}: {error}",
            repository.display()
        )
    })?;
    let repository = normalize_path(&display_path(&repository));
    let actual = resolved_path(path).map_err(|error| {
        format!(
            "could not resolve worktree path {}: {error}",
            path.display()
        )
    })?;
    if !actual.starts_with(&repository) {
        return Err(format!(
            "Refusing to use worktree outside repository {}: {} resolves to {}",
            repository.display(),
            path.display(),
            actual.display()
        ));
    }

    let leaf = flatten_slug(name);
    let candidates = [".claude", ".codeness"]
        .map(|managed_root| repository.join(managed_root).join("worktrees").join(&leaf));
    for candidate in candidates {
        let expected = resolved_path(&candidate).map_err(|error| {
            format!(
                "could not resolve managed worktree path {}: {error}",
                candidate.display()
            )
        })?;
        if expected.starts_with(&repository) && expected == actual {
            return Ok(());
        }
    }

    Err(format!(
        "Refusing to use worktree outside the managed roots for {}: {} (record name {:?})",
        repository.display(),
        path.display(),
        name
    ))
}

fn git(args: &[&str], cwd: &Path) -> io::Result<Output> {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
}

fn is_transient_git_lock(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("index.lock")
        || lower.contains("another git process")
        || lower.contains("could not lock")
        || (lower.contains("unable to create") && lower.contains(".lock"))
}

fn git_with_lock_retry(args: &[&str], cwd: &Path) -> io::Result<Output> {
    let mut last = None;
    for attempt in 0..4u32 {
        let output = git(args, cwd)?;
        if output.status.success() {
            return Ok(output);
        }
        if !is_transient_git_lock(&String::from_utf8_lossy(&output.stderr)) {
            return Ok(output);
        }
        last = Some(output);
        std::thread::sleep(std::time::Duration::from_millis(50 * (1u64 << attempt)));
    }
    Ok(last.expect("at least one attempt ran"))
}

/// Prune stale registrations and add the named worktree without ever resetting
/// an existing branch. An existing branch is checked out at its current tip;
/// only a genuinely new branch is based on HEAD.
pub fn create_worktree_preserving_branch(
    repository: &Path,
    path: &Path,
    branch: &str,
) -> Result<(), String> {
    // A just-removed directory can still have fresh admin metadata, so the
    // default prune expiry would leave its registration blocking this path.
    let _ = git(&["worktree", "prune", "--expire", "now"], repository);
    add_worktree_preserving_branch(repository, path, branch)
}

/// Add at an existing branch's current tip, or create that branch at HEAD.
pub(crate) fn add_worktree_preserving_branch(
    repository: &Path,
    path: &Path,
    branch: &str,
) -> Result<(), String> {
    let branch_ref = format!("refs/heads/{branch}");
    let exists = git(
        &["show-ref", "--verify", "--quiet", &branch_ref],
        repository,
    )
    .map_err(|error| format!("could not inspect worktree branch {branch}: {error}"))?;
    let path_text = path.to_string_lossy().into_owned();
    let output = if exists.status.success() {
        git_with_lock_retry(
            &["worktree", "add", "--", &path_text, &branch_ref],
            repository,
        )
    } else if exists.status.code() == Some(1) {
        git_with_lock_retry(
            &["worktree", "add", "-b", branch, "--", &path_text, "HEAD"],
            repository,
        )
    } else {
        return Err(format!(
            "could not inspect worktree branch {branch}: {}",
            String::from_utf8_lossy(&exists.stderr).trim()
        ));
    }
    .map_err(|error| format!("could not run git worktree add: {error}"))?;

    if !output.status.success() {
        return Err(format!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// Require the checkout root and its live registration to name the same path.
/// Parent-repository discovery alone would also accept an ordinary subdirectory.
pub(crate) fn is_registered_worktree(repository: &Path, path: &Path) -> Result<bool, String> {
    let target = resolved_path(path)
        .map_err(|error| format!("could not resolve worktree {}: {error}", path.display()))?;
    let top = git(&["rev-parse", "--show-toplevel"], path)
        .map_err(|error| format!("could not inspect worktree {}: {error}", path.display()))?;
    if !top.status.success() {
        return Ok(false);
    }
    let top = String::from_utf8_lossy(&top.stdout);
    let Some(top) = top.lines().next().filter(|line| !line.is_empty()) else {
        return Ok(false);
    };
    let top = resolved_path(Path::new(top))
        .map_err(|error| format!("could not resolve worktree root {top}: {error}"))?;
    if top != target {
        return Ok(false);
    }

    let output = git(&["worktree", "list", "--porcelain"], repository)
        .map_err(|error| format!("could not list registered worktrees: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git worktree list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let output = String::from_utf8_lossy(&output.stdout);
    let mut matches = false;
    let mut prunable = false;
    for line in output.lines().chain(std::iter::once("")) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if matches && !prunable {
                return Ok(true);
            }
            matches = false;
            prunable = false;
        } else if let Some(candidate) = line.strip_prefix("worktree ") {
            matches = resolved_path(Path::new(candidate)).map_err(|error| {
                format!("could not resolve registered worktree {candidate}: {error}")
            })? == target;
        } else if matches && line.starts_with("prunable ") {
            prunable = true;
        }
    }
    Ok(false)
}

fn valid_sha(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Return the actual symbolic HEAD branch, or None for a detached HEAD.
pub(crate) fn symbolic_head_branch(worktree: &Path) -> Option<String> {
    let output = git(&["symbolic-ref", "--quiet", "HEAD"], worktree).ok()?;
    if !output.status.success() {
        return None;
    }
    let reference = String::from_utf8_lossy(&output.stdout);
    let branch = reference.trim().strip_prefix("refs/heads/")?;
    (!branch.is_empty()).then(|| branch.to_owned())
}

pub(crate) fn resolve_launch_branch_tip(worktree: &Path, branch: &str) -> Option<String> {
    // Ref validation happens before the name is interpolated into a revision;
    // the resulting ref is also prefixed with refs/heads/, so it cannot be an
    // option to either Git command.
    let reference = format!("refs/heads/{branch}");
    let valid = git(&["check-ref-format", &reference], worktree).ok()?;
    if !valid.status.success() {
        return None;
    }
    let revision = format!("{reference}^{{commit}}");
    let output = git(&["rev-parse", "--verify", &revision], worktree).ok()?;
    if !output.status.success() {
        return None;
    }
    let tip = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    valid_sha(&tip).then_some(tip)
}

fn uncommitted_status(worktree: &Path) -> io::Result<Output> {
    git(
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--ignored=matching",
        ],
        worktree,
    )
}

/// Include ignored files: Git otherwise removes them during a clean-worktree
/// removal without showing them in the default status output.
pub(crate) fn worktree_has_uncommitted_changes(worktree: &Path) -> Result<bool, String> {
    let status = uncommitted_status(worktree)
        .map_err(|error| format!("could not inspect worktree {}: {error}", worktree.display()))?;
    if !status.status.success() {
        return Err(format!(
            "could not inspect worktree {}: {}",
            worktree.display(),
            String::from_utf8_lossy(&status.stderr).trim()
        ));
    }
    Ok(!status.stdout.is_empty())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeChangeSummary {
    pub changed_files: usize,
    pub commits: usize,
    pub head: String,
}

fn current_head_commit(worktree: &Path) -> Option<String> {
    let output = git(&["rev-parse", "--verify", "HEAD^{commit}"], worktree).ok()?;
    if !output.status.success() {
        return None;
    }
    let head = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    valid_sha(&head).then_some(head)
}

/// Inspect a fixed HEAD so its verdict can later authorize branch deletion.
pub fn inspect_worktree_changes(
    worktree: &Path,
    original_head_commit: Option<&str>,
    original_branch: Option<&str>,
) -> Option<WorktreeChangeSummary> {
    let head = current_head_commit(worktree)?;
    let status = uncommitted_status(worktree).ok()?;
    if !status.status.success() {
        return None;
    }
    let changed_files = String::from_utf8_lossy(&status.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();

    let rev_list = if let Some(branch) = original_branch {
        let launch_tip = resolve_launch_branch_tip(worktree, branch)?;
        git(
            &["rev-list", "--count", &head, "--not", &launch_tip],
            worktree,
        )
        .ok()?
    } else {
        let baseline = original_head_commit?;
        if !valid_sha(baseline) {
            return None;
        }
        let range = format!("{baseline}..{head}");
        git(&["rev-list", "--count", &range], worktree).ok()?
    };
    if !rev_list.status.success() {
        return None;
    }
    let commits = String::from_utf8_lossy(&rev_list.stdout)
        .trim()
        .parse::<usize>()
        .ok()?;
    Some(WorktreeChangeSummary {
        changed_files,
        commits,
        head,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn count_worktree_changes(
        worktree: &Path,
        original_head_commit: Option<&str>,
        original_branch: Option<&str>,
    ) -> Option<(usize, usize)> {
        inspect_worktree_changes(worktree, original_head_commit, original_branch)
            .map(|summary| (summary.changed_files, summary.commits))
    }

    struct TestRepo {
        root: PathBuf,
        repository: PathBuf,
        worktree: PathBuf,
        external: PathBuf,
    }

    impl TestRepo {
        fn new() -> Self {
            let base = std::env::temp_dir();
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = base.join(format!("worktree-safety-{}-{unique}", std::process::id()));
            let repository = root.join("repository");
            let worktree = repository.join(".claude/worktrees/topic");
            let external = root.join("external");
            fs::create_dir_all(&repository).unwrap();
            Self {
                root,
                repository,
                worktree,
                external,
            }
        }

        fn git(&self, args: &[&str], cwd: &Path) -> Output {
            let output = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_ASKPASS", "")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", self.root.join("no-global-config"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            output
        }

        fn init(&self) -> String {
            self.git(&["init", "-b", "main"], &self.repository);
            fs::write(self.repository.join("base.txt"), "base\n").unwrap();
            self.git(
                &[
                    "-c",
                    "user.name=Regression Test",
                    "-c",
                    "user.email=regression@example.invalid",
                    "add",
                    "base.txt",
                ],
                &self.repository,
            );
            self.git(
                &[
                    "-c",
                    "user.name=Regression Test",
                    "-c",
                    "user.email=regression@example.invalid",
                    "commit",
                    "-m",
                    "base",
                ],
                &self.repository,
            );
            String::from_utf8_lossy(&self.git(&["rev-parse", "HEAD"], &self.repository).stdout)
                .trim()
                .to_owned()
        }
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn commit(repo: &TestRepo, path: &Path, file: &str, message: &str) {
        fs::write(path.join(file), format!("{message}\n")).unwrap();
        repo.git(
            &[
                "-c",
                "user.name=Regression Test",
                "-c",
                "user.email=regression@example.invalid",
                "add",
                file,
            ],
            path,
        );
        repo.git(
            &[
                "-c",
                "user.name=Regression Test",
                "-c",
                "user.email=regression@example.invalid",
                "commit",
                "-m",
                message,
            ],
            path,
        );
    }

    fn head(repo: &TestRepo, path: &Path) -> String {
        String::from_utf8_lossy(&repo.git(&["rev-parse", "HEAD"], path).stdout)
            .trim()
            .to_owned()
    }

    #[test]
    fn lifecycle_uses_worktree_git_leaf_directly() {
        let lifecycle = include_str!("lifecycle.rs");
        assert!(!lifecycle.contains(concat!("crate", "::tools::")));
        assert!(lifecycle.contains(concat!("crate", "::worktree_git::")));
    }

    #[test]
    fn recreating_stale_named_worktree_preserves_existing_branch_tip() {
        let repo = TestRepo::new();
        repo.init();
        create_worktree_preserving_branch(&repo.repository, &repo.worktree, "worktree-topic")
            .unwrap();
        commit(
            &repo,
            &repo.worktree,
            "unique.txt",
            "unique worktree commit",
        );
        let unique_tip = head(&repo, &repo.worktree);

        // Simulate an interrupted session: its directory is gone but Git still
        // has the worktree registration and the named branch still owns a commit.
        fs::remove_dir_all(&repo.worktree).unwrap();
        create_worktree_preserving_branch(&repo.repository, &repo.worktree, "worktree-topic")
            .unwrap();

        assert_eq!(head(&repo, &repo.worktree), unique_tip);
    }

    #[test]
    fn clean_unique_commits_are_loss_until_reachable_from_launch_branch() {
        let repo = TestRepo::new();
        let baseline = repo.init();
        create_worktree_preserving_branch(&repo.repository, &repo.worktree, "worktree-topic")
            .unwrap();
        commit(
            &repo,
            &repo.worktree,
            "unique.txt",
            "unique worktree commit",
        );

        assert_eq!(
            count_worktree_changes(&repo.worktree, Some(&baseline), Some("main")),
            Some((0, 1)),
            "a clean unique commit still requires discard confirmation"
        );
        fs::write(repo.worktree.join("dirty.txt"), "uncommitted\n").unwrap();
        assert_eq!(
            count_worktree_changes(&repo.worktree, Some(&baseline), Some("main")),
            Some((1, 1))
        );
        fs::remove_file(repo.worktree.join("dirty.txt")).unwrap();

        repo.git(&["merge", "--ff-only", "worktree-topic"], &repo.repository);
        assert_eq!(
            count_worktree_changes(&repo.worktree, Some(&baseline), Some("main")),
            Some((0, 0)),
            "a commit reachable from the launch branch is not lost by removal"
        );
    }

    #[test]
    fn ignored_uncommitted_file_requires_discard_confirmation() {
        let repo = TestRepo::new();
        let baseline = repo.init();
        commit(&repo, &repo.repository, ".gitignore", "ignored.txt");
        create_worktree_preserving_branch(&repo.repository, &repo.worktree, "worktree-topic")
            .unwrap();
        fs::write(repo.worktree.join("ignored.txt"), "uncommitted ignored\n").unwrap();
        assert_eq!(
            count_worktree_changes(&repo.worktree, Some(&baseline), Some("main")),
            Some((1, 0)),
            "ignored user data still requires explicit discard confirmation"
        );
    }

    #[test]
    fn missing_launch_branch_fails_closed() {
        let repo = TestRepo::new();
        let baseline = repo.init();
        create_worktree_preserving_branch(&repo.repository, &repo.worktree, "worktree-topic")
            .unwrap();
        assert_eq!(
            count_worktree_changes(&repo.worktree, Some(&baseline), Some("deleted-branch")),
            None
        );
    }

    #[test]
    fn stale_managed_path_is_contained_but_junction_escape_is_rejected() {
        let repo = TestRepo::new();
        repo.init();
        fs::create_dir_all(repo.worktree.parent().unwrap()).unwrap();
        assert!(ensure_contained_worktree(&repo.repository, "topic", &repo.worktree).is_ok());

        fs::remove_dir_all(repo.repository.join(".claude")).unwrap();
        fs::create_dir_all(&repo.external).unwrap();
        let managed_worktrees = repo.repository.join(".claude/worktrees");
        fs::create_dir_all(managed_worktrees.parent().unwrap()).unwrap();
        #[cfg(windows)]
        {
            let link = managed_worktrees.to_string_lossy().into_owned();
            let target = repo.external.to_string_lossy().into_owned();
            let quote = |path: &str| format!("'{}'", path.replace('\'', "''"));
            let command = format!(
                "New-Item -ItemType Junction -Path {} -Target {} | Out-Null",
                quote(&link),
                quote(&target)
            );
            let output = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(command)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "could not create temporary junction: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&repo.external, &managed_worktrees).unwrap();

        assert!(ensure_contained_worktree(&repo.repository, "topic", &repo.worktree).is_err());
    }
}
