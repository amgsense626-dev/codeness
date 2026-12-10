//! One alternate screen for the whole interactive session.
//!
//! Permanent output is owned UTF-8 `Line`s, never a copy of console cells.
//! The current prompt/thinking/tool-progress frame is a separate replacement
//! overlay. Only permanent rows are exported when the session ends. All native
//! writes are serialized here, using the caller's writer. Ordinary operations
//! never acquire the parent's CONOUT/band-output lock. Drop can only try that
//! lock to recover the original writer's pending output without reentering it.
use std::{
    io::{self, Write},
    sync::{
        Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use ratatui::text::{Line, Span};

const ENTER: &[u8] = b"\x1b[?1049h\x1b[?1004h";
const LEAVE: &[u8] = b"\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1004l\x1b[?1049l";

fn slot() -> &'static Mutex<Option<Viewport>> {
    static SLOT: OnceLock<Mutex<Option<Viewport>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn lock_slot() -> MutexGuard<'static, Option<Viewport>> {
    // A panicking writer must not permanently disable terminal cleanup.
    slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn active() -> bool {
    lock_slot().as_ref().is_some_and(Viewport::active)
}

/// Read-only diagnostics; inspecting these does not paint or take other locks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Diagnostics {
    pub owned: bool,
    pub active: bool,
    pub suspended: bool,
    pub finishing: bool,
    pub permanent_rows: usize,
    pub cached_physical_rows: usize,
    pub overlay_rows: usize,
    pub reviewing: bool,
    pub width: u16,
    pub height: u16,
    pub overlay_origin: Option<u16>,
    pub overlay_start_row: usize,
}

pub(crate) fn diagnostics() -> Diagnostics {
    let guard = lock_slot();
    guard
        .as_ref()
        .map_or_else(Diagnostics::default, |view| Diagnostics {
            owned: true,
            active: view.active(),
            suspended: view.suspended,
            finishing: view.finishing,
            permanent_rows: view.permanent.len(),
            cached_physical_rows: view.wrapped.rows.len(),
            overlay_rows: view.overlay.rows.len(),
            reviewing: view.review.is_some(),
            width: view.width,
            height: view.height,
            overlay_origin: view.overlay_origin(),
            overlay_start_row: view.overlay_window().0,
        })
}

/// Screen row occupied by the first visible overlay row (zero based).
pub(crate) fn overlay_origin() -> Option<u16> {
    lock_slot().as_ref().and_then(Viewport::overlay_origin)
}

/// Force the next paint to restore every physical row after a native redraw or
/// another screen owner has changed pixels outside this viewport's painter.
pub(crate) fn invalidate() -> bool {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return false;
    };
    view.painted = None;
    true
}

/// Owns the single session screen. Finish explicitly with the same serialized
/// writer used to enter it; Drop is only a best-effort terminal recovery path.
pub(crate) struct Guard {
    id: u64,
    export: Option<Export>,
    finished: bool,
}

impl Guard {
    pub(crate) fn enter(out: &mut dyn Write, width: u16, height: u16) -> io::Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let mut guard = lock_slot();
        if guard.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "an interactive session viewport is already active",
            ));
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut view = Viewport::new(id, width, height);
        view.document_flow = true;
        if let Err(error) = out.write_all(ENTER).and_then(|()| view.repaint(out)) {
            // Entry can fail after 1049 was accepted. Always try to restore the
            // primary screen and leave the global slot available for a retry.
            let _ = out.write_all(LEAVE);
            let _ = out.flush();
            return Err(error);
        }
        *guard = Some(view);
        Ok(Self {
            id,
            export: None,
            finished: false,
        })
    }

    /// Restore the saved primary cursor, then export permanent rows once.
    ///
    /// A failed write stops painting but retains the authoritative rows and
    /// unconsumed export bytes. Calling `finish` again resumes at that byte,
    /// including after a short write, without repeating already written rows.
    pub(crate) fn finish(&mut self, out: &mut dyn Write) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        let mut guard = lock_slot();
        self.finish_locked(out, &mut guard)
    }

    fn finish_locked(
        &mut self,
        out: &mut dyn Write,
        guard: &mut Option<Viewport>,
    ) -> io::Result<()> {
        if self.export.is_none() {
            if !guard.as_ref().is_some_and(|view| view.id == self.id) {
                self.finished = true;
                return Ok(());
            }
            let view = guard.as_mut().expect("the session id was checked");
            view.finishing = true;
            let mut export = Export::with_leave(&view.permanent, !view.left_screen);
            if view.hyperlink_restore_pending {
                let mut bytes = super::ink::hyperlink("").into_bytes();
                bytes.append(&mut export.bytes);
                export.bytes = bytes;
            }
            self.export = Some(export);
        }
        // Keep the core mutex until the last native byte/flush. A concurrent
        // append cannot paint an overlay between leaving and exporting.
        self.export
            .as_mut()
            .expect("export was initialized")
            .drain(out)?;
        self.export = None;
        drop(guard.take());
        self.finished = true;
        Ok(())
    }

    fn drop_with_writer(&mut self, out: &mut dyn Write) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        let mut guard = match slot().try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "the session viewport is still painting during cleanup",
                ));
            }
        };
        self.finish_locked(out, &mut guard)
    }

    fn retain_failed_owner(&self) {
        // Drop can run while a panicking paint still holds the core mutex.
        // Never block that unwind, and never discard authoritative output to
        // make a failed cleanup look successful.
        let mut guard = match slot().try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        if let Some(view) = guard.as_mut().filter(|view| view.id == self.id) {
            view.finishing = true;
            view.painted = None;
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        #[cfg(windows)]
        {
            // The shared writer owns accepted but not yet flushed UTF-16.
            // Only that writer may complete the export; a fresh handle's
            // successful flush says nothing about the original writer's debt.
            if super::try_with_band_output(|out| self.drop_with_writer(out))
                .is_some_and(|result| result.is_ok())
            {
                return;
            }
            self.retain_failed_owner();
            if let Some(mut out) = super::encoding::ConsoleHandleWriter::open() {
                // Recover terminal modes only. The old writer may still owe a
                // prefix/suffix, so never drain or acknowledge its transcript
                // through this independently buffered handle.
                let _ = out.write_all(LEAVE).and_then(|()| out.flush());
            }
        }
        #[cfg(not(windows))]
        if self.drop_with_writer(&mut io::stdout()).is_err() {
            self.retain_failed_owner();
        }
    }
}

/// Commit rows before repainting, so an output failure never loses the model.
/// `false` means no session owns the screen and the caller should use its
/// ordinary line-oriented output path.
pub(crate) fn append(out: &mut dyn Write, rows: Vec<Line<'static>>, level: i8) -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    view.append(rows, level);
    view.repaint(out)?;
    Ok(true)
}

/// Commit permanent output while an internal modal owns the native screen.
/// No writer is acquired and no paint occurs; the next ordinary paint derives
/// its visible history from these retained rows and the latest overlay.
pub(crate) fn append_deferred(rows: Vec<Line<'static>>, level: i8) -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    view.append(rows, level);
    Ok(true)
}

/// Replace the transient frame. Caret coordinates refer to its input rows;
/// reflow and clipping map them into the visible physical screen.
pub(crate) fn paint(
    out: &mut dyn Write,
    rows: Vec<Line<'static>>,
    caret: Option<(u16, usize)>,
    width: u16,
    height: u16,
    level: i8,
) -> io::Result<bool> {
    paint_with_links(out, rows, caret, width, height, level, &[])
}

/// Regions are already gated by the frame's terminal-support decision.
pub(crate) fn paint_with_links(
    out: &mut dyn Write,
    rows: Vec<Line<'static>>,
    caret: Option<(u16, usize)>,
    width: u16,
    height: u16,
    level: i8,
    links: &[super::ui::Hyperlink],
) -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    view.set_overlay_with_links(rows, caret, width, height, level, links);
    view.repaint(out)?;
    Ok(true)
}

/// Paint a growing document followed by a bottom dock. `body_rows` counts
/// logical rows, before terminal wrapping; input and status never enter history.
pub(crate) fn paint_document(
    out: &mut dyn Write,
    rows: Vec<Line<'static>>,
    body_rows: usize,
    caret: Option<(u16, usize)>,
    width: u16,
    height: u16,
    level: i8,
) -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    view.set_document(rows, body_rows, caret, width, height, level);
    view.repaint(out)?;
    Ok(true)
}

/// Preserve a reader's live source position when the host commits that same
/// canonical document as permanent rows immediately after removing its frame.
pub(crate) fn prepare_document_commit() {
    if let Some(view) = lock_slot().as_mut() {
        view.prepare_document_commit();
    }
}

/// A finished turn can be followed by its answer, an error, or cancellation.
/// Park the source anchor until the host identifies the actual final text.
pub(crate) fn finish_document_deferred(text: &str) -> io::Result<()> {
    let mut guard = lock_slot();
    if let Some(view) = guard.as_mut() {
        view.ensure_open()?;
        view.finish_document(text);
    }
    Ok(())
}

pub(crate) fn prepare_finished_document(text: &str) {
    if let Some(view) = lock_slot().as_mut() {
        view.prepare_finished_document(text);
    }
}

pub(crate) fn clear_overlay(out: &mut dyn Write) -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    view.clear_overlay();
    view.repaint(out)?;
    Ok(true)
}

/// Forget the cached transient frame without touching an internal modal's
/// native pixels. An ordinary paint later restores the current model.
pub(crate) fn clear_overlay_deferred() -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    view.clear_overlay();
    Ok(true)
}

/// Scroll document rows: positive is older, negative is newer. The input/status
/// dock stays visible while both committed and streaming prose can be reviewed.
pub(crate) fn page(out: &mut dyn Write, delta: isize) -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    view.page(delta);
    view.repaint(out)?;
    Ok(true)
}

pub(crate) fn resume_latest(out: &mut dyn Write) -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    view.review = None;
    view.review_overlay = false;
    view.finished_review = None;
    view.repaint(out)?;
    Ok(true)
}

/// Explicitly hand the primary screen to an external terminal application.
/// The session still owns its model and accepts commits while painting pauses.
/// This is only for a real handoff, never for an ordinary prompt/turn boundary.
pub(crate) fn suspend(out: &mut dyn Write) -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    if view.suspended && view.left_screen {
        return Ok(true);
    }
    view.suspended = true;
    view.painted = None;
    if view.hyperlink_restore_pending {
        out.write_all(super::ink::hyperlink("").as_bytes())?;
    }
    out.write_all(LEAVE)?;
    view.left_screen = true;
    out.flush()?;
    view.hyperlink_restore_pending = false;
    Ok(true)
}

/// Return from an explicit external terminal handoff and redraw owned UTF-8.
pub(crate) fn resume(out: &mut dyn Write, width: u16, height: u16) -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    let changed = view.width != width.max(1) || view.height != height.max(1);
    view.width = width.max(1);
    view.height = height.max(1);
    if !view.suspended {
        if changed {
            view.repaint(out)?;
        }
        return Ok(true);
    }
    view.left_screen = false;
    view.painted = None;
    let result = out.write_all(ENTER).and_then(|()| {
        view.suspended = false;
        view.repaint(out)
    });
    if let Err(error) = result {
        view.suspended = true;
        if out.write_all(LEAVE).and_then(|()| out.flush()).is_ok() {
            view.left_screen = true;
        }
        return Err(error);
    }
    Ok(true)
}

struct PermanentRow {
    line: Line<'static>,
    level: i8,
}

/// A position in the authoritative text, independent of terminal dimensions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct SourcePosition {
    line: usize,
    grapheme: usize,
}

struct PhysicalRow {
    line: Line<'static>,
    level: i8,
    source: SourcePosition,
    source_column: usize,
    links: Vec<LinkRun>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LinkRun {
    start: usize,
    end: usize,
    url: String,
}

#[derive(Default)]
struct WrapCache {
    width: u16,
    source_rows: usize,
    rows: Vec<PhysicalRow>,
}

#[derive(Default)]
struct Overlay {
    rows: Vec<Line<'static>>,
    body_rows: usize,
    links: Vec<super::ui::Hyperlink>,
    caret: Option<(u16, usize)>,
    level: i8,
    wrapped: WrapCache,
}

/// Only frames whose final flush succeeded describe the native screen. Row
/// bodies include their styles and erase command, so style-only changes and
/// newly empty rows receive the same comparison as text changes.
///
/// `source` mirrors `rows` with the `(level, line, links)` each body was encoded
/// from, so a repaint can reuse the encoded body of any row whose source is
/// unchanged instead of re-encoding every row on every frame (the streaming
/// case: history rows are static while only the overlay tail moves).
struct PaintCache {
    width: u16,
    height: u16,
    rows: Vec<Vec<u8>>,
    source: Vec<Option<(i8, Line<'static>, Vec<LinkRun>)>>,
    caret: Option<(u16, usize)>,
}

struct Viewport {
    id: u64,
    width: u16,
    height: u16,
    permanent: Vec<PermanentRow>,
    wrapped: WrapCache,
    overlay: Overlay,
    painted: Option<PaintCache>,
    hyperlink_restore_pending: bool,
    review: Option<SourcePosition>,
    /// A review anchor can live in permanent history or in the current live
    /// document overlay. Keeping the owner beside the source position avoids
    /// collisions when both documents use line zero.
    review_overlay: bool,
    /// Session-wide so the busy-to-idle handoff keeps the same document origin.
    /// Legacy standalone overlays retain their caret-first clipping contract.
    document_flow: bool,
    finished_review: Option<(String, SourcePosition)>,
    suspended: bool,
    left_screen: bool,
    finishing: bool,
}

impl Viewport {
    fn new(id: u64, width: u16, height: u16) -> Self {
        Self {
            id,
            width: width.max(1),
            height: height.max(1),
            permanent: Vec::new(),
            wrapped: WrapCache::default(),
            overlay: Overlay::default(),
            painted: None,
            hyperlink_restore_pending: false,
            review: None,
            review_overlay: false,
            document_flow: false,
            finished_review: None,
            suspended: false,
            left_screen: false,
            finishing: false,
        }
    }

    fn active(&self) -> bool {
        !self.suspended && !self.finishing
    }

    fn ensure_open(&self) -> io::Result<()> {
        if self.finishing {
            Err(io::Error::other(
                "the session viewport is finishing its transcript export",
            ))
        } else {
            Ok(())
        }
    }

