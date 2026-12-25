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

use ratatui::{
    style::Style,
    text::{Line, Span},
};

use super::BandRows;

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

/// Replace the session chrome without adding it to the transcript journal.
/// Painting is deferred until the next normal viewport repaint.
pub(crate) fn set_session_header(rows: Vec<Line<'static>>, level: i8) -> io::Result<()> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(());
    };
    view.ensure_open()?;
    view.session_header = rows;
    view.session_header_level = level;
    view.header_wrapped = WrapCache::default();
    view.painted = None;
    Ok(())
}

/// Physical rows available to one transcript page, after the fixed header
/// and current composer dock are reserved.
pub(crate) fn page_step() -> usize {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return 0;
    };
    view.ensure_wrapped();
    view.page_step()
}

/// Read-only diagnostics; inspecting these does not paint or take other locks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Diagnostics {
    pub owned: bool,
    pub document_painted: bool,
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
            document_painted: view.document_flow && view.panel.is_none() && view.painted.is_some(),
            active: view.active(),
            suspended: view.suspended,
            finishing: view.finishing,
            permanent_rows: view.permanent.len(),
            cached_physical_rows: view.wrapped.rows.len(),
            overlay_rows: view
                .panel
                .as_ref()
                .map_or(view.overlay.rows.len(), |panel| panel.rows.len()),
            reviewing: view.review.is_some(),
            width: view.width,
            height: view.height,
            overlay_origin: view.overlay_origin(),
            overlay_start_row: view.panel.as_ref().map_or_else(
                || view.overlay_window().0,
                |panel| Viewport::panel_window(panel, usize::from(view.height)).0,
            ),
        })
}

#[cfg(test)]
pub(crate) fn render_test_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Finish with the same in-memory writer even when a test assertion unwinds.
/// Guard's emergency cleanup can leave the slot occupied if the console is busy.
#[cfg(test)]
pub(super) fn test_viewport(width: u16, height: u16) -> impl Drop {
    struct TestViewport {
        guard: Guard,
        output: Vec<u8>,
        _serial: MutexGuard<'static, ()>,
    }

    impl Drop for TestViewport {
        fn drop(&mut self) {
            self.guard
                .finish(&mut self.output)
                .expect("finish test viewport");
        }
    }

    let serial = render_test_lock();
    let mut output = Vec::new();
    TestViewport {
        guard: Guard::enter(&mut output, width, height).expect("enter test viewport"),
        output,
        _serial: serial,
    }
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
    view.set_overlay_with_links(rows.into(), caret, width, height, level, links);
    view.repaint(out)?;
    Ok(true)
}

/// Paint an independent full-screen panel over the retained session canvas.
/// This does not add panel rows to the conversation or permanent journal; the
/// next regular paint restores the transcript.
pub(crate) fn paint_panel(
    out: &mut dyn Write,
    rows: Vec<Line<'static>>,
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
    view.set_panel(rows, caret, width, height, level);
    view.repaint(out)?;
    Ok(true)
}

/// Paint a growing document followed by a bottom dock. `body_rows` counts
/// logical rows, before terminal wrapping; input and status never enter history.
pub(super) fn paint_document(
    out: &mut dyn Write,
    rows: BandRows,
    body_rows: usize,
    status_rows: usize,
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
    view.set_document(rows, body_rows, status_rows, caret, width, height, level);
    view.repaint(out)?;
    Ok(true)
}

