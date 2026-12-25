//! One atomic writer for the crate's persistent documents.
//!
//! Before this module there were six near-identical implementations
//! (`config.rs::write_text_atomically`, `plugins.rs::write_atomic`,
//! `tools/task_store.rs::write_atomic`, `codeness_config.rs`, `auth.rs`,
//! `model_runtime.rs`). They agreed on the important part — temp file in the
//! destination's own directory, write, fsync, `tempfile::persist` — and drifted
//! on the rest. This is the shared implementation the call sites in this lane
//! use.
//!
//! The commit is `tempfile::persist`, not `fs::rename`: on Windows the crate
//! passes `MOVEFILE_REPLACE_EXISTING`
//! (`tempfile-3.27.0/src/file/imp/windows.rs`, `persist`), so it replaces an
//! existing destination instead of failing on it. A failed persist drops the
//! [`NamedTempFile`](tempfile::NamedTempFile), which unlinks the temp, and the
//! original destination is untouched — the failure never deletes the old file.
//! `fs::rename` here would have to be preceded by a delete to work on Windows,
//! and `remove_file` on a read-only file *succeeds*, which is how a failed
//! commit turns into data loss (measured in `tools/task_store.rs`).
//!
//! Deliberate scope: the writer does not resolve the final file symlink or
//! create the parent directory. On Windows it canonicalizes the existing parent
//! so both the sibling temp and commit target retain a verbatim path.
//! `config.rs::write_text_atomically` keeps its own
//! one-level symlink resolution for `settings.json` and passes the resolved
//! target here; callers that need a directory create it first, as they already
//! did.
use anyhow::{Context, Result};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

type AclCallback<'a> = &'a dyn Fn(&Path) -> io::Result<()>;

/// How [`write_atomic`] should commit one document.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) struct WriteOptions<'a> {
    /// `false` skips `sync_all`. Default `true`: a crash must leave either the
    /// old document or the new one, never a torn one.
    pub fsync: bool,
    /// Copy the existing destination's permissions (on Windows this is the
    /// read-only bit) onto the temp before the commit. Default `true`, matching
    /// legacy's `file.ts:388-404,429-432` and the previous in-tree writers.
    pub preserve_permissions: bool,
    /// Optional callback run against the temp path after the bytes are written
    /// and flushed, before the commit. This is the seam for an ACL or
    /// ownership policy that a Windows `Permissions` value cannot express.
    pub acl: Option<AclCallback<'a>>,
}

impl Default for WriteOptions<'_> {
    fn default() -> Self {
        Self {
            fsync: true,
            preserve_permissions: true,
            acl: None,
        }
    }
}

/// Prepare both paths together so streaming writers and no-clobber commits
/// also pass verbatim paths for both arguments to Windows' MoveFileExW.
pub(crate) fn temporary_sibling(path: &Path) -> Result<(PathBuf, tempfile::NamedTempFile)> {
    let destination = persist_destination(path).with_context(|| {
        format!(
            "could not resolve the parent directory for {}",
            path.display()
        )
    })?;
    let parent = destination_parent(&destination);
    let temporary = tempfile::NamedTempFile::new_in(&parent).with_context(|| {
        format!(
            "could not create a temporary file beside {} in {}",
            path.display(),
            parent.display()
        )
    })?;
    Ok((destination, temporary))
}

/// Atomically replace `path` with `bytes`.
///
/// The temp file is created in the destination's directory, so the final
/// `persist` is a same-volume replace and never an EXDEV copy. Every error
/// carries a path: either the destination (`could not commit …`) or the temp
/// file that failed (`could not write …`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], options: &WriteOptions<'_>) -> Result<()> {
    let (destination, mut temporary) = temporary_sibling(path)?;

    if options.preserve_permissions
        && let Ok(existing) = fs::metadata(&destination)
    {
        // Best-effort, like `auth.rs:766-774`: a temp that cannot carry the
        // flag must not fail the write. On Windows this is the read-only
        // bit; on Unix it carries the mode bits.
        let _ = temporary.as_file().set_permissions(existing.permissions());
    }

    {
        use std::io::Write;
        temporary
            .write_all(bytes)
            .with_context(|| format!("could not write {}", temporary.path().display()))?;
    }

    if options.fsync {
        temporary
            .as_file()
            .sync_all()
            .with_context(|| format!("could not flush {}", path.display()))?;
    }

    if let Some(acl) = options.acl {
        acl(temporary.path()).with_context(|| {
            format!(
                "could not apply ACL to temporary file {}",
                temporary.path().display()
            )
        })?;
    }

    // `persist` is the atomic commit. A failure drops `temporary` (unlinking it)
    // and leaves `path` exactly as it was.
    temporary
        .persist(&destination)
        .map_err(|error| error.error)
        .with_context(|| format!("could not commit {}", path.display()))?;
    Ok(())
}

/// Prepare the destination spelling passed to tempfile's Windows FFI.
///
/// tempfile 3.27 forwards both paths as raw UTF-16 to `SetFileAttributesW` and
/// `MoveFileExW`. `std::fs` can create an ordinary long path that those calls then
/// reject. Canonicalize only the EXISTING parent: this gives both the temp and
/// destination a verbatim prefix, while leaving a missing/existing/symlink leaf
/// untouched. Callers still own parent creation and final-leaf symlink policy.
/// No fallback to an unprepared path: failure must precede the atomic commit.
pub(crate) fn persist_destination(path: &Path) -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        let leaf = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "destination must name a file")
        })?;
        Ok(fs::canonicalize(destination_parent(path))?.join(leaf))
    }
    #[cfg(not(windows))]
    {
        Ok(path.to_path_buf())
    }
}

/// The directory a sibling temp file belongs in. An empty parent (a bare file
/// name) means the current directory, mirroring `Path::new(".")`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn destination_parent(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

#[cfg(test)]
#[path = "../tests/atomic_write_regressions.rs"]
mod tests;
