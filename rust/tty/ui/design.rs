//! Shared visual rules for the inline TUI.
//!
//! The renderer keeps its low-level wrapping and paint machinery separate from
//! these decisions. This module owns the breakpoints, horizontal rhythm and
//! semantic colour roles used by the composer, progress rows and transcript so
//! those surfaces do not each invent their own threshold or palette token.

use std::time::Instant;

use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use super::{Rendered, ellipsis_style_for, trim_line_with_style};
use crate::tty::{
    InteractiveState, TOOL_PROGRESS_LINE_BUDGET, TranscriptKind, theme::Theme, truncate_to_width,
};

/// Below this width the TUI keeps only the controls needed to type and act.
pub(super) const COMPACT_MAX_WIDTH: u16 = 47;
/// Wide terminals get roomier metadata and full status labels.
pub(super) const WIDE_MIN_WIDTH: u16 = 100;

/// Conversation text has a reading measure, unlike the full-width composer.
/// Keep logical journal rows unwrapped; the retained viewport applies this
/// same measure when it knows the current terminal width.
pub(in crate::tty) const CONVERSATION_COLUMNS: usize = 112;

pub(in crate::tty) fn conversation_width(room: usize) -> usize {
    if room == usize::MAX {
        room
    } else {
        room.min(CONVERSATION_COLUMNS).max(1)
    }
}

pub(in crate::tty) const USER_MARKER: &str = "❯ ";
pub(in crate::tty) const ASSISTANT_MARKER: &str = "✦ ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ViewportClass {
    Compact,
    Standard,
    Wide,
}

impl ViewportClass {
    pub(super) fn from_width(width: u16) -> Self {
        match width {
            0..=COMPACT_MAX_WIDTH => Self::Compact,
            WIDE_MIN_WIDTH.. => Self::Wide,
            _ => Self::Standard,
        }
    }

