use std::{ops::Range, sync::Arc};

use ratatui::text::Span;

use super::{
    PreviewText,
    copy_layout::{MessageRow, RowBreak},
    theme::Theme,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Older,
    Newer,
}

/// A hard-line ordinal and a display-column offset in that line's copied body.
type Position = (usize, usize);

#[derive(Debug)]
struct Layout {
    rows: Vec<MessageRow>,
    starts: Vec<Position>,
    has_text: bool,
}

impl Layout {
    fn new(text: &PreviewText, width: u16, theme: &Theme) -> Self {
        let rows = if width == 0 {
            Vec::new()
        } else {
            text.rows(width, theme)
        };
        let mut starts = Vec::with_capacity(rows.len());
        let mut has_text = false;
        let (mut segment, mut offset) = (0, 0);
        for (index, row) in rows.iter().enumerate() {
            if index != 0 {
                match row.copy.before {
                    RowBreak::Hard => {
                        segment += 1;
                        offset = 0;
                    }
                    RowBreak::Soft(spaces) => offset += spaces,
                }
            }
            starts.push((segment, offset));
            let mut column = 0;
            for glyph in row.line.styled_graphemes(row.line.style) {
                let cells = Span::raw(glyph.symbol).width();
                if column >= row.copy.prefix {
                    offset += cells;
                    has_text |= cells > 0 && !glyph.symbol.trim().is_empty();
                }
                column += cells;
            }
        }
        Self {
            rows,
            starts,
            has_text,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Review {
    text: Arc<PreviewText>,
    width: u16,
    layout: Arc<Layout>,
    top: Position,
    before: Position,
    original_live_start: Position,
}

impl Review {
    pub(super) fn open(
        text: &PreviewText,
        width: u16,
        theme: &Theme,
        live_room: usize,
        page_room: usize,
    ) -> Option<Self> {
        if width == 0 || live_room == 0 || page_room == 0 {
            return None;
        }
        if text.raw().trim().is_empty() {
            return None;
        }
        let layout = Layout::new(text, width, theme);
        let end = layout.rows.len().saturating_sub(live_room);
        if end == 0 || !layout.has_text {
            return None;
        }
        Some(Self {
            top: layout.starts[end.saturating_sub(page_room)],
            before: layout.starts[end],
            original_live_start: layout.starts[end],
            layout: Arc::new(layout),
            text: Arc::new(text.clone()),
            width,
        })
    }

    pub(super) fn page(
        &mut self,
        direction: Direction,
        live_room: usize,
        page_room: usize,
    ) -> bool {
        let live_start = self.layout.rows.len().saturating_sub(live_room).min(
            self.layout
                .starts
                .partition_point(|&p| p < self.original_live_start),
        );
        if live_room == 0 || page_room == 0 || live_start == 0 {
            return false;
        }
        let current = self.window(page_room);
        match direction {
            Direction::Older if current.start > 0 => {
                self.before = self.layout.starts[current.start];
                self.top = self.layout.starts[current.start.saturating_sub(page_room)];
            }
            Direction::Older => {}
            Direction::Newer if current.end >= live_start => return false,
            Direction::Newer => {
                self.top = self.layout.starts[current.end];
                self.before = self.layout.starts[live_start];
            }
        }
        true
    }

    pub(super) fn reflow(&mut self, width: u16, theme: &Theme) {
        if self.width != width {
            self.layout = Arc::new(Layout::new(&self.text, width, theme));
            self.width = width;
        }
    }

    fn window(&self, room: usize) -> Range<usize> {
        // Round the inclusive top down and the exclusive fence up. A row that
        // straddles either position after a resize still contains reviewed text.
        let starts = &self.layout.starts;
        let top = starts.partition_point(|&p| p <= self.top).saturating_sub(1);
        let limit = starts.partition_point(|&p| p < self.before);
        top.min(limit)..top.saturating_add(room).min(limit)
    }

    pub(super) fn rows(&self, room: usize) -> &[MessageRow] {
        &self.layout.rows[self.window(room)]
    }

    pub(super) fn range(&self, room: usize) -> (usize, usize, usize) {
        let page = self.window(room);
        let total = self.layout.rows.len();
        if page.is_empty() {
            (0, 0, total)
        } else {
            (page.start + 1, page.end, total)
        }
    }
}



































































































































 
