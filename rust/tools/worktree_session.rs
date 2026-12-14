//! `EnterWorktree` / `ExitWorktree`: mid-session git worktree isolation.
//!
//! Ported from `src/tools/EnterWorktreeTool/EnterWorktreeTool.ts`,
//! `src/tools/ExitWorktreeTool/ExitWorktreeTool.ts` and the git branch of
//! `src/utils/worktree.ts`.
//!
//! Legacy layout, reproduced exactly:
//!
//! * directory `<repo root>/.claude/worktrees/<flattened slug>` (`/` -> `+`)
//! * branch `worktree-<flattened slug>`
//! * slug validated by `validateWorktreeSlug`: <= 64 chars, each `/`-separated
//!   segment non-empty, not `.`/`..`, and only `[a-zA-Z0-9._-]`
//!
//! The session keeps one [`WorktreeSession`] record and `ExitWorktree` refuses
//! to touch anything outside it — which is why `remove` needs `discard_changes`
//! when the worktree is dirty or has commits not reachable from the launch
//! branch. Both tools move the workspace root, so neither is parallel-batchable.
use super::workspace::Workspace;
use super::worktree_safety;
use crate::hooks::{HookBaseInput, HookCommand, HookContext, HookEvent, ProcessHooks};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
};

pub const ENTER_WORKTREE_TOOL_NAME: &str = "EnterWorktree";
pub const EXIT_WORKTREE_TOOL_NAME: &str = "ExitWorktree";
/// Legacy's `EnterWorktreeTool.prompt()` output, verbatim, rendered by
/// `src/tools/EnterWorktreeTool/prompt.ts:1` (`getEnterWorktreeToolPrompt`) and put on the
/// wire by `toolToAPISchema` -> `await tool.prompt({...})` (`src/utils/api.ts:169-178`) —
/// the field Rust's `providers.rs` `schema()` forwards as `&tool.description`.
///
/// Measured, not transcribed: `tests/golden/tool_descriptions_legacy.txt` row
/// `EnterWorktree`, **1337 bytes**, captured off the wire under bun from a clean `src/` at
/// `e9d4c49` (`git log e9d4c49..HEAD -- src/` is empty at this base, so the row is still
/// current). Ends with a newline, as legacy sends it.
///
/// The 91-byte string this replaces ("Creates an isolated worktree (via git or configured
/// hooks) and switches the session into it") is legacy's `description()` getter
/// (`src/tools/EnterWorktreeTool/EnterWorktreeTool.ts:56-57`), not what reaches the model.
/// The prompt text IS the invocation gate — "Use this tool ONLY when the user explicitly
/// asks to work in a worktree", "Never use this tool unless the user explicitly mentions
/// `worktree`" — so advertising only the abbreviation let the Rust binary invite proactive
/// worktree use that legacy forbids. Pinned byte-equal by
/// `tests/tool_description_fixture.rs::advertised_descriptions_equal_the_legacy_capture`.
pub const ENTER_WORKTREE_DESCRIPTION: &str = r#"Use this tool ONLY when the user explicitly asks to work in a worktree. This tool creates an isolated git worktree and switches the current session into it.

## When to Use

- The user explicitly says "worktree" (e.g., "start a worktree", "work in a worktree", "create a worktree", "use a worktree")

## When NOT to Use

- The user asks to create a branch, switch branches, or work on a different branch — use git commands instead
- The user asks to fix a bug or work on a feature — use normal git workflow unless they specifically mention worktrees
- Never use this tool unless the user explicitly mentions "worktree"

## Requirements

- Must be in a git repository, OR have WorktreeCreate/WorktreeRemove hooks configured in settings.json
- Must not already be in a worktree

## Behavior

- In a git repository: creates a new git worktree inside `.codeness/worktrees/` with a new branch based on HEAD
- Outside a git repository: delegates to WorktreeCreate/WorktreeRemove hooks for VCS-agnostic isolation
- Switches the session's working directory to the new worktree
- Use ExitWorktree to leave the worktree mid-session (keep or remove). On session exit, if still in the worktree, the user will be prompted to keep or remove it

## Parameters

- `name` (optional): A name for the worktree. If not provided, a random name is generated.
"#;
/// Legacy's `ExitWorktreeTool.prompt()` output, verbatim, rendered by
/// `src/tools/ExitWorktreeTool/prompt.ts:1` (`getExitWorktreeToolPrompt`) and put on the
/// wire by `toolToAPISchema` -> `await tool.prompt({...})` (`src/utils/api.ts:169-178`) —
/// the field Rust's `providers.rs` `schema()` forwards as `&tool.description`.
///
/// Measured, not transcribed: `tests/golden/tool_descriptions_legacy.txt` row
/// `ExitWorktree`, **1929 bytes**, captured off the wire under bun from a clean `src/` at
/// `e9d4c49` (`git log e9d4c49..HEAD -- src/` is empty at this base, so the row is still
/// current). Ends with a newline, as legacy sends it.
///
/// The 93-byte string this replaces ("Exits a worktree session created by EnterWorktree and
/// restores the original working directory") is legacy's `description()` getter
/// (`src/tools/ExitWorktreeTool/ExitWorktreeTool.ts:152-153`), not what reaches the model,
/// and it omitted the semantics the prompt carries: the `action: keep|remove` behaviour and
/// the `discard_changes` refusal rule.
///
/// This is why the hunk is not a one-line edit: `definitions_keep_the_legacy_schemas` in
/// this module asserted BOTH short strings by literal, so those assertions move with the
/// constants (retargeted to the golden rows the fixture reads, never deleted). Pinned
/// byte-equal by
/// `tests/tool_description_fixture.rs::advertised_descriptions_equal_the_legacy_capture`.
pub const EXIT_WORKTREE_DESCRIPTION: &str = r#"Exit a worktree session created by EnterWorktree and return the session to the original working directory.

## Scope

This tool ONLY operates on worktrees created by EnterWorktree in this session. It will NOT touch:
- Worktrees you created manually with `git worktree add`
- Worktrees from a previous session (even if created by EnterWorktree then)
- The directory you're in if EnterWorktree was never called

If called outside an EnterWorktree session, the tool is a **no-op**: it reports that no worktree session is active and takes no action. Filesystem state is unchanged.

## When to Use

- The user explicitly asks to "exit the worktree", "leave the worktree", "go back", or otherwise end the worktree session
- Do NOT call this proactively — only when the user asks

## Parameters

- `action` (required): `"keep"` or `"remove"`
  - `"keep"` — leave the worktree directory and branch intact on disk. Use this if the user wants to come back to the work later, or if there are changes to preserve.
  - `"remove"` — delete the worktree directory and its branch. Use this for a clean exit when the work is done or abandoned.
- `discard_changes` (optional, default false): only meaningful with `action: "remove"`. If the worktree has uncommitted files or commits not on the original branch, the tool will REFUSE to remove it unless this is set to `true`. If the tool returns an error listing changes, confirm with the user before re-invoking with `discard_changes: true`.

## Behavior

- Restores the session's working directory to where it was before EnterWorktree
- Clears CWD-dependent caches (system prompt sections, memory files, plans directory) so the session state reflects the original directory
- If a tmux session was attached to the worktree: killed on `remove`, left running on `keep` (its name is returned so the user can reattach)
- Once exited, EnterWorktree can be called again to create a fresh worktree
"#;

const MAX_WORKTREE_SLUG_LENGTH: usize = 64;

/// `validateWorktreeSlug`. Error strings are legacy's verbatim.
pub fn validate_worktree_slug(slug: &str) -> Result<()> {
    if slug.len() > MAX_WORKTREE_SLUG_LENGTH {
        bail!(
            "Invalid worktree name: must be {MAX_WORKTREE_SLUG_LENGTH} characters or fewer (got {})",
            slug.len()
        );
    }
    for segment in slug.split('/') {
        if segment == "." || segment == ".." {
            bail!(
                "Invalid worktree name \"{slug}\": must not contain \".\" or \"..\" path segments"
            );
        }
        let valid = !segment.is_empty()
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if !valid {
            bail!(
                "Invalid worktree name \"{slug}\": each \"/\"-separated segment must be non-empty and contain only letters, digits, dots, underscores, and dashes"
            );
        }
    }
    Ok(())
}

/// `flattenSlug` — `/` becomes `+`, which is legal in a git ref but rejected by
/// the slug allowlist, so the mapping is injective.
pub fn flatten_slug(slug: &str) -> String {
    slug.replace('/', "+")
}

/// `worktreeBranchName`.
pub fn worktree_branch_name(slug: &str) -> String {
    format!("worktree-{}", flatten_slug(slug))
}

/// `worktreePathFor`.
pub fn worktree_path_for(repo_root: &Path, slug: &str) -> PathBuf {
    repo_root
        .join(".claude")
        .join("worktrees")
        .join(flatten_slug(slug))
}

/// Allowlist for a branch we are willing to delete. This is stricter than git's
/// own `check-ref-format` in the places that matter for an argv position: no
/// leading dash, no parent traversal, no control/space characters.
fn is_safe_branch_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with(".lock")
        || name == "@"
        || name.contains("..")
        || name.contains("@{")
    {
        return false;
    }
    if name
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return false;
    }
    name.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'+' | b'-' | b'@')
    })
}

/// Collapse `.`/`..` and unify separators without touching the filesystem.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                // A `..` above a drive/UNC prefix stays at the root, like
                // `path.resolve` on Windows.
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
    // Verbatim (`\\?\C:\…`) is the form `canonicalize` produces but not the form
    // records or git speak; normalize it away so both sides compare equal.
    normalize_path(&display_path(&joined))
}

/// Real identity when possible, lexical identity for a path that no longer
/// exists (the stale-worktree case this module must still clean up).
fn path_identity(path: &Path) -> PathBuf {
    fs::canonicalize(path)
        .map(|resolved| normalize_path(&display_path(&resolved)))
        .unwrap_or_else(|_| absolute_path(path))
}

