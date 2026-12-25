//! Workspace roots, path resolution and read-snapshot bookkeeping.
//!
//! Every file-touching tool resolves its path through [`Workspace`] so that
//! symlinks cannot escape the configured roots, and every mutating tool
//! compares the on-disk content against the last snapshot recorded by `Read`
//! before writing.
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

// A single tool executor is already serial, but this process-wide lock also
// prevents two executors from read-check-write racing on the same path.
// Edit and Write also reserve their commit across processes on Windows.
// Weak handles let a long-lived REPL/bridge process forget paths once no tool
// holds their lock, instead of growing one entry per path ever touched.
static PATH_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
static READ_REVISION: AtomicU64 = AtomicU64::new(1);

/// Maximum file size that the Edit/Write paths will decode or compare as a
/// whole. Read has its own much smaller public response limit.
pub(crate) const MAX_EDIT_FILE_BYTES: u64 = 1024 * 1024 * 1024;

/// Prune dead registry entries once the table grows past this size.
const PATH_LOCK_PRUNE_THRESHOLD: usize = 4096;

pub(crate) fn path_lock(path: &Path) -> Result<Arc<Mutex<()>>> {
    // Normalize before taking the registry lock: resolving a short name reads
    // the filesystem, which must not happen while every other path lock waits.
    let key = path_lock_key(path);
    let locks = PATH_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks
        .lock()
        .map_err(|_| anyhow::anyhow!("tool path lock registry is poisoned"))?;
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    if locks.len() > PATH_LOCK_PRUNE_THRESHOLD {
        locks.retain(|_, weak| weak.strong_count() > 0);
    }
    Ok(lock)
}

/// Reserve a resolved Edit/Write destination across cooperating processes.
/// A sibling survives replacement of the destination and works before creation.
/// Hash the normalized leaf so alternate spellings share the reservation and
/// even a maximum-length name leaves room for the suffix. The parent directory
/// supplies the rest of the identity, independent of per-session storage.
#[cfg(windows)]
pub(super) fn reserve_file_commit(path: &Path, tool: &str) -> Result<fs::File> {
    use sha2::{Digest, Sha256};

    let key = path_lock_key(path);
    let leaf = key.file_name().context("file_path must name a file")?;
    let digest = Sha256::digest(leaf.to_string_lossy().as_bytes());
    let sibling = path.with_file_name(format!(".codeness-write-{digest:x}.lock"));
    // CREATE_NEW + DELETE_ON_CLOSE lets Windows release just our file on
    // error or process termination. Never unlink or reclaim a foreign sibling.
    match crate::session::create_owned_lock_file(&sibling) {
        Ok(guard) => Ok(guard),
        Err(error)
            if error.kind() == std::io::ErrorKind::AlreadyExists
                || crate::session::owned_lock_contention(&error) =>
        {
            Err(stale_error(tool))
        }
        Err(error) => Err(error).with_context(|| format!("could not reserve {}", path.display())),
    }
}

/// The registry key for `path`: the same file opened through a different
/// spelling must resolve to the same `Weak` entry, or two tool executors can
/// read-check-write the same file concurrently.
fn path_lock_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        // `canonicalize` resolves 8.3 short names, case differences and
        // symlinked ancestors, but it fails for a file that does not exist yet
        // (the common write-target case). Resolving the parent and re-attaching
        // the leaf covers that case; when even the parent is absent, the
        // lexical normalization below still folds case and trailing dots.
        let resolved = fs::canonicalize(path).ok().or_else(|| {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())?;
            let leaf = path.file_name()?;
            Some(fs::canonicalize(parent).ok()?.join(leaf))
        });
        normalize_windows_key(resolved.as_deref().unwrap_or(path))
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Fold the Windows spellings that name the same file into one key:
/// case-insensitive comparison, per-component trailing dots/spaces, and the
/// `\\?\` verbatim prefix `canonicalize` returns.
#[cfg(windows)]
fn normalize_windows_key(path: &Path) -> PathBuf {
    use std::path::Component;

    // Strip the verbatim prefix so a canonicalized existing path and a plain
    // absolute path for a new file compare equal. UNC verbatim paths become
    // `\\server\share`; drive paths become `C:\...`.
    let mut path = path.to_path_buf();
    let stripped = {
        let text = path.to_string_lossy();
        text.strip_prefix(r"\\?\").and_then(|rest| {
            if let Some(unc) = rest.strip_prefix("UNC\\") {
                Some(PathBuf::from(format!(r"\\{unc}")))
            } else if rest.as_bytes().get(1) == Some(&b':') {
                Some(PathBuf::from(rest))
            } else {
                None
            }
        })
    };
    if let Some(stripped) = stripped {
        path = stripped;
    }

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => normalized.push(component.as_os_str()),
            Component::Normal(part) => {
                let part = part.to_string_lossy();
                let trimmed = part.trim_end_matches(|ch: char| ch == '.' || ch == ' ');
                // A component made only of dots/spaces cannot name a real file;
                // keep it verbatim rather than risk aliasing another path.
                normalized.push(if trimmed.is_empty() {
                    part.as_ref()
                } else {
                    trimmed
                });
            }
        }
    }
    PathBuf::from(normalized.to_string_lossy().to_lowercase())
}

