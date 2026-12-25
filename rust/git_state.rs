//! `src/utils/git.ts` (837 L): all 28 named exports.
//!
//! The ported surface is [`find_git_root`], [`find_canonical_git_root`],
//! [`git_exe`], [`is_at_git_root`], [`dir_is_in_git_repo`], [`get_is_git`],
//! [`get_git_dir`], [`get_head`], [`get_branch`], [`get_default_branch`],
//! [`get_remote_url`], [`get_repo_remote_hash`], [`get_is_head_on_remote`],
//! [`has_unpushed_commits`], [`get_is_clean`], [`get_changed_files`],
//! [`get_file_status`], [`get_worktree_count`], [`get_git_state`],
//! [`get_github_repo`], [`find_remote_base`], [`stash_to_clean_state`] and
//! [`preserve_git_state_for_issue`] (plus the three result types
//! [`GitFileStatus`], [`GitRepoState`] and [`PreservedGitState`]). Every reader
//! is synchronous and takes the
//! directory explicitly; legacy reads a process-global `getCwd()` and the
//! `GitFileWatcher` cache, neither of which has a Rust counterpart here (see
//! "Deliberate omissions" below). `git_exe` mirrors the legacy argument-less
//! lookup and is memoized once, like the legacy `memoize`.
//!
//! Two different mechanisms are behind the legacy exports and they are kept
//! split here the same way:
//!
//! * **Filesystem reads** — `getHead`, `getBranch`, `getDefaultBranch`,
//!   `getRemoteUrl`, `getGitDir`, `getWorktreeCount`. `src/utils/git.ts:257-271`
//!   delegates to `src/utils/git/gitFilesystem.ts`: `.git/HEAD` (`ref:` or a
//!   raw SHA), loose refs, `packed-refs`, `.git/config`, `commondir` for
//!   worktrees, and `<commonDir>/worktrees` for the worktree count. No `git`
//!   process is spawned for these, and this port keeps that property.
//! * **git subprocesses** — `getIsHeadOnRemote`, `hasUnpushedCommits`,
//!   `getIsClean`, `getChangedFiles`, `getFileStatus`, `findRemoteBase`,
//!   `preserveGitStateForIssue` and `stashToCleanState`. Argument order,
//!   porcelain parsing and failure shapes are copied from `src/utils/git.ts`
//!   and `src/utils/execFileNoThrow.ts` (non-zero exit is a value, not an
//!   error; `preserveOutputOnError: false` means a failed run is empty stdout).
//!
//! # Failure shapes, deliberately preserved
//!
//! * `getIsClean` returns **true** outside a repository: the legacy code
//!   destructures only `stdout` and never inspects the exit code
//!   (`src/utils/git.ts:356-367`), and `execFileNoThrow` yields `''` on
//!   failure. The fixture pins that quirk rather than "fixing" it.
//! * `getChangedFiles` returns `[]` outside a repository for the same reason:
//!   `preserveOutputOnError: false` discards the failed run's stdout
//!   (`execFileNoThrow.ts:123-131`).
//! * `getHead` is `''` and `getBranch` is `'HEAD'` when there is no repository
//!   or the HEAD cannot be parsed (`gitFilesystem.ts:500-510`); `getDefaultBranch`
//!   falls back to `'main'` (`:544-566`) and `getRemoteUrl` to `null`.
//! * `getGitState` is `Option` only to mirror `Promise<GitRepoState | null>`:
//!   every step already swallows its own failure, so the current port always
//!   returns `Some`. It would become `None` only if a new throwing step were
//!   added inside the legacy `try` (`src/utils/git.ts:472-502`).
//! * `preserveGitStateForIssue` collapses three different failures — no git,
//!   shallow clone, no remote base, failed merge-base — into the same
//!   HEAD-only record (`:724-793`). It returns `None` only when the cwd is not
//!   a git repository, exactly like legacy.
//!
//! # Security validation carried over
//!
//! `.git/HEAD`, loose refs and symrefs are attacker-controlled files in a
//! downloaded repository. `isSafeRefName` and `isValidGitSha`
//! (`gitFilesystem.ts:98-131`) are ported verbatim before any value is used in
//! a path join or an argument position.
//!
//! # Deliberate omissions
//!
//! * **No `GitFileWatcher`**. Legacy caches branch/head/remote/default and
//!   invalidates with `fs.watchFile` (`gitFilesystem.ts:333-496`). This port
//!   reads the files per call. All current callers are once-per-turn/once-per-
//!   conversation snapshot builders, so a watcher would add threads without a
//!   measured consumer. If a hot-path caller appears, cache at the call site.
//! * **No async**. `preserveGitStateForIssue`'s five independent commands are
//!   serial here; legacy runs them under `Promise.all` (`src/utils/git.ts:805`).
//!   The resulting record is identical because the commands do not mutate the
//!   repository. This is recorded in `docs/rust-rewrite/lanes/r141/gitstate.md`.
//! * `normalizeGitRemoteUrl` keeps its canonical Rust twin in
//!   [`crate::settings_sync`]; `isCurrentDirectoryBareGitRepo` lives in
//!   `tools::bash_semantics`. `attachments::get_changed_files` remains a
//!   namesake with a different contract (read-cache diffing, not porcelain).
//!
//! # Production wiring
//!
//! * `get_changed_files` has **no caller in `src/`**: `grep -rn getChangedFiles
//!   src/` finds only the definition (`src/utils/git.ts:369-382`) and comments;
//!   the `attachments.ts` namesake is local to that file. It is ported and
//!   fixture-tested, with no production consumer invented for it.
//! * `find_git_root` / `find_canonical_git_root` — `prompt_memory::canonical_git_root`
//!   delegates here, which puts [`find_canonical_git_root`] behind
//!   `config::project_path_for_config` (`src/utils/config.ts:1624-1637`), the
//!   project-key, trust and migration path, plus every existing memory/worktree
//!   caller of that helper.
//! * `dir_is_in_git_repo` — `prompt_environment::directory_is_git_repo`
//!   delegates here; it feeds the environment prompt's `is_git` flag and the
//!   legacy consumer is `addFileGlobRuleToGitignore` (`src/utils/git/gitignore.ts:58`).
//! * `git_exe` — every git spawn in this module and `context::git_output` use
//!   it, matching the legacy `execFileNoThrow(gitExe(), …)` pattern.
//! * `is_at_git_root` is defined at `src/utils/git.ts:235-251` but has no caller
//!   anywhere in the legacy tree. It is ported and fixture-tested; no production
//!   consumer was invented for it.
//!
//! # Why the module is self-contained
//!
//! `Cargo.toml` declares a `[[bin]]` and no `[lib]`, so `tests/` cannot import
//! `codeness::git_state`. `tests/git_state_fixture.rs` mounts this file with
//! `#[path = "../rust/git_state.rs"]`, the convention of
//! `tests/trusted_device_lane_r85.rs` and `tests/api_stream_lane_r80.rs`. The
//! only out-of-module reference is the canonical remote-URL normalizer, which
//! the fixture supplies with a structural shim. Keep new dependencies out of
//! this file unless the fixture is extended the same way.

// Only `get_is_git`/`get_branch`/`get_default_branch` have a production caller
// today (`context::git_snapshot`); the rest of the group is ported, tested and
// deliberately unwired until a caller exists. Same signal as
// `auto_dream.rs`/`ccr_client.rs`: keep the build warning-free without
// pretending the call sites exist.