/// A git-created worktree may only be resumed, switched into, or removed when
/// the record still names the location this tool derives from the repository
/// and slug. The record is attacker-controlled session data; without this check
/// a forged `worktree_path` / `worktree_name` pair could direct Git at another
/// tree under the same repository.
///
/// Both `.claude` (the existing worktree layout) and `.codeness` (the branded
/// managed root) are accepted. The slug and containment checks apply to either
/// root; anything else is refused.
fn ensure_contained_worktree(repository: &Path, name: &str, path: &Path) -> Result<()> {
    worktree_safety::ensure_contained_worktree(repository, name, path).map_err(anyhow::Error::msg)
}

/// What `EnterWorktree` records for the session (`WorktreeSession`,
/// `src/utils/worktree.ts:140-154`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeSession {
    pub original_cwd: String,
    pub worktree_path: String,
    pub worktree_name: String,
    pub worktree_branch: Option<String>,
    /// `originalBranch` — the branch the launch directory had checked out when
    /// the worktree was created (`getBranch()`, `src/utils/worktree.ts:739`).
    /// `None` when `HEAD` was detached or the probe failed, which is also
    /// legacy's answer: `getBranch()` returns the `"HEAD"` sentinel there and
    /// `computeBranch` (`src/utils/git/gitFilesystem.ts:500-510`) yields it for
    /// a detached `HEAD`, but the record field is `Option<String>` here, so the
    /// sentinel is not persisted as a branch name.
    ///
    /// Nothing on the Rust render path reads it yet (`StatusLine.tsx:123` is
    /// legacy's only consumer); it is captured because the transcript record
    /// `saveWorktreeState` writes carries it (`sessionStorage.ts:2947`), and a
    /// resumed session must round-trip what it recorded.
    pub original_branch: Option<String>,
    /// `originalHeadCommit` — the baseline `ExitWorktree` falls back to when
    /// no launch branch was recorded. `None` (the hook-based-VCS case) makes a
    /// removal fail closed.
    pub original_head_commit: Option<String>,
    /// The repository the worktree was created in, needed for `git worktree remove`.
    pub repository: String,
    pub tmux_session_name: Option<String>,
    /// `hookBased` (`src/utils/worktree.ts:149`) — the worktree was created by
    /// a `WorktreeCreate` hook rather than by `git worktree add`, so its
    /// cleanup belongs to the `WorktreeRemove` hook and never to git
    /// (`cleanupWorktree` splits on exactly this flag,
    /// `src/utils/worktree.ts:825-855`).
    ///
    /// [`enter`] sets this from the arm it took: `true` when a
    /// `WorktreeCreate` hook produced the tree (`src/utils/worktree.ts:721-728`),
    /// `false` for the git arm. `true` also reaches this type through
    /// [`Self::from_persisted`], i.e. a session recorded by legacy, and it must
    /// survive the round trip or `remove` takes the git arm against a non-git
    /// tree.
    pub hook_based: bool,
    /// `sessionId` (`src/utils/worktree.ts:147`) — the id of the session that
    /// **created** the worktree, not of whichever session last wrote the
    /// record. Legacy sets it once, in `createWorktreeForSession`
    /// (`:725`, `:763`), from `getSessionId()`, and `saveWorktreeState` copies
    /// it verbatim (`src/utils/sessionStorage.ts:2949`), so a re-write can never
    /// restamp it.
    ///
    /// `None` means "unknown": a record restored from a transcript that carried
    /// no id (or an empty one), or a record a test built by hand. Only then does
    /// [`Self::to_persisted`] fall back to the id of the writer, which is what
    /// this port did unconditionally before the field existed — and what made a
    /// resumed session's re-write claim it had created someone else's worktree.
    pub session_id: Option<String>,
}

impl WorktreeSession {
    /// The fields `outputSchema` exposes plus what cleanup needs.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Value {
        json!({
            "worktreePath": self.worktree_path,
            "worktreeBranch": self.worktree_branch,
            "worktreeName": self.worktree_name,
            "originalCwd": self.original_cwd,
            "originalHeadCommit": self.original_head_commit,
            "repository": self.repository,
            "tmuxSessionName": self.tmux_session_name,
        })
    }

    /// The transcript record for this tool-level worktree session
    /// (`sessionStorage.ts:2937-2947`). `repository` is a tool-only field with
    /// no legacy counterpart on `PersistedWorktreeSession` and is dropped;
    /// every other field travels so the record a `--resume` reads back is the
    /// one the session actually recorded — including `originalBranch` and
    /// `hookBased`, both of which `saveWorktreeState` writes (`:2942`, `:2946`).
    ///
    /// `hook_based` is carried, not forced to `false`: `saveWorktreeState`
    /// copies `worktreeSession.hookBased` verbatim, so a record restored from a
    /// hook-based session and then re-persisted must still be hook-based —
    /// otherwise the flag is silently lost on the first re-write and the next
    /// `remove` takes the git arm against a tree git never created.
    /// `session_id` is the id of the session *writing* the record. Legacy never
    /// writes that value: `saveWorktreeState` copies `worktreeSession.sessionId`
    /// (`src/utils/sessionStorage.ts:2949`), which `createWorktreeForSession`
    /// stamped with the creating session's id (`src/utils/worktree.ts:725`,
    /// `:763`) and nothing ever overwrites. So the record's own id wins and the
    /// caller's is the fallback for a record that has none — see
    /// [`WorktreeSession::session_id`]. Using the writer unconditionally is what
    /// made a resumed session's re-write claim it had created a worktree it only
    /// re-entered.
    pub fn to_persisted(&self, session_id: &str) -> crate::session::PersistedWorktreeSession {
        crate::session::PersistedWorktreeSession {
            original_cwd: self.original_cwd.clone(),
            worktree_path: self.worktree_path.clone(),
            worktree_name: self.worktree_name.clone(),
            worktree_branch: self.worktree_branch.clone(),
            original_branch: self.original_branch.clone(),
            original_head_commit: self.original_head_commit.clone(),
            session_id: self
                .session_id
                .clone()
                .unwrap_or_else(|| session_id.to_owned()),
            tmux_session_name: self.tmux_session_name.clone(),
            hook_based: self.hook_based,
        }
    }

    /// Rebuild the tool-level record from the session's persisted one —
    /// legacy's `restoreWorktreeSession(worktreeSession)`
    /// (`src/utils/sessionRestore.ts:359`).
    ///
    /// A session placed inside a worktree before the first tool call (`--worktree`
    /// at startup, or `--resume` into a recorded one) owns this state at the
    /// session level already, but [`Self::to_persisted`]'s counterpart never
    /// ran, so without this the executor holds no record and `ExitWorktree`
    /// answers its "no active EnterWorktree session" refusal
    /// (`ExitWorktreeTool.ts:175-186`) for a session that is demonstrably
    /// inside one.
    ///
    /// `repository` is not on `PersistedWorktreeSession` (legacy's
    /// `restoreWorktreeSession` has no such field because it runs
    /// `git worktree remove` with `{ cwd: originalCwd }`,
    /// `src/utils/worktree.ts:845`). It is re-derived here: the discovered root
    /// of `original_cwd` when that directory is still inside a repository (git
    /// accepts any directory inside it as `cwd`), else `original_cwd` itself so
    /// the failure names the directory the session came from.
    ///
    /// `tmux_session_name` rides along because `ExitWorktree`'s `keep` message
    /// reports it. `hook_based` rides along for the same reason the field
    /// exists at all: it is what tells `exit` which removal arm to take
    /// (`cleanupWorktree`'s split, `src/utils/worktree.ts:825-855`). A record
    /// restored without it would send a hook-based worktree to
    /// `git worktree remove`, which is the divergence this field closes.
    pub fn from_persisted(record: &crate::session::PersistedWorktreeSession) -> Self {
        let original = Path::new(&record.original_cwd);
        let repository = find_git_root(original).unwrap_or_else(|| original.to_path_buf());
        Self {
            original_cwd: record.original_cwd.clone(),
            worktree_path: record.worktree_path.clone(),
            worktree_name: record.worktree_name.clone(),
            worktree_branch: record.worktree_branch.clone(),
            original_branch: record.original_branch.clone(),
            original_head_commit: record.original_head_commit.clone(),
            repository: repository.to_string_lossy().into_owned(),
            tmux_session_name: record.tmux_session_name.clone(),
            hook_based: record.hook_based,
            // `restoreWorktreeSession(worktreeSession)` stores the transcript's
            // record as-is (`src/utils/sessionRestore.ts:359`), so the creator's
            // id travels with it. An empty one is legacy's "no id" and stays
            // `None` rather than becoming an empty-string id that a later
            // `to_persisted` would persist as the creator.
            session_id: (!record.session_id.is_empty()).then(|| record.session_id.clone()),
        }
    }
}

/// What a tool call did to the session's persisted worktree record. Legacy
/// writes that record inside the tool (`EnterWorktreeTool.ts:97`,
/// `ExitWorktreeTool.ts:142`); `LocalTools` owns only the tool-level record, so
/// the change leaves with the result and the host applies it to the `Session`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeStateChange {
    /// `EnterWorktree` succeeded; the record to write.
    Entered(WorktreeSession),
    /// `ExitWorktree` succeeded and the session left worktree `original_cwd`.
    Exited {
        /// The directory the session returned to (`ExitWorktree`'s
        /// `record.original_cwd`), so the host can stamp `metadata.cwd`
        /// without reading process state.
        original_cwd: String,
    },
}