    fn append(&mut self, rows: Vec<Line<'static>>, level: i8) {
        self.permanent
            .extend(rows.into_iter().map(|line| PermanentRow { line, level }));
    }

    fn prepare_document_commit(&mut self) {
        if self.review_overlay
            && let Some(anchor) = self.review.as_mut()
        {
            anchor.line += self.permanent.len();
            self.review_overlay = false;
        }
    }

    fn finish_document(&mut self, text: &str) {
        self.finished_review = self
            .review
            .filter(|_| self.review_overlay)
            .map(|anchor| (text.to_owned(), anchor));
        self.clear_overlay();
    }

    fn prepare_finished_document(&mut self, text: &str) {
        if let Some((expected, mut anchor)) = self.finished_review.take()
            && expected == text
        {
            anchor.line += self.permanent.len();
            self.review = Some(anchor);
            self.review_overlay = false;
        }
    }

    fn clear_live_review(&mut self) {
        if self.review_overlay {
            // A discarded reasoning segment has no equivalent permanent body.
            // Stay at its history boundary rather than following new tokens.
            self.review = self.wrapped.rows.last().map(|row| row.source);
            self.review_overlay = false;
        }
    }

    fn clear_overlay(&mut self) {
        self.clear_live_review();
        self.overlay = Overlay::default();
    }

    fn set_document(
        &mut self,
        rows: Vec<Line<'static>>,
        body_rows: usize,
        caret: Option<(u16, usize)>,
        width: u16,
        height: u16,
        level: i8,
    ) {
        if !self.document_flow {
            self.wrapped = WrapCache::default();
        }
        // Temporarily detach the boundary: ordinary overlays replace documents,
        // whereas streaming paints extend the same source coordinates.
        self.overlay.body_rows = 0;
        self.set_overlay_with_links(rows, caret, width, height, level, &[]);
        self.document_flow = true;
        self.overlay.body_rows = body_rows.min(self.overlay.rows.len());
        if self.overlay.body_rows == 0 {
            self.clear_live_review();
        }
    }

    #[cfg(test)]
    fn set_overlay(
        &mut self,
        rows: Vec<Line<'static>>,
        caret: Option<(u16, usize)>,
        width: u16,
        height: u16,
        level: i8,
    ) {
        self.set_overlay_with_links(rows, caret, width, height, level, &[]);
    }

    fn set_overlay_with_links(
        &mut self,
        rows: Vec<Line<'static>>,
        caret: Option<(u16, usize)>,
        width: u16,
        height: u16,
        level: i8,
        links: &[super::ui::Hyperlink],
    ) {
        self.finished_review = None;
        if self.overlay.body_rows > 0 {
            self.clear_live_review();
        }
        self.overlay.body_rows = 0;
        let width = width.max(1);
        let shared_prefix = if self.overlay.level == level
            && self.overlay.wrapped.width == width
            && self.overlay.links == links
        {
            self.overlay
                .rows
                .iter()
                .zip(&rows)
                .take_while(|(old, new)| old == new)
                .count()
        } else {
            0
        };
        if shared_prefix == 0 {
            self.overlay.wrapped = WrapCache::default();
        } else {
            // Wrapped rows are ordered by their source line. Keep only the
            // cached prefix proven identical above; the last live line is
            // commonly extended on each token and must be wrapped again.
            let retained = self
                .overlay
                .wrapped
                .rows
                .partition_point(|row| row.source.line < shared_prefix);
            self.overlay.wrapped.rows.truncate(retained);
            self.overlay.wrapped.source_rows = self.overlay.wrapped.source_rows.min(shared_prefix);
        }
        self.width = width;
        self.height = height.max(1);
        self.overlay.rows = rows;
        links.clone_into(&mut self.overlay.links);
        self.overlay.caret = caret;
        self.overlay.level = level;
    }

    fn ensure_wrapped(&mut self) {
        if self.wrapped.width != self.width {
            self.wrapped = WrapCache {
                width: self.width,
                ..WrapCache::default()
            };
        }
        // Appending a tool row does not clone or rewrap earlier history. Token
        // deltas only replace the overlay, so they reuse this cache entirely.
        for (index, row) in self
            .permanent
            .iter()
            .enumerate()
            .skip(self.wrapped.source_rows)
        {
            if self.document_flow {
                wrap_document_line(
                    &row.line,
                    index,
                    self.width,
                    row.level,
                    &mut self.wrapped.rows,
                );
            } else {
                wrap_line(
                    &row.line,
                    index,
                    self.width,
                    row.level,
                    &mut self.wrapped.rows,
                );
            }
        }
        self.wrapped.source_rows = self.permanent.len();

        if self.overlay.wrapped.width != self.width {
            self.overlay.wrapped = WrapCache {
                width: self.width,
                ..WrapCache::default()
            };
        }
        for (index, row) in self
            .overlay
            .rows
            .iter()
            .enumerate()
            .skip(self.overlay.wrapped.source_rows)
        {
            let first_row = self.overlay.wrapped.rows.len();
            if self.document_flow && index < self.overlay.body_rows {
                wrap_document_line(
                    row,
                    index,
                    self.width,
                    self.overlay.level,
                    &mut self.overlay.wrapped.rows,
                );
            } else {
                wrap_line(
                    row,
                    index,
                    self.width,
                    self.overlay.level,
                    &mut self.overlay.wrapped.rows,
                );
            }
            for physical in &mut self.overlay.wrapped.rows[first_row..] {
                let start = physical.source_column;
                let end = start + physical.line.width();
                physical.links = self
                    .overlay
                    .links
                    .iter()
                    .filter(|link| usize::from(link.row) == physical.source.line)
                    .filter_map(|link| {
                        let from = usize::from(link.start).max(start);
                        let to = usize::from(link.end).min(end);
                        (from < to).then(|| LinkRun {
                            start: from - start,
                            end: to - start,
                            url: link.url.clone(),
                        })
                    })
                    .collect();
            }
        }
        self.overlay.wrapped.source_rows = self.overlay.rows.len();
    }

    fn review_top(&self) -> usize {
        let Some(anchor) = self.review else {
            return self.document_len().saturating_sub(self.document_room());
        };
        if self.review_overlay {
            self.wrapped.rows.len()
                + self
                    .overlay
                    .wrapped
                    .rows
                    .partition_point(|row| row.source <= anchor)
                    .saturating_sub(1)
        } else {
            self.wrapped
                .rows
                .partition_point(|row| row.source <= anchor)
                .saturating_sub(1)
        }
    }

    fn page(&mut self, delta: isize) {
        self.ensure_wrapped();
        if delta == 0 {
            return;
        }
        // A keypress during the final host handoff supersedes its parked
        // position; publishing the answer must never undo that navigation.
        self.finished_review = None;
        if self.document_flow && self.document_room() == 0 {
            return;
        }
        let permanent_rows = self.wrapped.rows.len();
        let latest = self.document_len().saturating_sub(self.document_room());
        // There is nothing to review when the whole document fits. In
        // particular PgUp on an empty prompt must not hide its input caret.
        if self.document_flow && latest == 0 && self.review.is_none() {
            return;
        }
        let top = self.review_top();
        let next = if delta >= 0 {
            top.saturating_sub(delta.unsigned_abs())
        } else {
            top.saturating_add(delta.unsigned_abs()).min(latest)
        };
        // Standalone legacy frames hide their overlay to reveal short history.
        // Document sessions already reserve a separate dock, so only actual
        // overflow enters review mode.
        if next < latest || (!self.document_flow && delta > 0) {
            if next < permanent_rows {
                self.review = self.wrapped.rows.get(next).map(|row| row.source);
                self.review_overlay = false;
            } else {
                self.review = self
                    .overlay
                    .wrapped
                    .rows
                    .get(next - permanent_rows)
                    .map(|row| row.source);
                self.review_overlay = self.review.is_some();
            }
        } else {
            self.review = None;
            self.review_overlay = false;
        }
    }

    fn overlay_caret(&self) -> Option<(u16, usize)> {
        let (column, source_line) = self.overlay.caret?;
        let source_line = source_line.min(self.overlay.rows.len().checked_sub(1)?);
        let mut target = None;
        for (index, row) in self.overlay.wrapped.rows.iter().enumerate() {
            if row.source.line == source_line {
                if target.is_none() || row.source_column <= usize::from(column) {
                    target = Some((
                        usize::from(column)
                            .saturating_sub(row.source_column)
                            .min(usize::from(self.width - 1)) as u16,
                        index,
                    ));
                } else {
                    break;
                }
            }
        }
        target
    }

    fn overlay_window(&self) -> (usize, usize) {
        let height = usize::from(self.height);
        let overlay = &self.overlay.wrapped.rows;
        let caret = self.overlay_caret();
        let mut overlay_start = overlay.len().saturating_sub(height);
        if let Some((_, row)) = caret
            && row < overlay_start
        {
            overlay_start = row;
        }
        if self.document_flow {
            overlay_start = overlay_start.max(self.body_physical_rows());
        }
        let overlay_end = overlay_start.saturating_add(height).min(overlay.len());
        (overlay_start, overlay_end)
    }

    fn overlay_origin(&self) -> Option<u16> {
        if !self.active()
            || (!self.document_flow && self.review.is_some())
            || self.overlay.wrapped.rows.is_empty()
        {
            return None;
        }
        let (start, end) = self.overlay_window();
        (start < end).then_some(self.height - (end - start) as u16)
    }

    fn body_physical_rows(&self) -> usize {
        self.overlay
            .wrapped
            .rows
            .partition_point(|row| row.source.line < self.overlay.body_rows)
    }

    fn document_len(&self) -> usize {
        self.wrapped.rows.len()
            + if self.document_flow {
                self.body_physical_rows()
            } else {
                0
            }
    }

    fn document_room(&self) -> usize {
        let height = usize::from(self.height);
        if self.document_flow {
            let (start, end) = self.overlay_window();
            height.saturating_sub(end - start)
        } else {
            height
        }
    }

    fn document_visible_rows(&self) -> (Vec<Option<&PhysicalRow>>, Option<(u16, usize)>) {
        let height = usize::from(self.height);
        let (dock_start, dock_end) = self.overlay_window();
        let room = height.saturating_sub(dock_end - dock_start);
        let body = self.body_physical_rows();
        let start = self.review_top();
        let mut rows: Vec<_> = self
            .wrapped
            .rows
            .iter()
            .chain(self.overlay.wrapped.rows[..body].iter())
            .skip(start)
            .take(room)
            .map(Some)
            .collect();
        // Short conversations begin at the top; unused space sits before the
        // bottom dock instead of pushing the whole conversation downward.
        rows.resize(room, None);
        rows.extend(
            self.overlay.wrapped.rows[dock_start..dock_end]
                .iter()
                .map(Some),
        );
        let caret = self.overlay_caret().and_then(|(column, row)| {
            (self.review.is_none() && (dock_start..dock_end).contains(&row))
                .then_some((column, room + row.saturating_sub(dock_start)))
        });
        (rows, caret)
    }

    fn visible_rows(&self) -> (Vec<Option<&PhysicalRow>>, Option<(u16, usize)>) {
        if self.document_flow {
            return self.document_visible_rows();
        }
        let height = usize::from(self.height);
        if self.review.is_some() {
            return (
                self.wrapped
                    .rows
                    .iter()
                    .skip(self.review_top())
                    .take(height)
                    .map(Some)
                    .collect(),
                None,
            );
        }
        let overlay = &self.overlay.wrapped.rows;
        let caret = self.overlay_caret();
        let (overlay_start, overlay_end) = self.overlay_window();
        let overlay_count = overlay_end - overlay_start;
        let history_start = self
            .wrapped
            .rows
            .len()
            .saturating_sub(height - overlay_count);
        let history_count = self.wrapped.rows.len() - history_start;
        let leading_blanks = height - overlay_count - history_count;
        let mut rows = vec![None; leading_blanks];
        rows.extend(self.wrapped.rows[history_start..].iter().map(Some));
        rows.extend(overlay[overlay_start..overlay_end].iter().map(Some));
        let caret = caret.and_then(|(column, row)| {
            (overlay_start..overlay_end)
                .contains(&row)
                .then_some((column, leading_blanks + history_count + row - overlay_start))
        });
        (rows, caret)
    }

