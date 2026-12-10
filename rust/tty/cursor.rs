//! Portable core of legacy `src/utils/Cursor.ts`: grapheme-cluster motion,
//! display-width measurement and word-preferred wrapping for prompt input.
//!
//! The legacy file is 1,530 lines because it carries three things a terminal
//! prompt needs and one it does not:
//!
//! * `MeasuredText` (`:1125-1529`) — NFC-normalises the buffer, caches the
//!   grapheme boundaries produced by `Intl.Segmenter` (`granularity:
//!   'grapheme'`), wraps the text with `wrap-ansi({ hard: true, trim: false })`,
//!   and maps between character offsets, `(line, display column)` positions
//!   and grapheme boundaries.
//! * `Cursor` (`:151-1106`) — motion by grapheme, word, visual line and logical
//!   line, plus the kill operations. The emacs word motions and kills are
//!   already ported beside the prompt state (`tty::word_breaks` and
//!   `MultiLineInput::{word_left, word_right, kill_*}`); this module supplies
//!   the grapheme and line half.
//! * The Vim `word`/`WORD` motions (`:658-843`) — already ported in
//!   `tty::vim` and `tty::kill_ring`.
//! * The image-reference chip helpers (`:321-355`, `:930-978`) — already
//!   ported as `tty::snap_out_of_image_ref` / `image_ref_starting_at`.
//!
//! What is deliberately NOT reproduced:
//!
//! * ICU's word dictionaries. `word_breaks` documents that divergence at
//!   length; this module reuses its `next_word` / `prev_word` rather than
//!   inventing a second approximation.
//! * ANSI-aware wrapping. [`MeasuredText`] wraps plain input at grapheme
//!   boundaries, preserving spaces and preferring whole words. Each row maps
//!   the painted cells back to character offsets in the input. A grapheme
//!   wider than the available columns is painted as one `…` and retains its
//!   full range of source characters. Controls, including tabs, occupy zero
//!   cells. CR, LF and CRLF each end one logical row.
//! * `Intl.Segmenter`'s full UAX#29 table. [`grapheme_boundaries`] implements
//!   the extended-grapheme-cluster rules the prompt actually meets — combining
//!   marks, emoji modifiers, ZWJ sequences, flags, Hangul syllables, CRLF and
//!   controls. Script-specific Prepend characters are a short explicit list.
//!
//! Display width comes from ratatui's `Span::width`, i.e. the `unicode-width`
//! crate already in this tree's dependency graph. That matters: unicode-width
//! 0.2 measures a well-formed ZWJ emoji sequence as one two-column glyph and a
//! combining mark as zero, which the per-codepoint range tables elsewhere in
//! this file's sibling modules do not.

use std::sync::OnceLock;

use regex::Regex;

/// The Unicode property regexes this module tests one character at a time.
/// Kept as three anchors rather than one alternation so the hot path pays for
/// exactly the table it needs.
fn property(name: &'static str) -> &'static Regex {
    static PROPERTIES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    let properties = PROPERTIES.get_or_init(|| {
        [
            ("mark", r"^\p{Mn}$|^\p{Me}$"),
            ("spacing", r"^\p{Mc}$"),
            ("pictographic", r"^\p{Extended_Pictographic}$"),
        ]
        .into_iter()
        .map(|(name, pattern)| {
            (
                name,
                Regex::new(pattern).expect("static grapheme property pattern"),
            )
        })
        .collect()
    });
    &properties
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .expect("seeded grapheme property")
        .1
}

fn is_property(name: &'static str, character: char) -> bool {
    let mut buffer = [0u8; 4];
    property(name).is_match(character.encode_utf8(&mut buffer))
}

/// UAX#29 `Grapheme_Cluster_Break` as far as this prompt needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Other,
    /// `CR` and `LF` break around themselves but join as one CRLF cluster.
    Cr,
    Lf,
    /// `Control`: C0/C1 controls, line/paragraph separators.
    Control,
    /// `Extend`: combining marks, variation selectors, emoji modifiers, ZWNJ,
    /// tag characters and halfwidth sound marks.
    Extend,
    /// `ZWJ` (U+200D), which has its own rule (GB9) and participates in GB11.
    Zwj,
    /// `SpacingMark`: spacing combining marks (Mc).
    SpacingMark,
    /// `Prepend`: a small explicit list, all in scripts this prompt can show.
    Prepend,
    HangulL,
    HangulV,
    HangulT,
    HangulLv,
    HangulLvt,
    /// `Regional_Indicator`: pairs form flags (GB12/GB13).
    RegionalIndicator,
    /// `Extended_Pictographic`: the base of an emoji ZWJ sequence (GB11).
    Pictographic,
}