/// `semanticNumber`'s coercion test (`src/utils/semanticNumber.ts`):
/// `/^-?\d+(\.\d+)?$/`. Quoted numbers are the model's common formatting
/// slip; anything else must stay a string and fail the field's own check.
fn is_semantic_number_literal(text: &str) -> bool {
    let body = text.strip_prefix('-').unwrap_or(text);
    let mut parts = body.split('.');
    let (Some(whole), fraction, None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    match fraction {
        None => true,
        Some(fraction) => {
            !fraction.is_empty() && fraction.bytes().all(|byte| byte.is_ascii_digit())
        }
    }
}

#[derive(Clone, Debug)]
struct ReadState {
    content: String,
    partial_view: bool,
    revision: u64,
    /// Legacy's `FileState.timestamp` (`src/utils/fileStateCache.ts:6`): the
    /// file's mtime in ms, `Math.floor`ed (`src/utils/file.ts:67`). `None` when
    /// the seeder recorded no mtime, which only means the entry can never match
    /// the dedup branch's `mtimeMs === existingState.timestamp` test.
    mtime_ms: Option<u64>,
    /// File length at read time, used only for a fast rejection. Equal length
    /// and mtime do not prove content identity; dedup also checks the snapshot.
    file_len: Option<u64>,
    /// Legacy's `FileState.offset`. **`None` is load-bearing**: `Edit`/`Write`/
    /// `Bash`/`NotebookEdit` all store `offset: undefined`
    /// (`FileEditTool.ts:520-525`, `FileWriteTool.ts:332-337`,
    /// `BashTool.tsx:404-409`, `NotebookEditTool.ts:437-441`), and Read's dedup
    /// branch requires `existingState.offset !== undefined`
    /// (`FileReadTool.ts:547-556`) — their entry reflects the POST-write mtime,
    /// so deduping would point the model at pre-edit content.
    offset: Option<usize>,
    /// Legacy's `FileState.limit`, compared exactly alongside `offset`.
    limit: Option<usize>,
}

impl ReadState {
    /// A state recorded without a served range — the shape every
    /// `Edit`/`Write`/`Bash`/`NotebookEdit` seed has in legacy, and so never a
    /// dedup candidate.
    fn unrounded(content: String, partial_view: bool, revision: u64) -> Self {
        ReadState {
            content,
            partial_view,
            revision,
            mtime_ms: None,
            file_len: None,
            offset: None,
            limit: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Workspace {
    root: PathBuf,
    roots: Vec<PathBuf>,
    /// `getOriginalCwd()` (`src/bootstrap/state.ts:500`): the session's project
    /// root. A shell `cd` moves `root`/`roots[0]` through
    /// [`Workspace::update_shell_cwd`], but this stays put so the executor can
    /// return to it and can test a reported directory against the allowed
    /// working directories. [`Workspace::switch_root`] moves it because
    /// legacy's worktree tools call `setOriginalCwd` (`:515`) as they switch.
    original_root: PathBuf,
    /// Whether successful foreground shell calls may move this workspace's
    /// primary root. Main sessions keep this enabled; agent and worker forks
    /// disable it so their private shell state cannot leak back into the
    /// parent executor.
    cwd_updates_enabled: bool,
    /// Original content, not just timestamp: all writes compare the last read snapshot.
    reads: HashMap<PathBuf, ReadState>,
    instruction_read_targets: Vec<PathBuf>,
    /// Legacy's `loadedNestedMemoryPaths` (`Tool.ts:217`): instruction files
    /// already injected as attachments this session.
    loaded_instructions: Vec<PathBuf>,
}

impl Clone for Workspace {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            roots: self.roots.clone(),
            original_root: self.original_root.clone(),
            cwd_updates_enabled: self.cwd_updates_enabled,
            reads: self.reads.clone(),
            // A worker inherits read knowledge, not the parent's pending
            // post-tool notifications. Only its own successful Reads enqueue.
            instruction_read_targets: Vec::new(),
            // What the session has already injected IS durable knowledge, like
            // `reads`: a clone that forgot it would re-inject a rule the parent
            // already put in the conversation.
            loaded_instructions: self.loaded_instructions.clone(),
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Workspace {
    pub fn new(root: &Path, additional: &[PathBuf]) -> Result<Self> {
        let primary = root
            .canonicalize()
            .with_context(|| format!("workspace does not exist: {}", root.display()))?;
        if !primary.is_dir() {
            bail!("workspace is not a directory: {}", primary.display());
        }
        let mut roots = vec![primary.clone()];
        for directory in additional {
            let canonical = directory.canonicalize().with_context(|| {
                format!(
                    "additional workspace does not exist: {}",
                    directory.display()
                )
            })?;
            if !canonical.is_dir() {
                bail!(
                    "additional workspace is not a directory: {}",
                    canonical.display()
                );
            }
            if !roots.iter().any(|existing| existing == &canonical) {
                roots.push(canonical);
            }
        }
        Ok(Self {
            root: primary.clone(),
            roots,
            original_root: primary,
            cwd_updates_enabled: true,
            reads: HashMap::new(),
            instruction_read_targets: Vec::new(),
            loaded_instructions: Vec::new(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Enable or disable shell-driven cwd updates for this executor. Agent
    /// hosts and parallel worker forks call this with `false`; the owning
    /// session leaves it enabled so `cd` persists across Bash calls.
    pub(crate) fn set_cwd_updates_enabled(&mut self, enabled: bool) {
        self.cwd_updates_enabled = enabled;
    }

    /// Adopt the physical directory reported by a successful foreground shell
    /// command. This mirrors `setCwd` in the legacy shell provider while
    /// preserving read snapshots: changing directories does not invalidate
    /// content already read from absolute paths.
    pub(crate) fn update_shell_cwd(&mut self, path: &Path) -> Result<bool> {
        if !self.cwd_updates_enabled {
            return Ok(false);
        }
        let canonical = path
            .canonicalize()
            .with_context(|| format!("shell cwd does not exist: {}", path.display()))?;
        if !canonical.is_dir() {
            bail!("shell cwd is not a directory: {}", canonical.display());
        }
        if canonical == self.root {
            return Ok(false);
        }
        self.root = canonical.clone();
        if self.roots.is_empty() {
            self.roots.push(canonical);
        } else {
            self.roots[0] = canonical;
        }
        Ok(true)
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// `getOriginalCwd()`: where a shell directory outside the project is
    /// reset to, and the first of legacy's `allWorkingDirectories`.
    pub(crate) fn original_root(&self) -> &Path {
        &self.original_root
    }

    /// `allWorkingDirectories(toolPermissionContext)`
    /// (`src/utils/permissions/filesystem.ts:668-674`): the original cwd plus
    /// every `--add-dir` root. Unlike [`Workspace::roots`], this is not moved
    /// by a shell `cd`; only a worktree switch rewrites the original.
    pub(crate) fn allowed_roots(&self) -> Vec<PathBuf> {
        let mut allowed = Vec::new();
        if !self.original_root.as_os_str().is_empty() {
            allowed.push(self.original_root.clone());
        }
        allowed.extend(self.roots.iter().skip(1).cloned());
        allowed
    }

    /// `setCwd(originalCwd)` (`src/utils/Shell.ts:447`): move the primary root
    /// back without touching additional roots or read snapshots. Returns
    /// whether the root actually moved.
    pub(crate) fn reset_shell_cwd(&mut self) -> bool {
        if !self.cwd_updates_enabled || self.original_root.as_os_str().is_empty() {
            return false;
        }
        if self.root == self.original_root {
            return false;
        }
        self.root = self.original_root.clone();
        if self.roots.is_empty() {
            self.roots.push(self.original_root.clone());
        } else {
            self.roots[0] = self.original_root.clone();
        }
        true
    }

    /// Move the primary workspace root, the `EnterWorktree`/`ExitWorktree`
    /// equivalent of legacy's `process.chdir` + `setCwd`.
    ///
    /// Read snapshots are dropped, because they belong to the tree being left
    /// behind: keeping them would let an `Edit` inside a fresh worktree be
    /// validated against content read from the old directory. Additional roots
    /// stay, so `--add-dir` survives a worktree switch the way the legacy
    /// permission context does. The original root moves too, because the
    /// worktree tools call `setOriginalCwd` as they switch
    /// (`src/tools/EnterWorktreeTool/EnterWorktreeTool.ts:96`).
    pub fn switch_root(&mut self, path: &Path) -> Result<()> {
        let canonical = path
            .canonicalize()
            .with_context(|| format!("workspace does not exist: {}", path.display()))?;
        if !canonical.is_dir() {
            bail!("workspace is not a directory: {}", canonical.display());
        }
        self.root = canonical.clone();
        self.original_root = canonical.clone();
        if self.roots.is_empty() {
            self.roots.push(canonical);
        } else {
            self.roots[0] = canonical;
        }
        self.reads.clear();
        self.instruction_read_targets.clear();
        // `loaded_instructions` deliberately survives: it records what this
        // session already put into the conversation, which is not a property of
        // the directory being left behind. Paths are absolute, so the new tree
        // cannot collide with them.
        Ok(())
    }

    pub fn add_root(&mut self, path: &Path) -> Result<()> {
        let canonical = path
            .canonicalize()
            .with_context(|| format!("workspace does not exist: {}", path.display()))?;
        if !canonical.is_dir() {
            bail!("workspace is not a directory: {}", canonical.display());
        }
        if !self.roots.contains(&canonical) {
            self.roots.push(canonical);
        }
        Ok(())
    }

    pub fn contains_path(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| path.starts_with(root))
    }

    /// Revoke an additional directory without removing the active project.
    pub fn remove_additional_root(&mut self, path: &Path) -> Result<()> {
        let canonical = path
            .canonicalize()
            .with_context(|| format!("workspace does not exist: {}", path.display()))?;
        let mut index = 0;
        self.roots.retain(|root| {
            let keep = index == 0 || root != &canonical;
            index += 1;
            keep
        });
        Ok(())
    }

    pub(crate) fn prepare_additional_root_updates(
        &self,
        updates: &[(bool, PathBuf)],
    ) -> Result<Vec<PathBuf>> {
        let mut prepared = Self {
            roots: self.roots.clone(),
            ..Self::default()
        };
        for (add, path) in updates {
            if *add {
                prepared.add_root(path)?;
            } else {
                prepared.remove_additional_root(path)?;
            }
        }
        Ok(prepared.roots.into_iter().skip(1).collect())
    }

    pub(crate) fn replace_additional_roots(&mut self, additional: Vec<PathBuf>) {
        self.roots.truncate(1);
        self.roots.extend(additional);
    }

    /// Accept the drive spelling emitted by Git Bash and Cygwin before
    /// canonicalization and the existing workspace-boundary checks.
    fn resolve_input_path(&self, requested: &str) -> PathBuf {
        let converted = crate::sandbox::normalize_shell_drive_path(requested);
        let path = Path::new(converted.as_ref());
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        }
    }

    /// Resolve a `path` input (search roots) or the workspace root by default.
    pub fn resolve_search(&self, input: &Value) -> Result<PathBuf> {
        let requested = input
            .get("path")
            .map(|value| {
                value
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("path must be a nonempty string")
            })
            .transpose()?
            .unwrap_or(".");
        let path = self.resolve_input_path(requested);
        let canonical = path
            .canonicalize()
            .with_context(|| format!("search path does not exist: {requested}"))?;
        if !self.contains_path(&canonical) {
            bail!("search path is outside the workspace");
        }
        Ok(canonical)
    }

    /// Resolve a `file_path` input, allowing a final target that does not exist
    /// yet as long as it remains inside a workspace root.
    pub fn resolve_file(&self, input: &Value) -> Result<PathBuf> {
        let requested = input
            .get("file_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("tool requires file_path")?;
        let path = self.resolve_input_path(requested);
        // Resolve the parent even for a new file, so symlinks cannot escape the workspace.
        let parent = path
            .parent()
            .context("file_path must have a parent")?
            .canonicalize()
            .with_context(|| format!("parent does not exist: {requested}"))?;
        if !self.contains_path(&parent) {
            bail!("file path is outside the workspace");
        }
        let name = path.file_name().context("file_path must name a file")?;
        let path = parent.join(name);
        let resolved = resolve_path_allowing_missing_target(&path)?;
        if !self.contains_path(&resolved) {
            bail!("file path is outside the workspace");
        }
        Ok(resolved)
    }

    /// Resolve an absolute-or-relative path outside the `file_path` convention
    /// (used by NotebookEdit's `notebook_path`, which legacy treats as absolute).
    pub fn resolve_notebook(&self, requested: &str) -> Result<PathBuf> {
        if requested.is_empty() {
            bail!("tool requires notebook_path");
        }
        let path = self.resolve_input_path(requested);
        let parent = path
            .parent()
            .context("notebook_path must have a parent")?
            .canonicalize()
            .with_context(|| format!("parent does not exist: {requested}"))?;
        if !self.contains_path(&parent) {
            bail!("notebook path is outside the workspace");
        }
        let name = path.file_name().context("notebook_path must name a file")?;
        let path = parent.join(name);
        let resolved = resolve_path_allowing_missing_target(&path)?;
        if !self.contains_path(&resolved) {
            bail!("notebook path is outside the workspace");
        }
        Ok(resolved)
    }

    /// Normalize a path into the read-snapshot key space.
    ///
    /// Callers reach this module with paths built in different ways (the `Read`
    /// tool resolves through [`Workspace::resolve_file`], while a caller may
    /// hand over a path it constructed itself). Canonicalizing the key keeps
    /// both views of the same file in one bucket, so a read recorded by one
    /// tool is visible to the next.
    fn read_key(path: &Path) -> PathBuf {
        path.canonicalize().unwrap_or_else(|_| {
            resolve_path_allowing_missing_target(path).unwrap_or_else(|_| path.to_path_buf())
        })
    }

    pub fn record_read(&mut self, path: PathBuf, content: String) {
        self.record_read_state(path, content, false);
    }

    /// Instruction attachments cache the bytes read from disk, not the
    /// rendered/stripped view. They do not themselves trigger another load.
    pub fn record_instruction_attachment(
        &mut self,
        path: PathBuf,
        raw_content: String,
        partial_view: bool,
    ) {
        self.record_read_state(path, raw_content, partial_view);
    }

    fn record_read_state(&mut self, path: PathBuf, content: String, partial_view: bool) {
        let revision = READ_REVISION.fetch_add(1, Ordering::Relaxed);
        self.reads.insert(
            Self::read_key(&path),
            ReadState::unrounded(content, partial_view, revision),
        );
    }

    /// Record a text `Read` that served the range `(offset, limit)` from
    /// `content`, with the file's mtime at read time.
    ///
    /// Legacy's text arm (`FileReadTool.ts:1032-1037`) is the ONLY seeder that
    /// stores a range, and the dedup branch (`:547-556`) requires it, so this is
    /// the only method whose entry can ever dedup. `offset` is the RAW parameter
    /// (legacy's `offset` after `= 1` defaulting), not the slice index, and
    /// `limit` is `None` when the caller gave none — both are compared exactly.
    pub fn record_read_range(
        &mut self,
        path: PathBuf,
        content: String,
        offset: usize,
        limit: Option<usize>,
        mtime_ms: Option<u64>,
    ) {
        let revision = READ_REVISION.fetch_add(1, Ordering::Relaxed);
        let file_len = fs::metadata(&path).ok().map(|metadata| metadata.len());
        self.reads.insert(
            Self::read_key(&path),
            ReadState {
                content,
                partial_view: false,
                revision,
                mtime_ms,
                file_len,
                offset: Some(offset),
                limit,
            },
        );
    }

    /// Whether a `Read` of `(offset, limit)` may answer with
    /// [`FILE_UNCHANGED_STUB`](super::file_tools::FILE_UNCHANGED_STUB).
    ///
    /// The whole of `FileReadTool.ts:547-573`, in its own order:
    ///
    /// 1. no entry → no dedup;
    /// 2. `existingState.isPartialView` → no dedup (`:549`);
    /// 3. `existingState.offset === undefined` → no dedup (`:550`), which is how
    ///    an `Edit`/`Write` seed is excluded;
    /// 4. `offset` AND `limit` both equal the recorded ones (`:552-553`);
    /// 5. the CURRENT mtime, floored, equals the recorded `timestamp` (`:556-557`);
    /// 6. the current decoded content exactly matches the saved snapshot.
    ///
    /// A failed `stat` returns `false` and the caller falls through to a full
    /// read — legacy's `catch {}` around the stat (`:569-571`) swallows it rather
    /// than erroring.
    ///
    /// `killswitched` is legacy's `tengu_read_dedup_killswitch` (`:536-543`).
    /// GrowthBook is not wired in this build, so production passes `false`
    /// (killswitch off ⇒ dedup enabled, which is legacy's 3P default at `:533-535`)
    /// and there is deliberately no config key standing in for it.
    pub fn read_is_unchanged(
        &self,
        path: &Path,
        offset: usize,
        limit: Option<usize>,
        killswitched: bool,
    ) -> bool {
        if killswitched {
            return false;
        }
        let Some(existing) = self.reads.get(&Self::read_key(path)) else {
            return false;
        };
        if existing.partial_view {
            return false;
        }
        let Some(recorded_offset) = existing.offset else {
            return false;
        };
        if recorded_offset != offset || existing.limit != limit {
            return false;
        }
        let current_len = match fs::metadata(path) {
            Ok(metadata) => metadata.len(),
            Err(_) => return false,
        };
        match (existing.file_len, existing.mtime_ms, file_mtime_ms(path)) {
            (Some(recorded_len), Some(recorded_mtime), Some(current_mtime)) => {
                if recorded_len != current_len || recorded_mtime != current_mtime {
                    return false;
                }
                // Bound the read even if a writer grows the file after stat.
                let Ok(file) = fs::File::open(path) else {
                    return false;
                };
                let mut bytes = Vec::new();
                if file
                    .take(recorded_len.saturating_add(1))
                    .read_to_end(&mut bytes)
                    .is_err()
                    || bytes.len() as u64 != recorded_len
                {
                    return false;
                }
                decode_text(&bytes).is_ok_and(|content| content == existing.content)
            }
            // A stat failure is not an error; it is a reason to read.
            _ => false,
        }
    }

    pub fn snapshot(&self, path: &Path) -> Option<&str> {
        self.reads
            .get(&Self::read_key(path))
            .map(|read| read.content.as_str())
    }

    pub fn is_partial_view(&self, path: &Path) -> bool {
        self.reads
            .get(&Self::read_key(path))
            .is_some_and(|read| read.partial_view)
    }

    pub fn has_snapshot(&self, path: &Path) -> bool {
        self.reads.contains_key(&Self::read_key(path))
    }

    /// Every read snapshot, as `(canonical path, content, partial view)` pairs
    /// sorted by path.
    ///
    /// A read-only projection for
    /// [`crate::attachments::file_state_cache_from_read_snapshots`], which has to
    /// seed legacy's `readFileState` from this store without owning it. Sorted,
    /// because `HashMap` order would make the cache's LRU eviction order — and so
    /// which entries survive its 100-entry cap — differ between two runs of the
    /// same session.
    ///
    /// `revision` is deliberately not part of the projection: it is a
    /// process-global *write* counter, while the cache's `timestamp` is a
    /// filesystem mtime. Exposing the two side by side would invite a comparison
    /// that means nothing; the bridge documents the mismatch it has to work
    /// around instead.
    ///
    /// `partial_view` is carried rather than filtered here so this method stays
    /// a faithful view of `reads`; the policy of what may enter the attachment
    /// cache belongs to the bridge.
    pub(crate) fn read_snapshots(&self) -> Vec<(&Path, &str, bool)> {
        let mut snapshots: Vec<(&PathBuf, &String, bool)> = self
            .reads
            .iter()
            .map(|(path, read)| (path, &read.content, read.partial_view))
            .collect();
        snapshots.sort_unstable_by(|a, b| a.0.cmp(b.0));
        snapshots
            .into_iter()
            .map(|(path, content, partial_view)| (path.as_path(), content.as_str(), partial_view))
            .collect()
    }

    /// Adopt the read snapshots another workspace instance recorded. Used to
    /// fold parallel read-only tool execution back into the owning executor.
    pub fn merge_reads(&mut self, other: &Workspace) {
        for (path, incoming) in &other.reads {
            if self
                .reads
                .get(path)
                .is_none_or(|read| incoming.revision > read.revision)
            {
                self.reads.insert(path.clone(), incoming.clone());
            }
        }
        for path in &other.instruction_read_targets {
            self.enqueue_instruction_read_target(path.clone());
        }
        for path in &other.loaded_instructions {
            self.mark_instruction_loaded(path.clone());
        }
    }

    /// Call only at the success boundary of a Read handler, never from generic
    /// snapshot recording, searching, mutation, or attachment injection.
    pub(crate) fn enqueue_instruction_read_target(&mut self, path: PathBuf) {
        let key = Self::read_key(&path);
        if !self.instruction_read_targets.contains(&key) {
            self.instruction_read_targets.push(key);
        }
    }

    /// Source Set insertion order, drained once after the tool-result batch.
    /// Windows realpaths are returned in Node's non-verbatim spelling.
    pub fn drain_instruction_read_targets(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.instruction_read_targets)
            .into_iter()
            .map(|path| {
                let text = path.to_string_lossy();
                if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                    PathBuf::from(format!(r"\\{rest}"))
                } else if let Some(rest) = text.strip_prefix(r"\\?\") {
                    PathBuf::from(rest)
                } else {
                    path
                }
            })
            .collect()
    }

    /// Use when abandoning an entire tool-result batch. Failed individual
    /// Reads never enqueue and must not discard earlier successful targets.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn discard_instruction_read_targets(&mut self) {
        self.instruction_read_targets.clear();
    }

    /// Legacy's `loadedNestedMemoryPaths` (`Tool.ts:217`): instruction files
    /// this session has already injected as attachments.
    ///
    /// Separate from `reads` on purpose, mirroring the two structures legacy
    /// keeps. `readFileState` is an evicting LRU, so relying on it alone
    /// re-injects the same `CLAUDE.md` every time an entry is dropped
    /// (`attachments.ts:1717-1722`); this set never evicts. A child host gets
    /// an empty one, because `for_subagent` builds a fresh workspace: a child
    /// has not injected anything yet.
    pub fn instruction_already_loaded(&self, path: &Path) -> bool {
        let key = Self::read_key(path);
        self.loaded_instructions
            .iter()
            .any(|seen| crate::instruction_context::same_file(seen, &key))
    }

    /// Rebuild this conversation's instruction dedup after replacing history.
    /// Read snapshots and edit authorization are independent of these paths.
    pub fn reset_loaded_instructions(&mut self) {
        self.loaded_instructions.clear();
    }

    pub fn mark_instruction_loaded(&mut self, path: PathBuf) {
        let key = Self::read_key(&path);
        if !self
            .loaded_instructions
            .iter()
            .any(|seen| crate::instruction_context::same_file(seen, &key))
        {
            self.loaded_instructions.push(key);
        }
    }

    pub fn forget_read(&mut self, path: &Path) {
        self.reads.remove(&Self::read_key(path));
    }

    pub fn input_str<'a>(input: &'a Value, name: &str) -> Result<&'a str> {
        input
            .get(name)
            .and_then(Value::as_str)
            .with_context(|| format!("tool requires string {name}"))
    }

    /// Validate a strict input object: required keys present, no unknown keys.
    pub fn validate_input<'a>(
        input: &'a Value,
        required: &[&str],
        optional: &[&str],
    ) -> Result<&'a serde_json::Map<String, Value>> {
        let map = Self::validate_input_allow_extra(input, required)?;
        if map
            .keys()
            .any(|key| !required.contains(&key.as_str()) && !optional.contains(&key.as_str()))
        {
            let allowed = required
                .iter()
                .chain(optional.iter())
                .copied()
                .collect::<Vec<_>>();
            bail!("tool input must contain only {}", allowed.join(", "));
        }
        Ok(map)
    }

    /// Validate a passthrough input object: required keys present, extra keys kept.
    pub fn validate_input_allow_extra<'a>(
        input: &'a Value,
        required: &[&str],
    ) -> Result<&'a serde_json::Map<String, Value>> {
        let map = input.as_object().context("tool input must be an object")?;
        for name in required {
            if !map.contains_key(*name) {
                bail!("tool requires {name}");
            }
        }
        Ok(map)
    }

    pub fn positive_usize(input: &Value, name: &str) -> Result<Option<usize>> {
        let Some(value) = input.get(name) else {
            return Ok(None);
        };
        let number = value
            .as_u64()
            .with_context(|| format!("{name} must be a positive integer"))?;
        let number = usize::try_from(number).with_context(|| format!("{name} is too large"))?;
        if number == 0 {
            bail!("{name} must be a positive integer");
        }
        Ok(Some(number))
    }

    /// The `semanticNumber` half of legacy's tool schemas for a non-negative
    /// integer: a JSON number or a decimal numeric string literal
    /// (`src/utils/semanticNumber.ts`). Fractions and negatives are rejected
    /// here because every field using this helper maps to an `rg` count or a
    /// millisecond timeout, where a fraction has no meaning.
    pub fn non_negative_usize(input: &Value, name: &str) -> Result<Option<usize>> {
        let Some(value) = input.get(name) else {
            return Ok(None);
        };
        let number = match value {
            Value::Number(number) => number.as_f64(),
            // `^-?\d+(\.\d+)?$`, the exact literal shape semanticNumber coerces.
            Value::String(text) if is_semantic_number_literal(text) => text.parse::<f64>().ok(),
            _ => None,
        };
        let number = number.with_context(|| format!("{name} must be a non-negative integer"))?;
        if !number.is_finite() || number < 0.0 || number.fract() != 0.0 {
            bail!("{name} must be a non-negative integer");
        }
        if number > usize::MAX as f64 {
            bail!("{name} is too large");
        }
        Ok(Some(number as usize))
    }

    /// The JSON type name in legacy's own vocabulary: `null`, `boolean`,
    /// `number`, `string`, `array`, `object`. Lives here because the argument
    /// validators below name the offending type in their errors; `cron.rs` had
    /// the only other copy and now calls this one.
    pub(crate) fn kind_of(value: &Value) -> &'static str {
        match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        }
    }

    /// The `semanticBoolean` half of legacy's tool schemas: a JSON boolean or
    /// the string literals `"true"`/`"false"`
    /// (`src/utils/semanticBoolean.ts`). Anything else is a type error rather
    /// than a truthiness coercion (`z.coerce` would have turned `"false"` into
    /// `true`, which is precisely why legacy writes this helper).
    ///
    /// This is now the only copy. `cron.rs` carried a second `optional_bool`
    /// over a `&Map` receiver that decided accept/reject identically and differed
    /// only in naming the offending type; its more informative message won, and
    /// its call sites moved here. The move is behaviour-preserving because those
    /// sites pass an input `validate_input` has already required to be an object,
    /// so `input.get(name)` and `map.get(name)` return the same `Option<&Value>`.
    /// The five pre-existing `Workspace::optional_bool` callers keep their
    /// accept/reject decision and gain the `(got <kind>)` suffix; no assertion
    /// anywhere pins `"must be a boolean"`.
    pub fn optional_bool(input: &Value, name: &str) -> Result<Option<bool>> {
        match input.get(name) {
            None => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(Value::String(value)) if value == "true" => Ok(Some(true)),
            Some(Value::String(value)) if value == "false" => Ok(Some(false)),
            Some(other) => bail!("{name} must be a boolean (got {})", Self::kind_of(other)),
        }
    }

    /// The one decision behind both spellings of the optional-string validator:
    /// an absent field is `None`, a present one must be a JSON string. A JSON
    /// `null` is a type error rather than a clear, the way zod's
    /// `z.string().optional()` treats it.
    ///
    /// `task_store.rs` reads its fields off a `Map` it already holds and wants an
    /// owned `String`; every other caller holds a `Value` and wants a borrow. The
    /// two shapes are kept as one-line adapters over this single rule so neither
    /// can drift from the other.
    pub(crate) fn optional_str_in<'a>(
        found: Option<&'a Value>,
        name: &str,
    ) -> Result<Option<&'a str>> {
        match found {
            None => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.as_str())),
            Some(_) => bail!("{name} must be a string"),
        }
    }

    /// A present optional string field, rejecting non-string values the way a
    /// `z.string().optional()` schema does.
    pub fn optional_str<'a>(input: &'a Value, name: &str) -> Result<Option<&'a str>> {
        Self::optional_str_in(input.get(name), name)
    }

    /// Read a text file, enforcing the shared size ceiling.
    ///
    /// The ceiling and the refusal wording are unchanged — `… requires UTF-8
    /// text` is what a caller has always seen for a file that is not text, and
    /// `rust/tools/file_tools.rs`'s
    /// `read_utf8_rejects_the_image_bytes_the_dispatch_now_accepts` pins that
    /// exact sentence. What changed is which files ARE text.
    ///
    /// `fs::read_to_string` accepted UTF-8 only, so a UTF-16 file could never be
    /// READ here, and therefore could never be edited end to end even after the
    /// edit path learned to decode UTF-16: the read gate in front of it refused
    /// first. [`decode_text`] is the same layered decoder
    /// [`Workspace::verify_unchanged`] uses, so "is this file text" has one
    /// answer in this crate instead of three.
    ///
    /// **Divergence, deliberate.** Legacy's *edit* decoder understands UTF-16
    /// (`FileEditTool.ts:207-214` picks `utf16le` on `FF FE`), but legacy's
    /// *Read* does not: `readFileInRange` hard-codes `{ encoding: 'utf8' }`
    /// (`readFileInRange.ts:104`, `:355`), so a `FF FE` file reaches the model as
    /// two replacement characters followed by NUL-interleaved ASCII — measured
    /// under bun 1.4.0, not inferred. Decoding here is therefore NOT parity: it
    /// is the coherent half of a flow legacy leaves incoherent (Edit can write a
    /// UTF-16 file the model was never able to read). Matching legacy byte for
    /// byte would mean shipping the mojibake, so the port decodes and the
    /// divergence is recorded rather than hidden.
    ///
    /// The returned text is the decoded code units, NOT line-ending normalised
    /// and NOT BOM-stripped. `Read` both renders its numbered view and records
    /// its snapshot from this value, so keeping one raw form means the snapshot
    /// and the render can never disagree; the CRLF/LF distinction is reconciled
    /// at the only place it is compared — [`normalize_newlines`], used by
    /// [`Workspace::verify_unchanged`] on both sides. Two consequences are
    /// inherited from this port's Read arm rather than introduced here, and are
    /// left alone deliberately:
    ///
    /// * legacy's `readFileInRange` records LF-joined content
    ///   (`readFileInRange.ts:151-155,168-172`) while this snapshot keeps the
    ///   file's own endings, so a comparison has to normalise (it now does);
    /// * legacy's Read strips a leading BOM (`readFileInRange.ts:138`) while
    ///   this one keeps it as U+FEFF, so a BOM'd file renders with one extra
    ///   character. Fixing that belongs in the Read arm, which reads this value,
    ///   and dropping it here would make every UTF-16 file compare stale against
    ///   its own snapshot.
    pub fn read_utf8(path: &Path, limit_bytes: u64, what: &str) -> Result<String> {
        let (metadata, bytes) = read_bounded_workspace_file(path, limit_bytes)?;
        let Some(bytes) = bytes.filter(|_| metadata.is_file()) else {
            bail!(
                "{what} requires a file of at most {} MiB",
                limit_bytes / (1024 * 1024)
            );
        };
        let encoding = TextEncoding::detect(&bytes);
        encoding
            .decode(&bytes)
            .with_context(|| encoding.decode_failure_context(what))
    }

    /// Refuse NTFS hard-linked files through the exact handle a workspace
    /// reader will consume. Readers that need streaming or binary data use the
    /// same conservative policy as bounded text reads.
    pub(crate) fn ensure_single_link_read(file: &fs::File) -> std::io::Result<()> {
        #[cfg(windows)]
        if windows_link_count(file)? > 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "workspace reads refuse files with multiple NTFS hard links",
            ));
        }

        #[cfg(not(windows))]
        let _ = file;

        Ok(())
    }

    /// Compare the on-disk content and existence of `path` against the last
    /// recorded read snapshot. A new target is fresh only while both are absent.
    ///
    /// The text is legacy's per-tool constant, not one shared string: legacy
    /// keeps a separate message per writer (`FileEditTool/constants.ts`
    /// `FILE_UNEXPECTEDLY_MODIFIED_ERROR` versus the inline literal in
    /// `FileWriteTool.ts`/`NotebookEditTool.ts`), and this check serves both.
    /// Verified by `.tmp-vim-probe/edit-error-oracle.ts`:
    /// Edit -> "File has been unexpectedly modified. Read it again before
    /// attempting to write it."; Write/NotebookEdit -> "File has been modified
    /// since read, either by the user or by a linter. Read it again before
    /// attempting to write it."
    ///
    /// ## The comparison happens in the edit path's own view
    ///
    /// Both sides are decoded the way the writers decode and then CRLF-normalised
    /// the way `readFileSyncWithMetadata` normalises (`src/utils/fileRead.ts:94`).
    /// Getting that wrong in either direction is a real bug with a very
    /// confusing symptom:
    ///
    /// * comparing RAW file bytes against a NORMALISED snapshot made every CRLF
    ///   file look stale, so an Edit of a checked-out-with-CRLF file could never
    ///   be applied (legacy applies it: `readFileSyncWithMetadata` normalises
    ///   before `validateInput` compares, `FileEditTool.ts:442-468`);
    /// * decoding with `fs::read_to_string` (UTF-8 only) meant a UTF-16 file
    ///   could never be verified at all, so the pre-write re-check errored on
    ///   exactly the files the edit path had just learned to write.
    ///
    /// A file whose bytes no longer decode as text cannot equal a text snapshot,
    /// so that case reports the staleness sentence rather than a decoding error
    /// the model has no action for. Existence is part of the snapshot too: a
    /// deletion after Read and a creation before a new-file Write are both
    /// stale. Only a missing file with no snapshot remains a valid creation.
    pub fn verify_unchanged(&self, path: &Path, tool: &str) -> Result<()> {
        self.verify_unchanged_with_limit(path, tool, MAX_EDIT_FILE_BYTES)
    }

    fn verify_unchanged_with_limit(
        &self,
        path: &Path,
        tool: &str,
        maximum_bytes: u64,
    ) -> Result<()> {
        let expected = self.reads.get(&Self::read_key(path));
        let bytes = match read_bounded_file(path, maximum_bytes) {
            Ok((metadata, Some(bytes))) if metadata.is_file() => bytes,
            Ok(_) => return Err(stale_error(tool)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return if expected.is_some() {
                    Err(stale_error(tool))
                } else {
                    Ok(())
                };
            }
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", path.display()));
            }
        };
        let Some(expected) = expected else {
            return Err(stale_error(tool));
        };
        let encoding = TextEncoding::detect(&bytes);
        // Fast path: the bytes are exactly what the snapshot encodes to, so
        // nothing — not even a line ending — can differ. This is the common
        // "nobody touched the file between Read and Edit" case, and it is safe
        // in the `Ok` direction by construction: re-encoding the snapshot text
        // reproducing the file proves the file holds that text in its own
        // encoding.
        if bytes == encoding.encode(&expected.content) {
            return Ok(());
        }
        let Ok(current) = encoding.decode(&bytes) else {
            return Err(stale_error(tool));
        };
        if normalize_newlines(&current) != normalize_newlines(&expected.content) {
            return Err(stale_error(tool));
        }
        Ok(())
    }
}

