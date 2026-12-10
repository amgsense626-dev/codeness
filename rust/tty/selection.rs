//! Port of the pure text-selection state machine in
//! `src/ink/selection.ts` (state struct, start/update/finish/clear,
//! bounds, shift, and focus movement).
//!
//! Legacy selection is line-based in 0-indexed screen coordinates, stored
//! as ANCHOR (drag start) + FOCUS (current position); rendering normalizes
//! to start ≤ end. Everything is expressed over PLAIN-TEXT rows plus a
//! [`Viewport`] instead of Legacy's cell buffer: word bounds come from
//! [`word_bounds_at`], a line span ends at the row's last character (legacy
//! ends it at `screen.width - 1`; the trailing blank cells beyond the text
//! are trimmed on copy either way), and the screen-dependent halves —
//! scroll-row capture ([`capture_scrolled_rows`]) and the highlight overlay
//! ([`apply_selection_overlay`]) — take the rows / `ratatui::Buffer` the
//! caller already holds. The buffer is a plain `Buffer`, so both are
//! testable without a terminal ([`Buffer::empty`]).
//!
//! Row layout supplies the non-copyable gutter and the logical break before
//! each screen row. Scroll capture retains that break with the selected text.

use crate::tty::copy_layout::{CopyLayout, RowBreak};
use ratatui::{
    buffer::Buffer,
    style::{Color, Modifier, Style},
    text::Span,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub col: i32,
    pub row: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanKind {
    Word,
    Line,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SelectionState {
    pub anchor: Option<Point>,
    pub focus: Option<Point>,
    pub is_dragging: bool,
    pub anchor_span: Option<(Point, Point, SpanKind)>,
    pub scrolled_off_above: Vec<String>,
    pub scrolled_off_below: Vec<String>,
    scrolled_off_above_before: Vec<RowBreak>,
    scrolled_off_below_before: Vec<RowBreak>,
    // Scrolling clamps the highlight's columns to screen edges. Keep the
    // original copy endpoints for when their partially selected rows return.
    copy_anchor_col: Option<i32>,
    copy_focus_col: Option<i32>,
    pub virtual_anchor_row: Option<i32>,
    pub virtual_focus_row: Option<i32>,
    pub last_press_had_alt: bool,
}

impl Default for SelectionState {
    fn default() -> Self {
        Self {
            anchor: None,
            focus: None,
            is_dragging: false,
            anchor_span: None,
            scrolled_off_above: Vec::new(),
            scrolled_off_below: Vec::new(),
            scrolled_off_above_before: Vec::new(),
            scrolled_off_below_before: Vec::new(),
            copy_anchor_col: None,
            copy_focus_col: None,
            virtual_anchor_row: None,
            virtual_focus_row: None,
            last_press_had_alt: false,
        }
    }
}

/// `createSelectionState`.
pub fn create_selection_state() -> SelectionState {
    SelectionState::default()
}

/// `startSelection`: a fresh drag begins; focus stays `None` until real
/// motion, so a bare click never highlights.
pub fn start_selection(state: &mut SelectionState, col: i32, row: i32) {
    state.anchor = Some(Point { col, row });
    state.focus = None;
    state.is_dragging = true;
    state.anchor_span = None;
    reset_scroll_captures(state);
    state.virtual_anchor_row = None;
    state.virtual_focus_row = None;
    state.last_press_had_alt = false;
}

/// `updateSelection`: first motion at the anchor cell is a no-op (a bare
/// click must not become a 1-cell selection).
pub fn update_selection(state: &mut SelectionState, col: i32, row: i32) {
    if !state.is_dragging {
        return;
    }
    if state.focus.is_none()
        && state
            .anchor
            .is_some_and(|anchor| anchor.col == col && anchor.row == row)
    {
        return;
    }
    reset_focus_capture(state);
    state.focus = Some(Point { col, row });
}

/// `finishSelection`: keep anchor/focus so the highlight stays visible.
pub fn finish_selection(state: &mut SelectionState) {
    state.is_dragging = false;
}

/// `clearSelection`.
pub fn clear_selection(state: &mut SelectionState) {
    *state = SelectionState::default();
}

/// `selectionBounds`: normalized (start ≤ end) or `None`.
pub fn selection_bounds(state: &SelectionState) -> Option<(Point, Point)> {
    let (anchor, focus) = (state.anchor?, state.focus?);
    if point_cmp(anchor, focus) != std::cmp::Ordering::Greater {
        Some((anchor, focus))
    } else {
        Some((focus, anchor))
    }
}

fn point_cmp(a: Point, b: Point) -> std::cmp::Ordering {
    a.row.cmp(&b.row).then(a.col.cmp(&b.col))
}

// Order the logical endpoints before projecting them to the window. Once an
// endpoint leaves, its clamped screen cell stands for an entire edge row.
fn visible_copy_bounds(state: &SelectionState) -> Option<(Point, Point)> {
    let (anchor, focus) = (state.anchor?, state.focus?);
    let first_row = anchor.row.min(focus.row);
    let last_row = anchor.row.max(focus.row);
    let logical = |at: Point, virtual_row: Option<i32>, copy_col: Option<i32>| Point {
        row: match virtual_row {
            Some(r) if r < at.row && !state.scrolled_off_above.is_empty() => r,
            Some(r) if r > at.row && !state.scrolled_off_below.is_empty() => r,
            _ => at.row,
        },
        col: copy_col.unwrap_or(at.col),
    };
    let a = logical(anchor, state.virtual_anchor_row, state.copy_anchor_col);
    let f = logical(focus, state.virtual_focus_row, state.copy_focus_col);
    let (start, end) = if point_cmp(a, f).is_gt() {
        (f, a)
    } else {
        (a, f)
    };
    let first_row = first_row.max(start.row);
    let last_row = last_row.min(end.row);
    (first_row <= last_row).then_some((
        Point {
            row: first_row,
            col: if first_row == start.row { start.col } else { 0 },
        },
        Point {
            row: last_row,
            col: if last_row == end.row {
                end.col
            } else {
                i32::MAX
            },
        },
    ))
}

/// `isCellSelected`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_cell_selected(state: &SelectionState, col: i32, row: i32) -> bool {
    let Some((start, end)) = selection_bounds(state) else {
        return false;
    };
    if row < start.row || row > end.row {
        return false;
    }
    if row == start.row && col < start.col {
        return false;
    }
    if row == end.row && col > end.col {
        return false;
    }
    true
}

/// `moveFocus`: keyboard extension drops to char mode and forgets any
/// virtual focus row; the anchor (and its virtual row) stays put.
pub fn move_focus(state: &mut SelectionState, col: i32, row: i32) {
    if state.focus.is_none() {
        return;
    }
    reset_focus_capture(state);
    state.anchor_span = None;
    state.focus = Some(Point { col, row });
    state.virtual_focus_row = None;
}

fn reset_focus_capture(state: &mut SelectionState) {
    state.copy_focus_col = None;
    if let (Some(raw), Some(focus)) = (state.virtual_focus_row, state.focus) {
        if raw < focus.row {
            state.scrolled_off_above.clear();
            state.scrolled_off_above_before.clear();
        } else if raw > focus.row {
            state.scrolled_off_below.clear();
            state.scrolled_off_below_before.clear();
        }
    }
}

fn clamp(value: i32, min: i32, max: i32) -> i32 {
    value.clamp(min, max)
}

/// `shiftAnchor`: drag-to-scroll — the anchor follows its content, focus
/// stays at the mouse.
pub fn shift_anchor(state: &mut SelectionState, d_row: i32, min_row: i32, max_row: i32) {
    let Some(anchor) = state.anchor else {
        return;
    };
    let raw = state.virtual_anchor_row.unwrap_or(anchor.row) + d_row;
    state.anchor = Some(Point {
        col: anchor.col,
        row: clamp(raw, min_row, max_row),
    });
    state.virtual_anchor_row = (raw < min_row || raw > max_row).then_some(raw);
    if let Some((lo, hi, kind)) = state.anchor_span {
        let shift = |point: Point| Point {
            col: point.col,
            row: clamp(point.row + d_row, min_row, max_row),
        };
        state.anchor_span = Some((shift(lo), shift(hi), kind));
    }
}

fn capture_debt(state: &SelectionState, top: i32, bottom: i32) -> (usize, usize) {
    let mut above = 0;
    let mut below = 0;
    for row in [state.virtual_anchor_row, state.virtual_focus_row]
        .into_iter()
        .flatten()
    {
        above = above.max(top.saturating_sub(row).max(0) as usize);
        below = below.max(row.saturating_sub(bottom).max(0) as usize);
    }
    (above, below)
}

fn reconcile_captures(state: &mut SelectionState, old: (usize, usize), top: i32, bottom: i32) {
    let (above, below) = capture_debt(state, top, bottom);
    // Returning rows are nearest the window: the tail above, the head below.
    let keep = state
        .scrolled_off_above
        .len()
        .saturating_sub(old.0.saturating_sub(above));
    state.scrolled_off_above.truncate(keep);
    state.scrolled_off_above_before.truncate(keep);
    let excess = keep.saturating_sub(above);
    state.scrolled_off_above.drain(..excess);
    state.scrolled_off_above_before.drain(..excess);

    let returned = old
        .1
        .saturating_sub(below)
        .min(state.scrolled_off_below.len());
    state.scrolled_off_below.drain(..returned);
    state.scrolled_off_below_before.drain(..returned);
    state.scrolled_off_below.truncate(below);
    state.scrolled_off_below_before.truncate(below);
}

/// `shiftSelection`: keyboard scroll — anchor AND focus track the content.
/// Overshoot on both ends past one edge clears (no ghost highlight);
/// shrinking debt pops the off-screen accumulators.
pub fn shift_selection(
    state: &mut SelectionState,
    d_row: i32,
    min_row: i32,
    max_row: i32,
    width: i32,
) {
    let (Some(anchor), Some(focus)) = (state.anchor, state.focus) else {
        return;
    };
    let v_anchor = state.virtual_anchor_row.unwrap_or(anchor.row) + d_row;
    let v_focus = state.virtual_focus_row.unwrap_or(focus.row) + d_row;
    if (v_anchor < min_row && v_focus < min_row) || (v_anchor > max_row && v_focus > max_row) {
        clear_selection(state);
        return;
    }
    let old_debt = capture_debt(state, min_row, max_row);
    let shift = |point: Point, v_row: i32| {
        if v_row < min_row {
            Point {
                col: 0,
                row: min_row,
            }
        } else if v_row > max_row {
            Point {
                col: width - 1,
                row: max_row,
            }
        } else {
            Point {
                col: point.col,
                row: v_row,
            }
        }
    };
    state.anchor = Some(shift(anchor, v_anchor));
    state.focus = Some(shift(focus, v_focus));
    state.virtual_anchor_row = (v_anchor < min_row || v_anchor > max_row).then_some(v_anchor);
    state.virtual_focus_row = (v_focus < min_row || v_focus > max_row).then_some(v_focus);
    reconcile_captures(state, old_debt, min_row, max_row);
    if let Some((lo, hi, kind)) = state.anchor_span {
        let shift_span = |point: Point| {
            let row = point.row + d_row;
            if row < min_row {
                Point {
                    col: 0,
                    row: min_row,
                }
            } else if row > max_row {
                Point {
                    col: width - 1,
                    row: max_row,
                }
            } else {
                Point {
                    col: point.col,
                    row,
                }
            }
        };
        state.anchor_span = Some((shift_span(lo), shift_span(hi), kind));
    }
}

/// `shiftSelectionForFollow`: follow-scroll — anchor AND focus track the
/// text (both ends are text-anchored, unlike drag's [`shift_anchor`]).
/// Both ends strictly past the TOP edge clears and returns `true` so the
/// caller can notify subscribers; a one-sided overshoot clamps and records
/// virtual rows (so a later keyboard scroll computes debt from the true
/// pre-clamp position). Landing exactly at `min_row` stays valid.
pub fn shift_selection_for_follow(
    state: &mut SelectionState,
    d_row: i32,
    min_row: i32,
    max_row: i32,
) -> bool {
    let Some(anchor) = state.anchor else {
        return false;
    };
    let raw_anchor = state.virtual_anchor_row.unwrap_or(anchor.row) + d_row;
    let raw_focus = state
        .focus
        .map(|focus| state.virtual_focus_row.unwrap_or(focus.row) + d_row);
    if raw_anchor < min_row && raw_focus.is_some_and(|f| f < min_row) {
        clear_selection(state);
        return true;
    }
    state.anchor = Some(Point {
        col: anchor.col,
        row: clamp(raw_anchor, min_row, max_row),
    });
    if let (Some(focus), Some(raw)) = (state.focus, raw_focus) {
        state.focus = Some(Point {
            col: focus.col,
            row: clamp(raw, min_row, max_row),
        });
    }
    state.virtual_anchor_row = (raw_anchor < min_row || raw_anchor > max_row).then_some(raw_anchor);
    state.virtual_focus_row = raw_focus.filter(|raw| *raw < min_row || *raw > max_row);
    if let Some((lo, hi, kind)) = state.anchor_span {
        let shift = |point: Point| Point {
            col: point.col,
            row: clamp(point.row + d_row, min_row, max_row),
        };
        state.anchor_span = Some((shift(lo), shift(hi), kind));
    }
    false
}

/// Character classes for double-click word expansion (`selection.ts`'s
/// `charClass`): 0 = whitespace, 1 = word (iTerm2's
/// `[\p{L}\p{N}_/.\-+~\\]`), 2 = other punctuation.
fn char_class(character: char) -> u8 {
    if character == ' ' {
        0
    } else if character.is_alphanumeric()
        || matches!(character, '_' | '/' | '.' | '-' | '+' | '~' | '\\')
    {
        1
    } else {
        2
    }
}

struct RowGlyph<'a> {
    start: usize,
    end: usize,
    char_offset: usize,
    symbol: &'a str,
}

