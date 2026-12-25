use std::collections::VecDeque;

use ratatui::{style::Style, text::Span};

use crate::tty::{copy_layout::RowBreak, ui::TranscriptRow};

const MAX_HITS: usize = 4096;

#[derive(Debug, Default)]
pub(in crate::tty) struct Matches {
    pub(in crate::tty) hits: Vec<Hit>,
    pub(in crate::tty) limited: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tty) struct Hit {
    pub(in crate::tty) anchor: (usize, usize),
    pub(in crate::tty) start: (usize, usize),
    pub(in crate::tty) end: (usize, usize),
}

struct Glyph {
    byte_end: usize,
    row: usize,
    left: usize,
    right: usize,
}

struct Search<'a> {
    needle: &'a [u8],
    fallback: Vec<usize>,
    spaces_only: bool,
    matched: usize,
    segment: usize,
    offset: usize,
    painted: VecDeque<Glyph>,
    found: Matches,
}

fn advance(needle: &[u8], fallback: &[usize], mut matched: usize, byte: u8) -> usize {
    while matched > 0 && needle[matched] != byte {
        matched = fallback[matched - 1];
    }
    matched + usize::from(needle[matched] == byte)
}

impl<'a> Search<'a> {
    fn new(needle: &'a [u8]) -> Self {
        // KMP retains a literal prefix across spans and soft rows, not a copy of the segment.
        let mut fallback = vec![0; needle.len()];
        for i in 1..needle.len() {
            fallback[i] = advance(needle, &fallback, fallback[i - 1], needle[i]);
        }
        Self {
            needle,
            fallback,
            spaces_only: needle.iter().all(|&byte| byte == b' '),
            matched: 0,
            segment: 0,
            offset: 0,
            painted: VecDeque::new(),
            found: Matches::default(),
        }
    }

    fn hard_break(&mut self) {
        self.segment += 1;
        self.offset = 0;
        self.matched = 0;
        self.painted.clear();
    }

    fn byte(&mut self, byte: u8) {
        self.offset += 1;
        self.matched = advance(self.needle, &self.fallback, self.matched, byte);
        let start = self.offset - self.matched;
        while self
            .painted
            .front()
            .is_some_and(|glyph| glyph.byte_end <= start)
        {
            self.painted.pop_front();
        }
        if self.matched != self.needle.len() {
            return;
        }
        self.matched = 0;
        if let (Some(first), Some(last)) = (self.painted.front(), self.painted.back()) {
            if self.found.hits.len() == MAX_HITS {
                self.found.limited = true;
            } else {
                self.found.hits.push(Hit {
                    anchor: (self.segment, start),
                    start: (first.row, first.left),
                    end: (last.row, last.right),
                });
            }
        }
    }

    fn gap(&mut self, spaces: usize) {
        let scan = spaces.min(self.needle.len());
        for _ in 0..scan {
            self.byte(b' ');
            if self.found.limited {
                return;
            }
        }
        // After a whole needle of synthetic spaces no candidate can still reach
        // the previous row. Only an all-space needle can cycle in the remaining gap.
        let rest = spaces - scan;
        self.offset += rest;
        if rest > 0 && self.spaces_only {
            self.matched = (self.matched + rest % self.needle.len()) % self.needle.len();
        }
    }

    fn row(&mut self, row: &TranscriptRow, index: usize, width: usize) {
        let mut text = row.text_at_width(width);
        // Background padding consists of ASCII spaces. Keep any source spaces
        // before it and let soft breaks restore only the gap between words.
        if row.copy.suffix > 0 {
            let trailing_spaces = text.len() - text.trim_end_matches(' ').len();
            text.truncate(text.len() - row.copy.suffix.min(trailing_spaces));
        }
        let text = Span::raw(text);
        let mut left = 0;
        for glyph in text.styled_graphemes(Style::default()) {
            let right = left + Span::raw(glyph.symbol).width();
            if right > width {
                break;
            }
            if left >= row.copy.prefix {
                if left < right {
                    self.painted.push_back(Glyph {
                        byte_end: self.offset + glyph.symbol.len(),
                        row: index,
                        left,
                        right,
                    });
                }
                for byte in glyph.symbol.bytes() {
                    self.byte(byte);
                    if self.found.limited {
                        return;
                    }
                }
            }
            left = right;
        }
    }
}

pub(in crate::tty) fn find_hits(rows: &[TranscriptRow], width: usize, query: &str) -> Matches {
    if rows.is_empty() || width == 0 || query.is_empty() {
        return Matches::default();
    }
    let mut search = Search::new(query.as_bytes());
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            match row.copy.before {
                RowBreak::Hard => search.hard_break(),
                RowBreak::Soft(spaces) => search.gap(spaces),
            }
            if search.found.limited {
                break;
            }
        }
        search.row(row, index, width);
        if search.found.limited {
            break;
        }
    }
    search.found
}