    fn repaint(&mut self, out: &mut dyn Write) -> io::Result<()> {
        self.ensure_wrapped();
        if !self.active() {
            return Ok(());
        }
        let (rows, caret) = self.visible_rows();
        let caret = caret.map(|(column, row)| {
            (
                column.min(self.width - 1),
                row.min(usize::from(self.height - 1)),
            )
        });
        let height = usize::from(self.height);
        let previous = self
            .painted
            .as_ref()
            .filter(|painted| painted.width == self.width && painted.height == self.height);
        // Phase 1: which rows are source-identical to the cached frame?
        // (Immutable pass: `rows` still borrows `self` here.)
        let unchanged: Vec<bool> = (0..height)
            .map(|index| {
                let Some(painted) = previous else {
                    return false;
                };
                let before = painted.source.get(index).and_then(|entry| entry.as_ref());
                match (before, rows.get(index).and_then(|row| *row)) {
                    (Some((level, line, links)), Some(row)) => {
                        *level == row.level && *line == row.line && *links == row.links
                    }
                    (None, None) => true,
                    _ => false,
                }
            })
            .collect();
        // Phase 2: encode only changed rows; reuse cached bodies verbatim
        // for the rest. Unchanged source snapshots are filled in phase 3.
        let mut encoded_rows = Vec::with_capacity(height);
        let mut source_rows = Vec::with_capacity(height);
        for index in 0..height {
            if unchanged[index] {
                encoded_rows.push(
                    previous.expect("unchanged implies a previous cache").rows[index].clone(),
                );
                source_rows.push(None);
                continue;
            }
            let current = rows.get(index).and_then(|row| *row);
            let mut body = b"\x1b[0m".to_vec();
            if let Some(row) = current {
                if let Some(style) = super::ui::ansi_at(row.level, row.line.style) {
                    body.write_all(style.as_bytes())?;
                }
                body.write_all(b"\x1b[2K")?;
                write_linked_line(row, &mut body)?;
                body.write_all(b"\x1b[0m")?;
                source_rows.push(Some((row.level, row.line.clone(), row.links.clone())));
            } else {
                body.write_all(b"\x1b[2K")?;
                source_rows.push(None);
            }
            encoded_rows.push(body);
        }
        let changed: Vec<_> = encoded_rows
            .iter()
            .enumerate()
            .filter(|(index, body)| {
                previous.is_none_or(|painted| painted.rows.get(*index) != Some(*body))
            })
            .collect();
        if changed.is_empty() && previous.is_some_and(|painted| painted.caret == caret) {
            // Nothing to repaint, but the caret is re-asserted EVERY frame:
            // other painters (LiveBand, modals, the inline renderer) and
            // terminal focus changes can move or hide it behind this
            // painter's back, and the previous early return assumed the
            // terminal still showed exactly what this cache last wrote —
            // the root of the duplicate/stale-caret reports. The sequence
            // is a handful of bytes, so the tick cost is negligible.
            let mut frame = Vec::new();
            frame.write_all(b"\x1b[?2026h")?;
            match caret {
                Some((column, row)) => {
                    write!(frame, "\x1b[{};{}H\x1b[?25h", row + 1, column + 1)?;
                }
                None => frame.write_all(b"\x1b[?25l")?,
            }
            frame.write_all(b"\x1b[?2026l")?;
            if let Err(error) = out.write_all(&frame).and_then(|()| out.flush()) {
                self.painted = None;
                return Err(error);
            }
            return Ok(());
        }
        // Phase 3: the frame will be written, so the previous cache can be
        // taken now (`rows` is dead) and its unchanged source snapshots moved
        // into the next cache instead of being re-cloned.
        if previous.is_some() {
            let mut cache = self.painted.take().expect("previous implies a cache");
            for index in 0..height {
                if unchanged[index] {
                    source_rows[index] = cache.source[index].take();
                }
            }
        }

        // Disable wrapping while replacing rows with absolute cursor moves.
        // Only changed rows need native output; repainting an unchanged frame
        // on every timer tick can otherwise fill a PTY's unread output pipe.
        // Buffer everything before touching the native writer so styled cells
        // still reach it through one write_all and one flush.
        let mut frame = Vec::new();
        // Synchronized output (?2026): the terminal buffers the whole frame
        // and presents it atomically, so a repaint never shows a half-old /
        // half-new screen (or a caret mid-jump). The inline renderer
        // already relies on this mode on this host; unsupported terminals
        // ignore the unknown private mode.
        frame.write_all(b"\x1b[?2026h")?;
        if self.hyperlink_restore_pending {
            // A previous short write may have stopped between an OSC 8 open
            // and close. Reset before painting even a link-free replacement.
            frame.write_all(super::ink::hyperlink("").as_bytes())?;
        }
        let changed_empty = changed.is_empty();
        if !changed_empty {
            frame.write_all(b"\x1b[?25l\x1b[?7l")?;
            for (index, body) in changed {
                write!(frame, "\x1b[{};1H", index + 1)?;
                frame.write_all(body)?;
            }
            frame.write_all(b"\x1b[?7h")?;
        }
        if let Some((column, row)) = caret {
            write!(frame, "\x1b[{};{}H\x1b[?25h", row + 1, column + 1)?;
        } else if changed_empty {
            // No caret this frame and nothing was painted (the ?25l above
            // only rides along with row writes): hide explicitly so a
            // caret from the previous frame cannot linger.
            frame.write_all(b"\x1b[?25l")?;
        }
        frame.write_all(b"\x1b[?2026l")?;
        self.hyperlink_restore_pending |= !self.overlay.links.is_empty();
        if let Err(error) = out.write_all(&frame).and_then(|()| out.flush()) {
            // A short write or failed flush may have changed any native row.
            // Retain the model and force a complete repaint on the next try.
            self.painted = None;
            return Err(error);
        }
        self.hyperlink_restore_pending = false;
        self.painted = Some(PaintCache {
            width: self.width,
            height: self.height,
            rows: encoded_rows,
            source: source_rows,
            caret,
        });
        Ok(())
    }
}

fn write_linked_line(row: &PhysicalRow, out: &mut dyn Write) -> io::Result<()> {
    if row.links.is_empty() {
        return super::write_styled_line(&row.line, row.level, out);
    }
    let mut column = 0;
    let mut current_link = None;
    let mut pending = String::new();
    let mut pending_style = row.line.style;
    let flush = |pending: &mut String, style, out: &mut dyn Write| {
        if pending.is_empty() {
            return Ok(());
        }
        super::write_styled_line(
            &Line::styled(std::mem::take(pending), style),
            row.level,
            out,
        )
    };
    for glyph in row
        .line
        .spans
        .iter()
        .flat_map(|span| span.styled_graphemes(row.line.style))
    {
        let link = row
            .links
            .iter()
            .find(|link| (link.start..link.end).contains(&column))
            .map(|link| link.url.as_str());
        if link != current_link || glyph.style != pending_style {
            flush(&mut pending, pending_style, out)?;
            if link != current_link {
                if current_link.is_some() {
                    out.write_all(super::ink::hyperlink("").as_bytes())?;
                }
                if let Some(url) = link {
                    out.write_all(super::ink::hyperlink(url).as_bytes())?;
                }
                current_link = link;
            }
            pending_style = glyph.style;
        }
        pending.push_str(glyph.symbol);
        column += super::band_width(glyph.symbol);
    }
    flush(&mut pending, pending_style, out)?;
    if current_link.is_some() {
        out.write_all(super::ink::hyperlink("").as_bytes())?;
    }
    Ok(())
}

/// Give the conversation a reading column while keeping its source rows intact.
/// The dock and dialogs continue to use the terminal's complete width. Soft
/// continuations retain the message gutter, and prose breaks between words.
fn wrap_document_line(
    line: &Line<'static>,
    source_line: usize,
    width: u16,
    level: i8,
    rows: &mut Vec<PhysicalRow>,
) {
    if width < 72 {
        wrap_line(line, source_line, width, level, rows);
        return;
    }
    let inset = 2;
    let reading_width = usize::from(width).saturating_sub(inset * 2).min(104);
    let prefix = line.spans.first().filter(|span| {
        let text = span.content.as_ref();
        text.len() <= 12
            && (matches!(text.trim(), "❯" | "●" | "·" | "┆")
                || (!text.is_empty() && text.chars().all(|c| c == ' ')))
    });
    let prefix_width = prefix.map_or(0, Span::width);
    let prefix_glyphs = prefix.map_or(0, |span| span.styled_graphemes(line.style).count());
    let room = reading_width.saturating_sub(prefix_width).max(1);
    let repeat_rail = prefix.is_some_and(|span| span.content.contains('┆'));
    let literal = line.style.bg.is_some() || line.spans.iter().any(|span| span.style.bg.is_some());
    let mut source_column = 0;
    let glyphs: Vec<_> = line
        .spans
        .iter()
        .flat_map(|span| span.styled_graphemes(line.style))
        .enumerate()
        .filter_map(|(grapheme, glyph)| {
            if glyph.symbol.chars().any(char::is_control) {
                return None;
            }
            let column = source_column;
            let cells = super::band_width(glyph.symbol);
            source_column += cells;
            Some((glyph, grapheme, column, cells))
        })
        .skip(prefix_glyphs)
        .collect();
    let mut at = 0;
    loop {
        let mut end = at;
        let mut cells = 0;
        while let Some((_, _, _, glyph_width)) = glyphs.get(end) {
            let painted = (*glyph_width).min(room);
            if end > at && cells + painted > room {
                break;
            }
            cells += painted;
            end += 1;
        }
        if !literal && end < glyphs.len() {
            if let Some(gap) = (at..end).rev().find(|&i| glyphs[i].0.symbol == " ")
                && gap > at
            {
                end = gap + 1;
            }
        }
        let mut spans = vec![Span::raw(" ".repeat(inset))];
        if let Some(prefix) = prefix {
            spans.push(if at == 0 || repeat_rail {
                prefix.clone()
            } else {
                Span::raw(" ".repeat(prefix_width))
            });
        }
        for (glyph, _, _, glyph_width) in &glyphs[at..end] {
            let text = if *glyph_width > room {
                " "
            } else {
                glyph.symbol
            };
            if let Some(previous) = spans.last_mut().filter(|span| span.style == glyph.style) {
                previous.content.to_mut().push_str(text);
            } else {
                spans.push(Span::styled(text.to_owned(), glyph.style));
            }
        }
        let (grapheme, column) = if at == 0 {
            (0, 0)
        } else {
            (glyphs[at].1, glyphs[at].2)
        };
        let mut wrapped = Line::from(spans);
        wrapped.style = line.style;
        // Code backgrounds belong to the displayed code cells. Setting a
        // native row background before erase-to-EOL paints a full-screen slab
        // beyond the reading column, even when the code itself is short.
        wrapped.style.bg = None;
        wrapped.alignment = line.alignment;
        rows.push(PhysicalRow {
            line: wrapped,
            level,
            source: SourcePosition {
                line: source_line,
                grapheme,
            },
            source_column: column,
            links: Vec::new(),
        });
        if end == glyphs.len() {
            break;
        }
        at = end;
    }
}

/// Hard-wrap grapheme clusters, preserving their patched span/line styles.
/// Original rows remain authoritative; even an unrenderable two-cell cluster
/// in a one-column console is retained for a later resize and final export.
fn wrap_printable_ascii(
    line: &Line<'static>,
    source_line: usize,
    width: u16,
    level: i8,
    rows: &mut Vec<PhysicalRow>,
) -> bool {
    if !line.spans.iter().all(|span| {
        span.content
            .bytes()
            .all(|byte| (b' '..=b'~').contains(&byte))
    }) {
        return false;
    }
    let room = usize::from(width.max(1));
    let new_row = |source_column| PhysicalRow {
        line: Line {
            style: line.style,
            alignment: line.alignment,
            ..Line::default()
        },
        level,
        source: SourcePosition {
            line: source_line,
            grapheme: source_column,
        },
        source_column,
        links: Vec::new(),
    };
    rows.push(new_row(0));
    let mut cells = 0;
    let mut source_offset = 0;
    for span in &line.spans {
        let mut offset = 0;
        while offset < span.content.len() {
            if cells == room {
                rows.push(new_row(source_offset));
                cells = 0;
            }
            let count = (span.content.len() - offset).min(room - cells);
            rows.last_mut()
                .expect("the first ASCII row was allocated")
                .line
                .spans
                .push(Span::styled(
                    span.content[offset..offset + count].to_owned(),
                    line.style.patch(span.style),
                ));
            offset += count;
            source_offset += count;
            cells += count;
        }
    }
    true
}

fn wrap_line(
    line: &Line<'static>,
    source_line: usize,
    width: u16,
    level: i8,
    rows: &mut Vec<PhysicalRow>,
) {
    if wrap_printable_ascii(line, source_line, width, level, rows) {
        return;
    }
    let room = usize::from(width.max(1));
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cells = 0;
    let mut source_cells = 0;
    let mut start_grapheme = 0;
    let mut start_column = 0;
    let mut grapheme_count = 0;
    let first_row = rows.len();
    let mut previous_source_end = None;
    for (span_index, glyph) in line
        .spans
        .iter()
        .enumerate()
        .flat_map(|(span_index, span)| {
            span.styled_graphemes(line.style)
                .map(move |glyph| (span_index, glyph))
        })
    {
        let glyph_index = grapheme_count;
        grapheme_count += 1;
        // Line inputs should already be terminal-safe. Never let an embedded
        // control byte turn an absolute viewport paint into cursor movement.
        if glyph.symbol.chars().any(char::is_control) {
            continue;
        }
        let source_width = super::band_width(glyph.symbol);
        let glyph_width = source_width.min(room);
        if !spans.is_empty() && cells + glyph_width > room {
            let mut wrapped = Line::from(std::mem::take(&mut spans));
            wrapped.style = line.style;
            wrapped.alignment = line.alignment;
            rows.push(PhysicalRow {
                line: wrapped,
                level,
                source: SourcePosition {
                    line: source_line,
                    grapheme: start_grapheme,
                },
                source_column: start_column,
                links: Vec::new(),
            });
            cells = 0;
            start_grapheme = glyph_index;
            start_column = source_cells;
        }
        let symbol = if source_width > room {
            " "
        } else {
            glyph.symbol
        };
        if previous_source_end == Some((span_index, glyph.symbol.as_ptr() as usize))
            && let Some(previous) = spans.last_mut()
            && previous.style == glyph.style
        {
            previous.content.to_mut().push_str(symbol);
        } else {
            spans.push(Span::styled(symbol.to_owned(), glyph.style));
        }
        previous_source_end = Some((
            span_index,
            glyph.symbol.as_ptr() as usize + glyph.symbol.len(),
        ));
        cells += glyph_width;
        source_cells += source_width;
    }
    if !spans.is_empty() || rows.len() == first_row {
        let mut wrapped = Line::from(spans);
        wrapped.style = line.style;
        wrapped.alignment = line.alignment;
        rows.push(PhysicalRow {
            line: wrapped,
            level,
            source: SourcePosition {
                line: source_line,
                grapheme: start_grapheme,
            },
            source_column: start_column,
            links: Vec::new(),
        });
    }
}

struct Export {
    bytes: Vec<u8>,
    written: usize,
}

impl Export {
    #[cfg(test)]
    fn new(rows: &[PermanentRow]) -> Self {
        Self::with_leave(rows, true)
    }

    fn with_leave(rows: &[PermanentRow], leave: bool) -> Self {
        let mut bytes = if leave { LEAVE.to_vec() } else { Vec::new() };
        for row in rows {
            // Writing to Vec is infallible. Export the original UTF-8 rows,
            // including glyphs too wide for the last alternate-screen size.
            super::write_styled_line(&row.line, row.level, &mut bytes)
                .expect("Vec writes cannot fail");
            bytes.extend_from_slice(b"\r\n");
        }
        Self { bytes, written: 0 }
    }

