//! Ink's word-wrapping primitive: the port of `Bun.wrapAnsi`, which is what
//! `src/ink/wrapAnsi.ts` selects whenever Bun is the runtime (it is) and what
//! `src/ink/wrap-text.ts` calls for `textWrap: 'wrap'` (`trim: false`) and
//! `'wrap-trim'` (`trim: true`), always with `hard: true`.
//!
//! The implementation follows Bun 1.4.0's `src/jsc/bindings/wrapAnsi.cpp` and
//! its shared `ANSIHelpers.h` grammar, which is the source of the observable
//! byte output — NOT the npm `wrap-ansi` package the Bun fallback uses. Earlier
//! comparisons noted several differences from that fallback. The referenced
//! oracle fixture is not present in this checkout, so these notes are not
//! backed by a currently runnable differential test.
//!
//! * tabs are kept verbatim and measure as zero columns (npm expands them to
//!   eight-column stops);
//! * styles are tracked as one "last single-number SGR code", not a stack: a
//!   multi-parameter sequence such as `\x1b[1;31m` does not become the active
//!   style, and an inner `\x1b[1m` is forgotten once `\x1b[31m` opens;
//! * a wrap-induced newline closes the active code before it and reopens the
//!   *code number* after it (`\x1b[31m` reopens as `\x1b[31m`, `\x1b[01m` as
//!   `\x1b[1m`). Input newlines are line separators and never get style
//!   rewrites.
//!
//! Both word measurement and hard breaks use [`display_width`] on printable
//! text. We depart from Bun's per-scalar hard breaks to keep each terminal
//! grapheme intact. As in the prompt, a glyph wider than a row becomes `…`.
//!
//! Deliberate limits, none of which Ink's call sites exercise:
//! * OSC 8 hyperlinks are preserved as opaque zero-width sequences but are not
//!   closed/reopened around inserted newlines (Bun does repeat them).
//! * Columns are `usize`; Bun's JS binding maps a non-positive column count to
//!   zero, and the zero case is reproduced here (return the input untouched).
//! * The style rewriter only tracks SGR sequences, as Bun's line joiner does;
//!   other escape payloads are skipped without being interpreted.
use ratatui::{style::Style, text::Span};
use regex::Regex;
use std::sync::OnceLock;

use super::cursor::display_width;

const ESC: char = '\u{1b}';

/// Options matching Bun's `WrapAnsiOptions` defaults. Ink always passes
/// `hard: true` plus its `trim` choice and leaves `wordWrap` at the default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Options {
    pub trim: bool,
    pub hard: bool,
    pub word_wrap: bool,
    pub ambiguous_is_narrow: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            trim: true,
            hard: false,
            word_wrap: true,
            ambiguous_is_narrow: true,
        }
    }
}

/// `wrapAnsi(text, maxWidth, {trim: false, hard: true})` — Ink's
/// `textWrap: 'wrap'`.
pub(crate) fn wrap(text: &str, columns: usize) -> String {
    wrap_ansi(
        text,
        columns,
        Options {
            trim: false,
            hard: true,
            ..Options::default()
        },
    )
}

/// `wrapAnsi(text, maxWidth, {trim: true, hard: true})` — Ink's
/// `textWrap: 'wrap-trim'`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn wrap_trim(text: &str, columns: usize) -> String {
    wrap_ansi(
        text,
        columns,
        Options {
            trim: true,
            hard: true,
            ..Options::default()
        },
    )
}

