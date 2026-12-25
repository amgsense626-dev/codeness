//! SDK session listing: a port of `src/utils/listSessionsImpl.ts` (410 L) and
//! the portable worktree probe it calls
//! (`src/utils/getWorktreePathsPortable.ts`, 27 L).
//!
//! `listSessionsImpl` answers the SDK's `listSessions({dir, limit, offset,
//! includeWorktrees})`: every session under one project directory (and,
//! optionally, its git worktrees) or across all projects, newest first and
//! paged. It is deliberately metadata-only — a stat pass plus one 64 KiB
//! head/tail read per surviving candidate, never a full transcript parse — so
//! `limit: 20` over a directory holding a thousand sessions costs a thousand
//! stats and about twenty content reads.
//!
//! The field-level half of that already lives in [`crate::session_jsonl`]:
//! the bounded window ([`read_session_lite`]), the JSON string scans, the
//! first-prompt extractor, the first-line sidechain probe, the type-scoped tag
//! scan and the ISO timestamp parse. This module adds the part those
//! primitives do not cover: candidate discovery, the sort/limit walk with its
//! post-filter dedupe, the project/worktree directory expansion, and the
//! [`SessionInfo`] projection.
//!
//! What the legacy file does that is easy to get wrong, and is preserved here:
//!
//! * `limit: 0` and `offset: 0` mean "no limit": neither is a paging request,
//!   so the whole candidate set is read and sorted by its real mtimes
//!   (`read_all_and_sort`) instead of taking the stat-then-page path.
//! * `offset` alone still forces the stat pass: the walk has to skip rows
//!   before reading past them.
//! * Filtering happens *after* reading, not during discovery: a sidechain
//!   transcript or a metadata-only file costs a read and then drops out, and
//!   dedupe runs on survivors so the newest readable copy of a session id
//!   wins (`apply_sort_and_limit`'s `seen` set).
//! * The worktree scan never matches a project directory by raw prefix for a
//!   short path: `/root/project` must not pick up `/root/project-foo`.
//!
//! Two Rust-side additions, both documented at their definitions: [`SessionInfo`]
//! carries the transcript path its row came from (the SDK shape omits it, but
//! `/resume` restores by importing that file), and the home directory is a
//! parameter of [`list_sessions_in_home`] so tests (and callers that already
//! resolved it) do not have to mutate the process environment.

use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::session::{
    MAX_SANITIZED_PATH_LENGTH, find_legacy_project_dir, legacy_config_home, legacy_projects_dir,
    sanitize_path,
};
use crate::session_jsonl::{
    LiteSessionFile, extract_first_prompt_from_head, extract_json_string_field,
    extract_last_json_string_field, extract_session_tag, head_is_sidechain, is_legacy_uuid,
    parse_iso_timestamp_ms, read_session_lite, stat_millis,
};

/// Legacy `SessionInfo` (`src/utils/listSessionsImpl.ts:33-45`), plus the
/// transcript the row was read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    /// Legacy `customTitle` for a user title, else the tail's `lastPrompt` or
    /// `summary`, else the first prompt. A session with no title, summary or
    /// prompt at all is filtered out in [`parse_session_info_from_lite`], so
    /// this is never empty.
    pub summary: String,
    /// Epoch milliseconds.
    pub last_modified: u64,
    pub file_size: u64,
    pub custom_title: Option<String>,
    pub first_prompt: Option<String>,
    pub git_branch: Option<String>,
    /// The transcript's own `cwd` field, else the project path the candidate
    /// was discovered under (legacy `projectPath`).
    pub cwd: Option<String>,
    pub tag: Option<String>,
    /// Epoch ms from the first entry's ISO timestamp. `None` when the head
    /// carries no parseable timestamp.
    pub created_at: Option<u64>,
    /// Rust-side addition, not part of legacy's SDK type: the `.jsonl` this
    /// row came from. Legacy's CLI resolves the transcript again from the
    /// session id (`resolveSessionFilePath`); the Rust `/resume` path imports
    /// the file directly, and a worktree row is only reachable through the
    /// exact path the walker found.
    pub file_path: PathBuf,
}