use std::{
    fs,
    io::Read as _,
    path::{Component, Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::settings_sync::normalize_git_remote_url;

/// `MAX_FILE_SIZE_BYTES` (`src/utils/git.ts:548`): 500 MB per untracked file.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_FILE_SIZE_BYTES: u64 = 500 * 1024 * 1024;
/// `MAX_TOTAL_SIZE_BYTES` (`:549`): 5 GB across untracked files.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_TOTAL_SIZE_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// `MAX_FILE_COUNT` (`:550`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_FILE_COUNT: usize = 20_000;
/// `SNIFF_BUFFER_SIZE` (`:556`): binary sniff / small-file read window.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const SNIFF_BUFFER_SIZE: usize = 64 * 1024;
/// `BINARY_CHECK_SIZE` (`src/constants/files.ts:125`): sniffed prefix.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const BINARY_CHECK_SIZE: usize = 8192;

// Git metadata is normally tiny, but repositories can be downloaded from
// untrusted sources.  Keep each document bounded before parsing or allocating
// its full contents; the larger caps are for packed refs/config files.
const MAX_GIT_POINTER_BYTES: u64 = 64 * 1024;
const MAX_GIT_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_GIT_PACKED_REFS_BYTES: u64 = 16 * 1024 * 1024;
const MAX_GIT_IGNORE_BYTES: u64 = 1 * 1024 * 1024;

fn read_git_text_bounded(path: &Path, max_bytes: u64) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// `BINARY_EXTENSIONS` (`src/constants/files.ts:5-112`), lowercased.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const BINARY_EXTENSIONS: &[&str] = &[
    // Images
    ".png", ".jpg", ".jpeg", ".gif", ".bmp", ".ico", ".webp", ".tiff", ".tif", // Videos
    ".mp4", ".mov", ".avi", ".mkv", ".webm", ".wmv", ".flv", ".m4v", ".mpeg", ".mpg",
    // Audio
    ".mp3", ".wav", ".ogg", ".flac", ".aac", ".m4a", ".wma", ".aiff", ".opus",
    // Archives
    ".zip", ".tar", ".gz", ".bz2", ".7z", ".rar", ".xz", ".z", ".tgz", ".iso",
    // Executables/binaries
    ".exe", ".dll", ".so", ".dylib", ".bin", ".o", ".a", ".obj", ".lib", ".app", ".msi", ".deb",
    ".rpm", // Documents
    ".pdf", ".doc", ".docx", ".xls", ".xlsx", ".ppt", ".pptx", ".odt", ".ods", ".odp",
    // Fonts
    ".ttf", ".otf", ".woff", ".woff2", ".eot", // Bytecode / VM artifacts
    ".pyc", ".pyo", ".class", ".jar", ".war", ".ear", ".node", ".wasm", ".rlib",
    // Database files
    ".sqlite", ".sqlite3", ".db", ".mdb", ".idx", // Design / 3D
    ".psd", ".ai", ".eps", ".sketch", ".fig", ".xd", ".blend", ".3ds", ".max", // Flash
    ".swf", ".fla", // Lock/profiling data
    ".lockb", ".dat", ".data",
];

/// `GitHead` (`gitFilesystem.ts:149-183`): either a local branch or a detached
/// commit. A non-local symref resolves to `Detached` with the resolved SHA, or
/// `Detached("")` when it cannot be resolved, matching legacy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHead {
    Branch(String),
    Detached(String),
}

/// `GitFileStatus` (`src/utils/git.ts:384-387`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct GitFileStatus {
    pub tracked: Vec<String>,
    pub untracked: Vec<String>,
}

/// `GitRepoState` (`src/utils/git.ts:463-470`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct GitRepoState {
    pub commit_hash: String,
    pub branch_name: String,
    pub remote_url: Option<String>,
    pub is_head_on_remote: bool,
    pub is_clean: bool,
    pub worktree_count: usize,
}

/// One captured untracked file (`PreservedGitState.untracked_files`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct UntrackedFile {
    pub path: String,
    pub content: String,
}

/// `PreservedGitState` (`src/utils/git.ts:528-545`). Field names are the
/// legacy wire keys; the issue payload serializes this shape.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PreservedGitState {
    pub remote_base_sha: Option<String>,
    pub remote_base: Option<String>,
    pub patch: String,
    pub untracked_files: Vec<UntrackedFile>,
    pub format_patch: Option<String>,
    pub head_sha: Option<String>,
    pub branch_name: Option<String>,
}

// ---------------------------------------------------------------------------
// Filesystem discovery — `findGitRoot` / `resolveGitDir`
// ---------------------------------------------------------------------------

/// `getIsGit` (`src/utils/git.ts:218-229`): `findGitRoot(getCwd()) !== null`.
///
/// The legacy name is memoized; this one is not (see the module header).
pub fn get_is_git(cwd: &Path) -> bool {
    find_git_root(cwd).is_some()
}

/// `getGitDir` (`src/utils/git.ts:231-233`) = `resolveGitDir(cwd)`
/// (`gitFilesystem.ts:40-76`): the actual git directory, following a
/// worktree/submodule `.git` file's `gitdir:` pointer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_git_dir(cwd: &Path) -> Option<PathBuf> {
    resolve_git_dir(cwd)
}

/// `findGitRoot` (`src/utils/git.ts:27-109`): walk up from `cwd`, including the
/// filesystem root, looking for a `.git` directory or file. Lexical
/// absolutization only, like `path.resolve` (the legacy NFC normalization is
/// not observable on this Windows-only target).
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let absolute = lexically_absolute(start);
    for dir in absolute.ancestors() {
        let candidate = dir.join(".git");
        if let Ok(metadata) = fs::metadata(&candidate) {
            if metadata.is_dir() || metadata.is_file() {
                return Some(dir.to_path_buf());
            }
        }
    }
    None
}

/// `findCanonicalGitRoot` (`src/utils/git.ts:111-210`): the worktree-aware
/// repository identity. Unlike [`find_git_root`], a linked worktree resolves to
/// the main repository so every worktree shares project-scoped state.
pub fn find_canonical_git_root(start: &Path) -> Option<PathBuf> {
    let root = find_git_root(start)?;
    Some(resolve_canonical_root(&root))
}

/// `resolveCanonicalRoot` (`src/utils/git.ts:123-183`). Any read or validation
/// failure returns the input root, exactly the legacy `catch` arm.
fn resolve_canonical_root(git_root: &Path) -> PathBuf {
    linked_worktree_main_root(git_root).unwrap_or_else(|| git_root.to_owned())
}