/// The port of `Bun.wrapAnsi(input, columns, options)`.
pub(crate) fn wrap_ansi(text: &str, columns: usize, options: Options) -> String {
    // Bun's binding maps a non-positive/NaN column count to 0 and both the
    // empty input and the 0-column case return the input unchanged.
    if columns == 0 || text.is_empty() {
        return text.to_owned();
    }
    let characters: Vec<char> = text.chars().collect();
    let mut result = String::new();
    let mut line_start = 0usize;
    let mut first_line = true;
    loop {
        let mut line_end = characters.len();
        let mut line_break = None;
        for (offset, character) in characters[line_start..].iter().enumerate() {
            if matches!(character, '\n' | '\r') {
                line_end = line_start + offset;
                line_break = Some(line_end);
                break;
            }
        }
        if !first_line {
            result.push('\n');
        }
        first_line = false;
        let rows = process_line(&characters[line_start..line_end], columns, options);
        if !rows.is_empty() {
            result.push_str(&join_rows(&rows));
        }
        let Some(break_at) = line_break else {
            break;
        };
        // A CRLF pair is one break, as in Bun's line scanner.
        line_start = if characters[break_at] == '\r' && characters.get(break_at + 1) == Some(&'\n')
        {
            break_at + 2
        } else {
            break_at + 1
        };
    }
    result
}

// ---------------------------------------------------------------------------
// ANSI escape grammar (`ANSIHelpers.h`)
// ---------------------------------------------------------------------------

/// `ANSI::isEscapeCharacter`: the introducers the wrapper treats as zero-width
/// sequences. 0x9C (C1 ST) is a terminator, not an introducer, and is handled
/// separately by the scanners.
fn is_escape_character(character: char) -> bool {
    matches!(
        character,
        '\u{1b}' | '\u{90}' | '\u{98}' | '\u{9b}' | '\u{9d}' | '\u{9e}' | '\u{9f}'
    )
}

fn is_escape_stop(character: char) -> bool {
    is_escape_character(character) || character == '\u{9c}'
}

/// `ANSI::findEscapeCharacter`: the next byte that starts (or terminates) a
/// sequence.
fn find_escape_character(characters: &[char], start: usize, end: usize) -> Option<usize> {
    (start..end).find(|index| is_escape_stop(characters[*index]))
}

/// `ANSI::consumeANSI`: the end of the sequence starting at `start`, or `end`
/// when it runs off the string. A byte that cannot continue a sequence is left
/// unconsumed, exactly as the reference state machine does.
fn consume_ansi(characters: &[char], start: usize, end: usize) -> usize {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Start,
        GotEsc,
        IgnoreNextCharacter,
        InCsi,
        InOsc,
        InOscGotEsc,
        NeedSt,
        NeedStGotEsc,
    }

    let mut state = State::Start;
    let mut index = start;
    while index < end {
        let character = characters[index];
        match state {
            State::Start => match character {
                '\u{1b}' => state = State::GotEsc,
                '\u{9b}' => state = State::InCsi,
                '\u{9d}' => state = State::InOsc,
                '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => state = State::NeedSt,
                _ => return index,
            },
            State::GotEsc => match character {
                '\u{1b}' => {}
                '\u{18}' | '\u{1a}' => state = State::Start,
                '[' => state = State::InCsi,
                ']' => state = State::InOsc,
                'P' | 'X' | '^' | '_' => state = State::NeedSt,
                '\u{20}'..='\u{2f}' => state = State::IgnoreNextCharacter,
                '\u{30}'..='\u{7e}' => state = State::Start,
                '\u{9c}' => state = State::Start,
                _ => return index,
            },
            State::IgnoreNextCharacter => {
                state = if character == '\u{1b}' {
                    State::GotEsc
                } else {
                    State::Start
                };
            }
            State::InOscGotEsc | State::NeedStGotEsc => {
                if character == '\\' {
                    state = State::Start;
                } else {
                    // Any other ESC aborts the payload and introduces a new
                    // sequence; this character is the one after that ESC.
                    state = State::GotEsc;
                    continue;
                }
            }
            State::InCsi => {
                let mut terminator = None;
                let mut scan = index;
                while scan < end {
                    let candidate = characters[scan];
                    if matches!(candidate, '\u{1b}' | '\u{18}' | '\u{1a}' | '\u{9c}')
                        || ('\u{40}'..='\u{7e}').contains(&candidate)
                    {
                        terminator = Some((scan, candidate));
                        break;
                    }
                    scan += 1;
                }
                let Some((scan, candidate)) = terminator else {
                    return end;
                };
                state = if candidate == '\u{1b}' {
                    State::GotEsc
                } else {
                    State::Start
                };
                index = scan;
            }
            State::InOsc | State::NeedSt => {
                let osc = state == State::InOsc;
                let mut terminator = None;
                let mut scan = index;
                while scan < end {
                    let candidate = characters[scan];
                    if matches!(candidate, '\u{1b}' | '\u{9c}' | '\u{18}' | '\u{1a}')
                        || (osc && candidate == '\u{7}')
                    {
                        terminator = Some((scan, candidate));
                        break;
                    }
                    scan += 1;
                }
                let Some((scan, candidate)) = terminator else {
                    return end;
                };
                if candidate == '\u{1b}' {
                    state = if osc {
                        State::InOscGotEsc
                    } else {
                        State::NeedStGotEsc
                    };
                } else {
                    state = State::Start;
                }
                index = scan;
            }
        }
        index += 1;
    }
    end
}