fn row_glyphs(line: &str) -> impl Iterator<Item = RowGlyph<'_>> {
    let boundaries = super::cursor::grapheme_boundaries(line);
    let mut characters = line
        .char_indices()
        .chain(std::iter::once((line.len(), '\0')));
    let mut column = 0;
    let mut char_offset = 0;
    let mut byte = characters.next().map_or(0, |(index, _)| index);
    boundaries.into_iter().skip(1).filter_map(move |next| {
        let (end_byte, _) = characters.nth(next - char_offset - 1)?;
        let symbol = &line[byte..end_byte];
        let width = Span::raw(symbol).width();
        let glyph = RowGlyph {
            start: column,
            end: column + width,
            char_offset,
            symbol,
        };
        char_offset = next;
        byte = end_byte;
        column += width;
        (width > 0).then_some(glyph)
    })
}

/// Bounds of the same-class run at (`col`, `row`) in terminal columns.
pub fn word_bounds_at(rows: &[String], col: usize, row: usize) -> Option<(usize, usize)> {
    let line = rows.get(row)?;
    let glyphs: Vec<_> = row_glyphs(line).collect();
    let index = glyphs
        .iter()
        .position(|glyph| (glyph.start..glyph.end).contains(&col))?;
    let class = |index: usize| glyphs[index].symbol.chars().next().map(char_class);
    let selected_class = class(index);
    let mut lo = index;
    while lo > 0 && class(lo - 1) == selected_class {
        lo -= 1;
    }
    let mut hi = index;
    while hi + 1 < glyphs.len() && class(hi + 1) == selected_class {
        hi += 1;
    }
    Some((glyphs[lo].start, glyphs[hi].end - 1))
}

/// Select the word at (`col`, `row`): sets anchor/focus and the word
/// anchor span so a subsequent drag extends word-by-word. No-op out of
/// bounds, like legacy.
pub fn select_word_at(state: &mut SelectionState, rows: &[String], col: usize, row: usize) {
    let Some((lo, hi)) = word_bounds_at(rows, col, row) else {
        return;
    };
    let lo_point = Point {
        col: lo as i32,
        row: row as i32,
    };
    let hi_point = Point {
        col: hi as i32,
        row: row as i32,
    };
    reset_scroll_captures(state);
    state.anchor = Some(lo_point);
    state.focus = Some(hi_point);
    state.is_dragging = true;
    state.anchor_span = Some((lo_point, hi_point, SpanKind::Word));
}

/// `hasSelection`.
pub fn has_selection(state: &SelectionState) -> bool {
    state.anchor.is_some() && state.focus.is_some()
}

/// Select the entire row at `row` (line multi-click): sets anchor/focus
/// and the line anchor span so a subsequent drag extends line-by-line.
/// `None` rows are a no-op, like legacy's out-of-bounds guard.
pub fn select_line_at(state: &mut SelectionState, rows: &[String], row: usize) {
    let Some((lo, hi)) = line_bounds(rows, row) else {
        return;
    };
    state.anchor = Some(lo);
    state.focus = Some(hi);
    state.is_dragging = true;
    state.anchor_span = Some((lo, hi, SpanKind::Line));
}

/// Extend a word/line-mode selection to the word/line at (`col`, `row`)
/// (`selection.ts` `extendSelection`). The anchor span (the original
/// multi-clicked word/line) stays selected; the selection grows from
/// that span to the word/line at the current mouse position. Word mode
/// falls back to the raw cell when the mouse is over an out-of-bounds
/// position, so dragging past the text still extends. No-op when not
/// dragging or when there is no anchor span (char mode).
pub fn extend_selection(state: &mut SelectionState, rows: &[String], col: i32, row: i32) {
    if !state.is_dragging {
        return;
    }
    let Some((span_lo, span_hi, kind)) = state.anchor_span else {
        return;
    };
    let (mouse_lo, mouse_hi) = match kind {
        SpanKind::Word => {
            let bounds = if col >= 0 && row >= 0 {
                word_bounds_at(rows, col as usize, row as usize)
            } else {
                None
            };
            match bounds {
                Some((lo, hi)) => (
                    Point {
                        col: lo as i32,
                        row,
                    },
                    Point {
                        col: hi as i32,
                        row,
                    },
                ),
                None => (Point { col, row }, Point { col, row }),
            }
        }
        SpanKind::Line => {
            if rows.is_empty() {
                let clamped = row.clamp(0, 0);
                (
                    Point {
                        col: 0,
                        row: clamped,
                    },
                    Point {
                        col: 0,
                        row: clamped,
                    },
                )
            } else {
                let clamped = row.clamp(0, rows.len() as i32 - 1) as usize;
                let (lo, hi) = line_bounds(rows, clamped).unwrap_or((
                    Point {
                        col: 0,
                        row: clamped as i32,
                    },
                    Point {
                        col: 0,
                        row: clamped as i32,
                    },
                ));
                (lo, hi)
            }
        }
    };
    if point_cmp(mouse_hi, span_lo) == std::cmp::Ordering::Less {
        // Mouse target ends before anchor span: extend backward.
        state.anchor = Some(span_hi);
        state.focus = Some(mouse_lo);
    } else if point_cmp(mouse_lo, span_hi) == std::cmp::Ordering::Greater {
        // Mouse target starts after anchor span: extend forward.
        state.anchor = Some(span_lo);
        state.focus = Some(mouse_hi);
    } else {
        // Mouse overlaps the anchor span: just select the anchor span.
        state.anchor = Some(span_lo);
        state.focus = Some(span_hi);
    }
}

/// Whether a single ASCII char can belong to a plain-text URL run
/// (`isUrlChar`, `selection.ts:260-265`): printable ASCII minus the
/// terminal URL delimiters `<>"'` + backtick + space. Restricting to
/// single-codeunit ASCII keeps cell-count === string-index, so the
/// column-span check in [`find_plain_text_url_at`] is exact.
pub fn is_url_char(character: char) -> bool {
    (0x21..=0x7e).contains(&(character as u32))
        && !matches!(character, '<' | '>' | '"' | '\'' | '`' | ' ')
}

/// Scan plain-text `rows` for a plain-text URL at (`col`, `row`).
/// Port of `findPlainTextUrlAt` (`selection.ts:272-366`) over plain-text
/// rows instead of a cell buffer — the second half of legacy's
/// `getHyperlinkAt` (`ink.tsx:1293-1303`). The primary source is the
/// frame's OSC 8 cell map, which a click consults first; this scan only
/// answers cells that map does not cover, replicating the terminal's own
/// Cmd+Click URL detection that fullscreen mode's mouse tracking
/// intercepts. `tty`'s OSC 8 producer runs the same run grammar, so the
/// painted span and the clickable span cannot disagree.
///
/// The click is measured in terminal columns; non-ASCII glyphs and
/// delimiters separate URL runs.
///
/// Returns the URL only when a `(?:https?|file)://` scheme anchor sits
/// at or before the click and the click lands inside the trimmed URL:
/// trailing sentence punctuation `. , ; : ! ?` is stripped, and a
/// trailing closer `) ] }` is stripped only when unbalanced
/// (`/wiki/Foo_(bar)` keeps its `)`). A run holding two schemes
/// (`https://a.com,https://b.com`) returns the URL under the click, not
/// the greedy match of both.
pub fn find_plain_text_url_at(rows: &[String], col: usize, row: usize) -> Option<String> {
    let line = rows.get(row)?;
    let glyph = row_glyphs(line).find(|glyph| (glyph.start..glyph.end).contains(&col))?;
    if !glyph.symbol.is_ascii() || glyph.symbol.len() != 1 {
        return None;
    }
    let col = glyph.char_offset;
    let chars: Vec<char> = line.chars().collect();
    if col >= chars.len() || !is_url_char(chars[col]) {
        return None;
    }
    let mut lo = col;
    while lo > 0 && is_url_char(chars[lo - 1]) {
        lo -= 1;
    }
    let mut hi = col;
    while hi + 1 < chars.len() && is_url_char(chars[hi + 1]) {
        hi += 1;
    }
    let token: String = chars[lo..=hi].iter().collect();
    let click_idx = col - lo;
    let mut url_start: Option<usize> = None;
    let mut url_end = token.len();
    let mut search_from = 0;
    // `(?:https?|file)://` anchors, left to right: the last anchor at or
    // before the click opens the URL, the next one closes it.
    loop {
        let Some(rest) = token.get(search_from..) else {
            break;
        };
        let Some(relative) = find_scheme_anchor(rest) else {
            break;
        };
        let anchor = search_from + relative;
        if anchor > click_idx {
            url_end = anchor;
            break;
        }
        url_start = Some(anchor);
        search_from = anchor + 1;
    }
    let start = url_start?;
    let mut url = token[start..url_end].to_owned();
    while let Some(last) = url.chars().last() {
        if ".,;:!?".contains(last) {
            url.truncate(url.len() - last.len_utf8());
            continue;
        }
        let opener = match last {
            ')' => '(',
            ']' => '[',
            '}' => '{',
            _ => break,
        };
        let opens = url.chars().filter(|&c| c == opener).count();
        let closes = url.chars().filter(|&c| c == last).count();
        if closes > opens {
            url.truncate(url.len() - last.len_utf8());
        } else {
            break;
        }
    }
    // The scheme test already guarantees click >= URL start; check the
    // right edge so a click on stripped punctuation is not a URL hit.
    if click_idx >= start + url.len() {
        return None;
    }
    Some(url)
}