pub(crate) fn linked_worktree_main_root(git_root: &Path) -> Option<PathBuf> {
    // A regular repository's `.git` is a directory; `read_to_string` fails and
    // the legacy `try` falls back to the input root.
    let marker = read_git_text_bounded(&git_root.join(".git"), MAX_GIT_POINTER_BYTES)?;
    let pointer = marker.trim().strip_prefix("gitdir:")?.trim();
    let worktree_git_dir = resolve_path(git_root, pointer);

    // Submodules have no `commondir`; they are separate repositories.
    let common = read_git_text_bounded(&worktree_git_dir.join("commondir"), MAX_GIT_POINTER_BYTES)?;
    let common_dir = resolve_path(&worktree_git_dir, common.trim());

    // SECURITY: `.git` and `commondir` are attacker-controlled in a downloaded
    // repository. Require the layout `git worktree add` creates: the worktree
    // gitdir is `<commonDir>/worktrees/<name>`, and its `gitdir` backlink is
    // `<gitRoot>/.git` (both realpath-resolved, like legacy).
    if worktree_git_dir.parent() != Some(common_dir.join("worktrees").as_path()) {
        return None;
    }
    let backlink_text =
        read_git_text_bounded(&worktree_git_dir.join("gitdir"), MAX_GIT_POINTER_BYTES)?;
    let backlink = fs::canonicalize(backlink_text.trim()).ok()?;
    let expected = fs::canonicalize(git_root).ok()?.join(".git");
    if backlink != expected {
        return None;
    }

    // Bare-repo worktrees have no working directory above the common dir; the
    // common dir itself is the stable identity (`anthropics/claude-code#27994`).
    if common_dir.file_name().and_then(|name| name.to_str()) == Some(".git") {
        common_dir.parent().map(Path::to_path_buf)
    } else {
        Some(common_dir)
    }
}

/// `isAtGitRoot` (`src/utils/git.ts:235-251`): the directory is the repository
/// root. Realpath comparison first, lexical paths when either canonicalization
/// fails — the legacy `try`/`catch`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_at_git_root(cwd: &Path) -> bool {
    let absolute = lexically_absolute(cwd);
    let Some(root) = find_git_root(&absolute) else {
        return false;
    };
    match (fs::canonicalize(&absolute), fs::canonicalize(&root)) {
        (Ok(resolved_cwd), Ok(resolved_root)) => resolved_cwd == resolved_root,
        _ => absolute == root,
    }
}

/// `dirIsInGitRepo` (`src/utils/git.ts:253-255`): `findGitRoot(cwd) !== null`.
pub fn dir_is_in_git_repo(cwd: &Path) -> bool {
    find_git_root(cwd).is_some()
}

/// `resolveGitDir` (`gitFilesystem.ts:40-76`).
fn resolve_git_dir(cwd: &Path) -> Option<PathBuf> {
    let root = find_git_root(cwd)?;
    let git_path = root.join(".git");
    let metadata = fs::metadata(&git_path).ok()?;
    if metadata.is_file() {
        // Worktree or submodule: `.git` is a file with `gitdir: <path>`.
        // Git strips the trailing newline (`setup.c`, `read_gitfile_gently`).
        let content = read_git_text_bounded(&git_path, MAX_GIT_POINTER_BYTES)?;
        let trimmed = content.trim();
        if let Some(raw_dir) = trimmed.strip_prefix("gitdir:") {
            return Some(resolve_path(&root, raw_dir.trim()));
        }
    }
    // Regular repo (or a malformed `.git` file, which legacy also returns).
    Some(git_path)
}

/// `getCommonDir` (`gitFilesystem.ts:273-280`): the shared git dir for a
/// worktree, or `None` for a regular repository.
fn get_common_dir(git_dir: &Path) -> Option<PathBuf> {
    let content = read_git_text_bounded(&git_dir.join("commondir"), MAX_GIT_POINTER_BYTES)?;
    Some(resolve_path(git_dir, content.trim()))
}

/// `path.resolve`-style lexical resolution: absolute when `raw` is absolute,
/// otherwise joined to `base`, with `.`/`..` collapsed but no symlink
/// resolution.
fn resolve_path(base: &Path, raw: &str) -> PathBuf {
    let candidate = Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    };
    normalize_components(&joined)
}

fn lexically_absolute(start: &Path) -> PathBuf {
    if start.is_absolute() {
        normalize_components(start)
    } else {
        let base = std::env::current_dir().unwrap_or_default();
        normalize_components(&base.join(start))
    }
}

fn normalize_components(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// `.git/HEAD`, refs and symrefs — `gitFilesystem.ts:98-309`
// ---------------------------------------------------------------------------

/// `readGitHead` (`gitFilesystem.ts:149-183`).
fn read_git_head(git_dir: &Path) -> Option<GitHead> {
    let content = read_git_text_bounded(&git_dir.join("HEAD"), MAX_GIT_POINTER_BYTES)?;
    let content = content.trim();
    if let Some(raw_ref) = content.strip_prefix("ref:") {
        let reference = raw_ref.trim();
        if let Some(name) = reference.strip_prefix("refs/heads/") {
            if !is_safe_ref_name(name) {
                return None;
            }
            return Some(GitHead::Branch(name.to_owned()));
        }
        // Unusual symref (e.g. during bisect) resolves to a SHA.
        if !is_safe_ref_name(reference) {
            return None;
        }
        return Some(GitHead::Detached(
            resolve_ref(git_dir, reference).unwrap_or_default(),
        ));
    }
    // Raw SHA (detached HEAD). A tampered HEAD must not flow downstream.
    if !is_valid_git_sha(content) {
        return None;
    }
    Some(GitHead::Detached(content.to_owned()))
}

/// `resolveRef` (`gitFilesystem.ts:203-219`): loose file first, then the common
/// dir for worktrees, then `packed-refs`.
fn resolve_ref(git_dir: &Path, reference: &str) -> Option<String> {
    if let Some(sha) = resolve_ref_in_dir(git_dir, reference) {
        return Some(sha);
    }
    if let Some(common_dir) = get_common_dir(git_dir) {
        if common_dir != git_dir {
            return resolve_ref_in_dir(&common_dir, reference);
        }
    }
    None
}

fn resolve_ref_in_dir(dir: &Path, reference: &str) -> Option<String> {
    // Loose ref file.
    if let Some(content) = read_git_text_bounded(&dir.join(reference), MAX_GIT_POINTER_BYTES) {
        let content = content.trim();
        if let Some(target) = content.strip_prefix("ref:") {
            let target = target.trim();
            if !is_safe_ref_name(target) {
                return None;
            }
            return resolve_ref(dir, target);
        }
        // A tampered ref file is a hard `null`, not a fall-through to packed.
        return is_valid_git_sha(content).then(|| content.to_owned());
    }

    // packed-refs: skip `#` headers and `^` peeled lines; entries are
    // `<sha> <refname>`.
    let packed = read_git_text_bounded(&dir.join("packed-refs"), MAX_GIT_PACKED_REFS_BYTES)?;
    for line in packed.split('\n') {
        if line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        let Some(space) = line.find(' ') else {
            continue;
        };
        if &line[space + 1..] == reference {
            let sha = &line[..space];
            return is_valid_git_sha(sha).then(|| sha.to_owned());
        }
    }
    None
}

/// `readRawSymref` (`gitFilesystem.ts:287-309`).
fn read_raw_symref(git_dir: &Path, ref_path: &str, branch_prefix: &str) -> Option<String> {
    let content = read_git_text_bounded(&git_dir.join(ref_path), MAX_GIT_POINTER_BYTES)?;
    let content = content.trim();
    let target = content.strip_prefix("ref:")?.trim();
    let name = target.strip_prefix(branch_prefix)?;
    is_safe_ref_name(name).then(|| name.to_owned())
}

/// `isSafeRefName` (`gitFilesystem.ts:98-119`): allowlist-only ASCII.
fn is_safe_ref_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('-') || name.starts_with('/') {
        return false;
    }
    if name.contains("..") {
        return false;
    }
    if name.split('/').any(|part| part.is_empty() || part == ".") {
        return false;
    }
    name.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'+' | b'-' | b'@')
    })
}