/// Legacy `ListSessionsOptions` (`src/utils/listSessionsImpl.ts:47-66`).
#[derive(Clone, Debug, Default)]
pub struct ListSessionsOptions {
    /// Project directory to list. `None` lists every project directory.
    pub dir: Option<PathBuf>,
    /// Maximum number of sessions to return. `Some(0)` means "no limit",
    /// matching legacy's `limit && limit > 0` test.
    pub limit: Option<usize>,
    /// Sessions to skip from the start of the sorted set. `None` is legacy's
    /// `offset ?? 0`.
    pub offset: Option<usize>,
    /// Include the sessions of every git worktree of `dir`. `None` is
    /// legacy's `includeWorktrees ?? true`.
    pub include_worktrees: Option<bool>,
}

/// One discovered transcript before its metadata is read.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub session_id: String,
    pub file_path: PathBuf,
    /// Epoch milliseconds from the stat pass, or 0 when the caller asked for
    /// no stat (`listCandidates(..., doStat: false)`); [`read_candidate`] then
    /// keeps the mtime read with the file window.
    pub mtime: u64,
    /// Project path used as the `cwd` fallback when the file has no `cwd`.
    pub project_path: Option<String>,
}

/// `getWorktreePathsPortable`'s `execFile` timeout
/// (`src/utils/getWorktreePathsPortable.ts:16`).
const WORKTREE_GIT_TIMEOUT: Duration = Duration::from_millis(5000);

/// Node's execFile default maxBuffer for the legacy worktree probe.
const WORKTREE_GIT_MAX_BYTES: u64 = 1024 * 1024;

/// Legacy `listSessionsImpl(options)` (`src/utils/listSessionsImpl.ts:439-454`).
///
/// The config home (`~/.codeness`, or `CLAUDE_CONFIG_DIR`) is resolved here, as
/// legacy's `getProjectsDir()` does. A home that cannot be resolved is the one
/// error legacy's promise rejects with (`getClaudeConfigHomeDir` throws); every
/// per-directory failure below is one of legacy's `catch` arms and yields an
/// empty list instead.
pub fn list_sessions_impl(options: &ListSessionsOptions) -> Result<Vec<SessionInfo>> {
    Ok(list_sessions_in_home(&legacy_config_home()?, options))
}

/// [`list_sessions_impl`] with the config home supplied by the caller.
///
/// `config_home` is the directory legacy calls the Claude config home — the
/// parent of `projects/`. It is a parameter so a caller that already resolved
/// it (the `/resume` picker, which has a data home) and a test driving a
/// temporary tree do not have to read or mutate `CLAUDE_CONFIG_DIR`.
pub fn list_sessions_in_home(
    config_home: &Path,
    options: &ListSessionsOptions,
) -> Vec<SessionInfo> {
    let offset = options.offset.unwrap_or(0);
    // Legacy `:444-446`: only stat when the sorted order is needed before
    // every candidate is read. `limit: 0` is "no limit", so it does not.
    let do_stat = options.limit.is_some_and(|limit| limit > 0) || offset > 0;

    let candidates = match &options.dir {
        Some(dir) => gather_project_candidates(
            config_home,
            dir,
            options.include_worktrees.unwrap_or(true),
            do_stat,
        ),
        None => gather_all_candidates(config_home, do_stat),
    };

    if !do_stat {
        return read_all_and_sort(candidates);
    }
    apply_sort_and_limit(candidates, options.limit, offset, read_candidate)
}

// ---------------------------------------------------------------------------
// Field extraction — legacy `parseSessionInfoFromLite`
// ---------------------------------------------------------------------------

