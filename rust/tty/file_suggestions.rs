//! The `@`-file completion candidate list.
//!
//! ## What this is, and what it deliberately is not
//!
//! Legacy's `src/hooks/fileSuggestions.ts` is a fuzzy-matching subsystem: it
//! shells out to `git ls-files`, feeds the result into a native `nucleo`
//! index, keeps untracked files merged in on a 5 s background refresh, and
//! ranks matches with nucleo's scoring. `unifiedSuggestions.ts` then interleaves
//! file hits with MCP resources and agent names, each scored separately with
//! `fuse.js`.
//!
//! The TUI builds a bounded path index off the input thread on the first `@`
//! query. It keeps the last index available while refreshing and filters the
//! current token by whole-path prefix, then substring, in alphabetical order.
//! There is no fuzzy relevance score or `.gitignore` parsing. The reasons to stop there:
//!
//! * `nucleo` is a new dependency, and adding one to this tree is a decision
//!   that belongs to the whole project, not to a TUI gap lane;
//! * a hand-ported fuzzy scorer is a large, hard-to-verify lump whose failure
//!   mode is "the right file is ranked fifth", which no byte-capture test can
//!   pin without also re-implementing the oracle.
//!
//! The gap this leaves is stated rather than hidden: results are correct set-
//! wise for prefix and substring queries, and the ORDER inside a bucket is
//! alphabetical rather than by relevance. `NOTES.md` records it alongside the
//! other scopings this lane chose.
//!
//! ## Why a walk and not `git ls-files`
//!
//! Completion also works outside a repository. [`MAX_VISITED`] bounds each
//! project walk, and [`LiveFileIndex`] shares it across successive queries.

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// `MAX_SUGGESTIONS` (`fileSuggestions.ts:617`). Legacy caps the *displayed*
/// file hits at fifteen; `unifiedSuggestions.ts` caps the merged list at the
/// same number. Kept as one constant here because this module produces the
/// final list.
pub const MAX_SUGGESTIONS: usize = 15;

/// How deep the walk goes below the project root. Deep enough for
/// `src/components/PromptInput/`, shallow enough that a vendored tree cannot
/// dominate the budget.
const MAX_DEPTH: usize = 8;

/// Maximum number of directory entries examined per project scan.
const MAX_VISITED: usize = 20_000;

/// Directories never descended into. Legacy gets this from `.gitignore` and
/// from `git ls-files`; a tree with no ignore parsing needs a fixed list, and
/// it is stated plainly so the divergence is visible: a project that
/// deliberately tracks files under one of these names will not see them.
const SKIPPED_DIRECTORIES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
    "dist",
    "build",
];

/// One candidate, as the walk sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileCandidate {
    /// Path relative to the walk root, with `/` separators, matching what
    /// legacy's `displayText` holds (`createFileSuggestionItem`).
    pub path: String,
    /// Whether it is a directory. Legacy appends a separator so the user knows
    /// Tab continues the path; the footer marks it in [`crate::tty`].
    pub directory: bool,
}

/// Candidate file and directory paths under `root`, best-first, at most
/// `limit`.
///
/// `query` is the text after the `@`. An empty query lists indexed project
/// paths alphabetically. A non-empty query matches anywhere in the relative
/// path: both `src/tt` and `tty` find `src/tty.rs`.
///
/// Ordering is two buckets and then lexicographic:
/// 1. paths whose full relative path starts with the query (case-insensitive);
/// 2. paths containing the query anywhere.
///
/// A case-sensitive prefix outranks a case-insensitive one inside bucket 1, so
/// `src/T` prefers `src/Tty…` over `src/thing…`; that is the whole of the
/// "ranking" here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn candidates(root: &Path, query: &str, limit: usize) -> Vec<FileCandidate> {
    FileIndex::scan(root, &[]).query(query, limit)
}

/// [`candidates`] plus the Markdown files legacy adds from the Claude config
/// directories (`getClaudeConfigFiles`, `fileSuggestions.ts:445-455`, merged at
/// `:535-543`).
///
/// The config files keep their absolute paths because that is legacy's
/// `displayText` (`createFileSuggestionItem`, `:615-622`); project hits keep
/// their paths relative to `root`. `\` is displayed as `/` like every other
/// candidate. The config list is merged only for a non-empty query: legacy's
/// empty-query branch lists the root's own entries (`:736-740`) and never
/// consults the index, so a config file must not appear there.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn candidates_with_config_files(
    root: &Path,
    query: &str,
    limit: usize,
    config_files: &[PathBuf],
) -> Vec<FileCandidate> {
    FileIndex::scan(root, config_files).query(query, limit)
}

const INDEX_TTL: Duration = Duration::from_secs(5);

type IndexDelivery = mpsc::Receiver<(Instant, FileIndex)>;

pub(super) struct LiveFileIndex {
    scan: Arc<dyn Fn() -> FileIndex + Send + Sync>,
    cached: Option<FileIndex>,
    delivery: Option<IndexDelivery>,
    refresh_after: Option<Instant>,
}

impl LiveFileIndex {
    pub(super) fn new(scan: impl Fn() -> FileIndex + Send + Sync + 'static) -> Self {
        Self {
            scan: Arc::new(scan),
            cached: None,
            delivery: None,
            refresh_after: None,
        }
    }

    pub(super) fn is_building(&self) -> bool {
        self.delivery.is_some()
    }