/// `isValidGitSha` (`gitFilesystem.ts:129-131`): full lowercase SHA-1/SHA-256.
fn is_valid_git_sha(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

// ---------------------------------------------------------------------------
// `.git/config` — `gitConfigParser.ts`
// ---------------------------------------------------------------------------

/// `parseGitConfigValue` (`gitConfigParser.ts:18-30`): first matching key under
/// the section/subsection. Any read/parse failure is `None`.
fn parse_git_config_value(
    git_dir: &Path,
    section: &str,
    subsection: Option<&str>,
    key: &str,
) -> Option<String> {
    let config = read_git_text_bounded(&git_dir.join("config"), MAX_GIT_CONFIG_BYTES)?;
    parse_config_string(&config, section, subsection, key)
}

/// `parseConfigString` (`gitConfigParser.ts:36-73`).
fn parse_config_string(
    config: &str,
    section: &str,
    subsection: Option<&str>,
    key: &str,
) -> Option<String> {
    parse_config_string_all(config, section, subsection, key)
        .into_iter()
        .next()
}

/// Every value of a repeated key. Git's config is a multi-map — `remote.origin.fetch`
/// and `url.*.insteadOf` legitimately appear once per line — while legacy's
/// `parseConfigString` stops at the first match.
fn parse_config_string_all(
    config: &str,
    section: &str,
    subsection: Option<&str>,
    key: &str,
) -> Vec<String> {
    let section_lower = section.to_ascii_lowercase();
    let key_lower = key.to_ascii_lowercase();
    let mut in_section = false;
    let mut values = Vec::new();

    for line in config.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_section = matches_section_header(trimmed, &section_lower, subsection);
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((found_key, value)) = parse_key_value(trimmed) {
            if found_key.to_ascii_lowercase() == key_lower {
                values.push(value);
            }
        }
    }
    values
}

/// Every matching value from `<git dir>/config`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn git_config_values(
    git_dir: &Path,
    section: &str,
    subsection: Option<&str>,
    key: &str,
) -> Vec<String> {
    let Some(config) = read_git_text_bounded(&git_dir.join("config"), MAX_GIT_CONFIG_BYTES) else {
        return Vec::new();
    };
    parse_config_string_all(&config, section, subsection, key)
}

/// `parseKeyValue` (`gitConfigParser.ts:78-108`).
fn parse_key_value(line: &str) -> Option<(String, String)> {
    let chars: Vec<char> = line.chars().collect();
    let mut index = 0;
    while index < chars.len() && is_config_key_char(chars[index]) {
        index += 1;
    }
    if index == 0 {
        return None;
    }
    let key: String = chars[..index].iter().collect();

    while index < chars.len() && matches!(chars[index], ' ' | '\t') {
        index += 1;
    }
    if index >= chars.len() || chars[index] != '=' {
        return None;
    }
    index += 1;
    while index < chars.len() && matches!(chars[index], ' ' | '\t') {
        index += 1;
    }
    Some((key, parse_config_value(&chars, index)))
}

/// `parseValue` (`gitConfigParser.ts:114-184`).
fn parse_config_value(chars: &[char], start: usize) -> String {
    let mut result = String::new();
    let mut in_quote = false;
    let mut index = start;

    while index < chars.len() {
        let ch = chars[index];
        if !in_quote && (ch == '#' || ch == ';') {
            break;
        }
        if ch == '"' {
            in_quote = !in_quote;
            index += 1;
            continue;
        }
        if ch == '\\' && index + 1 < chars.len() {
            let next = chars[index + 1];
            if in_quote {
                match next {
                    'n' => result.push('\n'),
                    't' => result.push('\t'),
                    'b' => result.push('\u{8}'),
                    '"' => result.push('"'),
                    '\\' => result.push('\\'),
                    // Git silently drops the backslash for unknown escapes.
                    other => result.push(other),
                }
                index += 2;
                continue;
            }
            if next == '\\' {
                result.push('\\');
                index += 2;
                continue;
            }
            // Outside quotes a lone backslash is literal.
        }
        result.push(ch);
        index += 1;
    }

    if in_quote {
        return result;
    }
    let trimmed_len = result.trim_end_matches([' ', '\t']).len();
    result.truncate(trimmed_len);
    result
}

/// `matchesSectionHeader` (`gitConfigParser.ts:198-268`).
fn matches_section_header(line: &str, section_lower: &str, subsection: Option<&str>) -> bool {
    let chars: Vec<char> = line.chars().collect();
    let mut index = 1;
    while index < chars.len() && !matches!(chars[index], ']' | ' ' | '\t' | '"') {
        index += 1;
    }
    let found_section: String = chars[1..index]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();
    if found_section != section_lower {
        return false;
    }

    let Some(subsection) = subsection else {
        return index < chars.len() && chars[index] == ']';
    };

    while index < chars.len() && matches!(chars[index], ' ' | '\t') {
        index += 1;
    }
    if index >= chars.len() || chars[index] != '"' {
        return false;
    }
    index += 1;

    let mut found_subsection = String::new();
    while index < chars.len() && chars[index] != '"' {
        if chars[index] == '\\' && index + 1 < chars.len() {
            found_subsection.push(chars[index + 1]);
            index += 2;
            continue;
        }
        found_subsection.push(chars[index]);
        index += 1;
    }

    if index >= chars.len() || chars[index] != '"' {
        return false;
    }
    index += 1;
    if index >= chars.len() || chars[index] != ']' {
        return false;
    }
    found_subsection == subsection
}

fn is_config_key_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-'
}

// ---------------------------------------------------------------------------
// `.gitignore` — git's per-directory ignore rules
// ---------------------------------------------------------------------------

/// One line of a `.gitignore` file, after git's line-level clean-up (comments
/// and blanks dropped, `!` negation, trailing `/` directory-only, a slash
/// anywhere else anchoring the pattern to the file's directory).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitignoreRule {
    pub pattern: String,
    pub negated: bool,
    pub directory_only: bool,
    pub anchored: bool,
}

impl GitignoreRule {
    fn parse(line: &str) -> Option<Self> {
        let line = trim_unescaped_trailing_spaces(line);
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (negated, rest) = match line.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let directory_only = rest.ends_with('/');
        let unanchored = rest.trim_end_matches('/').trim_start_matches('/');
        if unanchored.is_empty() {
            return None;
        }
        Some(Self {
            pattern: unanchored.to_owned(),
            negated,
            directory_only,
            anchored: rest.contains('/'),
        })
    }

    fn matches(&self, path: &str, is_dir: bool) -> bool {
        if self.directory_only && !is_dir {
            return false;
        }
        if self.anchored {
            return glob_path_matches(&self.pattern, path);
        }
        path.split('/')
            .any(|component| glob_component_matches(&self.pattern, component))
    }
}

/// A parsed `.gitignore` file. `is_ignored` applies git's last-match-wins
/// ordering across the file's rules.
#[derive(Clone, Debug, Default)]
pub struct Gitignore {
    rules: Vec<GitignoreRule>,
}