    pub(super) fn is_compact(self) -> bool {
        self == Self::Compact
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(super) enum MessageRole {
    User,
    Assistant,
    Tool,
    Thinking,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Error,
    System,
}

/// Primary text keeps the terminal's default foreground and emphasis.
pub(super) fn primary_text(theme: &Theme) -> Style {
    theme.style("text").unwrap_or_default()
}

/// Secondary text is readable metadata, not decoration.
pub(super) fn secondary_text(theme: &Theme) -> Style {
    theme.style("inactive").unwrap_or_default()
}

/// Interactive accents use the palette's suggestion colour.
pub(super) fn interactive_text(theme: &Theme) -> Style {
    theme.style("suggestion").unwrap_or_default()
}

pub(in crate::tty) fn max_effort_style(theme: &Theme) -> Style {
    theme
        .style("suggestion")
        .unwrap_or_default()
        .add_modifier(Modifier::BOLD)
}

/// Message markers carry identity while their bodies stay readable.
pub(super) fn message_marker(theme: &Theme, role: MessageRole) -> Style {
    match role {
        MessageRole::User => interactive_text(theme),
        MessageRole::Assistant => theme
            .style("text")
            .unwrap_or_default()
            .add_modifier(Modifier::BOLD),
        MessageRole::Tool => theme.style("inactive").unwrap_or_default(),
        MessageRole::Thinking => theme
            .style("permission")
            .unwrap_or_default()
            .add_modifier(Modifier::ITALIC),
        MessageRole::Error => theme
            .style("error")
            .unwrap_or_default()
            .add_modifier(Modifier::BOLD),
        MessageRole::System => theme.style("inactive").unwrap_or_default(),
    }
}

/// A tool marker changes once its paired result has terminal state.
pub(super) fn tool_marker(theme: &Theme, success: Option<bool>) -> Style {
    match success {
        Some(true) => theme.style("success").unwrap_or_default(),
        Some(false) => theme.style("error").unwrap_or_default(),
        None => message_marker(theme, MessageRole::Tool),
    }
}

/// The compact, one-cell status mark a tool row may hang at its right edge.
///
/// The mark restates what the colour already says, because colour is stripped
/// on monochrome terminals and several themes map success/error to nearby
/// greys. `None` means the call has no terminal state yet.
pub(super) fn tool_status(theme: &Theme, success: Option<bool>) -> Option<(String, Style)> {
    match success {
        Some(true) => Some(("\u{2713} done".to_owned(), theme.style("success")?)),
        Some(false) => Some(("\u{2717} failed".to_owned(), theme.style("error")?)),
        None => Some((
            "\u{25cc} running".to_owned(),
            theme.style("inactive").unwrap_or_default(),
        )),
    }
}

/// Whether `width` is a Compact terminal: below this the surface keeps only
/// what the operator needs to type and act, and optional telemetry (the
/// request context reading) gives way before the composer does.
///
/// [`ViewportClass`] itself stays module-private; this is the one question
/// the footer asks of the shared breakpoint, so the class cannot be
/// reconstructed by a second copy of the threshold elsewhere.
pub(in crate::tty) fn is_compact_width(width: u16) -> bool {
    ViewportClass::from_width(width).is_compact()
}

/// The session's left border is also the conversation and permission rail.
/// Wide composers reserve two cells outside each border, so their input
/// prefix begins one cell inside the left border without adding a second,
/// visually competing rail.
pub(in crate::tty) fn content_inset(width: u16) -> usize {
    if width < 18 {
        0
    } else if width < 40 {
        1
    } else {
        2
    }
}

pub(in crate::tty) fn composer_outer_inset(width: u16) -> usize {
    content_inset(width).saturating_sub(2)
}

/// The visual rail shared by persistent session content and permission badges.
/// Wide framed composers put their border and input marker one cell inside the
/// left edge while the unframed transcript starts at column zero.
pub(in crate::tty) fn conversation_rail_inset(width: u16) -> usize {
    composer_outer_inset(width) + usize::from(width >= 40)
}

pub(in crate::tty) fn composer_right_edge(width: u16) -> usize {
    usize::from(width).saturating_sub(composer_outer_inset(width) + 1)
}

pub(in crate::tty) fn composer_frame_offset(width: u16) -> usize {
    composer_outer_inset(width) + usize::from(width >= 40)
}

/// Rows the prompt surface may give to the latest transcript rows.
///
/// The preview deliberately never takes the space needed by the editor and its
/// status row. It is a reading aid for the post-submit screen, not a second
/// scroll view: `ctrl+o` remains the full transcript and the owner of scrolling,
/// selection and links.
pub(super) fn transcript_preview_budget(width: u16, limit: usize) -> usize {
    let cap = match ViewportClass::from_width(width) {
        ViewportClass::Compact => 3,
        ViewportClass::Standard => 12,
        ViewportClass::Wide => 20,
    };
    if limit < 7 {
        return 0;
    }
    cap.min(limit / 2)
}

/// Compact terminals trade editor decoration for conversation rows.
pub(super) fn show_editor_frame(width: u16) -> bool {
    width >= 40
}

/// Stable one-row placeholder painted while the first token is still in flight.
pub(in crate::tty) fn streaming_placeholder(theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(ASSISTANT_MARKER, secondary_text(theme)),
        Span::styled(
            "waiting for first token \u{258c}",
            secondary_text(theme).add_modifier(Modifier::ITALIC),
        ),
    ])
}

/// Append the live cursor without changing the row count. It only paints when
/// at least one cell is free, so a streamed row that exactly fills the viewport
/// is never reflowed by its own indicator.
pub(in crate::tty) fn append_stream_cursor(line: &mut Line<'static>, room: usize, theme: &Theme) {
    if line.width() >= room {
        return;
    }
    line.spans.push(Span::styled(
        "\u{258c}",
        theme
            .style("suggestion")
            .unwrap_or_default()
            .add_modifier(Modifier::BOLD),
    ));
}

#[cfg(test)]
mod stream_cursor_tests {
    use super::{Theme, ViewportClass, append_stream_cursor, transcript_preview_budget};
    use ratatui::text::Line;

    fn line_text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn cursor_uses_the_last_free_cell_and_never_exceeds_room() {
        let theme = Theme::default();

        let mut one_cell_free = Line::from("abcd");
        append_stream_cursor(&mut one_cell_free, 5, &theme);
        assert_eq!(line_text(&one_cell_free), "abcd\u{258c}");
        assert_eq!(one_cell_free.width(), 5);

        let mut exactly_filled = Line::from("abcde");
        append_stream_cursor(&mut exactly_filled, 5, &theme);
        assert_eq!(line_text(&exactly_filled), "abcde");
        assert_eq!(exactly_filled.width(), 5);

        let mut wider_than_room = Line::from("abcdef");
        append_stream_cursor(&mut wider_than_room, 5, &theme);
        assert_eq!(line_text(&wider_than_room), "abcdef");
        assert_eq!(wider_than_room.width(), 6);

        let mut no_room = Line::default();
        append_stream_cursor(&mut no_room, 0, &theme);
        assert!(no_room.spans.is_empty());
    }