/// Read a file only when its opened size is within `maximum_bytes`. The extra
/// byte read catches growth between the metadata check and EOF; callers decide
/// whether an oversized file is a user-facing size error or a stale snapshot.
pub(crate) fn read_bounded_file(
    path: &Path,
    maximum_bytes: u64,
) -> std::io::Result<(fs::Metadata, Option<Vec<u8>>)> {
    read_bounded_file_with_link_policy(path, maximum_bytes, false)
}

/// Read a workspace file from one opened handle and reject NTFS hard links.
///
/// Windows reports a hard-linked file as an ordinary in-root path, so the
/// canonical-path containment check cannot tell whether another name exposes
/// the same file outside every allowed root. The link count is queried on the
/// handle used for the bounded read, avoiding a path check/read mismatch.
/// This conservative policy also refuses files whose multiple links all live
/// inside allowed roots because Windows does not provide a cheap proof that
/// every hard link is within the workspace set.
fn read_bounded_workspace_file(
    path: &Path,
    maximum_bytes: u64,
) -> std::io::Result<(fs::Metadata, Option<Vec<u8>>)> {
    read_bounded_file_with_link_policy(path, maximum_bytes, true)
}

fn read_bounded_file_with_link_policy(
    path: &Path,
    maximum_bytes: u64,
    reject_multiple_links: bool,
) -> std::io::Result<(fs::Metadata, Option<Vec<u8>>)> {
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > maximum_bytes {
        return Ok((metadata, None));
    }
    if reject_multiple_links {
        Workspace::ensure_single_link_read(&file)?;
    }
    let mut bytes = Vec::new();
    file.take(maximum_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > maximum_bytes {
        return Ok((metadata, None));
    }
    Ok((metadata, Some(bytes)))
}

#[cfg(windows)]
fn windows_link_count(file: &fs::File) -> std::io::Result<u32> {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    #[derive(Default)]
    struct FileInformation {
        attributes: u32,
        creation_time: [u32; 2],
        access_time: [u32; 2],
        write_time: [u32; 2],
        volume_serial: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            handle: *mut std::ffi::c_void,
            info: *mut FileInformation,
        ) -> i32;
    }

    let mut info = FileInformation::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.links)
}