impl Gitignore {
    pub fn parse(content: &str) -> Self {
        let rules = content
            .split('\n')
            .filter_map(|line| GitignoreRule::parse(line.trim_end_matches('\r')))
            .collect();
        Self { rules }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn rules(&self) -> &[GitignoreRule] {
        &self.rules
    }

    /// `None` when no rule matches; otherwise the last matching rule's verdict.
    pub fn match_path(&self, path: &str, is_dir: bool) -> Option<bool> {
        self.rules
            .iter()
            .filter(|rule| rule.matches(path, is_dir))
            .last()
            .map(|rule| !rule.negated)
    }

    pub fn is_ignored(&self, path: &str, is_dir: bool) -> bool {
        self.match_path(path, is_dir).unwrap_or(false)
    }
}

/// `<git dir>/.gitignore` plus `<git dir>/info/exclude`, the two ignore files
/// that live outside the worktree.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_gitignore(git_dir: &Path) -> Gitignore {
    let mut rules = Vec::new();
    for path in [git_dir.join("info/exclude"), git_dir.join(".gitignore")] {
        if let Some(content) = read_git_text_bounded(&path, MAX_GIT_IGNORE_BYTES) {
            rules.extend(Gitignore::parse(&content).rules);
        }
    }
    Gitignore { rules }
}

/// `trimTrailingSpaces` (`gitignore` semantics): trailing spaces end a pattern
/// unless escaped, in which case one literal space survives.
fn trim_unescaped_trailing_spaces(line: &str) -> &str {
    if let Some(stripped) = line.strip_suffix("\\ ") {
        return stripped;
    }
    line.trim_end_matches(' ')
}

fn glob_component_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut memo = vec![vec![None; text.len() + 1]; pattern.len() + 1];
    fn walk(
        pattern: &[char],
        text: &[char],
        pi: usize,
        ti: usize,
        memo: &mut [Vec<Option<bool>>],
    ) -> bool {
        if let Some(answer) = memo[pi][ti] {
            return answer;
        }
        let answer = if pi == pattern.len() {
            ti == text.len()
        } else {
            match pattern[pi] {
                '*' => {
                    walk(pattern, text, pi + 1, ti, memo)
                        || (ti < text.len()
                            && text[ti] != '/'
                            && walk(pattern, text, pi, ti + 1, memo))
                }
                '?' => {
                    ti < text.len() && text[ti] != '/' && walk(pattern, text, pi + 1, ti + 1, memo)
                }
                '[' => {
                    let (matched, next) = match_class(&pattern[pi..], text.get(ti).copied());
                    matched && walk(pattern, text, pi + next, ti + 1, memo)
                }
                '\\' if pi + 1 < pattern.len() => {
                    ti < text.len()
                        && text[ti] == pattern[pi + 1]
                        && walk(pattern, text, pi + 2, ti + 1, memo)
                }
                ch => {
                    ti < text.len() && text[ti] == ch && walk(pattern, text, pi + 1, ti + 1, memo)
                }
            }
        };
        memo[pi][ti] = Some(answer);
        answer
    }
    walk(&pattern, &text, 0, 0, &mut memo)
}

/// Match one `[...]` class at the start of `class`; returns the verdict and the
/// number of pattern characters the class spans (`[...]` inclusive).
fn match_class(class: &[char], candidate: Option<char>) -> (bool, usize) {
    let Some(ch) = candidate else {
        let mut index = 1;
        while index < class.len() && class[index] != ']' {
            index += 1;
        }
        return (false, (index + 1).min(class.len()));
    };
    let mut index = 1;
    let negated = matches!(class.get(index), Some('!') | Some('^'));
    if negated {
        index += 1;
    }
    let mut matched = false;
    let mut first = true;
    while index < class.len() && (class[index] != ']' || first) {
        first = false;
        if index + 2 < class.len() && class[index + 1] == '-' && class[index + 2] != ']' {
            if class[index] <= ch && ch <= class[index + 2] {
                matched = true;
            }
            index += 3;
            continue;
        }
        if class[index] == ch {
            matched = true;
        }
        index += 1;
    }
    let span = (index + 1).min(class.len());
    (matched != negated, span)
}

fn glob_path_matches(pattern: &str, path: &str) -> bool {
    fn walk(pattern: &[&str], path: &[&str]) -> bool {
        match pattern.split_first() {
            None => path.is_empty(),
            Some((&"**", rest)) => {
                walk(rest, path) || (!path.is_empty() && walk(pattern, &path[1..]))
            }
            Some((segment, rest)) => match path.split_first() {
                Some((component, tail)) => {
                    glob_component_matches(segment, component) && walk(rest, tail)
                }
                None => false,
            },
        }
    }
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    walk(&pattern, &path)
}

// ---------------------------------------------------------------------------
// State readers — `computeBranch` / `computeHead` / `computeRemoteUrl` /
// `computeDefaultBranch` (`gitFilesystem.ts:500-566`)
// ---------------------------------------------------------------------------

/// `getHead` (`src/utils/git.ts:257-259`): `''` when not a repo, on an unborn
/// branch, or when the ref cannot be resolved.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_head(cwd: &Path) -> String {
    let Some(git_dir) = resolve_git_dir(cwd) else {
        return String::new();
    };
    match read_git_head(&git_dir) {
        Some(GitHead::Branch(name)) => {
            resolve_ref(&git_dir, &format!("refs/heads/{name}")).unwrap_or_default()
        }
        Some(GitHead::Detached(sha)) => sha,
        None => String::new(),
    }
}

/// `getBranch` (`src/utils/git.ts:261-263`): `'HEAD'` when detached or not a
/// repository.
pub fn get_branch(cwd: &Path) -> String {
    let Some(git_dir) = resolve_git_dir(cwd) else {
        return "HEAD".to_owned();
    };
    match read_git_head(&git_dir) {
        Some(GitHead::Branch(name)) => name,
        Some(GitHead::Detached(_)) | None => "HEAD".to_owned(),
    }
}

/// `getDefaultBranch` (`src/utils/git.ts:265-267`): `origin/HEAD` symref first,
/// then `main`, then `master`, then `'main'`.
pub fn get_default_branch(cwd: &Path) -> String {
    let Some(git_dir) = resolve_git_dir(cwd) else {
        return "main".to_owned();
    };
    let common_dir = get_common_dir(&git_dir).unwrap_or(git_dir);
    if let Some(branch) = read_raw_symref(
        &common_dir,
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/",
    ) {
        return branch;
    }
    for candidate in ["main", "master"] {
        if resolve_ref(&common_dir, &format!("refs/remotes/origin/{candidate}")).is_some() {
            return candidate.to_owned();
        }
    }
    "main".to_owned()
}

/// `getRemoteUrl` (`src/utils/git.ts:269-271`): the `remote.origin.url` from
/// `.git/config`, falling back to the worktree common dir.
pub fn get_remote_url(cwd: &Path) -> Option<String> {
    let git_dir = resolve_git_dir(cwd)?;
    if let Some(url) = parse_git_config_value(&git_dir, "remote", Some("origin"), "url") {
        if !url.is_empty() {
            return Some(url);
        }
    }
    let common_dir = get_common_dir(&git_dir)?;
    if common_dir == git_dir {
        return None;
    }
    parse_git_config_value(&common_dir, "remote", Some("origin"), "url")
        .filter(|url| !url.is_empty())
}

/// `getRepoRemoteHash` (`src/utils/git.ts:329-338`): the first 16 hex chars of
/// SHA-256 over [`normalize_git_remote_url`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_repo_remote_hash(cwd: &Path) -> Option<String> {
    let remote_url = get_remote_url(cwd)?;
    let normalized = normalize_git_remote_url(&remote_url)?;
    let digest = Sha256::digest(normalized.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    Some(hex[..16].to_owned())
}