    #[test]
    fn transcript_preview_scales_up_with_reading_room() {
        assert_eq!(transcript_preview_budget(40, 30), 3);
        assert_eq!(transcript_preview_budget(80, 24), 12);
        assert_eq!(transcript_preview_budget(140, 40), 20);
        assert_eq!(transcript_preview_budget(140, 5), 0);
        assert_eq!(ViewportClass::from_width(140), ViewportClass::Wide);
    }
}

/// Progress is deliberately capped lower on narrow terminals.
pub(super) fn progress_row_budget(width: u16) -> usize {
    if ViewportClass::from_width(width).is_compact() {
        2
    } else {
        3
    }
}

/// Running tools share one visual rail: an animated accent glyph, a readable
/// tool name and a quiet elapsed time. Compact terminals show fewer calls.
///
/// This lives beside [`progress_row_budget`] so the row count and the rows
/// themselves cannot drift: the budget this function spends is the same one
/// the layout subtracts from the viewport.
pub(super) fn progress_lines(
    state: &InteractiveState,
    now: Instant,
    width: u16,
) -> Vec<Line<'static>> {
    let room = usize::from(width.max(1));
    let indent = composer_outer_inset(width);
    let budget = progress_row_budget(width).min(TOOL_PROGRESS_LINE_BUDGET);
    let mut active: Vec<_> = state.progress.active().iter().rev().take(budget).collect();
    active.reverse();
    let mut lines = Vec::with_capacity(active.len() + 1);
    for entry in &active {
        let glyph = if room >= indent + 3 {
            "◇ ".to_owned()
        } else {
            String::new()
        };
        let name = entry.tool_name.trim();
        let name = if name.is_empty() { "Tool" } else { name };
        let elapsed = format!(" · {:.0}s", entry.elapsed(now));
        let glyph_width = Span::raw(glyph.as_str()).width();
        let name_room = room
            .saturating_sub(indent + glyph_width + Span::raw(elapsed.as_str()).width())
            .max(1);
        let visible_name = truncate_to_width(name, name_room);
        let used = indent + glyph_width + Span::raw(visible_name.as_str()).width();
        let elapsed = if used + Span::raw(elapsed.as_str()).width() <= room {
            elapsed
        } else {
            String::new()
        };
        let line = Line::from(vec![
            Span::raw(" ".repeat(indent)),
            Span::styled(glyph, message_marker(&state.theme, MessageRole::Tool)),
            Span::styled(
                visible_name,
                primary_text(&state.theme).add_modifier(Modifier::BOLD),
            ),
            Span::styled(elapsed, secondary_text(&state.theme)),
        ]);
        lines.push(trim_line_with_style(
            &line,
            room,
            ellipsis_style_for(&state.theme),
        ));
    }
    let hidden = state.progress.len().saturating_sub(active.len());
    if hidden > 0 {
        lines.push(trim_line_with_style(
            &Line::from(Span::styled(
                format!("{}… {hidden} more running", " ".repeat(indent)),
                secondary_text(&state.theme),
            )),
            room,
            ellipsis_style_for(&state.theme),
        ));
    }
    lines
}

/// The shared shell every inline modal is painted through.
///
/// `body` is rendered to the content width (`width - inset`) and then shifted
/// onto the modal's left edge, so a dialog can no longer invent its own inset.
/// When `rule` is `Some`, the blank row and full-width rule codeness's `Pane` draws
/// above a modal are prepended in the same place for every surface.
pub(in crate::tty) fn modal_shell(
    width: u16,
    inset: u16,
    rule: Option<Style>,
    body: impl FnOnce(u16) -> Rendered,
) -> Rendered {
    // Never indent past the screen: a two-column terminal cannot afford a pane
    // margin, and painting the body two columns right of the edge loses it
    // entirely (`indent_rendered`'s `cell_mut` is then out of bounds).
    let inset = inset.min(width.saturating_sub(1));
    let inner = width.saturating_sub(inset).max(1);
    let rendered = indent_rendered(body(inner), width, inset);
    match rule {
        Some(style) => prepend_rule(rendered, width, style),
        None => rendered,
    }
}