// ---------------------------------------------------------------------------
// Widths
// ---------------------------------------------------------------------------

/// Strip ANSI and controls in one pass. The hard-break loop reuses this text
/// to see graphemes even when a style changes inside one.
fn visible_text(characters: &[char]) -> String {
    let mut text = String::with_capacity(characters.len());
    let mut index = 0usize;
    while index < characters.len() {
        if is_escape_character(characters[index]) {
            let after = consume_ansi(characters, index, characters.len());
            index = if after > index { after } else { index + 1 };
        } else {
            if !characters[index].is_control() {
                text.push(characters[index]);
            }
            index += 1;
        }
    }
    text
}

/// Width of a run, escape sequences excluded: the shared cluster-aware rule.
/// Control characters are zero columns to Ink's `stringWidth`; ratatui counts
/// a bare tab or newline as one, so they are filtered before measuring (the
/// renderer's `measure_width` applies the same rule per cluster).
fn visible_width(characters: &[char]) -> usize {
    display_width(&visible_text(characters))
}

fn is_mark(character: char) -> bool {
    static MARKS: OnceLock<Regex> = OnceLock::new();
    let marks = MARKS.get_or_init(|| Regex::new(r"^\p{M}$").expect("static mark pattern"));
    let mut buffer = [0u8; 4];
    marks.is_match(character.encode_utf8(&mut buffer))
}

/// A word-initial codepoint that fuses with the separator space into one
/// grapheme cluster (`Grapheme_Cluster_Break=Extend|ZWJ|SpacingMark`), making
/// row widths non-additive. This mirrors `wordStartsNewCluster`'s grapheme
/// probe against a preceding space.
fn starts_fused_cluster(character: char) -> bool {
    matches!(
        character,
        '\u{200c}'
            | '\u{200d}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{e0020}'..='\u{e007f}'
            | '\u{e0100}'..='\u{e01ef}'
            | '\u{1f3fb}'..='\u{1f3ff}'
            | '\u{ff9e}'
            | '\u{ff9f}'
    ) || is_mark(character)
}

fn skip_leading_ansi(word: &[char]) -> &[char] {
    let mut index = 0usize;
    while index < word.len() && is_escape_character(word[index]) {
        let after = consume_ansi(word, index, word.len());
        index = if after > index { after } else { index + 1 };
    }
    &word[index..]
}

fn word_starts_new_cluster(word: &[char]) -> bool {
    let Some(&first) = skip_leading_ansi(word).first() else {
        return true;
    };
    first.is_ascii() || !starts_fused_cluster(first)
}