/// `getWorktreeCount` (`src/utils/git.ts:419-421`) =
/// `getWorktreeCountFromFs` (`gitFilesystem.ts:686-699`): entries under
/// `<commonDir>/worktrees` plus the main worktree. `0` outside a repository,
/// `1` when there is no `worktrees` directory.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_worktree_count(cwd: &Path) -> usize {
    let Some(git_dir) = resolve_git_dir(cwd) else {
        return 0;
    };
    let common_dir = get_common_dir(&git_dir).unwrap_or(git_dir);
    match fs::read_dir(common_dir.join("worktrees")) {
        Ok(entries) => entries.count() + 1,
        Err(_) => 1,
    }
}

// ---------------------------------------------------------------------------
// git subprocess helpers
// ---------------------------------------------------------------------------

/// `gitExe` (`src/utils/git.ts:212-216`): `whichSync('git') || 'git'`, memoized
/// once. Windows resolves through `where.exe` and takes the first match, the
/// command legacy spawns in `src/utils/which.ts:28-40`.
pub fn git_exe() -> &'static str {
    static GIT_EXE: OnceLock<String> = OnceLock::new();
    GIT_EXE
        .get_or_init(|| which_sync("git").unwrap_or_else(|| "git".to_owned()))
        .as_str()
}

fn which_sync(command: &str) -> Option<String> {
    let program = if cfg!(windows) { "where.exe" } else { "which" };
    let output = Command::new(program).arg(command).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.trim().lines().next().unwrap_or_default().trim();
    (!first.is_empty()).then(|| first.to_owned())
}

/// Result of one legacy `execFileNoThrow(gitExe(), args, { preserveOutputOnError:
/// false })`: stdout decoded as UTF-8 and the exit code, where a spawn failure
/// or signal death reads as `1` (`execFileNoThrow.ts:132-140`).
struct GitRun {
    stdout: String,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    stderr: String,
    code: i32,
}

fn run_git(cwd: &Path, args: &[&str]) -> GitRun {
    match Command::new(git_exe())
        .args(args)
        .current_dir(cwd)
        // Local operations only: never block on a credential prompt, never take
        // an optional index lock for a read, and treat paths as literal so a
        // repository file named like a pathspec cannot widen an `add`.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .output()
    {
        Ok(output) => GitRun {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            code: output.status.code().unwrap_or(1),
        },
        Err(_) => GitRun {
            stdout: String::new(),
            stderr: String::new(),
            code: 1,
        },
    }
}

/// Another process holding `index.lock` is transient. Never remove the lock
/// file: the holder may still be writing through it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_transient_lock_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("index.lock")
        || lower.contains("another git process")
        || lower.contains("could not lock")
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn run_git_with_lock_retry(cwd: &Path, args: &[&str]) -> GitRun {
    let mut last = None;
    for attempt in 0..4u32 {
        let run = run_git(cwd, args);
        if run.code == 0 || !is_transient_lock_error(&run.stderr) {
            return run;
        }
        last = Some(run);
        std::thread::sleep(std::time::Duration::from_millis(50 * (1u64 << attempt)));
    }
    last.expect("at least one attempt ran")
}

/// `getIsHeadOnRemote` (`src/utils/git.ts:340-345`): `git rev-parse @{u}`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_is_head_on_remote(cwd: &Path) -> bool {
    run_git(cwd, &["rev-parse", "@{u}"]).code == 0
}

/// `hasUnpushedCommits` (`src/utils/git.ts:347-354`):
/// `git rev-list --count @{u}..HEAD`, true only on exit 0 and a positive count.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_unpushed_commits(cwd: &Path) -> bool {
    let run = run_git(cwd, &["rev-list", "--count", "@{u}..HEAD"]);
    run.code == 0 && parse_int_prefix(run.stdout.trim()) > 0
}

/// `parseInt(value, 10)` (`src/utils/git.ts:353`): leading decimal digits, no
/// error on trailing text, `0` when no digits (JS `NaN > 0` is false).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_int_prefix(value: &str) -> i64 {
    let mut chars = value.trim_start().chars().peekable();
    let mut sign = 1i64;
    match chars.peek() {
        Some('-') => {
            sign = -1;
            chars.next();
        }
        Some('+') => {
            chars.next();
        }
        _ => {}
    }
    let mut parsed = 0i64;
    let mut saw_digit = false;
    for ch in chars {
        let Some(digit) = ch.to_digit(10) else {
            break;
        };
        parsed = parsed.saturating_mul(10).saturating_add(i64::from(digit));
        saw_digit = true;
    }
    if saw_digit { sign * parsed } else { 0 }
}

/// `getIsClean` (`src/utils/git.ts:356-367`). `ignore_untracked` maps to the
/// legacy `-uno` option. **A failed git run counts as clean**, exactly like
/// legacy (empty stdout, exit code ignored).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_is_clean(cwd: &Path, ignore_untracked: bool) -> bool {
    let mut args = vec!["--no-optional-locks", "status", "--porcelain"];
    if ignore_untracked {
        args.push("-uno");
    }
    run_git(cwd, &args).stdout.trim().is_empty()
}

/// `getChangedFiles` (`src/utils/git.ts:369-382`): the second field of every
/// `git --no-optional-locks status --porcelain` line, as produced by the legacy
/// `line.trim().split(' ', 2)[1]?.trim()` expression.
///
/// `split(' ', 2)` truncates the result array after two entries; it is not a
/// split-on-first-space-and-keep-the-rest. The port reproduces that exactly:
///
/// * a line with one space (` M modified.txt`, `?? untracked.txt`) yields the
///   path;
/// * a staged entry has two status columns followed by a space
///   (`R  old -> new`, `A  staged.txt`), so its second field is empty and the
///   result contains `""`;
/// * git quotes a path that contains spaces (`?? "untracked two.txt"`), and
///   the second space is inside the quotes, so the field is the truncated
///   `"untracked` (leading double quote, no closing quote).
///
/// A line with no space yields `undefined` in legacy and is dropped; an empty
/// field is still a string, so `""` entries survive the `filter`.
///
/// Failure is the legacy `preserveOutputOnError: false` shape: a non-zero exit
/// discards stdout and returns an empty vector, which is also what happens
/// outside a repository (`execFileNoThrow.ts:123-131`).
pub fn get_changed_files(cwd: &Path) -> Vec<String> {
    let run = run_git(cwd, &["--no-optional-locks", "status", "--porcelain"]);
    if run.code != 0 {
        return Vec::new();
    }
    run.stdout
        .trim()
        .split('\n')
        .filter_map(|line| {
            let (_, rest) = line.trim().split_once(' ')?;
            Some(
                rest.split_once(' ')
                    .map_or(rest, |(field, _)| field)
                    .trim()
                    .to_owned(),
            )
        })
        .collect()
}

/// `getFileStatus` (`src/utils/git.ts:389-417`): porcelain lines split into
/// `tracked` (everything except `??`) and `untracked`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_file_status(cwd: &Path) -> GitFileStatus {
    let run = run_git(cwd, &["--no-optional-locks", "status", "--porcelain"]);
    let mut status = GitFileStatus::default();
    for line in run.stdout.trim().split('\n') {
        if line.is_empty() {
            continue;
        }
        let prefix: String = line.chars().take(2).collect();
        let filename: String = line.chars().skip(2).collect::<String>().trim().to_owned();
        if prefix == "??" {
            status.untracked.push(filename);
        } else if !filename.is_empty() {
            status.tracked.push(filename);
        }
    }
    status
}

