use ratatui::{
    style::Style,
    text::{Line, Span},
};

use std::borrow::Cow;

#[cfg(test)]
#[path = "../../../tests/tui-layout/messages.rs"]
mod layout_tests;
pub(in crate::tty) mod tool_activity;

use super::design::{self, MessageRole};
use crate::tty::{
    TranscriptEntry, TranscriptKind,
    copy_layout::{CopyLayout, MessageRow, RowBreak},
    display_multiline_text as display_text, folded_prompt,
    markdown::{
        self,
        stream_fence::{FirstLine, Lead},
    },
    theme::Theme,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wrap {
    Prose,
    Literal,
}

impl Wrap {
    fn text(line: &str) -> Self {
        if line.starts_with(' ') {
            Self::Literal
        } else {
            Self::Prose
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prefix {
    /// Copy the list marker once; indent the remaining rows of this item.
    Item,
    /// Repeat the quote bar on screen but copy it only once.
    Quote,
    /// Line numbers are never part of the text being selected.
    Gutter,
    /// Repeat the code rail while excluding it from copied source.
    Code,
}

struct MessageRows<'a> {
    marker: &'a str,
    marker_style: Style,
    indent: String,
    room: usize,
    fill_background: Option<ratatui::style::Color>,
    body_room: usize,
    /// Session storage retains logical rows; the viewport wraps them later.
    logical: bool,
    /// The message body already began before these rows (a retained stream
    /// tail cut out of a fenced block). The first row must use the hanging
    /// gutter rather than redrawing the message marker mid-answer.
    continued: bool,
    lines: Vec<MessageRow>,
}

impl<'a> MessageRows<'a> {
    fn new(room: usize, marker: &'a str, marker_style: Style) -> Self {
        Self::with_continuation(room, marker, marker_style, false)
    }

    fn continued(room: usize, marker: &'a str, marker_style: Style) -> Self {
        Self::with_continuation(room, marker, marker_style, true)
    }

    fn with_continuation(
        room: usize,
        marker: &'a str,
        marker_style: Style,
        continued: bool,
    ) -> Self {
        let room = room.max(1);
        // A later wide glyph in a delta must not move any earlier row's gutter.
        let marker = if Span::raw(marker).width() + 2 <= room {
            marker
        } else if Span::raw(marker.trim()).width() + 2 <= room {
            marker.trim()
        } else {
            ""
        };
        let marker_width = Span::raw(marker).width();
        Self {
            marker,
            marker_style,
            indent: " ".repeat(marker_width),
            room,
            fill_background: None,
            body_room: room - marker_width,
            logical: false,
            continued,
            lines: Vec::new(),
        }
    }

    fn push_plain_assistant(&mut self, line: &str) {
        self.push(vec![Span::raw(line.to_owned())], None, Wrap::text(line));
    }

    fn push(
        &mut self,
        spans: Vec<Span<'static>>,
        prefix: Option<(Prefix, Span<'static>)>,
        wrap: Wrap,
    ) {
        let mut spans = spans;
        let mut prefix = prefix;
        let hanging = match &prefix {
            Some((_, span)) if span.width() + 2 <= self.body_room => span.width(),
            _ => {
                if let Some((kind, span)) = prefix.take()
                    && !matches!(kind, Prefix::Gutter | Prefix::Code)
                {
                    spans.insert(0, span);
                }
                0
            }
        };
        let room = self.body_room - hanging;
        let logical = self.logical;
        let mut emit = |part: Line<'static>, before| {
            let first_row = self.lines.is_empty() && !self.continued;
            let lead = if first_row { self.marker } else { &self.indent };
            let mut row = Vec::with_capacity(1 + usize::from(hanging > 0) + part.spans.len());
            row.push(Span::styled(
                lead.to_owned(),
                if first_row || !self.indent.trim().is_empty() {
                    self.marker_style
                } else {
                    Style::default()
                },
            ));
            let mut skip = Span::raw(self.indent.as_str()).width();
            if let Some((kind, span)) = &prefix {
                let first = before == RowBreak::Hard;
                if !first || matches!(kind, Prefix::Gutter | Prefix::Code) {
                    skip += hanging;
                }
                row.push(if first || matches!(kind, Prefix::Quote | Prefix::Code) {
                    span.clone()
                } else {
                    Span::raw(" ".repeat(hanging))
                });
            }
            row.extend(part.spans);
            let mut line = Line::from(row);
            let mut copy = CopyLayout {
                prefix: skip,
                suffix: 0,
                before,
            };
            if !logical && let Some(background) = self.fill_background {
                let padding = self.room.saturating_sub(line.width());
                if padding > 0 {
                    line.spans.push(Span::styled(
                        " ".repeat(padding),
                        Style::default().bg(background),
                    ));
                    copy.suffix = padding;
                }
            }
            self.lines.push(MessageRow { line, copy });
        };
        let mut line = Line::from(spans);
        if logical {
            align_grapheme_styles(&mut line.spans);
            emit(line, RowBreak::Hard);
        } else {
            wrap_line(line, room, wrap, emit);
        }
    }
}

impl MessageRow {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub(in crate::tty) fn plain_assistant(text: &str, room: usize, marker: &str) -> Vec<Self> {
        if text.trim().is_empty() {
            return Vec::new();
        }
        let mut rows = MessageRows::new(room, marker, Style::default());
        for line in text.split('\n') {
            rows.push_plain_assistant(line);
        }
        rows.lines
    }
}

fn align_grapheme_styles(spans: &mut [Span<'static>]) {
    if spans.len() < 2 || spans.iter().all(|span| span.content.is_ascii()) {
        return;
    }
    let joined = Span::raw(
        spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>(),
    );
    let mut glyphs = joined.styled_graphemes(Style::default());
    let (mut original, mut aligned) = (0, 0);
    for span in spans {
        let end = original + span.content.len();
        let start = aligned;
        while aligned < end {
            let Some(glyph) = glyphs.next() else { return };
            aligned += glyph.symbol.len();
        }
        if (original, end) != (start, aligned) {
            span.content = joined.content[start..aligned].to_owned().into();
        }
        original = end;
    }
}

fn cjk_punctuation_pair(left: &str, right: &str) -> bool {
    (!left.is_ascii() && "（〔［｛〈《「『【“‘".contains(left))
        || (!right.is_ascii() && "）〕］｝〉》」』】”’，。、；：！？".contains(right))
}

fn wrap_line(
    mut line: Line<'static>,
    room: usize,
    wrap: Wrap,
    mut emit: impl FnMut(Line<'static>, RowBreak),
) {
    align_grapheme_styles(&mut line.spans);
    if line.width() <= room {
        emit(line, RowBreak::Hard);
        return;
    }
    let glyphs: Vec<_> = line
        .spans
        .iter()
        .flat_map(|span| span.styled_graphemes(line.style))
        .map(|glyph| {
            let width = Span::raw(glyph.symbol).width();
            let space = glyph.symbol == " ";
            (glyph, width, space)
        })
        .collect();
    let mut tokens = glyphs.chunk_by(|a, b| a.2 == b.2).peekable();
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut before = RowBreak::Hard;
    let mut used = 0;
    let painted_width = |width| if width > room { 1 } else { width };
    let mut seen_word = false;
    while let Some(token) = tokens.next() {
        let break_at_gap = wrap == Wrap::Prose
            && token[0].2
            && seen_word
            && tokens.peek().is_some_and(|word| {
                let word_width: usize =
                    word.iter().map(|(_, width, _)| painted_width(*width)).sum();
                used + token.len() + word_width > room
            });
        seen_word |= !token[0].2;
        if break_at_gap {
            emit(Line::from(std::mem::take(&mut row)), before);
            before = RowBreak::Soft(token.len());
            used = 0;
        } else {
            for group in token.chunk_by(|a, b| {
                wrap == Wrap::Prose && cjk_punctuation_pair(a.0.symbol, b.0.symbol)
            }) {
                // Reserve the text and its punctuation together. If even an empty row can't
                // hold them all, start there and fall back to grapheme breaks.
                let reserve = if group.len() > 1 {
                    group
                        .iter()
                        .map(|g| painted_width(g.1))
                        .sum::<usize>()
                        .min(room)
                } else {
                    0
                };
                for (i, (glyph, width, _)) in group.iter().enumerate() {
                    let symbol = if *width > room { "…" } else { glyph.symbol };
                    let cells = painted_width(*width);
                    let needed = if i == 0 { cells.max(reserve) } else { cells };
                    if !row.is_empty() && used + needed > room {
                        emit(Line::from(std::mem::take(&mut row)), before);
                        before = RowBreak::Soft(0);
                        used = 0;
                    }
                    if let Some(span) = row.last_mut().filter(|span| span.style == glyph.style) {
                        span.content.to_mut().push_str(symbol);
                    } else {
                        row.push(Span::styled(symbol.to_owned(), glyph.style));
                    }
                    used += cells;
                }
            }
        }
    }
    if !row.is_empty() {
        emit(Line::from(row), before);
    }
}

fn into_lines(rows: Vec<MessageRow>) -> Vec<Line<'static>> {
    rows.into_iter().map(|row| row.line).collect()
}

pub(in crate::tty) fn plain_rows(
    entry: &TranscriptEntry,
    theme: &Theme,
    room: usize,
) -> Vec<Line<'static>> {
    into_lines(plain_copy_rows(entry, theme, room, false))
}

/// Styled source rows for the session journal, before viewport wrapping.
/// Retain the entire submitted prompt, including rows hidden by its preview.
pub(in crate::tty) fn session_canonical_prompt(
    entry: &TranscriptEntry,
    theme: &Theme,
) -> Vec<Line<'static>> {
    into_lines(plain_copy_rows_with_layout(
        entry,
        theme,
        usize::MAX,
        true,
        true,
    ))
}

pub(super) fn plain_copy_rows(
    entry: &TranscriptEntry,
    theme: &Theme,
    room: usize,
    expanded: bool,
) -> Vec<MessageRow> {
    plain_copy_rows_with_layout(entry, theme, room, expanded, false)
}

fn plain_copy_rows_with_layout(
    entry: &TranscriptEntry,
    theme: &Theme,
    room: usize,
    expanded: bool,
    logical: bool,
) -> Vec<MessageRow> {
    let user = entry.kind == TranscriptKind::User;
    let mut text = display_text(&entry.text);
    if user
        && !expanded
        && let Some(preview) = folded_prompt(&text)
    {
        text = Cow::Owned(preview);
    }
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut marker = entry.marker_style(theme);
    let mut body = entry.body_style(theme);
    let user_background = if user {
        theme.color("userMessageBackground")
    } else {
        None
    };
    // The role marker provides identity without painting a full-width slab
    // behind each prompt. Preserve that stable copy/layout anchor while the
    // body stays on the same terminal surface as the reply below it.
    if user {
        marker = design::message_marker(theme, MessageRole::User);
        body = theme.style("text").unwrap_or_default();
        if let Some(background) = user_background {
            marker = marker.bg(background);
            body = body.bg(background);
        }
    }
    let room = design::conversation_width(room);
    let mut rows = MessageRows::new(
        room,
        if user {
            design::USER_MARKER
        } else {
            entry.kind.marker()
        },
        marker,
    );
    rows.logical = logical;
    if user {
        // A quiet rail distinguishes submitted input from the answer without
        // full-width bubbles. Continuations share its two-cell copy gutter.
        rows.indent = rows.marker.to_owned();
        rows.fill_background = user_background;
        rows.marker_style = user_background.map_or_else(
            || design::interactive_text(theme),
            |background| design::interactive_text(theme).bg(background),
        );
    }
    for line in text.split('\n') {
        rows.push(
            vec![Span::styled(line.to_owned(), body)],
            None,
            Wrap::text(line),
        );
    }
    rows.lines
}

pub(in crate::tty) fn assistant_rows(text: &str, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    into_lines(assistant_themed_rows(text, width, theme))
}

/// Render Markdown to styled logical rows without consulting terminal size.
pub(in crate::tty) fn session_canonical_assistant(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    // Markdown's intrinsic table widths and language labels use usize, while
    // rules have their own 32-column cap. An unconstrained room selects the
    // table's ideal widths; it does not pad rows to this room. Actual wrapping
    // is disabled separately, so soft breaks never become journal hard lines.
    into_lines(assistant_tail_rows_with_layout(
        &display_text(text),
        usize::MAX,
        theme,
        Lead::default(),
        true,
    ))
}

pub(in crate::tty) fn assistant_themed_rows(
    text: &str,
    width: u16,
    theme: &Theme,
) -> Vec<MessageRow> {
    assistant_tail_rows(&display_text(text), width, theme, Lead::default())
}

pub(in crate::tty) fn assistant_tail_rows(
    text: &str,
    width: u16,
    theme: &Theme,
    lead: Lead,
) -> Vec<MessageRow> {
    assistant_tail_rows_with_layout(text, usize::from(width.max(1)), theme, lead, false)
}

fn assistant_tail_rows_with_layout(
    text: &str,
    room: usize,
    theme: &Theme,
    lead: Lead,
    logical: bool,
) -> Vec<MessageRow> {
    let room = design::conversation_width(room);
    let (marker, marker_style) = (
        design::ASSISTANT_MARKER,
        design::message_marker(theme, MessageRole::Assistant),
    );
    // Only a labelled opener has already painted a row. An unlabelled or
    // unknown fence consumed no row, so its first retained body row still
    // owns the message marker.
    let mut rows = if lead.fence.is_some_and(|fence| !fence.lang.is_empty()) {
        MessageRows::continued(room, marker, marker_style)
    } else {
        MessageRows::new(room, marker, marker_style)
    };
    rows.logical = logical;
    let text = match lead {
        Lead {
            first: None,
            fence: None,
        } => text,
        Lead {
            first: Some(FirstLine::Plain),
            fence: None,
        } if !markdown::message_has_syntax(text) => text.strip_prefix('\n').unwrap_or(text),
        _ => {
            let parsed = markdown::message_tail_rows(text, rows.body_room, theme, lead);
            return decorate_markdown_rows(rows, parsed, Style::default(), theme);
        }
    };
    if text.trim().is_empty() {
        return Vec::new();
    }
    let Some(start) = first_markdown_block(text) else {
        for line in text.split('\n') {
            rows.push_plain_assistant(line);
        }
        return rows.lines;
    };
    let (plain, markup) = text.split_at(start);
    for line in plain.split_terminator('\n') {
        rows.push_plain_assistant(line);
    }
    let parsed = markdown::message_rows(markup, rows.body_room, theme);
    decorate_markdown_rows(rows, parsed, Style::default(), theme)
}

/// Later markup cannot rewrite earlier literal rows. Only an underline or table delimiter
/// can promote the immediately preceding line to a Markdown block.
fn first_markdown_block(text: &str) -> Option<usize> {
    let mut previous: Option<(usize, &str)> = None;
    let mut offset = 0;
    for part in text.split_inclusive('\n') {
        let line = part.strip_suffix('\n').unwrap_or(part);
        if markdown::message_has_syntax(line) {
            let rule = line.trim();
            let start = previous
                .filter(|(_, prev)| {
                    !prev.trim().is_empty()
                        && (rule.bytes().all(|b| b == b'=')
                            || (rule.len() >= 2 && rule.bytes().all(|b| b == b'-'))
                            || (rule.contains(['|', ':'])
                                && markdown::parse_table(&[prev, line], 0).is_some()))
                })
                .map_or(offset, |(start, _)| start);
            return Some(start);
        }
        previous = Some((offset, line));
        offset += part.len();
    }
    None
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(in crate::tty) fn markdown_message_rows(
    text: &str,
    room: usize,
    marker: &str,
    marker_style: Style,
    base: Style,
) -> Vec<Line<'static>> {
    into_lines(markdown_copy_rows(
        text,
        room,
        marker,
        marker_style,
        base,
        &Theme::from_name("dark"),
    ))
}

pub(in crate::tty) fn markdown_copy_rows(
    text: &str,
    room: usize,
    marker: &str,
    marker_style: Style,
    base: Style,
    theme: &Theme,
) -> Vec<MessageRow> {
    markdown_display_rows(&display_text(text), room, marker, marker_style, base, theme)
}

fn markdown_display_rows(
    text: &str,
    room: usize,
    marker: &str,
    marker_style: Style,
    base: Style,
    theme: &Theme,
) -> Vec<MessageRow> {
    let rows = MessageRows::new(room, marker, marker_style);
    let parsed = markdown::message_rows(text, rows.body_room, theme);
    decorate_markdown_rows(rows, parsed, base, theme)
}

fn decorate_markdown_rows(
    mut rows: MessageRows<'_>,
    parsed: Vec<markdown::StyledRow>,
    base: Style,
    theme: &Theme,
) -> Vec<MessageRow> {
    for row in parsed {
        let is_code = matches!(row.block, markdown::Block::Code);
        let wrap = if is_code { Wrap::Literal } else { Wrap::Prose };
        let block_style = match row.block {
            markdown::Block::Heading(depth) => {
                let mut style = base.patch(
                    design::primary_text(theme).add_modifier(ratatui::style::Modifier::BOLD),
                );
                style.fg = theme.color(match depth {
                    1 => "success",
                    2 => "suggestion",
                    3 => "permission",
                    _ => "text",
                });
                style
            }
            markdown::Block::Code => theme
                .color("bashMessageBackgroundColor")
                .map_or(base, |bg| base.bg(bg)),
            _ => base,
        };
        let heading = matches!(row.block, markdown::Block::Heading(_));
        let prefix = match row.block {
            markdown::Block::Code => Some((
                Prefix::Code,
                Span::styled("│ ", design::secondary_text(theme)),
            )),
            markdown::Block::Item(Some(prefix)) => Some((
                Prefix::Item,
                Span::styled(
                    prefix,
                    base.patch(theme.style("suggestion").unwrap_or_default()),
                ),
            )),
            markdown::Block::Quote { bar: true } => Some((
                Prefix::Quote,
                Span::styled(
                    format!("{} ", markdown::QUOTE_BAR),
                    base.patch(theme.style("subtle").unwrap_or_default()),
                ),
            )),
            _ => None,
        };
        let body = row
            .spans
            .into_iter()
            .map(|mut span| {
                if heading {
                    // Hierarchy comes from weight and breathing room, not an
                    // orange/italic/underlined heading on every section.
                    span.style = span.style.remove_modifier(
                        ratatui::style::Modifier::ITALIC | ratatui::style::Modifier::UNDERLINED,
                    );
                    span.style.fg = block_style.fg;
                }
                if wrap != Wrap::Literal && span.style.fg == markdown::codespan_style().fg {
                    span.style.fg = theme.color("permission");
                }
                span.style = block_style.patch(span.style);
                span
            })
            .collect();
        let first_row = rows.lines.len();
        rows.push(body, prefix, wrap);
        // Record the code surface without adding trailing text cells. Both
        // terminal painters use it, while copying still sees only source.
        if let Some(background) = block_style.bg {
            for row in &mut rows.lines[first_row..] {
                row.line.style = row.line.style.bg(background);
            }
        }
    }
    rows.lines
}