/// Byte offset of the next `(?:https?|file)://` anchor in `haystack`.
fn find_scheme_anchor(haystack: &str) -> Option<usize> {
    ["https://", "http://", "file://"]
        .iter()
        .filter_map(|scheme| haystack.find(scheme))
        .min()
}

/// The whole row at `row` (line multi-click). `None` when the row does
/// not exist. An empty row has lo = hi = col 0.
pub fn line_bounds(rows: &[String], row: usize) -> Option<(Point, Point)> {
    let line = rows.get(row)?;
    let len = Span::raw(line).width();
    let last = len.saturating_sub(1) as i32;
    Some((
        Point {
            col: 0,
            row: row as i32,
        },
        Point {
            col: last,
            row: row as i32,
        },
    ))
}

// ---------------------------------------------------------------------------
// Selection API: the entry points the event loop calls.
//
// The primitives above are the port of `selection.ts`; these wrappers are the
// port of the *call sites* in `ink.tsx`/`App.tsx` that decide WHICH primitive
// applies, so `tty` never re-derives that policy inline:
//
//   scroll / follow-scroll  [`shift_selection_on_scroll`]     (ink.tsx:463-513)
//   keyboard scroll         [`shift_selection_on_key_scroll`] (ink.tsx:1168-1178)
//   shift+arrow extend      [`extend_focus`]                  (ink.tsx:1188-1233)
//   mouse drag extend       [`drag_extend`]                   (ink.tsx:1348-1357)
//   URL at point            [`url_at_point`]                  (ink.tsx:1293-1303)
//
// Each returns what the caller needs to notify subscribers (legacy fires its
// selection listeners whenever the selection can have been cleared) without
// the caller inspecting `anchor`/`focus` itself.
// ---------------------------------------------------------------------------

/// The viewport the selection math clamps to: legacy's scrollbox body —
/// `min_row` = `viewportTop`, `max_row` = `viewportBottom`, `width` =
/// `screen.width` (`ink.tsx:470-475`, `ink.tsx:1168-1170`). Rows are
/// 0-indexed frame coordinates inside that box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub top: i32,
    pub bottom: i32,
    pub width: i32,
}

impl Viewport {
    /// `top`/`bottom` are INCLUSIVE rows; `width` is the screen width in
    /// cells. A degenerate box is normalized (bottom >= top, width >= 1) so
    /// the clamp helpers cannot invert their bounds.
    pub fn new(top: i32, bottom: i32, width: i32) -> Self {
        Self {
            top,
            bottom: bottom.max(top),
            width: width.max(1),
        }
    }

    /// `row >= viewportTop && row <= viewportBottom` (`ink.tsx:470`,
    /// `ink.tsx:501`) — the "is this selection on scrollbox content" test.
    pub fn contains_row(self, row: i32) -> bool {
        row >= self.top && row <= self.bottom
    }

    /// `screen.width - 1`: the col a clamped focus or a line end lands on
    /// (`ink.tsx:1198`).
    pub fn last_col(self) -> i32 {
        self.width - 1
    }
}

/// What a scroll/extend call did. Only [`ScrollShift::Cleared`] forces the
/// caller to notify subscribers — legacy fires its listeners on auto-clear so
/// the footer copy/escape hint disappears (`ink.tsx:506-511`,
/// `ink.tsx:1171-1177`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollShift {
    /// Nothing moved: no selection, or it is not on scrollbox content.
    Nothing,
    /// Drag-to-scroll: only the anchor followed the text.
    Dragged,
    /// Follow/keyboard scroll: both ends (and the span) followed the text.
    Followed,
    /// Both ends overshot one edge; the selection is gone.
    Cleared,
}

impl ScrollShift {
    /// Whether the selection was dropped, i.e. subscribers must be notified.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn cleared(self) -> bool {
        matches!(self, Self::Cleared)
    }
}

/// Scroll-shift for the frame path — `ink.tsx:463-513`. Picks the primitive
/// for the live selection, in legacy's order:
///
/// 1. no anchor → [`ScrollShift::Nothing`] (a bare click has no row to
///    follow);
/// 2. the anchor must sit on scrollbox content (`ink.tsx:470`) — a
///    footer/prompt/StickyPromptHeader selection is on static text, so the
///    scroll does not move what is under it; shifting and clamping it would
///    teleport it into the box;
/// 3. `is_dragging` → [`shift_anchor`] only (focus tracks the live mouse),
///    [`ScrollShift::Dragged`];
/// 4. a focus OUTSIDE the viewport pins the selection (`ink.tsx:488-501`): a
///    drag released in the footer mixes two coordinate spaces, so neither
///    shift nor capture may run → [`ScrollShift::Nothing`];
/// 5. otherwise [`shift_selection_for_follow`] → [`ScrollShift::Followed`],
///    or [`ScrollShift::Cleared`] when both ends left the top edge.
///
/// `d_row` is the row delta of the CONTENT, i.e. legacy's `-delta`: a pane
/// that scrolled DOWN by `delta` rows (its scroll offset grew) moves the
/// selected text UP, so pass `-delta`.
pub fn shift_selection_on_scroll(
    state: &mut SelectionState,
    d_row: i32,
    viewport: Viewport,
) -> ScrollShift {
    let Some(anchor) = state.anchor else {
        return ScrollShift::Nothing;
    };
    if !viewport.contains_row(anchor.row) {
        return ScrollShift::Nothing;
    }
    if state.is_dragging {
        shift_anchor(state, d_row, viewport.top, viewport.bottom);
        return ScrollShift::Dragged;
    }
    if state
        .focus
        .is_some_and(|focus| !viewport.contains_row(focus.row))
    {
        return ScrollShift::Nothing;
    }
    if shift_selection_for_follow(state, d_row, viewport.top, viewport.bottom) {
        return ScrollShift::Cleared;
    }
    ScrollShift::Followed
}

/// Keyboard scroll (`ink.tsx:1168-1178` `shiftSelectionForScroll`, guarded the
/// way the real handler guards it in `ScrollKeybindingHandler.tsx:413-434`
/// `translateSelectionForJump`): PgUp/PgDn/ctrl+u/d move BOTH ends plus the
/// anchor span — no mouse holds focus in place, so the highlight must walk
/// with the text. A jump that puts both ends past the same edge clears (no
/// ghost cell in a corner) and reports [`ScrollShift::Cleared`]; the caller
/// may notify subscribers, safe here because this runs from a key handler,
/// not inside the render pass.
///
/// Guards, in legacy's order: nothing selected (no anchor, or a bare click
/// with no focus — `shiftSelection` needs both) → `Nothing`; either end off
/// the scrollbox (`ScrollKeybindingHandler.tsx:422-427`, the same pair of
/// checks as [`shift_selection_on_scroll`]) → `Nothing`, so a footer/prompt
/// selection is pinned instead of teleported.
///
/// `d_row` is the content delta of the jump AFTER the boundary clamp — legacy
/// computes `actual = clamp(cur + delta) - cur` and skips on `actual == 0`
/// (`:428-434`), passing `-actual` when scrolling down (`:435-444`). Callers
/// that cannot clamp should pass the raw delta and treat `Followed` as
/// best-effort.
pub fn shift_selection_on_key_scroll(
    state: &mut SelectionState,
    d_row: i32,
    viewport: Viewport,
) -> ScrollShift {
    if !has_selection(state) {
        return ScrollShift::Nothing;
    }
    let (anchor, focus) = (state.anchor.unwrap(), state.focus.unwrap());
    if !viewport.contains_row(anchor.row) || !viewport.contains_row(focus.row) {
        return ScrollShift::Nothing;
    }
    shift_selection(state, d_row, viewport.top, viewport.bottom, viewport.width);
    if !has_selection(state) {
        return ScrollShift::Cleared;
    }
    ScrollShift::Followed
}

/// Keyboard focus moves for shift+arrow/hand extension (`FocusMove`,
/// `selection.ts:425-431`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusMove {
    Left,
    Right,
    Up,
    Down,
    LineStart,
    LineEnd,
}

/// Shift-extend (`ink.tsx:1188-1233` `moveSelectionFocus`): move the focus
/// one step; the anchor stays put so the highlight grows or shrinks relative
/// to it. Returns whether the focus actually moved — legacy returns early on
/// a no-op so no subscriber fires.
///
/// Exactly legacy's geometry:
/// * `Left`/`Right` wrap across row boundaries (shift+left at col 0 lands on
///   the last col of the row above, like native macOS text editing);
/// * `Up`/`Down` clamp at the viewport edges — no scroll-to-extend;
/// * `LineStart`/`LineEnd` jump to col 0 / `width - 1`;
/// * the move drops to char mode ([`move_focus`]): shift+arrow after a
///   double-clicked word extends char-by-char from the word edge;
/// * no focus (a bare click) → `false`, nothing moves.
pub fn extend_focus(state: &mut SelectionState, viewport: Viewport, step: FocusMove) -> bool {
    let Some(focus) = state.focus else {
        return false;
    };
    let max_col = viewport.last_col();
    let (mut col, mut row) = (focus.col, focus.row);
    match step {
        FocusMove::Left => {
            if col > 0 {
                col -= 1;
            } else if row > viewport.top {
                col = max_col;
                row -= 1;
            }
        }
        FocusMove::Right => {
            if col < max_col {
                col += 1;
            } else if row < viewport.bottom {
                col = 0;
                row += 1;
            }
        }
        FocusMove::Up => {
            if row > viewport.top {
                row -= 1;
            }
        }
        FocusMove::Down => {
            if row < viewport.bottom {
                row += 1;
            }
        }
        FocusMove::LineStart => col = 0,
        FocusMove::LineEnd => col = max_col,
    }
    if col == focus.col && row == focus.row {
        return false;
    }
    move_focus(state, col, row);
    true
}

/// Mouse drag extend (`ink.tsx:1348-1357` `handleSelectionDrag`): word/line
/// mode snaps to the word/line under the mouse, char mode tracks the exact
/// cell. The span — not a mode flag — decides, exactly as legacy does: a
/// double-click seeds both the span and the drag.
pub fn drag_extend(state: &mut SelectionState, rows: &[String], col: i32, row: i32) {
    if state.anchor_span.is_some() {
        extend_selection(state, rows, col, row);
    } else {
        update_selection(state, col, row);
    }
}