/// Resolve the final symlink chain while permitting a missing target leaf.
/// Resolving only existing paths lets a dangling link bypass workspace
/// containment before a writer follows it.
fn resolve_path_allowing_missing_target(path: &Path) -> Result<PathBuf> {
    const MAX_SYMLINK_DEPTH: usize = 40;

    let mut cursor = path.to_path_buf();
    let mut missing = Vec::new();
    let mut links_followed = 0;
    loop {
        match fs::symlink_metadata(&cursor) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                links_followed += 1;
                if links_followed > MAX_SYMLINK_DEPTH {
                    bail!("too many symbolic links in file path {}", path.display());
                }
                let link = fs::read_link(&cursor)
                    .with_context(|| format!("could not read file symlink {}", cursor.display()))?;
                let parent = cursor
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty());
                let mut target = if link.is_absolute() {
                    link
                } else {
                    parent.unwrap_or(Path::new(".")).join(link)
                };
                for component in missing.drain(..).rev() {
                    target.push(component);
                }
                cursor = target;
            }
            Ok(_) => {
                let mut resolved = cursor.canonicalize()?;
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = cursor
                    .file_name()
                    .context("file path has no name")?
                    .to_os_string();
                missing.push(name);
                if !cursor.pop() {
                    bail!("file path has no existing ancestor: {}", path.display());
                }
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not inspect file path {}", cursor.display()));
            }
        }
    }
}