    fn drain(&mut self, out: &mut dyn Write) -> io::Result<()> {
        while self.written < self.bytes.len() {
            match out.write(&self.bytes[self.written..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "session transcript export made no progress",
                    ));
                }
                Ok(count) => self.written += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use ratatui::style::{Color, Modifier, Style};

    fn reference_wrap_line(
        line: &Line<'static>,
        source_line: usize,
        width: u16,
        level: i8,
    ) -> Vec<PhysicalRow> {
        let room = usize::from(width.max(1));
        let mut rows = Vec::new();
        let mut spans = Vec::new();
        let mut cells = 0;
        let mut source_cells = 0;
        let mut start_grapheme = 0;
        let mut start_column = 0;
        let mut grapheme_count = 0;
        for glyph in line
            .spans
            .iter()
            .flat_map(|span| span.styled_graphemes(line.style))
        {
            let glyph_index = grapheme_count;
            grapheme_count += 1;
            if glyph.symbol.chars().any(char::is_control) {
                continue;
            }
            let source_width = super::super::band_width(glyph.symbol);
            let glyph_width = source_width.min(room);
            if !spans.is_empty() && cells + glyph_width > room {
                let mut wrapped = Line::from(std::mem::take(&mut spans));
                wrapped.style = line.style;
                wrapped.alignment = line.alignment;
                rows.push(PhysicalRow {
                    line: wrapped,
                    level,
                    source: SourcePosition {
                        line: source_line,
                        grapheme: start_grapheme,
                    },
                    source_column: start_column,
                    links: Vec::new(),
                });
                cells = 0;
                start_grapheme = glyph_index;
                start_column = source_cells;
            }
            let symbol = if source_width > room {
                " ".to_owned()
            } else {
                glyph.symbol.to_owned()
            };
            spans.push(Span::styled(symbol, glyph.style));
            cells += glyph_width;
            source_cells += source_width;
        }
        if !spans.is_empty() || rows.is_empty() {
            let mut wrapped = Line::from(spans);
            wrapped.style = line.style;
            wrapped.alignment = line.alignment;
            rows.push(PhysicalRow {
                line: wrapped,
                level,
                source: SourcePosition {
                    line: source_line,
                    grapheme: start_grapheme,
                },
                source_column: start_column,
                links: Vec::new(),
            });
        }
        rows
    }

    fn assert_same_wrapped_rows(actual: &[PhysicalRow], expected: &[PhysicalRow]) {
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected) {
            assert_eq!(actual.source, expected.source);
            assert_eq!(actual.source_column, expected.source_column);
            assert_eq!(actual.level, expected.level);
            assert_eq!(actual.line.style, expected.line.style);
            assert_eq!(actual.line.alignment, expected.line.alignment);
            assert_eq!(actual.line.to_string(), expected.line.to_string());
            let glyphs = |line: &Line<'_>| {
                line.styled_graphemes(line.style)
                    .map(|glyph| (glyph.symbol.to_owned(), glyph.style))
                    .collect::<Vec<_>>()
            };
            assert_eq!(glyphs(&actual.line), glyphs(&expected.line));
            assert!(actual.line.spans.len() <= expected.line.spans.len());
        }
    }

    fn wrap_test_style(index: u8) -> Style {
        match index {
            1 => Style::default().fg(Color::Cyan),
            2 => Style::default().add_modifier(Modifier::BOLD),
            3 => Style::default().remove_modifier(Modifier::BOLD),
            4 => Style::default().bg(Color::Blue),
            5 => Style::default().add_modifier(Modifier::ITALIC | Modifier::UNDERLINED),
            6 => Style::default().fg(Color::Reset),
            7 => Style::default().fg(Color::Rgb(20, 80, 160)),
            _ => Style::default(),
        }
    }

    const WRAP_ATOMS: &[&str] = &[
        "a",
        " ",
        "工具",
        "e\u{301}",
        "\u{301}",
        "👩‍💻",
        "👩🏽‍💻",
        "🇸🇬",
        "🇸",
        "🇬",
        "\u{200d}",
        "\u{fe0f}",
        "\u{1f3fd}",
        "\u{1100}",
        "\u{1161}",
        "\u{600}",
        "\r\n",
        "\t",
        "\0",
        "\x1b",
    ];

    proptest! {
        #[test]
        fn printable_ascii_wrap_matches_reference_with_styles_alignment_and_existing_rows(
            segments in prop::collection::vec(("[ -~]{0,256}", 0u8..8), 0..24),
            source_line in any::<usize>(),
            level in -1i8..4,
            base_style in 0u8..8,
            alignment in 0u8..4,
            extra_width in 0u16..200,
        ) {
            let mut line = Line::from(segments.into_iter().map(|(text, style)| {
                Span::styled(text, wrap_test_style(style))
            }).collect::<Vec<_>>()).style(wrap_test_style(base_style));
            line.alignment = match alignment {
                1 => Some(ratatui::layout::Alignment::Left),
                2 => Some(ratatui::layout::Alignment::Center),
                3 => Some(ratatui::layout::Alignment::Right),
                _ => None,
            };
            for width in [0, 1, 40, 80, 160, extra_width] {
                let expected = reference_wrap_line(&line, source_line, width, level);
                let mut actual = reference_wrap_line(&Line::raw("prefix"), 0, width, level);
                let prefix_count = actual.len();
                wrap_line(&line, source_line, width, level, &mut actual);
                assert_same_wrapped_rows(&actual[prefix_count..], &expected);
                assert_same_wrapped_rows(&actual[..prefix_count], &reference_wrap_line(&Line::raw("prefix"), 0, width, level));
            }
        }

        #[test]
        fn merged_wrap_matches_reference_graphemes_styles_and_source_positions(
            segments in prop::collection::vec(
                (prop::collection::vec(0usize..WRAP_ATOMS.len(), 0..24), 0u8..8),
                0..12,
            ),
            source_line in any::<usize>(),
            level in -1i8..4,
            base_style in 0u8..8,
            alignment in 0u8..4,
            extra_width in 0u16..200,
        ) {
            let spans = segments.into_iter().map(|(atoms, style)| {
                let text = atoms.into_iter().map(|index| WRAP_ATOMS[index]).collect::<String>();
                Span::styled(text, wrap_test_style(style))
            }).collect::<Vec<_>>();
            let mut line = Line::from(spans).style(wrap_test_style(base_style));
            line.alignment = match alignment {
                1 => Some(ratatui::layout::Alignment::Left),
                2 => Some(ratatui::layout::Alignment::Center),
                3 => Some(ratatui::layout::Alignment::Right),
                _ => None,
            };
            for width in [1, 40, 80, 160, extra_width] {
                let expected = reference_wrap_line(&line, source_line, width, level);
                let mut actual = Vec::new();
                wrap_line(&line, source_line, width, level, &mut actual);
                assert_same_wrapped_rows(&actual, &expected);
            }
        }
    }

    #[test]
    fn merged_wrap_preserves_separate_source_and_control_grapheme_boundaries() {
        for parts in [
            vec!["e", "\u{301}"],
            vec!["🇸", "🇬"],
            vec!["👩", "\u{200d}", "💻"],
            vec!["\u{1100}", "\u{1161}"],
            vec!["e\0\u{301}", "🇸\t🇬", "👩\x1b\u{200d}💻"],
        ] {
            let line = Line::from(parts.into_iter().map(Span::raw).collect::<Vec<_>>());
            for width in [0, 1, 2, 40, 80, 160] {
                let expected = reference_wrap_line(&line, 7, width, 3);
                let mut actual = Vec::new();
                wrap_line(&line, 7, width, 3, &mut actual);
                assert_same_wrapped_rows(&actual, &expected);
            }
        }
    }