/// `stashToCleanState` (`src/utils/git.ts:429-461`): stage untracked files so
/// the stash cannot delete them, then `git stash push --message <message>`.
/// Returns `false` when the add or the stash fails (legacy's `catch` too).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn stash_to_clean_state(cwd: &Path, message: Option<&str>) -> bool {
    let stash_message = message
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "Claude Code auto-stash - {}",
                OffsetDateTime::now_utc()
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap()
            )
        });

    let untracked = untracked_paths(cwd);
    // Stage in bounded batches: an untracked-tree enumeration can be very long,
    // and Windows caps a command line at 32 Ki characters.
    for batch in untracked.chunks(64) {
        let mut args: Vec<&str> = vec!["add", "--"];
        args.extend(batch.iter().map(String::as_str));
        if run_git_with_lock_retry(cwd, &args).code != 0 {
            return false;
        }
    }

    run_git_with_lock_retry(cwd, &["stash", "push", "--message", &stash_message]).code == 0
}

/// Untracked paths, raw and NUL-separated.
///
/// `get_file_status` keeps the legacy porcelain spelling (git quotes names with
/// spaces and escapes them), which is safe for display but not for `git add`:
/// the quoted form is not a path. `ls-files -z` emits the exact bytes git will
/// accept, and `--`/`GIT_LITERAL_PATHSPECS` keep a name like `--force` or
/// `:(exclude)…` from becoming an option or pathspec magic.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn untracked_paths(cwd: &Path) -> Vec<String> {
    let run = run_git(cwd, &["ls-files", "--others", "--exclude-standard", "-z"]);
    if run.code != 0 {
        return Vec::new();
    }
    run.stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `getGitState` (`src/utils/git.ts:472-502`): the six reads combined. `None`
/// mirrors the legacy `catch`, but every step here already swallows failure.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_git_state(cwd: &Path) -> Option<GitRepoState> {
    Some(GitRepoState {
        commit_hash: get_head(cwd),
        branch_name: get_branch(cwd),
        remote_url: get_remote_url(cwd),
        is_head_on_remote: get_is_head_on_remote(cwd),
        is_clean: get_is_clean(cwd, false),
        worktree_count: get_worktree_count(cwd),
    })
}

// ---------------------------------------------------------------------------
// Repository slug — `getGithubRepo` (`src/utils/git.ts:504-521`) and
// `parseGitRemote` (`src/utils/detectRepository.ts:87-124`)
// ---------------------------------------------------------------------------

/// `getGithubRepo` (`src/utils/git.ts:504-521`): `owner/name` only for
/// `github.com`; GHE and non-URL remotes are `None`.
pub fn get_github_repo(cwd: &Path) -> Option<String> {
    let remote_url = get_remote_url(cwd)?;
    let parsed = parse_git_remote(&remote_url)?;
    (parsed.0 == "github.com").then(|| format!("{}/{}", parsed.1, parsed.2))
}

/// `parseGitRemote` (`src/utils/detectRepository.ts:87-124`) returning
/// `(host, owner, name)`.
fn parse_git_remote(input: &str) -> Option<(String, String, String)> {
    let trimmed = input.trim();

    // SSH format: git@host:owner/repo.git
    if let Some(rest) = trimmed.strip_prefix("git@") {
        if let Some((host, path)) = rest.split_once(':') {
            if !host.is_empty() && !host.contains(':') {
                if let Some((owner, name)) = path.split_once('/') {
                    let name = name.strip_suffix(".git").unwrap_or(name);
                    if !owner.is_empty()
                        && !name.is_empty()
                        && !owner.contains('/')
                        && !name.contains('/')
                        && looks_like_real_hostname(host)
                    {
                        return Some((host.to_owned(), owner.to_owned(), name.to_owned()));
                    }
                }
            }
        }
        return None;
    }

    // URL format: https://host/owner/repo.git, ssh://git@host/owner/repo,
    // git://host/owner/repo.
    let (scheme, rest) = trimmed.split_once("://")?;
    if !matches!(scheme, "http" | "https" | "ssh" | "git") {
        return None;
    }
    let (authority, path) = rest.split_once('/')?;
    let host_with_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host_only, port_ok) = match host_with_port.split_once(':') {
        Some((host, port)) => (
            host,
            !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()),
        ),
        None => (host_with_port, true),
    };
    if host_only.is_empty() || !port_ok || !looks_like_real_hostname(host_only) {
        return None;
    }
    let (owner, name) = path.split_once('/')?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    let host = if matches!(scheme, "http" | "https") {
        host_with_port
    } else {
        host_only
    };
    Some((host.to_owned(), owner.to_owned(), name.to_owned()))
}

/// `looksLikeRealHostname` (`src/utils/detectRepository.ts:174-184`): a dot and
/// an alphabetic last segment.
fn looks_like_real_hostname(host: &str) -> bool {
    if !host.contains('.') {
        return false;
    }
    let Some(last_segment) = host.split('.').next_back() else {
        return false;
    };
    !last_segment.is_empty() && last_segment.bytes().all(|byte| byte.is_ascii_alphabetic())
}

// ---------------------------------------------------------------------------
// `findRemoteBase` (`src/utils/git.ts:562-603`)
// ---------------------------------------------------------------------------

/// Priority: the current branch's upstream, then `origin`'s HEAD branch from
/// `git remote show origin -- HEAD`, then `origin/main`, `origin/staging`,
/// `origin/master`, then `None`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn find_remote_base(cwd: &Path) -> Option<String> {
    let tracking = run_git(
        cwd,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    );
    if tracking.code == 0 {
        let branch = tracking.stdout.trim();
        if is_argument_safe_revision(branch) {
            return Some(branch.to_owned());
        }
    }

    let remote_refs = run_git(cwd, &["remote", "show", "origin", "--", "HEAD"]);
    if remote_refs.code == 0 {
        if let Some(branch) = parse_head_branch(&remote_refs.stdout) {
            let remote_base = format!("origin/{branch}");
            if is_argument_safe_revision(&remote_base) {
                return Some(remote_base);
            }
        }
    }

    for candidate in ["origin/main", "origin/staging", "origin/master"] {
        if run_git(cwd, &["rev-parse", "--verify", candidate]).code == 0 {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// A revision handed to a later `git` command must not look like an option or
/// carry control/whitespace. Whatever git printed for the upstream is still
/// repository-controlled data, not a reason to trust it as argv.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_argument_safe_revision(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
}

/// `/HEAD branch: (\S+)/` (`src/utils/git.ts:583`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_head_branch(output: &str) -> Option<String> {
    let marker = "HEAD branch: ";
    let start = output.find(marker)? + marker.len();
    let branch: String = output[start..]
        .chars()
        .take_while(|ch| !ch.is_whitespace())
        .collect();
    (!branch.is_empty()).then_some(branch)
}

// ---------------------------------------------------------------------------
// `preserveGitStateForIssue` (`src/utils/git.ts:605-845`)
// ---------------------------------------------------------------------------