/// `getFileModificationTime` / `getFileModificationTimeAsync`
/// (`src/utils/file.ts:66-80`): the file's mtime in whole milliseconds.
///
/// `Math.floor(mtimeMs)` is what legacy stores as `FileState.timestamp` and
/// what the dedup branch compares against, so the floor is reproduced here
/// rather than left to a millisecond-versus-nanosecond conversion. A `stat`
/// failure is `None` — legacy's dedup branch catches the throwing variant and
/// falls through to a full read (`FileReadTool.ts:569-571`), it does not error.
pub(crate) fn file_mtime_ms(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let since_epoch = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since_epoch.as_millis() as u64)
}

/// The two staleness sentences, in legacy's own per-tool spelling. See
/// [`Workspace::verify_unchanged`] for the source of each.
fn stale_error(tool: &str) -> anyhow::Error {
    anyhow::anyhow!(if tool == "Edit" {
        "File has been unexpectedly modified. Read it again before attempting to write it."
    } else {
        "File has been modified since read, either by the user or by a linter. Read it again before attempting to write it."
    })
}

/// `.replaceAll('\r\n','\n')`, the LF-only view `readFileSyncWithMetadata`
/// returns (`src/utils/fileRead.ts:94`) and the view every edit match is made
/// in.
///
/// This is the comparison half of that rule, kept next to the decoder because
/// both sides of [`Workspace::verify_unchanged`] need it. `file_tools.rs`'s
/// `normalize_line_endings` is the same one-line transform expressed for the
/// EDIT path; it is not delegated here only because that module is outside this
/// lane's write set (see `.loop/r80-lanes/WORKSPACE/REPORT.md`), and this one is
/// not delegated to it because `workspace` is the lower of the two layers and
/// must not depend upward on a tool executor.
pub fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// How a text file's bytes map to a Rust `String`.
///
/// `detectEncodingForResolvedPath` (`src/utils/fileRead.ts:20-49`) is the legacy
/// oracle for the two encodings legacy itself handles: UTF-16LE only when the
/// file opens with `FF FE`, `utf8` for everything else — the empty file, a
/// UTF-8 BOM (`EF BB BF`), and every BOM-less file.
///
/// **UTF-16BE is an addition, not a port.** Legacy never detects `FE FF`, so it
/// hands those bytes to `buffer.toString('utf8')`, which cannot represent `FF`
/// or `FE` and yields replacement characters: the model sees mojibake, and an
/// Edit would then write that mojibake back. `FF`/`FE` cannot begin a valid
/// UTF-8 sequence, so recognising BE can only change files legacy already
/// renders as garbage — it cannot disagree with legacy about a UTF-8 file.
///
/// The decoder keeps the BOM as a leading U+FEFF rather than stripping it, which
/// is what Node's `buffer.toString('utf16le')` does (`fileRead.ts:88`) and what
/// makes the round trip lossless: `FF FE` *is* the little-endian encoding of
/// U+FEFF, so re-encoding the decoded text reproduces the marker without a
/// special case. It also keeps `NotebookEdit` honest — a UTF-16 notebook decodes
/// to JSON that still starts with U+FEFF, which `serde_json` refuses, so the
/// notebook path reports "Notebook is not valid JSON." instead of rewriting a
/// UTF-16 file as UTF-8. That refusal is what stands between this decoder and a
/// new corruption path, precisely because `rust/tools/notebook.rs` writes
/// UTF-8 unconditionally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