/// `Prepend` (`Grapheme_Cluster_Break=Prepend`) in Unicode 16. The list is
/// short and stable; a character outside it falls through to `Other`, which
/// only means a break before it where UAX#29 would have joined.
fn is_prepend(character: char) -> bool {
    matches!(
        character as u32,
        0x0600..=0x0605
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x0D4E
            | 0x110BD
            | 0x110CD
            | 0x111C2..=0x111C3
            | 0x1193F
            | 0x11941
            | 0x11A3A
            | 0x11A84..=0x11A89
            | 0x11D46
            | 0x11F02
    )
}

fn classify(character: char) -> Class {
    let code = character as u32;
    match character {
        '\r' => Class::Cr,
        '\n' => Class::Lf,
        // Cc plus the two Unicode line/paragraph separators. `char::is_control`
        // is exactly the Cc category.
        _ if character.is_control() || code == 0x2028 || code == 0x2029 => Class::Control,
        '\u{200D}' => Class::Zwj,
        // Emoji modifiers are `Extend`, whether or not `\p{Mn}` reports them.
        _ if (0x1F3FB..=0x1F3FF).contains(&code)
            || character == '\u{200C}'
            || character == '\u{FF9E}'
            || character == '\u{FF9F}'
            || (0xFE00..=0xFE0F).contains(&code)
            || (0xE0100..=0xE01EF).contains(&code)
            || (0xE0020..=0xE007F).contains(&code) =>
        {
            Class::Extend
        }
        // U+0E33/U+0EB3 are Lo, not Mc, but UAX#29 lists them as SpacingMark.
        _ if character == '\u{0E33}'
            || character == '\u{0EB3}'
            || is_property("spacing", character) =>
        {
            Class::SpacingMark
        }
        _ if is_property("mark", character) => Class::Extend,
        _ if is_prepend(character) => Class::Prepend,
        _ => match code {
            0x1100..=0x115F | 0xA960..=0xA97C => Class::HangulL,
            0x1160..=0x11A7 | 0xD7B0..=0xD7C6 => Class::HangulV,
            0x11A8..=0x11FF | 0xD7CB..=0xD7FB => Class::HangulT,
            0xAC00..=0xD7A3 => {
                if (code - 0xAC00) % 28 == 0 {
                    Class::HangulLv
                } else {
                    Class::HangulLvt
                }
            }
            0x1F1E6..=0x1F1FF => Class::RegionalIndicator,
            _ if is_property("pictographic", character) => Class::Pictographic,
            _ => Class::Other,
        },
    }
}

/// The start char offset of every extended grapheme cluster in `text`, plus
/// the end of the text. Empty text yields `[0]`; `"ab"` yields `[0, 1, 2]`.
///
/// The rules are GB3 (CRLF), GB4/GB5 (controls), GB6-GB8 (Hangul), GB9/GB9a
/// (Extend, ZWJ, SpacingMark), GB9b (Prepend), GB11 (pictographic ZWJ) and
/// GB12/GB13 (regional-indicator pairs). Everything else breaks, GB999.
pub fn grapheme_boundaries(text: &str) -> Vec<usize> {
    let characters: Vec<char> = text.chars().collect();
    if characters.is_empty() {
        return vec![0];
    }
    let mut boundaries = vec![0];
    let mut previous: Option<Class> = None;
    // Consecutive regional indicators ending at the previous character.
    let mut regional_run = 0usize;
    // The sequence ending at the previous character matches
    // `Extended_Pictographic Extend*`.
    let mut pictographic_run = false;
    // Set while the previous character is a ZWJ that followed such a run.
    let mut zwj_after_pictographic = false;

    for (index, &character) in characters.iter().enumerate() {
        let class = classify(character);
        if let Some(before) = previous {
            let joins = match (before, class) {
                // GB3.
                (Class::Cr, Class::Lf) => true,
                // GB4/GB5: controls and line breaks break on both sides.
                (Class::Control | Class::Cr | Class::Lf, _)
                | (_, Class::Control | Class::Cr | Class::Lf) => false,
                // GB6-GB8.
                (
                    Class::HangulL,
                    Class::HangulL | Class::HangulV | Class::HangulLv | Class::HangulLvt,
                ) => true,
                (Class::HangulLv | Class::HangulV, Class::HangulV | Class::HangulT) => true,
                (Class::HangulLvt | Class::HangulT, Class::HangulT) => true,
                // GB9, GB9a, GB9b.
                (_, Class::Extend | Class::Zwj) => true,
                (_, Class::SpacingMark) => true,
                (Class::Prepend, _) => true,
                // GB11.
                (Class::Zwj, Class::Pictographic) if zwj_after_pictographic => true,
                // GB12/GB13: pair the indicators from the start of the run.
                (Class::RegionalIndicator, Class::RegionalIndicator) => regional_run % 2 == 1,
                _ => false,
            };
            if !joins {
                boundaries.push(index);
            }
        }

        zwj_after_pictographic = false;
        match class {
            Class::RegionalIndicator => regional_run += 1,
            _ => regional_run = 0,
        }
        match class {
            // GB4: Extend attaches to whatever precedes it, so it neither
            // starts nor ends a pictographic run.
            Class::Extend => {}
            Class::Pictographic => pictographic_run = true,
            Class::Zwj => {
                zwj_after_pictographic = pictographic_run;
                pictographic_run = false;
            }
            _ => pictographic_run = false,
        }
        previous = Some(class);
    }

    boundaries.push(characters.len());
    boundaries
}