    #[test]
    fn merged_wrap_retains_one_owned_text_buffer_per_uniform_physical_row() {
        let line = Line::from(Span::styled(
            "x".repeat(160 * 1024),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        let expected = reference_wrap_line(&line, 9, 160, 3);
        let mut actual = Vec::new();
        wrap_line(&line, 9, 160, 3, &mut actual);
        assert_same_wrapped_rows(&actual, &expected);
        let original_buffers = expected
            .iter()
            .map(|row| row.line.spans.len())
            .sum::<usize>();
        let merged_buffers = actual.iter().map(|row| row.line.spans.len()).sum::<usize>();
        assert_eq!(original_buffers, 160 * 1024);
        assert_eq!(merged_buffers, 1024);
        assert_eq!(original_buffers / merged_buffers, 160);
        for row in &actual {
            assert_eq!(row.line.spans.len(), 1);
            assert!(matches!(
                row.line.spans[0].content,
                std::borrow::Cow::Owned(_)
            ));
        }
    }

    #[test]
    #[ignore = "explicit local old/new wrapping latency measurement"]
    fn benchmark_merged_wrap_against_reference() {
        use std::{hint::black_box, time::Instant};

        let inputs = [
            (
                "uniform_ascii",
                Line::from(Span::raw("x".repeat(160 * 1024))),
            ),
            (
                "uniform_unicode",
                Line::from(Span::raw("工具 e\u{301} 👩🏽‍💻 🇸🇬 ".repeat(4096))),
            ),
            (
                "fragmented_styles",
                Line::from(
                    (0..1024)
                        .map(|index| {
                            Span::styled(
                                "工具 e\u{301} 👩🏽‍💻 🇸🇬 ".to_owned(),
                                wrap_test_style((index % 8) as u8),
                            )
                        })
                        .collect::<Vec<_>>(),
                ),
            ),
        ];
        for (name, line) in inputs {
            for width in [1, 40, 80, 160] {
                let expected = reference_wrap_line(&line, 9, width, 3);
                let mut actual = Vec::new();
                wrap_line(&line, 9, width, 3, &mut actual);
                assert_same_wrapped_rows(&actual, &expected);
                let original_spans = expected
                    .iter()
                    .map(|row| row.line.spans.len())
                    .sum::<usize>();
                let merged_spans = actual.iter().map(|row| row.line.spans.len()).sum::<usize>();
                let mut original_nanos = Vec::new();
                let mut merged_nanos = Vec::new();
                for sample in 0..11 {
                    for optimized in [sample % 2 == 0, sample % 2 != 0] {
                        let started = Instant::now();
                        let rows = if optimized {
                            let mut rows = Vec::new();
                            wrap_line(black_box(&line), 9, black_box(width), 3, &mut rows);
                            rows
                        } else {
                            reference_wrap_line(black_box(&line), 9, black_box(width), 3)
                        };
                        black_box(&rows);
                        let nanos = started.elapsed().as_nanos();
                        if optimized {
                            merged_nanos.push(nanos);
                        } else {
                            original_nanos.push(nanos);
                        }
                        drop(rows);
                    }
                }
                original_nanos.sort_unstable();
                merged_nanos.sort_unstable();
                println!(
                    "{}",
                    serde_json::json!({
                        "case": name,
                        "width": width,
                        "samples_per_implementation": original_nanos.len(),
                        "input_utf8_bytes": line.spans.iter().map(|span| span.content.len()).sum::<usize>(),
                        "original_median_nanos": original_nanos[original_nanos.len() / 2],
                        "merged_median_nanos": merged_nanos[merged_nanos.len() / 2],
                        "original_spans": original_spans,
                        "merged_spans": merged_spans,
                        "scope": "single-line grapheme wrapping, fresh vectors, destruction excluded; span objects are not allocator calls or whole-agent latency"
                    })
                );
            }
        }
    }

    fn plain(text: impl Into<String>) -> Line<'static> {
        Line::from(text.into())
    }

    fn visible(view: &mut Viewport) -> Vec<String> {
        view.ensure_wrapped();
        view.visible_rows()
            .0
            .iter()
            .filter_map(|row| row.as_ref().map(|row| row.line.to_string()))
            .collect()
    }

    fn export(view: &Viewport) -> String {
        let mut out = Vec::new();
        Export::new(&view.permanent).drain(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    // Only API/lifecycle tests touch the global session; model tests can run
    // concurrently without borrowing or replacing another test's viewport.
    fn global_test_lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[derive(Default)]
    struct ObservedWriter {
        bytes: Vec<u8>,
        writes: usize,
        flushes: usize,
        fail_flush: bool,
    }

    impl Write for ObservedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if std::mem::take(&mut self.fail_flush) {
                Err(io::Error::other("injected paint flush failure"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn session_enters_and_leaves_once_and_only_exports_permanent_rows() {
        let _lock = global_test_lock();
        let mut out = Vec::new();
        let mut guard = Guard::enter(&mut out, 20, 4).unwrap();
        assert!(active());
        assert!(append(&mut out, vec![plain("question"), plain("tool result")], 0).unwrap());
        assert!(
            paint(
                &mut out,
                vec![plain("Thinking..."), plain("draft")],
                Some((4, 1)),
                12,
                3,
                0
            )
            .unwrap()
        );
        assert!(clear_overlay(&mut out).unwrap());
        assert!(paint(&mut out, vec![plain("latest spinner")], None, 8, 2, 0).unwrap());
        let before_finish = out.len();
        guard.finish(&mut out).unwrap();
        let finished_len = out.len();
        guard.finish(&mut out).unwrap();
        drop(guard);
        assert_eq!(out.len(), finished_len);
        assert!(!active());
        let bytes = String::from_utf8(out).unwrap();
        assert_eq!(bytes.matches("\x1b[?1049h").count(), 1);
        assert_eq!(bytes.matches("\x1b[?1049l").count(), 1);
        let final_text = &bytes[before_finish..];
        assert_eq!(final_text.matches("question").count(), 1);
        assert_eq!(final_text.matches("tool result").count(), 1);
        assert!(!final_text.contains("Thinking"));
        assert!(!final_text.contains("draft"));
        assert!(!final_text.contains("spinner"));
        assert!(!bytes[..before_finish].contains(['\r', '\n']));
        assert!(!bytes.contains("\x1b[3J"));
    }

    #[test]
    fn real_prompt_and_answer_routes_retain_unicode_and_styles_after_one_column_submit() {
        let _lock = global_test_lock();
        let theme = super::super::theme::current();
        let unicode = "中文 e\u{301} 🐱 😀 👩‍💻";
        let prompt_head = format!("prompt head {unicode} ");
        let prompt_tail = format!(" prompt tail {unicode}");
        let long_prompt = format!("{prompt_head}{}{prompt_tail}", "longprompt ".repeat(900));
        let prompt = format!(
            "{long_prompt}\nsecond original row {unicode}\nthird\nfourth\nfifth\nsixth\nseventh\neighth\nninth\ntenth\neleventh\ntwelfth original row {unicode}"
        );
        let long_answer = format!(
            "answer head {unicode} {} answer tail {unicode}",
            "longanswer ".repeat(900),
        );
        let bold_answer = format!("bold original {unicode}");
        let answer = format!("{long_answer}\n\n**{bold_answer}**");
        let mut out = Vec::new();
        let mut guard = Guard::enter(&mut out, 1, 4).unwrap();
        super::super::write_submitted_prompt(&prompt, 1, &theme, 3, &mut out).unwrap();
        super::super::write_interactive_answer_at(&answer, 1, 3, &mut out).unwrap();
        let (original_lines, bold_style) = {
            let slot = lock_slot();
            let view = slot.as_ref().unwrap();
            let lines = view
                .permanent
                .iter()
                .map(|row| row.line.clone())
                .collect::<Vec<_>>();
            let text = lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            for row in prompt.split('\n') {
                assert!(
                    text.contains(row),
                    "one-column prompt lost its original source row"
                );
            }
            assert!(text.contains(&long_answer));
            assert!(!text.contains(['…', '�']));
            assert!(!text.contains("..."));
            let style = lines
                .iter()
                .flat_map(|line| line.spans.iter().map(move |span| (line, span)))
                .find_map(|(line, span)| {
                    let style = line.style.patch(span.style);
                    (span.content.contains("bold original")
                        && style.add_modifier.contains(Modifier::BOLD))
                    .then_some(style)
                })
                .expect("the canonical answer must retain bold style at one column");
            (lines, style)
        };
        paint(
            &mut out,
            vec![plain("transient ready")],
            Some((3, 0)),
            80,
            6,
            3,
        )
        .unwrap();
        {
            let slot = lock_slot();
            let view = slot.as_ref().unwrap();
            assert_eq!(
                view.permanent
                    .iter()
                    .map(|row| &row.line)
                    .collect::<Vec<_>>(),
                original_lines.iter().collect::<Vec<_>>()
            );
            assert!(
                view.wrapped
                    .rows
                    .iter()
                    .flat_map(|row| row.line.styled_graphemes(row.line.style))
                    .any(|glyph| glyph.symbol == "b"
                        && glyph.style.add_modifier.contains(Modifier::BOLD))
            );
        }
        let before_finish = out.len();
        guard.finish(&mut out).unwrap();
        let saved = String::from_utf8(out[before_finish..].to_vec()).unwrap();
        let plain = super::super::strip_ansi_sequences(&saved);
        assert!(plain.contains(&long_prompt));
        assert!(plain.contains(&format!("twelfth original row {unicode}")));
        assert!(plain.contains(&long_answer));
        assert!(plain.contains(&bold_answer));
        assert!(!plain.contains(['…', '�']));
        assert!(!plain.contains("..."));
        assert!(!plain.contains("transient ready"));
        assert!(saved.contains(&super::super::ui::ansi_at(3, bold_style).unwrap()));
    }

    #[test]
    fn real_one_column_band_commit_retains_answer_beyond_preview_limit_and_tool_row() {
        let _lock = global_test_lock();
        let unicode = "中文 e\u{301} 🐱 😀 👩‍💻";
        let head = format!("assistant head {unicode} ");
        let middle = "complete stream words ".repeat(super::super::STREAM_BAND_MAX_BYTES / 8);
        let tail = format!(" assistant tail {unicode}");
        let answer = format!("{head}{middle}{tail}");
        assert!(answer.len() > super::super::STREAM_BAND_MAX_BYTES * 2);
        let sentinel = format!("tool result sentinel {unicode}");
        let mut out = Vec::new();
        let mut guard = Guard::enter(&mut out, 1, 1).unwrap();
        let mut band = super::super::LiveBand::with_rows(1, 1);
        for delta in [&head, &middle, &tail] {
            band.push(super::super::BandKind::Assistant, delta).unwrap();
        }
        assert!(band.text.raw().len() <= super::super::STREAM_BAND_MAX_BYTES);
        assert!(!band.text.raw().contains(&head));
        band.commit_activity_lines(&mut out, &[plain(sentinel.clone())], 0)
            .unwrap();
        {
            let slot = lock_slot();
            let view = slot.as_ref().unwrap();
            let text = view
                .permanent
                .iter()
                .map(|row| row.line.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                text.contains(&answer),
                "committing the bounded live preview lost the answer head"
            );
            assert_eq!(text.matches(&sentinel).count(), 1);
        }
        paint(&mut out, Vec::new(), None, 80, 6, 0).unwrap();
        let before_finish = out.len();
        guard.finish(&mut out).unwrap();
        let saved = String::from_utf8(out[before_finish..].to_vec()).unwrap();
        let saved = super::super::strip_ansi_sequences(&saved);
        assert_eq!(saved.matches(&answer).count(), 1);
        assert_eq!(saved.matches(&head).count(), 1);
        assert_eq!(saved.matches(&tail).count(), 1);
        assert_eq!(saved.matches(&sentinel).count(), 1);
        assert!(!saved.contains(['…', '�']));
        assert!(!saved.contains("..."));
    }

    #[test]
    fn inactive_apis_do_not_emit_any_bytes() {
        let _lock = global_test_lock();
        assert!(!active());
        let mut out = Vec::new();
        assert!(!append(&mut out, vec![plain("ordinary")], 0).unwrap());
        assert!(!append_deferred(vec![plain("ordinary deferred")], 0).unwrap());
        assert!(!paint(&mut out, vec![plain("prompt")], None, 0, 0, 0).unwrap());
        assert!(!clear_overlay(&mut out).unwrap());
        assert!(!clear_overlay_deferred().unwrap());
        assert!(!page(&mut out, 10).unwrap());
        assert!(!resume_latest(&mut out).unwrap());
        assert!(!invalidate());
        assert!(!suspend(&mut out).unwrap());
        assert!(!resume(&mut out, 10, 2).unwrap());
        assert!(out.is_empty());
    }

    #[test]
    fn unicode_and_styles_survive_narrow_reflow_and_export() {
        let style = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD | Modifier::ITALIC);
        let text = "提问 e\u{301} 👨‍👩‍👧‍👦 👩🏽‍💻 工具";
        let mut view = Viewport::new(0, 6, 12);
        view.append(vec![Line::from(Span::styled(text.to_owned(), style))], 3);
        for width in [6, 3, 20, 2] {
            view.width = width;
            view.ensure_wrapped();
            let joined: String = view
                .wrapped
                .rows
                .iter()
                .map(|row| row.line.to_string())
                .collect();
            assert_eq!(joined, text);
            for row in &view.wrapped.rows {
                assert!(super::super::band_width(&row.line.to_string()) <= usize::from(width));
                for span in &row.line.spans {
                    assert_eq!(span.style.fg, Some(Color::Cyan));
                    assert!(
                        span.style
                            .add_modifier
                            .contains(Modifier::BOLD | Modifier::ITALIC)
                    );
                }
            }
        }
        view.width = 1;
        view.ensure_wrapped();
        assert!(export(&view).contains(text));
        assert_eq!(view.permanent[0].line.to_string(), text);
    }

    #[test]
    fn history_anchor_stays_on_original_text_across_tokens_appends_and_resize() {
        let mut view = Viewport::new(0, 12, 3);
        view.append(
            (0..30)
                .map(|n| plain(format!("Q{n:02} tools result retained")))
                .collect(),
            0,
        );
        view.page(18);
        let anchor = view.review.unwrap();
        let original = visible(&mut view);
        view.append(vec![plain("Q30 new tool result")], 0);
        view.set_overlay(vec![plain("Thinking token token token")], None, 12, 3, 0);
        assert_eq!(visible(&mut view), original);
        assert_eq!(view.review, Some(anchor));
        for width in [5, 40, 8, 12] {
            view.set_overlay(vec![plain("live next token")], None, width, 3, 0);
            view.ensure_wrapped();
            let top = view.review_top();
            assert_eq!(view.wrapped.rows[top].source.line, anchor.line);
            assert!(view.wrapped.rows[top].source.grapheme <= anchor.grapheme);
            assert_eq!(view.review, Some(anchor));
        }
        view.page(isize::MAX);
        assert!(visible(&mut view)[0].starts_with("Q00"));
        view.page(isize::MIN);
        assert!(view.review.is_none());
        assert!(visible(&mut view).join("").contains("live next token"));
        let saved = export(&view);
        for n in 0..31 {
            assert_eq!(saved.matches(&format!("Q{n:02}")).count(), 1);
        }
        assert!(!saved.contains("Thinking"));
    }

    #[test]
    fn older_page_exposes_short_history_hidden_by_a_tall_overlay() {
        for (height, history_rows) in [(1, 1), (4, 1), (4, 4)] {
            let mut view = Viewport::new(0, 32, height);
            let history: Vec<_> = (0..history_rows)
                .map(|index| format!("question/tool result {index}"))
                .collect();
            view.append(history.iter().cloned().map(plain).collect(), 0);
            view.set_overlay(
                (0..height + 2)
                    .map(|index| plain(format!("Thinking transient {index}")))
                    .collect(),
                None,
                32,
                height,
                0,
            );
            assert!(
                visible(&mut view)
                    .iter()
                    .all(|row| row.starts_with("Thinking"))
            );

            view.page(1);
            assert!(view.review.is_some());
            assert_eq!(visible(&mut view), history);
            assert_eq!(view.overlay_origin(), None);
            let anchor = view.review;
            view.page(0);
            view.page(10);
            assert_eq!(view.review, anchor);

            view.set_overlay(vec![plain("latest transient token")], None, 32, height, 0);
            assert_eq!(visible(&mut view), history);
            view.page(-1);
            assert!(view.review.is_none());
            assert_eq!(
                visible(&mut view).last().map(String::as_str),
                Some("latest transient token")
            );
            assert!(view.overlay_origin().is_some());
        }
    }

    #[test]
    fn paging_with_no_permanent_history_keeps_the_live_overlay_visible() {
        let mut view = Viewport::new(0, 20, 1);
        view.set_overlay(vec![plain("live prompt")], Some((3, 0)), 20, 1, 0);
        for delta in [1, isize::MAX, 0, -1, isize::MIN] {
            view.page(delta);
            assert!(view.review.is_none());
            assert_eq!(visible(&mut view), ["live prompt"]);
            assert_eq!(view.visible_rows().1, Some((3, 0)));
        }
    }

    #[test]
    fn overlay_is_replaced_and_committed_tail_stays_above_it() {
        let mut view = Viewport::new(0, 20, 4);
        view.append((0..8).map(|n| plain(format!("saved {n}"))).collect(), 0);
        view.set_overlay(
            vec![plain("Thinking old"), plain("prompt")],
            Some((2, 1)),
            20,
            4,
            0,
        );
        assert_eq!(
            visible(&mut view),
            ["saved 6", "saved 7", "Thinking old", "prompt"]
        );
        view.set_overlay(vec![plain("tool ready")], None, 20, 4, 0);
        assert_eq!(
            visible(&mut view),
            ["saved 5", "saved 6", "saved 7", "tool ready"]
        );
        let mut bytes = Vec::new();
        view.repaint(&mut bytes).unwrap();
        let bytes = String::from_utf8(bytes).unwrap();
        assert_eq!(bytes.matches("\x1b[2K").count(), 4);
        assert!(!bytes.contains("Thinking"));
        assert!(!bytes.contains(['\r', '\n']));
    }

    #[test]
    fn styled_cell_frames_reach_the_native_writer_in_one_write_and_one_flush() {
        #[derive(Default)]
        struct CountedWriter {
            bytes: Vec<u8>,
            writes: usize,
            flushes: usize,
        }

        impl Write for CountedWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }

        let style = Style::default()
            .fg(Color::Rgb(10, 120, 240))
            .add_modifier(Modifier::BOLD);
        let glyphs = ["界", "e\u{301}", "👩‍💻", "x"];
        let line = Line::from(
            (0..64)
                .map(|index| Span::styled(glyphs[index % glyphs.len()].to_owned(), style))
                .collect::<Vec<_>>(),
        );
        let expected_text = line.to_string();
        let mut view = Viewport::new(0, 128, 8);
        view.append(vec![plain("question/tool retained")], 0);
        view.set_overlay(vec![line; 6], Some((3, 5)), 128, 8, 3);
        let mut out = CountedWriter::default();
        view.repaint(&mut out).unwrap();
        assert_eq!((out.writes, out.flushes), (1, 1));
        let bytes = String::from_utf8(out.bytes).unwrap();
        let plain = super::super::strip_ansi_sequences(&bytes);
        assert_eq!(plain.matches(&expected_text).count(), 6);
        assert_eq!(plain.matches("question/tool retained").count(), 1);
        assert!(bytes.contains(&super::super::ui::ansi_at(3, style).unwrap()));
        assert_eq!(bytes.matches("\x1b[2K").count(), 8);
        assert!(bytes.starts_with("\x1b[?25l\x1b[?7l\x1b[1;1H"));
        assert!(bytes.ends_with("\x1b[?7h\x1b[8;4H\x1b[?25h"));
        assert!(!bytes.contains(['\r', '\n']));
    }

    #[test]
    fn batched_repaint_preserves_absolute_row_and_caret_bytes() {
        let mut view = Viewport::new(0, 10, 2);
        view.append(vec![plain("saved")], 0);
        view.set_overlay(vec![plain("prompt")], Some((3, 0)), 10, 2, 0);
        let mut out = Vec::new();
        view.repaint(&mut out).unwrap();
        assert_eq!(
            out.as_slice(),
            b"\x1b[?25l\x1b[?7l\x1b[1;1H\x1b[0m\x1b[2Ksaved\x1b[0m\x1b[2;1H\x1b[0m\x1b[2Kprompt\x1b[0m\x1b[?7h\x1b[2;4H\x1b[?25h"
        );
    }

    #[test]
    fn unchanged_frames_do_not_write_or_flush_even_when_overlay_is_replaced() {
        let mut view = Viewport::new(0, 20, 4);
        view.append(vec![plain("retained")], 0);
        view.set_overlay(vec![plain("prompt")], Some((3, 0)), 20, 4, 0);
        let mut out = ObservedWriter::default();
        view.repaint(&mut out).unwrap();
        let first_len = out.bytes.len();
        for _ in 0..1000 {
            view.set_overlay(vec![plain("prompt")], Some((3, 0)), 20, 4, 0);
            view.repaint(&mut out).unwrap();
        }
        assert_eq!(out.bytes.len(), first_len);
        assert_eq!((out.writes, out.flushes), (1, 1));
    }

    #[test]
    fn overlay_wrap_cache_keeps_only_an_identical_prefix_and_matches_cold_rewrap() {
        let initial = vec![
            plain("unchanged prefix wraps over several rows"),
            plain("old live tail also wraps over several rows"),
            plain("stable footer"),
        ];
        let mut incremental = Viewport::new(0, 9, 6);
        incremental.set_overlay(initial.clone(), Some((2, 1)), 9, 6, 0);
        incremental.ensure_wrapped();
        let retained_prefix: Vec<_> = incremental
            .overlay
            .wrapped
            .rows
            .iter()
            .filter(|row| row.source.line == 0)
            .map(|row| (row.line.clone(), row.source, row.source_column, row.level))
            .collect();
        assert!(retained_prefix.len() > 1);

        let updated = vec![
            initial[0].clone(),
            plain("new live tail changed and rewrapped"),
            initial[2].clone(),
            plain("new footer row"),
        ];
        incremental.set_overlay(updated.clone(), Some((4, 2)), 9, 6, 0);
        assert_eq!(incremental.overlay.wrapped.source_rows, 1);
        assert!(
            incremental
                .overlay
                .wrapped
                .rows
                .iter()
                .all(|row| row.source.line == 0)
        );
        assert_eq!(
            incremental
                .overlay
                .wrapped
                .rows
                .iter()
                .map(|row| (row.line.clone(), row.source, row.source_column, row.level))
                .collect::<Vec<_>>(),
            retained_prefix,
            "the identical prefix should reuse its exact wrapped rows"
        );
        incremental.ensure_wrapped();

        let mut cold = Viewport::new(0, 9, 6);
        cold.set_overlay(updated.clone(), Some((4, 2)), 9, 6, 0);
        cold.ensure_wrapped();
        let wrapped = |view: &Viewport| {
            view.overlay
                .wrapped
                .rows
                .iter()
                .map(|row| (row.line.clone(), row.source, row.source_column, row.level))
                .collect::<Vec<_>>()
        };
        assert_eq!(wrapped(&incremental), wrapped(&cold));

        // Identical rows and caret-only changes retain the complete wrap cache.
        let cached_rows = wrapped(&incremental);
        let cached_source_rows = incremental.overlay.wrapped.source_rows;
        incremental.set_overlay(updated.clone(), Some((5, 2)), 9, 6, 0);
        assert_eq!(incremental.overlay.wrapped.source_rows, cached_source_rows);
        assert_eq!(wrapped(&incremental), cached_rows);

        // A shorter replacement must drop removed source rows while retaining
        // and extending the matching prefix exactly like a cold wrap.
        let shortened = vec![updated[0].clone()];
        incremental.set_overlay(shortened.clone(), Some((0, 0)), 9, 6, 0);
        incremental.ensure_wrapped();
        assert_eq!(incremental.overlay.wrapped.source_rows, shortened.len());
        assert!(
            incremental
                .overlay
                .wrapped
                .rows
                .iter()
                .all(|row| row.source.line < shortened.len())
        );
        let mut cold = Viewport::new(0, 9, 6);
        cold.set_overlay(shortened, Some((0, 0)), 9, 6, 0);
        cold.ensure_wrapped();
        assert_eq!(wrapped(&incremental), wrapped(&cold));

        // Geometry and styling both affect wrapping and force a full rebuild.
        incremental.set_overlay(updated.clone(), Some((5, 2)), 8, 6, 0);
        assert_eq!(incremental.overlay.wrapped.source_rows, 0);
        incremental.ensure_wrapped();
        incremental.set_overlay(updated, Some((5, 2)), 8, 6, 1);
        assert_eq!(incremental.overlay.wrapped.source_rows, 0);
    }

    #[test]
    #[ignore = "explicit local incremental overlay wrapping measurement"]
    fn benchmark_incremental_overlay_wrap_against_full_rewrap() {
        use std::{hint::black_box, time::Instant};

        const ITERATIONS: usize = 401;
        const WIDTH: u16 = 80;
        const HEIGHT: u16 = 32;
        fn rows(delta: usize) -> Vec<Line<'static>> {
            let mut rows: Vec<_> = (0..HEIGHT as usize - 1)
                // Force each stable source row through several physical wraps
                // so this measures retained wrapped output, not just iteration.
                .map(|row| plain(format!("stable row {row} {}", "x".repeat(176))))
                .collect();
            rows.push(plain(format!("active stream delta {delta}")));
            rows
        }
        fn samples(incremental: bool) -> Vec<u128> {
            let mut view = Viewport::new(0, WIDTH, HEIGHT);
            view.set_overlay(rows(0), Some((0, HEIGHT as usize - 1)), WIDTH, HEIGHT, 0);
            view.ensure_wrapped();
            (0..ITERATIONS)
                .map(|delta| {
                    let next = rows(delta + 1);
                    let started = Instant::now();
                    if !incremental {
                        view.overlay.wrapped = WrapCache::default();
                    }
                    view.set_overlay(
                        black_box(next),
                        Some((0, HEIGHT as usize - 1)),
                        WIDTH,
                        HEIGHT,
                        0,
                    );
                    view.ensure_wrapped();
                    black_box(&view.overlay.wrapped.rows);
                    started.elapsed().as_nanos()
                })
                .collect()
        }
        let mut full = samples(false);
        let mut incremental = samples(true);
        full.sort_unstable();
        incremental.sort_unstable();
        let percentile = |values: &[u128], p: usize| values[(values.len() - 1) * p / 100];
        println!(
            "overlay wrap {ITERATIONS} frames: full p50={}us p95={}us; incremental p50={}us p95={}us; p50 speedup={:.2}x",
            percentile(&full, 50) / 1_000,
            percentile(&full, 95) / 1_000,
            percentile(&incremental, 50) / 1_000,
            percentile(&incremental, 95) / 1_000,
            percentile(&full, 50) as f64 / percentile(&incremental, 50).max(1) as f64,
        );
    }

    #[test]
    fn changed_text_and_styles_only_repaint_the_changed_physical_row() {
        let mut view = Viewport::new(0, 20, 4);
        view.set_overlay(
            vec![plain("unchanged"), plain("old")],
            Some((2, 1)),
            20,
            4,
            3,
        );
        view.repaint(&mut Vec::new()).unwrap();
        view.set_overlay(
            vec![plain("unchanged"), plain("new")],
            Some((2, 1)),
            20,
            4,
            3,
        );
        let mut text_delta = ObservedWriter::default();
        view.repaint(&mut text_delta).unwrap();
        assert_eq!((text_delta.writes, text_delta.flushes), (1, 1));
        assert_eq!(
            text_delta.bytes.as_slice(),
            b"\x1b[?25l\x1b[?7l\x1b[4;1H\x1b[0m\x1b[2Knew\x1b[0m\x1b[?7h\x1b[4;3H\x1b[?25h"
        );

        let style = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
        view.set_overlay(
            vec![plain("unchanged"), Line::styled("new", style)],
            Some((2, 1)),
            20,
            4,
            3,
        );
        let mut style_delta = ObservedWriter::default();
        view.repaint(&mut style_delta).unwrap();
        let bytes = String::from_utf8(style_delta.bytes).unwrap();
        assert_eq!((style_delta.writes, style_delta.flushes), (1, 1));
        assert_eq!(bytes.matches("\x1b[2K").count(), 1);
        assert!(bytes.contains("\x1b[4;1H"));
        assert!(bytes.contains(&super::super::ui::ansi_at(3, style).unwrap()));
        assert!(!bytes.contains("unchanged"));
    }

    #[test]
    fn caret_only_changes_do_not_erase_or_rewrite_rows() {
        let mut view = Viewport::new(0, 20, 3);
        view.set_overlay(vec![plain("prompt")], Some((1, 0)), 20, 3, 0);
        view.repaint(&mut Vec::new()).unwrap();
        view.set_overlay(vec![plain("prompt")], Some((4, 0)), 20, 3, 0);
        let mut moved = ObservedWriter::default();
        view.repaint(&mut moved).unwrap();
        assert_eq!(moved.bytes.as_slice(), b"\x1b[3;5H\x1b[?25h");
        assert_eq!((moved.writes, moved.flushes), (1, 1));

        view.set_overlay(vec![plain("prompt")], None, 20, 3, 0);
        let mut hidden = ObservedWriter::default();
        view.repaint(&mut hidden).unwrap();
        view.repaint(&mut hidden).unwrap();
        assert_eq!(hidden.bytes.as_slice(), b"\x1b[?25l");
        assert_eq!((hidden.writes, hidden.flushes), (1, 1));
    }

    #[test]
    fn geometry_change_repaints_every_row_even_when_text_is_unchanged() {
        let mut view = Viewport::new(0, 20, 3);
        view.set_overlay(vec![plain("prompt")], Some((3, 0)), 20, 3, 0);
        view.repaint(&mut Vec::new()).unwrap();
        for (width, height) in [(21, 3), (21, 4), (20, 3)] {
            view.set_overlay(vec![plain("prompt")], Some((3, 0)), width, height, 0);
            let mut out = ObservedWriter::default();
            view.repaint(&mut out).unwrap();
            let bytes = String::from_utf8(out.bytes).unwrap();
            assert_eq!(bytes.matches("\x1b[2K").count(), usize::from(height));
            assert_eq!((out.writes, out.flushes), (1, 1));
        }
    }

    #[test]
    fn failed_delta_flush_invalidates_all_rows_before_retry() {
        let mut view = Viewport::new(0, 20, 3);
        view.set_overlay(vec![plain("old")], Some((1, 0)), 20, 3, 0);
        view.repaint(&mut Vec::new()).unwrap();
        view.set_overlay(vec![plain("new")], Some((2, 0)), 20, 3, 0);
        let mut failed = ObservedWriter {
            fail_flush: true,
            ..ObservedWriter::default()
        };
        assert!(view.repaint(&mut failed).is_err());
        assert!(view.painted.is_none());
        assert_eq!(
            String::from_utf8_lossy(&failed.bytes)
                .matches("\x1b[2K")
                .count(),
            1
        );
        let mut retried = ObservedWriter::default();
        view.repaint(&mut retried).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&retried.bytes)
                .matches("\x1b[2K")
                .count(),
            3
        );
        assert_eq!((retried.writes, retried.flushes), (1, 1));
        view.repaint(&mut retried).unwrap();
        assert_eq!((retried.writes, retried.flushes), (1, 1));
    }

    #[test]
    fn explicit_invalidation_and_handoff_restore_unchanged_native_pixels() {
        let _lock = global_test_lock();
        let mut out = Vec::new();
        let mut guard = Guard::enter(&mut out, 20, 3).unwrap();
        paint(&mut out, vec![plain("prompt")], Some((3, 0)), 20, 3, 0).unwrap();
        let before_invalidate = out.len();
        assert!(invalidate());
        assert_eq!(out.len(), before_invalidate);
        paint(&mut out, vec![plain("prompt")], Some((3, 0)), 20, 3, 0).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out[before_invalidate..])
                .matches("\x1b[2K")
                .count(),
            3
        );
        suspend(&mut out).unwrap();
        let before_resume = out.len();
        resume(&mut out, 20, 3).unwrap();
        let resumed = &out[before_resume..];
        assert!(resumed.starts_with(ENTER));
        assert_eq!(
            String::from_utf8_lossy(resumed).matches("\x1b[2K").count(),
            3
        );
        guard.finish(&mut out).unwrap();
    }