/// URL at point — the plain-text fallback half of legacy's `getHyperlinkAt`
/// (`ink.tsx:1293-1303`). The cell map is consulted first: the transcript
/// render publishes the frame's OSC 8 regions (`InteractiveState::frame_links`,
/// with the cells they cover) and `hyperlink_at` tries those before falling
/// through to this scan, so a link the paint wrapped answers from the map.
/// Only some rows carry regions today (the assistant / thinking rows legacy
/// hyperlinks, measured in cells), so every other row — and every URL the map
/// does not cover — is answered here.
///
/// Resolution time is unchanged from legacy: the URL is resolved on release,
/// the caller arms the 500 ms `MULTI_CLICK_TIMEOUT` deferral, and a
/// double-click cancels the pending open (`App.tsx:650-681`, `:603-609`).
/// Emitting the paint-time OSC 8 wrap is not this function's decision either;
/// that hop is gated on the ported `supportsHyperlinks()` check.
///
/// Legacy's negative-coordinate guards (`c < 0`, `row < 0`) fold into the
/// `i32` signature: a click left of or above the frame has no URL instead of
/// panicking.
///
/// Character class and trimming are [`find_plain_text_url_at`]'s, i.e.
/// legacy's [`is_url_char`] class plus the trailing-punctuation / unbalanced
/// closer rules. The scan is ROW-LOCAL, as legacy's is: `rows` must be the
/// logical lines a user sees, so a caller that renders wrapped rows has to
/// hand in the joined line — otherwise only the clicked row's segment of a
/// wrapped URL is returned (there is no continuation flag to follow).
pub fn url_at_point(rows: &[String], col: i32, row: i32) -> Option<String> {
    if col < 0 || row < 0 {
        return None;
    }
    find_plain_text_url_at(rows, col as usize, row as usize)
}

// ---------------------------------------------------------------------------
// Scroll seam: capture-then-shift as ONE call.
//
// Legacy splits every scroll that must keep a selection alive into a pair:
// `captureScrolledRows` grabs the rows about to leave the viewport (into
// `scrolledOffAbove`/`Below` so the copied text survives), then a shift
// (`shiftAnchor` / `shiftSelection` / `shiftSelectionForFollow`) moves the
// endpoint so the SAME rows cannot be captured twice. `ink.tsx:476-483` calls
// the pairing load-bearing: "Keep capture inside each shift branch so the
// pairing can't be broken by a new guard."
//
// The seamed API below is that pair, and it is why follow-scroll was reported
// blocked: the Rust port had the shift half ([`shift_selection_on_scroll`],
// [`shift_selection_on_key_scroll`]) but nothing captured, and nothing could —
// the rows live in the caller's frame. Both halves are pure over
// (selection, plain rows, viewport), so the seam belongs HERE and the caller
// needs one call site instead of three coordinated ones.
// ---------------------------------------------------------------------------

/// Extract a row in inclusive screen columns. Missing rows and nonsensical
/// ranges contribute no glyphs; a wide glyph is included from either cell.
fn row_text(rows: &[String], row: i32, lo: i32, hi: i32) -> String {
    if row < 0 || lo > hi || lo < 0 {
        return String::new();
    }
    let Some(line) = rows.get(row as usize) else {
        return String::new();
    };
    text_in_columns(line, lo as usize, hi as usize)
}

pub(super) fn text_in_columns(line: &str, lo: usize, hi: usize) -> String {
    if lo > hi {
        return String::new();
    }
    row_glyphs(line)
        .skip_while(|glyph| glyph.end <= lo)
        .take_while(|glyph| glyph.start <= hi)
        .map(|glyph| glyph.symbol)
        .collect()
}

fn copy_fragment(
    rows: &[String],
    layouts: &[CopyLayout],
    row: i32,
    (start, end): (Point, Point),
    last_col: i32,
) -> (RowBreak, String) {
    let layout = layouts.get(row as usize).copied().unwrap_or_default();
    let lo = if row == start.row { start.col } else { 0 };
    let hi = if row == end.row {
        end.col.min(last_col)
    } else {
        last_col
    };
    let prefix = i32::try_from(layout.prefix).unwrap_or(i32::MAX);
    (layout.before, row_text(rows, row, lo.max(prefix), hi))
}

pub(super) fn selected_text_with_layout(
    state: &SelectionState,
    rows: &[String],
    layouts: &[CopyLayout],
) -> Option<String> {
    selection_bounds(state)?;
    let mut text = String::new();
    let mut first = true;
    let mut append = |before: RowBreak, part: &str| {
        if !first {
            match before {
                RowBreak::Hard => text.push('\n'),
                RowBreak::Soft(spaces) => text.extend(std::iter::repeat_n(' ', spaces)),
            }
        }
        first = false;
        text.push_str(part);
    };
    for (i, part) in state.scrolled_off_above.iter().enumerate() {
        append(
            state
                .scrolled_off_above_before
                .get(i)
                .copied()
                .unwrap_or_default(),
            part,
        );
    }
    if let Some((start, end)) = visible_copy_bounds(state) {
        let end_row = i32::try_from(rows.len())
            .unwrap_or(i32::MAX)
            .saturating_sub(1);
        for row in start.row.max(0)..=end.row.min(end_row) {
            let (before, part) = copy_fragment(rows, layouts, row, (start, end), i32::MAX);
            append(before, &part);
        }
    }
    for (i, part) in state.scrolled_off_below.iter().enumerate() {
        append(
            state
                .scrolled_off_below_before
                .get(i)
                .copied()
                .unwrap_or_default(),
            part,
        );
    }
    (!text.is_empty()).then_some(text)
}

/// `captureScrolledRows` (`selection.ts:813-875`) over plain rows: record the
/// selected text of rows [`first_row`, `last_row`] that are about to leave the
/// viewport, and reset the anchor's col constraint to the full-width edge once
/// its own row has been captured.
///
/// `side = Above` is legacy's `'above'`: rows leaving the TOP (content is being
/// dragged/streamed down, so the anchor is the start), appended in reading
/// order because the newest rows sit closest to the on-screen content.
/// `side = Below` is `'below'`: rows leaving the BOTTOM, prepended, same
/// reason.
///
/// Two details carried over verbatim because they are what keep copy equal to
/// highlight:
/// * only rows that INTERSECT the selection are captured — rows outside it
///   were never selected;
/// * after capturing the boundary row, `anchor.col` AND both `anchor_span`
///   cols are reset to the edge. The col constraint was already applied to
///   the captured text; keeping it would truncate whatever content the
///   re-clamped endpoint now points at. Legacy resets both span sides (not
///   just the near one) because a blocked reversal can flip the drag
///   direction, and `extendSelection` would then read the opposite side.
///
/// Without layout metadata, rows have no gutter and start a hard line.
///
/// No-op when nothing is selected or the range is empty/the wrong way round,
/// which is legacy's `!b || firstRow > lastRow` guard.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn capture_scrolled_rows(
    state: &mut SelectionState,
    rows: &[String],
    first_row: i32,
    last_row: i32,
    side: ScrollSide,
    viewport: Viewport,
) {
    capture_scrolled_rows_with_layout(state, rows, &[], first_row, last_row, side, viewport);
}

fn capture_scrolled_rows_with_layout(
    state: &mut SelectionState,
    rows: &[String],
    layouts: &[CopyLayout],
    first_row: i32,
    last_row: i32,
    side: ScrollSide,
    viewport: Viewport,
) {
    let Some((start, end)) = selection_bounds(state) else {
        return;
    };
    let Some(bounds) = visible_copy_bounds(state) else {
        return;
    };
    let lo = first_row.max(bounds.0.row);
    let hi = last_row.min(bounds.1.row);
    if lo > hi {
        return;
    }
    let width = viewport.width;
    let (mut breaks, mut captured): (Vec<_>, Vec<_>) = (lo..=hi)
        .map(|row| copy_fragment(rows, layouts, row, bounds, width - 1))
        .unzip();
    if !layouts.is_empty() {
        if let Some(p) = state.anchor.filter(|p| (lo..=hi).contains(&p.row)) {
            state.copy_anchor_col.get_or_insert(p.col);
        }
        if let Some(p) = state.focus.filter(|p| (lo..=hi).contains(&p.row)) {
            state.copy_focus_col.get_or_insert(p.col);
        }
    }
    match side {
        ScrollSide::Above => {
            state.scrolled_off_above.append(&mut captured);
            state.scrolled_off_above_before.append(&mut breaks);
            if state.anchor.is_some_and(|anchor| anchor.row == start.row) && lo == start.row {
                if let Some(mut anchor) = state.anchor {
                    anchor.col = 0;
                    state.anchor = Some(anchor);
                }
                if let Some((span_lo, span_hi, kind)) = state.anchor_span {
                    state.anchor_span = Some((
                        Point {
                            col: 0,
                            row: span_lo.row,
                        },
                        Point {
                            col: width - 1,
                            row: span_hi.row,
                        },
                        kind,
                    ));
                }
            }
        }
        ScrollSide::Below => {
            captured.append(&mut state.scrolled_off_below);
            breaks.append(&mut state.scrolled_off_below_before);
            state.scrolled_off_below = captured;
            state.scrolled_off_below_before = breaks;
            if state.anchor.is_some_and(|anchor| anchor.row == end.row) && hi == end.row {
                if let Some(mut anchor) = state.anchor {
                    anchor.col = width - 1;
                    state.anchor = Some(anchor);
                }
                if let Some((span_lo, span_hi, kind)) = state.anchor_span {
                    state.anchor_span = Some((
                        Point {
                            col: 0,
                            row: span_lo.row,
                        },
                        Point {
                            col: width - 1,
                            row: span_hi.row,
                        },
                        kind,
                    ));
                }
            }
        }
    }
}

/// Which viewport edge rows are leaving (`captureScrolledRows`'s `'above'` /
/// `'below'` argument).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollSide {
    /// Rows scroll out the TOP: dragging down / content streaming up.
    Above,
    /// Rows scroll out the BOTTOM: dragging up.
    Below,
}

/// Capture the rows an in-flight scroll is about to push out of the viewport.
///
/// Returns `false` when legacy would NOT capture — no anchor, an anchor off the
/// scrollbox, or (not dragging) a focus outside it — and the callers return
/// before shifting, so capture and shift stay paired.
///
/// That last guard is the one that matters: `ink.tsx:488-501` falls through to
/// "neither shift NOR capture" for a selection straddling the box edge, because
/// capturing while nothing shifts lets the same viewport rows re-intersect every
/// frame and grow `scrolledOffAbove` without bound (`ink.tsx:476-483`).
///
/// `d_row` is the CONTENT delta, exactly as in [`shift_selection_on_scroll`]:
/// a pane that scrolled DOWN by `delta` rows passes `-delta`. The capture range
/// is derived from it, so it cannot disagree with the shift:
/// * `d_row < 0` (content moved up): rows `[top, top + |d_row| - 1]` leave the
///   top → [`ScrollSide::Above`] (`ink.tsx:485`);
/// * `d_row > 0` (content moved down): rows
///   `[bottom - d_row + 1, bottom]` leave the bottom → [`ScrollSide::Below`]
///   (`ScrollKeybindingHandler.tsx:695`, the drag-to-scroll tick).
fn capture_for_scroll(
    state: &mut SelectionState,
    rows: &[String],
    layouts: &[CopyLayout],
    d_row: i32,
    viewport: Viewport,
) -> bool {
    let Some(anchor) = state.anchor else {
        return false;
    };
    if d_row == 0 || !viewport.contains_row(anchor.row) {
        return false;
    }
    // The drag branch is exempt from the focus guard: `shiftAnchor` ignores
    // focus, so the anchor really does move with the content.
    if !state.is_dragging
        && state
            .focus
            .is_some_and(|focus| !viewport.contains_row(focus.row))
    {
        return false;
    }
    if d_row < 0 {
        let count = d_row.saturating_neg();
        capture_scrolled_rows_with_layout(
            state,
            rows,
            layouts,
            viewport.top,
            viewport.top.saturating_add(count - 1).min(viewport.bottom),
            ScrollSide::Above,
            viewport,
        );
    } else {
        capture_scrolled_rows_with_layout(
            state,
            rows,
            layouts,
            viewport.bottom.saturating_sub(d_row - 1).max(viewport.top),
            viewport.bottom,
            ScrollSide::Below,
            viewport,
        );
    }
    true
}