/// Terminal display width of a single grapheme cluster (or any newline-free
/// string). Delegates to ratatui, whose `unicode-width` 0.2 backend treats a
/// well-formed ZWJ sequence and a variation-selector sequence as one glyph.
pub fn display_width(text: &str) -> usize {
    ratatui::text::Span::raw(text).width()
}

/// `String.prototype.normalize('NFC')`: Rust has no stable NFC, so use the
/// same `icu_normalizer` call `config::normalize_path_nfc` uses.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn normalize_nfc(text: &str) -> String {
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(text)
        .into_owned()
}

/// One visual row produced by [`MeasuredText`]. `start`/`end` are original
/// char offsets; `bytes` addresses the rendered row without rescanning the
/// entire draft, and `clusters` addresses the row in the grapheme map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrappedLine {
    start: usize,
    end: usize,
    bytes: std::ops::Range<usize>,
    clusters: std::ops::Range<usize>,
    width: usize,
    logical_row: usize,
    first_in_logical_row: bool,
    ends_with_newline: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl WrappedLine {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn start(&self) -> usize {
        self.start
    }

    pub fn end(&self) -> usize {
        self.end
    }

    /// Display width of this row.
    pub fn width(&self) -> usize {
        self.width
    }

    pub fn logical_row(&self) -> usize {
        self.logical_row
    }

    /// `true` for the first visual row of a logical line, i.e. the row that
    /// carries the prompt marker rather than the wrap indent.
    pub fn first_in_logical_row(&self) -> bool {
        self.first_in_logical_row
    }

    pub fn ends_with_newline(&self) -> bool {
        self.ends_with_newline
    }
}