    #[test]
    fn short_overlay_is_pinned_to_bottom_and_reports_physical_origin() {
        let mut view = Viewport::new(0, 10, 6);
        view.append(vec![plain("saved")], 0);
        view.set_overlay(vec![plain("prompt")], Some((3, 0)), 10, 6, 0);
        view.ensure_wrapped();
        assert_eq!(view.overlay_origin(), Some(5));
        let (rows, caret) = view.visible_rows();
        assert!(rows[..4].iter().all(Option::is_none));
        assert_eq!(rows[4].unwrap().line.to_string(), "saved");
        assert_eq!(rows[5].unwrap().line.to_string(), "prompt");
        assert_eq!(caret, Some((3, 5)));
        view.set_overlay(vec![plain("abcdefghijklmnop")], Some((15, 0)), 4, 2, 0);
        view.ensure_wrapped();
        assert_eq!(view.overlay_origin(), Some(0));
        assert_eq!(view.overlay_window(), (2, 4));
        assert_eq!(view.visible_rows().1, Some((3, 1)));
    }

    #[test]
    fn deferred_commits_and_overlay_clear_preserve_modal_pixels_until_next_paint() {
        // Replay the painter's absolute cursor/erase commands into physical
        // rows. An unchanged native row is valid even when a delta omits it.
        fn replay(bytes: &[u8], rows: &mut [String], row: &mut usize) {
            let text = std::str::from_utf8(bytes).unwrap();
            let controls = regex::Regex::new(r"\x1b\[([?0-9;]*)([@-~])").unwrap();
            let mut previous_end = 0;
            for command in controls.captures_iter(text) {
                let whole = command.get(0).unwrap();
                rows[*row].push_str(&text[previous_end..whole.start()]);
                let parameters = &command[1];
                match &command[2] {
                    "H" => {
                        let mut coordinates = parameters.split(';');
                        *row = coordinates.next().unwrap().parse::<usize>().unwrap() - 1;
                        assert!(*row < rows.len());
                        assert_eq!(coordinates.next(), Some("1"));
                    }
                    "K" => {
                        assert_eq!(parameters, "2");
                        rows[*row].clear();
                    }
                    "m" | "h" | "l" => {}
                    other => panic!("unexpected absolute painter command: {other}"),
                }
                previous_end = whole.end();
            }
            rows[*row].push_str(&text[previous_end..]);
        }

        let _lock = global_test_lock();
        let mut out = Vec::new();
        let mut guard = Guard::enter(&mut out, 40, 5).unwrap();
        append(&mut out, vec![plain("original question")], 0).unwrap();
        paint(&mut out, vec![plain("approval modal")], None, 40, 5, 0).unwrap();
        let modal_bytes = out.len();
        let mut native_rows = vec![String::new(); 5];
        let mut native_row = 0;
        replay(&out, &mut native_rows, &mut native_row);
        assert_eq!(
            native_rows,
            ["", "", "", "original question", "approval modal"]
        );
        assert!(append_deferred(vec![plain("tool result arrived during modal 工具")], 0).unwrap());
        assert_eq!(out.len(), modal_bytes);
        assert_eq!(diagnostics().permanent_rows, 2);
        assert_eq!(diagnostics().overlay_rows, 1);
        assert!(clear_overlay_deferred().unwrap());
        assert_eq!(out.len(), modal_bytes);
        assert_eq!(diagnostics().overlay_rows, 0);
        resume_latest(&mut out).unwrap();
        replay(&out[modal_bytes..], &mut native_rows, &mut native_row);
        assert_eq!(
            native_rows,
            [
                "",
                "",
                "",
                "original question",
                "tool result arrived during modal 工具"
            ]
        );
        let before_finish = out.len();
        guard.finish(&mut out).unwrap();
        let saved = String::from_utf8_lossy(&out[before_finish..]);
        assert_eq!(saved.matches("original question").count(), 1);
        assert_eq!(
            saved
                .matches("tool result arrived during modal 工具")
                .count(),
            1
        );
        assert!(!saved.contains("approval modal"));
    }