/// The follow-scroll seam: capture the rows this scroll pushes out of the
/// viewport, then let the selection walk with the content
/// ([`shift_selection_on_scroll`]'s policy — anchor only while dragging, both
/// ends otherwise).
///
/// This is legacy's `ink.tsx:462-513` block in ONE call: the capture range is
/// derived from the same `d_row` the shift uses, so the pairing `ink.tsx:476-483`
/// calls load-bearing cannot be broken by a caller. `rows` must be the FRAME
/// rows (what is on screen at viewport rows `top..=bottom`), because capture
/// reads the text the user is looking at.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn scroll_selection(
    state: &mut SelectionState,
    rows: &[String],
    d_row: i32,
    viewport: Viewport,
) -> ScrollShift {
    scroll_selection_with_layout(state, rows, &[], d_row, viewport)
}

pub(super) fn scroll_selection_with_layout(
    state: &mut SelectionState,
    rows: &[String],
    layouts: &[CopyLayout],
    d_row: i32,
    viewport: Viewport,
) -> ScrollShift {
    if !capture_for_scroll(state, rows, layouts, d_row, viewport) {
        return ScrollShift::Nothing;
    }
    let old_debt = capture_debt(state, viewport.top, viewport.bottom);
    let shift = shift_selection_on_scroll(state, d_row, viewport);
    reconcile_captures(state, old_debt, viewport.top, viewport.bottom);
    shift
}

/// The keyboard-scroll seam: capture, then [`shift_selection_on_key_scroll`]
/// (`translateSelectionForJump`, `ScrollKeybindingHandler.tsx:413-446`). Both
/// ends plus the anchor span move — no mouse holds focus in place.
///
/// A jump that clears the selection (`ScrollShift::Cleared`) also discards the
/// rows just captured: legacy's `clearSelection` resets both accumulators
/// (`selection.ts:122-134`), so a cleared selection has nothing left to copy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn scroll_selection_on_key_scroll(
    state: &mut SelectionState,
    rows: &[String],
    d_row: i32,
    viewport: Viewport,
) -> ScrollShift {
    scroll_selection_on_key_scroll_with_layout(state, rows, &[], d_row, viewport)
}

pub(super) fn scroll_selection_on_key_scroll_with_layout(
    state: &mut SelectionState,
    rows: &[String],
    layouts: &[CopyLayout],
    d_row: i32,
    viewport: Viewport,
) -> ScrollShift {
    if !has_selection(state)
        || !state
            .focus
            .is_some_and(|focus| viewport.contains_row(focus.row))
        || !capture_for_scroll(state, rows, layouts, d_row, viewport)
    {
        return ScrollShift::Nothing;
    }
    shift_selection_on_key_scroll(state, d_row, viewport)
}

// ---------------------------------------------------------------------------
// Streaming follow-scroll: the at-bottom state legacy keeps on the scroll node.
//
// [`scroll_selection`] above is the CONSUMER of a follow delta — legacy's
// `ink.tsx:461-513` block. The half that was missing is the producer: every
// frame `render-node-to-output.ts:756-795` recomputes `followDelta` from the
// scroll node's geometry and parks it for `ink.tsx` to consume (`:100-104`).
// A port with no producer has no delta to hand the seam, which is why
// follow-scroll looked "blocked on the scroll owner" when only the selection
// half was ever missing.
//
// [`TranscriptFollow`] is that producer, kept pure: it owns legacy's tri-state
// sticky flag, the previous frame's heights AND the scroll node's
// `pendingScrollDelta`, and it is TOLD this frame's geometry. No terminal, no
// clock, no global.
//
// The pending delta is where the port now matches legacy's shape as well as its
// guard. Legacy parks `scrollBy` steps in `node.pendingScrollDelta` and drains
// them over later frames, so its `scrollTop` lags the wheel; the caller here
// still applies its own offset at once (every other scroll reader — the
// renderer, the selection capture, the drag tick — wants the offset that is on
// screen), but the frame only DRAWS the slice `drainProportional` allows and
// re-queues the rest (`:796-849`), writing the drawn offset back to the caller.
// So a burst is spread over frames exactly as legacy spreads it, while
// `pendingScrollDelta < 0` (`:751-752`, `:767`) and `scrollTopBeforeFollow`
// (`:756`, read at `:787`) keep the meanings they have in legacy.
//
// The guarded shape is reachable even though the port moves the offset itself:
// `scroll_down` deliberately does not clamp (`scroll_events_move_the_transcript_viewport_only`
// pins the unclamped store), so an up-step from a past-the-end offset still
// leaves `offset >= prev_max`, which the positional test reads as "at the
// bottom" (`:764-766`). The guard then keeps the stick broken — the restore at
// `:780-785` lives inside the guarded branch — and keeps the follow from
// publishing a `followDelta` on a frame the user was scrolling away from. The
// drain rides on the same two values: `queue_scroll` records the base and the
// step, `observe` returns the slice it drew and keeps the rest queued.
// ---------------------------------------------------------------------------

/// Legacy's tri-state `node.stickyScroll` (`render-node-to-output.ts:757-758`).
///
/// `undefined` means "never written by a user action", and the read falls
/// through to the ScrollBox's `stickyScroll` attribute, which is `true`
/// (`FullscreenLayout.tsx:361`). So [`StickyScroll::Unset`] and
/// [`StickyScroll::On`] decide alike; only `Off` behaves differently, because
/// only `Off` is what the at-bottom restore rewrites (`:780-785`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StickyScroll {
    /// Never written by a user action: decided by the attribute default, which
    /// is "pinned".
    #[default]
    Unset,
    /// `scrollToBottom()` / `scroll:bottom` (`ScrollKeybindingHandler.tsx:836-837`).
    On,
    /// `scrollTo()` / `scrollBy()` (`:840`, `:858`, `:876`): the user moved the
    /// viewport imperatively, so stop re-pinning it under them.
    Off,
}

impl StickyScroll {
    /// `node.stickyScroll ?? Boolean(node.attributes['stickyScroll'])`
    /// (`render-node-to-output.ts:757-758`), the attribute being `true`.
    pub fn pinned(self) -> bool {
        self != Self::Off
    }
}

/// `Math.max(0, scrollHeight - innerHeight)` — the same expression at
/// `render-node-to-output.ts:725` and `ScrollKeybindingHandler.tsx:694`.
fn max_scroll_rows(content_rows: usize, viewport_rows: usize) -> usize {
    content_rows.saturating_sub(viewport_rows)
}

/// `SCROLL_MIN_PER_FRAME` (`render-node-to-output.ts:110`): the least a native
/// terminal advances per frame. Above it the drain is proportional, so a burst
/// catches up in log₄ frames while its tail decelerates.
pub const SCROLL_MIN_PER_FRAME: i32 = 4;

/// How many of `pending` rows one frame may apply, and how many are left for
/// the next one (`drainProportional`, `render-node-to-output.ts:161-177`).
///
/// `cap` is `max(1, viewport_rows - 1)`, not the viewport: legacy keeps the
/// step inside `innerHeight - 1` so the DECSTBM blit+shift fast path can fire
/// (`:166-167`). `step` is `max(MIN, floor(abs*3/4))` — ~3/4 of what is left,
/// so a 40-row burst lands as 9, 9, 9, 9, 4 on a 10-row viewport, and a step
/// at or below it drains in full (the `scroll:lineUp`/`lineDown` case: one row
/// is always one frame).
///
/// `pending == i32::MIN` and absurd viewports are the only overflow risks;
/// `saturating_mul` / `saturating_sub` answer both without changing any
/// reachable value.
fn drain_proportional(pending: i32, viewport_rows: usize) -> (i32, i32) {
    let abs = pending.saturating_abs();
    let cap = i32::try_from(viewport_rows.saturating_sub(1))
        .unwrap_or(i32::MAX)
        .max(1);
    let step = cap
        .min(abs.saturating_mul(3) / 4)
        .max(SCROLL_MIN_PER_FRAME.min(cap));
    if abs <= step {
        return (pending, 0);
    }
    let applied = if pending > 0 { step } else { -step };
    (applied, pending.saturating_sub(applied))
}

/// `SCROLL_INSTANT_THRESHOLD` (`render-node-to-output.ts:117`): at or below
/// this many pending rows the xterm.js drain applies them ALL in one frame, so
/// a slow wheel click is an instant jump rather than micro-stutter.
const SCROLL_INSTANT_THRESHOLD: i32 = 5;

/// `SCROLL_HIGH_PENDING` (`:118`): from here up a fast flick uses the HIGH step.
const SCROLL_HIGH_PENDING: i32 = 12;

/// `SCROLL_STEP_MED` (`:119`): pending in `(INSTANT, HIGH)` catches up at this
/// many rows per frame.
const SCROLL_STEP_MED: i32 = 2;

/// `SCROLL_STEP_HIGH` (`:120`): pending at or above HIGH moves at this many
/// rows per frame, keeping the animation smooth instead of jumping.
const SCROLL_STEP_HIGH: i32 = 3;

/// `SCROLL_MAX_PENDING` (`:121`): surplus beyond this animation window is
/// snapped in the first frame so a big flick does not coast.
const SCROLL_MAX_PENDING: i32 = 30;

