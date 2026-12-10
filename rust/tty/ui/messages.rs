use ratatui::{
    style::Style,
    text::{Line, Span},
};

use std::borrow::Cow;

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
}

struct MessageRows<'a> {
    marker: &'a str,
    marker_style: Style,
    indent: String,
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
                    && kind != Prefix::Gutter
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
                if first_row {
                    self.marker_style
                } else {
                    Style::default()
                },
            ));
            let mut skip = self.indent.len(); // One ASCII space per marker column.
            if let Some((kind, span)) = &prefix {
                let first = before == RowBreak::Hard;
                if !first || *kind == Prefix::Gutter {
                    skip += hanging;
                }
                row.push(if first || *kind == Prefix::Quote {
                    span.clone()
                } else {
                    Span::raw(" ".repeat(hanging))
                });
            }
            row.extend(part.spans);
            self.lines.push(MessageRow {
                line: Line::from(row),
                copy: CopyLayout {
                    prefix: skip,
                    before,
                },
            });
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
    // The role marker provides identity without painting a full-width slab
    // behind each prompt. Preserve that stable copy/layout anchor while the
    // body stays on the same terminal surface as the reply below it.
    if user {
        marker = design::message_marker(theme, MessageRole::User);
        body = theme.style("text").unwrap_or_default();
    }
    let mut rows = MessageRows::new(room, entry.kind.marker(), marker);
    rows.logical = logical;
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
    let mut rows = into_lines(assistant_tail_rows_with_layout(
        &display_text(text),
        usize::MAX,
        theme,
        Lead::default(),
        true,
    ));
    // The user's accent identifies each turn. Assistant paragraphs need only
    // a quiet start mark; repeating the large orange bullet over-emphasized
    // every tool-separated segment in an otherwise open conversation.
    for row in &mut rows {
        if let Some(marker) = row.spans.first_mut()
            && marker.content == TranscriptKind::Assistant.marker()
        {
            marker.content = "· ".into();
            marker.style = theme.style("inactive").unwrap_or_default();
        }
    }
    rows
}