/// Legacy `parseSessionInfoFromLite` (`src/utils/listSessionsImpl.ts:79-149`).
///
/// Returns `None` for a sidechain transcript or for a metadata-only file with
/// no extractable summary, which is what removes both from the SDK listing.
///
/// The precedence is listSessionsImpl's own, not `readLiteMetadata`'s, so this
/// function deliberately does not build on
/// [`lite_metadata_from_window`](crate::session_jsonl::lite_metadata_from_window):
/// the title chain here is a `||` chain (an empty `customTitle` falls through
/// to the AI title), `firstPrompt` is the head scan alone, and `summary` folds
/// the tail's `lastPrompt`/`summary` in front of it.
///
/// `file_path` is the Rust-side fourth argument (legacy's third positional
/// argument is `projectPath`); it is stored as [`SessionInfo::file_path`].
pub fn parse_session_info_from_lite(
    session_id: &str,
    file_path: &Path,
    lite: &LiteSessionFile,
    project_path: Option<&str>,
) -> Option<SessionInfo> {
    // `:86-94`: only the first line decides sidechain status.
    if head_is_sidechain(&lite.head) {
        return None;
    }
    let custom_title = [
        extract_last_json_string_field(&lite.tail, "customTitle"),
        extract_last_json_string_field(&lite.head, "customTitle"),
        extract_last_json_string_field(&lite.tail, "aiTitle"),
        extract_last_json_string_field(&lite.head, "aiTitle"),
    ]
    .into_iter()
    .flatten()
    .find(|value| !value.is_empty());
    // The portable `extractFirstPromptFromHead` has no built-in-command set:
    // every `<command-name>` match is remembered as a fallback and never
    // expanded with its arguments. Treating every command name as built-in is
    // exactly that behaviour in the shared extractor, whose other rules (bash
    // input, meta/tool-result skips, 200-character cut) are the same.
    let first_prompt = truthy(Some(extract_first_prompt_from_head(
        &lite.head,
        &|_: &str| true,
    )));
    // `:106-111`: the first entry's ISO timestamp, `Date.parse`d.
    let created_at = extract_json_string_field(&lite.head, "timestamp")
        .and_then(|value| parse_iso_timestamp_ms(&value));
    // `:115-119`: title, then what the user was last doing, then the fallback.
    let summary = custom_title
        .clone()
        .or_else(|| truthy(extract_last_json_string_field(&lite.tail, "lastPrompt")))
        .or_else(|| truthy(extract_last_json_string_field(&lite.tail, "summary")))
        .or_else(|| first_prompt.clone())?;
    let git_branch = truthy(extract_last_json_string_field(&lite.tail, "gitBranch"))
        .or_else(|| truthy(extract_json_string_field(&lite.head, "gitBranch")));
    let cwd = truthy(extract_json_string_field(&lite.head, "cwd"))
        .or_else(|| project_path.map(ToOwned::to_owned));
    Some(SessionInfo {
        session_id: session_id.to_owned(),
        summary,
        last_modified: lite.mtime,
        file_size: lite.size,
        custom_title,
        first_prompt,
        git_branch,
        cwd,
        // `:132-135`: only a `{"type":"tag"` line counts, so a `tag` key in a
        // tool input cannot win over the session's own tag.
        tag: extract_session_tag(&lite.tail),
        created_at,
        file_path: file_path.to_path_buf(),
    })
}