/// `drainAdaptive` (`render-node-to-output.ts:124-157`): the xterm.js host's
/// per-frame step, returned as `(applied, remaining)`.
///
/// Legacy writes `remaining` back to `node.pendingScrollDelta`, and `0` here is
/// its `undefined` (`:155-156`). Order is legacy's:
///
/// 1. `abs > SCROLL_MAX_PENDING` snaps `abs - MAX` rows immediately and works on
///    a `MAX`-row window from there (the window's step/remainder still applies,
///    which is why a 40-row burst lands 9 then 3/frame, not 13 then zero);
/// 2. `abs <= 5` applies `abs`; `abs < 12` applies 2; otherwise 3;
/// 3. the total is capped at `max(1, viewport_rows - 1)` so the DECSTBM
///    blit+shift fast path can fire; the excess stays queued (`:146-154`).
///
/// `i64` intermediates keep the snap plus step from overflowing at
/// `i32::MIN`/`i32::MAX`; every reachable result still fits `i32`.
fn drain_adaptive(pending: i32, viewport_rows: usize) -> (i32, i32) {
    let sign: i32 = if pending > 0 { 1 } else { -1 };
    let mut abs = pending.saturating_abs();
    let mut applied: i64 = 0;
    // Snap the surplus beyond the animation window in this same frame.
    if abs > SCROLL_MAX_PENDING {
        applied += i64::from(sign) * i64::from(abs - SCROLL_MAX_PENDING);
        abs = SCROLL_MAX_PENDING;
    }
    let step = if abs <= SCROLL_INSTANT_THRESHOLD {
        abs
    } else if abs < SCROLL_HIGH_PENDING {
        SCROLL_STEP_MED
    } else {
        SCROLL_STEP_HIGH
    };
    applied += i64::from(sign) * i64::from(step);
    let rem = abs - step;
    let cap = i32::try_from(viewport_rows.saturating_sub(1))
        .unwrap_or(i32::MAX)
        .max(1);
    let total_abs = applied.unsigned_abs();
    if total_abs > u64::from(cap as u32) {
        // `node.pendingScrollDelta = sign * (rem + excess)` (`:151-153`).
        let excess = total_abs - u64::from(cap as u32);
        let remaining = i64::from(rem) + excess as i64;
        (
            sign * cap,
            sign * i32::try_from(remaining).unwrap_or(i32::MAX),
        )
    } else {
        // `pendingScrollDelta = rem > 0 ? sign * rem : undefined` (`:155`).
        (
            i32::try_from(applied).unwrap_or(i32::MAX),
            if rem > 0 { sign * rem } else { 0 },
        )
    }
}

/// One frame's scroll geometry, as the follow decision sees it: legacy's
/// `scrollHeight`, `scrollViewportHeight` and `scrollTop` for the same frame.
///
/// `pendingScrollDelta` is deliberately NOT a frame input: legacy reads it off
/// the scroll node too (`render-node-to-output.ts:804`), so the port keeps it on
/// [`TranscriptFollow`] and the caller's scroll path queues it there
/// ([`TranscriptFollow::queue_scroll`]) rather than describing it here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FollowFrame {
    /// `scrollHeight`: the intrinsic height of the transcript body.
    pub content_rows: usize,
    /// `innerHeight`: rows of that body the viewport shows at once.
    pub viewport_rows: usize,
    /// `scrollTop`: rows skipped from the top BEFORE this frame's follow.
    pub scroll_offset: usize,
}

impl FollowFrame {
    /// A frame with nothing in flight.
    pub fn new(content_rows: usize, viewport_rows: usize, scroll_offset: usize) -> Self {
        Self {
            content_rows,
            viewport_rows,
            scroll_offset,
        }
    }

    /// `maxScroll`: the largest offset that still shows the newest row.
    pub fn max_scroll(self) -> usize {
        max_scroll_rows(self.content_rows, self.viewport_rows)
    }
}

/// What one follow pass decided: the offset to draw at, and `followDelta`
/// (`render-node-to-output.ts:787`).
///
/// `delta` is SIGNED because legacy computes it as a subtraction; only a
/// positive delta is published as a follow (`:788`), so a shrinking frame that
/// re-pins to a smaller max reports a negative delta that nobody consumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FollowScroll {
    /// The offset the frame should be drawn at.
    pub offset: usize,
    /// `followDelta`: new offset − old offset. Positive means the content moved
    /// DOWN by that many rows, i.e. the viewport followed the stream.
    pub delta: i32,
}

impl FollowScroll {
    /// `followScroll = { delta, … }` when legacy publishes one, else `None`
    /// (`render-node-to-output.ts:787-795`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn followed(self) -> Option<i32> {
        (self.delta > 0).then_some(self.delta)
    }

    /// The `d_row` to hand [`scroll_selection`]: legacy consumes the delta as
    /// `-delta` (`ink.tsx:484`, `:504`), because content that moved down moves
    /// the selected rows UP the screen. `None` when nothing followed, which is
    /// the branch that never calls the seam at all.
    pub fn selection_delta(self) -> Option<i32> {
        (self.delta > 0).then(|| -self.delta)
    }
}

/// The at-bottom auto-follow state (`render-node-to-output.ts:745-795`,
/// consumed by `ink.tsx:461-513`).
///
/// Three cases, in legacy's order:
///
/// 1. **the viewport was at the bottom** → pin to the new bottom, so streaming
///    content stays visible. "At the bottom" is either the sticky flag
///    (`scrollToBottom`, or the attribute default) or POSITIONAL: the offset
///    reached the previous frame's max and the content grew (`:764-766`);
/// 2. **the user scrolled away** → no follow. The caller reports that through
///    [`Self::unpin`], which is what `scrollTo`/`scrollBy`/`scrollUp` do
///    implicitly in legacy;
/// 3. **the user scrolled back to the bottom** → follow resumes positionally,
///    and the sticky flag that [`Self::unpin`] broke is restored (`:780-785`),
///    so the resume survives the next frame too.
///
/// `grew` (`:764`) is why this cannot be a stateless position check:
/// virtualization can transiently SHRINK the content height, which makes
/// `offset >= prev_max` true by artifact rather than because the user was at
/// the bottom.
///
/// It also owns `node.pendingScrollDelta` (`:751-752`, `:767`, `:796-831`).
/// Legacy parks a wheel step there and drains it over the following frames:
/// `drainProportional` (`:161-177`) applies ~3/4 of what is left, at least
/// [`SCROLL_MIN_PER_FRAME`] rows and at most `viewport_rows - 1`, and the
/// remainder stays queued for the frame after. A step small enough to fit in
/// one frame (every `scroll:lineUp`/`lineDown`) is applied whole, so the
/// single-step path is legacy's too.
///
/// The caller's offset still moves at key time — [`Self::queue_scroll`] records
/// where it started — so [`Self::pending_base`] is legacy's `scrollTop`: the
/// frame drains FROM the base, draws at `base + applied`, and re-latches the
/// base to that drawn offset while rows are owed. That is what keeps a
/// `scrollUp` burst from being read as "the user is at the bottom" (the
/// caller's offset already moved, so only the base restores the pre-scroll
/// position) and re-pinned under them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptFollow {
    sticky: StickyScroll,
    prev_content_rows: usize,
    prev_viewport_rows: usize,
    /// Whether a frame has been observed yet: legacy's `node.scrollHeight ??`,
    /// i.e. a cold start compares against THIS frame's max.
    primed: bool,
    /// `node.pendingScrollDelta`: rows a wheel/line scroll asked for and the
    /// frame has not applied yet, signed. Positive means a step toward newer
    /// rows (the guard lets it through), negative means an up-step still in
    /// flight (the follow is skipped, `:767`). Zero between bursts.
    pending_delta: i32,
    /// `scrollTop` — the offset the next drain starts from. `queue_scroll`
    /// latches it when the burst begins (the caller has already moved its own
    /// offset to `base + pending`); [`Self::observe`] re-latches it to the
    /// offset it drew while rows remain, which is legacy's
    /// `node.scrollTop = scrollTop` (`:833`). `None` when nothing is drained.
    pending_base: Option<usize>,
    /// `isXtermJsHost()` at frame time (`render-node-to-output.ts:825`).
    /// `false` = native proportional drain; `true` = the xterm.js adaptive
    /// step ladder. The caller sets this per frame from
    /// [`crate::tty::is_xterm_js_with`]'s live form (`rust/tty.rs:16566`),
    /// because the XTVERSION half may resolve after startup.
    xterm_js_host: bool,
}