fn word_seam_is_ascii(row_tail: char, word: &[char]) -> bool {
    match skip_leading_ansi(word).first() {
        None => true,
        Some(first) => row_tail.is_ascii() && first.is_ascii(),
    }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// One output row plus the state of its incremental leading-space trim
/// (`Row::m_trimScanOffset` / `m_leadingTrimComplete` in the reference).
#[derive(Clone, Debug, Default)]
struct Row {
    data: Vec<char>,
    trim_scan_offset: usize,
    leading_trim_complete: bool,
}

impl Row {
    fn width(&self) -> usize {
        visible_width(&self.data)
    }

    /// `Row::trimLeadingSpaces`: remove spaces and tabs from the row's leading
    /// whitespace run, preserving escape sequences and continuing past them.
    /// The scan is incremental: once a visible character is reached it is
    /// never restarted. Only spaces count towards the removed width; tabs are
    /// zero columns.
    fn trim_leading_spaces(&mut self) -> usize {
        if self.leading_trim_complete {
            return 0;
        }
        let size = self.data.len();
        let mut read = self.trim_scan_offset;
        let mut write = self.trim_scan_offset;
        let mut removed_width = 0usize;
        while read < size {
            let character = self.data[read];
            if is_escape_character(character) {
                let sequence_end = consume_ansi(&self.data, read, size);
                let sequence_len = sequence_end.saturating_sub(read);
                if write != read {
                    self.data.copy_within(read..read + sequence_len, write);
                }
                read += sequence_len;
                write += sequence_len;
            } else if character == ' ' || character == '\t' {
                if character == ' ' {
                    removed_width += 1;
                }
                read += 1;
            } else {
                self.leading_trim_complete = true;
                break;
            }
        }
        if write != read {
            self.data.copy_within(read..size, write);
            self.data.truncate(write + (size - read));
        }
        self.trim_scan_offset = write;
        removed_width
    }
}

// ---------------------------------------------------------------------------
// Wrapping
// ---------------------------------------------------------------------------

/// `findWordSeparator`: the next space that is not inside an escape payload.
fn find_word_separator(characters: &[char], start: usize, end: usize) -> usize {
    let next_space = |from: usize| {
        (from..end)
            .find(|index| characters[*index] == ' ')
            .unwrap_or(end)
    };
    let mut space = next_space(start);
    let mut index = start;
    loop {
        let Some(escape) = find_escape_character(characters, index, space) else {
            return space;
        };
        let after = consume_ansi(characters, escape, end);
        index = if after > escape { after } else { escape + 1 };
        if index > space {
            space = next_space(index);
        }
    }
}

/// `wrapWord`: fill the current row until the column budget is spent, open a
/// new row at every overflow, break once a row is exactly full and characters
/// remain, and fold a trailing zero-width row back onto the previous one.
fn wrap_word(rows: &mut Vec<Row>, word: &[char], printable: &str, columns: usize) {
    let mut visible = rows.last().map(Row::width).unwrap_or(0);
    let span = Span::raw(printable);
    let mut glyphs = span.styled_graphemes(Style::default());
    let mut glyph_bytes_left = 0;
    let mut clipped = false;
    let mut index = 0usize;
    while index < word.len() {
        let character = word[index];
        if character.is_control() {
            let sequence_end = if is_escape_character(character) {
                consume_ansi(word, index, word.len()).max(index + 1)
            } else {
                index + 1
            };
            rows.last_mut()
                .expect("a row exists")
                .data
                .extend_from_slice(&word[index..sequence_end]);
            index = sequence_end;
            continue;
        }
        // Reserve the complete glyph at its first printable character. ANSI
        // sequences and tabs above stay in place and consume no glyph bytes.
        if glyph_bytes_left == 0 {
            let glyph = glyphs.next().expect("printable character has a glyph");
            glyph_bytes_left = glyph.symbol.len();
            let width = display_width(glyph.symbol);
            clipped = width > columns;
            let cells = if clipped { 1 } else { width };
            if visible + cells > columns {
                rows.push(Row::default());
                visible = 0;
            }
            visible += cells;
            if clipped {
                rows.last_mut().expect("a row exists").data.push('…');
            }
        }
        if !clipped {
            rows.last_mut().expect("a row exists").data.push(character);
        }
        glyph_bytes_left -= character.len_utf8();
        index += 1;
        if glyph_bytes_left == 0 && visible == columns && index < word.len() {
            rows.push(Row::default());
            visible = 0;
        }
    }
    if visible == 0 && rows.len() > 1 && !rows.last().expect("a row exists").data.is_empty() {
        let tail = rows.pop().expect("a row exists");
        rows.last_mut()
            .expect("a row exists")
            .data
            .extend_from_slice(&tail.data);
    }
}

/// `trimRowTrailingSpaces`: past the last space-delimited word with visible
/// content, drop separator spaces only. Escapes, zero-width text and tabs stay,
/// which is what `wrap-ansi`'s `stringVisibleTrimSpacesRight` does.
fn trim_row_trailing_spaces(row: &mut Row) {
    let end = row.data.len();
    let mut last_visible_end = 0usize;
    let mut word_start = 0usize;
    loop {
        let word_end = find_word_separator(&row.data, word_start, end);
        if visible_width(&row.data[word_start..word_end]) > 0 {
            last_visible_end = word_end;
        }
        if word_end == end {
            break;
        }
        word_start = word_end + 1;
    }
    if last_visible_end == end {
        return;
    }
    let mut write = last_visible_end;
    let mut index = last_visible_end;
    while index < end {
        if is_escape_character(row.data[index]) {
            let sequence_end = consume_ansi(&row.data, index, end);
            let sequence_end = if sequence_end > index {
                sequence_end
            } else {
                index + 1
            };
            if write != index {
                row.data.copy_within(index..sequence_end, write);
            }
            write += sequence_end - index;
            index = sequence_end;
        } else {
            if row.data[index] != ' ' {
                row.data[write] = row.data[index];
                write += 1;
            }
            index += 1;
        }
    }
    row.data.truncate(write);
}

/// `getCloseCode` (`ANSI::sgrCloseCode`): the code that closes an opening SGR
/// code. `None` means "not an opening code" — close and unknown codes have no
/// mapping and are never re-emitted around a newline.
fn close_code(code: u32) -> Option<u32> {
    Some(match code {
        1 | 2 => 22,
        3 | 20 => 23,
        4 | 21 => 24,
        5 | 6 => 25,
        7 => 27,
        8 => 28,
        9 => 29,
        30..=38 | 90..=97 => 39,
        40..=48 | 100..=107 => 49,
        51 | 52 => 54,
        53 => 55,
        58 => 59,
        73 | 74 => 75,
        _ => return None,
    })
}

/// `parseSgrCode`: a single numeric parameter followed by the `m` final byte.
/// A multi-parameter body (`1;31`) or any other final byte returns `None`, and
/// the caller leaves the active style untouched.
fn parse_sgr_code(characters: &[char], body: usize, end: usize) -> Option<u32> {
    let mut code = 0u32;
    for &character in &characters[body..end] {
        match character {
            '0'..='9' => {
                code = code
                    .wrapping_mul(10)
                    .wrapping_add(u32::from(character as u8 - b'0'));
            }
            'm' => return Some(code),
            _ => return None,
        }
    }
    None
}

/// `trackEscape`'s CSI scan: the end of one sequence, not of a run of them.
/// ECMA-48 §5.4: parameters until a final byte in 0x40-0x7E; ESC, CAN, SUB and
/// the C1 ST abort the sequence instead.
fn csi_sequence_end(characters: &[char], body: usize, end: usize) -> usize {
    let mut index = body;
    while index < end {
        let character = characters[index];
        if character == ESC {
            return index;
        }
        if ('\u{40}'..='\u{7e}').contains(&character)
            || character == '\u{18}'
            || character == '\u{1a}'
            || character == '\u{9c}'
        {
            return index + 1;
        }
        index += 1;
    }
    end
}

/// The end of one OSC (`osc`) or DCS/SOS/PM/APC control string: BEL terminates
/// an OSC, ST (C1 or `ESC \`) terminates both, CAN/SUB abort either.
fn string_sequence_end(characters: &[char], body: usize, end: usize, osc: bool) -> usize {
    let mut index = body;
    while index < end {
        let character = characters[index];
        if character == ESC {
            return if index + 1 < end && characters[index + 1] == '\\' {
                index + 2
            } else {
                index
            };
        }
        if (osc && character == '\u{7}')
            || character == '\u{9c}'
            || character == '\u{18}'
            || character == '\u{1a}'
        {
            return index + 1;
        }
        index += 1;
    }
    end
}

/// `trackEscape`: classify the sequence starting at `seq`, updating the single
/// active SGR code, and return the index after the sequence. Unlike
/// [`consume_ansi`], this stops after the FIRST sequence: adjacent SGR codes
/// are distinct style events, not one opaque run.
fn track_escape(
    characters: &[char],
    seq: usize,
    end: usize,
    escape_code: &mut Option<u32>,
) -> usize {
    #[derive(Clone, Copy)]
    enum Kind {
        Csi,
        Osc,
        Control,
    }

    let first = characters[seq];
    let (body, kind) = match first {
        ESC => {
            if seq + 1 >= end {
                return end;
            }
            match characters[seq + 1] {
                '[' => (seq + 2, Kind::Csi),
                ']' => (seq + 2, Kind::Osc),
                'P' | 'X' | '^' | '_' => (seq + 2, Kind::Control),
                '\u{20}'..='\u{2f}' => {
                    // nF: ESC, intermediate byte, one more code unit (an ESC
                    // there aborts it).
                    return if end - seq >= 3 && characters[seq + 2] != ESC {
                        seq + 3
                    } else {
                        seq + 2
                    };
                }
                '\u{30}'..='\u{7e}' => return seq + 2,
                _ => return seq + 1,
            }
        }
        '\u{9b}' => (seq + 1, Kind::Csi),
        '\u{9d}' => (seq + 1, Kind::Osc),
        '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => (seq + 1, Kind::Control),
        _ => return seq + 1,
    };

    match kind {
        Kind::Csi => {
            let sequence_end = csi_sequence_end(characters, body, end);
            if let Some(code) = parse_sgr_code(characters, body, sequence_end) {
                // 0 resets everything; 39 is the explicit foreground reset.
                // Bun treats both as "no active code"; every other single code
                // is stored even when it has no close mapping, which is how a
                // close code such as 22 stops reopening the style it closed.
                if code == 0 || code == 39 {
                    *escape_code = None;
                } else {
                    *escape_code = Some(code);
                }
            }
            sequence_end
        }
        Kind::Osc => string_sequence_end(characters, body, end, true),
        Kind::Control => string_sequence_end(characters, body, end, false),
    }
}

/// `joinRowsWithAnsiPreservation`: join rows with one `\n`, closing the active
/// SGR code before each inserted newline and reopening it after.
fn join_rows(rows: &[Row]) -> String {
    let mut escape_code: Option<u32> = None;
    let mut result = String::new();
    for (row_index, row) in rows.iter().enumerate() {
        if row_index > 0 {
            result.push('\n');
            if let Some(code) = escape_code {
                if close_code(code).is_some() {
                    result.push_str(&format!("{ESC}[{code}m"));
                }
            }
        }
        let mut index = 0usize;
        while index < row.data.len() {
            let Some(escape) = find_escape_character(&row.data, index, row.data.len()) else {
                result.extend(row.data[index..].iter());
                break;
            };
            let sequence_end = track_escape(&row.data, escape, row.data.len(), &mut escape_code);
            result.extend(row.data[index..sequence_end].iter());
            index = sequence_end;
        }
        if row_index + 1 < rows.len() {
            if let Some(code) = escape_code {
                if let Some(close) = close_code(code) {
                    result.push_str(&format!("{ESC}[{close}m"));
                }
            }
        }
    }
    result
}

/// `processLine`: one input line, already free of newline characters.
fn process_line(characters: &[char], columns: usize, options: Options) -> Vec<Row> {
    if options.trim {
        let mut start = 0usize;
        let mut end = characters.len();
        while start < end && (characters[start] == ' ' || characters[start] == '\t') {
            start += 1;
        }
        while end > start && (characters[end - 1] == ' ' || characters[end - 1] == '\t') {
            end -= 1;
        }
        if start >= end {
            return Vec::new();
        }
    }

    let mut rows = vec![Row::default()];
    let mut last_row_width = 0usize;
    let mut last_row_width_dirty = false;
    let mut word_start = 0usize;
    let mut word_index = 0usize;
    loop {
        let word_end = find_word_separator(characters, word_start, characters.len());
        if options.trim {
            let removed = rows.last_mut().expect("a row exists").trim_leading_spaces();
            if !last_row_width_dirty {
                last_row_width = last_row_width.saturating_sub(removed);
            }
        }
        if last_row_width_dirty {
            last_row_width = rows.last().expect("a row exists").width();
            last_row_width_dirty = false;
        }
        let mut row_length = last_row_width;
        let mut space_precedes_word = true;
        let mut row_tail = ' ';

        if word_index != 0 {
            if row_length >= columns && (!options.word_wrap || !options.trim) {
                rows.push(Row::default());
                row_length = 0;
            }
            if row_length > 0 || !options.trim {
                rows.last_mut().expect("a row exists").data.push(' ');
                row_length += 1;
            } else if let Some(&last) = rows.last().expect("a row exists").data.last() {
                space_precedes_word = false;
                row_tail = last;
            }
        }

        let word = &characters[word_start..word_end];
        let printable = visible_text(word);
        let word_len = display_width(&printable);

        if options.hard && word_len > columns {
            let remaining = columns.saturating_sub(row_length);
            let breaks_starting_this_line = 1 + if word_len > remaining {
                (word_len - remaining - 1) / columns
            } else {
                0
            };
            let breaks_starting_next_line = if word_len > 0 {
                (word_len - 1) / columns
            } else {
                0
            };
            if breaks_starting_next_line < breaks_starting_this_line {
                rows.push(Row::default());
            }
            last_row_width_dirty = true;
            wrap_word(&mut rows, word, &printable, columns);
        } else {
            let overflow =
                row_length.saturating_add(word_len) > columns && row_length > 0 && word_len > 0;
            if overflow && !options.word_wrap && row_length < columns {
                last_row_width_dirty = true;
                wrap_word(&mut rows, word, &printable, columns);
            } else {
                if overflow {
                    rows.push(Row::default());
                    row_length = 0;
                }
                if row_length.saturating_add(word_len) > columns && !options.word_wrap {
                    last_row_width_dirty = true;
                    wrap_word(&mut rows, word, &printable, columns);
                } else {
                    rows.last_mut()
                        .expect("a row exists")
                        .data
                        .extend_from_slice(word);
                    let additive = if space_precedes_word {
                        word_starts_new_cluster(word)
                    } else {
                        word_seam_is_ascii(row_tail, word)
                    };
                    if additive {
                        last_row_width = row_length.saturating_add(word_len);
                    } else {
                        last_row_width_dirty = true;
                    }
                }
            }
        }

        if word_end == characters.len() {
            break;
        }
        word_start = word_end + 1;
        word_index += 1;
    }

    if options.trim {
        for row in &mut rows {
            trim_row_trailing_spaces(row);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::wrap;

    #[test]
    fn hard_wrap_keeps_whole_graphemes_at_the_margin() {
        assert_eq!(wrap("abce\u{301}x", 4), "abce\u{301}\nx");
        assert_eq!(wrap("ab👩‍💻x", 4), "ab👩‍💻\nx");
        assert_eq!(wrap("abc❤️x", 4), "abc\n❤️x");
    }

    #[test]
    fn one_column_replaces_each_oversized_glyph_once() {
        assert_eq!(wrap("界👩‍💻e\u{301}", 1), "…\n…\ne\u{301}");
    }

    #[test]
    fn hard_wrap_preserves_controls_inside_and_after_a_grapheme() {
        assert_eq!(
            wrap("a\te\x1b[31m\u{301}b\x1b[0m", 2),
            "a\te\x1b[31m\u{301}\x1b[39m\n\x1b[31mb\x1b[0m"
        );
    }
}