    pub(super) fn query(&mut self, needle: &str) -> Vec<FileCandidate> {
        let now = Instant::now();
        if let Some(rx) = &self.delivery {
            match rx.try_recv() {
                Ok((built, index)) => {
                    self.cached = Some(index);
                    self.refresh_after = Some(built + INDEX_TTL);
                    self.delivery = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.refresh_after = Some(now + INDEX_TTL);
                    self.delivery = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.delivery.is_none() && self.refresh_after.is_none_or(|at| at <= now) {
            let scan = Arc::clone(&self.scan);
            let (tx, rx) = mpsc::channel();
            self.refresh_after = Some(now + INDEX_TTL);
            // The worker owns no UI or terminal handles. Dropping the receiver on exit
            // lets the bounded scan finish without delaying terminal restoration.
            if std::thread::Builder::new()
                .name("file-suggestion-index".into())
                .spawn(move || {
                    let index = scan();
                    let _ = tx.send((Instant::now(), index));
                })
                .is_ok()
            {
                self.delivery = Some(rx);
            }
        }
        self.cached
            .as_ref()
            .map_or_else(Vec::new, |index| index.query(needle, MAX_SUGGESTIONS))
    }
}

pub(super) struct FileIndex {
    // Sorted once: filtering preserves alphabetical order inside each match bucket.
    entries: Vec<(FileCandidate, String, bool)>,
}

impl FileIndex {
    pub(super) fn scan(root: &Path, config_files: &[PathBuf]) -> Self {
        let mut project = Vec::new();
        let mut visited = 0;
        walk(root, "", 0, &mut visited, &mut project);
        Self::from_project(project, config_files)
    }

    fn from_project(project: Vec<FileCandidate>, config_files: &[PathBuf]) -> Self {
        let mut entries: Vec<_> = project.into_iter().map(|file| (file, false)).collect();
        entries.extend(config_files.iter().map(|path| {
            (
                FileCandidate {
                    path: path.to_string_lossy().replace('\\', "/"),
                    directory: false,
                },
                true,
            )
        }));
        entries.sort_unstable_by(|(a, ac), (b, bc)| a.path.cmp(&b.path).then(ac.cmp(bc)));
        entries.dedup_by(|a, b| a.0.path == b.0.path);
        Self {
            entries: entries
                .into_iter()
                .map(|(file, config)| {
                    let folded = file.path.to_lowercase();
                    (file, folded, config)
                })
                .collect(),
        }
    }

    pub(super) fn query(&self, query: &str, limit: usize) -> Vec<FileCandidate> {
        if limit == 0 {
            return Vec::new();
        }
        let needle = query.to_lowercase();
        let mut buckets = [Vec::new(), Vec::new(), Vec::new()];
        for (file, folded, config) in &self.entries {
            if query.is_empty() && *config {
                continue;
            }
            let bucket = if file.path.starts_with(query) {
                0
            } else if folded.starts_with(&needle) {
                1
            } else if folded.contains(&needle) {
                2
            } else {
                continue;
            };
            if buckets[bucket].len() < limit {
                buckets[bucket].push(file);
            }
            if buckets[0].len() == limit {
                break;
            }
        }
        buckets.into_iter().flatten().take(limit).cloned().collect()
    }
}

/// [`candidates_with_config_files`] with the config files resolved by the
/// shared root walk ([`crate::markdown_config::config_markdown_files`]) — the
/// consumer of `CLAUDE_CONFIG_DIRECTORIES` legacy wires in
/// `fileSuggestions.ts:445-455`.
///
/// Synchronous lookup for callers without a live index. The TUI worker uses
/// the same config-root resolver and caches the resulting project and config paths.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn candidates_with_config_roots(
    root: &Path,
    query: &str,
    limit: usize,
    inputs: &crate::markdown_config::MarkdownRootInputs<'_>,
) -> Vec<FileCandidate> {
    let config_files = crate::markdown_config::config_markdown_files(inputs);
    candidates_with_config_files(root, query, limit, &config_files)
}




 

/// Depth-first walk, collecting relative paths.
///
/// Directories are emitted too: legacy's `getPathCompletions` offers them so a
/// user can walk into one, and the `@` token is defined over a path, not a
/// leaf.
fn walk(
    root: &Path,
    prefix: &str,
    depth: usize,
    visited: &mut usize,
    out: &mut Vec<FileCandidate>,
) {
    if depth > MAX_DEPTH || *visited >= MAX_VISITED {
        return;
    }
    let directory = if prefix.is_empty() {
        root.to_path_buf()
    } else {
        root.join(prefix)
    };
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return;
    };
    let mut children: Vec<(String, bool)> = Vec::new();
    for entry in entries.flatten() {
        if *visited >= MAX_VISITED {
            break;
        }
        *visited += 1;
        let name = entry.file_name().to_string_lossy().into_owned();
        // Hidden entries are skipped wholesale — legacy's index inherits the
        // same behaviour from `git ls-files` for anything git ignores, and a
        // dotfile is never what an `@` reference is reaching for.
        if name.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if is_dir && SKIPPED_DIRECTORIES.contains(&name.as_str()) {
            continue;
        }
        children.push((name, is_dir));
    }
    children.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, is_dir) in children {
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        out.push(FileCandidate {
            path: relative.clone(),
            directory: is_dir,
        });
        if is_dir {
            walk(root, &relative, depth + 1, visited, out);
        }
    }
}







































































































































































































































 