impl TextEncoding {
    /// `detectEncodingForResolvedPath` (`src/utils/fileRead.ts:20-49`), plus the
    /// big-endian BOM this port recognises and legacy does not.
    pub fn detect(bytes: &[u8]) -> Self {
        match bytes {
            [0xff, 0xfe, ..] => Self::Utf16Le,
            [0xfe, 0xff, ..] => Self::Utf16Be,
            _ => Self::Utf8,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16Le => "UTF-16LE",
            Self::Utf16Be => "UTF-16BE",
        }
    }

    /// Decode `bytes` as this encoding, validating rather than repairing.
    ///
    /// UTF-16 is decoded through `String::from_utf16`, which is Node's semantics
    /// for `toString('utf16le')` in everything that matters here: a surrogate
    /// PAIR becomes one `char` (so a 4-byte emoji is one scalar value and edits
    /// around it index correctly), and a lone surrogate is an error instead of
    /// the replacement character. An odd byte count cannot be a UTF-16 document
    /// at all, so it is refused rather than silently truncated by a byte.
    pub fn decode(self, bytes: &[u8]) -> Result<String> {
        match self {
            Self::Utf8 => {
                String::from_utf8(bytes.to_vec()).map_err(|error| anyhow::anyhow!("{error}"))
            }
            Self::Utf16Le | Self::Utf16Be => {
                if bytes.len() % 2 != 0 {
                    bail!(
                        "{} text has an odd byte length ({} bytes)",
                        self.label(),
                        bytes.len()
                    );
                }
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|pair| match self {
                        Self::Utf16Be => u16::from_be_bytes([pair[0], pair[1]]),
                        _ => u16::from_le_bytes([pair[0], pair[1]]),
                    })
                    .collect();
                String::from_utf16(&units)
                    .map_err(|error| anyhow::anyhow!("not valid {} text: {error}", self.label()))
            }
        }
    }

    /// Encode `text` in this encoding — the inverse of [`Self::decode`], and the
    /// write half of the round trip a UTF-16 file needs.
    ///
    /// `rust/tools/file_tools.rs`'s `write_editable_file` owns the write side of
    /// the EDIT path and re-encodes through `fs_operations`; this copy exists so
    /// [`Workspace::verify_unchanged`] can prove "the bytes are exactly the
    /// snapshot" without decoding, and so the decoder has a tested inverse for
    /// all three byte orders.
    pub fn encode(self, text: &str) -> Vec<u8> {
        match self {
            Self::Utf8 => text.as_bytes().to_vec(),
            Self::Utf16Le => text
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<u8>>(),
            Self::Utf16Be => text
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect::<Vec<u8>>(),
        }
    }

    /// The `with_context` half of [`Workspace::read_utf8`]'s failure text.
    ///
    /// A UTF-8 decode failure must keep saying "requires UTF-8 text": that exact
    /// sentence is pinned by
    /// `rust/tools/file_tools.rs::read_utf8_rejects_the_image_bytes_the_dispatch_now_accepts`
    /// and is what a caller has always seen for binary input. A UTF-16 failure
    /// has no business claiming the file was supposed to be UTF-8, so it names
    /// the encoding it actually tried.
    fn decode_failure_context(self, what: &str) -> String {
        match self {
            Self::Utf8 => format!("{what} requires UTF-8 text"),
            Self::Utf16Le | Self::Utf16Be => {
                format!("{what} requires valid {} text", self.label())
            }
        }
    }
}