#[cfg(test)]
fn assistant_copy_rows(text: &str, width: u16) -> Vec<MessageRow> {
    assistant_themed_rows(text, width, &Theme::from_name("dark"))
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
    let (marker, marker_style) = (
        TranscriptKind::Assistant.marker(),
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
            markdown::Block::Heading(_) => base.patch(theme.style("claude").unwrap_or_default()),
            markdown::Block::Code => theme
                .color("bashMessageBackgroundColor")
                .map_or(base, |bg| base.bg(bg)),
            _ => base,
        };
        let prefix = match row.block {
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
                if wrap != Wrap::Literal && span.style.fg == markdown::codespan_style().fg {
                    span.style.fg = theme.color("permission");
                }
                span.style = block_style.patch(span.style);
                span
            })
            .collect();
        let first_row = rows.lines.len();
        rows.push(body, prefix, wrap);
        // The span background above only covers the glyphs, which leaves a ragged edge on
        // short code lines. `Line::style` is what the transcript painter fills across the
        // whole row (`ui::render_transcript`), so the code surface becomes a real band
        // without padding the text and without touching the copy buffer.
        if let Some(background) = block_style.bg {
            for row in &mut rows.lines[first_row..] {
                row.line.style = row.line.style.bg(background);
            }
        }
    }
    rows.lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tty::{HistoryStore, InteractiveState, Screen, selection, strip_ansi_sequences, ui};
    use ratatui::style::Modifier;

    #[test]
    fn session_canonical_prompt_preserves_unicode_and_unfolded_source_lines() {
        let theme = Theme::from_name("dark");
        let source = "中文 e\u{301} 👩‍💻\n下一行 😀\n三\n四\n五\n六\n七\n八\n九\n十\n十一\n十二";
        let entry = TranscriptEntry::user(source);
        let rows = session_canonical_prompt(&entry, &theme);
        let expected: Vec<_> = source
            .split('\n')
            .enumerate()
            .map(|(index, line)| format!("{}{line}", if index == 0 { "❯ " } else { "  " }))
            .collect();
        assert_eq!(
            rows.iter().map(Line::to_string).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(rows, into_lines(plain_copy_rows(&entry, &theme, 200, true)));
        // The ordinary width-one rendering cannot hold a wide grapheme. It
        // must never be used as the journal's source for a later wider frame.
        assert_ne!(rows, plain_rows(&entry, &theme, 1));
        assert!(rows.iter().all(|row| row.style.bg.is_none()));
    }

    #[test]
    fn session_canonical_assistant_retains_markdown_text_and_styles() {
        let theme = Theme::from_name("dark");
        let source = "# 标题\n\n- **中文 👩‍💻** and `inline`\n\n> 引用 e\u{301} 😀\n\n```rust\nlet 中文 = \"😀\";\n```";
        let rows = session_canonical_assistant(source, &theme);
        let expected = assistant_rows(source, 120, &theme);
        assert_eq!(rows[0].spans[0].content, "· ");
        assert_eq!(rows[0].spans[0].style, theme.style("inactive").unwrap_or_default());
        assert_eq!(rows[0].spans[1..], expected[0].spans[1..]);
        assert_eq!(rows[1..], expected[1..]);
        let text = rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for expected in ["中文 👩‍💻", "引用 e\u{301} 😀", "let 中文 = \"😀\";"] {
            assert!(text.contains(expected), "{text:?}");
        }
        assert!(rows.iter().flat_map(|row| &row.spans).any(|span| {
            span.content.contains("中文") && span.style.add_modifier.contains(Modifier::BOLD)
        }));
        assert_ne!(rows, assistant_rows(source, 1, &theme));
    }

    #[test]
    fn session_canonical_entries_keep_paragraphs_beyond_u16_width() {
        let theme = Theme::from_name("dark");
        let source = format!("{} 中文 e\u{301} 👩‍💻", "long ".repeat(14_000));
        for (rows, marker) in [
            (
                session_canonical_prompt(&TranscriptEntry::user(&source), &theme),
                "❯ ",
            ),
            (session_canonical_assistant(&source, &theme), "· "),
        ] {
            assert_eq!(
                rows.len(),
                1,
                "a viewport wrap became a permanent source line"
            );
            assert_eq!(rows[0].to_string(), format!("{marker}{source}"));
            assert!(rows[0].width() > usize::from(u16::MAX));
        }
        let marked = format!("**{source}**");
        let rows = session_canonical_assistant(&marked, &theme);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].to_string(), format!("· {source}"));
        assert!(rows[0].spans.iter().any(|span| {
            span.content.contains("👩‍💻") && span.style.add_modifier.contains(Modifier::BOLD)
        }));
    }

    #[test]
    fn session_canonical_table_uses_intrinsic_columns_without_viewport_padding() {
        let theme = Theme::from_name("dark");
        let source = "| 名称 | 内容 |\n| --- | --- |\n| 中文 | 👩‍💻 e\u{301} |";
        let rows = session_canonical_assistant(source, &theme);
        let expected = assistant_rows(source, 120, &theme);
        assert_eq!(rows[0].spans[0].content, "· ");
        assert_eq!(rows[0].spans[1..], expected[0].spans[1..]);
        assert_eq!(rows[1..], expected[1..]);
        assert!(rows.iter().all(|row| row.width() < 80));
        assert!(
            rows.iter()
                .any(|row| row.to_string().contains("👩‍💻 e\u{301}"))
        );
    }

    pub(super) fn state() -> InteractiveState {
        let mut state =
            InteractiveState::with_history(HistoryStore::in_memory("message rows", None), (80, 24));
        state.screen = Screen::Transcript;
        state
    }

    const RUST_FENCE: markdown::stream_fence::Fence = markdown::stream_fence::Fence {
        marker: b'`',
        len: 4,
        lang: "rust",
    };

    #[test]
    fn stream_tail_neutral_keeps_normal_rows_and_plain_fast_path() {
        let theme = Theme::from_name("dark");
        for text in [
            "",
            "\n",
            "\n  one   two  \n\nthree\n",
            "**hi**\n\n> quote\n",
        ] {
            let expected = assistant_themed_rows(text, 8, &theme);
            let calls = markdown::PARSER_CALLS.with(|c| c.get());
            assert_eq!(
                ui::assistant_tail_rows(text, 8, &theme, Lead::default()),
                expected
            );
            if !markdown::message_has_syntax(text) {
                assert_eq!(markdown::PARSER_CALLS.with(|c| c.get()), calls);
            }
        }
    }

    #[test]
    fn inherited_fence_tail_keeps_its_gutter_after_a_blank_line() {
        let theme = Theme::from_name("dark");
        let lead = Lead {
            first: None,
            fence: Some(RUST_FENCE),
        };
        let rows = ui::assistant_tail_rows("\n    let n = 2;\n````\n**after**", 40, &theme, lead);
        // The opener's label row is above the retained window, so the blank
        // code row and the body must continue under the gutter instead of
        // redrawing the answer marker in the middle of a fenced block.
        assert_eq!(rows[0].line.to_string(), "  ");
        assert_eq!(rows[1].line.to_string(), "      let n = 2;");
        assert!(
            rows.iter()
                .all(|row| !row.line.to_string().starts_with('●')),
            "{:?}",
            rows.iter()
                .map(|row| row.line.to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(rows.last().unwrap().line.to_string(), "  after");
    }

    #[test]
    fn stream_tail_matches_the_full_fence_styles_wrapping_and_following_blocks() {
        let tail = concat!(
            "    let s = \"**甲👩‍💻**\"; // note\n",
            "```\n~~~~\n    ````\n```` text\n**still code**\n\n",
            "  `````  \n| field | value |\n|---|---|\n| wide | 中 |\n\n**after**\n"
        );
        let complete = format!(" ````RuSt extra\n{tail}");
        let lead = Lead {
            first: None,
            fence: Some(RUST_FENCE),
        };
        for name in ["dark", "light", "dark-ansi"] {
            let theme = Theme::from_name(name);
            for width in [1, 3, 8, 27, 80] {
                let rows = ui::assistant_tail_rows(tail, width, &theme, lead);
                // The full render prefixes its named fence opener with a
                // `┌─ RuSt` label row (`2bfa380`); the mid-fence tail has no
                // opener to label. Compare everything after that row.
                let full = assistant_themed_rows(&complete, width, &theme);
                let label = full[0].line.to_string();
                // A one-column frame can only show the truncation ellipsis;
                // wider frames keep the label glyph and stay one row.
                if width >= 2 {
                    assert!(label.contains('┌'), "{name}: {label}");
                } else {
                    assert_eq!(label, "…", "{name}");
                }
                if width >= 8 {
                    assert!(label.starts_with("● ┌─"), "{name}: {label}");
                }
                assert_eq!(rows, full[1..], "{name}, {width} columns");
                assert!(rows.iter().all(|r| r.line.width() <= usize::from(width)));
                if width != 80 {
                    continue;
                }
                assert_eq!(
                    rows[0].line.to_string(),
                    "      let s = \"**甲👩‍💻**\"; // note"
                );
                for (token, role) in [
                    ("let", "syntaxKeyword"),
                    ("\"**甲👩‍💻**\"", "syntaxString"),
                    ("// note", "subtle"),
                ] {
                    let span = rows[0]
                        .line
                        .spans
                        .iter()
                        .find(|s| s.content == token)
                        .unwrap();
                    assert_eq!(span.style.fg, theme.color(role));
                    assert_eq!(span.style.bg, theme.color("bashMessageBackgroundColor"));
                }
                let literal = &rows[5].line.spans[1];
                assert_eq!(literal.content, "**still code**");
                assert!(!literal.style.add_modifier.contains(Modifier::BOLD));
                let after = &rows.last().unwrap().line.spans[1];
                assert_eq!(after.content, "after");
                assert!(after.style.add_modifier.contains(Modifier::BOLD));
                assert_eq!(after.style.bg, None);
            }
        }
    }

    #[test]
    fn code_rows_paint_the_surface_across_the_whole_row() {
        // The span background only covers the glyphs, leaving a ragged edge on
        // short code lines. The row-level style is what `render_transcript`
        // fills across the full frame width, so every code row must carry it
        // (and prose/label rows must not).
        let theme = Theme::from_name("dark");
        let surface = theme
            .color("bashMessageBackgroundColor")
            .expect("the dark palette ships a code surface");
        let rows = assistant_themed_rows("```rust\nok\n```", 40, &theme);
        let code = rows
            .iter()
            .find(|row| row.line.to_string().trim() == "ok")
            .expect("the code row is painted");
        assert_eq!(code.line.style.bg, Some(surface));
        assert!(
            rows.iter()
                .filter(|row| row.line.to_string().trim() != "ok")
                .all(|row| row.line.style.bg != Some(surface)),
            "only code rows own the code surface: {:?}",
            rows.iter()
                .map(|row| row.line.to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn stream_tail_losing_the_opener_at_the_byte_limit_keeps_the_live_page() {
        let mut source = format!(
            "````rs\n{}",
            "    let x = \"**甲**\"; // note\n".repeat(500)
        );
        source.push_str("```\n    let s = \"**still literal**\";\n````\n**after**");
        let start = source.ceil_char_boundary(source.len() - crate::tty::STREAM_BAND_MAX_BYTES);
        let (dropped, tail) = source.split_at(start);
        let mut prefix = markdown::stream_fence::FencePrefix::default();
        dropped.chars().for_each(|c| prefix.scan_char(c));
        let lead = prefix.lead(tail);
        assert!(lead.fence.is_some());
        for width in [9, 48] {
            let theme = Theme::from_name("dark");
            let live = ui::assistant_tail_rows(tail, width, &theme, lead);
            let full = assistant_themed_rows(&source, width, &theme);
            assert_eq!(&live[live.len() - 8..], &full[full.len() - 8..]);
        }
    }

    #[test]
    fn stream_tail_partial_lines_do_not_become_block_delimiters() {
        let theme = Theme::from_name("light");
        let tail = "````\n    let n = 2;\n````\n**after**";
        let lead = Lead {
            first: Some(FirstLine::Code(RUST_FENCE)),
            fence: Some(RUST_FENCE),
        };
        let rows = ui::assistant_tail_rows(tail, 40, &theme, lead);
        let full = assistant_themed_rows(&format!("````rust\nliteral before {tail}"), 40, &theme);
        // The full render opens with the fence's `┌─ rust` label row
        // (`2bfa380`); a tail that starts mid-fence has no opener to label, so
        // its first row is the literal fence line. Skip each side's own opener
        // and the rest must agree.
        assert_eq!(full[0].line.to_string(), "● ┌─ rust");
        // `rows[0]` is only the retained suffix of the first source line;
        // `full[1]` still carries the dropped `literal before ` prefix.
        // Compare from the next intact line onward.
        assert_eq!(&rows[1..], &full[2..]);
        assert_eq!(rows[0].line.spans[1].content, "````");
        assert_eq!(
            rows[0].line.spans[1].style.bg,
            theme.color("bashMessageBackgroundColor")
        );
        for (lang, opening) in [("py", "~~~PY"), ("", "~~~unknown")] {
            let fence = markdown::stream_fence::Fence {
                marker: b'~',
                len: 3,
                lang,
            };
            let lead = Lead {
                first: Some(FirstLine::Code(fence)),
                fence: Some(fence),
            };
            let tail = "    return \"**中**\" # note\n~~~\n**after**";
            let rows = ui::assistant_tail_rows(tail, 40, &theme, lead);
            let full = assistant_themed_rows(&format!("{opening}\n{tail}"), 40, &theme);
            // A named fence opening renders its `┌─ {lang}` label row first
            // (`2bfa380`); the mid-fence tail has no opener to label, so the
            // label row is the only difference.
            if lang.is_empty() {
                assert_eq!(rows, full);
            } else {
                assert_eq!(full[0].line.to_string(), format!("● ┌─ {lang}"));
                assert_eq!(rows, full[1..]);
            }
            assert!(
                rows[0]
                    .line
                    .spans
                    .iter()
                    .skip(1)
                    .all(|s| s.style.bg == theme.color("bashMessageBackgroundColor"))
            );
            assert_eq!(
                rows[0]
                    .line
                    .spans
                    .iter()
                    .any(|s| s.style.fg == theme.color("syntaxKeyword")),
                lang == "py"
            );
        }
        let plain = Lead {
            first: Some(FirstLine::Plain),
            fence: None,
        };
        let rows = ui::assistant_tail_rows("```rs\n**after**", 40, &theme, plain);
        assert_eq!(rows[0].line.to_string(), "● ```rs");
        assert!(
            rows[1].line.spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(
            ui::assistant_tail_rows("\nword\n", 40, &theme, plain),
            assistant_themed_rows("word\n", 40, &theme)
        );
    }

    #[test]
    fn stream_tail_handles_delimiter_fragments_and_incremental_end_of_input() {
        let theme = Theme::from_name("dark-ansi");
        let inherited = Lead {
            first: None,
            fence: Some(RUST_FENCE),
        };
        let opener = "````rust\n";
        for tail in [
            "",
            "\n",
            " \n",
            "let",
            "let a\n",
            "let a\n`",
            "let a\n```",
            "let a\n````",
            "let a\n```` ",
            "let a\n```` x",
            "let a\n````\n",
            "let a\n````\n\n",
            "let a\n````\n\n**ok**",
        ] {
            // The full render labels its named fence opener (`┌─ rust`,
            // `2bfa380`); the inherited-fence tail has no opener row to label,
            // so compare everything after it.
            let full = assistant_themed_rows(&format!("{opener}{tail}"), 30, &theme);
            assert_eq!(full[0].line.to_string(), "● ┌─ rust", "{tail:?}");
            assert_eq!(
                ui::assistant_tail_rows(tail, 30, &theme, inherited),
                full[1..],
                "{tail:?}"
            );
        }
        for first in [FirstLine::Code(RUST_FENCE), FirstLine::Delimiter] {
            let lead = Lead {
                first: Some(first),
                fence: Some(RUST_FENCE),
            };
            assert!(ui::assistant_tail_rows("", 30, &theme, lead).is_empty());
            assert_eq!(
                ui::assistant_tail_rows("\nlet n = 3;", 30, &theme, lead),
                assistant_themed_rows("````rust\nlet n = 3;", 30, &theme)[1..]
            );
        }
        let opening = Lead {
            first: Some(FirstLine::Delimiter),
            fence: Some(RUST_FENCE),
        };
        assert_eq!(
            ui::assistant_tail_rows("st\nlet x = 1;", 30, &theme, opening),
            assistant_themed_rows("````rust\nlet x = 1;", 30, &theme)[1..]
        );
        let closing = Lead {
            first: Some(FirstLine::Delimiter),
            fence: None,
        };
        for tail in ["", "`", "`   ", "`   \n", "`   \n\n"] {
            assert!(
                ui::assistant_tail_rows(tail, 30, &theme, closing).is_empty(),
                "{tail:?}"
            );
        }
        assert_eq!(
            ui::assistant_tail_rows("`\n**new**", 30, &theme, closing),
            assistant_themed_rows("**new**", 30, &theme)
        );
    }

    #[test]
    fn themed_blocks_keep_text_and_structure() {
        for name in ["light", "dark", "dark-ansi"] {
            let theme = Theme::from_name(name);
            let rows = assistant_rows(
                "```rust\nlet s = \"甲\"; // ✓\n```\n---\nNext\n- one\n\n- two",
                20,
                &theme,
            );
            assert_eq!(
                rows.iter().map(Line::to_string).collect::<Vec<_>>(),
                [
                    // A fenced block with a language opens with its label row
                    // (`2bfa380`, the chat path's `┌─ {lang}`) before the code.
                    "● ┌─ rust",
                    "  let s = \"甲\"; // ✓",
                    "  ──────────────────",
                    "  Next",
                    "  - one",
                    "  ",
                    "  - two"
                ]
            );
            for (text, key) in [
                ("let", "permission"),
                ("\"甲\"", "success"),
                ("// ✓", "subtle"),
            ] {
                // Row 0 is the fence's language label; the code itself is row 1.
                let token = rows[1].spans.iter().find(|s| s.content == text).unwrap();
                assert_eq!(token.style.fg, theme.color(key));
            }
        }
    }

    #[test]
    fn transcript_keeps_user_markup_literal_and_colours_only_the_prompt() {
        let mut state = state();
        let prompt = "**问题**\r\n\tif ok:\n\n    返回";
        state.push_transcript(TranscriptEntry::user(prompt));
        state.push_transcript(TranscriptEntry::assistant("**回答**"));
        for width in [12, 80] {
            let rows = ui::transcript_rows_tagged(&state, width, false);
            assert_eq!(
                rows.iter()
                    .map(|row| row.line.to_string())
                    .collect::<Vec<_>>(),
                ["❯ **问题**", "      if ok:", "  ", "      返回", "● 回答"]
            );
            assert!(rows[..4].iter().all(|row| !row.linkable));
            assert!(rows[4].linkable);
            let user = &rows[0].line.spans;
            let assistant = &rows[4].line.spans;
            assert_eq!(user[0].style.fg, state.theme.color("suggestion"));
            assert_eq!(user[1].style.fg, state.theme.color("text"));
            assert_eq!(user[1].style.bg, None);
            assert!(!user[1].style.add_modifier.contains(Modifier::BOLD));
            assert!(assistant[1].style.add_modifier.contains(Modifier::BOLD));
            assert_eq!(assistant[1].style.bg, None);
            let painted =
                ui::plain_rows(&ui::render(&state, width, std::time::Instant::now()).buffer);
            selection::start_selection(&mut state.selection, 0, 1);
            selection::update_selection(&mut state.selection, i32::from(width) - 1, 1);
            assert_eq!(state.selected_text(&painted).as_deref(), Some("**问题**"));
            assert_eq!(state.transcript[0].text, prompt);
        }
    }

    #[test]
    fn styled_graphemes_survive_narrow_rows_and_match_the_painted_cells() {
        let mut state = state();
        let body = "甲👩‍💻e\u{301}乙";
        state.push_transcript(TranscriptEntry::user(body));
        state.push_transcript(TranscriptEntry::assistant(format!("**{body}**")));
        for width in [1, 2, 3, 4, 5, 8, 20] {
            let rows = ui::transcript_rows_tagged(&state, width, false);
            let frame = ui::render(&state, width, std::time::Instant::now());
            let painted = ui::plain_rows(&frame.buffer);
            for (index, row) in rows.iter().enumerate() {
                assert!(
                    row.line.width() <= usize::from(width),
                    "width {width}: {row:?}"
                );
                assert_eq!(painted[index + 1], row.line.to_string().trim_end());
            }
            for assistant in [false, true] {
                let spans = rows
                    .iter()
                    .filter(|row| row.linkable == assistant)
                    .flat_map(|row| row.line.spans.iter().skip(1));
                let mut visible = String::new();
                for span in spans {
                    assert!(span.styled_graphemes(Style::default()).all(|glyph| {
                        matches!(glyph.symbol, "甲" | "👩‍💻" | "e\u{301}" | "乙" | "…")
                    }));
                    visible.push_str(&span.content);
                }
                let expected = if width == 1 {
                    "……e\u{301}…"
                } else {
                    body
                };
                assert_eq!(visible, expected, "width {width}, assistant {assistant}");
            }
        }
    }

    fn assert_layout(rows: Vec<MessageRow>, expected: &[(&str, usize, RowBreak)]) {
        assert_eq!(rows.len(), expected.len(), "{rows:?}");
        for (row, &(text, prefix, before)) in rows.iter().zip(expected) {
            assert_eq!(row.line.to_string(), text);
            assert_eq!(row.copy, CopyLayout { prefix, before }, "{text:?}");
        }
    }

    #[test]
    fn copy_rows_record_only_spaces_consumed_at_each_wrap() {
        use RowBreak::{Hard, Soft};

        for (source, boundary) in [
            ("abcdef", Soft(0)),
            ("abc def", Soft(1)),
            ("abc\ndef", Hard),
        ] {
            assert_layout(
                assistant_copy_rows(source, 5),
                &[("● abc", 2, Hard), ("  def", 2, boundary)],
            );
        }
        let entry = TranscriptEntry::user("abc   def");
        assert_layout(
            plain_copy_rows(&entry, &Theme::from_name("dark"), 5, false),
            &[("❯ abc", 2, Hard), ("  def", 2, Soft(3))],
        );
        assert_layout(
            assistant_copy_rows(&entry.text, 5),
            &[("● abc", 2, Hard), ("  def", 2, Soft(3))],
        );
    }

    #[test]
    fn markdown_copy_rows_keep_rendered_markers_code_indent_and_whole_graphemes() {
        use RowBreak::{Hard, Soft};

        assert_layout(
            assistant_copy_rows("- **👩**\u{200d}💻**e**\u{301} abc", 7),
            &[("● - 👩‍💻e\u{301}", 2, Hard), ("    abc", 4, Soft(1))],
        );
        assert_layout(
            assistant_copy_rows("> 中文", 6),
            &[("● ▎ 中", 2, Hard), ("  ▎ 文", 4, Soft(0))],
        );
        assert_layout(
            assistant_copy_rows("```\n  甲\n\n    x\n```", 6),
            &[
                ("●   甲", 2, Hard),
                ("  ", 2, Hard),
                ("      ", 2, Hard),
                ("  x", 2, Soft(0)),
            ],
        );
    }

    #[test]
    fn copying_identical_visual_rows_preserves_three_distinct_line_boundaries() {
        let sources = ["abcdef", "abc def", "abc\ndef"];
        let copied = sources.map(|text| {
            let mut state = state();
            state.resize(5, 8);
            state.push_transcript(TranscriptEntry::assistant(text));
            let frame = ui::render(&state, 5, std::time::Instant::now());
            let painted = ui::plain_rows(&frame.buffer);
            assert_eq!(&painted[1..3], ["● abc", "  def"]);
            selection::start_selection(&mut state.selection, 2, 1);
            selection::update_selection(&mut state.selection, 4, 2);
            selection::finish_selection(&mut state.selection);
            assert!(state.copy_selection(&painted));
            state
                .take_clipboard_text()
                .expect("transfer from the selected frame")
        });
        assert_eq!(copied, sources);
    }

    #[test]
    fn copy_selection_keeps_user_markup_blank_lines_and_indentation() {
        let mut state = state();
        let prompt = "`a`\n\n  #\n>中";
        state.push_transcript(TranscriptEntry::user(prompt));
        let expected_rows = ["❯ `a`", "  ", "    #", "  >中"];
        assert_eq!(
            ui::transcript_rows(&state, 80)
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>(),
            expected_rows
        );
        for (width, start, end, expected) in [
            (3, (0, 1), (2, 7), prompt),
            (80, (0, 1), (4, 1), "`a`"),
            (80, (2, 3), (4, 3), "  #"),
        ] {
            let frame = ui::render(&state, width, std::time::Instant::now());
            let painted = ui::plain_rows(&frame.buffer);
            selection::start_selection(&mut state.selection, start.0, start.1);
            selection::update_selection(&mut state.selection, end.0, end.1);
            selection::finish_selection(&mut state.selection);
            assert_eq!(state.selected_text(&painted).as_deref(), Some(expected));
            assert!(state.copy_selection(&painted));
            assert_eq!(state.take_clipboard_text().as_deref(), Some(expected));
            assert_eq!(state.transcript[0].text, prompt);
        }
    }

    #[test]
    fn assistant_quote_list_and_fence_paint_their_own_text_styles() {
        let mut state = state();
        for message in [
            "> **甲乙丙丁**",
            "- **甲乙丙丁**",
            "```\n  *x*\n\n    中\n```",
        ] {
            state.push_transcript(TranscriptEntry::assistant(message));
        }
        let frame = ui::render(&state, 8, std::time::Instant::now());
        let painted = ui::plain_rows(&frame.buffer);
        assert_eq!(
            &painted[1..8],
            [
                "● ▎ 甲乙",
                "  ▎ 丙丁",
                "● - 甲乙",
                "    丙丁",
                "●   *x*",
                "",
                "      中"
            ]
        );
        let emphasis = Modifier::BOLD | Modifier::ITALIC;
        for (x, y, expected) in [
            (4, 1, emphasis),
            (4, 2, emphasis),
            (4, 3, Modifier::BOLD),
            (4, 4, Modifier::BOLD),
            (4, 5, Modifier::empty()),
            (6, 7, Modifier::empty()),
        ] {
            assert_eq!(frame.buffer[(x, y)].modifier & emphasis, expected);
        }
    }

    #[test]
    fn submitted_prompt_matches_transcript_width_literal_text_and_theme() {
        let mut state = state();
        let text = "**甲乙**\r\n\t`x`\x1b[2J";
        state.theme = Theme::from_name("dark");
        state.push_transcript(TranscriptEntry::user(text));
        for width in [1, 3, 10, 42] {
            let detail = ui::transcript_rows(&state, width);
            let expected: String = detail.iter().map(|line| format!("{line}\r\n")).collect();
            assert!(detail.iter().all(|line| line.width() <= usize::from(width)));
            if width == 42 {
                assert_eq!(expected, "❯ **甲乙**\r\n      `x`\r\n");
            } else if width < 3 {
                assert!(!expected.contains('❯'));
            } else if width == 3 {
                assert!(expected.starts_with("❯**"));
            }
            for level in 0..=3 {
                let mut out = Vec::new();
                crate::tty::write_submitted_prompt(text, width, &state.theme, level, &mut out)
                    .unwrap();
                let out = String::from_utf8(out).unwrap();
                assert_eq!(
                    strip_ansi_sequences(&out),
                    expected,
                    "width {width}, level {level}"
                );
                assert!(!out.contains("\x1b[2J"));
                assert!(!out.contains(";48;"), "prompts keep the terminal surface");
                if level == 0 {
                    assert_eq!(out, expected);
                } else {
                    assert!(out.contains("\x1b["));
                }
            }
        }
        assert_eq!(state.transcript[0].text, text);
    }

    #[test]
    fn wrapped_user_cells_keep_the_terminal_surface_and_the_role_accent() {
        let mut state = state();
        state.push_transcript(TranscriptEntry::user("abcdefghij\n  z"));
        state.push_transcript(TranscriptEntry::assistant("ok"));
        for name in ["dark", "light", "dark-ansi"] {
            state.theme = Theme::from_name(name);
            let frame = ui::render(&state, 8, std::time::Instant::now());
            assert_eq!(
                &ui::plain_rows(&frame.buffer)[1..5],
                ["❯ abcdef", "  ghij", "    z", "● ok"]
            );
            for (x, y) in [
                (0, 1),
                (7, 1),
                (0, 2),
                (2, 2),
                (7, 2),
                (2, 3),
                (4, 3),
                (7, 3),
            ] {
                assert_eq!(
                    frame.buffer[(x, y)].bg,
                    ratatui::style::Color::Reset,
                    "{name}: ({x}, {y})"
                );
            }
            assert_eq!(
                frame.buffer[(0, 1)].fg,
                state.theme.color("suggestion").unwrap()
            );
            assert_eq!(frame.buffer[(2, 4)].bg, ratatui::style::Color::Reset);
        }
    }

    #[test]
    fn markdown_emphasis_boundaries_preserve_complete_graphemes() {
        let mut state = state();
        state.push_transcript(TranscriptEntry::assistant("**👩**\u{200d}💻**e**\u{301}甲"));
        for width in [1, 2, 3, 4, 5, 8, 20] {
            let rows = ui::transcript_rows(&state, width);
            let frame = ui::render(&state, width, std::time::Instant::now());
            let painted = ui::plain_rows(&frame.buffer);
            for (index, line) in rows.iter().enumerate() {
                assert!(line.width() <= usize::from(width), "{width}: {line:?}");
                assert_eq!(painted[index + 1], line.to_string());
            }
            let glyphs = rows
                .iter()
                .flat_map(|line| line.spans.iter().skip(1))
                .flat_map(|span| span.styled_graphemes(Style::default()))
                .map(|glyph| {
                    (
                        glyph.symbol,
                        glyph.style.add_modifier.contains(Modifier::BOLD),
                    )
                })
                .collect::<Vec<_>>();
            let (emoji, chinese) = if width == 1 {
                ("…", "…")
            } else {
                ("👩‍💻", "甲")
            };
            assert_eq!(
                glyphs,
                [(emoji, true), ("e\u{301}", true), (chinese, false)]
            );
        }
    }

    #[test]
    fn three_columns_keep_a_stable_role_cell_and_two_body_cells() {
        for entry in [
            TranscriptEntry::user("e\u{301}"),
            TranscriptEntry::assistant("e\u{301}"),
        ] {
            let theme = Theme::from_name("dark");
            let lines = plain_rows(&entry, &theme, 3);
            assert_eq!(
                lines[0].to_string(),
                format!("{}e\u{301}", entry.kind.marker().trim())
            );
            let wide = TranscriptEntry::new(entry.kind, "中".to_owned());
            let lines = plain_rows(&wide, &theme, 3);
            assert_eq!(
                lines[0].to_string(),
                format!("{}中", entry.kind.marker().trim())
            );
        }
    }

    #[test]
    fn appending_a_markdown_block_does_not_rewrite_the_plain_prelude_or_its_copy() {
        use crate::tty::{PreviewText, write_interactive_answer_at};
        let head = "    格式  \n\n\n说明   words  ";
        let suffix = "\r\n```rs\r\n    let 名 = \"👩‍💻\";\r\n```\n- **完成**";
        let theme = Theme::from_name("dark");
        for width in [3, 8, 24, 72] {
            let mut live = PreviewText::default();
            live.push(head);
            let frozen = live.rows(width, &theme);
            for (start, ch) in suffix.char_indices() {
                let end = start + ch.len_utf8();
                live.push(&suffix[start..end]);
                let text = format!("{head}{}", &suffix[..end]);
                let current = live.rows(width, &theme);
                assert_eq!(
                    current,
                    assistant_themed_rows(&text, width, &theme),
                    "{text:?}, {width}"
                );
                assert_eq!(&current[..frozen.len()], &frozen, "{text:?}, {width}");
            }
            let mut state = state();
            state.resize(width, 100);
            let source = format!("{head}{suffix}");
            state.push_transcript(TranscriptEntry::assistant(&source));
            let rows = live.rows(width, &theme);
            let frame =
                ui::plain_rows(&ui::render(&state, width, std::time::Instant::now()).buffer);
            let mut bytes = Vec::new();
            write_interactive_answer_at(&source, width, 0, &mut bytes).unwrap();
            let committed = String::from_utf8(bytes).unwrap();
            let expected: Vec<_> = rows.iter().map(|row| row.line.to_string()).collect();
            assert_eq!(committed.lines().collect::<Vec<_>>(), expected);
            assert_eq!(
                &frame[1..=expected.len()],
                expected.iter().map(|r| r.trim_end()).collect::<Vec<_>>()
            );
            selection::start_selection(&mut state.selection, 0, 1);
            selection::update_selection(
                &mut state.selection,
                i32::from(width) - 1,
                frozen.len() as i32,
            );
            selection::finish_selection(&mut state.selection);
            assert!(state.copy_selection(&frame));
            assert_eq!(
                state.take_clipboard_text().as_deref(),
                Some(head),
                "{width}"
            );
        }
    }

    #[test]
    fn delimiters_can_promote_only_the_immediately_preceding_line() {
        let theme = Theme::from_name("dark");
        for (suffix, marker) in [
            ("新标题\n===", "新标题"),
            ("新标题\n---", "新标题"),
            ("列\n:---:\n值", "列"),
        ] {
            let text = format!("  引言  \n\n{suffix}");
            let rows = assistant_themed_rows(&text, 32, &theme);
            assert_eq!(rows[0].line.to_string(), "●   引言  ");
            assert_eq!(rows[1].line.to_string(), "  ");
            assert!(
                rows[2..]
                    .iter()
                    .flat_map(|r| &r.line.spans)
                    .any(|s| s.content.contains(marker)
                        && s.style.add_modifier.contains(Modifier::BOLD)),
                "{text:?}"
            );
        }
    }

    #[test]
    fn cjk_stops_and_open_quotes_stay_with_text_without_entering_the_clipboard_as_breaks() {
        for (source, expected) in [
            ("甲乙，丙", ["● 甲", "  乙，", "  丙"]),
            ("甲「乙」丁", ["● 甲", "  「乙", "  」丁"]),
            ("甲「乙丁", ["● 甲", "  「乙", "  丁"]),
        ] {
            let mut state = state();
            state.resize(6, 20);
            state.push_transcript(TranscriptEntry::assistant(format!("**{source}**")));
            let frame = ui::plain_rows(&ui::render(&state, 6, std::time::Instant::now()).buffer);
            assert_eq!(&frame[1..4], expected);
            selection::start_selection(&mut state.selection, 3, 1);
            selection::update_selection(&mut state.selection, 5, 3);
            selection::finish_selection(&mut state.selection);
            assert!(state.copy_selection(&frame));
            assert_eq!(state.take_clipboard_text().as_deref(), Some(source));
        }
    }

    #[test]
    fn wrapped_code_and_list_rows_preserve_indentation_and_block_boundaries() {
        let rows = markdown_message_rows(
            "````md\n    甲👩‍💻\n```\n**字**\n````\n- **甲乙丙丁**",
            8,
            "● ",
            Style::default(),
            Style::default(),
        );
        assert_eq!(
            rows.iter().map(Line::to_string).collect::<Vec<_>>(),
            [
                // The fenced block's language label takes the marker row
                // (`2bfa380`); the code body continues without it.
                "● ┌─ md",
                "      甲",
                "  👩‍💻",
                "  ```",
                "  **字**",
                "  - 甲乙",
                "    丙丁"
            ]
        );
        assert!(
            rows[4]
                .spans
                .iter()
                .all(|span| !span.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(
            rows[6]
                .spans
                .last()
                .unwrap()
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }
}