pub(in crate::tty) fn model_surface_width(terminal_width: u16) -> u16 {
    if terminal_width <= 40 {
        terminal_width.max(1)
    } else {
        terminal_width.saturating_sub(4).min(92).max(1)
    }
}

pub(in crate::tty) fn model_surface_shell(
    terminal_width: u16,
    body: impl FnOnce(u16) -> Rendered,
) -> Rendered {
    let terminal_width = terminal_width.max(1);
    let surface_width = model_surface_width(terminal_width).min(terminal_width);
    if surface_width < 8 {
        return indent_rendered(
            body(surface_width),
            terminal_width,
            terminal_width.saturating_sub(surface_width) / 2,
        );
    }

    let body_width = surface_width.saturating_sub(5).max(1);
    let rendered = body(body_width);
    let body_height = rendered.buffer.area.height.max(1);
    let area = Rect::new(0, 0, terminal_width, body_height.saturating_add(2));
    let mut buffer = Buffer::empty(area);
    let left = terminal_width.saturating_sub(surface_width) / 2;
    let right = left.saturating_add(surface_width.saturating_sub(1));
    let bottom = body_height.saturating_add(1);
    let border_style = crate::tty::theme::current()
        .style("inactive")
        .unwrap_or_else(|| Style::default().fg(Color::DarkGray));

    set_surface_border_cell(&mut buffer, left, 0, "┌", border_style);
    set_surface_border_cell(&mut buffer, right, 0, "┐", border_style);
    set_surface_border_cell(&mut buffer, left, bottom, "└", border_style);
    set_surface_border_cell(&mut buffer, right, bottom, "┘", border_style);
    for x in left.saturating_add(1)..right {
        set_surface_border_cell(&mut buffer, x, 0, "─", border_style);
        set_surface_border_cell(&mut buffer, x, bottom, "─", border_style);
    }
    for y in 1..bottom {
        set_surface_border_cell(&mut buffer, left, y, "│", border_style);
        set_surface_border_cell(&mut buffer, right, y, "│", border_style);
    }

    let content_left = left.saturating_add(2);
    for y in 0..rendered.buffer.area.height {
        for x in 0..rendered.buffer.area.width {
            if let Some(cell) = rendered.buffer.cell(Position::new(x, y))
                && let Some(target) = buffer.cell_mut(Position::new(content_left + x, y + 1))
            {
                *target = cell.clone();
            }
        }
    }

    let caret = rendered
        .caret
        .map(|(x, y)| (content_left.saturating_add(x), y.saturating_add(1)));
    rendered_shell(buffer, caret, rendered.focus().map(|row| row + 1))
}

fn set_surface_border_cell(buffer: &mut Buffer, x: u16, y: u16, symbol: &str, style: Style) {
    if let Some(cell) = buffer.cell_mut(Position::new(x, y)) {
        cell.set_symbol(symbol);
        cell.set_style(style);
    }
}

fn rendered_shell(buffer: Buffer, caret: Option<(u16, u16)>, focus: Option<usize>) -> Rendered {
    Rendered::new(buffer, caret).with_focus(focus)
}

/// Prefix a dialog with the two rows codeness's modal pane adds above it:
/// one blank and a full-width rule.
fn prepend_rule(mut rendered: Rendered, width: u16, style: Style) -> Rendered {
    let height = rendered.buffer.area.height.saturating_add(2);
    let area = Rect::new(0, 0, width.max(1), height);
    let mut buffer = Buffer::empty(area);
    Paragraph::new(Line::from(Span::styled(
        "\u{2500}".repeat(usize::from(area.width)),
        style,
    )))
    .render(Rect::new(0, 1, area.width, 1), &mut buffer);
    for y in 0..rendered.buffer.area.height {
        for x in 0..rendered.buffer.area.width {
            if let Some(cell) = rendered.buffer.cell(Position::new(x, y)) {
                if let Some(target) = buffer.cell_mut(Position::new(x, y + 2)) {
                    *target = cell.clone();
                }
            }
        }
    }
    rendered.buffer = buffer;
    rendered.caret = rendered.caret.map(|(x, y)| (x, y.saturating_add(2)));
    rendered.focus_row = rendered.focus_row.map(|row| row + 2);
    rendered
}