    #[test]
    fn explicit_handoff_retains_utf8_and_overlay_and_never_exports_early() {
        let _lock = global_test_lock();
        let mut out = Vec::new();
        let mut guard = Guard::enter(&mut out, 20, 4).unwrap();
        append(&mut out, vec![plain("question 工具")], 0).unwrap();
        paint(
            &mut out,
            vec![plain("editor draft")],
            Some((3, 0)),
            20,
            4,
            0,
        )
        .unwrap();
        let before_suspend = out.len();
        assert!(suspend(&mut out).unwrap());
        assert!(!active());
        assert!(diagnostics().owned);
        assert!(diagnostics().suspended);
        assert_eq!(&out[before_suspend..], LEAVE);
        let suspended_bytes = out.len();
        assert!(suspend(&mut out).unwrap());
        append(&mut out, vec![plain("saved during editor 👩‍💻")], 0).unwrap();
        assert_eq!(out.len(), suspended_bytes);
        assert!(resume(&mut out, 12, 4).unwrap());
        assert!(active());
        assert_eq!(overlay_origin(), Some(3));
        let before_duplicate_resume = out.len();
        assert!(resume(&mut out, 12, 4).unwrap());
        assert_eq!(out.len(), before_duplicate_resume);
        let before_finish = out.len();
        guard.finish(&mut out).unwrap();
        let bytes = String::from_utf8(out).unwrap();
        assert_eq!(bytes.matches("\x1b[?1049h").count(), 2);
        assert_eq!(bytes.matches("\x1b[?1049l").count(), 2);
        assert_eq!(bytes[before_finish..].matches("question 工具").count(), 1);
        assert_eq!(
            bytes[before_finish..]
                .matches("saved during editor 👩‍💻")
                .count(),
            1
        );
        assert!(!bytes[before_finish..].contains("editor draft"));
    }

    #[test]
    fn finishing_while_suspended_exports_without_an_extra_leave() {
        let _lock = global_test_lock();
        let mut out = Vec::new();
        let mut guard = Guard::enter(&mut out, 20, 2).unwrap();
        append(&mut out, vec![plain("saved")], 0).unwrap();
        suspend(&mut out).unwrap();
        let before_finish = out.len();
        guard.finish(&mut out).unwrap();
        assert_eq!(&out[before_finish..], b"saved\r\n");
        let bytes = String::from_utf8(out).unwrap();
        assert_eq!(bytes.matches("\x1b[?1049h").count(), 1);
        assert_eq!(bytes.matches("\x1b[?1049l").count(), 1);
    }

    #[test]
    fn zero_size_and_one_row_caret_are_clamped_without_native_wrap() {
        let mut view = Viewport::new(0, 0, 0);
        view.append(vec![plain("old question 界")], 0);
        view.set_overlay(
            vec![plain("界🙂e\u{301}")],
            Some((u16::MAX, usize::MAX)),
            0,
            0,
            0,
        );
        let mut bytes = Vec::new();
        view.repaint(&mut bytes).unwrap();
        assert_eq!((view.width, view.height), (1, 1));
        let bytes = String::from_utf8(bytes).unwrap();
        assert_eq!(bytes.matches("\x1b[2K").count(), 1);
        assert!(bytes.ends_with("\x1b[1;1H\x1b[?25h"));
        assert!(!bytes.contains(['\r', '\n']));
        assert!(export(&view).contains("old question 界"));
    }

    #[test]
    fn history_cache_only_extends_for_new_permanent_rows() {
        let mut view = Viewport::new(0, 30, 5);
        view.append(
            (0..100).map(|n| plain(format!("permanent {n}"))).collect(),
            0,
        );
        view.ensure_wrapped();
        let first_line_allocation = view.wrapped.rows[0].line.spans[0].content.as_ptr();
        view.set_overlay(vec![plain("token")], None, 30, 5, 0);
        view.page(10);
        view.append(vec![plain("permanent 100")], 0);
        view.ensure_wrapped();
        assert_eq!(
            view.wrapped.rows[0].line.spans[0].content.as_ptr(),
            first_line_allocation
        );
        assert_eq!(view.wrapped.source_rows, 101);
    }

    struct FailAfter {
        bytes: Vec<u8>,
        remaining: usize,
        failed: bool,
    }

    impl Write for FailAfter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 && !self.failed {
                self.failed = true;
                return Err(io::Error::other("injected write failure"));
            }
            let count = if self.failed {
                bytes.len()
            } else {
                bytes.len().min(self.remaining)
            };
            self.bytes.extend_from_slice(&bytes[..count]);
            self.remaining = self.remaining.saturating_sub(count);
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn failed_entry_cleans_up_and_does_not_latch_session_ownership() {
        let _lock = global_test_lock();
        let mut out = FailAfter {
            bytes: Vec::new(),
            remaining: ENTER.len(),
            failed: false,
        };
        assert!(Guard::enter(&mut out, 10, 2).is_err());
        assert!(!active());
        assert!(
            String::from_utf8(out.bytes)
                .unwrap()
                .contains("\x1b[?1049l")
        );
        let mut retry = Vec::new();
        Guard::enter(&mut retry, 10, 2)
            .unwrap()
            .finish(&mut retry)
            .unwrap();
        assert!(!active());
    }

    #[test]
    fn failed_finish_can_resume_export_without_duplicates() {
        let _lock = global_test_lock();
        let mut entry = Vec::new();
        let mut guard = Guard::enter(&mut entry, 20, 2).unwrap();
        append(
            &mut entry,
            vec![plain("question retained"), plain("tool retained")],
            0,
        )
        .unwrap();
        paint(
            &mut entry,
            vec![plain("Thinking transient")],
            None,
            20,
            2,
            0,
        )
        .unwrap();
        let mut out = FailAfter {
            bytes: Vec::new(),
            remaining: LEAVE.len() + 5,
            failed: false,
        };
        assert!(guard.finish(&mut out).is_err());
        assert!(!active());
        assert!(diagnostics().owned);
        assert!(diagnostics().finishing);
        assert_eq!(diagnostics().permanent_rows, 2);
        assert!(Guard::enter(&mut entry, 20, 2).is_err());
        guard.finish(&mut out).unwrap();
        let finished = out.bytes.len();
        guard.finish(&mut out).unwrap();
        assert_eq!(out.bytes.len(), finished);
        let bytes = String::from_utf8(out.bytes).unwrap();
        assert_eq!(bytes.matches("\x1b[?1049l").count(), 1);
        assert_eq!(bytes.matches("question retained").count(), 1);
        assert_eq!(bytes.matches("tool retained").count(), 1);
        assert!(!bytes.contains("Thinking"));
    }