/// `preserveGitStateForIssue` (`:724`). HEAD-only mode is used for a shallow
/// clone, no remote base, or a failed merge-base; only "not a repository"
/// returns `None`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn preserve_git_state_for_issue(cwd: &Path) -> Option<PreservedGitState> {
    if !get_is_git(cwd) {
        return None;
    }

    if is_shallow_clone(cwd) {
        return Some(head_only_state(cwd));
    }

    let Some(remote_base) = find_remote_base(cwd) else {
        return Some(head_only_state(cwd));
    };

    let merge_base = run_git(cwd, &["merge-base", "HEAD", &remote_base]);
    if merge_base.code != 0 || merge_base.stdout.trim().is_empty() {
        return Some(head_only_state(cwd));
    }
    let remote_base_sha = merge_base.stdout.trim().to_owned();

    // Legacy runs these five under Promise.all; they do not mutate the repo, so
    // serial execution returns the same record (see the module header).
    let patch = run_git(cwd, &["diff", &remote_base_sha]);
    let untracked_files = capture_untracked_files(cwd);
    let format_patch = run_git(
        cwd,
        &[
            "format-patch",
            &format!("{remote_base_sha}..HEAD"),
            "--stdout",
        ],
    );
    let head = run_git(cwd, &["rev-parse", "HEAD"]);
    let branch = run_git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]);

    let format_patch = (format_patch.code == 0 && !format_patch.stdout.trim().is_empty())
        .then(|| format_patch.stdout);
    let head_sha = {
        let value = head.stdout.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let branch_name = {
        let value = branch.stdout.trim();
        (!value.is_empty() && value != "HEAD").then(|| value.to_owned())
    };

    Some(PreservedGitState {
        remote_base_sha: Some(remote_base_sha),
        remote_base: Some(remote_base),
        patch: patch.stdout,
        untracked_files,
        format_patch,
        head_sha,
        branch_name,
    })
}

/// The shared `remote_base_sha: null, remote_base: null, patch: git diff HEAD,
/// …` record used by every fallback arm of `preserveGitStateForIssue`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn head_only_state(cwd: &Path) -> PreservedGitState {
    PreservedGitState {
        patch: run_git(cwd, &["diff", "HEAD"]).stdout,
        untracked_files: capture_untracked_files(cwd),
        ..PreservedGitState::default()
    }
}

/// `isShallowClone` (`src/utils/git.ts:608-610`) = `isShallowCloneFs`
/// (`gitFilesystem.ts:667-679`): existence of `<commonDir>/shallow`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_shallow_clone(cwd: &Path) -> bool {
    let Some(git_dir) = resolve_git_dir(cwd) else {
        return false;
    };
    let common_dir = get_common_dir(&git_dir).unwrap_or(git_dir);
    fs::metadata(common_dir.join("shallow")).is_ok()
}

/// `captureUntrackedFiles` (`src/utils/git.ts:616-713`): `git ls-files --others
/// --exclude-standard`, then size/binary-filtered contents. Paths are resolved
/// against `cwd`, the repository passed in (legacy resolves against
/// `getCwd()`, which is the same directory on every call site).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn capture_untracked_files(cwd: &Path) -> Vec<UntrackedFile> {
    let listed = run_git(cwd, &["ls-files", "--others", "--exclude-standard"]);
    if listed.code != 0 {
        return Vec::new();
    }
    let trimmed = listed.stdout.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut result = Vec::new();
    let mut total_size = 0u64;

    for file_path in trimmed.split('\n').filter(|line| !line.is_empty()) {
        if result.len() >= MAX_FILE_COUNT {
            break;
        }
        if has_binary_extension(file_path) {
            continue;
        }

        // `ls-files` prints repository-relative paths. Refuse anything that
        // resolves outside the directory being captured: a hostile repository
        // must not turn untracked-file capture into an arbitrary read.
        let Some(path) = join_within(cwd, file_path) else {
            continue;
        };
        // Do not follow a symlink out of the repository (a junction is still a
        // directory entry; reading through a file symlink is the readable leak).
        let Ok(link_metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if link_metadata.file_type().is_symlink() {
            continue;
        }
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        let file_size = metadata.len();
        if file_size > MAX_FILE_SIZE_BYTES {
            continue;
        }
        if total_size + file_size > MAX_TOTAL_SIZE_BYTES {
            break;
        }
        if file_size == 0 {
            result.push(UntrackedFile {
                path: file_path.to_owned(),
                content: String::new(),
            });
            continue;
        }

        let sniff_size = SNIFF_BUFFER_SIZE.min(file_size as usize);
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let mut sniff = Vec::with_capacity(sniff_size);
        if file
            .take(sniff_size as u64)
            .read_to_end(&mut sniff)
            .is_err()
        {
            continue;
        }
        if is_binary_content(&sniff) {
            continue;
        }

        let content = if file_size <= sniff_size as u64 {
            String::from_utf8_lossy(&sniff).into_owned()
        } else {
            match fs::read(&path) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(_) => continue,
            }
        };
        result.push(UntrackedFile {
            path: file_path.to_owned(),
            content,
        });
        total_size += file_size;
    }

    result
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn join_within(base: &Path, relative: &str) -> Option<PathBuf> {
    let candidate = Path::new(relative);
    if candidate.is_absolute() {
        return None;
    }
    let joined = base.join(candidate);
    let base = lexically_absolute(base);
    let joined = lexically_absolute(&joined);
    joined.starts_with(&base).then_some(joined)
}

/// `hasBinaryExtension` (`src/constants/files.ts:117-120`). The legacy
/// `slice(lastIndexOf('.'))` returns the **last character** when the path has
/// no dot; that quirk is kept.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn has_binary_extension(file_path: &str) -> bool {
    let extension = match file_path.rfind('.') {
        Some(index) => file_path[index..].to_ascii_lowercase(),
        None => file_path
            .chars()
            .next_back()
            .map(|ch| ch.to_string().to_ascii_lowercase())
            .unwrap_or_default(),
    };
    BINARY_EXTENSIONS.contains(&extension.as_str())
}

/// `isBinaryContent` (`src/constants/files.ts:131-156`): a NUL byte or more
/// than 10 % non-printable bytes in the first 8 KiB.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_binary_content(buffer: &[u8]) -> bool {
    let check_size = buffer.len().min(BINARY_CHECK_SIZE);
    let mut non_printable = 0usize;
    for &byte in &buffer[..check_size] {
        if byte == 0 {
            return true;
        }
        if byte < 32 && !matches!(byte, b'\t' | b'\n' | b'\r') {
            non_printable += 1;
        }
    }
    check_size > 0 && (non_printable as f64) / (check_size as f64) > 0.1
}

#[cfg(test)]
mod git_metadata_read_bounds_tests {
    use super::{MAX_GIT_POINTER_BYTES, read_git_text_bounded};
    use std::fs;

    #[test]
    fn accepts_exact_pointer_limit_and_rejects_one_byte_over() {
        let directory = tempfile::tempdir().expect("git metadata directory");
        let path = directory.path().join("HEAD");
        fs::write(&path, vec![b'a'; MAX_GIT_POINTER_BYTES as usize]).expect("write exact metadata");
        assert_eq!(
            read_git_text_bounded(&path, MAX_GIT_POINTER_BYTES)
                .unwrap()
                .len(),
            MAX_GIT_POINTER_BYTES as usize
        );
        fs::write(&path, vec![b'a'; MAX_GIT_POINTER_BYTES as usize + 1])
            .expect("write oversized metadata");
        assert!(read_git_text_bounded(&path, MAX_GIT_POINTER_BYTES).is_none());
    }

    #[test]
    fn missing_and_non_regular_metadata_are_ignored() {
        let directory = tempfile::tempdir().expect("git metadata directory");
        assert!(
            read_git_text_bounded(&directory.path().join("missing"), MAX_GIT_POINTER_BYTES)
                .is_none()
        );
        assert!(read_git_text_bounded(directory.path(), MAX_GIT_POINTER_BYTES).is_none());
    }
}