/// JS truthiness for a scanned string: `""` is falsy, so legacy's `||` chain
/// moves on to the next source.
fn truthy(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

// ---------------------------------------------------------------------------
// Candidate discovery — stat-only pass
// ---------------------------------------------------------------------------

/// Legacy `listCandidates` (`src/utils/listSessionsImpl.ts:169-198`): the
/// `<uuid>.jsonl` files of one project directory, optionally stat'ed.
///
/// A missing or unreadable directory is legacy's `catch` arm and yields an
/// empty list. The UUID check is `validateUuid` on the stem, so a hand-named
/// transcript in a project directory is never a resume candidate here.
/// `doStat: false` leaves `mtime` at 0; the caller must sort and dedupe after
/// reading the file contents instead.
pub fn list_candidates(
    project_dir: &Path,
    do_stat: bool,
    project_path: Option<&str>,
) -> Vec<Candidate> {
    let Ok(entries) = fs::read_dir(project_dir) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(stem) = file_name
            .to_str()
            .and_then(|name| name.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if !is_legacy_uuid(stem) || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let file_path = entry.path();
        let mtime = if do_stat {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            stat_millis(metadata.modified()).unwrap_or(0)
        } else {
            0
        };
        candidates.push(Candidate {
            session_id: stem.to_owned(),
            file_path,
            mtime,
            project_path: project_path.map(ToOwned::to_owned),
        });
    }
    candidates
}

/// Legacy `readCandidate` (`src/utils/listSessionsImpl.ts:204-216`).
fn read_candidate(candidate: &Candidate) -> Option<SessionInfo> {
    let lite = read_session_lite(&candidate.file_path)?;
    let mut info = parse_session_info_from_lite(
        &candidate.session_id,
        &candidate.file_path,
        &lite,
        candidate.project_path.as_deref(),
    )?;
    // The stat-pass mtime is the sort key; with `doStat: false` it is a 0
    // placeholder and the window's own mtime stands.
    if candidate.mtime > 0 {
        info.last_modified = candidate.mtime;
    }
    Some(info)
}

// ---------------------------------------------------------------------------
// Sort + limit
// ---------------------------------------------------------------------------

/// Legacy `compareDesc` (`src/utils/listSessionsImpl.ts:230-233`):
/// `lastModified` descending, then session id descending, so an mtime tie has
/// a deterministic order across runs and filesystems.
fn compare_desc(left: &Candidate, right: &Candidate) -> std::cmp::Ordering {
    right
        .mtime
        .cmp(&left.mtime)
        .then_with(|| right.session_id.cmp(&left.session_id))
        .then_with(|| {
            normalized_path_key(&right.file_path).cmp(&normalized_path_key(&left.file_path))
        })
}

/// Legacy `applySortAndLimit` (`src/utils/listSessionsImpl.ts:235-271`).
///
/// Stop synchronous reads as soon as a page is full. Only a readable copy
/// claims an id, including when it falls within the skipped prefix.
fn apply_sort_and_limit(
    mut candidates: Vec<Candidate>,
    limit: Option<usize>,
    offset: usize,
    mut read: impl FnMut(&Candidate) -> Option<SessionInfo>,
) -> Vec<SessionInfo> {
    candidates.sort_by(compare_desc);

    // `limit: 0` means "no limit" (legacy `:244`).
    let want = limit.filter(|limit| *limit > 0).unwrap_or(usize::MAX);
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter_map(|candidate| {
            if seen.contains(&candidate.session_id) {
                return None;
            }
            let info = read(&candidate)?;
            seen.insert(candidate.session_id);
            Some(info)
        })
        .skip(offset)
        .take(want)
        .collect()
}

/// Legacy `readAllAndSort` (`src/utils/listSessionsImpl.ts:278-299`): the
/// no-paging path. Every candidate is read, deduped by session id on the real
/// mtimes from the file window, then sorted newest first.
fn read_all_and_sort(candidates: impl IntoIterator<Item = Candidate>) -> Vec<SessionInfo> {
    let mut sessions: Vec<SessionInfo> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for candidate in candidates {
        let Some(info) = read_candidate(&candidate) else {
            continue;
        };
        match by_id.entry(candidate.session_id) {
            Entry::Occupied(existing) => {
                let current = &mut sessions[*existing.get()];
                let better = info.last_modified > current.last_modified
                    || (info.last_modified == current.last_modified
                        && normalized_path_key(&info.file_path)
                            > normalized_path_key(&current.file_path));
                if better {
                    *current = info;
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(sessions.len());
                sessions.push(info);
            }
        }
    }
    // IDs are unique at this point, so there can be no ties to stabilize.
    sessions.sort_unstable_by(|left, right| {
        right
            .last_modified
            .cmp(&left.last_modified)
            .then_with(|| right.session_id.cmp(&left.session_id))
    });
    sessions
}

// ---------------------------------------------------------------------------
// Project directory enumeration (single project vs all projects)
// ---------------------------------------------------------------------------

/// Legacy `canonicalizePath` (`src/utils/sessionStoragePortable.ts:339-345`):
/// realpath plus NFC, falling back to NFC alone when realpath fails (the
/// directory does not exist yet).
///
/// The Windows verbatim prefix `fs::canonicalize` returns is stripped: Node's
/// `realpath` reports the normal spelling and every worktree comparison
/// downstream is `sanitizePath(...) == directory name` string equality against
/// the names on disk.
pub fn canonicalize_path(dir: &Path) -> PathBuf {
    match fs::canonicalize(dir) {
        Ok(resolved) => crate::config::normalize_path_nfc(&plain_path(&resolved)),
        Err(_) => crate::config::normalize_path_nfc(dir),
    }
}

/// Stable, case-normalized key for deterministic same-mtime tie-breaks.
fn normalized_path_key(path: &Path) -> String {
    let text = crate::config::normalize_path_nfc(path)
        .to_string_lossy()
        .into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

/// Drop the `\\?\` / `\\?\UNC\server\share` verbatim form Node never produces.
fn plain_path(path: &Path) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Legacy `getWorktreePathsPortable(cwd)`
/// (`src/utils/getWorktreePathsPortable.ts:12-27`): the `worktree` lines of
/// `git worktree list --porcelain`, prefix-stripped and NFC-normalized.
///
/// Every failure collapses to `[]` — a spawn failure, a non-zero exit (the
/// promisified `execFile` rejects), the 5 s timeout, and empty stdout. Git
/// always lists the main worktree, so a result of length <= 1 means "no linked
/// worktrees" to the caller.
pub fn get_worktree_paths_portable(cwd: &Path) -> Vec<PathBuf> {
    let Some(stdout) = git_stdout_with_timeout(
        cwd,
        &["worktree", "list", "--porcelain"],
        WORKTREE_GIT_TIMEOUT,
    ) else {
        return Vec::new();
    };
    parse_worktree_listing(&stdout)
}

/// The parsing half of `getWorktreePathsPortable`, split out so the line rule
/// is testable without a repository. `split('\n')` (not `lines()`) keeps
/// legacy's exact behaviour for a CRLF listing.
fn parse_worktree_listing(stdout: &str) -> Vec<PathBuf> {
    stdout
        .split('\n')
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(|path| crate::config::normalize_path_nfc(Path::new(path)))
        .collect()
}

/// Reject the entire listing on a read error or overflow. A partial final
/// worktree path could otherwise select a different project.
fn read_worktree_output(pipe: impl Read) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let count = pipe
        .take(WORKTREE_GIT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (count as u64 <= WORKTREE_GIT_MAX_BYTES).then_some(bytes)
}

/// Run `git <args>` in `cwd` and return stdout when it exits successfully
/// inside `timeout`.
///
/// The pipe is drained on a helper thread so a large worktree listing cannot
/// fill the pipe buffer and deadlock the child that this thread is waiting on.
/// On timeout the child is killed and reaped. `stderr` is
/// discarded because legacy ignores it (`getWorktreePathsPortable` only reads
/// `stdout`).
fn git_stdout_with_timeout(cwd: &Path, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let pipe = child.stdout.take()?;
    let (sender, receiver) = mpsc::channel();
    let reader = std::thread::Builder::new().spawn(move || {
        let _ = sender.send(read_worktree_output(pipe));
    });
    if reader.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    // A grandchild can keep the inherited stdout pipe open after `git` exits.
    // Waiting on `read_to_end` would then hang `list_sessions` indefinitely, so
    // the drain thread reports through a channel and is abandoned on timeout.
    // Killing the direct child above is best-effort; the caller still returns.
    let remaining = deadline.saturating_duration_since(Instant::now());
    let bytes = receiver.recv_timeout(remaining).ok()??;
    if !status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Legacy `gatherProjectCandidates` (`src/utils/listSessionsImpl.ts:309-401`)
/// without the worktree probe, which [`gather_project_candidates`] supplies.
fn gather_project_candidates_in(
    config_home: &Path,
    canonical_dir: &Path,
    worktree_paths: &[PathBuf],
    do_stat: bool,
) -> Vec<Candidate> {
    let project_path = canonical_dir.to_string_lossy().into_owned();
    // `:328-332`: no linked worktrees — just this project's directory.
    if worktree_paths.len() <= 1 {
        let Some(project_dir) = find_project_dir(config_home, canonical_dir) else {
            return Vec::new();
        };
        return list_candidates(&project_dir, do_stat, Some(&project_path));
    }

    let projects_dir = legacy_projects_dir(config_home);
    let case_insensitive = cfg!(windows);

    // `:340-347`: longest sanitized prefix first, so a nested worktree wins
    // over the repository root it lives in.
    let mut indexed: Vec<(PathBuf, String)> = worktree_paths
        .iter()
        .map(|path| {
            let sanitized = sanitize_path(&path.to_string_lossy());
            let prefix = if case_insensitive {
                sanitized.to_lowercase()
            } else {
                sanitized
            };
            (path.clone(), prefix)
        })
        .collect();
    indexed.sort_by(|left, right| right.1.len().cmp(&left.1.len()));

    let Ok(dirents) = fs::read_dir(&projects_dir) else {
        // `:350-357`: a projects directory that cannot be read falls back to
        // the single project dir.
        let Some(project_dir) = find_project_dir(config_home, canonical_dir) else {
            return Vec::new();
        };
        return list_candidates(&project_dir, do_stat, Some(&project_path));
    };

    let mut all: Vec<Candidate> = Vec::new();
    let mut seen_dirs: HashSet<String> = HashSet::new();

    // `:361-371`: always include the user's actual directory, which may be a
    // subdirectory of a worktree root and therefore match no prefix.
    if let Some(project_dir) = find_project_dir(config_home, canonical_dir) {
        let dir_base = project_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        seen_dirs.insert(if case_insensitive {
            dir_base.to_lowercase()
        } else {
            dir_base
        });
        all.extend(list_candidates(&project_dir, do_stat, Some(&project_path)));
    }

    for entry in dirents.flatten() {
        // `dirent.isDirectory()` does not follow a symlink; neither does
        // `DirEntry::file_type()`.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let raw_name = entry.file_name().to_string_lossy().into_owned();
        let dir_name = if case_insensitive {
            raw_name.to_lowercase()
        } else {
            raw_name
        };
        if seen_dirs.contains(&dir_name) {
            continue;
        }
        for (worktree_path, prefix) in &indexed {
            // `:378-385`: exact match for a short path (so `/root/project`
            // cannot match `/root/project-foo`); the `startsWith` arm exists
            // for a truncated name, where the hash suffix may differ between
            // Bun and Node.
            let is_match = dir_name == *prefix
                || (prefix.len() >= MAX_SANITIZED_PATH_LENGTH
                    && dir_name.starts_with(&format!("{prefix}-")));
            if is_match {
                seen_dirs.insert(dir_name.clone());
                let worktree_text = worktree_path.to_string_lossy().into_owned();
                all.extend(list_candidates(
                    &entry.path(),
                    do_stat,
                    Some(&worktree_text),
                ));
                break;
            }
        }
    }

    all
}

/// Legacy `gatherProjectCandidates`: canonicalize `dir`, probe its worktrees,
/// then scan every project directory those worktrees map to.
fn gather_project_candidates(
    config_home: &Path,
    dir: &Path,
    include_worktrees: bool,
    do_stat: bool,
) -> Vec<Candidate> {
    let canonical_dir = canonicalize_path(dir);
    let worktree_paths = if include_worktrees {
        get_worktree_paths_portable(&canonical_dir)
    } else {
        Vec::new()
    };
    gather_project_candidates_in(config_home, &canonical_dir, &worktree_paths, do_stat)
}

/// Legacy `findProjectDir` (`src/utils/sessionStoragePortable.ts:354-380`):
/// the exact sanitized project directory, else the long-path prefix scan that
/// tolerates the Bun-vs-Node hash mismatch. `None` when neither matches.
pub(crate) fn find_project_dir(config_home: &Path, dir: &Path) -> Option<PathBuf> {
    find_legacy_project_dir(config_home, dir)
}

/// Legacy `gatherAllCandidates` (`src/utils/listSessionsImpl.ts:406-423`):
/// every `*.jsonl` candidate under every project directory.
///
/// `projectPath` is undefined on this arm (legacy passes none), so a file
/// without its own `cwd` field has no `cwd` fallback.
fn gather_all_candidates(config_home: &Path, do_stat: bool) -> Vec<Candidate> {
    let projects_dir = legacy_projects_dir(config_home);
    let Ok(dirents) = fs::read_dir(&projects_dir) else {
        return Vec::new();
    };
    let mut all = Vec::new();
    for entry in dirents.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        all.extend(list_candidates(&entry.path(), do_stat, None));
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_session(home: &Path, project: &str, n: usize, body: &str) -> PathBuf {
        let dir = legacy_projects_dir(home).join(project);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("00000000-0000-4000-8000-{n:012x}.jsonl"));
        fs::write(&path, body).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        path
    }

    #[test]
    fn page_reads_stop_after_the_first_unique_readable_survivors() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        for n in 1..=65 {
            write_session(home, "a", n, r#"{"type":"user","content":"prompt"}"#);
        }
        let winner = write_session(home, "b", 65, r#"{"customTitle":"winner"}"#);
        let broken = write_session(home, "c", 65, "{truncated");
        let sidechain = write_session(home, "a", 64, r#"{"isSidechain":true,"summary":"skip"}"#);
        let full = list_sessions_in_home(home, &ListSessionsOptions::default());
        assert_eq!(full.len(), 64);
        assert_eq!(full[0].file_path, winner);
        let mut reads = Vec::new();
        let page =
            apply_sort_and_limit(gather_all_candidates(home, true), Some(1), 1, |candidate| {
                reads.push(candidate.file_path.clone());
                read_candidate(candidate)
            });
        assert_eq!(page, full[1..2]);
        assert_eq!(
            reads,
            [broken, winner, sidechain, full[1].file_path.clone()]
        );

        let options = ListSessionsOptions {
            limit: Some(0),
            offset: Some(33),
            ..ListSessionsOptions::default()
        };
        assert_eq!(list_sessions_in_home(home, &options), full[33..]);
    }

    #[test]
    fn candidate_discovery_skips_uuid_named_directories_before_reading() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::create_dir(dir.join("00000000-0000-4000-8000-000000000001.jsonl")).unwrap();
        for do_stat in [false, true] {
            assert!(list_candidates(dir, do_stat, None).is_empty());
        }
    }

    #[test]
    fn worktree_output_accepts_the_bound_and_stops_at_the_first_extra_byte() {
        let exact = std::io::repeat(b'x').take(WORKTREE_GIT_MAX_BYTES);
        assert_eq!(
            read_worktree_output(exact).unwrap().len() as u64,
            WORKTREE_GIT_MAX_BYTES
        );
        let mut large = std::io::repeat(b'x').take(WORKTREE_GIT_MAX_BYTES + 2);
        assert!(read_worktree_output(&mut large).is_none());
        assert_eq!(large.limit(), 1);
    }
}