    #[test]
    fn flush_failure_retries_only_the_flush_and_keeps_original_rows_until_success() {
        struct FailFlush {
            bytes: Vec<u8>,
            failed: bool,
        }
        impl Write for FailFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                if self.failed {
                    Ok(())
                } else {
                    self.failed = true;
                    Err(io::Error::other("injected flush failure"))
                }
            }
        }
        let _lock = global_test_lock();
        let mut entry = Vec::new();
        let mut guard = Guard::enter(&mut entry, 20, 2).unwrap();
        append(&mut entry, vec![plain("durable question")], 0).unwrap();
        let mut out = FailFlush {
            bytes: Vec::new(),
            failed: false,
        };
        assert!(guard.finish(&mut out).is_err());
        let written = out.bytes.len();
        assert_eq!(diagnostics().permanent_rows, 1);
        guard.finish(&mut out).unwrap();
        assert_eq!(out.bytes.len(), written);
        assert!(!diagnostics().owned);
    }

    #[test]
    fn failed_buffered_export_flush_is_completed_by_the_same_drop_writer() {
        #[derive(Default)]
        struct BufferedWriter {
            pending: Vec<u8>,
            delivered: Vec<u8>,
            fail_flush: bool,
        }

        impl Write for BufferedWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                if std::mem::take(&mut self.fail_flush) {
                    return Err(io::Error::other("injected pending native output"));
                }
                self.delivered.append(&mut self.pending);
                Ok(())
            }
        }

        let _lock = global_test_lock();
        let mut entry = Vec::new();
        let mut guard = Guard::enter(&mut entry, 20, 2).unwrap();
        append(&mut entry, vec![plain("accepted but unflushed 工具")], 0).unwrap();
        let mut out = BufferedWriter {
            fail_flush: true,
            ..BufferedWriter::default()
        };
        assert!(guard.finish(&mut out).is_err());
        let export = guard.export.as_ref().unwrap();
        assert_eq!(export.written, export.bytes.len());
        assert!(!out.pending.is_empty());
        assert!(out.delivered.is_empty());
        assert_eq!(diagnostics().permanent_rows, 1);
        guard.drop_with_writer(&mut out).unwrap();
        assert!(out.pending.is_empty());
        assert_eq!(out.delivered, b"\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049laccepted but unflushed \xe5\xb7\xa5\xe5\x85\xb7\r\n");
        assert!(!diagnostics().owned);
    }

    #[test]
    fn failed_owner_retention_does_not_reenter_a_locked_core() {
        let _lock = global_test_lock();
        let mut out = Vec::new();
        let mut guard = Guard::enter(&mut out, 20, 2).unwrap();
        let slot_guard = lock_slot();
        let before_drop = out.len();
        assert_eq!(
            guard.drop_with_writer(&mut out).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(out.len(), before_drop);
        guard.retain_failed_owner();
        assert!(slot_guard.as_ref().is_some_and(|view| view.id == guard.id));
        drop(slot_guard);
        guard.retain_failed_owner();
        assert!(diagnostics().finishing);
        guard.finish(&mut out).unwrap();
    }

    #[test]
    fn failed_paint_keeps_committed_utf8_for_later_repaint_and_export() {
        let mut view = Viewport::new(0, 20, 2);
        view.append(vec![plain("question 工具 👩‍💻")], 0);
        let mut reference = Viewport::new(1, 20, 2);
        reference.append(vec![plain("question 工具 👩‍💻")], 0);
        let mut complete = Vec::new();
        reference.repaint(&mut complete).unwrap();
        let mut out = FailAfter {
            bytes: Vec::new(),
            remaining: 5,
            failed: false,
        };
        assert!(view.repaint(&mut out).is_err());
        assert_eq!(view.permanent.len(), 1);
        let retry_start = out.bytes.len();
        assert_eq!(retry_start, 5);
        assert!(view.painted.is_none());
        view.repaint(&mut out).unwrap();
        assert_eq!(&out.bytes[retry_start..], complete.as_slice());
        let complete_len = out.bytes.len();
        view.repaint(&mut out).unwrap();
        assert_eq!(out.bytes.len(), complete_len);
        assert!(export(&view).contains("question 工具 👩‍💻"));
    }

    #[test]
    fn exclusive_entry_and_failed_drop_keep_authoritative_rows_until_successful_retry() {
        struct FailedWriter;
        impl Write for FailedWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("permanent injected failure"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("permanent injected failure"))
            }
        }
        let _lock = global_test_lock();
        let mut out = Vec::new();
        let mut guard = Guard::enter(&mut out, 20, 2).unwrap();
        let before_second_enter = out.len();
        assert!(Guard::enter(&mut out, 20, 2).is_err());
        assert_eq!(out.len(), before_second_enter);
        append(&mut out, vec![plain("retained until owner destruction")], 0).unwrap();
        assert!(guard.drop_with_writer(&mut FailedWriter).is_err());
        assert!(diagnostics().owned);
        assert!(diagnostics().finishing);
        assert_eq!(diagnostics().permanent_rows, 1);
        assert!(Guard::enter(&mut out, 20, 2).is_err());
        let before_retry = out.len();
        guard.drop_with_writer(&mut out).unwrap();
        let exported = String::from_utf8_lossy(&out[before_retry..]);
        assert_eq!(
            exported.matches("retained until owner destruction").count(),
            1
        );
        assert!(!diagnostics().owned);
        Guard::enter(&mut out, 20, 2)
            .unwrap()
            .finish(&mut out)
            .unwrap();
    }

    #[cfg(test)]
    mod document_flow {
        use super::*;
        use std::collections::BTreeSet;

        fn plain(s: impl Into<String>) -> Line<'static> {
            Line::raw(s.into())
        }
        fn body(count: usize) -> Vec<Line<'static>> {
            (0..count).map(|n| plain(format!("LIVE-{n:03}"))).collect()
        }
        fn document(count: usize) -> Vec<Line<'static>> {
            body(count)
                .into_iter()
                .chain([plain("STATUS"), plain("PROMPT")])
                .collect()
        }
        fn screen(view: &mut Viewport) -> (Vec<Option<String>>, Option<(u16, usize)>) {
            view.ensure_wrapped();
            let (rows, caret) = view.visible_rows();
            (
                rows.into_iter()
                    .map(|row| row.map(|row| row.line.to_string()))
                    .collect(),
                caret,
            )
        }
        fn visible(view: &mut Viewport) -> Vec<String> {
            screen(view).0.into_iter().flatten().collect()
        }
        fn export(view: &Viewport) -> String {
            let mut out = Vec::new();
            Export::new(&view.permanent).drain(&mut out).unwrap();
            String::from_utf8(out).unwrap()
        }
        fn history(view: &mut Viewport) {
            view.append(
                (0..3).map(|n| plain(format!("HISTORY-{n:03}"))).collect(),
                0,
            );
        }
        fn set_live(view: &mut Viewport, count: usize, width: u16, height: u16) {
            view.set_document(
                document(count),
                count,
                Some((3, count + 1)),
                width,
                height,
                0,
            );
        }

        #[test]
        fn long_live_document_pages_every_body_row_and_history_while_dock_stays_current() {
            let mut view = Viewport::new(0, 40, 8);
            history(&mut view);
            set_live(&mut view, 45, 40, 8);
            let latest = visible(&mut view);
            assert_eq!(
                latest,
                [
                    "LIVE-039", "LIVE-040", "LIVE-041", "LIVE-042", "LIVE-043", "LIVE-044",
                    "STATUS", "PROMPT"
                ]
            );
            let mut seen = BTreeSet::new();
            for _ in 0..80 {
                let rows = visible(&mut view);
                assert_eq!(&rows[rows.len() - 2..], &["STATUS", "PROMPT"]);
                assert_eq!(
                    rows.iter().filter(|row| row.as_str() == "STATUS").count(),
                    1
                );
                seen.extend(rows);
                view.page(1);
            }
            for n in 0..45 {
                assert!(
                    seen.contains(&format!("LIVE-{n:03}")),
                    "live row {n} cannot be reached"
                );
            }
            for n in 0..3 {
                assert!(
                    seen.contains(&format!("HISTORY-{n:03}")),
                    "history row {n} cannot be reached"
                );
            }
            assert_eq!(visible(&mut view)[0], "HISTORY-000");
            view.page(isize::MIN);
            assert!(view.review.is_none());
            assert_eq!(visible(&mut view), latest);
            assert_eq!(screen(&mut view).1, Some((3, 7)));
        }

        #[test]
        fn incoming_deltas_preserve_body_reading_anchor_and_update_the_dock() {
            let mut view = Viewport::new(0, 40, 8);
            history(&mut view);
            set_live(&mut view, 45, 40, 8);
            view.page(12);
            let held = visible(&mut view);
            let anchor = view.review;
            assert!(view.review_overlay);
            let mut next = document(90);
            next[90] = plain("STATUS updated");
            next[91] = plain("PROMPT updated");
            view.set_document(next, 90, Some((3, 91)), 40, 8, 0);
            assert_eq!(view.review, anchor);
            let refreshed = visible(&mut view);
            assert_eq!(&refreshed[..6], &held[..6]);
            assert_eq!(&refreshed[6..], &["STATUS updated", "PROMPT updated"]);
            view.page(isize::MIN);
            assert!(visible(&mut view).join("\n").contains("LIVE-089"));
        }

        #[test]
        fn resizing_while_reading_live_text_keeps_its_source_position() {
            let mut rows: Vec<_> = (0..50)
                .map(|n| plain(format!("LIVE-{n:03} 中文 e\u{301} 👩‍💻 right edge")))
                .collect();
            rows.extend([plain("STATUS"), plain("PROMPT")]);
            let mut view = Viewport::new(0, 12, 8);
            history(&mut view);
            view.set_document(rows.clone(), 50, Some((3, 51)), 12, 8, 0);
            view.page(30);
            let anchor = view.review.unwrap();
            assert!(view.review_overlay);
            for width in [5, 30, 2, 12] {
                view.set_document(rows.clone(), 50, Some((3, 51)), width, 8, 0);
                view.ensure_wrapped();
                let top = view.review_top() - view.wrapped.rows.len();
                let physical = &view.overlay.wrapped.rows[top];
                assert_eq!(physical.source.line, anchor.line, "width={width}");
                assert!(physical.source.grapheme <= anchor.grapheme);
                assert_eq!(view.review, Some(anchor));
                assert!(
                    view.overlay
                        .wrapped
                        .rows
                        .iter()
                        .all(|row| row.line.width() <= usize::from(width))
                );
            }
        }

        #[test]
        fn short_document_starts_at_top_and_idle_prompt_keeps_the_dock_at_bottom() {
            let mut view = Viewport::new(0, 40, 8);
            set_live(&mut view, 1, 40, 8);
            let rows = screen(&mut view).0;
            assert_eq!(rows[0].as_deref(), Some("LIVE-000"));
            assert!(rows[1..6].iter().all(Option::is_none));
            assert_eq!(rows[6].as_deref(), Some("STATUS"));
            assert_eq!(rows[7].as_deref(), Some("PROMPT"));
            view.append(body(1), 0);
            view.overlay = Overlay::default();
            view.set_overlay(vec![plain("PROMPT idle")], Some((3, 0)), 40, 8, 0);
            let rows = screen(&mut view).0;
            assert_eq!(rows[0].as_deref(), Some("LIVE-000"));
            assert!(rows[1..7].iter().all(Option::is_none));
            assert_eq!(rows[7].as_deref(), Some("PROMPT idle"));
        }

        #[test]
        fn tiny_terminal_budgets_stay_bounded_and_keep_the_prompt_caret_reachable() {
            for width in [1, 2, 3, 8, 40] {
                for height in [1, 2, 3, 8] {
                    let mut view = Viewport::new(0, width, height);
                    history(&mut view);
                    set_live(&mut view, 45, width, height);
                    for delta in [0, isize::MAX, isize::MIN] {
                        view.page(delta);
                        let (rows, caret) = screen(&mut view);
                        assert!(
                            rows.len() <= usize::from(height),
                            "width={width}, height={height}, delta={delta}"
                        );
                        assert!(
                            view.overlay
                                .wrapped
                                .rows
                                .iter()
                                .all(|row| row.line.width() <= usize::from(width))
                        );
                        if width == 40 && height <= 2 {
                            assert!(
                                view.review.is_none(),
                                "paging must be a no-op while the dock fills the terminal"
                            );
                        }
                        if view.review.is_some() {
                            assert!(
                                caret.is_none(),
                                "reading mode deliberately hides the prompt caret"
                            );
                        } else {
                            let (column, row) =
                                caret.expect("latest mode must keep the prompt caret reachable");
                            assert!(column < width && row < usize::from(height));
                        }
                    }
                }
            }
        }

        #[test]
        fn live_commit_preserves_anchor_through_clear_incremental_append_and_idle() {
            let mut view = Viewport::new(0, 40, 8);
            history(&mut view);
            set_live(&mut view, 45, 40, 8);
            view.page(12);
            let held = visible(&mut view);
            let mut canonical = view.review.unwrap();
            canonical.line += view.permanent.len();
            view.prepare_document_commit();
            assert!(!view.review_overlay);
            assert_eq!(view.review, Some(canonical));
            view.clear_overlay();
            for row in body(45) {
                view.append(vec![row], 0);
                view.ensure_wrapped();
                assert_eq!(
                    view.review,
                    Some(canonical),
                    "incremental commit must retain the future source anchor"
                );
            }
            view.set_overlay(
                vec![plain("STATUS"), plain("PROMPT")],
                Some((3, 1)),
                40,
                8,
                0,
            );
            assert_eq!(visible(&mut view), held);
            assert_eq!(view.review, Some(canonical));
            assert!(screen(&mut view).1.is_none());
        }

        #[test]
        fn discarding_live_body_reanchors_at_history_instead_of_a_new_unrelated_segment() {
            let mut view = Viewport::new(0, 40, 8);
            history(&mut view);
            set_live(&mut view, 45, 40, 8);
            view.page(12);
            assert!(view.review_overlay);
            view.clear_overlay();
            assert!(!view.review_overlay);
            let anchor = view.review;
            set_live(&mut view, 3, 40, 8);
            assert_eq!(view.review, anchor);
            assert!(!view.review_overlay);
            assert_eq!(visible(&mut view)[0], "HISTORY-002");
            view.page(isize::MIN);
            assert!(view.review.is_none());
        }

        #[test]
        fn finished_document_restores_parked_anchor_only_for_the_same_final_text() {
            let mut view = Viewport::new(0, 40, 8);
            history(&mut view);
            set_live(&mut view, 45, 40, 8);
            view.page(12);
            let held = visible(&mut view);
            let live_anchor = view.review.unwrap();
            let final_text = body(45)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            let permanent_count = view.permanent.len();

            view.finish_document(&final_text);
            assert!(view.overlay.rows.is_empty());
            assert_eq!(
                view.finished_review,
                Some((final_text.clone(), live_anchor))
            );
            assert!(!view.review_overlay);
            assert_eq!(view.review.unwrap().line, permanent_count - 1);

            view.prepare_finished_document(&final_text);
            assert!(view.finished_review.is_none());
            assert_eq!(
                view.review,
                Some(SourcePosition {
                    line: permanent_count + live_anchor.line,
                    grapheme: live_anchor.grapheme,
                })
            );
            view.append(body(45), 0);
            view.set_overlay(
                vec![plain("STATUS"), plain("PROMPT")],
                Some((3, 1)),
                40,
                8,
                0,
            );
            assert_eq!(visible(&mut view), held);
            assert!(!view.review_overlay);
        }

        #[test]
        fn error_or_cancel_text_discards_parked_anchor_without_mapping_to_future_rows() {
            for final_text in ["provider timeout", "request cancelled"] {
                let mut view = Viewport::new(0, 40, 8);
                history(&mut view);
                set_live(&mut view, 45, 40, 8);
                view.page(12);
                let streamed_text = body(45)
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n");
                view.finish_document(&streamed_text);
                let history_boundary = view.review;
                assert_eq!(history_boundary.unwrap().line, view.permanent.len() - 1);

                view.prepare_finished_document(final_text);
                assert!(view.finished_review.is_none());
                assert_eq!(view.review, history_boundary);
                assert!(!view.review_overlay);
                view.append(vec![plain(final_text)], 0);
                view.set_overlay(vec![plain("PROMPT")], Some((3, 0)), 40, 8, 0);
                assert_eq!(visible(&mut view)[0], "HISTORY-002");
                assert_eq!(view.review, history_boundary);
                assert!(export(&view).contains(final_text));
                assert!(!export(&view).contains("LIVE-"));
            }
        }

        #[test]
        fn idle_replacement_invalidates_a_parked_finished_document_anchor() {
            let mut view = Viewport::new(0, 40, 8);
            history(&mut view);
            set_live(&mut view, 45, 40, 8);
            view.page(12);
            let final_text = body(45)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            view.finish_document(&final_text);
            assert!(view.finished_review.is_some());
            let history_boundary = view.review;

            view.set_overlay(vec![plain("PROMPT idle")], Some((3, 0)), 40, 8, 0);
            assert!(view.finished_review.is_none());
            view.prepare_finished_document(&final_text);
            assert_eq!(view.review, history_boundary);
            assert!(!view.review_overlay);
            assert_eq!(visible(&mut view)[0], "HISTORY-002");
            view.page(isize::MIN);
            assert!(view.review.is_none());
            assert_eq!(screen(&mut view).1, Some((3, 7)));
        }

        #[test]
        fn navigation_during_finished_handoff_supersedes_the_parked_live_anchor() {
            let mut view = Viewport::new(0, 40, 8);
            history(&mut view);
            set_live(&mut view, 45, 40, 8);
            view.page(12);
            let final_text = body(45)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            view.finish_document(&final_text);
            let parked = view.finished_review.clone();
            assert!(parked.is_some());

            view.page(0);
            assert_eq!(
                view.finished_review, parked,
                "a no-op must preserve the host handoff anchor"
            );
            view.page(1);
            assert!(view.finished_review.is_none());
            let chosen_anchor = view.review;
            assert!(
                chosen_anchor.is_none(),
                "all committed history fits after the live body is removed"
            );

            view.prepare_finished_document(&final_text);
            assert_eq!(
                view.review, chosen_anchor,
                "publishing the answer must not undo the user's newer navigation"
            );
            assert!(!view.review_overlay);
            view.append(body(45), 0);
            view.set_overlay(vec![plain("PROMPT idle")], Some((3, 0)), 40, 8, 0);
            assert_eq!(visible(&mut view)[0], "LIVE-038");
            assert_eq!(
                visible(&mut view).last().map(String::as_str),
                Some("PROMPT idle")
            );
            assert_eq!(view.review, chosen_anchor);
        }

        #[test]
        fn api_commit_and_repeated_finish_export_body_only_once() {
            let _lock = super::global_test_lock();
            let mut out = Vec::new();
            let mut owner = Guard::enter(&mut out, 40, 8).unwrap();
            append(&mut out, vec![plain("COMMITTED")], 0).unwrap();
            paint_document(&mut out, document(45), 45, Some((3, 46)), 40, 8, 0).unwrap();
            page(&mut out, 12).unwrap();
            let held = {
                let mut locked = lock_slot();
                visible(locked.as_mut().unwrap())
            };
            let before_commit = out.len();
            prepare_document_commit();
            clear_overlay_deferred().unwrap();
            assert!(diagnostics().reviewing);
            assert_eq!(diagnostics().overlay_rows, 0);
            for row in body(45) {
                append_deferred(vec![row], 0).unwrap();
                assert!(diagnostics().reviewing);
            }
            assert_eq!(
                out.len(),
                before_commit,
                "a deferred commit must not paint intermediate history frames"
            );
            paint(
                &mut out,
                vec![plain("STATUS"), plain("PROMPT")],
                Some((3, 1)),
                40,
                8,
                0,
            )
            .unwrap();
            let after = {
                let mut locked = lock_slot();
                visible(locked.as_mut().unwrap())
            };
            assert_eq!(after, held);
            resume_latest(&mut out).unwrap();
            paint_document(&mut out, document(45), 45, Some((3, 46)), 40, 8, 0).unwrap();
            page(&mut out, 12).unwrap();
            let before_finish_event = out.len();
            finish_document_deferred("unfinished next response").unwrap();
            assert_eq!(
                out.len(),
                before_finish_event,
                "the turn-finished event must not paint before the host decides what to commit"
            );
            assert!(lock_slot().as_ref().unwrap().finished_review.is_some());
            resume_latest(&mut out).unwrap();
            assert!(lock_slot().as_ref().unwrap().finished_review.is_none());
            assert!(!diagnostics().reviewing);
            let start = out.len();
            owner.finish(&mut out).unwrap();
            let finished = out.len();
            owner.finish(&mut out).unwrap();
            assert_eq!(out.len(), finished);
            let saved = String::from_utf8(out[start..].to_vec()).unwrap();
            assert_eq!(saved.matches("COMMITTED").count(), 1);
            for n in 0..45 {
                assert_eq!(saved.matches(&format!("LIVE-{n:03}")).count(), 1);
            }
            assert!(!saved.contains("STATUS"));
            assert!(!saved.contains("PROMPT"));
        }
    }
}