/// Decode a byte slice as text using the BOM to pick the encoding
/// (`detectEncodingForResolvedPath`, `src/utils/fileRead.ts:20-49`).
///
/// The one decoder every reader-side call site in this crate goes through; see
/// [`TextEncoding`] for what it does and does not accept.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn decode_text(bytes: &[u8]) -> Result<String> {
    TextEncoding::detect(bytes).decode(bytes)
}

#[cfg(test)]
mod read_dedup_metadata_tests {
    use super::{Workspace, file_mtime_ms};
    use std::{fs, fs::OpenOptions, path::PathBuf};

    #[test]
    fn different_length_replacement_with_restored_mtime_is_not_unchanged() {
        let directory = tempfile::tempdir().expect("create workspace fixture");
        let path: PathBuf = directory.path().join("read.txt");
        let original = "before replacement\n";
        fs::write(&path, original).expect("write original content");
        let original_modified = fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .expect("read original mtime");
        let original_mtime_ms = file_mtime_ms(&path).expect("read millisecond mtime");

        let mut workspace = Workspace::default();
        workspace.record_read_range(
            path.clone(),
            original.to_owned(),
            1,
            None,
            Some(original_mtime_ms),
        );
        assert!(workspace.read_is_unchanged(&path, 1, None, false));

        let replacement = "replacement content is longer\n";
        fs::write(&path, replacement).expect("replace file content");
        OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_times(fs::FileTimes::new().set_modified(original_modified)))
            .expect("restore original mtime after replacement");

        assert_ne!(
            fs::metadata(&path)
                .expect("read replacement metadata")
                .len(),
            original.len() as u64,
        );
        assert_eq!(file_mtime_ms(&path), Some(original_mtime_ms));
        assert!(!workspace.read_is_unchanged(&path, 1, None, false));
    }
}

#[cfg(test)]
mod dangling_symlink_resolution_tests {
    use super::Workspace;
    use serde_json::json;
    use std::fs;

    #[cfg(windows)]
    fn symlink_file(target: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(target, link)
    }