/// Turn a Windows verbatim path (`\\?\C:\…`, which `Path::canonicalize` produces)
/// back into the form git and people understand. Everything legacy passes to git
/// comes from `process.cwd()`, never from a realpath call, so the verbatim prefix
/// must not reach `git worktree add` — git tries to create a directory literally
/// named `\\?\…` and fails with "could not create leading directories".
///
/// Also used for the paths embedded in tool result text, so the model sees the
/// same string it would see from the legacy tool.
pub fn display_path(path: &Path) -> PathBuf {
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

/// `findGitRoot`: walk up from `start` for a `.git` entry (a directory in a
/// normal checkout, a file inside a worktree).
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let absolute = if start.is_absolute() {
        start.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(start)
    };
    let mut current: Option<&Path> = Some(absolute.as_path());
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

fn git(args: &[&str], cwd: &Path) -> Result<std::process::Output> {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        // Every command here either is read-only or takes its own required
        // lock; never let a read opportunistically rewrite the index and collide
        // with a concurrent worktree operation.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .with_context(|| format!("could not run git {}", args.join(" ")))
}

/// A lock wait is transient: another git process holds `index.lock` or a
/// worktree admin lock for a moment. Retry those; never unlink the lock file
/// ourselves, because the holder may still be writing to it.
fn is_transient_git_lock(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("index.lock")
        || lower.contains("another git process")
        || lower.contains("could not lock")
        || (lower.contains("unable to create") && lower.contains(".lock"))
}

fn git_with_lock_retry(args: &[&str], cwd: &Path) -> Result<std::process::Output> {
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

fn rev_parse_head(cwd: &Path) -> Option<String> {
    let output = git(&["rev-parse", "HEAD"], cwd).ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// `getOrCreateWorktree`'s git branch: add a worktree at HEAD on a fresh branch,
/// resume an existing directory, or check out a surviving named branch at its
/// existing tip. Returns `(path, actual symbolic branch, head, existed)`.
pub fn create_worktree(
    repo_root: &Path,
    slug: &str,
) -> Result<(PathBuf, Option<String>, Option<String>, bool)> {
    validate_worktree_slug(slug)?;
    // Both the directory we hand git and the paths we report are de-verbatim-ed:
    // the workspace root arrives canonicalized (`\\?\C:\…` on Windows) and git
    // cannot create a path it takes literally.
    let repo_root = display_path(repo_root);
    let repo_absolute = absolute_path(&repo_root);
    let path = display_path(&worktree_path_for(&repo_root, slug));
    let branch = worktree_branch_name(slug);
    ensure_contained_worktree(&repo_absolute, slug, &path)?;
    if path.join(".git").exists() {
        // Resume path: legacy reads HEAD without re-adding. A `.git` marker git
        // cannot resolve is a damaged/stale tree, not a resumable worktree; do
        // not hand it back with an unknown baseline.
        match rev_parse_head(&path) {
            Some(head) => {
                let branch = worktree_safety::symbolic_head_branch(&path);
                return Ok((path, branch, Some(head), true));
            }
            None => bail!(
                "Worktree path {} exists but is not a usable git worktree (git cannot resolve HEAD); refusing to reuse it",
                path.display()
            ),
        }
    }
    if path.exists() {
        // `git worktree add` refuses a non-empty destination. An empty leftover
        // directory is safe to reclaim; anything else may hold user data and is
        // never deleted here.
        let empty = fs::read_dir(&path)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if !empty {
            bail!(
                "Worktree path {} already exists and is not a git worktree; refusing to overwrite it",
                path.display()
            );
        }
        fs::remove_dir(&path)
            .with_context(|| format!("could not remove empty worktree path {}", path.display()))?;
    }
    let parent = path.parent().context("worktree path has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("could not create {}", parent.display()))?;
    // SECURITY: `.claude` is repository content and may be a junction/symlink in
    // a downloaded repository. Refuse to create the worktree if the resolved
    // parent escaped the repository root.
    let parent_real = fs::canonicalize(parent)
        .with_context(|| format!("could not resolve {}", parent.display()))?;
    let repo_real = fs::canonicalize(&repo_absolute)
        .with_context(|| format!("could not resolve {}", repo_absolute.display()))?;
    if !parent_real.starts_with(&repo_real) {
        bail!(
            "Refusing to create a worktree outside {}: {} resolves to {}",
            display_path(&repo_real).display(),
            parent.display(),
            parent_real.display()
        );
    }
    if let Err(error) =
        worktree_safety::create_worktree_preserving_branch(&repo_root, &path, &branch)
    {
        // No orphaned directory on a partial `add`: remove only empty
        // directories this call could have created, never anything with content.
        remove_empty_dirs(&path, &repo_absolute);
        let _ = git(&["worktree", "prune"], &repo_root);
        bail!("{error}");
    }
    ensure_contained_worktree(&repo_absolute, slug, &path)?;
    let head = rev_parse_head(&path);
    Ok((path, Some(branch), head, false))
}

/// Remove `start` and its ancestors while they are empty and still inside
/// `stop`. `remove_dir` is the only primitive used: a directory with any content
/// stops the walk, so no user file is ever deleted.
fn remove_empty_dirs(start: &Path, stop: &Path) {
    let stop = absolute_path(stop);
    let mut current = Some(absolute_path(start));
    while let Some(directory) = current {
        if directory == stop || !directory.starts_with(&stop) {
            break;
        }
        if fs::remove_dir(&directory).is_err() {
            break;
        }
        current = directory.parent().map(Path::to_path_buf);
    }
}

/// Inspect the worktree and retain the HEAD that participated in the verdict.
pub fn inspect_worktree_changes(
    worktree_path: &Path,
    original_head_commit: Option<&str>,
    original_branch: Option<&str>,
) -> Result<Option<worktree_safety::WorktreeChangeSummary>> {
    Ok(worktree_safety::inspect_worktree_changes(
        worktree_path,
        original_head_commit,
        original_branch,
    ))
}

/// `git worktree remove`, with `--force` when work is being discarded.
fn remove_worktree(repository: &Path, path: &Path, force: bool) -> Result<()> {
    let mut args: Vec<&str> = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    // End option parsing: the recorded path must never be read as a flag.
    args.push("--");
    let path_text = path.to_string_lossy().into_owned();
    args.push(&path_text);
    let output = git_with_lock_retry(&args, repository)?;
    if !output.status.success() {
        bail!(
            "git worktree remove failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Paths `git worktree list` reports for this repository, normalized so Windows
/// forward-slash output compares equal to the native recorded form.
fn registered_worktree_paths(repository: &Path) -> Result<Vec<PathBuf>> {
    let output = git(&["worktree", "list", "--porcelain"], repository)?;
    if !output.status.success() {
        bail!(
            "git worktree list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim_end_matches('\r').strip_prefix("worktree "))
        .map(|path| absolute_path(display_path(Path::new(path.trim())).as_path()))
        .collect())
}

fn is_registered_worktree(repository: &Path, path: &Path) -> Result<bool> {
    let target = path_identity(path);
    Ok(registered_worktree_paths(repository)?
        .iter()
        .any(|candidate| path_identity(candidate) == target))
}

enum BranchDeletion {
    Deleted,
    Unchanged,
    Changed(String),
}

/// Delete only the branch this tool derives for the recorded slug, and only if
/// it still has the HEAD that participated in the removal verdict. A forged or
/// mismatched `worktree_branch` is preserved.
fn delete_worktree_branch(
    record: &WorktreeSession,
    repository: &Path,
    expected_head: Option<&str>,
) -> BranchDeletion {
    let Some(branch) = record.worktree_branch.as_deref() else {
        return BranchDeletion::Unchanged;
    };
    let expected = match validate_worktree_slug(&record.worktree_name) {
        Ok(()) => worktree_branch_name(&record.worktree_name),
        Err(error) => {
            crate::diagnostics::log_for_debugging(
                &format!(
                    "Could not delete worktree branch {branch}: invalid worktree name {:?}: {error}",
                    record.worktree_name
                ),
                crate::diagnostics::DebugLogLevel::Error,
            );
            return BranchDeletion::Unchanged;
        }
    };
    if branch != expected || !is_safe_branch_name(branch) {
        crate::diagnostics::log_for_debugging(
            &format!(
                "Refusing to delete unexpected worktree branch {branch} for worktree {:?}",
                record.worktree_name
            ),
            crate::diagnostics::DebugLogLevel::Error,
        );
        return BranchDeletion::Unchanged;
    }
    let old_head = expected_head
        .map(str::to_owned)
        .or_else(|| worktree_safety::resolve_launch_branch_tip(repository, branch));
    let Some(old_head) = old_head else {
        crate::diagnostics::log_for_debugging(
            &format!("Could not resolve worktree branch {branch} for atomic deletion"),
            crate::diagnostics::DebugLogLevel::Error,
        );
        return BranchDeletion::Unchanged;
    };
    let reference = format!("refs/heads/{branch}");
    let result = git_with_lock_retry(
        &["update-ref", "-d", &reference, &old_head],
        repository,
    );
    match result {
        Ok(output) if output.status.success() => BranchDeletion::Deleted,
        Ok(output) => {
            crate::diagnostics::log_for_debugging(
                &format!(
                    "Could not delete worktree branch {branch}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                crate::diagnostics::DebugLogLevel::Error,
            );
            match worktree_safety::resolve_launch_branch_tip(repository, branch) {
                Some(current) if current != old_head => BranchDeletion::Changed(branch.to_owned()),
                _ => BranchDeletion::Unchanged,
            }
        }
        Err(error) => {
            crate::diagnostics::log_for_debugging(
                &format!("Could not delete worktree branch {branch}: {error}"),
                crate::diagnostics::DebugLogLevel::Error,
            );
            BranchDeletion::Unchanged
        }
    }
}

/// `executeWorktreeRemoveHook` (`src/utils/hooks.ts:4960-5003`): run every
/// configured `WorktreeRemove` hook and report whether any was configured.
///
/// The return value is not "did the directory disappear" — legacy never checks
/// that. `false` means *no hook is configured* (`:4974-4976`, `:4989-4991`),
/// which is the case `cleanupWorktree` logs as
/// `No WorktreeRemove hook configured, hook-based worktree left at: …` and
/// then leaves the tree in place (`src/utils/worktree.ts:830-835`). A
/// configured hook that fails is still `true`: legacy logs
/// `WorktreeRemove hook failed […]` at error level and returns `true` (`:4993-5002`).
///
/// Hooks run in legacy's tier order (`getHooksConfig`, `:1509-1545`): the
/// settings/plugin command hooks, then the registered callback, then the
/// session-store command hooks. The split comes from
/// [`ProcessHooks::commands_before_registered`], which marks where
/// [`crate::hooks::SessionHooks::apply_to`] appended the last tier.
///
/// `hooks` is the runner the host already assembled (settings chain, plugins,
/// skills, session registrations, and the registered-callback slots).
/// Passing `None` means "this build has no configured hook source here" and is
/// the `false` arm.
fn run_worktree_remove_hook(
    hooks: Option<&ProcessHooks>,
    worktree_path: &Path,
    cwd: &Path,
    project_cwd: &Path,
) -> bool {
    let Some(hooks) = hooks else {
        return false;
    };
    let configured = hooks.commands_for(HookEvent::WorktreeRemove);
    // Legacy's `hasSnapshotHooks || hasRegisteredHooks` (`:4972-4976`). The
    // registered half is the host's callback, which `getRegisteredHooks()`
    // supplies for `hook.type === 'callback'` (`src/utils/hooks.ts:4971`).
    let callback = hooks.worktree_remove_callback();
    if configured.is_empty() && callback.is_none() {
        return false;
    }
    let cancelled = AtomicBool::new(false);
    let context = HookContext {
        cancelled: &cancelled,
        // `executeHooksOutsideREPL` runs under `TOOL_HOOK_EXECUTION_TIMEOUT_MS`
        // (`src/utils/hooks.ts:4984-4987`), which is `TOOL_HOOK_EXECUTION_TIMEOUT`.
        // `Duration::ZERO` is the "no caller cap" spelling here: `effective_timeout`
        // then uses each hook's own configured timeout, whose default IS that
        // same 600 s constant (`HookCommand::new`), so a hook that declares a
        // shorter budget keeps it and one that declares none gets legacy's.
        timeout: std::time::Duration::ZERO,
    };
    // Legacy builds the document with `createBaseHookInput(undefined)` plus
    // `hook_event_name` and `worktree_path` (`:4978-4982`). `cwd` is the
    // session's working directory — which `cleanupWorktree` has NOT moved yet
    // (`getCwd()` is state, not `process.chdir`, `src/utils/worktree.ts:822-825`)
    // — and `project_cwd` is the launch directory the transcript still lives
    // under. See [`worktree_hook_base`].
    let base = worktree_hook_base(hooks, cwd, project_cwd);
    let payload = crate::hooks::hook_input(
        HookEvent::WorktreeRemove,
        &base,
        json!({ "worktree_path": worktree_path.to_string_lossy() }),
    );
    // Tier 1: settings/plugin command hooks.
    let before_registered = hooks.commands_before_registered(HookEvent::WorktreeRemove);
    let (settings, session) = configured.split_at(before_registered.min(configured.len()));
    if !settings.is_empty() {
        run_worktree_remove_commands(hooks, settings, &payload, &context, worktree_path);
    }
    // Tier 2: the registered callback. It runs after the settings tier and
    // before the session store — legacy's `getHooksConfig` order
    // (`src/utils/hooks.ts:1519-1545`). Legacy logs a failed hook and still
    // answers `true` (`:4993-5002`); the callback's output never participates in
    // the answer.
    if let Some(callback) = callback
        && let Err(error) = (callback)(&payload)
    {
        log_worktree_remove_hook_failure(worktree_path, &error);
    }
    // Tier 3: session-store command hooks.
    if !session.is_empty() {
        run_worktree_remove_commands(hooks, session, &payload, &context, worktree_path);
    }
    true
}

/// Run one tier of `WorktreeRemove` command hooks as one batch.
///
/// The tier is the configured set narrowed to its own commands, so the batch
/// keeps the session id, HTTP policy and spawn directory the host assembled.
/// The return value ignores the outcome, matching legacy: a failing hook is
/// logged and still counts as "hooks ran". `run_result` returns `Err` only when
/// the hook could not be executed at all (cancelled, spawn failure), which
/// legacy's `executeHooksOutsideREPL` also swallows into an `error` log per hook
/// without turning the boolean false — the batch ran.
fn run_worktree_remove_commands(
    hooks: &ProcessHooks,
    commands: &[HookCommand],
    payload: &Value,
    context: &HookContext<'_>,
    worktree_path: &Path,
) {
    let mut tier = hooks.clone();
    tier.set_commands(HookEvent::WorktreeRemove, commands.to_vec());
    if let Err(error) = tier.run_result(HookEvent::WorktreeRemove, payload, context) {
        log_worktree_remove_hook_failure(worktree_path, &error);
    }
}

/// `logForDebugging('WorktreeRemove hook failed [<command>]: <output>',
/// { level: 'error' })` (`src/utils/hooks.ts:4995-4999`).
fn log_worktree_remove_hook_failure(worktree_path: &Path, error: &anyhow::Error) {
    crate::diagnostics::log_for_debugging(
        &format!(
            "WorktreeRemove hook failed for {}: {error}",
            worktree_path.display()
        ),
        crate::diagnostics::DebugLogLevel::Error,
    );
}

/// The two removal arms `cleanupWorktree` splits on
/// (`src/utils/worktree.ts:825-855`), reproduced as one decision so `exit` and
/// its tests cannot disagree about which one a record takes.
enum RemovalOutcome {
    /// A `WorktreeRemove` hook was configured and ran. Legacy does not verify
    /// the directory afterwards, so neither does this.
    HookRan,
    /// Hook-based record with no `WorktreeRemove` hook configured: legacy warns
    /// and leaves the worktree in place (`:830-835`), and the tool still
    /// reports a completed exit.
    HookMissing,
    /// Git-based record: `git worktree remove` succeeded. A changed branch is
    /// retained and reported by the tool result.
    GitRemoved { changed_branch: Option<String> },
}

/// `cleanupWorktree`'s job for one record: take the arm the record's
/// `hook_based` flag selects.
fn remove_recorded_worktree(
    record: &WorktreeSession,
    worktree_path: &Path,
    repository: &Path,
    force: bool,
    expected_head: Option<&str>,
    hooks: Option<&ProcessHooks>,
    cwd: &Path,
) -> Result<RemovalOutcome> {
    if record.hook_based {
        return Ok(
            if run_worktree_remove_hook(hooks, worktree_path, cwd, Path::new(&record.original_cwd))
            {
                RemovalOutcome::HookRan
            } else {
                RemovalOutcome::HookMissing
            },
        );
    }
    // The git arm is the only arm that deletes anything, so it is the only one
    // that must prove the record still names a tree this tool owns.
    ensure_contained_worktree(repository, &record.worktree_name, worktree_path)?;
    if !worktree_path.exists() {
        // The directory is already gone. Prune the admin entry (when one exists)
        // so the next `worktree add` for this slug is not blocked by a dangling
        // registration, and drop the branch only when that registration proves
        // this tool created it.
        let registered = is_registered_worktree(repository, worktree_path)?;
        if registered {
            crate::diagnostics::log_for_debugging(
                &format!(
                    "Worktree directory {} is already gone; pruning its registration",
                    worktree_path.display()
                ),
                crate::diagnostics::DebugLogLevel::Warn,
            );
            let _ = git(&["worktree", "prune"], repository);
            let changed_branch = match delete_worktree_branch(record, repository, expected_head) {
                BranchDeletion::Changed(branch) => Some(branch),
                _ => None,
            };
            return Ok(RemovalOutcome::GitRemoved { changed_branch });
        } else {
            crate::diagnostics::log_for_debugging(
                &format!(
                    "Worktree directory {} and its registration are already gone; leaving branch {:?} untouched",
                    worktree_path.display(),
                    record.worktree_branch
                ),
                crate::diagnostics::DebugLogLevel::Warn,
            );
            let _ = git(&["worktree", "prune"], repository);
        }
        return Ok(RemovalOutcome::GitRemoved { changed_branch: None });
    }
    if !is_registered_worktree(repository, worktree_path)? {
        // A directory under the managed root that git does not list is not ours:
        // it may be leftover user data. Never `--force` it away.
        bail!(
            "Refusing to remove {}: it is not a registered worktree of {}",
            worktree_path.display(),
            repository.display()
        );
    }
    remove_worktree(repository, worktree_path, force)?;
    // Atomic old-head deletion leaves a newly changed branch available after
    // the directory is removed; its retention becomes part of the tool result.
    let changed_branch = match delete_worktree_branch(record, repository, expected_head) {
        BranchDeletion::Changed(branch) => Some(branch),
        _ => None,
    };
    Ok(RemovalOutcome::GitRemoved { changed_branch })
}

/// `EnterWorktree.call`. `session` must be `None`, or legacy throws
/// `Already in a worktree session`. `name_fallback` is what `getPlanSlug()`
/// would generate when no `name` is supplied.
///
/// Resolves the configured `WorktreeCreate` hooks itself;
/// [`enter_with_hooks`] is the same call with the runner supplied by a host that
/// already holds it.
pub fn enter(
    workspace: &mut Workspace,
    session: &mut Option<WorktreeSession>,
    input: &Value,
    name_fallback: &str,
) -> Result<String> {
    // The session root the hook child must spawn in: `getCwd()` at call time,
    // which is still the launch directory because the create hook runs before
    // `createWorktreeForSession` chdirs (`src/utils/worktree.ts:715-728`).
    let hooks = configured_worktree_create_hooks(workspace.root());
    enter_with_hooks(workspace, session, input, name_fallback, Some(&hooks))
}

/// [`enter`] with the `WorktreeCreate` runner supplied.
///
/// The runner is used as a source of configured commands only: its session cwd
/// is replaced with this workspace's root, because the hook's child directory is
/// the session's own (`src/utils/hooks.ts:929-932`), not the host's guess.
///
/// The arm is chosen by `hasWorktreeCreateHook()` (`src/utils/hooks.ts:4910`),
/// not by whether a repository exists: `createWorktreeForSession` tries the hook
/// **first** and only falls back to git when no hook is configured
/// (`src/utils/worktree.ts:715-737`), which is why the hook can substitute the
/// whole VCS on a machine with no git at all.
pub fn enter_with_hooks(
    workspace: &mut Workspace,
    session: &mut Option<WorktreeSession>,
    input: &Value,
    name_fallback: &str,
    hooks: Option<&ProcessHooks>,
) -> Result<String> {
    let map = Workspace::validate_input(input, &[], &["name"])?;
    if session.is_some() {
        bail!("Already in a worktree session");
    }
    let requested = match map.get("name") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_str().context("name must be a string")?.to_owned()),
    };
    if let Some(name) = &requested {
        validate_worktree_slug(name)?;
    }
    let cwd = workspace.root().to_path_buf();
    // The runner this call actually spawns with. Whoever assembled `hooks` (this
    // module's `enter`, a test, an embedding host), the child directory is the
    // session's: legacy resolves `safeCwd` from `getCwd()` at spawn time
    // (`src/utils/hooks.ts:929-932`), not from whatever directory the process
    // was started in, so the launch root is installed here rather than trusted
    // from the caller.
    let hooks = hooks.map(|runner| hooks_spawned_in(runner, &cwd));
    let slug = requested.unwrap_or_else(|| name_fallback.to_owned());
    let original_cwd = display_path(&cwd);
    // `WorktreeCreate` first (`src/utils/worktree.ts:715-728`). The hook arm
    // records NO branch, NO launch branch and NO baseline: legacy's hook branch
    // builds `{originalCwd, worktreePath, worktreeName, sessionId,
    // tmuxSessionName, hookBased}` and nothing else (`:721-728`). That is also
    // why `originalHeadCommit` stays `None`, which is what makes a later
    // `remove` fail closed until the user confirms (`ExitWorktreeTool.ts:94-98`).
    if has_worktree_create_hook(hooks.as_ref()) {
        let hooks = hooks
            .as_ref()
            .expect("has_worktree_create_hook implies a runner");
        let path = run_worktree_create_hook(hooks, &slug, &cwd)?;
        // Legacy's `EnterWorktreeTool.call` does the chdir after the record is
        // created (`EnterWorktreeTool.ts:94-95`); the Rust equivalent moves the
        // workspace root so every file tool follows it. A path the hook printed
        // but did not create fails here, exactly as legacy's `process.chdir`
        // throws in that case.
        workspace.switch_root(&path)?;
        let repository = find_git_root(&cwd).unwrap_or_else(|| cwd.clone());
        let worktree_path = path.to_string_lossy().into_owned();
        *session = Some(WorktreeSession {
            original_cwd: original_cwd.to_string_lossy().into_owned(),
            worktree_path: worktree_path.clone(),
            worktree_name: slug,
            worktree_branch: None,
            original_branch: None,
            original_head_commit: None,
            repository: display_path(&repository).to_string_lossy().into_owned(),
            tmux_session_name: None,
            // `createWorktreeForSession` sets `hookBased: true` on exactly this
            // arm (`src/utils/worktree.ts:727`).
            hook_based: true,
            // `getSessionId()` is not this function's to read; the id is stamped
            // by whoever first persists the record, and at creation time that
            // writer IS the creating session. See
            // [`WorktreeSession::session_id`].
            session_id: None,
        });
        // Legacy's `branchInfo` is '' with no branch (`:108-116`), so the hook
        // arm's message carries no " on branch …" suffix.
        return Ok(format!(
            "Created worktree at {worktree_path}. The session is now working in the worktree. Use ExitWorktree to leave mid-session, or exit the session to be prompted."
        ));
    }
    let repository = find_git_root(&cwd).with_context(|| {
        "Cannot create a worktree: not in a git repository and no WorktreeCreate hooks are configured. Configure WorktreeCreate/WorktreeRemove hooks in settings.json to use worktree isolation with other VCS systems."
    })?;
    // `createWorktreeForSession` reads `getBranch()` from the launch checkout
    // before it creates anything (`src/utils/worktree.ts:739`), so the value is
    // provably pre-worktree. `EnterWorktreeTool.call` is the mid-session entry
    // to that same function (`EnterWorktreeTool.ts:92`), so it records the same
    // field. The probe runs against the repository the worktree is branched
    // from — the directory `git worktree add` actually runs in — and the path is
    // de-verbatim'd first, because `git -C \\?\C:\…` is not a path git accepts.
    let original_branch = crate::session::current_git_branch(&display_path(&repository));
    let (path, branch, head, _) = create_worktree(&repository, &slug)?;
    ensure_contained_worktree(&repository, &slug, &path)?;
    // Legacy does `process.chdir` + `setCwd`; the Rust equivalent moves the
    // workspace root so every file tool follows it.
    workspace.switch_root(&path)?;
    // Report and remember plain paths: the workspace root is canonicalized, and
    // a `\\?\` prefix in a tool result is both noisy and unusable by the model.
    let repository = display_path(&repository);
    let worktree_path = path.to_string_lossy().into_owned();
    *session = Some(WorktreeSession {
        original_cwd: original_cwd.to_string_lossy().into_owned(),
        worktree_path: worktree_path.clone(),
        worktree_name: slug,
        worktree_branch: branch.clone(),
        original_branch,
        original_head_commit: head,
        repository: repository.to_string_lossy().into_owned(),
        tmux_session_name: None,
        // The git arm leaves `hookBased` unset (`src/utils/worktree.ts:756-768`).
        hook_based: false,
        session_id: None,
    });
    let branch_note = branch
        .as_deref()
        .map(|branch| format!(" on branch {branch}"))
        .unwrap_or_default();
    Ok(format!(
        "Created worktree at {worktree_path}{branch_note}. The session is now working in the worktree. Use ExitWorktree to leave mid-session, or exit the session to be prompted."
    ))
}

/// `WorktreeCreate`'s job for one slug (`executeWorktreeCreateHook`,
/// `src/utils/hooks.ts:4928-4958`): run every configured hook and take the
/// **first successful** result whose trimmed output is non-empty as the
/// worktree path.
///
/// The batch runs in legacy's tier order (`getHooksConfig`, `:1509-1545`): the
/// settings/plugin command hooks, then the registered callback, then the
/// session-store command hooks. Because "first" is decided in that order, a
/// callback that returns a path wins over a later session command, exactly as a
/// settings command wins over the callback. The split comes from
/// [`ProcessHooks::commands_before_registered`].
///
/// The fold short-circuits on the first successful non-empty output
/// (`:4943-4945`): a settings command that returns a path ends the whole call,
/// so neither the callback nor any session command runs; a callback with a path
/// likewise keeps every session command from running. Only a tier that supplies
/// no path lets the next one run.
///
/// The failure text is legacy's verbatim: `WorktreeCreate hook failed: ` followed
/// by `command: output` for each hook that did NOT succeed, or the literal
/// `no successful output` when every hook exited 0 but printed nothing (or only
/// whitespace) — `:4947-4954`. Getting that wrong matters: the message is
/// model-visible and, on the hook arm, is the only thing that explains why
/// entering failed.
///
/// Unlike `WorktreeRemove`, a failing hook is NOT success here: the whole point
/// of the hook is that it tells the caller which directory to use, so no path
/// means no worktree.
fn run_worktree_create_hook(hooks: &ProcessHooks, name: &str, cwd: &Path) -> Result<PathBuf> {
    let cancelled = AtomicBool::new(false);
    let context = HookContext {
        cancelled: &cancelled,
        // `executeHooksOutsideREPL({ timeoutMs: TOOL_HOOK_EXECUTION_TIMEOUT_MS })`
        // (`src/utils/hooks.ts:4937-4940`). `Duration::ZERO` is the "no caller
        // cap" spelling, so each hook keeps its own configured timeout, whose
        // default IS that same constant (`HookCommand::new`).
        timeout: std::time::Duration::ZERO,
    };
    // `createBaseHookInput(undefined)` + `hook_event_name` + `name`
    // (`src/utils/hooks.ts:4931-4935`). The `name` key is the SLUG, not a path:
    // legacy passes `slug` (`src/utils/worktree.ts:716`). `cwd` is the session's
    // launch directory — the hook runs before `switch_root`, which is the
    // Rust `process.chdir` in `createWorktreeForSession` — and the transcript
    // still lives under that same project directory.
    let base = worktree_hook_base(hooks, cwd, cwd);
    let payload =
        crate::hooks::hook_input(HookEvent::WorktreeCreate, &base, json!({ "name": name }));
    let commands = hooks.commands_for(HookEvent::WorktreeCreate).to_vec();
    let before_registered = hooks.commands_before_registered(HookEvent::WorktreeCreate);
    let (settings, session) = commands.split_at(before_registered.min(commands.len()));
    // Failures accumulate in the order the hooks ran, which is the configuration
    // order legacy's `results` array keeps, so the message lists them the same
    // way (`:4948-4950`).
    let mut failures = Vec::new();
    // Tier 1: settings/plugin command hooks.
    if let Some(path) =
        first_worktree_path_from_commands(hooks, settings, &payload, &context, &mut failures)
    {
        return Ok(path);
    }
    // Tier 2: the registered callback (`getRegisteredHooks()`, `:4913-4919`;
    // `executeHooksOutsideREPL` runs it for `hook.type === 'callback'`,
    // `:3086-3150`).
    if let Some(path) = first_worktree_path_from_callback(hooks, &payload, &mut failures) {
        return Ok(path);
    }
    // Tier 3: session-store command hooks.
    if let Some(path) =
        first_worktree_path_from_commands(hooks, session, &payload, &context, &mut failures)
    {
        return Ok(path);
    }
    // `:4951-4953`. `failedOutputs.join('; ') || 'no successful output'` — JS
    // `||` means an EMPTY join falls through to the literal, which is exactly the
    // "every hook exited 0 but printed nothing" case.
    let detail = if failures.is_empty() {
        "no successful output".to_owned()
    } else {
        failures.join("; ")
    };
    bail!("WorktreeCreate hook failed: {detail}")
}

/// Run one tier of `WorktreeCreate` command hooks in configuration order and
/// return the first successful non-empty output.
///
/// Legacy runs the batch in parallel and then walks the results IN ORDER,
/// taking the first `succeeded && output.trim()` (`src/utils/hooks.ts:4937-4956`).
/// Running one hook at a time is observably identical for that rule and is the
/// only way to see each hook's own `output`/`failure`, which the error text
/// needs (`${r.command}: ${r.output.trim() || 'no output'}`).
///
/// Every hook that does NOT supply the path contributes its legacy failure text
/// to `failures`; a hook that exited 0 and printed nothing contributes none,
/// exactly as legacy's `failedOutputs` filter skips it (`:4948-4950`).
fn first_worktree_path_from_commands(
    hooks: &ProcessHooks,
    commands: &[HookCommand],
    payload: &Value,
    context: &HookContext<'_>,
    failures: &mut Vec<String>,
) -> Option<PathBuf> {
    for command in commands {
        let command_text = command.command_text();
        // Each hook is run through a CLONE of the configured set with the
        // `WorktreeCreate` slot narrowed to this one command, so the batch keeps
        // the session id and HTTP policy the host assembled (`hooks.rs`'s `Clone`
        // shares the async registry by design) and only the selection changes.
        let mut single = hooks.clone();
        single.set_command(HookEvent::WorktreeCreate, command.clone());
        // `executeHooksOutsideREPL` never lets one hook's failure abort the
        // batch: it catches per hook and reports `succeeded: false`
        // (`src/utils/hooks.ts:3359-3375`). `run_result` returns `Err` only when
        // the batch could not run at all (cancelled, spawn failure), so that arm
        // becomes a failure entry rather than an early return — otherwise a
        // single unspawnable hook would replace legacy's full failure list.
        let result = match single.run_result(HookEvent::WorktreeCreate, payload, context) {
            Ok(result) => result,
            Err(error) => {
                failures.push(format!("{command_text}: {error}"));
                continue;
            }
        };
        // Legacy's `succeeded` for a command hook is `result.status === 0`
        // (`src/utils/hooks.ts:3353`). In this port a hook that exited 0 but
        // parsed as a decision document reports `Success` with `exit_code`
        // `Some(0)`; one that exited non-zero reports Blocking (`2`) or
        // NonBlockingError (anything else) and carries the code.
        let succeeded = result.outcome != crate::hooks::HookRunOutcome::Blocking
            && result.outcome != crate::hooks::HookRunOutcome::NonBlockingError
            && result.exit_code.is_none_or(|code| code == 0);
        let output = result
            .output
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        if succeeded && !output.is_empty() {
            return Some(PathBuf::from(output));
        }
        if !succeeded {
            // `${r.command}: ${r.output.trim() || 'no output'}` (`:4950`). A
            // failed command hook's `output` is its stderr (`:3337-3338`), which
            // is what this port carries in `stderr` for a non-decision run and in
            // `system_messages` for a schema rejection.
            let text = result
                .stderr
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    result
                        .system_messages
                        .iter()
                        .find(|message| !message.trim().is_empty())
                        .cloned()
                })
                .unwrap_or_else(|| "no output".to_owned());
            failures.push(format!("{command_text}: {text}"));
        }
    }
    None
}

/// Run the registered `WorktreeCreate` callback and return its path, if any.
///
/// Legacy's registered-callback source is `getRegisteredHooks()`, the half of
/// `hasWorktreeCreateHook()` the settings chain cannot supply
/// (`src/utils/hooks.ts:4913-4919`), and `executeHooksOutsideREPL` runs it for
/// `hook.type === 'callback'` (`:3086-3150`). `executeWorktreeCreateHook` reads
/// the callback's `output` with the same "first succeeded, non-empty" rule it
/// applies to a command hook's stdout (`:4942-4956`), so the document is
/// reduced exactly as the runner does it (`:3117-3122`).
///
/// A thrown callback is `succeeded: false` carrying the thrown message
/// (`:3143-3148`), which `executeWorktreeCreateHook` renders as
/// `${r.command}: ${r.output.trim() || 'no output'}` (`:4950`) — the `callback`
/// label is legacy's own `command` for that arm (`:3130`).
fn first_worktree_path_from_callback(
    hooks: &ProcessHooks,
    payload: &Value,
    failures: &mut Vec<String>,
) -> Option<PathBuf> {
    let callback = hooks.worktree_create_callback()?;
    match (callback)(payload) {
        Ok(document) => {
            let output = worktree_create_callback_output(&document);
            let output = output.trim();
            if output.is_empty() {
                None
            } else {
                Some(PathBuf::from(output))
            }
        }
        Err(error) => {
            failures.push(format!("callback: {error}"));
            None
        }
    }
}

/// `executeHooksOutsideREPL`'s `output` for a `WorktreeCreate` callback
/// (`src/utils/hooks.ts:3105-3122`).
///
/// An async document contributes an empty output (`isAsyncHookJSONOutput`,
/// `src/types/hooks.ts:189-193`, short-circuits at `:3105-3115`). Otherwise the
/// path is `hookSpecificOutput.worktreePath` when the specific output names
/// `WorktreeCreate`, and `systemMessage || ''` in every other case. The value is
/// NOT trimmed here: `executeWorktreeCreateHook` trims when it decides
/// (`:4946`) and again when it returns the path (`:4956`), and the failure text
/// trims per hook too, so trimming earlier would only hide the difference.
fn worktree_create_callback_output(document: &Value) -> String {
    if document.get("async").and_then(Value::as_bool) == Some(true) {
        return String::new();
    }
    let specific = document.get("hookSpecificOutput");
    if specific
        .and_then(|specific| specific.get("hookEventName"))
        .and_then(Value::as_str)
        == Some("WorktreeCreate")
    {
        return specific
            .and_then(|specific| specific.get("worktreePath"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
    }
    document
        .get("systemMessage")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The `WorktreeCreate` hooks this process has configured. Legacy's
/// `hasWorktreeCreateHook()` (`src/utils/hooks.ts:4910-4920`) is the gate, and
/// it reads the same two sources `executeWorktreeRemoveHook` does: the settings
/// snapshot, then the registry. The runner this resolves holds the settings
/// snapshot and the session store (the frontmatter/skill container, skipped
/// wholesale under `allowManagedHooksOnly`); the registry half —
/// `getRegisteredHooks()` — is the runner's callback slot, installed by the
/// host that owns it, not resolved here.
/// [`configured_worktree_remove_hooks`] explains the resolution and the
/// `disableAllHooks` gate; this shares its body so the two arms cannot disagree
/// about what "configured" means. [`has_worktree_create_hook`] reads whichever
/// sources the runner carries.
///
/// `session_cwd` is where the hook's child process runs, as the session root at
/// the time `EnterWorktree` was called: the launch directory, because legacy
/// runs the create hook before `createWorktreeForSession` chdirs
/// (`src/utils/worktree.ts:715-728`).
fn configured_worktree_create_hooks(session_cwd: &Path) -> ProcessHooks {
    configured_worktree_hooks(session_cwd)
}

/// The `WorktreeRemove` hooks this process has configured, resolved the same
/// way every other runtime hook call site resolves them: the merged settings
/// chain, with plugins' contributions and the session's registered hooks folded
/// in (`settings::settings_hooks` is the loader, `SessionHooks::apply_to` the
/// registration bridge).
///
/// `ExitWorktree` needs this only for a hook-based record, and legacy reads the
/// same source: `executeWorktreeRemoveHook` consults the settings snapshot
/// first and the registered set second (`src/utils/hooks.ts:4970-4976`).
///
/// A settings load failure is not fatal here. Legacy's cleanup is wrapped in
/// `try/catch` that logs and continues (`src/utils/worktree.ts:889-893`), and a
/// broken settings file must not turn "exit the worktree" into an error the
/// model cannot act on — the `false` answer routes to the no-hook arm, which
/// reports the worktree as left in place.
///
/// `session_cwd` is where the hook's child process runs. Legacy spawns it with
/// `cwd: safeCwd` from `getCwd()` (`src/utils/hooks.ts:929-932`), and
/// `cleanupWorktree`'s `process.chdir(originalCwd)` (`src/utils/worktree.ts:823`)
/// does NOT move that session state — so inside a session the remove hook runs
/// in the worktree, and only a worktree that no longer exists falls back to the
/// process directory, which the exit arm has already chdir'd to `original_cwd`
/// (see [`crate::hooks::ProcessHooks::hook_working_dir`]).
fn configured_worktree_remove_hooks(session_cwd: &Path) -> ProcessHooks {
    configured_worktree_hooks(session_cwd)
}

/// The base document legacy builds for a worktree hook: `createBaseHookInput`
/// (`src/utils/hooks.ts:300-325`).
///
/// Three fields cannot come from [`HookBaseInput::current`]:
///
/// * `session_id` — legacy's `sessionId ?? getSessionId()`. The runner built by
///   [`configured_worktree_hooks`] always carries the process session id, so the
///   production arm sends a real id where `current("")` used to send `""`; a
///   hand-built runner (tests, an embedding host) falls back to
///   [`crate::api::process_session_id`], which is this port's `getSessionId()`.
/// * `cwd` — `getCwd()`, the SESSION's cwd, not the process directory.
///   `process.chdir` does not update it (`src/utils/cwd.ts:19-32`), which is
///   exactly why `cleanupWorktree` chdirs before the remove hook and the hook
///   still sees the worktree (`src/utils/worktree.ts:822-825`). `cwd` here is
///   the analogue: `Workspace::root()` before the switch.
/// * `transcript_path` — `getTranscriptPathForSession(session_id)`
///   (`src/utils/sessionStorage.ts:202-225`): the project directory the
///   transcript was opened under, joined with the session id. `project_cwd` is
///   that directory — the launch directory even while the session stands inside
///   a worktree, because a worktree never moves the transcript. The layout and
///   its one known divergence (`--settings <file>`) are documented on
///   [`crate::git_operation::session_transcript_path`]; an unresolvable data
///   home leaves the field empty instead of guessing a path.
fn worktree_hook_base(hooks: &ProcessHooks, cwd: &Path, project_cwd: &Path) -> HookBaseInput {
    let session_id = hooks
        .session_id()
        .map(str::to_owned)
        .unwrap_or_else(crate::api::process_session_id);
    let mut base = HookBaseInput::current(session_id);
    base.cwd = display_path(cwd).to_string_lossy().into_owned();
    if let Ok(paths) = crate::bootstrap::LifecyclePaths::resolve() {
        let transcript = crate::git_operation::session_transcript_path(
            &paths.data_dir,
            &display_path(project_cwd),
            &base.session_id,
        );
        base.transcript_path = transcript.to_string_lossy().into_owned();
    }
    base
}

/// The one settings resolution both worktree hook arms use. A `WorktreeCreate`
/// and a `WorktreeRemove` configured in the same file must be seen by the same
/// loader, or `enter` could take the git arm for a record whose cleanup expects
/// a hook.
///
/// This is the production entry: it resolves the session id the same way
/// `createBaseHookInput` does and hands the settings half and the session store
/// to [`configured_worktree_hooks_for`], together with the session root the hook
/// children must spawn in. The registry half is not resolved here — the host
/// that owns the callbacks installs them on the runner it passes to
/// [`enter_with_hooks`] / [`exit_with_hooks`].
fn configured_worktree_hooks(session_cwd: &Path) -> ProcessHooks {
    configured_worktree_hooks_for(&crate::api::process_session_id(), session_cwd)
}

/// [`configured_worktree_hooks`] for one session id. The runner carries the
/// settings-chain hooks and, appended after them, the hooks registered in that
/// session; [`ProcessHooks::commands_before_registered`] records where the
/// append began, so the worktree arms can run the registered callback between
/// the two tiers.
///
/// Legacy's `getHooksConfig` builds each event's list in three tiers — the
/// settings snapshot (`:1513`), the registered matchers (`:1519-1529`) and the
/// per-session store (`:1541-1545`) — and `executeWorktreeCreateHook` takes the
/// first successful non-empty output (`:4944-4946`). `apply_to` APPENDS the
/// session tier, so a settings hook keeps legacy's precedence over both later
/// tiers.
///
/// The session store is skipped under `allowManagedHooksOnly`, matching
/// `getHooksConfig`'s "Skip session hooks entirely when allowManagedHooksOnly
/// is set — this prevents frontmatter hooks from agents/skills from bypassing
/// the policy" (`:1530-1534`).
///
/// Legacy's second registered source — `registerHookCallbacks`, the SDK
/// callbacks `hasWorktreeCreateHook()` counts (`:4913-4919`) and
/// `executeHooksOutsideREPL` runs for `hook.type === 'callback'`
/// (`:3086-3150`) — is NOT part of that store and is not gated here. It reaches
/// the worktree arms as [`ProcessHooks::worktree_create_callback`] /
/// [`ProcessHooks::worktree_remove_callback`], installed by the host on the
/// runner it passes in; `getHooksConfig` skips only plugin matchers under
/// managed-only (`:1524`), so a raw callback stays eligible. A session-store
/// [`crate::hooks::SessionHook::Function`] entry is deliberately NOT bridged:
/// it carries a callback the store cannot hold (its record is plain data), and
/// even legacy refuses `type: 'function'` outside the REPL
/// (`src/utils/hooks.ts:3172-3186`), so it can never be a worktree path there
/// either.
///
/// The registered callback is the second tier. `settings_worktree_hooks` builds
/// the settings/plugin commands, `apply_to` appends the session store, and the
/// boundary between them is where [`run_worktree_create_hook`] and
/// [`run_worktree_remove_hook`] invoke the callback. A callback that returns a
/// path therefore wins over a later session command, exactly as legacy's
/// first-successful rule does with `getHooksConfig`'s order (`:1519-1529`, then
/// `:1541-1563`).
///
/// A settings load failure is not fatal: the registered half still runs, and
/// `ExitWorktree`'s no-hook arm reports the worktree left in place exactly as
/// legacy's logged-and-continued cleanup does (`src/utils/worktree.ts:889-893`).
///
/// `session_cwd` is installed on the runner, not read from the process: legacy's
/// `execCommandHook` spawns every hook with `cwd: safeCwd` resolved from
/// `getCwd()` (`src/utils/hooks.ts:929-932`), which is session state and never
/// the directory the CLI happens to have been started in. Without it the
/// worktree hooks would inherit the process cwd instead of the session root.
/// The value is de-verbatim'd ([`display_path`]) because it also becomes
/// `CLAUDE_PROJECT_DIR`, and legacy's `getCwd()` never hands a hook a `\\?\`
/// path.
fn configured_worktree_hooks_for(session_id: &str, session_cwd: &Path) -> ProcessHooks {
    let (mut runner, managed_only) = settings_worktree_hooks(session_cwd);
    // The runner's own id feeds `CLAUDE_ENV_FILE` paths inside a command hook
    // (`execCommandHook`'s `getSessionId()`), so the same id the base input
    // carries is installed here rather than at each call site.
    runner.set_session_id(session_id);
    // Same argument for the child directory and `CLAUDE_PROJECT_DIR`, which
    // `execCommandHook` derives from the same `safeCwd`.
    runner.set_session_cwd(display_path(session_cwd));
    if !managed_only {
        apply_registered_worktree_hooks(&mut runner, session_id);
    }
    // The SDK-registered callbacks are not session-store entries and stay
    // eligible under managed-only (`hooks.ts:1524` skips plugin matchers only).
    crate::hooks::apply_registered_worktree_callbacks(&mut runner);
    runner
}

/// The settings half of [`configured_worktree_hooks_for`], plus the one gate
/// that also decides whether the session store participates.
///
/// `managed_only` is true when only managed hooks may run: `allowManagedHooksOnly`,
/// or a `disableAllHooks` (whose non-managed arm means "managed hooks only" in
/// legacy, `src/utils/hooks/hooksConfigSnapshot.ts:58-73`). What the flag adds
/// here is that the session store — the frontmatter/skill container
/// `getHooksConfig` skips under that policy (`src/utils/hooks.ts:1530-1534`) —
/// cannot bypass it. Whether the settings half still surfaces managed hooks
/// under non-managed `disableAllHooks` is unchanged from before this lane: the
/// runner there is empty, which is a pre-existing divergence recorded in the
/// lane report, not a new one.
fn settings_worktree_hooks(session_cwd: &Path) -> (ProcessHooks, bool) {
    let mut runner = ProcessHooks::new();
    let Ok(mut paths) = crate::config::SettingsPaths::resolve() else {
        return (runner, false);
    };
    // The hook's project/local settings belong to the session directory, not
    // to whatever `process.cwd()` happens to be on another thread.
    paths.cwd = session_cwd.to_path_buf();
    let enabled = crate::config::enabled_setting_sources();
    let policy = crate::config::local_policy_sources(&paths);
    let merged = crate::config::load_settings_with_errors(
        &paths,
        &enabled,
        &policy,
        crate::plugins::plugin_settings_base().as_ref(),
    )
    .settings;
    // `disableAllHooks` and `allowManagedHooksOnly` are the two gates the
    // session snapshot honours (`main.rs` `session_settings_hooks`); a worktree
    // hook must answer the same question the rest of the session answered.
    if merged["disableAllHooks"].as_bool() == Some(true) {
        return (runner, true);
    }
    let managed_only = merged["allowManagedHooksOnly"].as_bool() == Some(true);
    let selected = if managed_only {
        crate::config::settings_for_source(&paths, crate::config::SettingSource::Policy, &policy)
            .unwrap_or_else(|| json!({}))
    } else {
        merged.clone()
    };
    if let Ok(loaded) = crate::hooks::settings_hooks(&selected, &merged) {
        runner.extend(&loaded);
    }
    (runner, managed_only)
}

/// Push the session's registered command hooks into the worktree runner and
/// report how many were added.
///
/// This is `getHooksConfig`'s `getSessionHooks` merge
/// (`src/utils/hooks.ts:1536-1545`) — the per-session store, not the SDK
/// registry the `getRegisteredHooks()` checks at `:4913` / `:4971` name. That
/// registry half reaches the worktree arms as the runner's callback slot (see
/// [`configured_worktree_hooks_for`]). The store is read from the live
/// [`crate::hooks::with_session_hooks`] container under the runner's own session
/// id, and is created on demand, so a process that never registered anything
/// pays one lock and adds nothing.
fn apply_registered_worktree_hooks(runner: &mut ProcessHooks, session_id: &str) -> usize {
    crate::hooks::with_session_hooks(|store| store.apply_to(session_id, runner))
}

/// The runner a worktree hook arm actually spawns with: `runner` with
/// `session_cwd` installed as the child directory and `CLAUDE_PROJECT_DIR`.
///
/// Legacy derives both inside `execCommandHook` from session state at spawn time
/// — `safeCwd = pathExists(getCwd()) ? getCwd() : getOriginalCwd()`
/// (`src/utils/hooks.ts:929-932`) — so which runner the host assembled never
/// decides where the hook runs. The clone is the cheap `ProcessHooks::Clone`
/// that shares the async registry and notification queue by `Arc`, so this only
/// rewrites the one field. [`display_path`] is applied for the same reason
/// [`configured_worktree_hooks_for`] applies it: `CLAUDE_PROJECT_DIR` is the
/// same value and must not carry a `\\?\` prefix.
fn hooks_spawned_in(runner: &ProcessHooks, session_cwd: &Path) -> ProcessHooks {
    let mut runner = runner.clone();
    runner.set_session_cwd(display_path(session_cwd));
    runner
}

/// Whether a `WorktreeCreate` hook is configured — legacy's
/// `hasWorktreeCreateHook()` (`src/utils/hooks.ts:4910-4920`).
///
/// The runner holds both sources legacy reads: the settings/session command
/// hooks (see [`configured_worktree_hooks_for`]) and the registered callback
/// (`:4913-4919` — `getRegisteredHooks()`). Asking it is the whole test: keying
/// on the event alone is legacy's own rule (`:4911` — no matcher).
fn has_worktree_create_hook(hooks: Option<&ProcessHooks>) -> bool {
    let Some(hooks) = hooks else {
        return false;
    };
    !hooks.commands_for(HookEvent::WorktreeCreate).is_empty()
        || hooks.worktree_create_callback().is_some()
}

/// `ExitWorktree`'s `validateInput` + `call`, with explicit session state.
///
/// Resolves the configured `WorktreeRemove` hooks itself; [`exit_with_hooks`]
/// is the same call with the runner supplied by a host that already holds it.
pub fn exit(
    workspace: &mut Workspace,
    session: &mut Option<WorktreeSession>,
    input: &Value,
) -> Result<String> {
    let hooks = session
        .as_ref()
        .filter(|record| record.hook_based)
        // The remove hook's child runs in the session cwd, which is the worktree
        // at this point: `getCwd()` is session state and `cleanupWorktree`'s
        // `process.chdir` does not move it (`src/utils/worktree.ts:822-825`).
        .map(|_| configured_worktree_remove_hooks(workspace.root()));
    exit_with_hooks(workspace, session, input, hooks.as_ref())
}

/// [`exit`] with the `WorktreeRemove` runner supplied.
///
/// `hooks` is only consulted for a `hook_based` record
/// (`src/utils/worktree.ts:825-855`); a git-based record ignores it entirely.
/// Like [`enter_with_hooks`], the supplied runner's session cwd is replaced with
/// the session's own before the hook can spawn in it.
pub fn exit_with_hooks(
    workspace: &mut Workspace,
    session: &mut Option<WorktreeSession>,
    input: &Value,
    hooks: Option<&ProcessHooks>,
) -> Result<String> {
    let map = Workspace::validate_input(input, &["action"], &["discard_changes"])?;
    let Some(record) = session.clone() else {
        // `validateInput` errorCode 1: a refusal that reports the no-op, not a
        // silent success.
        bail!(
            "No-op: there is no active EnterWorktree session to exit. This tool only operates on worktrees created by EnterWorktree in the current session — it will not touch worktrees created manually or in a previous session. No filesystem changes were made."
        );
    };
    let action = map
        .get("action")
        .and_then(Value::as_str)
        .context("tool requires string action")?;
    if !matches!(action, "keep" | "remove") {
        bail!("action must be keep or remove");
    }
    let discard = match map.get("discard_changes") {
        None | Some(Value::Null) => false,
        Some(value) => value
            .as_bool()
            .context("discard_changes must be a boolean")?,
    };
    let worktree_path = PathBuf::from(&record.worktree_path);
    let repository = PathBuf::from(&record.repository);
    if !record.hook_based {
        ensure_contained_worktree(&repository, &record.worktree_name, &worktree_path)?;
    }
    let counted = inspect_worktree_changes(
        &worktree_path,
        record.original_head_commit.as_deref(),
        record.original_branch.as_deref(),
    )?;

    if action == "remove" && !discard {
        match counted.as_ref() {
            None => bail!(
                "Could not verify worktree state at {}. Refusing to remove without explicit confirmation. Re-invoke with discard_changes: true to proceed — or use action: \"keep\" to preserve the worktree.",
                record.worktree_path
            ),
            Some(summary) if summary.changed_files > 0 || summary.commits > 0 => {
                let changed_files = summary.changed_files;
                let commits = summary.commits;
                let mut parts = Vec::new();
                if changed_files > 0 {
                    parts.push(format!(
                        "{changed_files} uncommitted {}",
                        if changed_files == 1 { "file" } else { "files" }
                    ));
                }
                if commits > 0 {
                    parts.push(format!(
                        "{commits} {} on {}",
                        if commits == 1 { "commit" } else { "commits" },
                        record
                            .worktree_branch
                            .clone()
                            .unwrap_or_else(|| "the worktree branch".to_owned())
                    ));
                }
                bail!(
                    "Worktree has {}. Removing will discard this work permanently. Confirm with the user, then re-invoke with discard_changes: true — or use action: \"keep\" to preserve the worktree.",
                    parts.join(" and ")
                );
            }
            Some(_) => {}
        }
    }

    // Reuse the same fixed-HEAD verdict for both reporting and branch removal.
    let (changed_files, commits) = counted
        .as_ref()
        .map_or((0, 0), |summary| (summary.changed_files, summary.commits));

    if action == "keep" {
        if !record.hook_based {
            ensure_contained_worktree(&repository, &record.worktree_name, &worktree_path)?;
        }
        // `cleanupWorktree` chdirs to `originalCwd` before either arm
        // (`src/utils/worktree.ts:823`); the tool root alone is not enough
        // because hooks and children read the process cwd.
        let _ = std::env::set_current_dir(&record.original_cwd);
        workspace.switch_root(Path::new(&record.original_cwd))?;
        *session = None;
        let tmux_note = record
            .tmux_session_name
            .as_deref()
            .map(|name| {
                format!(
                    " Tmux session {name} is still running; reattach with: tmux attach -t {name}"
                )
            })
            .unwrap_or_default();
        let branch_note = record
            .worktree_branch
            .as_deref()
            .map(|branch| format!(" on branch {branch}"))
            .unwrap_or_default();
        return Ok(format!(
            "Exited worktree. Your work is preserved at {}{branch_note}. Session is now back in {}.{tmux_note}",
            record.worktree_path, record.original_cwd
        ));
    }

    // Same chdir-first order as the keep arm (`src/utils/worktree.ts:823`):
    // the removal runs `git worktree remove` with `originalCwd` as its cwd, and
    // Windows refuses to delete a directory that is still the process cwd.
    let _ = std::env::set_current_dir(&record.original_cwd);
    // The hook child's directory: the session cwd, which the worktree still is
    // here (`src/utils/cwd.ts:19-32`). It is also the fallback's anchor — a
    // worktree that has already been deleted makes `hook_working_dir` use the
    // process directory, which is `original_cwd` because of the chdir above.
    let hooks = hooks.map(|runner| hooks_spawned_in(runner, workspace.root()));
    let outcome = match remove_recorded_worktree(
        &record,
        &worktree_path,
        &repository,
        discard,
        counted.as_ref().map(|summary| summary.head.as_str()),
        hooks.as_ref(),
        // The session cwd at hook time: `switch_root` back to `original_cwd`
        // runs after cleanup, so this is still the worktree — the same value
        // legacy's `getCwd()` reports there (`src/utils/cwd.ts:19-32`).
        workspace.root(),
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            // The active record and workspace have not changed. Put process state
            // back on that same root so the caller can inspect or retry the exit.
            if let Err(rollback_error) = std::env::set_current_dir(workspace.root()) {
                return Err(error).context(format!(
                    "Could not restore the process working directory to the active worktree {} after removal failed: {rollback_error}",
                    workspace.root().display()
                ));
            }
            return Err(error);
        }
    };
    workspace.switch_root(Path::new(&record.original_cwd))?;
    *session = None;
    if matches!(&outcome, RemovalOutcome::HookMissing) {
        // Legacy's exact path for this arm (`src/utils/worktree.ts:830-835`):
        // warn, do NOT run `git worktree remove`, and leave the directory where
        // the hook put it. The tool result is deliberately unchanged — legacy's
        // `ExitWorktreeTool.call` composes its message after `cleanupWorktree`
        // returns (`ExitWorktreeTool.ts:308-319`) and never learns which arm
        // ran, so it reports the ordinary removal text even though nothing was
        // deleted. Diverging here would make the port's message more accurate
        // than legacy's while changing what the model is told, which this
        // migration does not do without a measurement to justify it: the
        // warning above is the only signal legacy emits.
        crate::diagnostics::log_for_debugging(
            &format!(
                "No WorktreeRemove hook configured, hook-based worktree left at: {}",
                record.worktree_path
            ),
            crate::diagnostics::DebugLogLevel::Warn,
        );
    }
    let mut discard_parts = Vec::new();
    if commits > 0 {
        discard_parts.push(format!(
            "{commits} {}",
            if commits == 1 { "commit" } else { "commits" }
        ));
    }
    if changed_files > 0 {
        discard_parts.push(format!(
            "{changed_files} uncommitted {}",
            if changed_files == 1 { "file" } else { "files" }
        ));
    }
    let discard_note = if discard_parts.is_empty() {
        String::new()
    } else {
        format!(" Discarded {}.", discard_parts.join(" and "))
    };
    let branch_note = match &outcome {
        RemovalOutcome::GitRemoved {
            changed_branch: Some(branch),
        } => format!(" Branch {branch} was preserved because its HEAD changed during removal."),
        _ => String::new(),
    };
    Ok(format!(
        "Exited and removed worktree at {}.{discard_note}{branch_note} Session is now back in {}.",
        record.worktree_path, record.original_cwd
    ))
}

pub fn definitions() -> Vec<super::ToolDefinition> {
    use super::ToolDefinition;
    vec![
        ToolDefinition::new(
            ENTER_WORKTREE_TOOL_NAME,
            ENTER_WORKTREE_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Optional name for the worktree. Each \"/\"-separated segment may contain only letters, digits, dots, underscores, and dashes; max 64 chars total. A random name is generated if not provided."}
                },
                // No `required` key at all: every property is optional, and
                // `zodToJsonSchema` omits `required` rather than writing `[]`
                // (measured — `.tmp-r89-wire.json`, `EnterWorktree.required`
                // is absent on the wire).
                "additionalProperties": false
            }),
        ),
        ToolDefinition::new(
            EXIT_WORKTREE_TOOL_NAME,
            EXIT_WORKTREE_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["keep", "remove"], "description": "\"keep\" leaves the worktree and branch on disk; \"remove\" deletes both."},
                    "discard_changes": {"type": "boolean", "description": "Required true when action is \"remove\" and the worktree has uncommitted files or unmerged commits. The tool will refuse and list them otherwise."}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        ),
    ]
}



















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