pub(crate) fn paint_prompt_with_links(
    out: &mut dyn Write,
    rows: Vec<Line<'static>>,
    caret: Option<(u16, usize)>,
    width: u16,
    height: u16,
    level: i8,
    links: &[super::ui::Hyperlink],
    status_rows: usize,
) -> io::Result<bool> {
    let mut guard = lock_slot();
    let Some(view) = guard.as_mut() else {
        return Ok(false);
    };
    view.ensure_open()?;
    if view.document_flow {
        let status_count = status_rows.min(rows.len());
        let body_rows = view.overlay.body_rows;
        // A focus/prompt update replaces the dock only. The logical body can
        // also include a transient footer after the shared Markdown rows.
        let previous = &view.overlay.rows;
        let retained = body_rows - previous.document_lines().len();
        let mut tail = Vec::with_capacity(retained + rows.len());
        tail.extend_from_slice(&previous.tail[..retained]);
        tail.extend(rows);
        let overlay = BandRows {
            document: previous.document.clone(),
            tail,
        };
        // Prompt coordinates already include status and border rows. Only the
        // retained logical body precedes them, before wrapping and clipping.
        let caret = caret.map(|(column, row)| (column, row.saturating_add(body_rows)));
        view.set_document(
            overlay,
            body_rows,
            status_count,
            caret,
            width,
            height,
            level,
        );
    } else {
        view.set_overlay_with_links(rows.into(), caret, width, height, level, links);
    }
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

pub(super) struct PhysicalRow {
    pub(super) line: Line<'static>,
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
    document_rows: usize,
    rows: Vec<PhysicalRow>,
}

impl WrapCache {
    // A streaming update can both edit a line and move the document/dock
    // boundary. Each invalidation may only shorten the cached source prefix.
    fn retain_prefix(&mut self, limit: usize) {
        self.source_rows = self.source_rows.min(limit);
        let retained = self
            .rows
            .partition_point(|row| row.source.line < self.source_rows);
        self.rows.truncate(retained);
    }
}

#[derive(Default)]
struct Overlay {
    rows: BandRows,
    body_rows: usize,
    status_rows: usize,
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
    session_header: Vec<Line<'static>>,
    session_header_level: i8,
    header_wrapped: WrapCache,
    overlay: Overlay,
    panel: Option<Overlay>,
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
            session_header: Vec::new(),
            session_header_level: 0,
            header_wrapped: WrapCache::default(),
            overlay: Overlay::default(),
            panel: None,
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
        self.panel = None;
    }

    fn set_document(
        &mut self,
        rows: impl Into<BandRows>,
        body_rows: usize,
        status_rows: usize,
        caret: Option<(u16, usize)>,
        width: u16,
        height: u16,
        level: i8,
    ) {
        self.panel = None;
        if !self.document_flow {
            self.wrapped = WrapCache::default();
        }
        // Temporarily detach the boundary: ordinary overlays replace documents,
        // whereas streaming paints extend the same source coordinates.
        self.overlay.body_rows = 0;
        self.set_overlay_with_links(rows.into(), caret, width, height, level, &[]);
        self.document_flow = true;
        self.overlay.body_rows = body_rows.clamp(
            self.overlay.rows.document_lines().len(),
            self.overlay.rows.len(),
        );
        self.overlay.status_rows = status_rows.min(
            self.overlay
                .rows
                .len()
                .saturating_sub(self.overlay.body_rows),
        );
        if self.overlay.body_rows == 0 {
            self.clear_live_review();
        }
    }

    fn set_overlay_with_links(
        &mut self,
        rows: BandRows,
        caret: Option<(u16, usize)>,
        width: u16,
        height: u16,
        level: i8,
        links: &[super::ui::Hyperlink],
    ) {
        self.panel = None;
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
            self.overlay.rows.shared_prefix(&rows)
        } else {
            0
        };
        if shared_prefix == 0 {
            self.overlay.wrapped = WrapCache::default();
        } else {
            self.overlay.wrapped.retain_prefix(shared_prefix);
        }
        self.width = width;
        self.height = height.max(1);
        self.overlay.rows = rows;
        links.clone_into(&mut self.overlay.links);
        self.overlay.caret = caret;
        self.overlay.level = level;
    }

    fn set_panel(
        &mut self,
        rows: Vec<Line<'static>>,
        caret: Option<(u16, usize)>,
        width: u16,
        height: u16,
        level: i8,
    ) {
        self.width = width.max(1);
        self.height = height.max(1);
        self.panel = Some(Overlay {
            rows: rows.into(),
            body_rows: 0,
            status_rows: 0,
            links: Vec::new(),
            caret,
            level,
            wrapped: WrapCache::default(),
        });
    }

    fn ensure_wrapped(&mut self) {
        if self.header_wrapped.width != self.width {
            self.header_wrapped = WrapCache {
                width: self.width,
                ..WrapCache::default()
            };
        }
        for (index, row) in self
            .session_header
            .iter()
            .enumerate()
            .skip(self.header_wrapped.source_rows)
        {
            wrap_line(
                row,
                index,
                self.width,
                self.session_header_level,
                &mut self.header_wrapped.rows,
            );
        }
        self.header_wrapped.source_rows = self.session_header.len();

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
            } else if index >= self.overlay.body_rows + self.overlay.status_rows {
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
        if self.overlay.wrapped.document_rows != self.overlay.body_rows {
            let boundary = self
                .overlay
                .wrapped
                .document_rows
                .min(self.overlay.body_rows);
            self.overlay.wrapped.retain_prefix(boundary);
            self.overlay.wrapped.document_rows = self.overlay.body_rows;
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

        if let Some(panel) = self.panel.as_mut() {
            if panel.wrapped.width != self.width {
                panel.wrapped = WrapCache {
                    width: self.width,
                    ..WrapCache::default()
                };
            }
            for (index, row) in panel
                .rows
                .iter()
                .enumerate()
                .skip(panel.wrapped.source_rows)
            {
                wrap_line(row, index, self.width, panel.level, &mut panel.wrapped.rows);
            }
            panel.wrapped.source_rows = panel.rows.len();
        }
    }

    fn review_top(&self) -> usize {
        let latest = self.document_len().saturating_sub(self.document_room());
        if self.review.is_none() || (self.document_flow && latest == 0) {
            return latest;
        }
        let Some(anchor) = self.review else {
            return latest;
        };
        let top = if self.review_overlay {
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
        };
        if self.document_flow {
            top.min(latest)
        } else {
            top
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
        Self::locate_caret(&self.overlay, self.width)
    }

    fn locate_caret(overlay: &Overlay, width: u16) -> Option<(u16, usize)> {
        let (column, source_line) = overlay.caret?;
        let source_line = source_line.min(overlay.rows.len().checked_sub(1)?);
        let mut target = None;
        // Diagnostics and dock paints locate this caret repeatedly. Wrapped
        // rows are sorted by source line, often thousands before the editor.
        let rows = &overlay.wrapped.rows;
        let first = rows.partition_point(|row| row.source.line < source_line);
        for (index, row) in rows.iter().enumerate().skip(first) {
            if row.source.line != source_line
                || (target.is_some() && row.source_column > usize::from(column))
            {
                break;
            }
            target = Some((
                usize::from(column)
                    .saturating_sub(row.source_column)
                    .min(usize::from(width.saturating_sub(1))) as u16,
                index,
            ));
        }
        target
    }

    fn overlay_window(&self) -> (usize, usize) {
        let height = usize::from(self.height).saturating_sub(self.header_height());
        let overlay = &self.overlay.wrapped.rows;
        let caret = self.overlay_caret();
        let mut overlay_start = overlay.len().saturating_sub(height);
        if let Some((_, row)) = caret
            && row < overlay_start
        {
            overlay_start = row;
        }
        if self.document_flow {
            let body = self.body_physical_rows();
            overlay_start = overlay_start.max(body);
        }
        let overlay_end = overlay_start.saturating_add(height).min(overlay.len());
        (overlay_start, overlay_end)
    }

    fn overlay_origin(&self) -> Option<u16> {
        if !self.active() {
            return None;
        }
        if self.panel.is_some() {
            return Some(0);
        }
        if !self.document_flow && self.review.is_some() {
            return None;
        }
        if self.overlay.wrapped.rows.is_empty() {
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

    fn header_height(&self) -> usize {
        // The prompt already fits its input and result rows to the terminal.
        // Let the header yield before clipping that dock on a short screen.
        let dock_rows = if self.document_flow && self.overlay.caret.is_some() {
            self.overlay.wrapped.rows.len() - self.body_physical_rows()
        } else {
            0
        };
        self.header_wrapped
            .rows
            .len()
            .min(usize::from(self.height).saturating_sub(dock_rows))
    }

    fn document_room(&self) -> usize {
        let height = usize::from(self.height).saturating_sub(self.header_height());
        if self.document_flow {
            let (start, end) = self.overlay_window();
            height.saturating_sub(end - start)
        } else {
            height
        }
    }

    fn page_step(&self) -> usize {
        self.document_room()
    }

    fn document_visible_rows(&self) -> (Vec<Option<&PhysicalRow>>, Option<(u16, usize)>) {
        let height = usize::from(self.height);
        let header_height = self.header_height();
        let content_height = height.saturating_sub(header_height);
        let body = self.body_physical_rows();
        // Status and composer share a contiguous, caret-aware physical window.
        let (dock_start, dock_end) = self.overlay_window();
        let dock_rows = dock_end - dock_start;
        let body_capacity = content_height.saturating_sub(dock_rows);
        let document = self.document_len();
        let latest = document.saturating_sub(body_capacity);
        let start = if self.document_flow && self.review.is_none() {
            latest
        } else {
            self.review_top()
        };
        let has_readable_history =
            body_capacity > 0 && self.review.is_some() && document > body_capacity;
        let mut rows: Vec<_> = self.header_wrapped.rows[..header_height]
            .iter()
            .map(Some)
            .collect();
        let body_rows = self
            .wrapped
            .rows
            .iter()
            .chain(self.overlay.wrapped.rows[..body].iter())
            .skip(start)
            .take(body_capacity)
            .map(Some)
            .collect::<Vec<_>>();
        rows.extend(body_rows);
        rows.resize(height - dock_rows, None);
        let dock_origin = rows.len();
        rows.extend(
            self.overlay.wrapped.rows[dock_start..dock_end]
                .iter()
                .map(Some),
        );
        let caret = self.overlay_caret().and_then(|(column, row)| {
            (!has_readable_history
                && (dock_start..dock_end).contains(&row)
                && self.overlay.wrapped.rows[row].source.line
                    >= self.overlay.body_rows + self.overlay.status_rows)
                .then(|| (column, dock_origin + (row - dock_start)))
        });
        (rows, caret)
    }

    fn visible_rows(&self) -> (Vec<Option<&PhysicalRow>>, Option<(u16, usize)>) {
        if let Some(panel) = self.panel.as_ref() {
            let height = usize::from(self.height);
            let caret = Self::locate_caret(panel, self.width);
            let start = Self::panel_window(panel, height).0;
            let mut rows: Vec<_> = panel
                .wrapped
                .rows
                .iter()
                .skip(start)
                .take(height)
                .map(Some)
                .collect();
            let visible_caret = caret.and_then(|(column, row)| {
                (row >= start && row < start.saturating_add(height))
                    .then_some((column, row - start))
            });
            rows.resize(height, None);
            return (rows, visible_caret);
        }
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

    fn panel_window(panel: &Overlay, height: usize) -> (usize, usize) {
        let rows = &panel.wrapped.rows;
        let mut start = rows.len().saturating_sub(height);
        if let Some((_, caret_row)) = Self::locate_caret(panel, panel.wrapped.width)
            && caret_row < start
        {
            start = caret_row;
        }
        (start, start.saturating_add(height).min(rows.len()))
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

#[cfg(test)]
#[path = "../../tests/tui-layout/viewport.rs"]
mod layout_tests;

#[cfg(test)]
mod document_tests {
    use super::*;
    use crate::tty::{BandKind, LiveBand, ui};
    use std::sync::Arc;

    #[test]
    fn streamed_markdown_shares_each_generation_and_reflows_restyled_rows() {
        let _viewport = test_viewport(24, 8);
        let mut band = LiveBand::with_rows(24, 8);
        let mut text = String::new();
        for piece in [
            "保留   空格  \n\n标题",
            "\n===\n\n| 字 | 列 |",
            "\n| --- | --- |\n| 内容 | 甲 |\n\n",
            "```rust\n    let 中文",
            " = 1;  \n```",
        ] {
            let old = band.document_rows.get().map(Arc::downgrade);
            text.push_str(piece);
            band.push(BandKind::Assistant, piece).unwrap();
            band.repaint_at(&mut io::sink(), 0).unwrap();
            assert!(old.is_none_or(|doc| doc.upgrade().is_none()));
            let current = band.document_rows.get().unwrap();
            let expected = ui::session_canonical_assistant(&text, &band.theme);
            assert_eq!(current.as_slice(), expected);
            let mut physical = Vec::new();
            for (index, line) in expected.iter().enumerate() {
                wrap_document_line(line, index, 24, 0, &mut physical);
            }
            let guard = lock_slot();
            let view = guard.as_ref().unwrap();
            assert!(Arc::ptr_eq(
                current,
                view.overlay.rows.document.as_ref().unwrap()
            ));
            assert!(Arc::ptr_eq(
                current,
                band.printed
                    .as_ref()
                    .unwrap()
                    .2
                    .rows
                    .document
                    .as_ref()
                    .unwrap()
            ));
            let actual = &view.overlay.wrapped.rows[..view.body_physical_rows()];
            assert!(
                actual
                    .iter()
                    .map(|r| &r.line)
                    .eq(physical.iter().map(|r| &r.line))
            );
        }
    }

    #[test]
    fn shared_document_survives_focus_prompt_and_width_changes() {
        let _viewport = test_viewport(40, 8);
        let mut band = LiveBand::with_rows(40, 8);
        let mut out = Vec::new();
        band.push(BandKind::Assistant, &"长回答  正文  \n".repeat(128))
            .unwrap();
        band.repaint_at(&mut out, 0).unwrap();
        let document = band.document_rows.get().unwrap().clone();
        out.clear();
        band.repaint_at(&mut out, 0).unwrap();
        assert!(out.is_empty());
        assert!(invalidate());
        band.repaint_at(&mut out, 0).unwrap();
        assert!(!out.is_empty());
        band.resize_for(&mut out, 9, 6).unwrap();
        band.repaint_at(&mut out, 0).unwrap();
        assert_eq!((diagnostics().width, diagnostics().height), (9, 6));
        let prompt = vec![Line::from("状态"), Line::from("❯ 草稿")];
        paint_prompt_with_links(&mut out, prompt, Some((2, 1)), 9, 6, 0, &[], 1).unwrap();
        let guard = lock_slot();
        let view = guard.as_ref().unwrap();
        assert!(Arc::ptr_eq(
            &document,
            view.overlay.rows.document.as_ref().unwrap()
        ));
        assert_eq!(view.overlay.caret, Some((2, document.len() + 1)));
        let (visible, caret) = view.visible_rows();
        let (_, y) = caret.unwrap();
        assert_eq!(visible[y].unwrap().line.to_string(), "❯ 草稿");
    }

    #[test]
    fn test_viewport_releases_ownership_on_unwind() {
        let failure = std::panic::catch_unwind(|| {
            let _viewport = test_viewport(32, 8);
            panic!("simulated layout failure");
        });
        assert_eq!(
            failure.unwrap_err().downcast_ref::<&str>(),
            Some(&"simulated layout failure")
        );
        let _next = test_viewport(32, 8);
        assert!(active());
    }

    #[test]
    fn streaming_rewraps_changed_tail_when_body_grows_or_shrinks() {
        let mut view = Viewport::new(1, 8, 8);
        let mut render = |body: &[&'static str]| {
            let rows = body.iter().copied().map(Line::from).collect::<Vec<_>>();
            view.set_document(rows, body.len(), 0, None, 8, 8, 0);
            view.ensure_wrapped();
            view.visible_rows()
                .0
                .into_iter()
                .flatten()
                .map(|row| row.line.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(render(&["stable", "par"]), ["stable", "par"]);
        assert_eq!(
            render(&["stable", "part中文!", "next"]),
            ["stable", "part中文", "!", "next"]
        );
        assert_eq!(render(&["stable", "merged"]), ["stable", "merged"]);
    }

    #[test]
    fn prompt_repaint_keeps_the_caret_on_the_input_row() {
        let _viewport = test_viewport(12, 8);
        let mut out = io::sink();
        let body = [Line::from("this answer wraps"), Line::from("next")];
        for body_rows in 0..=body.len() {
            let rows = body[..body_rows].to_vec();
            paint_document(&mut out, rows.into(), body_rows, 0, None, 12, 8, 0).unwrap();
            for (status_rows, border) in [(0, false), (1, false), (0, true), (1, true)] {
                let mut rows = vec![Line::from("busy"); status_rows];
                if border {
                    rows.push(Line::from("────"));
                }
                let caret = Some((2, rows.len()));
                rows.extend([Line::from("❯ draft"), Line::from("footer")]);
                paint_prompt_with_links(&mut out, rows, caret, 12, 8, 0, &[], status_rows).unwrap();

                let guard = lock_slot();
                let view = guard.as_ref().unwrap();
                assert_eq!(view.overlay.body_rows, body_rows);
                assert_eq!(view.overlay.status_rows, status_rows);
                let (visible, caret) = view.visible_rows();
                assert_eq!(
                    caret,
                    Some((2, 6)),
                    "body={body_rows}, status={status_rows}, border={border}"
                );
                assert_eq!(visible[6].unwrap().line.to_string(), "❯ draft");
            }
        }
    }

    #[test]
    fn short_document_reserves_the_prompt_and_result_before_the_header() {
        let mut view = Viewport::new(1, 136, 8);
        view.session_header = vec![Line::from("CodeNess"), Line::from("in project")];
        view.append(vec![Line::from("first"), Line::from("second")], 0);
        let rows = ["answer", "╭──╮", "❯ ", "╰──╯", "Failed to rewind"];
        let paint = |view: &mut Viewport, height| {
            let rows = rows.into_iter().map(Line::from).collect::<Vec<_>>();
            view.set_document(rows, 1, 0, Some((2, 2)), 136, height, 0);
            view.ensure_wrapped();
        };
        paint(&mut view, 8);
        assert_eq!(view.page_step(), 2);
        view.page(1);
        let anchor = view.review.expect("reviewing earlier history");
        for height in [6, 5, 4] {
            paint(&mut view, height);
            assert_eq!(view.page_step(), 0);
            view.page(-1);
            let (visible, caret) = view.visible_rows();
            assert_eq!(caret, Some((2, usize::from(height) - 3)));
            let result = visible.last().unwrap().unwrap();
            assert_eq!(result.line.to_string(), "Failed to rewind");
            assert_eq!(view.review, Some(anchor));
        }
        paint(&mut view, 8);
        assert_eq!(view.header_height(), 2);
        assert_eq!(view.review_top(), 0);
        assert_eq!(view.visible_rows().1, None);
        view.page(-1);
        assert_eq!(view.visible_rows().1, Some((2, 5)));
    }

    #[test]
    fn short_document_window_keeps_the_caret_on_the_input_row() {
        let mut view = Viewport::new(1, 32, 8);
        view.session_header = vec![Line::from("CodeNess")];
        let lines = ["answer", "busy", "border", "❯ draft", "footer"];
        for height in 1..=8 {
            let rows = lines.into_iter().map(Line::from).collect::<Vec<_>>();
            view.set_document(rows, 1, 1, Some((2, 3)), 32, height, 0);
            view.ensure_wrapped();
            let (visible, caret) = view.visible_rows();
            assert_eq!(visible.len(), usize::from(height), "height={height}");
            let (column, row) = caret.expect("visible composer caret");
            assert_eq!(column, 2);
            assert_eq!(visible[row].unwrap().line.to_string(), "❯ draft");
        }
    }
}

/// Give the left-aligned conversation a reading column while keeping its source
/// rows intact. The dock and dialogs continue to use the terminal's full width.
/// Soft continuations retain the message gutter, and prose breaks between words.
pub(super) fn wrap_document_line(
    line: &Line<'static>,
    source_line: usize,
    width: u16,
    level: i8,
    rows: &mut Vec<PhysicalRow>,
) {
    if width < 8 {
        wrap_line(line, source_line, width, level, rows);
        return;
    }
    let inset = super::ui::design::conversation_rail_inset(width) as u16;
    let reading_width = super::ui::design::conversation_width(usize::from(width));
    let prefix = line.spans.first().filter(|span| {
        let text = span.content.as_ref();
        Span::raw(text).width() <= 12
            && (text.trim_start().starts_with("Tool:")
                || matches!(
                    text.trim(),
                    "❯" | "●"
                        | "·"
                        | "┆"
                        | "▎"
                        | "✦"
                        | "∴"
                        | "◇"
                        | "│"
                        | "✓"
                        | "✗"
                        | "◌"
                        | "!"
                )
                || (!text.is_empty() && text.chars().all(|c| c == ' ')))
    });
    let user_card_background = prefix
        .filter(|span| span.content.trim() == super::ui::design::USER_MARKER.trim())
        .and_then(|span| span.style.bg);
    // Canonical code rows carry a separate, non-copying rail after the role
    // gutter. Retain both on soft continuations, not only in Ctrl+O's renderer.
    let code_rail = prefix
        .and_then(|_| line.spans.get(1))
        .filter(|span| span.content == "│ " && line.style.bg.is_some());
    let role_width = prefix.map_or(0, Span::width);
    let prefix_width = role_width + code_rail.map_or(0, Span::width);
    let prefix_glyphs = prefix.map_or(0, |span| span.styled_graphemes(line.style).count())
        + code_rail.map_or(0, |span| span.styled_graphemes(line.style).count());
    let room = reading_width
        .saturating_sub(usize::from(inset))
        .saturating_sub(prefix_width)
        .max(1);
    let repeat_rail = prefix.is_some_and(|span| span.content.contains(['┆', '▎', '│']));
    let literal = user_card_background.is_none()
        && (line.style.bg.is_some() || line.spans.iter().any(|span| span.style.bg.is_some()));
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
        let mut spans = vec![Span::raw(" ".repeat(usize::from(inset)))];
        if let Some(prefix) = prefix {
            spans.push(if at == 0 || repeat_rail {
                prefix.clone()
            } else {
                Span::raw(" ".repeat(role_width))
            });
        }
        if let Some(rail) = code_rail {
            spans.push(rail.clone());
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
        if let Some(background) = user_card_background {
            for span in &mut wrapped.spans {
                span.style = span.style.bg(background);
            }
            let padding = usize::from(width).saturating_sub(wrapped.width());
            if padding > 0 {
                wrapped.spans.push(Span::styled(
                    " ".repeat(padding),
                    Style::default().bg(background),
                ));
            }
        }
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