impl Default for TranscriptFollow {
    fn default() -> Self {
        Self {
            sticky: StickyScroll::Unset,
            prev_content_rows: 0,
            prev_viewport_rows: 0,
            primed: false,
            pending_delta: 0,
            pending_base: None,
            xterm_js_host: false,
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TranscriptFollow {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `isXtermJsHost()` for the next drain (`render-node-to-output.ts:825`).
    ///
    /// The live caller refreshes this once per frame — the detector's XTVERSION
    /// half is an async probe (`terminal.ts:119-146`) — but keeping it a plain
    /// value here makes both branches testable without touching the process
    /// environment.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_xterm_js_host(mut self, xterm_js_host: bool) -> Self {
        self.xterm_js_host = xterm_js_host;
        self
    }

    /// Frame-time form of [`Self::with_xterm_js_host`].
    pub fn set_xterm_js_host(&mut self, xterm_js_host: bool) {
        self.xterm_js_host = xterm_js_host;
    }

    /// The sticky flag as it stands.
    pub fn sticky(&self) -> StickyScroll {
        self.sticky
    }

    /// The pending drain as it stands, `getPendingDelta()`'s `?? 0`
    /// (`ScrollBox.tsx:165-169`). Zero once the burst has drained.
    pub fn pending_delta(&self) -> i32 {
        self.pending_delta
    }

    /// Whether rows are still owed: legacy's `scrollDrainNode`
    /// (`render-node-to-output.ts:74-84`, `:849`), which keeps the box dirty so
    /// the next frame continues the drain instead of blitting the root. The
    /// loop asks this before it sleeps, so a burst is not stalled at the idle
    /// cadence.
    pub fn has_pending(&self) -> bool {
        self.pending_delta != 0
    }

    /// `scrollBy` (`ScrollBox.tsx:141-153`, reached from `scrollUp`/`scrollDown`
    /// at `ScrollKeybindingHandler.tsx:852-881`): a scroll the caller has
    /// ALREADY applied to its offset, recorded so the follow sees it as in
    /// flight and the frame drains it.
    ///
    /// `before` is the offset the step started from — legacy's `scrollTop`,
    /// which does not move until the drain. The base latches on the first call,
    /// so a burst of wheel events between two frames accumulates into one delta
    /// on the offset the burst started from, exactly like legacy's accumulator,
    /// and `before + pending` stays equal to the caller's offset. A zero delta
    /// is what two opposing steps cancel to; legacy keeps `0` for one frame and
    /// then clears it (`:827-830`), and so does [`Self::observe`].
    pub fn queue_scroll(&mut self, before: usize, delta: i32) {
        if delta == 0 {
            return;
        }
        if self.pending_base.is_none() {
            self.pending_base = Some(before);
        }
        self.pending_delta = self.pending_delta.saturating_add(delta);
    }

    /// `scrollTo` / `scrollToBottom` (`ScrollBox.tsx:125`, `:156`): an imperative
    /// jump discards an in-flight drain, so the next frame's guard does not fire
    /// for a scroll that is no longer coming.
    pub fn clear_pending(&mut self) {
        self.pending_delta = 0;
        self.pending_base = None;
    }

    /// The offset the last painted frame left the viewport at: the caller's
    /// stored offset with the un-drained step taken back out. While rows are
    /// owed that is [`Self::pending_base`] — legacy's `scrollTop`
    /// (`:756`), the window `ink.tsx:476-485` captures the outgoing rows from,
    /// and the offset [`Self::observe`] judges `atBottom` against.
    pub fn offset_before_pending(&self, scroll_offset: usize) -> usize {
        self.pending_base.unwrap_or(scroll_offset)
    }

    /// `getScrollHeight() - getViewportHeight()` as the last painted frame saw
    /// it — the max legacy's `scrollUp`/`scrollDown` helpers compare the step
    /// against (`ScrollKeybindingHandler.tsx:841-876`). Those helpers read the
    /// committed layout, so "the previous frame" is the faithful answer; `None`
    /// until a frame has been observed.
    pub fn observed_max(&self) -> Option<usize> {
        self.primed
            .then(|| max_scroll_rows(self.prev_content_rows, self.prev_viewport_rows))
    }

    /// `scrollToBottom()` / `scroll:bottom`: pin the viewport to the newest
    /// row, whatever the current position (`ScrollKeybindingHandler.tsx:836`).
    pub fn pin(&mut self) {
        self.sticky = StickyScroll::On;
    }

    /// `scrollTo()` / `scrollBy()`: the user moved the viewport imperative, so
    /// stop re-pinning it (`render-node-to-output.ts:773-774` — "scrollTo/
    /// scrollBy set false"). Idempotent, and NOT the same as
    /// [`StickyScroll::Unset`]: only an explicit `Off` is what the at-bottom
    /// restore rewrites.
    pub fn unpin(&mut self) {
        self.sticky = StickyScroll::Off;
    }

    /// Decide the follow for one frame, drain the queued step and record this
    /// frame's geometry for the next one. The caller draws at
    /// [`FollowScroll::offset`] and, when there is a selection, hands
    /// [`FollowScroll::selection_delta`] to [`scroll_selection`].
    ///
    /// Ordering, all from `render-node-to-output.ts:756-849`:
    /// * `prev_max` is read from the PREVIOUS frame, except on a cold start,
    ///   where legacy substitutes this frame's height (`:716-717`);
    /// * `grew` guards the positional test (`:764`);
    /// * the follow only runs when the pending delta is `>= 0` (`:767`), so a
    ///   wheel burst heading up is not cancelled by content arriving;
    /// * a follow pins to the new bottom and DISCARDS the step (`:767-769`) —
    ///   legacy never drains a burst it just absorbed;
    /// * the sticky restore is conditional on `Off` AND a positional bottom
    ///   (`:780-785`), so `Unset` never becomes "sticky by default";
    /// * otherwise the step drains from the base, one bounded slice per frame —
    ///   [`drain_proportional`] (`:161-177`) on a native terminal,
    ///   [`drain_adaptive`] (`:124-157`) when [`Self::set_xterm_js_host`] sees
    ///   xterm.js (`:825-827`) — and the offset is written back clamped to
    ///   `[0, maxScroll]` (`:833`). A clamp means the burst ran into an edge,
    ///   so the remainder is dropped (`:846`) instead of spinning.
    ///
    /// `frame.scroll_offset` is the offset the caller has NOW — the whole step
    /// already applied — while [`Self::pending_base`] is the offset it started
    /// from: legacy's `scrollTopBeforeFollow` (`:756`). The positional test and
    /// [`FollowScroll::delta`] use the base; [`FollowScroll::offset`] is what to
    /// draw. While rows remain the base is re-latched to that drawn offset, so
    /// the next frame starts where this one stopped, exactly like legacy's
    /// `scrollTop` writeback.
    ///
    /// [`FollowScroll::delta`] is the FOLLOW's move only: the drain is the
    /// user's own step, and legacy computes `followDelta` before the drain
    /// (`:787`), so the rows the frame drains are never handed to the selection
    /// seam as a follow.
    pub fn observe(&mut self, frame: FollowFrame) -> FollowScroll {
        self.observe_position(frame, true)
    }

    pub(super) fn observe_position(
        &mut self,
        frame: FollowFrame,
        allow_positional_follow: bool,
    ) -> FollowScroll {
        let pending = std::mem::take(&mut self.pending_delta);
        let before = self.pending_base.take().unwrap_or(frame.scroll_offset);
        let prev_max = if self.primed {
            max_scroll_rows(self.prev_content_rows, self.prev_viewport_rows)
        } else {
            frame.max_scroll()
        };
        let grew = frame.content_rows >= self.prev_content_rows;
        let at_bottom =
            self.sticky.pinned() || (allow_positional_follow && grew && before >= prev_max);
        let max = frame.max_scroll();
        let mut followed = before;
        let offset = if at_bottom && pending >= 0 {
            // `node.scrollTop = maxScroll` plus `pendingScrollDelta = undefined`
            // (`:767-769`): the follow absorbs the step, so the viewport lands on
            // the newest row from whichever side it was heading there.
            followed = max;
            if self.sticky == StickyScroll::Off && before >= prev_max {
                self.sticky = StickyScroll::On;
            }
            max
        } else if pending != 0 {
            // `isXtermJsHost() ? drainAdaptive(...) : drainProportional(...)`
            // (`render-node-to-output.ts:825-827`).
            let (applied, remaining) = if self.xterm_js_host {
                drain_adaptive(pending, frame.viewport_rows)
            } else {
                drain_proportional(pending, frame.viewport_rows)
            };
            // Legacy keeps `scrollTop` in a number and clamps it at both ends;
            // i128 keeps that arithmetic total for any offset and step.
            let target = before as i128 + i128::from(applied);
            let drawn = target.clamp(0, max as i128);
            // `if (scrollTop !== cur) node.pendingScrollDelta = undefined`
            // (`:846`): an edge consumed the burst.
            let carried = if drawn == target { remaining } else { 0 };
            self.pending_delta = carried;
            self.pending_base = (carried != 0).then_some(drawn as usize);
            drawn as usize
        } else {
            // Nothing queued: a jump (`scrollTo`) or an honest idle frame, and
            // legacy writes `Math.min(scrollTop, maxScroll)` back unchanged.
            frame.scroll_offset.min(max)
        };
        self.prev_content_rows = frame.content_rows;
        self.prev_viewport_rows = frame.viewport_rows;
        self.primed = true;
        FollowScroll {
            offset,
            delta: followed as i32 - before as i32,
        }
    }
}

// ---------------------------------------------------------------------------
// Drag-to-scroll: the state half of `useDragToScroll`
// (`ScrollKeybindingHandler.tsx:620-820`).
//
// Legacy races a 50 ms interval against `event::poll`, so the timer itself
// belongs to the event loop. What is pure — and what this section owns — is
// everything a tick DECIDES: which direction the drag is heading, whether the
// tick may run at all, how far it moves this time, and when to stop.
// ---------------------------------------------------------------------------

/// `AUTOSCROLL_LINES` (`ScrollKeybindingHandler.tsx:341`): rows per tick.
pub const AUTOSCROLL_LINES: usize = 2;

/// `AUTOSCROLL_MAX_TICKS` (`:343-348`): 200 ticks is 10 s at
/// [`AUTOSCROLL_INTERVAL_MS`], and it bounds the damage when a release event is
/// lost outside the terminal window and `isDragging` stays true forever.
pub const AUTOSCROLL_MAX_TICKS: u32 = 200;

/// `AUTOSCROLL_INTERVAL_MS` (`:342`). Recorded so the event-loop owner has the
/// number next to the state that assumes it; nothing here reads a clock.
pub const AUTOSCROLL_INTERVAL_MS: u64 = 50;

/// Which way the viewport scrolls (`dirRef`'s `-1 | 1`, `:634`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragDirection {
    /// The viewport scrolls toward older rows; content moves DOWN the screen.
    Up,
    /// The viewport scrolls toward newer rows; content moves UP the screen.
    Down,
}

impl DragDirection {
    /// The sign legacy stores in `dirRef` (`:634`).
    pub fn sign(self) -> i32 {
        match self {
            Self::Up => -1,
            Self::Down => 1,
        }
    }
}

/// The scroll box a tick sees: `getViewportTop()`/`getViewportHeight()`,
/// `getScrollTop()` and `getScrollHeight()` rolled into one value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragScrollView {
    viewport: Viewport,
    scroll_top: usize,
    max_scroll: usize,
    pending_delta: i32,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl DragScrollView {
    /// `max_scroll` is derived from `content_rows` the way legacy derives it
    /// (`:694`), so a caller cannot pass a max that disagrees with its content.
    pub fn new(viewport: Viewport, scroll_top: usize, content_rows: usize) -> Self {
        let viewport_rows = (viewport.bottom - viewport.top + 1).max(0) as usize;
        Self {
            viewport,
            scroll_top,
            max_scroll: max_scroll_rows(content_rows, viewport_rows),
            pending_delta: 0,
        }
    }

    /// The previous tick's scroll is still queued in the renderer (`:664-671`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_pending_delta(mut self, pending_delta: i32) -> Self {
        self.pending_delta = pending_delta;
        self
    }

    /// The selection viewport this box maps to.
    pub fn viewport(self) -> Viewport {
        self.viewport
    }

    pub fn scroll_top(self) -> usize {
        self.scroll_top
    }

    pub fn max_scroll(self) -> usize {
        self.max_scroll
    }
}

/// Why a tick did nothing. Every arm is a `stop()` in legacy (`:660-663`,
/// `:678-682`, `:695-698`), which clears the direction and the interval but
/// keeps the tick count — only [`DragAutoScroll::start`] on a NEW direction
/// resets that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragStop {
    /// No direction: never started, or stopped by an earlier tick.
    NotRunning,
    /// `!sel.isDragging` — the drag ended between ticks.
    NotDragging,
    /// `!sel.focus` — a bare click has no focus to hold.
    NoFocus,
    /// `scrollTop <= 0` scrolling up, or `scrollTop >= max` scrolling down.
    AtBoundary,
    /// `++ticks > AUTOSCROLL_MAX_TICKS`: the lost-release backstop.
    TickCap,
}

/// One tick's verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragTick {
    /// Scroll the viewport by `rows` in `dir`, and shift the selection by
    /// `d_row` — i.e. `scroll_selection(state, rows, d_row, viewport)`.
    /// `d_row` is the CONTENT delta, the sign [`scroll_selection`] expects:
    /// scrolling down moves content up, so `d_row` is negative there.
    Scroll {
        dir: DragDirection,
        rows: usize,
        d_row: i32,
    },
    /// Do nothing this tick, and stop the timer.
    Idle(DragStop),
    /// Do nothing this tick but KEEP the timer: the previous scroll has not
    /// drained yet, so the frame still shows the rows that tick already
    /// captured (`:664-671`). The tick count was still consumed — legacy
    /// increments before this check.
    Deferred,
}

/// The tick's inputs, legacy's guard set from `:660`:
/// `!sel?.isDragging || !sel.focus || dir === 0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragTickInput {
    pub dragging: bool,
    pub has_focus: bool,
    pub view: DragScrollView,
}

impl DragTickInput {
    pub fn new(dragging: bool, has_focus: bool, view: DragScrollView) -> Self {
        Self {
            dragging,
            has_focus,
            view,
        }
    }
}