/// `MeasuredText` (`src/utils/Cursor.ts:1125-1529`): the buffer plus its
/// grapheme boundaries and the hard-wrapped visual rows.
///
/// `new` performs legacy's NFC normalisation; `without_normalization` is the
/// variant the TUI buffer uses, because [`super::MultiLineInput`] stores raw
/// characters and every caret offset in that type indexes the raw text. The two
/// classes differ only for decomposed input, where normalising would change
/// the char count and therefore move every offset after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeasuredText {
    text: String,
    display: Option<String>,
    columns: usize,
    /// Char offsets of grapheme boundaries, ascending, `[0, …, len]`.
    boundaries: Vec<usize>,
    /// Cumulative painted cell widths at the corresponding source boundaries.
    widths: Vec<usize>,
    lines: Vec<WrappedLine>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl MeasuredText {
    /// Legacy's constructor: `text.normalize('NFC')`, then measure.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(text: &str, columns: usize) -> Self {
        Self::from_text(normalize_nfc(text), columns)
    }

    /// Measure `text` exactly as given. The TUI uses this so its raw char
    /// offsets and the measured offsets are the same units.
    pub fn without_normalization(text: &str, columns: usize) -> Self {
        Self::from_text(text.to_owned(), columns)
    }

    fn from_text(text: String, columns: usize) -> Self {
        let columns = columns.max(1);
        let boundaries = grapheme_boundaries(&text);
        let mut chars = text.chars();
        let mut byte = 0;
        let mut display: Option<String> = None;
        let mut bytes = Vec::with_capacity(boundaries.len());
        let mut widths = Vec::with_capacity(boundaries.len());
        let mut width = 0;
        bytes.push(0);
        widths.push(0);
        for pair in boundaries.windows(2) {
            let end = byte
                + chars
                    .by_ref()
                    .take(pair[1] - pair[0])
                    .map(char::len_utf8)
                    .sum::<usize>();
            let cluster = &text[byte..end];
            let cells = if cluster.chars().next().is_some_and(char::is_control) {
                0
            } else {
                display_width(cluster)
            };
            if cells > columns {
                display
                    .get_or_insert_with(|| text[..byte].to_owned())
                    .push('…');
                width += 1;
            } else {
                if let Some(display) = &mut display {
                    display.push_str(cluster);
                }
                width += cells;
            }
            byte = end;
            bytes.push(display.as_ref().map_or(byte, String::len));
            widths.push(width);
        }
        let lines = wrap_lines(
            display.as_deref().unwrap_or(&text),
            &boundaries,
            &bytes,
            &widths,
            columns,
        );
        Self {
            text,
            display,
            columns,
            boundaries,
            widths,
            lines,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    /// Char length of the measured text (legacy's `text.length` in code units;
    /// this port counts Unicode scalar values throughout its buffer).
    pub fn len(&self) -> usize {
        self.boundaries.last().copied().unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub fn lines(&self) -> &[WrappedLine] {
        &self.lines
    }

    pub fn line(&self, index: usize) -> Option<&WrappedLine> {
        self.lines.get(index)
    }

    fn line_or_last(&self, index: usize) -> &WrappedLine {
        self.lines
            .get(index)
            .unwrap_or_else(|| self.lines.last().expect("measured text has one line"))
    }

    fn boundary_index(&self, offset: usize) -> usize {
        // Largest boundary <= offset.
        self.boundaries
            .partition_point(|boundary| *boundary <= offset)
            .saturating_sub(1)
    }

    /// The painted text of one visual row, newline excluded.
    pub fn line_text(&self, index: usize) -> &str {
        let line = self.line_or_last(index);
        &self.display.as_deref().unwrap_or(&self.text)[line.bytes.clone()]
    }

    /// Display width of one visual row.
    pub fn line_width(&self, index: usize) -> usize {
        self.line_or_last(index).width
    }

    /// `getPositionFromOffset` (`:1429-1481`): the visual row containing
    /// `offset` and the display column inside it.
    ///
    /// A shared wrap offset defaults to the end of the earlier visual row.
    pub fn position(&self, offset: usize) -> (usize, usize) {
        self.position_on_row(offset, None)
    }

    /// Snap a source char offset to its grapheme start. At a soft break the
    /// offset also names the start of the continuation; a vertical move can
    /// request that row instead. An unrelated or out-of-range row is ignored.
    pub(super) fn position_on_row(
        &self,
        offset: usize,
        preferred: Option<usize>,
    ) -> (usize, usize) {
        let cluster = self.boundary_index(offset);
        let row = preferred
            .filter(|&row| {
                self.lines.get(row).is_some_and(|line| {
                    line.clusters.start <= cluster && cluster <= line.clusters.end
                })
            })
            .unwrap_or_else(|| {
                self.lines
                    .partition_point(|line| line.clusters.end < cluster)
            });
        (
            row,
            self.widths[cluster] - self.widths[self.lines[row].clusters.start],
        )
    }

    /// `getOffsetFromPosition` (`:1386-1422`): the char offset at display
    /// `column` on visual row `line`. Inside a wide glyph, pick its start.
    pub fn offset_at(&self, line: usize, column: usize) -> usize {
        let line = self.line_or_last(line);
        if column > line.width && line.ends_with_newline {
            return self.boundaries[line.clusters.end + 1];
        }
        let widths = &self.widths[line.clusters.start..=line.clusters.end];
        let target = widths[0].saturating_add(column);
        let count = widths.partition_point(|&width| width <= target);
        self.boundaries[line.clusters.start + count - 1]
    }

    /// `nextOffset` (`:1496-1501`): first grapheme boundary after `offset`,
    /// else the end of the text.
    pub fn next_offset(&self, offset: usize) -> usize {
        self.boundaries
            .iter()
            .copied()
            .find(|boundary| *boundary > offset)
            .unwrap_or_else(|| self.len())
    }

    /// `prevOffset` (`:1503-1510`): last grapheme boundary before `offset`,
    /// else 0.
    pub fn prev_offset(&self, offset: usize) -> usize {
        if offset == 0 {
            return 0;
        }
        self.boundaries
            .iter()
            .copied()
            .rev()
            .find(|boundary| *boundary < offset)
            .unwrap_or(0)
    }

    /// `snapToGraphemeBoundary` (`:1516-1529`): the start of the cluster
    /// containing `offset`, unchanged when already on a boundary.
    pub fn snap(&self, offset: usize) -> usize {
        if offset == 0 {
            return 0;
        }
        let offset = offset.min(self.len());
        self.boundaries[self.boundary_index(offset)]
    }
}

/// Keep separator spaces and prefer whole words. A long word uses the current
/// row unless starting it on the next row would save a hard break, as in
/// `wrapAnsi({ hard: true, trim: false })`. Never break inside a grapheme.
fn wrap_lines(
    display: &str,
    boundaries: &[usize],
    bytes: &[usize],
    widths: &[usize],
    columns: usize,
) -> Vec<WrappedLine> {
    let count = boundaries.len() - 1;
    let glyph = |index: usize| &display[bytes[index]..bytes[index + 1]];
    let mut lines = Vec::new();
    let mut logical_row = 0;
    let mut first_in_logical_row = true;
    let mut start = 0;
    let mut emit = |end: usize, newline: bool| {
        lines.push(WrappedLine {
            start: boundaries[start],
            end: boundaries[end],
            bytes: bytes[start]..bytes[end],
            clusters: start..end,
            width: widths[end] - widths[start],
            logical_row,
            first_in_logical_row,
            ends_with_newline: newline,
        });
        start = end + usize::from(newline);
        first_in_logical_row = newline;
        logical_row += usize::from(newline);
    };
    let mut at = 0;
    let mut used = 0;
    while at < count {
        match glyph(at) {
            "\r" | "\n" | "\r\n" => {
                emit(at, true);
                used = 0;
                at += 1;
            }
            " " => {
                if used == columns {
                    emit(at, false);
                    used = 0;
                }
                used += 1;
                at += 1;
            }
            _ => {
                let mut end = at + 1;
                while end < count && !matches!(glyph(end), " " | "\r" | "\n" | "\r\n") {
                    end += 1;
                }
                let word = widths[end] - widths[at];
                let remaining = columns - used;
                if used > 0
                    && word > remaining
                    && (word <= columns
                        || (word - remaining).div_ceil(columns) == word.div_ceil(columns))
                {
                    emit(at, false);
                    used = 0;
                }
                while at < end {
                    let cells = widths[at + 1] - widths[at];
                    if used + cells > columns
                        || (used == columns && word > columns && widths[end] > widths[at])
                    {
                        emit(at, false);
                        used = 0;
                    }
                    used += cells;
                    at += 1;
                }
            }
        }
    }
    emit(count, false);
    lines
}

/// Wrap plain text with the styled transcript's [`super::wrap::wrap`] rules.
/// For editable prompt rows, use [`MeasuredText`].
///
/// This is the seam for the live band. `tty::wrap_band_text` is the remaining
/// caller that packs words by hand; swapping its body for this function moves
/// the band onto the shared cell model (tab zero columns, hard breaks per
/// scalar, word-wrap preference) without touching the erase accounting. The
/// band measures rows with `Span::width`, which charges a tab one column while
/// the wrapper charges it none, so a band caller must expand tabs before
/// painting (its current packer already does, at four spaces) — no row here is
/// wider than `columns` under the wrapper's own measure. `tty.rs` is outside
/// this lane's write set, so the swap is V1's wiring step; the `dead_code`
/// allowance marks the delivered-but-unapplied window until then.
///
/// Unlike the band's current packer this keeps leading and repeated spaces
/// (`trim: false`), because a row that the band prints must be the row the
/// wrapper measured; a caller that wants the band's space collapse trims the
/// row itself. Empty text yields one empty row (the wrapper's own split), so a
/// caller that paints nothing for an empty answer must guard before calling —
/// `wrap_band_text` returns no rows there today.
#[allow(dead_code)]
pub(crate) fn wrap_plain_rows(text: &str, columns: usize) -> Vec<String> {
    // Match the transcript renderer's sanitizer: keep line breaks and tabs,
    // drop other control characters. In particular, a lone `\r` must not
    // survive as a visible cell in the live band while `wrap_styled` removes
    // it, or the two wrapping seams disagree on row boundaries.
    let cleaned: String = text
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect();
    super::wrap::wrap(&cleaned, columns)
        .split('\n')
        .map(str::to_owned)
        .collect()
}

/// `Cursor` (`src/utils/Cursor.ts:151-1106`), reduced to the prompt's portable
/// motion set. Every moving method returns a cursor; offsets always land on a
/// grapheme boundary.
///
/// `preferred_column` is the one deliberate extension: legacy recomputes the
/// column from the actual caret on every `up()`/`down()`, so stepping into a
/// short line loses the column. The prompt keeps the requested column instead
/// (the "desired column" rule) and clears it on any horizontal move or edit.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Cursor<'a> {
    measured: &'a MeasuredText,
    offset: usize,
    preferred_column: Option<usize>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<'a> Cursor<'a> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(measured: &'a MeasuredText, offset: usize) -> Self {
        Self {
            measured,
            offset: measured.snap(offset),
            preferred_column: None,
        }
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn preferred_column(&self) -> Option<usize> {
        self.preferred_column
    }

    /// Builder for the deliberate `preferred_column` extension documented on
    /// [`Cursor`] (the "desired column" rule, `src/utils/Cursor.ts:151-1106`
    /// has no counterpart). No production caller yet — the prompt mutates the
    /// column through its motion methods — but kept as the extension's entry
    /// point rather than removed as dead code.
    pub fn with_preferred_column(mut self, column: Option<usize>) -> Self {
        self.preferred_column = column;
        self
    }

    pub fn position(&self) -> (usize, usize) {
        self.measured.position(self.offset)
    }

    pub fn text(&self) -> &str {
        self.measured.text()
    }

    pub fn is_at_start(&self) -> bool {
        self.offset == 0
    }

    pub fn is_at_end(&self) -> bool {
        self.offset >= self.measured.len()
    }

    fn at(self, offset: usize) -> Self {
        Self {
            measured: self.measured,
            offset: self.measured.snap(offset),
            preferred_column: None,
        }
    }

    /// `left()` (`:301-309`).
    pub fn left(self) -> Self {
        if self.offset == 0 {
            return self;
        }
        self.at(self.measured.prev_offset(self.offset))
    }

    /// `right()` (`:311-319`).
    pub fn right(self) -> Self {
        if self.is_at_end() {
            return self;
        }
        self.at(self.measured.next_offset(self.offset))
    }

    fn characters(&self) -> Vec<char> {
        self.measured.text().chars().collect()
    }

    /// `prevWord()` (`:620-650`), via the measured UAX#29 word rules already
    /// living in [`super::word_breaks`].
    pub fn word_left(self) -> Self {
        if self.is_at_start() {
            return self;
        }
        let characters = self.characters();
        let target = super::word_breaks::prev_word(&characters, self.offset);
        if target == self.offset {
            return self;
        }
        self.at(target)
    }

    /// `nextWord()` (`:561-579`).
    pub fn word_right(self) -> Self {
        if self.is_at_end() {
            return self;
        }
        let characters = self.characters();
        let target = super::word_breaks::next_word(&characters, self.offset);
        if target == self.offset {
            return self;
        }
        self.at(target)
    }

    /// `up()` (`:353-375`) with the desired column retained across consecutive
    /// vertical moves. At the first visual row the cursor is unchanged.
    pub fn up(self) -> Self {
        let (line, column) = self.position();
        if line == 0 {
            return self;
        }
        self.vertical(line - 1, column)
    }

    /// `down()` (`:377-408`), same desired-column rule.
    pub fn down(self) -> Self {
        let (line, column) = self.position();
        if line + 1 >= self.measured.line_count() {
            return self;
        }
        self.vertical(line + 1, column)
    }

    fn vertical(self, line: usize, column: usize) -> Self {
        let desired = self.preferred_column.unwrap_or(column);
        let target_column = desired.min(self.measured.line_width(line));
        let offset = self.measured.offset_at(line, target_column);
        if offset == self.offset {
            return self;
        }
        Self {
            measured: self.measured,
            offset,
            preferred_column: Some(desired),
        }
    }

    /// `startOfLine()`/`endOfLine()` reduced to the visual row containing the
    /// caret.
    pub fn line_start(self) -> Self {
        let (line, _) = self.position();
        self.at(self.measured.line_or_last(line).start)
    }

    pub fn line_end(self) -> Self {
        let (line, _) = self.position();
        self.at(self.measured.line_or_last(line).end)
    }
}



























































































































































































































































































































































































 