fn indent_rendered(mut rendered: Rendered, width: u16, indent: u16) -> Rendered {
    if indent == 0 {
        return rendered;
    }
    let height = rendered.buffer.area.height;
    let area = Rect::new(0, 0, width.max(1), height.max(1));
    let mut buffer = Buffer::empty(area);
    for y in 0..height {
        for x in 0..rendered.buffer.area.width {
            if let Some(cell) = rendered.buffer.cell(Position::new(x, y))
                && let Some(target) = buffer.cell_mut(Position::new(x + indent, y))
            {
                *target = cell.clone();
            }
        }
    }
    rendered.buffer = buffer;
    rendered.caret = rendered.caret.map(|(x, y)| (x + indent, y));
    rendered
}

/// Optional labels such as "Ready" and the submit affordance appear only after
/// the composer has enough room for the current mode and interrupt control.
pub(super) fn show_full_status_labels(width: u16) -> bool {
    width >= 64
}

/// Whether a blank row should separate two visible transcript blocks.
///
/// Tool output stays attached to its call. User turns, assistant replies and
/// recovered tool failures form the larger conversation rhythm.
pub(super) fn needs_block_gap(previous: TranscriptKind, next: TranscriptKind) -> bool {
    match next {
        TranscriptKind::User => previous != TranscriptKind::System,
        TranscriptKind::Assistant => previous != TranscriptKind::Assistant,
        TranscriptKind::Thinking | TranscriptKind::System => {
            matches!(
                previous,
                TranscriptKind::Assistant | TranscriptKind::ToolResult | TranscriptKind::User
            )
        }
        TranscriptKind::ToolUse | TranscriptKind::GroupedToolUse | TranscriptKind::ToolResult => {
            false
        }
    }
}

/// The complete vertical contract of the prompt surface, in paint order.
///
/// Keeping this as one table is what makes Compact/Standard/Wide a single set
/// of decisions instead of three independent `if width > N` chains. The
/// status rail is optional, the composer is mandatory, and conversation
/// preview/progress rows are optional.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PromptSections {
    pub(super) preview: usize,
    pub(super) progress: usize,
    pub(super) panel: usize,
    pub(super) header: usize,
    pub(super) editor: usize,
    pub(super) footer: usize,
}

impl PromptSections {
    pub(super) fn rows(self) -> usize {
        self.preview + self.progress + self.panel + self.header + self.editor + self.footer
    }

    /// Priority when rows are scarce: the editor and one status row survive;
    /// decoration (preview, welcome banner) goes first, then progress and
    /// panels, then the secondary status rows.
    pub(super) fn compact_to(self, limit: usize) -> Self {
        let mut sections = self;
        while sections.rows() > limit {
            if sections.preview > 0 {
                sections.preview -= 1;
            } else if sections.header > 0 {
                sections.header -= 1;
            } else if sections.progress > 0 {
                sections.progress -= 1;
            } else if sections.panel > 0 {
                sections.panel -= 1;
            } else if sections.footer > 2 {
                sections.footer -= 1;
            } else {
                break;
            }
        }
        sections
    }
}

#[cfg(test)]
mod model_surface_tests {
    use super::{model_surface_shell, model_surface_width};
    use crate::tty::ui::Rendered;
    use ratatui::{
        buffer::Buffer,
        layout::{Position, Rect},
    };

    #[test]
    fn model_surface_has_responsive_widths_and_preserves_coordinates() {
        assert_eq!(model_surface_width(30), 30);
        assert_eq!(model_surface_width(40), 40);
        assert_eq!(model_surface_width(80), 76);
        assert_eq!(model_surface_width(120), 92);

        for terminal_width in [30, 40, 80, 120] {
            let mut body_width = 0;
            let rendered = model_surface_shell(terminal_width, |width| {
                body_width = width;
                Rendered::new(Buffer::empty(Rect::new(0, 0, width, 2)), Some((1, 1))).with_focus(1)
            });
            let surface_width = model_surface_width(terminal_width);
            let left = (terminal_width - surface_width) / 2;
            assert_eq!(body_width, surface_width - 5);
            assert_eq!(rendered.buffer.area.width, terminal_width);
            assert_eq!(rendered.caret, Some((left + 3, 2)));
            assert_eq!(rendered.focus(), Some(2));
            assert_eq!(
                rendered
                    .buffer
                    .cell(Position::new(left, 0))
                    .unwrap()
                    .symbol(),
                "┌"
            );
            assert_eq!(
                rendered
                    .buffer
                    .cell(Position::new(left + surface_width - 1, 0))
                    .unwrap()
                    .symbol(),
                "┐"
            );
        }
    }
}