/// The repeating-timer state of `useDragToScroll` (`:632-787`): which way the
/// drag is scrolling, and how many ticks it has spent.
///
/// The event loop owns the 50 ms interval and calls [`Self::tick`] on each
/// firing; everything about the decision is here so it can be tested without a
/// timer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DragAutoScroll {
    dir: Option<DragDirection>,
    ticks: u32,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl DragAutoScroll {
    pub fn new() -> Self {
        Self::default()
    }

    /// The direction being scrolled, or `None` when stopped.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn dir(&self) -> Option<DragDirection> {
        self.dir
    }

    /// Ticks spent in the current run, for a caller that wants to log or assert
    /// the budget.
    pub fn ticks(&self) -> u32 {
        self.ticks
    }

    pub fn is_running(&self) -> bool {
        self.dir.is_some()
    }

    /// `start(dir)` (`:710-727`): adopt a direction. Returns whether it changed
    /// anything — a same-direction call is a no-op that KEEPS the tick budget
    /// (`:716` early-returns after recording the direction), which matters
    /// because `check()` fires on every selection change while a drag is in
    /// progress.
    pub fn start(&mut self, dir: DragDirection) -> bool {
        if self.dir == Some(dir) {
            return false;
        }
        self.dir = Some(dir);
        self.ticks = 0;
        true
    }

    /// `stop()` (`:645-651`): clear the direction. The tick count survives, so a
    /// stop at a boundary followed by a resume in the same direction keeps
    /// counting against the cap — but `start` resets it whenever the direction
    /// differs, which a resume after `stop()` always does.
    pub fn stop(&mut self) {
        self.dir = None;
    }

    /// One timer firing.
    ///
    /// Legacy's guard order is preserved, because two of the steps are
    /// observable:
    /// * the `dir === 0` check comes FIRST, so a stopped machine costs no tick
    ///   budget;
    /// * the cap is tested after the increment (`++ticksRef.current > MAX`), so
    ///   exactly [`AUTOSCROLL_MAX_TICKS`] ticks scroll and the next one stops.
    ///
    /// The `pendingDelta` check also comes after the increment (`:660` before
    /// `:671`), so deferred ticks count against the cap too — a drain that never
    /// arrives still cannot spin forever.
    ///
    /// `rows` is the distance the viewport ACTUALLY moves, clamped to the
    /// boundary (`Math.min(AUTOSCROLL_LINES, scrollTop)` at `:686`, `:702`).
    /// Legacy always calls `scrollBy(±AUTOSCROLL_LINES)` and lets the renderer
    /// clamp; reporting the clamped distance here lets a caller apply it
    /// directly and keeps `d_row` — and therefore the capture range — in step
    /// with what actually left the screen.
    pub fn tick(&mut self, input: DragTickInput) -> DragTick {
        let Some(dir) = self.dir else {
            return DragTick::Idle(DragStop::NotRunning);
        };
        if !input.dragging {
            self.stop();
            return DragTick::Idle(DragStop::NotDragging);
        }
        if !input.has_focus {
            self.stop();
            return DragTick::Idle(DragStop::NoFocus);
        }
        self.ticks += 1;
        if self.ticks > AUTOSCROLL_MAX_TICKS {
            self.stop();
            return DragTick::Idle(DragStop::TickCap);
        }
        let view = input.view;
        if view.pending_delta != 0 {
            return DragTick::Deferred;
        }
        let rows = match dir {
            DragDirection::Up => {
                if view.scroll_top == 0 {
                    self.stop();
                    return DragTick::Idle(DragStop::AtBoundary);
                }
                AUTOSCROLL_LINES.min(view.scroll_top)
            }
            DragDirection::Down => {
                if view.scroll_top >= view.max_scroll {
                    self.stop();
                    return DragTick::Idle(DragStop::AtBoundary);
                }
                AUTOSCROLL_LINES.min(view.max_scroll - view.scroll_top)
            }
        };
        let d_row = match dir {
            // Scrolling up: content moves DOWN the viewport, so the anchor row
            // grows (`shiftAnchor(actual, 0, bottom)`, `:691`).
            DragDirection::Up => rows as i32,
            // Scrolling down: content moves UP, so the anchor row shrinks
            // (`shiftAnchor(-actual, top, bottom)`, `:705`).
            DragDirection::Down => -(rows as i32),
        };
        DragTick::Scroll { dir, rows, d_row }
    }
}

/// `dragScrollDirection` (`ScrollKeybindingHandler.tsx:805-820`): which way a
/// live drag wants to scroll, or `None` for "leave the viewport alone".
///
/// Three guards, all load-bearing:
/// * no drag / no anchor / no focus → `None` (`:806`);
/// * while already scrolling, ONLY the same direction continues (`:809-814`) —
///   reversing without discarding the captured rows would duplicate text when
///   those rows scroll back on screen;
/// * a fresh scroll requires the ANCHOR inside the viewport (`:818`), so a drag
///   that started in the prompt cannot commandeer the transcript.
pub fn drag_scroll_direction(
    state: &SelectionState,
    viewport: Viewport,
    already_scrolling: Option<DragDirection>,
) -> Option<DragDirection> {
    if !state.is_dragging {
        return None;
    }
    let (anchor, focus) = (state.anchor?, state.focus?);
    let want = if focus.row < viewport.top {
        Some(DragDirection::Up)
    } else if focus.row > viewport.bottom {
        Some(DragDirection::Down)
    } else {
        None
    };
    if let Some(scrolling) = already_scrolling {
        return (want == Some(scrolling)).then_some(scrolling);
    }
    if !viewport.contains_row(anchor.row) {
        return None;
    }
    want
}

/// Discard the captured scroll rows (`ScrollKeybindingHandler.tsx:767-776`).
///
/// `check()` calls this when a blocked reversal is detected: the focus jumped to
/// the opposite edge, so `selectionBounds` flipped and the accumulator now holds
/// rows on the wrong side — joined back in by `getSelectedText` they would
/// duplicate text. Legacy assigns four empty arrays and touches nothing else, in
/// particular not `anchor`/`focus`: the highlight is still what the user sees.
pub fn reset_scroll_captures(state: &mut SelectionState) {
    state.scrolled_off_above.clear();
    state.scrolled_off_above_before.clear();
    state.scrolled_off_below.clear();
    state.scrolled_off_below_before.clear();
    state.copy_anchor_col = None;
    state.copy_focus_col = None;
}

// ---------------------------------------------------------------------------
// Highlight overlay: the port of `applySelectionOverlay`.
// ---------------------------------------------------------------------------

/// The style change [`apply_selection_overlay`] makes to one selected cell.
///
/// Legacy's `StylePool::withSelectionBg` (`screen.ts:244-259`) does two things,
/// and the pair is what makes the highlight look like a native terminal
/// selection rather than SGR-7 inverse:
/// 1. it REPLACES the cell background with the theme's `selectionBg`, clearing
///    any background the cell already had (`49m` is filtered out);
/// 2. it drops any inverse the cell carried (`27m`), because inverse on top of a
///    solid background re-swaps and looks wrong.
///
/// Everything else — fg, bold, dim, italic, underline, strikethrough — is
/// preserved. With no style pool at hand (legacy's `bg === null` fallback at
/// `screen.ts:246`, i.e. before the theme is wired) it falls back to inverse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionStyle {
    /// Replace the background with this colour and drop an existing inverse.
    Background(Color),
    /// No theme colour available: flip fg/bg like SGR 7.
    Inverse,
}

impl SelectionStyle {
    /// Apply this overlay style to a cell's style, preserving everything the
    /// overlay does not own. Matches `withSelectionBg`/`withInverse` step for
    /// step: a `Background` arm sets bg and removes `REVERSED`; an `Inverse` arm
    /// adds `REVERSED` unless it is already there (legacy's "avoids SGR 7
    /// stacking" check, `screen.ts:174-176`).
    pub fn apply(self, mut style: Style) -> Style {
        match self {
            Self::Background(color) => {
                style.bg = Some(color);
                style.sub_modifier |= Modifier::REVERSED;
                style.add_modifier = style.add_modifier & !Modifier::REVERSED;
            }
            Self::Inverse => {
                if !style.add_modifier.contains(Modifier::REVERSED) {
                    style.add_modifier |= Modifier::REVERSED;
                }
            }
        }
        style
    }
}

/// Rows the overlay must treat as unselectable, per row, in char indices: the
/// plain-row form of legacy's `screen.noSelect` bitmap.
///
/// Legacy marks the message markers `NoSelect` (`AssistantTextMessage.tsx:232`
/// renders `●` inside one, `MessageResponse.tsx:22` renders `⎿`), and both
/// `extractRowText` and `applySelectionOverlay` skip those cells so the copy
/// and the highlight agree. The port's frame is plain text with no cell bitmap,
/// so the caller supplies the count of leading unselectable chars — the
/// [`crate::tty::transcript_no_select_prefix`] number for a transcript row.
/// Rows not listed are fully selectable.
pub type NoSelectPrefixes = [usize];

/// `applySelectionOverlay` (`selection.ts:893-917`): rewrite the styles of
/// every cell inside the selection, in place, so the frame's ordinary diff
/// paints the highlight.
///
/// Geometry is legacy's, including the two guards that are easy to lose:
/// * the row range stops at the buffer's last row — a selection clamped to a
///   viewport that is taller than the buffer must not index past it;
/// * `no_select` cells are SKIPPED, not merely left unstyled: the surrounding
///   cells still highlight, so the selection extent stays visible while the
///   gutter clearly is not part of the copy (`selection.ts:909-912`).
///
/// Returns how many cells were restyled. Legacy returns nothing (it mutates a
/// `Screen`); the count is what a caller can assert on and is the honest
/// measure of "the overlay did something".
///
pub fn apply_selection_overlay(
    buffer: &mut Buffer,
    state: &SelectionState,
    style: SelectionStyle,
    no_select: &NoSelectPrefixes,
) -> usize {
    let Some((start, end)) = selection_bounds(state) else {
        return 0;
    };
    let width = buffer.area.width;
    let height = buffer.area.height;
    let mut painted = 0usize;
    for row in start.row.max(0)..=end.row.min(i32::from(height) - 1) {
        let col_start = if row == start.row { start.col } else { 0 };
        let col_end = if row == end.row {
            end.col.min(i32::from(width) - 1)
        } else {
            i32::from(width) - 1
        };
        let skip = no_select
            .get(row as usize)
            .copied()
            .unwrap_or(0)
            .try_into()
            .unwrap_or(i32::MAX);
        let lo = col_start.max(skip).max(0);
        if col_end < lo {
            continue;
        }
        let columns = super::ui::row_cells(buffer, row as u16)
            .filter_map(|(column, _, width)| {
                let end = i32::from(column) + width as i32;
                (i32::from(column) <= col_end && end > lo).then_some(column..end as u16)
            })
            .collect::<Vec<_>>();
        for column in columns.into_iter().flatten() {
            if let Some(cell) =
                buffer.cell_mut((buffer.area.x + column, buffer.area.y + row as u16))
            {
                cell.set_style(style.apply(cell.style()));
                painted += 1;
            }
        }
    }
    painted
}

/// `setSelectionBgColor`'s palette read (`ink.tsx:1131-1146`): the theme's
/// `selectionBg` token as an overlay style, or [`SelectionStyle::Inverse`] when
/// the active theme does not define one.
///
/// Legacy resolves this once and pushes it into the `StylePool`; the pure form
/// here takes the resolved colour so [`apply_selection_overlay`] stays off the
/// theme. `selectionBg` is present in all six built-in palettes
/// (`theme_corpus.rs:153/226/299/372/445/518`), so the `Inverse` arm is the
/// pre-wiring/first-frame fallback legacy documents at `screen.ts:233-234`.
pub fn selection_style(selection_bg: Option<Color>) -> SelectionStyle {
    match selection_bg {
        Some(color) => SelectionStyle::Background(color),
        None => SelectionStyle::Inverse,
    }
}











































































































































































































 


















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