    #[cfg(unix)]
    fn symlink_file(target: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[test]
    fn dangling_link_to_external_target_is_rejected_before_write() {
        let root = tempfile::tempdir().expect("create workspace root");
        let outside = tempfile::tempdir().expect("create outside root");
        let alias = root.path().join("alias.txt");
        let external = outside.path().join("new.txt");
        symlink_file(&external, &alias).expect("create dangling link");

        let workspace = Workspace::new(root.path(), &[]).expect("create workspace");
        let error = workspace
            .resolve_file(&json!({"file_path": "alias.txt"}))
            .expect_err("external dangling link must be blocked");
        assert!(error.to_string().contains("outside the workspace"));
        assert!(!external.exists());
    }

    #[test]
    fn dangling_link_to_workspace_target_resolves_to_target() {
        let root = tempfile::tempdir().expect("create workspace root");
        let alias = root.path().join("alias.txt");
        let intermediate = root.path().join("intermediate.txt");
        let target = root.path().join("new.txt");
        symlink_file(std::path::Path::new("new.txt"), &intermediate)
            .expect("create inner relative dangling link");
        symlink_file(std::path::Path::new("intermediate.txt"), &alias)
            .expect("create outer relative dangling link");

        let workspace = Workspace::new(root.path(), &[]).expect("create workspace");
        let resolved = workspace
            .resolve_file(&json!({"file_path": "alias.txt"}))
            .expect("internal dangling link is allowed");
        assert_eq!(
            resolved,
            root.path()
                .canonicalize()
                .expect("canonicalize root")
                .join("new.txt")
        );
        assert!(!target.exists());
        assert!(
            fs::symlink_metadata(&alias)
                .expect("inspect alias")
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn symlink_loop_is_rejected() {
        let root = tempfile::tempdir().expect("create workspace root");
        let first = root.path().join("first.txt");
        let second = root.path().join("second.txt");
        symlink_file(&second, &first).expect("create first link");
        symlink_file(&first, &second).expect("create second link");
        let workspace = Workspace::new(root.path(), &[]).expect("create workspace");

        let error = workspace
            .resolve_file(&json!({"file_path": "first.txt"}))
            .expect_err("symlink loops must be rejected");
        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn notebook_path_rejects_external_dangling_symlink() {
        let root = tempfile::tempdir().expect("create workspace root");
        let outside = tempfile::tempdir().expect("create outside root");
        let alias = root.path().join("alias.ipynb");
        let external = outside.path().join("new.ipynb");
        symlink_file(&external, &alias).expect("create dangling link");
        let workspace = Workspace::new(root.path(), &[]).expect("create workspace");

        assert!(workspace.resolve_notebook("alias.ipynb").is_err());
        assert!(!external.exists());
    }

    #[test]
    fn relative_symlink_inside_workspace_may_target_another_allowed_root() {
        let root = tempfile::tempdir().expect("create workspace root");
        let additional = tempfile::tempdir().expect("create additional root");
        let alias = root.path().join("alias.txt");
        let target = additional.path().join("new.txt");
        symlink_file(&target, &alias).expect("create dangling link to additional root");
        let workspace = Workspace::new(root.path(), &[additional.path().to_path_buf()])
            .expect("create workspace with additional root");

        assert_eq!(
            workspace
                .resolve_file(&json!({"file_path": "alias.txt"}))
                .expect("additional workspace targets are allowed"),
            additional
                .path()
                .canonicalize()
                .expect("canonicalize additional workspace root")
                .join("new.txt")
        );
    }
}

#[cfg(all(test, windows))]
mod hard_link_workspace_read_tests {
    use super::Workspace;
    use serde_json::json;
    use std::fs;

    #[test]
    fn read_refuses_workspace_alias_to_external_hard_link() {
        let root = tempfile::tempdir().expect("create workspace root");
        let outside = tempfile::tempdir().expect("create outside root on the same volume");
        let secret = outside.path().join("synthetic-secret.txt");
        let alias = root.path().join("alias.txt");
        fs::write(&secret, "CN_SYNTHETIC_OUTSIDE_CONTENT")
            .expect("write synthetic external content");
        fs::hard_link(&secret, &alias).expect("create NTFS hard link into workspace");

        let workspace = Workspace::new(root.path(), &[]).expect("create workspace");
        let path = workspace
            .resolve_file(&json!({"file_path":"alias.txt"}))
            .expect("the normalized alias path is inside the workspace");
        let error = Workspace::read_utf8(&path, 1024, "Read")
            .expect_err("a hard link may expose an external file through the workspace");
        assert_eq!(
            error.to_string(),
            "workspace reads refuse files with multiple NTFS hard links"
        );
    }

    #[test]
    fn read_still_accepts_a_single_link_workspace_file() {
        let root = tempfile::tempdir().expect("create workspace root");
        let source = root.path().join("ordinary.txt");
        fs::write(&source, "CN_WORKSPACE_CONTENT").expect("write ordinary content");

        let workspace = Workspace::new(root.path(), &[]).expect("create workspace");
        let path = workspace
            .resolve_file(&json!({"file_path":"ordinary.txt"}))
            .expect("ordinary in-root file is allowed");
        assert_eq!(
            Workspace::read_utf8(&path, 1024, "Read").expect("read ordinary file"),
            "CN_WORKSPACE_CONTENT"
        );
    }
}

#[cfg(test)]
mod read_snapshot_existence_tests {
    use super::Workspace;
    use std::fs;

    #[cfg(windows)]
    #[test]
    fn commit_reservations_survive_contention_and_release_on_process_exit() -> anyhow::Result<()> {
        use std::os::windows::process::CommandExt;
        use std::path::PathBuf;
        use std::process::Command;

        const FIXTURE: &str = "CODENESS_TEST_COMMIT_LOCK_DIRECTORY";
        const EXIT_WITH_GUARD: i32 = 73;
        if let Some(directory) = std::env::var_os(FIXTURE) {
            let directory = PathBuf::from(directory);
            let held = directory.join("HELD.TXT");
            let error = super::reserve_file_commit(&held, "Edit").unwrap_err();
            assert_eq!(error.to_string(), super::stale_error("Edit").to_string());
            let _guard = super::reserve_file_commit(&directory.join("other.txt"), "Write")?;
            // Skip Rust destructors while holding the second reservation.
            std::process::exit(EXIT_WITH_GUARD);
        }

        let directory = tempfile::tempdir()?;
        let held = directory.path().join("held.txt");
        let guard = super::reserve_file_commit(&held, "Write")?;
        let prefix = module_path!().split_once("::").unwrap().1;
        let output = Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg(format!(
                "{prefix}::commit_reservations_survive_contention_and_release_on_process_exit"
            ))
            .env(FIXTURE, directory.path())
            .creation_flags(crate::lifecycle::windows_process::PROCESS_CREATE_NO_WINDOW)
            .output()?;
        assert_eq!(output.status.code(), Some(EXIT_WITH_GUARD), "{output:?}");
        assert!(super::reserve_file_commit(&held, "Write").is_err());
        drop(super::reserve_file_commit(
            &directory.path().join("other.txt"),
            "Write",
        )?);
        drop(guard);
        assert_eq!(fs::read_dir(directory.path())?.count(), 0);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn commit_reservation_preserves_a_foreign_sibling() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let target = directory.path().join("文件.txt");
        let guard = super::reserve_file_commit(&target, "Write")?;
        let sibling = fs::read_dir(directory.path())?.next().unwrap()?.path();
        drop(guard);

        fs::write(&sibling, "unrelated")?;
        assert!(super::reserve_file_commit(&target, "Write").is_err());
        assert_eq!(fs::read_to_string(sibling)?, "unrelated");
        assert!(!target.exists());
        Ok(())
    }

    #[test]
    fn verify_unchanged_requires_content_and_existence_to_match_the_snapshot() {
        for (was_read, current_content, unchanged) in [
            (false, None, true),
            (false, Some("original content"), false),
            (true, None, false),
            (true, Some("original content"), true),
            (true, Some("modified content"), false),
        ] {
            let directory = tempfile::tempdir().expect("create workspace fixture");
            let path = directory.path().join("read.txt");
            let mut workspace = Workspace::default();
            if was_read {
                fs::write(&path, "original content").expect("write snapshot content");
                workspace.record_read(path.clone(), "original content".to_owned());
            }
            if let Some(content) = current_content {
                fs::write(&path, content).expect("write current content");
            } else if was_read {
                fs::remove_file(&path).expect("remove previously read file");
            }

            assert_eq!(
                workspace.verify_unchanged(&path, "Write").is_ok(),
                unchanged,
                "was_read={was_read}, current_content={current_content:?}"
            );
        }
    }

    #[test]
    fn verify_unchanged_rejects_a_snapshot_that_grew_past_the_read_bound() {
        let directory = tempfile::tempdir().expect("create workspace fixture");
        let path = directory.path().join("read.txt");
        fs::write(&path, "original").expect("write original content");
        let mut workspace = Workspace::default();
        workspace.record_read(path.clone(), "original".to_owned());
        fs::write(&path, "original content grew").expect("replace with oversized content");

        let error = workspace
            .verify_unchanged_with_limit(&path, "Write", 8)
            .expect_err("an oversized replacement must be stale");
        assert!(error.to_string().contains("modified"), "{error}");
    }

    #[test]
    fn bounded_read_rejects_a_file_above_the_configured_limit() {
        let directory = tempfile::tempdir().expect("create file fixture");
        let path = directory.path().join("large.txt");
        fs::write(&path, "12345").expect("write oversized fixture");

        let (metadata, bytes) = super::read_bounded_file(&path, 4).expect("bounded file stat");
        assert_eq!(metadata.len(), 5);
        assert!(bytes.is_none(), "oversized content must not be read");
    }
}
