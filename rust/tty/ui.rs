use std::{ops::Range, time::Instant};

use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use super::theme::Theme;
use super::{
    CONTINUATION_PREFIX, ExitKey, InputMode, InteractiveState, MAX_TRANSCRIPT_SOURCE_ENTRIES,
    Screen, SuggestionKind, TranscriptEntry, TranscriptKind, input_line_budget, input_mode,
    input_prefix, transcript_body_rows, transcript_footer, transcript_frame_height,
    transcript_has_chrome, truncate_to_width,
};
#[cfg(test)]
#[path = "../../tests/tui-layout/transcript.rs"]
mod conversation_layout_tests;
pub(in crate::tty) mod design;
mod find_bar;
mod messages;
mod transcript_cache;
use super::copy_layout::{CopyLayout, MessageRow, RowBreak};

pub(super) use messages::{
    assistant_rows, assistant_tail_rows, plain_rows as literal_message_rows,
    session_canonical_assistant, session_canonical_prompt, tool_activity,
};
pub(super) use transcript_cache::TranscriptCache;

use crate::tty::markdown;
use crate::tty::selection;

/// One OSC 8 region of a rendered frame: the cells `[start, end)` on `row`
/// that the renderer wraps in `ESC ] 8 ; ; <url>` … `ESC ] 8 ; ; `.
///
/// The frame stores it beside the `Buffer` rather than on the cells because
/// ratatui's `Cell` has no hyperlink field; `InteractiveState::frame_links`
/// carries the regions from the render that produced them to the paint and
/// the click lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hyperlink {
    /// Frame row, 0-based against the rendered block.
    pub row: u16,
    /// First cell column of the link (inclusive).
    pub start: u16,
    /// One past the last cell column of the link.
    pub end: u16,
    pub url: String,
}

impl Hyperlink {
    /// Legacy's `cellAt(col,row).hyperlink` test (`ink.tsx:1295-1298`).
    /// A click on the wide half of a link is covered by [`Self::end`],
    /// which spans the cells the URL was measured over.
    pub fn contains(&self, col: u16, row: u16) -> bool {
        self.row == row && col >= self.start && col < self.end
    }
}

/// A rendered viewport plus the caret position, in viewport coordinates.
#[derive(Clone, Debug)]
pub struct Rendered {
    pub buffer: Buffer,
    pub caret: Option<(u16, u16)>,
    pub status_rows: usize,
    pub(super) focus_row: Option<usize>,
    pub(super) panel: bool,
}

impl Rendered {
    pub fn new(buffer: Buffer, caret: Option<(u16, u16)>) -> Self {
        Self {
            buffer,
            caret,
            status_rows: 0,
            focus_row: None,
            panel: false,
        }
    }

    pub(super) fn with_focus(mut self, focus_row: impl Into<Option<usize>>) -> Self {
        self.focus_row = focus_row.into();
        self
    }

    pub(super) fn as_panel(mut self) -> Self {
        self.panel = true;
        self
    }

    fn with_panel(mut self, panel: bool) -> Self {
        self.panel = panel;
        self
    }

    pub(super) fn focus(&self) -> Option<usize> {
        self.focus_row
            .or(self.caret.map(|(_, row)| usize::from(row)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TranscriptRow {
    pub(super) line: Line<'static>,
    pub(super) linkable: bool,
    pub(super) copy: CopyLayout,
}

#[derive(Default)]
pub(super) struct ExpandedLayout(Option<ExpandedRows>);

struct ExpandedRows {
    revision: u64,
    width: u16,
    theme: super::theme::Theme,
    session: Option<String>,
    rows: Vec<TranscriptRow>,
}

impl ExpandedLayout {
    pub(super) fn frame_rows(
        &mut self,
        state: &InteractiveState,
        width: u16,
    ) -> Option<std::borrow::Cow<'_, [TranscriptRow]>> {
        use std::borrow::Cow;
        if state.screen != Screen::Transcript {
            self.0 = None;
            return None;
        }
        // Collapsed grouping reads live agent progress; fallback history has separate writers.
        let expanded = state.show_all_in_transcript && !state.transcript.is_empty();
        let cache_hit = expanded
            && self.0.as_ref().is_some_and(|cached| {
                cached.revision == state.transcript_revision
                    && cached.width == width
                    && cached.theme.shares_palette(&state.theme)
                    && cached.session == state.session_id
            });
        if !cache_hit {
            self.0 = None;
            let rows = transcript_rows_tagged(state, width, state.show_all_in_transcript);
            if !expanded || !Self::fits(&rows, rows.capacity()) {
                return Some(Cow::Owned(rows));
            }
            self.0 = Some(ExpandedRows {
                revision: state.transcript_revision,
                width,
                theme: state.theme.clone(),
                session: state.session_id.clone(),
                rows,
            });
        }
        self.0
            .as_ref()
            .map(|cached| Cow::Borrowed(cached.rows.as_slice()))
    }

    fn fits(rows: &[TranscriptRow], capacity: usize) -> bool {
        const LIMIT: usize = 4 * 1024 * 1024;
        let mut bytes = capacity * std::mem::size_of::<TranscriptRow>();
        for row in rows {
            bytes += row.line.spans.capacity() * std::mem::size_of::<Span<'static>>();
            for span in &row.line.spans {
                if let std::borrow::Cow::Owned(text) = &span.content {
                    bytes += text.capacity();
                }
            }
            if bytes > LIMIT {
                return false;
            }
        }
        bytes <= LIMIT
    }
}

impl TranscriptRow {
    fn message(row: MessageRow, linkable: bool) -> Self {
        Self {
            line: row.line,
            linkable,
            copy: row.copy,
        }
    }

    fn hard(line: Line<'static>, linkable: bool, prefix: usize) -> Self {
        Self {
            line,
            linkable,
            copy: CopyLayout {
                prefix,
                suffix: 0,
                before: RowBreak::Hard,
            },
        }
    }

    fn clipped(&self, width: usize, ellipsis: Style) -> Self {
        Self {
            line: trim_line_with_style(&self.line, width, ellipsis),
            linkable: self.linkable,
            copy: self.copy,
        }
    }

    pub(super) fn text_at_width(&self, width: usize) -> String {
        if self.line.width() <= width {
            self.line.to_string()
        } else {
            // Text only: the caller discards the spans, so the ellipsis needs
            // no palette and this path never touches the process theme.
            trim_line_with_style(&self.line, width, Style::default()).to_string()
        }
    }
}

pub fn render(state: &InteractiveState, width: u16, now: Instant) -> Rendered {
    render_with_transcript_rows(state, width, now, None)
}

/// Use the body rows already prepared for this frame's follow calculation.
/// If absent, build them only when the transcript is actually painted.
pub(super) fn render_with_transcript_rows(
    state: &InteractiveState,
    width: u16,
    now: Instant,
    rows: Option<&[TranscriptRow]>,
) -> Rendered {
    let width = width.max(1);
    // Every frame starts link-free; `render_transcript` is the only branch
    // that publishes regions, so a dialog or the prompt viewport cannot
    // inherit the transcript's clickable cells (legacy reads the current
    // `frontFrame.screen`, `ink.tsx:1293-1294`).
    state.clear_frame_links();
    if let Some(dialog) = render_dialog(state, width) {
        let paging_keys = if state.model_picker.is_some() {
            "Shift+PgUp/PgDn"
        } else {
            "PgUp/PgDn"
        };
        return fit_to_viewport(
            dialog,
            LayoutPlan::for_state(state).limit,
            state.overlay_scroll,
            paging_keys,
        );
    }
    if state.screen == Screen::Transcript {
        return match rows {
            Some(rows) => render_transcript(state, width, rows),
            None => render_transcript(
                state,
                width,
                &transcript_rows_tagged(state, width, state.show_all_in_transcript),
            ),
        };
    }
    let layout = prompt_layout(state, width, now);
    let status_rows = layout.status_rows;
    let area = Rect::new(0, 0, width, layout.lines.len() as u16);
    let mut buffer = Buffer::empty(area);
    Paragraph::new(layout.lines).render(area, &mut buffer);
    Rendered {
        status_rows,
        ..Rendered::new(buffer, layout.caret)
    }
}

fn center_rendered(rendered: Rendered, width: u16) -> Rendered {
    let source_width = rendered.buffer.area.width;
    if source_width >= width {
        return rendered;
    }
    let inset = (width - source_width) / 2;
    let height = rendered.buffer.area.height;
    let mut buffer = Buffer::empty(Rect::new(0, 0, width.max(1), height));
    for y in 0..height {
        for x in 0..source_width {
            if let Some(cell) = rendered.buffer.cell(Position::new(x, y))
                && let Some(target) = buffer.cell_mut(Position::new(x + inset, y))
            {
                *target = cell.clone();
            }
        }
    }
    let panel = rendered.panel;
    Rendered::new(buffer, rendered.caret.map(|(x, y)| (x + inset, y)))
        .with_focus(rendered.focus_row)
        .with_panel(panel)
}

#[cfg(test)]
mod centered_dialog_tests {
    use super::{Buffer, Paragraph, Rect, Rendered, Widget, center_rendered};

    #[test]
    fn centers_narrow_picker_content_and_keeps_focus_geometry() {
        let area = Rect::new(0, 0, 4, 2);
        let mut buffer = Buffer::empty(area);
        Paragraph::new("pick").render(area, &mut buffer);
        let rendered = Rendered::new(buffer, Some((2, 1)))
            .with_focus(Some(1))
            .as_panel();

        let centered = center_rendered(rendered, 12);

        assert_eq!(centered.buffer.area.width, 12);
        assert_eq!(centered.caret, Some((6, 1)));
        assert_eq!(centered.focus(), Some(1));
        assert!(centered.panel);
        assert_eq!(centered.buffer.cell((4, 0)).unwrap().symbol(), "p");
    }
}

fn render_dialog(state: &InteractiveState, width: u16) -> Option<Rendered> {
    let width = width.max(1);
    let model_surface = state.model_picker.is_some() || state.model_tier.is_some();
    if model_surface {
        return render_dialog_content(state, width).map(Rendered::as_panel);
    }
    let outer_width = design::model_surface_width(width).min(width);
    let inner_width = outer_width.saturating_sub(5).max(1);
    let body = render_dialog_content(state, inner_width)?;
    Some(design::model_surface_shell(width, |_| body).as_panel())
}

fn render_dialog_content(state: &InteractiveState, width: u16) -> Option<Rendered> {
    let width = width.max(1);
    let limit = LayoutPlan::for_state(state).limit;
    let dialog_height = state.size.1.min((limit + 1) as u16);
    let indent = if width >= 12 { 2 } else { 0 };
    // One rule decision for every modal: `limit < 4` cannot afford the blank
    // row plus rule codeness's `Pane` adds above a dialog.
    let rule = (limit >= 4).then_some(dim_style(state));
    if let Some(picker) = &state.effort_picker {
        let dialog_width = width.min(120);
        let rendered = design::modal_shell(dialog_width, indent, rule, |inner| {
            picker.render(inner, &state.theme)
        });
        return Some(center_rendered(rendered, width));
    }
    // Every modal is painted through the shared shell. `inset == 0`/`rule ==
    // None` leaves dialogs that own their header (pickers, search, the plugin
    // manager) byte-for-byte unchanged; the pane dialogs get the same rule and
    // left edge from one place instead of each re-deriving it.
    if let Some(manager) = &state.plugin_manager {
        return Some(design::modal_shell(width, 0, None, |inner| {
            manager.render(inner, &state.theme)
        }));
    }
    if let Some(dialog) = &state.feedback_dialog {
        return Some(design::modal_shell(width, 0, None, |inner| {
            dialog.render(inner, &state.theme)
        }));
    }
    if let Some(dialog) = &state.diff_dialog {
        return Some(design::modal_shell(width, 0, rule, |inner| {
            dialog.render(inner, &state.theme)
        }));
    }
    if let Some(dialog) = &state.stats_dialog {
        return Some(design::modal_shell(width, 0, rule, |inner| {
            dialog.render(inner, &state.theme)
        }));
    }
    if let Some(picker) = &state.log_picker {
        let lines = picker.render(width, limit.max(1), &state.theme);
        return Some(design::modal_shell(width, 0, rule, |inner| {
            let wrapped: Vec<Line<'static>> = lines
                .into_iter()
                .flat_map(|line| wrap_dialog_lines(line, inner))
                .collect();
            Rendered::new(Buffer::with_lines(wrapped), None)
        }));
    }
    if let Some(dialog) = &state.add_dir {
        return Some(design::modal_shell(width, 0, None, |inner| {
            dialog.render(inner, &state.theme)
        }));
    }
    if let Some(dialog) = &state.memory_dialog {
        return Some(design::modal_shell(width, indent, rule, |inner| {
            dialog.render(inner, &state.theme)
        }));
    }
    if let Some(dialog) = &state.skills_dialog {
        return Some(design::modal_shell(width, indent, rule, |inner| {
            dialog.render(inner, &state.theme)
        }));
    }
    if let Some(dialog) = &state.doctor_dialog {
        return Some(design::modal_shell(width, indent, rule, |inner| {
            dialog.render(inner, &state.theme)
        }));
    }
    if let Some(dialog) = &state.export_dialog {
        return Some(design::modal_shell(width, indent, rule, |inner| {
            dialog.render(inner, &state.theme)
        }));
    }
    if let Some(dialog) = &state.permissions_dialog {
        return Some(design::modal_shell(width, indent, rule, |inner| {
            dialog.render(inner, &state.theme)
        }));
    }
    if let Some(dialog) = &state.hooks_dialog {
        return Some(design::modal_shell(width, indent, rule, |inner| {
            dialog.render(inner, &state.theme)
        }));
    }
    if let Some(dialog) = &state.mcp_dialog {
        if dialog.detail_open() || indent == 0 {
            return Some(design::modal_shell(width, 0, None, |inner| {
                dialog.render(inner, &state.theme)
            }));
        }
        let rendered = design::modal_shell(width, indent, rule, |inner| {
            dialog.render(inner, &state.theme)
        });
        return Some(unindent_last_row(rendered, width));
    }
    if let Some(manager) = &state.provider_manager {
        return Some(design::modal_shell(width, 0, None, |inner| {
            manager.render(inner, &state.theme)
        }));
    }
    if state.help_dialog.is_some() || state.settings_dialog.is_some() {
        let cancel = super::keybindings::get_shortcut_display(
            "confirm:no",
            "Confirmation",
            "Esc",
            &state.bindings,
        );
        if let Some(dialog) = &state.help_dialog {
            return Some(design::modal_shell(width, 0, None, |inner| {
                dialog.render(inner, &cancel, &state.theme, &state.bindings)
            }));
        }
        if let Some(dialog) = &state.settings_dialog {
            return Some(design::modal_shell(width, 0, None, |inner| {
                dialog.render(inner, &cancel, &state.theme)
            }));
        }
    }
    if state.config_editor.is_some()
        || state.theme_editor.is_some()
        || state.permissions_editor.is_some()
        || state.hooks_menu.is_some()
        || state.agents_menu.is_some()
        || state.mcp_menu.is_some()
        || state.teleport_picker.is_some()
        || state.tasks_picker.is_some()
        || state.setup_dialog.is_some()
        || state.ide_picker.is_some()
    {
        let cancel = super::keybindings::get_shortcut_display(
            "confirm:no",
            "Confirmation",
            "Esc",
            &state.bindings,
        );
        if let Some(editor) = &state.config_editor {
            return Some(design::modal_shell(width, 0, None, |inner| {
                editor.render(inner, &cancel, &state.theme)
            }));
        }
        if let Some(editor) = &state.theme_editor {
            return Some(design::modal_shell(width, 0, rule, |inner| {
                editor.render(inner, &cancel, &state.theme, &state.bindings)
            }));
        }
        if let Some(editor) = &state.permissions_editor {
            return Some(design::modal_shell(width, 0, None, |inner| {
                editor.render(inner, &cancel, &state.theme)
            }));
        }
        if let Some(editor) = &state.hooks_menu {
            return Some(design::modal_shell(width, 0, None, |inner| {
                editor.render(inner, &cancel, &state.theme)
            }));
        }
        if let Some(menu) = &state.agents_menu {
            return Some(design::modal_shell(width, 0, None, |inner| {
                menu.render(inner, &cancel, &state.theme)
            }));
        }
        if let Some(menu) = &state.mcp_menu {
            return Some(design::modal_shell(width, 0, None, |inner| {
                menu.render(inner, &cancel, &state.theme)
            }));
        }
        if let Some(editor) = &state.teleport_picker {
            return Some(design::modal_shell(width, 0, None, |inner| {
                editor.render(inner, &cancel, &state.theme)
            }));
        }
        if let Some(picker) = &state.tasks_picker {
            return Some(design::modal_shell(width, 0, None, |inner| {
                picker.render(inner, &cancel, &state.theme)
            }));
        }
        if let Some(dialog) = &state.setup_dialog {
            return Some(design::modal_shell(width, 0, None, |inner| {
                dialog.render(inner, &cancel, &state.theme)
            }));
        }
        if let Some(picker) = &state.ide_picker {
            return Some(design::modal_shell(width, 0, None, |inner| {
                picker.render(inner, &cancel, &state.theme)
            }));
        }
    }
    if state.session_picker.is_some() || state.rewind_picker.is_some() {
        let cancel = super::keybindings::get_shortcut_display(
            "confirm:no",
            "Confirmation",
            "Esc",
            &state.bindings,
        );
        if let Some(picker) = &state.session_picker {
            return Some(design::modal_shell(width, 0, None, |inner| {
                picker.render(inner, dialog_height, &cancel, &state.theme)
            }));
        }
        if let Some(picker) = &state.rewind_picker {
            return Some(design::modal_shell(width, 0, None, |inner| {
                picker.render(inner, &cancel, &state.theme)
            }));
        }
    }
    if let Some(picker) = &state.model_picker {
        let shortcut = super::keybindings::get_shortcut_display(
            "select:cancel",
            "Select",
            "Esc",
            &state.bindings,
        );
        return Some(
            design::model_surface_shell(width, |inner| {
                picker.render_with_theme(
                    inner,
                    if state.exit.pending {
                        state.status.as_deref().unwrap_or(&shortcut)
                    } else {
                        &shortcut
                    },
                    &state.theme,
                )
            })
            .as_panel(),
        );
    }
    if let Some(picker) = &state.model_tier {
        return Some(
            design::model_surface_shell(width, |inner| picker.render(inner, &state.theme))
                .as_panel(),
        );
    }
    if let Some(dialog) = &state.global_search {
        return Some(design::modal_shell(width, 0, None, |inner| {
            dialog.render_with_theme(inner, dialog_height, &state.theme)
        }));
    }
    None
}

pub(in crate::tty) fn is_dialog_frame(state: &InteractiveState) -> bool {
    state.model_picker.is_some()
        || state.effort_picker.is_some()
        || state.model_tier.is_some()
        || state.plugin_manager.is_some()
        || state.feedback_dialog.is_some()
        || state.diff_dialog.is_some()
        || state.stats_dialog.is_some()
        || state.log_picker.is_some()
        || state.add_dir.is_some()
        || state.memory_dialog.is_some()
        || state.skills_dialog.is_some()
        || state.doctor_dialog.is_some()
        || state.export_dialog.is_some()
        || state.permissions_dialog.is_some()
        || state.hooks_dialog.is_some()
        || state.mcp_dialog.is_some()
        || state.provider_manager.is_some()
        || state.help_dialog.is_some()
        || state.settings_dialog.is_some()
        || state.config_editor.is_some()
        || state.theme_editor.is_some()
        || state.permissions_editor.is_some()
        || state.hooks_menu.is_some()
        || state.agents_menu.is_some()
        || state.mcp_menu.is_some()
        || state.teleport_picker.is_some()
        || state.tasks_picker.is_some()
        || state.setup_dialog.is_some()
        || state.ide_picker.is_some()
        || state.session_picker.is_some()
        || state.rewind_picker.is_some()
        || state.global_search.is_some()
}

pub(super) fn inline_row_limit(terminal_height: u16) -> usize {
    usize::from(terminal_height.saturating_sub(1).max(1))
}

pub(in crate::tty) fn composer_input_prefix(width: u16, chrome: bool) -> String {
    input_prefix(width, chrome).to_owned()
}

pub(in crate::tty) fn composer_continuation_prefix(width: u16, chrome: bool) -> String {
    if !chrome {
        return CONTINUATION_PREFIX.to_owned();
    }
    " ".repeat(Span::raw(composer_input_prefix(width, chrome).as_str()).width())
}

fn surface_row_limit(state: &InteractiveState) -> usize {
    // The prompt shares its budget with the transcript preview inside
    // `prompt_layout`, so the component that owns the rows also enforces the
    // cap. Keeping a second "reserve six rows for scrollback" subtraction here
    // charged the same rows twice and shrank the composer on every busy turn.
    surface_row_limit_for(
        state.size.1,
        state.chrome && super::session_viewport::diagnostics().owned,
    )
}

fn surface_row_limit_for(terminal_height: u16, owned_session: bool) -> usize {
    if owned_session {
        usize::from(terminal_height.max(1))
    } else {
        inline_row_limit(terminal_height)
    }
}

/// Below this many content rows, a collapsed request footer is less useful
/// than the welcome identity. The footer summary can still name the model, but
/// it cannot show the project, while the header shows both.
const TINY_WELCOME_LIMIT: usize = 4;

/// The inline surface's row budget, derived in one place so [`render`] and
/// [`viewport_height`] cannot disagree about how many rows the frame occupies.
///
/// When rows are scarce the order of sacrifice is, highest priority first:
/// transcript, status, composer, progress, footer, header. The status row and
/// the composer's frame are therefore the last body chrome dropped.
///
/// TODO(layout): move the per-section split currently derived inside
/// [`prompt_layout`] (`input_budget`, `progress_rows`, `panel_rows`,
/// `footer_budget`) onto this type. Until then those caps are still computed by
/// the renderer, but they are fed by the same `limit` this plan hands out.
struct LayoutPlan {
    /// Rows the whole inline surface may occupy.
    limit: usize,
    /// Rows the composer may grow to before it starts windowing.
    input_rows: usize,
}

struct PromptLayout {
    lines: Vec<Line<'static>>,
    caret: Option<(u16, u16)>,
    status_rows: usize,
    /// The welcome header's rows inside `lines`, used by the submit path to
    /// commit the banner after the viewport has been erased.
    header: Range<usize>,
}

impl LayoutPlan {
    fn for_state(state: &InteractiveState) -> Self {
        Self {
            limit: surface_row_limit(state),
            input_rows: input_line_budget(state.size.1),
        }
    }
}

pub(super) fn dialog_frame(lines: Vec<Line<'static>>, width: u16) -> Rendered {
    dialog_frame_with_focus(lines, width, None)
}

pub(super) fn dialog_frame_with_focus(
    lines: Vec<Line<'static>>,
    width: u16,
    source_focus: Option<usize>,
) -> Rendered {
    dialog_frame_inner(lines, width, source_focus, false, true, None)
}

/// Like [`dialog_frame_with_focus`] for TEXT-ENTRY dialogs: the hardware
/// caret is parked at the end of the focus line's last wrapped segment.
/// Previously these dialogs got a focus row but `caret: None`, so the
/// hardware cursor was hidden exactly where the user was typing. List
/// dialogs keep `caret: None` (the ❯ marker carries selection).
pub(super) fn dialog_frame_with_text_caret(
    lines: Vec<Line<'static>>,
    width: u16,
    source_focus: Option<usize>,
) -> Rendered {
    dialog_frame_inner(lines, width, source_focus, true, true, None)
}

pub(super) fn dialog_frame_with_text_caret_at(
    lines: Vec<Line<'static>>,
    width: u16,
    source_focus: usize,
    caret_column: usize,
) -> Rendered {
    dialog_frame_inner(
        lines,
        width,
        Some(source_focus),
        true,
        false,
        Some(caret_column),
    )
}

fn dialog_frame_inner(
    lines: Vec<Line<'static>>,
    width: u16,
    source_focus: Option<usize>,
    text_caret: bool,
    auto_focus: bool,
    caret_column: Option<usize>,
) -> Rendered {
    let width = width.max(1);
    let source_focus = if auto_focus {
        source_focus.or_else(|| {
            lines.iter().position(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.trim_start())
                    .find(|text| !text.is_empty())
                    .is_some_and(|text| {
                        matches!(text, "❯" | ">")
                            || text.starts_with("❯ ")
                            || text.starts_with("> ")
                    })
            })
        })
    } else {
        source_focus
    };
    let mut focus = None;
    let mut caret = None;
    let mut rows = Vec::with_capacity(lines.len());
    for (source_row, line) in lines.into_iter().enumerate() {
        if source_focus == Some(source_row) {
            focus = Some(rows.len());
        }
        rows.extend(wrap_dialog_lines(line, width));
        if text_caret
            && source_focus == Some(source_row)
            && let Some(last) = rows.last()
        {
            caret = Some((
                u16::try_from(caret_column.unwrap_or_else(|| last.width())).unwrap_or(u16::MAX),
                u16::try_from(rows.len() - 1).unwrap_or(u16::MAX),
            ));
        }
    }
    let area = Rect::new(0, 0, width, u16::try_from(rows.len()).unwrap_or(u16::MAX));
    let mut buffer = Buffer::empty(area);
    Paragraph::new(rows).render(area, &mut buffer);
    Rendered::new(buffer, caret).with_focus(focus)
}

pub(super) fn wrap_dialog_lines(line: Line<'static>, width: u16) -> Vec<Line<'static>> {
    let room = usize::from(width.max(1));
    if line.width() <= room {
        return vec![line];
    }
    let glyphs = line
        .spans
        .iter()
        .flat_map(|span| span.styled_graphemes(line.style));
    let mut rows = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut column = 0;
    for glyph in glyphs {
        let width = Span::raw(glyph.symbol).width();
        let (symbol, width) = if width > room {
            ("…", 1)
        } else {
            (glyph.symbol, width)
        };
        if column + width > room {
            rows.push(Line::from(std::mem::take(&mut spans)));
            column = 0;
        }
        if let Some(last) = spans.last_mut().filter(|last| last.style == glyph.style) {
            last.content.to_mut().push_str(symbol);
        } else {
            spans.push(Span::styled(symbol.to_owned(), glyph.style));
        }
        column += width;
    }
    if !spans.is_empty() || rows.is_empty() {
        rows.push(Line::from(spans));
    }
    rows
}

/// [`wrap_dialog_lines`] for an indented paragraph: continuation rows keep the
/// paragraph's indent instead of dropping to column 0, where a description
/// continuation reads like a new option row.
pub(super) fn wrap_dialog_lines_indented(
    line: Line<'static>,
    width: u16,
    indent: &str,
) -> Vec<Line<'static>> {
    if indent.is_empty() {
        return wrap_dialog_lines(line, width);
    }
    let indent_width = u16::try_from(Span::raw(indent).width()).unwrap_or(u16::MAX);
    let room = width.saturating_sub(indent_width).max(1);
    let mut rows = wrap_dialog_lines(line, room);
    for row in &mut rows {
        row.spans.insert(0, Span::raw(indent.to_owned()));
    }
    rows
}

fn prompt_layout(state: &InteractiveState, width: u16, now: Instant) -> PromptLayout {
    let plan = LayoutPlan::for_state(state);
    let limit = plan.limit;
    let owned_session = state.chrome && super::session_viewport::diagnostics().owned;
    let layout = state.input.visual_layout_for(width, state.chrome);
    let desired_input_rows = layout.rows.len().min(plan.input_rows);
    let progress = progress_lines(state, now, width);
    let panel = panel_lines(state).unwrap_or_default();
    let suggestions = state.chrome && !state.multiline.active() && suggestion_menu_active(state);
    let frame_candidate = state.chrome && design::show_editor_frame(width) && limit >= 4;
    let frame_rows = usize::from(frame_candidate) * 2;
    let content_limit = limit.saturating_sub(frame_rows);
    let minimum_footer = if state.help_open {
        2 // Dismiss hint and one actual shortcut.
    } else if suggestions {
        state.suggestions.len().min(2)
    } else {
        1
    };
    let minimum_progress = usize::from(!progress.is_empty());
    let input_budget = content_limit
        .saturating_sub(minimum_footer + minimum_progress)
        .max(1);
    let input_rows = desired_input_rows.min(input_budget);
    let window = window_start(layout.rows.len(), layout.caret_row, input_rows);
    let remaining = content_limit - input_rows;
    let progress_rows = progress.len().min(remaining.saturating_sub(minimum_footer));
    let available_footer = remaining - progress_rows;
    let welcome_identity_floor =
        if state.chrome && !owned_session && state.show_welcome && limit <= TINY_WELCOME_LIMIT {
            limit.saturating_sub(input_rows + minimum_footer).min(2)
        } else {
            0
        };
    // Without a credential the request footer would describe a placeholder
    // model (`Balance`) and empty usage, which competes with the one actionable
    // startup prompt. It returns as soon as the session can authenticate.
    let credential_missing = credential_warning(state).is_some();
    let request_footer = state.identity.request_footer();
    let optional_owned_footer =
        owned_session && state.status.is_none() && !suggestions && !state.help_open;
    let permission = if optional_owned_footer && !state.multiline.active() {
        permission_mode_segment(state)
    } else {
        None
    };
    // An explicit result (e.g. a rewind failure) takes priority over model
    // metadata when the composer leaves room for only one footer row.
    let metric_footer_budget = available_footer.saturating_sub(usize::from(state.status.is_some()));
    let mut metrics = if state.chrome
        && !credential_missing
        && !state.help_open
        && !suggestions
        && !state.multiline.active()
    {
        if owned_session {
            if metric_footer_budget > 0 {
                let room = owned_metadata_width(width, permission.as_ref());
                request_footer
                    .compact_line(&state.identity.effort, now, room, &state.theme)
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            state.identity.request_footer().rows(
                &state.identity.effort,
                now,
                width,
                available_footer.saturating_sub(1 + welcome_identity_floor),
                &state.theme,
            )
        }
    } else {
        Vec::new()
    };
    let footer_budget = available_footer - metrics.len();
    let input = state.input.text();
    let (mut footer, wrapped_status_rows) = if state.help_open {
        (shortcut_menu_lines(state, width, footer_budget), 0)
    } else if suggestions {
        (suggestion_menu_lines(state, width, footer_budget), 0)
    } else {
        let status_budget =
            if state.chrome && !owned_session && state.show_welcome && footer_budget > 0 {
                footer_budget.saturating_sub(2).max(1)
            } else {
                footer_budget
            };
        status_rows(state, width, status_budget, &input)
    };
    let empty_owned_prompt = owned_session
        && state.status.is_none()
        && state.search.is_none()
        && !state.busy
        && state.input.is_empty()
        && !state.multiline.active()
        && !state.help_open
        && !suggestions
        && state.suggestions.is_empty()
        && state.selected_suggestion.is_none()
        && !state.pending_file_suggestions
        && state.stash.is_none()
        && state.exit.key_name.is_none()
        && !state.vim.enabled
        && state.permission_mode == crate::permissions::PermissionMode::Default
        && toggle_hint(state).is_none();
    if empty_owned_prompt {
        footer.clear();
    }
    let busy_status = if owned_session && state.busy_footer_active() && !suggestions {
        footer.first().cloned()
    } else {
        None
    };
    if busy_status.is_some() {
        footer.remove(0);
    }
    // Compact or replace optional controls only. If an explicit status cannot
    // share a row with the model, keep the two rows already budgeted for them.
    let compact_footer = optional_owned_footer && design::is_compact_width(width);
    if compact_footer {
        footer.clear();
    }
    if optional_owned_footer
        && (state.busy || footer.is_empty())
        && metrics.len() == 1
        && let Some(controls) = permission.clone()
        && let Some(joined) = join_owned_footer_status(controls, &metrics[0], width)
    {
        footer.push(joined);
        metrics.clear();
    }
    if state.status.is_none()
        && state.permission_mode == crate::permissions::PermissionMode::BypassPermissions
        && footer.first().is_some_and(|status| {
            let text = status.to_string();
            (text.trim_start().starts_with("bypass permissions")
                || text.trim_start().starts_with("Bypass"))
                && bypass_needs_separate_row(status, &metrics, width, owned_session)
        })
    {
        footer.remove(0);
    }
    if !suggestions
        && metrics.len() == 1
        && let Some(status) = footer.first_mut()
        && let Some(joined) = if owned_session {
            join_owned_footer_status(status.clone(), &metrics[0], width)
        } else if state.status.is_none() {
            join_compact_footer_status(status.clone(), &metrics[0], width)
        } else {
            join_footer_status(status.clone(), &metrics[0], width)
        }
    {
        *status = joined;
        metrics.clear();
    }
    if owned_session && !metrics.is_empty() {
        for line in &mut metrics {
            align_metadata_right(line, width, &state.theme);
        }
    }
    if optional_owned_footer && !footer.is_empty() && metrics.len() == 1 {
        let controls = permission.unwrap_or_default();
        if let Some(joined) = join_owned_footer_status(controls, &metrics[0], width) {
            *footer.first_mut().expect("footer checked above") = joined;
            metrics.clear();
        }
    }
    let mut spare = available_footer
        .saturating_sub(footer.len() + metrics.len() + usize::from(busy_status.is_some()));
    // A single-line status row must not hand the row it saved to the welcome
    // header: keep the header's budget exactly where the wrapped layout left
    // it.
    if state.chrome && !owned_session && state.show_welcome {
        spare = spare.saturating_sub(wrapped_status_rows);
    }
    let panel_rows = panel.len().min(spare);
    spare -= panel_rows;
    let preview_budget = if state.chrome
        && !owned_session
        && !state.show_welcome
        && !state.transcript.is_empty()
        && !state.multiline.active()
        && !state.help_open
        && state.suggestions.is_empty()
        && state.search.is_none()
    {
        design::transcript_preview_budget(width, spare).min(spare.saturating_sub(2))
    } else {
        0
    };
    let preview = if preview_budget > 0 {
        transcript_preview_rows(state, width, preview_budget)
    } else {
        Vec::new()
    };
    spare = spare.saturating_sub(preview.len());
    let header = if state.chrome && !owned_session && state.show_welcome && spare > 0 {
        chrome_header(state, width, spare)
    } else {
        Vec::new()
    };
    spare = spare.saturating_sub(header.len());
    let top_rule = frame_candidate;
    let frame_offset = if top_rule {
        design::composer_frame_offset(width)
    } else {
        0
    };
    let sections = design::PromptSections {
        preview: preview.len(),
        progress: progress_rows,
        panel: panel_rows,
        header: header.len(),
        editor: input_rows + usize::from(top_rule) * 2,
        footer: footer.len() + metrics.len(),
    }
    .compact_to(limit);
    debug_assert!(
        sections.rows() <= limit,
        "prompt sections overran the surface: {sections:?} > {limit}"
    );
    let preview: Vec<_> = preview.into_iter().take(sections.preview).collect();
    let header: Vec<_> = header.into_iter().take(sections.header).collect();
    let mut lines = Vec::new();
    let header_start = lines.len();
    lines.extend(header);
    let header = header_start..lines.len();
    lines.extend(preview);
    lines.extend(progress.into_iter().take(sections.progress));
    lines.extend(panel.into_iter().take(sections.panel));
    let status_rows = usize::from(busy_status.is_some());
    if let Some(status) = busy_status {
        lines.push(status);
    }
    if top_rule {
        lines.push(chrome_rule(state, width));
    }
    let caret_y_offset = lines.len();
    let prompt_prefix = composer_input_prefix(width, state.chrome);
    let mode = if state.multiline.active() {
        InputMode::Prompt
    } else {
        input_mode(&input)
    };
    let argument_hint = if state.chrome && !state.multiline.active() {
        prompt_argument_hint(&input, &state.command_argument_hints)
    } else {
        None
    };
    let continuation_prefix = composer_continuation_prefix(width, state.chrome);
    let mut caret = None;
    for offset in 0..input_rows {
        let row_index = window + offset;
        let Some(row) = layout.rows.get(row_index) else {
            continue;
        };
        // A wrapped continuation of the same logical line is indented to
        // the prompt body column; legacy's Ink layout does the same, where
        // only the first line of the prompt carries the `>` marker.
        let marker = if row.logical_row == 0 && mode == InputMode::Bash && !prompt_prefix.is_empty()
        {
            if state.chrome {
                format!("{}! ", " ".repeat(design::content_inset(width)))
            } else {
                "! ".to_owned()
            }
        } else if row.logical_row == 0 {
            prompt_prefix.clone()
        } else {
            continuation_prefix.clone()
        };
        let prefix_width = Span::raw(marker.as_str()).width();
        let overflow = if state.chrome && prefix_width >= 2 && row_index != 0 {
            match (
                offset == 0 && window > 0,
                offset + 1 == input_rows && row_index + 1 < layout.rows.len(),
            ) {
                (true, true) => Some("↕"),
                (true, false) => Some("↑"),
                (false, true) => Some("↓"),
                _ => None,
            }
        } else {
            None
        };
        let prefix = if let Some(arrow) = overflow {
            // Keep the indicator inside the measured prompt gutter, including
            // on framed rows where the content inset spans the whole gutter.
            let padding = prefix_width.saturating_sub(Span::raw(arrow).width());
            let inset = design::content_inset(width).min(padding);
            format!(
                "{}{arrow}{}",
                " ".repeat(inset),
                " ".repeat(padding - inset)
            )
        } else if row.first_in_logical_row {
            marker.to_owned()
        } else {
            " ".repeat(prefix_width)
        };
        let should_strip_bash = row.first_in_logical_row && marker.ends_with("! ");
        let prompt_style = if overflow.is_some() {
            dim_style(state)
        } else if should_strip_bash {
            state.theme.style("bashBorder").unwrap_or_default()
        } else if state.chrome && row_index == 0 {
            state
                .theme
                .style("suggestion")
                .unwrap_or_default()
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let body_text = if should_strip_bash {
            row.text.strip_prefix('!').unwrap_or(&row.text)
        } else {
            &row.text
        };
        if row_index == layout.caret_row {
            // `caret_column` is already a display-cell offset inside this
            // wrapped row, so CJK and combining marks land where the
            // terminal draws them rather than where their char counts do.
            let width_before = Span::raw(prefix.as_str()).width()
                + layout
                    .caret_column
                    .saturating_sub(usize::from(should_strip_bash));
            caret = Some((
                (width_before + frame_offset).min(usize::from(width - 1)) as u16,
                (caret_y_offset + offset) as u16,
            ));
        }
        let mut prompt_spans = vec![
            Span::styled(prefix, prompt_style),
            Span::raw(body_text.to_owned()),
        ];
        // Legacy paints the declared `argumentHint` gray after a completed
        // `/name` (`/model  [model]` in the tab-complete frame).
        if let (Some(hint), true) = (argument_hint, row_index + 1 == layout.rows.len()) {
            prompt_spans.push(Span::styled(format!("  {hint}"), dim_style(state)));
        }
        let row = Line::from(prompt_spans);
        lines.push(if top_rule {
            composer_frame_input(
                trim_line_with_style(
                    &row,
                    design::composer_right_edge(width).saturating_sub(frame_offset),
                    ellipsis_style_for(&state.theme),
                ),
                width,
                &state.theme,
            )
        } else {
            row
        });
    }
    if top_rule {
        lines.push(composer_bottom_rule(width, &state.theme));
    }
    if spare > 0
        && !state.help_open
        && !state.multiline.active()
        && let Some(ghost) = state
            .prompt_suggestion
            .as_ref()
            .and_then(|controller| controller.displayable(state.busy))
            .and_then(|suggestion| suggestion.lines().next())
            .filter(|line| !line.is_empty())
    {
        lines.push(Line::from(Span::styled(
            truncate_to_width(ghost, usize::from(width.saturating_sub(1).max(1))),
            dim_style(state).add_modifier(Modifier::ITALIC),
        )));
    }
    lines.extend(footer.into_iter().chain(metrics).take(sections.footer));
    PromptLayout {
        lines,
        caret,
        status_rows,
        header,
    }
}

fn transcript_preview_rows(
    state: &InteractiveState,
    width: u16,
    budget: usize,
) -> Vec<Line<'static>> {
    if budget == 0 {
        return Vec::new();
    }
    let rows = transcript_preview_source_rows(state, width);
    let room = usize::from(width.max(1));
    let take = if rows.len() > budget && budget >= 2 {
        budget - 1
    } else {
        budget
    };
    let start = rows.len().saturating_sub(take);
    let mut lines = Vec::with_capacity(budget);
    if start > 0 && budget >= 2 {
        lines.push(trim_line_with_style(
            &Line::from(Span::styled(
                format!(
                    "  \u{2191} earlier \u{b7} {}",
                    shortcut(state, "app:toggleTranscript", "Global", "ctrl+o")
                ),
                dim_style(state),
            )),
            room,
            ellipsis_style_for(&state.theme),
        ));
    }
    lines.extend(
        rows.into_iter()
            .skip(start)
            .map(|row| trim_line_with_style(&row.line, room, ellipsis_style_for(&state.theme))),
    );
    lines.truncate(budget);
    lines
}

/// The newest transcript rows without turning the prompt into the full reader.
/// Successful tool output is summarized on one row; thinking uses one clipped
/// line. Full details remain available in the expanded transcript.
fn transcript_preview_source_rows(state: &InteractiveState, width: u16) -> Vec<TranscriptRow> {
    let mut rows = Vec::new();
    let room = usize::from(width.max(1));
    // Show the newest transcript-only rows after the last scrollback write.
    // Restored history starts with no scrollback marks in this terminal.
    let entries = &state.transcript;
    let start = entries.len().saturating_sub(12);
    let entries = &entries[start..];
    let after_scrollback = entries
        .iter()
        .rposition(|entry| entry.in_scrollback)
        .map_or(0, |index| index + 1);
    for entry in &entries[after_scrollback..] {
        let mut text = entry.display_text();
        if entry.kind == TranscriptKind::Thinking {
            let marker = entry.kind.marker_for_width(room);
            let body_room = room.saturating_sub(Span::raw(marker).width());
            text = collapsed_reasoning_summary(&text, body_room);
        }
        let styled = styled_markdown_rows(state, entry, &text, width);
        rows.extend(styled.into_iter().map(|row| {
            TranscriptRow::message(
                row,
                matches!(
                    entry.kind,
                    TranscriptKind::Assistant | TranscriptKind::Thinking
                ),
            )
        }));
    }
    rows
}

fn collapsed_reasoning_summary(text: &str, room: usize) -> String {
    let Some(first) = text.lines().next() else {
        return String::new();
    };
    if text.lines().nth(1).is_none() {
        return truncate_to_width(first, room);
    }
    if room == 0 {
        return String::new();
    }
    let clipped = truncate_to_width(first, room.saturating_sub(1));
    let clipped = clipped.strip_suffix('…').unwrap_or(&clipped);
    format!("{clipped}…")
}

/// Running tools are part of the shared design system; see
/// [`design::progress_lines`] for the rail and its budget.
fn progress_lines(state: &InteractiveState, now: Instant, width: u16) -> Vec<Line<'static>> {
    design::progress_lines(state, now, width)
}

/// Keep the request metadata together at the right edge of the status row.
/// A narrow surface keeps the complete metadata on its following row instead
/// of clipping working controls or separating capacity from the model.
pub(super) fn join_footer_status(
    mut left: Line<'static>,
    right: &Line<'static>,
    width: u16,
) -> Option<Line<'static>> {
    let text = right.to_string();
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    // RequestFooter keeps the capacity and identity together as
    // `"<used> <window>  <model> <effort>"`.  The status rail has a
    // different job: controls and the capacity belong on the left, while the
    // model/effort identity stays pinned to the right edge.  Appending the
    // whole pre-aligned footer (the old implementation) made the capacity
    // jump to the right and left a large blank gap after the bypass control.
    let Some((context, identity)) = text.split_once("  ") else {
        return None;
    };
    let context = context.trim_end();
    let identity = identity.trim();
    if context.is_empty() || identity.is_empty() {
        return None;
    }
    let context_width = Span::raw(context).width();
    let identity_width = Span::raw(identity).width();
    let width = usize::from(width);
    // Keep two cells between controls/capacity and capacity/identity.  The
    // second gap is elastic so the identity remains flush with the right edge
    // at every terminal width.
    let minimum = left.width() + 2 + context_width + 2 + identity_width;
    if minimum > width {
        return None;
    }
    let elastic = width - minimum;
    left.spans.push(Span::raw("  "));
    left.spans
        .push(Span::styled(context.to_owned(), right.style));
    left.spans.push(Span::raw(" ".repeat(2 + elastic)));
    left.spans
        .push(Span::styled(identity.to_owned(), right.style));
    Some(left)
}

/// Standalone metadata rows carry padding for the entire terminal. A joined
/// footer owns its spacing, so measure and append the same unpadded spans.
fn footer_metadata(right: &Line<'static>) -> Option<Line<'static>> {
    let visible = |span: &Span<'_>| !span.content.trim().is_empty();
    let first = right.spans.iter().position(visible)?;
    let last = right.spans.iter().rposition(visible)?;
    let mut spans = Vec::with_capacity(last - first + 1);
    for index in first..=last {
        let span = &right.spans[index];
        let mut text = span.content.as_ref();
        if index == first {
            text = text.trim_start();
        }
        if index == last {
            text = text.trim_end();
        }
        spans.push(Span::styled(text.to_owned(), right.style.patch(span.style)));
    }
    Some(Line::from(spans))
}

/// Share one row when the complete controls and model metadata fit. Otherwise
/// the caller keeps the metadata on its own row so a long deployment id is not
/// shortened just to save a footer row.
pub(super) fn join_compact_footer_status(
    mut left: Line<'static>,
    right: &Line<'static>,
    width: u16,
) -> Option<Line<'static>> {
    if let Some(joined) = join_footer_status(left.clone(), right, width) {
        return Some(joined);
    }
    let metadata = footer_metadata(right)?;
    let room = usize::from(width);
    if left.width() + 1 + metadata.width() > room {
        return None;
    }
    left.spans.push(Span::raw(" "));
    left.spans.extend(metadata.spans);
    Some(left)
}

/// Reserve the permission label and the same two-cell gap used by the join
/// before clipping the model. The busy and idle docks share both rails.
pub(super) fn owned_metadata_width(width: u16, controls: Option<&Line<'_>>) -> u16 {
    let Some(controls) = controls.filter(|line| line.width() > 0) else {
        return width;
    };
    let left = design::conversation_rail_inset(width) + controls.width() + 2;
    let room = design::composer_right_edge(width).saturating_sub(left);
    // On tiny surfaces keep space for at least the compact effort ("auto").
    if room < 4 { width } else { room as u16 }
}

pub(super) fn join_owned_footer_status(
    mut left: Line<'static>,
    right: &Line<'static>,
    width: u16,
) -> Option<Line<'static>> {
    let metadata = footer_metadata(right)?;
    let right_edge = design::composer_right_edge(width);
    let leading_space = left
        .to_string()
        .chars()
        .take_while(|character| *character == ' ')
        .count();
    let left_inset = design::conversation_rail_inset(width).saturating_sub(leading_space);
    let left_width = left.width() + left_inset;
    let metadata_width = metadata.width();
    if left_width.saturating_add(metadata_width).saturating_add(2) > right_edge {
        return None;
    }
    left.spans.insert(0, Span::raw(" ".repeat(left_inset)));
    left.spans.push(Span::raw(
        " ".repeat(right_edge - left_width - metadata_width),
    ));
    left.spans.extend(metadata.spans);
    Some(left)
}

#[test]
fn short_prompt_caret_counts_only_a_visible_frame() {
    for height in 1..=4 {
        let _viewport = super::session_viewport::test_viewport(136, height);
        let mut state = InteractiveState::with_history(
            super::HistoryStore::in_memory("short-prompt", None),
            (136, height),
        );
        state.chrome = true;
        state.input.set_text("甲乙Aé中");
        let rendered = render(&state, 136, Instant::now());
        let (column, row) = rendered.caret.expect("visible prompt caret");
        let rows = plain_rows(&rendered.buffer);
        let prompt = &rows[usize::from(row)];
        let (prefix, _) = prompt.split_once("甲乙Aé中").expect("visible draft");
        assert_eq!(usize::from(column), Span::raw(prefix).width() + 8);
    }
}

#[test]
fn prompt_scroll_indicators_fit_the_prefix_at_the_caret() {
    for (width, height) in (1..=5).map(|h| (96, h)).chain([(47, 22), (39, 3), (40, 4)]) {
        let _viewport = super::session_viewport::test_viewport(width, height);
        let mut state = InteractiveState::with_history(
            super::HistoryStore::in_memory("scroll-caret", None),
            (width, height),
        );
        state.chrome = true;
        let columns = super::input_body_columns_for(width, true);
        let full = format!("{}界", "a".repeat(columns - 2));
        let visible = input_line_budget(height);
        state.input.set_text(&full.repeat(visible + 2));
        let gutter = Span::raw(composer_input_prefix(width, true)).width()
            + usize::from(width >= 40 && height >= 4);
        for (row, indicator) in [
            (0, None),
            (visible, Some(if visible == 1 { '↕' } else { '↓' })),
            (visible + 1, (visible == 1).then_some('↑')),
        ] {
            // A shared wrap offset belongs to the preceding line, after 界.
            state.input.set_offset((row + 1) * full.chars().count());
            let rendered = render(&state, width, Instant::now());
            let (column, y) = rendered.caret.expect("visible prompt caret");
            let rows = plain_rows(&rendered.buffer);
            let line = &rows[usize::from(y)];
            let (prefix, _) = line.split_once(&full).expect("complete wide glyph");
            assert_eq!(prefix.chars().find(|c| "↑↓↕".contains(*c)), indicator);
            assert_eq!(Span::raw(prefix).width(), gutter);
            assert_eq!(usize::from(column), gutter + columns);
        }
    }
}

#[test]
fn owned_footer_keeps_rewind_errors_visible_when_metadata_does_not_fit() {
    for (width, height) in [(136, 44), (390, 44), (47, 44), (136, 4)] {
        let _viewport = super::session_viewport::test_viewport(width, height);
        let mut state = InteractiveState::with_history(
            super::HistoryStore::in_memory("rewind-footer", None),
            (width, height),
        );
        state.chrome = true;
        state.identity.model = "synthetic-model".into();
        state.status = Some(format!(
            "Failed to rewind: could not restore {}",
            "目录/".repeat(40)
        ));

        let rows = plain_rows(&render(&state, width, Instant::now()).buffer);
        let status = rows
            .iter()
            .find(|row| row.contains("Failed to rewind:"))
            .unwrap_or_else(|| panic!("{width}x{height}: {rows:?}"));
        assert_eq!(status.ends_with('…'), width != 390, "{rows:?}");
        assert_eq!(status.contains("synthetic-model"), width == 390, "{rows:?}");
        assert_eq!(
            rows.iter().any(|row| row.contains("synthetic-model")),
            height > 4,
            "{rows:?}"
        );
    }
}

pub(in crate::tty) fn align_metadata_right(line: &mut Line<'static>, width: u16, theme: &Theme) {
    let right_edge = design::composer_right_edge(width);
    let left_inset = design::conversation_rail_inset(width);
    let room = right_edge.saturating_sub(left_inset) + 1;
    let clipped = trim_line_with_style(line, room, ellipsis_style_for(theme));
    line.spans = clipped.spans;
    let right_padding = room.saturating_sub(line.width());
    line.spans
        .insert(0, Span::raw(" ".repeat(left_inset + right_padding)));
}

/// Hide the optional bypass badge when it would need a row of its own beside
/// the request metadata. The permission mode itself stays unchanged.
pub(super) fn bypass_needs_separate_row(
    controls: &Line<'static>,
    metrics: &[Line<'static>],
    width: u16,
    owned_session: bool,
) -> bool {
    !metrics.is_empty()
        && (metrics.len() != 1
            || if owned_session {
                join_owned_footer_status(controls.clone(), &metrics[0], width).is_none()
            } else {
                join_compact_footer_status(controls.clone(), &metrics[0], width).is_none()
            })
}

/// The status area is one fixed row: leading label, hint, and the optional
/// right-hand segment (effort, or the multiline position). When the right
/// segment does not fit it is dropped — never wrapped onto a second row. The
/// spinner tip remains its own row when the budget can afford it.
///
/// The second return value is the number of rows this area *used to* spend
/// wrapping the right segment. The welcome header subtracts it so its row
/// budget does not grow when the status row becomes single-line.
fn status_rows(
    state: &InteractiveState,
    width: u16,
    budget: usize,
    input: &str,
) -> (Vec<Line<'static>>, usize) {
    if budget == 0 {
        return (Vec::new(), 0);
    }
    let room = usize::from(width);
    let padding = if state.chrome {
        if super::session_viewport::diagnostics().owned {
            design::conversation_rail_inset(width)
        } else {
            design::composer_outer_inset(width)
        }
    } else {
        0
    };
    let status_room = room.saturating_sub(padding);
    if state.multiline.active() {
        let hint = super::multiline::hint(status_room);
        let (row, _) = state.input.cursor();
        let position = format!("Ln {}/{}", row + 1, state.input.row_count());
        let mut line = Line::from(vec![
            Span::raw(" ".repeat(padding)),
            Span::styled(hint, design::interactive_text(&state.theme)),
        ]);
        let position_width = Span::raw(position.as_str()).width();
        // `chrome_row` keeps two cells of right padding and one gap before the
        // segment, so reserve three columns for the position to land.
        if line.width() + position_width + 3 <= room {
            line = chrome_row(width, line, &[(position, dim_style(state))]);
        }
        return (
            vec![trim_line_with_style(
                &line,
                room,
                ellipsis_style_for(&state.theme),
            )],
            0,
        );
    }
    let mut status = status_line(state, input, status_room, 0);
    if padding > 0 {
        status.spans.insert(0, Span::raw(" ".repeat(padding)));
    }
    let tip = if state.busy_tip_shown() {
        state.spinner_tip.tip()
    } else {
        None
    };
    // Rows the old two-line status area would have occupied with this budget.
    // The welcome header reserves the row the status area would have used
    // inside the header block, as the pre-single-line layout did. With
    // `status_budget = footer_budget - 2` the status area still renders one
    // row in welcome mode, so it is `1`, and `right_dropped` no longer adds a
    // second: the single-line row never wrapped.
    let mut wrapped_rows: usize = 1;
    if wrapped_rows < budget && tip.is_some() {
        wrapped_rows += 1;
    }
    let mut lines = vec![status];
    if lines.len() < budget
        && let Some(tip) = tip
    {
        lines.push(super::spinner_tips::tip_line(tip, room));
    }
    let phantom = wrapped_rows.saturating_sub(lines.len());
    (
        lines
            .into_iter()
            .map(|line| trim_line_with_style(&line, room, ellipsis_style_for(&state.theme)))
            .collect(),
        phantom,
    )
}

/// The transcript screen (`screen === 'transcript'` in `REPL.tsx`): the
/// prompt is replaced by a reading view with a footer, and there is no
/// `caret` — the ScrollBox owns navigation there.
///
/// Legacy's transcript is a full-height `ScrollBox`
/// (`src/components/FullscreenLayout.tsx:361`, `flexGrow={1}`, with the
/// footer in the bottom slot); this port has no alternate screen, so the
/// equivalent is "the tallest erase-and-reprint frame the terminal can
/// hold" — every row but the last, which [`transcript_frame_height`]
/// explains. `ui::viewport_height` reports the same number, and that is the
/// contract [`InlineRenderer::draw`] depends on.
///
/// This affects `Screen::Transcript` only. The prompt frame — progress rows
/// + input rows + status — is untouched, so the inline renderer keeps the
/// scrollback it already printed there.
///
/// The frame's OSC 8 regions are published on the state
/// ([`InteractiveState::set_frame_links`]) from the very `window` rows this
/// function paints, so the paint, the click lookup and the highlight cannot
/// describe different cells: a region is a URL run on a row whose entry kind
/// legacy hyperlinks (assistant / thinking), measured in the cells the row
/// actually occupies.
fn render_transcript(state: &InteractiveState, width: u16, rows: &[TranscriptRow]) -> Rendered {
    let height = transcript_frame_height(state.size.1);
    let area = Rect::new(0, 0, width.max(1), height);
    let mut buffer = Buffer::empty(area);
    let room = usize::from(area.width);
    let total = rows.len();
    // The body budget is the frame minus its header and footer rows.
    let visible = transcript_body_rows(state.size.1);
    // `scroll_offset` counts rows skipped from the top (`scroll:lineDown`
    // advances it), so the window is the next `visible` rows. An offset past
    // the end pins to the last page instead of drawing blanks.
    let start = state.scroll_offset.min(total.saturating_sub(visible));
    let window: Vec<TranscriptRow> = rows
        .iter()
        .skip(start)
        .take(visible)
        .map(|row| row.clipped(room, ellipsis_style_for(&state.theme)))
        .collect();

    let mut lines: Vec<Line<'static>> = Vec::new();
    // Header and footer are chrome: they only survive when the frame has
    // room for them *and* at least one row of conversation. Below that the
    // frame shows content, because on a one-row terminal a row of position
    // text is not worth a row of the transcript, and `ctrl+o` still works
    // without the footer spelling it out.
    let chrome = transcript_has_chrome(height);
    if chrome {
        let mut header = transcript_header(state, start, window.len(), total, room);
        // Leave the actual text of a selected header alone; copy is cell-based.
        if selection::selection_bounds(&state.selection).is_some_and(|(first, _)| first.row > 0) {
            let style = state
                .theme
                .style("suggestion")
                .unwrap_or_default()
                .add_modifier(Modifier::BOLD);
            let badge = "Selected";
            if header.width() + badge.len() + 3 <= room {
                header = chrome_row(width, header, &[(badge.to_owned(), style)]);
            } else {
                header = Line::styled(truncate_to_width(badge, room), style);
            }
        }
        lines.push(header);
    }
    // OSC 8 regions, in the frame coordinates the mouse path uses. The
    // header (when present) owns row 0, so a body row lands one lower.
    // `trim_line_with_style` has already run, so a span that survived it is exactly
    // what is on screen.
    let body_row = usize::from(chrome);
    let mut hyperlinks: Vec<Hyperlink> = Vec::new();
    let mut layouts = vec![CopyLayout::default(); usize::from(height)];
    for (index, row) in window.iter().enumerate() {
        layouts[body_row + index] = row.copy;
        if let Some(bg) = row.line.style.bg {
            buffer.set_style(
                Rect::new(
                    0,
                    (body_row + index) as u16,
                    width.min(design::CONVERSATION_COLUMNS as u16),
                    1,
                ),
                Style::default().bg(bg),
            );
        }
        if !row.linkable {
            continue;
        }
        for (start_col, end_col, url) in hyperlink_runs(&row.line) {
            hyperlinks.push(Hyperlink {
                row: u16::try_from(body_row + index).unwrap_or(u16::MAX),
                start: start_col,
                end: end_col,
                url,
            });
        }
    }
    state.set_frame_links(hyperlinks);
    let find_available =
        !state.transcript.is_empty() && super::transcript_find::has_bar((width, state.size.1));
    let marks = if find_available
        && state.transcript_find.editing().is_none()
        && let Some(hit) = state.transcript_find.hit()
    {
        find_bar::hit_areas(&window, start, body_row, width, hit.start, hit.end)
    } else {
        Vec::new()
    };
    lines.extend(window.into_iter().map(|row| row.line));
    // Pad to the frame's row count. With chrome the footer takes the last
    // row, so the body pads to `height - 1`; without it every row is body.
    let pad_to = usize::from(height).saturating_sub(usize::from(chrome));
    while lines.len() < pad_to {
        lines.push(Line::default());
    }
    if chrome {
        let mut footer = find_bar::footer(state, room, find_available);
        if total > visible
            && state.transcript_find.editing().is_none()
            && state.transcript_find.result().is_none()
        {
            let hint = if start + visible >= total {
                " · Latest"
            } else {
                " · Reading"
            };
            if footer.width() + Span::raw(hint).width() <= room {
                footer.spans.push(Span::styled(
                    hint,
                    state.theme.style("suggestion").unwrap_or_default(),
                ));
            }
        }
        lines.push(footer);
    }
    // The window is capped at the body budget, so the row count above lands
    // on `height` exactly; the truncate is the guard that keeps the frame
    // the height [`InlineRenderer::draw`] erases against regardless.
    debug_assert!(
        lines.len() <= usize::from(height),
        "transcript frame overran {height} rows ({} lines)",
        lines.len()
    );
    lines.truncate(usize::from(height));
    let mut text: Vec<_> = lines.iter().map(Line::to_string).collect();
    Paragraph::new(lines).render(area, &mut buffer);
    let highlight = Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    for area in marks {
        buffer.set_style(area, highlight);
    }
    // Accessibility: stamp the selected cells with the marker the Ink encoder
    // turns into SGR 7 at level 0. The themed selection background is applied
    // later by the paint path and cannot be painted on a monochrome terminal;
    // ratatui's `Cell::set_style` also discards `Style::sub_modifier`, so the
    // marker has to live in `add_modifier` to survive into the Ink frame. It is
    // inert above level 0, which leaves those frames byte-for-byte unchanged.
    //
    // The geometry mirrors `selection::apply_selection_overlay`: clamp to the
    // buffer, and skip each row's unselectable gutter so the marker never
    // spills onto a message marker that copy excludes.
    if let Some((start, end)) = selection::selection_bounds(&state.selection) {
        let marker = Style::default().add_modifier(crate::tty::ink::MONOCHROME_SELECTION_MARKER);
        for row in start.row.max(0)..=end.row.min(i32::from(height) - 1) {
            let col_start = if row == start.row { start.col } else { 0 };
            let col_end = if row == end.row {
                end.col.min(i32::from(width) - 1)
            } else {
                i32::from(width) - 1
            };
            let skip: i32 = layouts
                .get(row as usize)
                .map(|layout| layout.prefix)
                .unwrap_or(0)
                .try_into()
                .unwrap_or(i32::MAX);
            let lo = col_start.max(skip).max(0);
            if col_end < lo {
                continue;
            }
            let cells: Vec<u16> = row_cells(&buffer, row as u16)
                .filter_map(|(column, _, cell_width)| {
                    let cell_end = i32::from(column) + cell_width as i32;
                    (i32::from(column) <= col_end && cell_end > lo).then_some(column)
                })
                .collect();
            for column in cells {
                if let Some(cell) = buffer.cell_mut((column, row as u16)) {
                    cell.set_style(marker);
                }
            }
        }
    }
    if chrome {
        // Paragraph clips the header and footer without the body's ellipsis.
        for y in [0, height - 1] {
            text[usize::from(y)] = row_cells(&buffer, y)
                .map(|(_, cell, _)| cell.symbol())
                .collect::<String>()
                .trim_end()
                .to_owned();
        }
    }
    state
        .frame_copy
        .replace(Some(super::copy_layout::CopyFrame {
            rows: text,
            layouts,
        }));
    Rendered::new(buffer, None)
}

/// The transcript's first row: where in the conversation you are, rather
/// than the bare message count this renderer used to print over blanks.
fn transcript_header(
    state: &InteractiveState,
    start: usize,
    shown: usize,
    total: usize,
    room: usize,
) -> Line<'static> {
    let suffix = if state.show_all_in_transcript {
        " (all)"
    } else {
        ""
    };
    // The transcript body starts at column 0; the header must share that
    // gutter or "Conversation" appears to float two columns to the left.
    let indent = 0;
    let pad = "";
    let dim = dim_style(state);
    if total == 0 {
        let count = format!("{} message(s) shown{suffix}", state.history.len());
        let classes = design::ViewportClass::from_width(u16::try_from(room).unwrap_or(u16::MAX));
        if state.chrome
            && classes != design::ViewportClass::Compact
            && indent + "Conversation".len() + 3 + count.len() <= room
        {
            return Line::from(vec![
                Span::raw(pad),
                Span::styled(
                    "Conversation",
                    design::message_marker(&state.theme, design::MessageRole::Assistant)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  ·  {count}"), dim),
            ]);
        }
        return Line::styled(truncate_to_width(&format!("{pad}{count}"), room), dim);
    }
    if shown == 0 {
        let text = format!("{pad}no rows to show ({total} total){suffix}");
        return Line::styled(truncate_to_width(&text, room), dim);
    }
    let (from, to) = (start + 1, start + shown);
    let range = format!("rows {from}-{to} of {total}{suffix}");
    let compact = format!("rows {from}-{to}/{total}{suffix}");
    let narrowest = format!("{to}/{total}");
    let classes = design::ViewportClass::from_width(u16::try_from(room).unwrap_or(u16::MAX));
    if state.chrome && classes != design::ViewportClass::Compact {
        let used = indent + "Conversation".len() + 3 + range.len();
        if used <= room {
            return Line::from(vec![
                Span::raw(pad),
                Span::styled(
                    "Conversation",
                    design::message_marker(&state.theme, design::MessageRole::Assistant)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  ·  {range}"), dim),
            ]);
        }
    }
    if indent + range.len() <= room {
        Line::styled(format!("{pad}{range}"), dim)
    } else if indent + compact.len() <= room {
        Line::styled(format!("{pad}{compact}"), dim)
    } else if indent + narrowest.len() <= room {
        Line::styled(format!("{pad}{narrowest}"), dim)
    } else {
        Line::styled(truncate_to_width(&narrowest, room), dim)
    }
}

/// Hang `metadata` off the right edge of the first body row.
///
/// The one-column gap is mandatory, so a row that cannot also hold the label
/// simply shows no metadata. That is the narrow-frame contract: metadata is
/// optional chrome, never a reason to wrap or to push a second row.
fn attach_right_metadata(rows: &mut [TranscriptRow], metadata: &str, room: usize, dim: Style) {
    let Some(first) = rows.first_mut() else {
        return;
    };
    let metadata_width = Span::raw(metadata).width();
    let body_width = first.line.width();
    if body_width + 1 + metadata_width > room {
        return;
    }
    let gap = room.saturating_sub(body_width + metadata_width);
    first.line.spans.push(Span::raw(" ".repeat(gap)));
    first
        .line
        .spans
        .push(Span::styled(metadata.to_owned(), dim));
}

/// The entries the transcript screen shows, oldest first.
///
/// When the host has reported conversation turns ([`InteractiveState::
/// push_transcript`]) those are used verbatim. Otherwise the view falls back
/// to the session's own prompt history — also what `history.len()` used to
/// count — so a host that has not wired the transcript still shows real text
/// rather than blank rows.
///
/// Only the newest [`MAX_TRANSCRIPT_SOURCE_ENTRIES`] are materialised in
/// the collapsed view: the renderer wraps what it returns on every frame,
/// so an uncapped source would make scrolling cost the size of the whole
/// session.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn transcript_entries(state: &InteractiveState) -> Vec<TranscriptEntry> {
    transcript_entries_with(state, false)
}

/// [`transcript_entries`] with the collapse cap lifted and available history text pastes expanded for ctrl+e.
///
/// Legacy computes `shouldTruncate = isTranscriptMode && !showAll`, so
/// `showAllInTranscript` shows the whole retained session, not merely the
/// rows the compact view kept. The port used to apply the 100-entry cap in
/// both modes, which made ctrl+e a no-op on any session longer than that
/// while the header still said `(all)`.
pub fn transcript_entries_with(state: &InteractiveState, show_all: bool) -> Vec<TranscriptEntry> {
    if !state.transcript.is_empty() {
        // Already oldest-first; only the newest N are in scope when the
        // compact view is showing.
        let start = if show_all {
            0
        } else {
            state
                .transcript
                .len()
                .saturating_sub(MAX_TRANSCRIPT_SOURCE_ENTRIES)
        };
        return state.transcript[start..].to_vec();
    }
    // `history` is newest-first, so its first N entries are the newest N;
    // walking them backwards puts them on screen oldest-first.
    let entries = state.history.entries();
    let newest_first = if show_all {
        entries.len()
    } else {
        entries.len().min(MAX_TRANSCRIPT_SOURCE_ENTRIES)
    };
    entries[..newest_first]
        .iter()
        .rev()
        .map(|entry| {
            if show_all {
                TranscriptEntry::user(super::prompt_editor::expand_history_text(
                    &entry.display,
                    &entry.pasted_contents,
                ))
            } else {
                TranscriptEntry::user(&entry.display)
            }
        })
        .collect()
}

/// Render one assistant body or the currently visible part of a thinking body.
/// List markers and quote bars inherit the body style, while the role marker has
/// its own style. Both styles determine the reusable transcript rows.
fn styled_markdown_rows(
    state: &InteractiveState,
    entry: &TranscriptEntry,
    text: &str,
    width: u16,
) -> Vec<MessageRow> {
    if entry.kind == TranscriptKind::User {
        return messages::plain_copy_rows(entry, &state.theme, usize::from(width), false);
    }
    let (marker, body) = if entry.kind == TranscriptKind::Assistant {
        (
            design::message_marker(&state.theme, design::MessageRole::Assistant),
            Style::default(),
        )
    } else if entry.kind == TranscriptKind::Thinking {
        (
            design::message_marker(&state.theme, design::MessageRole::Thinking),
            entry.body_style(&state.theme),
        )
    } else {
        (
            entry.marker_style(&state.theme),
            entry.body_style(&state.theme),
        )
    };
    let render = || match entry.kind {
        TranscriptKind::Assistant => messages::assistant_themed_rows(text, width, &state.theme),
        _ => messages::markdown_copy_rows(
            text,
            usize::from(width),
            entry.kind.marker(),
            marker,
            body,
            &state.theme,
        ),
    };
    if state.screen == Screen::Transcript {
        state.transcript_cache.rows(
            text,
            entry.kind,
            width,
            marker,
            body,
            state.theme.name,
            render,
        )
    } else {
        render()
    }
}

/// Wrap every transcript entry into viewport rows, honoring
/// `show_all_in_transcript` (collapsed mode drops tool results, keeps only
/// the first line of a thinking block, and caps the source at
/// [`MAX_TRANSCRIPT_SOURCE_ENTRIES`], the way legacy's
/// `MAX_MESSAGES_TO_SHOW_IN_TRANSCRIPT_MODE` filter does; ctrl+e removes
/// that cap).
///
/// Assistant and thinking entries can render Markdown. User prompts are
/// always literal text, even when they contain Markdown delimiters.
pub fn transcript_rows(state: &InteractiveState, width: u16) -> Vec<Line<'static>> {
    transcript_rows_with(state, width, state.show_all_in_transcript)
}

/// [`transcript_rows`] with the collapse filter supplied directly. The
/// `v` handoff dumps every row — legacy's `v` renders `deferredMessages`,
/// not the collapsed view (`REPL.tsx:4369`) — so it passes `true` even
/// while the screen is showing the compact form.
pub(super) fn transcript_rows_with(
    state: &InteractiveState,
    width: u16,
    show_all: bool,
) -> Vec<Line<'static>> {
    transcript_rows_tagged(state, width, show_all)
        .into_iter()
        .map(|row| row.line)
        .collect()
}

/// [`transcript_rows_with`] plus, per row, whether it is a body row whose
/// printed URLs legacy would wrap in OSC 8.
///
/// Legacy's links reach the screen two ways (`src/ink/Ansi.tsx:21-137`,
/// `markdown.ts:141-161`): an assistant/thinking block goes through
/// `createHyperlink`, and pre-formatted ANSI text keeps the links the
/// `Ansi` parser found. Only the first is reachable here — `markdown.rs`
/// prints a link's href as its text and drops the href — so the flag is set
/// for assistant/thinking rows and cleared for user prompts, tool rows and
/// system notices, which legacy never hyperlinks.
pub(super) fn transcript_rows_tagged(
    state: &InteractiveState,
    width: u16,
    show_all: bool,
) -> Vec<TranscriptRow> {
    layout_transcript(state, width, show_all, |_| {})
}

/// Map the top of a manually scrolled page to its entry, logical line and
/// display column. A terminal resize can add many rows before that passage.
pub(super) fn reflow_transcript_top(
    state: &InteractiveState,
    top: usize,
    new_width: u16,
    new_visible: usize,
) -> (usize, usize) {
    fn positions(rows: &[TranscriptRow]) -> impl Iterator<Item = (usize, usize)> + '_ {
        let (mut line, mut column) = (0, 0);
        rows.iter().enumerate().map(move |(index, row)| {
            match row.copy.before {
                RowBreak::Hard if index > 0 => {
                    line += 1;
                    column = 0;
                }
                RowBreak::Soft(gap) => column += gap,
                _ => {}
            }
            let start = (line, column);
            column += row.line.width().saturating_sub(row.copy.prefix);
            start
        })
    }

    let mut starts = Vec::new();
    let old = layout_transcript(state, state.size.0, state.show_all_in_transcript, |row| {
        starts.push(row);
    });
    let old_max = old.len().saturating_sub(transcript_body_rows(state.size.1));
    let top = top.min(old_max);
    let entry = starts.partition_point(|&r| r <= top).saturating_sub(1);
    let anchor = starts
        .get(entry)
        .and_then(|&first| positions(old.get(first..=top)?).last());
    drop(old);
    starts.clear();
    let new = layout_transcript(state, new_width, state.show_all_in_transcript, |row| {
        starts.push(row);
    });
    let total = new.len();
    let max = total.saturating_sub(new_visible);
    if top == old_max && !state.transcript_find.holds_position() {
        return (max, total);
    }
    let Some((anchor, &first)) = anchor.zip(starts.get(entry)) else {
        return (0, total);
    };
    let end = starts.get(entry + 1).copied().unwrap_or(total);
    let preceding = positions(&new[first..end])
        .take_while(|pos| *pos <= anchor)
        .count();
    ((first + preceding.saturating_sub(1)).min(max), total)
}

fn layout_transcript(
    state: &InteractiveState,
    width: u16,
    show_all: bool,
    mut entry_start: impl FnMut(usize),
) -> Vec<TranscriptRow> {
    if state.screen == Screen::Transcript {
        state
            .transcript_cache
            .set_session(state.session_id.as_deref());
    }
    let room = width as usize;
    let mut rows = Vec::new();
    let entries = if show_all && !state.transcript.is_empty() {
        std::borrow::Cow::Borrowed(state.transcript.as_slice())
    } else {
        let entries = transcript_entries_with(state, show_all);
        std::borrow::Cow::Owned(if show_all {
            entries
        } else {
            super::group_agent_tool_uses(entries)
        })
    };
    let tool_results: std::collections::HashMap<&str, bool> = entries
        .iter()
        .filter_map(|entry| {
            (entry.kind == TranscriptKind::ToolResult)
                .then_some(entry.id.as_deref())
                .flatten()
                .map(|id| (id, !entry.error))
        })
        .collect();
    let mut previous_visible = None;
    // Metadata is a label on the assistant block, not a banner above every
    // reply: emit it only when the timestamp/model actually changes, and hang
    // it off the body's first row when it fits.
    let mut last_metadata: Option<String> = None;
    let mut seen_assistant = false;
    for entry in entries.iter() {
        entry_start(rows.len());
        if entry.kind == TranscriptKind::ToolResult && entry.created_file.is_some() {
            rows.extend(
                tool_activity::result_copy_rows(entry, width, &state.theme, show_all)
                    .into_iter()
                    .map(|row| TranscriptRow::message(row, false)),
            );
            continue;
        }
        if state.chrome
            && previous_visible
                .is_some_and(|previous| design::needs_block_gap(previous, entry.kind))
            && rows.last().is_some_and(|row| row.line.width() != 0)
        {
            rows.push(TranscriptRow::hard(Line::default(), false, 0));
        }
        previous_visible = Some(entry.kind);
        // `createHyperlink` runs on the assistant/thinking markdown path,
        // never on a user prompt or a tool row.
        let linkable = matches!(
            entry.kind,
            TranscriptKind::Assistant | TranscriptKind::Thinking
        );
        // Legacy's `MessageRow.tsx:269` shows `<MessageTimestamp />` and
        // `<MessageModel />` as one right-aligned run. Repeat it only when it
        // changes, and attach that run to the body's first row rather than
        // spending a row above every reply. If the row cannot hold it the
        // metadata is dropped, not wrapped.
        let metadata = if entry.kind == TranscriptKind::Assistant && !entry.text.trim().is_empty() {
            let current = entry.model.clone().filter(|model| !model.trim().is_empty());
            let changed = !seen_assistant || current != last_metadata;
            last_metadata = current.clone();
            seen_assistant = true;
            if changed { current } else { None }
        } else {
            None
        };
        // A grouped Agent row is a block, not a paragraph: every line after
        // the header already carries `AgentProgressLine`'s tree gutter and
        // its `Box paddingLeft={3}` indent. Generic wrapping would strip the
        // leading space a continuation row needs (wrap_words drops the
        // whitespace that leads a line), landing the tree one column left of
        // legacy's. The lines are emitted as-is; `trim_line` at render time
        // still caps an over-wide one.
        if entry.kind == TranscriptKind::GroupedToolUse {
            let marker = entry.kind.marker_for_width(room);
            let pad = " ".repeat(Span::raw(marker).width());
            let marker_style = design::message_marker(&state.theme, design::MessageRole::Tool);
            for (index, line) in entry.display_text().split('\n').enumerate() {
                let prefix = if index == 0 {
                    marker.to_owned()
                } else {
                    pad.clone()
                };
                let skip = Span::raw(prefix.as_str()).width();
                rows.push(TranscriptRow::hard(
                    Line::from(vec![
                        Span::styled(prefix, marker_style),
                        Span::styled(line.to_owned(), entry.body_style(&state.theme)),
                    ]),
                    linkable,
                    skip,
                ));
            }
            continue;
        }
        let mut reasoning_text = entry.text.clone();
        if entry.kind == TranscriptKind::Thinking && !show_all {
            let marker = entry.kind.marker_for_width(room);
            reasoning_text = collapsed_reasoning_summary(
                &reasoning_text,
                room.saturating_sub(Span::raw(marker).width()),
            );
        }
        let message = match entry.kind {
            TranscriptKind::Assistant => Some(entry.text.as_str()),
            TranscriptKind::Thinking if markdown::has_markdown_syntax(&reasoning_text) => {
                Some(reasoning_text.as_str())
            }
            _ => None,
        };
        if let Some(text) = message {
            let mut body: Vec<_> = styled_markdown_rows(state, entry, text, width)
                .into_iter()
                .map(|row| TranscriptRow::message(row, linkable))
                .collect();
            if let Some(metadata) = metadata {
                attach_right_metadata(
                    &mut body,
                    &metadata,
                    design::conversation_width(room),
                    dim_style(state),
                );
            }
            rows.extend(body);
            continue;
        }
        if entry.kind == TranscriptKind::ToolUse {
            let call = tool_activity::Call::new(entry);
            let failed = entry
                .id
                .as_deref()
                .and_then(|id| tool_results.get(id).map(|success| !success))
                .or_else(|| entry.error.then_some(true));
            let call_rows = if show_all {
                tool_activity::expanded_call_rows(entry, width, &state.theme, failed)
            } else {
                call.copy_rows(width, &state.theme, failed)
            };
            rows.extend(
                call_rows
                    .into_iter()
                    .map(|row| TranscriptRow::message(row, false)),
            );
            let indent = if room >= 8 { 4 } else { 0 };
            let body_room = design::conversation_width(room)
                .saturating_sub(indent)
                .max(1);
            if let Some(diff_rows) = entry.edit_diff_styled(body_room, &state.theme) {
                for diff in diff_rows {
                    let mut spans = vec![Span::raw(" ".repeat(indent))];
                    spans.extend(diff.spans);
                    rows.push(TranscriptRow::hard(
                        Line::from(spans).style(diff.style),
                        false,
                        indent,
                    ));
                }
            }
            continue;
        }
        if entry.kind == TranscriptKind::ToolResult {
            rows.extend(
                tool_activity::result_copy_rows(entry, width, &state.theme, show_all)
                    .into_iter()
                    .map(|row| TranscriptRow::message(row, false)),
            );
            continue;
        }
        if entry.kind == TranscriptKind::User {
            let message = messages::plain_copy_rows(entry, &state.theme, room, show_all);
            if message.is_empty() {
                continue;
            }
            rows.extend(
                message
                    .into_iter()
                    .map(|row| TranscriptRow::message(row, linkable)),
            );
            continue;
        }
        let mut text = entry.display_text();
        // A blank row is dropped for every kind except a system notice,
        // which may be an intentional spacer — matching `push_transcript`,
        // which stores exactly those and nothing else blank.
        if text.trim().is_empty() && entry.kind != TranscriptKind::System {
            continue;
        }
        let marker = entry.kind.marker_for_width(room);
        let marker_width = Span::raw(marker).width();
        let pad = " ".repeat(marker_width);
        let body_room = room.saturating_sub(marker_width).max(1);
        if !show_all && entry.kind == TranscriptKind::Thinking {
            text = collapsed_reasoning_summary(&text, body_room);
        }
        let marker_style = match entry.kind {
            TranscriptKind::Assistant => {
                design::message_marker(&state.theme, design::MessageRole::Assistant)
            }
            TranscriptKind::ToolUse => design::tool_marker(
                &state.theme,
                entry
                    .id
                    .as_deref()
                    .and_then(|id| tool_results.get(id).copied())
                    .or_else(|| entry.error.then_some(false)),
            ),
            TranscriptKind::Thinking => {
                design::message_marker(&state.theme, design::MessageRole::Thinking)
            }
            _ => entry.marker_style(&state.theme),
        };
        // A blank system notice is a spacer: emit one row rather than
        // silently swallowing it, so the view matches what was stored.
        if text.trim().is_empty() {
            rows.push(TranscriptRow::hard(
                Line::from(vec![Span::styled(marker.to_owned(), marker_style)]),
                linkable,
                marker_width,
            ));
            continue;
        }
        let body_style = match entry.kind {
            TranscriptKind::ToolUse => design::primary_text(&state.theme),
            _ => entry.body_style(&state.theme),
        };
        // `AssistantToolUseMessage.tsx:200` renders the tool name in its own
        // `<Text bold>` box with the `(summary)` as a sibling, so the two
        // halves of `Bash(ls -la)` carry different styles. The boundary is
        // the name's byte length, because `display_text` puts the name
        // first — and only the row that starts at byte 0 of the entry can
        // straddle it.
        let name_end = match (entry.kind, entry.tool.as_deref()) {
            (TranscriptKind::ToolUse, Some(name)) if text.starts_with(name) => Some(name.len()),
            _ => None,
        };
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut first = true;
        for paragraph in text.split('\n') {
            for (chunk, before) in wrap_words(paragraph, body_room) {
                let prefix = if first { marker } else { &pad };
                let mut spans = vec![Span::styled(prefix.to_owned(), marker_style)];
                match (first && entry.kind == TranscriptKind::ToolUse).then_some(name_end) {
                    // The whole row is still inside the tool name.
                    Some(Some(end)) if end >= chunk.len() => {
                        spans.push(Span::styled(chunk, bold));
                    }
                    // The name ends mid-row: name bold, `(summary)` plain.
                    Some(Some(end)) => {
                        spans.push(Span::styled(chunk[..end].to_owned(), bold));
                        spans.push(Span::styled(chunk[end..].to_owned(), body_style));
                    }
                    _ => spans.push(Span::styled(chunk, body_style)),
                }
                rows.push(TranscriptRow {
                    line: Line::from(spans),
                    linkable,
                    copy: CopyLayout {
                        prefix: marker_width,
                        suffix: 0,
                        before,
                    },
                });
                first = false;
            }
        }
        // Wrap the patch inside the call's gutter, not at the full terminal width.
        if let Some(diff_rows) = entry.edit_diff_styled(body_room, &state.theme) {
            for diff_row in diff_rows {
                let mut spans = vec![Span::styled(pad.clone(), marker_style)];
                spans.extend(diff_row.spans);
                rows.push(TranscriptRow::hard(
                    Line::from(spans).style(diff_row.style),
                    linkable,
                    marker_width,
                ));
            }
        }
    }
    rows
}

/// Greedy word wrap, linear in the length of `text`.
///
/// A word wider than `room` is split across rows instead of being clipped:
/// `wrapText` (`src/ink/wrap-text.ts:54-60`) calls `wrapAnsi` with
/// `hard: true`, so Ink breaks an unbreakable token — a long path or URL —
/// at the column boundary. Emitting it whole left the tail to
/// [`trim_line_with_style`], which replaces the rest of the row with `…`; that is a
/// truncation, not the wrap legacy draws.
///
/// Whitespace *runs* between words are preserved (`1\tconst` keeps its
/// indent after wrapping); only the run a line actually breaks at is
/// consumed, and a continuation line never starts with stray spaces.
fn wrap_words(mut text: &str, room: usize) -> Vec<(String, RowBreak)> {
    let mut lines = Vec::new();
    if room == 0 {
        return lines;
    }
    let mut current = String::new();
    let mut used = 0;
    let mut before = RowBreak::Hard;
    while let Some(start) = text.find(|ch| ch != ' ') {
        let (gap, rest) = text.split_at(start);
        let (word, remainder) = rest.split_at(rest.find(' ').unwrap_or(rest.len()));
        text = remainder;
        let word_width = Span::raw(word).width();
        if !current.is_empty() {
            if used + gap.len() + word_width <= room {
                current.push_str(gap);
                used += gap.len();
            } else {
                lines.push((std::mem::take(&mut current), before));
                before = RowBreak::Soft(gap.len());
                used = 0;
            }
        }
        if used + word_width <= room {
            current.push_str(word);
            used += word_width;
            continue;
        }
        for glyph in Span::raw(word).styled_graphemes(Style::default()) {
            let width = Span::raw(glyph.symbol).width();
            let (symbol, width) = if width > room {
                ("…", 1)
            } else {
                (glyph.symbol, width)
            };
            if used + width > room {
                lines.push((std::mem::take(&mut current), before));
                before = RowBreak::Soft(0);
                used = 0;
            }
            current.push_str(symbol);
            used += width;
        }
    }
    lines.push((current, before));
    lines
}

/// The truncation ellipsis is secondary text, so it paints the theme's `subtle`
/// token instead of a hardcoded colour. Callers with no theme (the text-only
/// width probe) pass [`Style::default`] directly rather than reaching for the
/// process theme.
fn ellipsis_style_for(theme: &crate::tty::theme::Theme) -> Style {
    theme.style("subtle").unwrap_or_default()
}

/// Cut a line to `room` display columns, adding an ellipsis in `ellipsis` style
/// when it had to drop anything. Handles wide characters correctly by measuring
/// actual display width rather than character count.
pub(super) fn trim_line_with_style(line: &Line<'_>, room: usize, ellipsis: Style) -> Line<'static> {
    let copy = |spans: &[Span<'_>]| -> Vec<Span<'static>> {
        spans
            .iter()
            .map(|span| Span::styled(span.content.clone().into_owned(), span.style))
            .collect()
    };
    if line.width() <= room {
        return Line::from(copy(&line.spans)).style(line.style);
    }
    if room == 0 {
        return Line::default();
    }
    let mut used = 0usize;
    let mut kept: Vec<Span<'static>> = Vec::new();
    let mut exhausted = false;
    for span in &line.spans {
        let mut text = String::new();
        for grapheme in span.styled_graphemes(line.style) {
            let width = Span::raw(grapheme.symbol).width();
            if used + width >= room {
                exhausted = true;
                break;
            }
            used += width;
            text.push_str(grapheme.symbol);
        }
        if !text.is_empty() {
            kept.push(Span::styled(text, span.style));
        }
        if exhausted {
            break;
        }
    }
    kept.push(Span::styled("\u{2026}", ellipsis));
    Line::from(kept).style(line.style)
}

/// The URL runs of one rendered row, in CELL columns: `(start, end, url)`.
///
/// This is the producer half of the OSC 8 channel. Legacy never scans for
/// URLs to link — `createHyperlink` wraps the href it was handed and prints
/// the same URL as the text (`hyperlink.ts:24-39`), so what a supporting
/// terminal shows is an already-rendered URL run turned into a link. That is
/// the only shape reachable here: `markdown.rs` flattens `[label](url)` to
/// `url` (its documented no-OSC8 fallback) and drops the href, and ANSI
/// markup never reaches this frame as a string, so a label that differs
/// from its target cannot be recovered. The run grammar and the trailing
/// punctuation trimming are [`selection::find_plain_text_url_at`]'s, the
/// same function the click fallback uses, so the painted span and the
/// clickable span cannot disagree.
pub(super) fn hyperlink_runs(line: &Line<'_>) -> Vec<(u16, u16, String)> {
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    if text.len() < "http://".len() {
        return Vec::new();
    }
    let mut runs = Vec::new();
    let mut start = 0;
    while let Some(offset) = scheme_offset(&text[start..]) {
        let anchor = start + offset;
        let column = Span::raw(&text[..anchor]).width();
        if let Some(url) = selection::find_plain_text_url_at(std::slice::from_ref(&text), column, 0)
        {
            start = anchor + url.len();
            let column = u16::try_from(column).unwrap_or(u16::MAX);
            let width = u16::try_from(url.len()).unwrap_or(u16::MAX);
            runs.push((column, column.saturating_add(width), url));
        } else {
            start = anchor + 1;
        }
    }
    runs
}

/// Byte offset of the first `(?:https?|file)://` anchor in `text`:
/// `find_scheme_anchor` (`selection.rs:591-596`) is private there, and the
/// answer has to be the same set of schemes or an anchor the click lookup
/// accepts would never be painted.
fn scheme_offset(text: &str) -> Option<usize> {
    ["https://", "http://", "file://"]
        .iter()
        .filter_map(|scheme| text.find(scheme))
        .min()
}

/// `useShortcutDisplay`: the footer prints the user-overridden binding when
/// one exists, falling back to the caller's literal otherwise.
///
/// `pub(super)` because [`super::turn_frame_for`] needs it too: the band's
/// copy of the footer has to resolve the same key the viewport paints, or the
/// two rows would disagree whenever a user rebinds `chat:cancel`.
pub(super) fn shortcut(
    state: &InteractiveState,
    action: &str,
    context: &str,
    fallback: &str,
) -> String {
    super::keybindings::get_shortcut_display(action, context, fallback, &state.bindings)
}

/// Keep a wrapped caret inside the visible prompt window. Both the row
/// count and the caret row are visual rows, so the window scrolls within a
/// single logical line exactly as it does between logical lines.
fn window_start(total_rows: usize, caret_row: usize, input_rows: usize) -> usize {
    if total_rows <= input_rows {
        return 0;
    }
    let max_start = total_rows - input_rows;
    caret_row
        .saturating_sub(input_rows.saturating_sub(1))
        .min(max_start)
}

/// The legacy frame table's length, from `SPINNER_FRAMES.length`
/// (`src/components/Spinner.tsx:41` folds 6 characters into 12 frames).
///
/// Load-bearing, not a note: it is the array length in
/// [`spinner_frames_for`]'s return type and the modulo in [`spinner`], so a
/// fold edited to 11 or 13 entries stops compiling rather than silently
/// changing the cycle.
pub(super) const SPINNER_FRAMES_LEN: usize = 12;

/// Which platform `spinner_characters_for` should branch on. A parameter and not
/// a `cfg!` so the three legacy branches are all testable on this one box —
/// the same reason [`shortcut`] takes the binding table rather than reading a
/// global.
pub(super) fn spinner_characters_for(platform: &str, term: Option<&str>) -> [&'static str; 6] {
    // `getDefaultCharacters` (`src/components/Spinner/utils.ts:4-11`). Ghostty
    // substitutes `*` for `✽` at the END of the list; win32/linux put `*` third
    // and keep `✽`; darwin has no `*` at all. Three distinct tables.
    match (term, platform) {
        (Some("xterm-ghostty"), _) => ["·", "✢", "✳", "✶", "✻", "*"],
        (_, "darwin") => ["·", "✢", "✳", "✶", "✻", "✽"],
        _ => ["·", "✢", "*", "✶", "✻", "✽"],
    }
}

/// The 12-entry frame table for `platform` with `TERM` = `term`:
/// `[...chars, ...[...chars].reverse()]`
/// (`src/components/Spinner.tsx:41`, duplicated verbatim at
/// `Spinner/SpinnerGlyph.tsx:7`).
///
/// The result reads the same forwards and backwards, but it is NOT the 11-entry
/// fold a palindrome usually implies: `chars ++ reverse(chars)` re-emits both
/// extreme glyphs, so the LAST character shows at indices 5 and 6 and the FIRST
/// at 0 and 11. Length is 12, which is what `SPINNER_FRAMES.length` divides by
/// at `Spinner.tsx:530`. Writing it as `chars ++ chars[0..5].rev()` would be a
/// cleaner-looking 11-entry fold and would be wrong.
pub(super) fn spinner_frames_for(
    platform: &str,
    term: Option<&str>,
) -> [&'static str; SPINNER_FRAMES_LEN] {
    let chars = spinner_characters_for(platform, term);
    [
        chars[0], chars[1], chars[2], chars[3], chars[4], chars[5], chars[5], chars[4], chars[3],
        chars[2], chars[1], chars[0],
    ]
}

/// The frame table for `TERM` on this Windows-only port (the win32 table).
///
/// `TERM` is read once and kept, because that is what legacy does:
/// `getDefaultCharacters()` is called at module scope (`Spinner.tsx:40`,
/// `SpinnerGlyph.tsx:6`), so `process.env.TERM` is sampled when the module
/// loads and a later change to the environment cannot swap the glyph set mid
/// session. `OnceLock` is the tree's existing precedent for that
/// (`api.rs:376`, `agents.rs:3167`).
fn spinner_frames() -> &'static [&'static str; SPINNER_FRAMES_LEN] {
    static FRAMES: std::sync::OnceLock<[&'static str; SPINNER_FRAMES_LEN]> =
        std::sync::OnceLock::new();
    FRAMES.get_or_init(|| spinner_frames_for("win32", std::env::var("TERM").ok().as_deref()))
}

/// The busy footer's glyph for `frame`.
///
/// `frame` is what the callers have always passed: a counter advanced one per
/// repaint ([`InputEvent::Tick`] for the viewport, [`TurnFrame::advance`] for
/// the band), indexed modulo the table's length — the shape of legacy's
/// `SPINNER_FRAMES[frame % SPINNER_FRAMES.length]` (`SpinnerGlyph.tsx:56`).
///
/// What is NOT applied is legacy's `/ 120` on elapsed time
/// (`Spinner.tsx:530`, `SpinnerAnimationRow.tsx:131`), because the port's
/// counter advances every 200 ms and 200 is not a multiple of 120. That choice
/// is not left as an assertion in a comment: it is computed and pinned by
/// `the_tick_cadence_cannot_reproduce_legacies_frame_order`, so the numbers
/// cannot rot away from what they describe.
pub(super) fn spinner(frame: usize) -> &'static str {
    let frames = spinner_frames();
    frames[frame % frames.len()]
}

/// `getSpinnerVerbs()` (`src/constants/spinnerVerbs.ts:3-13`): the generated
/// 187-entry table, extended or replaced by `settings.spinnerVerbs`.
///
/// Legacy's schema (`src/utils/settings/types.ts:702-710`) is
/// `{ mode: 'append' | 'replace', verbs: string[] }`, and every branch of
/// `getSpinnerVerbs` falls back to the defaults when the override yields
/// nothing — including `mode: 'replace'` with an empty list, which is why an
/// empty override cannot silence the footer.
pub(super) fn spinner_verbs_from_settings(settings: &serde_json::Value) -> Vec<String> {
    let defaults = || {
        super::spinner_verbs::SPINNER_VERBS
            .iter()
            .map(|verb| (*verb).to_owned())
            .collect::<Vec<_>>()
    };
    let Some(config) = settings.get("spinnerVerbs") else {
        return defaults();
    };
    // `if (!config) return SPINNER_VERBS` — a null/false/absent value.
    if config.is_null() {
        return defaults();
    }
    let verbs = config
        .get("verbs")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // `SpinnerAnimationRow` renders `message` verbatim, and legacy's list holds
    // only the verb; the `…` is appended at `Spinner.tsx:170`. A caller-supplied
    // verb that already ends in one must not print two.
    let trim_ellipsis = |verb: &str| verb.trim_end_matches('…').trim().to_owned();
    match config.get("mode").and_then(|value| value.as_str()) {
        // `config.verbs.length > 0 ? config.verbs : SPINNER_VERBS`
        Some("replace") if !verbs.is_empty() => {
            verbs.iter().map(|verb| trim_ellipsis(verb)).collect()
        }
        Some("replace") => defaults(),
        // `[...SPINNER_VERBS, ...config.verbs]` — append is the only other
        // mode the schema admits, and zod rejects anything else, so a typo'd
        // mode behaves like append rather than dropping the user's verbs.
        _ => {
            let mut all = defaults();
            all.extend(verbs.iter().map(|verb| trim_ellipsis(verb)));
            all
        }
    }
}

/// `sample(getSpinnerVerbs())` (`Spinner.tsx:166`), i.e. one verb chosen
/// uniformly at random per spinner mount. Legacy uses lodash `sample` over
/// `Math.random`; this uses `getrandom` — the crate the rest of the tree
/// reaches for (`api.rs:1512`, `auth.rs:522`) — and falls back to index 0 if
/// the OS source is unavailable, because a footer with a verb beats a footer
/// that panicked. Returns an empty `String` only for an empty pool, which
/// [`spinner_verbs_from_settings`] makes unreachable.
pub(super) fn sample_spinner_verb(pool: &[String]) -> String {
    if pool.is_empty() {
        return String::new();
    }
    let index = match getrandom::u32() {
        Ok(value) => usize::try_from(value).unwrap_or(usize::MAX) % pool.len(),
        Err(_) => 0,
    };
    pool[index].clone()
}

/// The spinner and the verb sampled when this turn started.
pub(super) fn busy_footer_text(frame: usize, verb: &str) -> String {
    format!("{} {}…", spinner(frame), verb.trim_end_matches('…'))
}

/// The palette's `inactive` role — the port of legacy's `dimColor`.
///
/// `src/ink.ts:37` makes every `<Text>` in the app a `ThemedText`, and
/// `ThemedText.tsx:104` resolves `dimColor` to `theme.inactive as Color`. So
/// every dim row legacy paints follows the theme; before this helper, every dim
/// row in this module pinned one palette's grey.
///
/// The support level is still applied downstream at [`ansi_at`], so on a
/// 16-colour terminal `inactive` prints as the palette's own `ansi:` spelling
/// and on a monochrome terminal as nothing at all. The theme picks the colour,
/// the ladder picks the bytes — the two axes `theme.rs`'s header separates, and
/// `theme_colours_still_follow_the_support_level_after_wiring` pins.
fn dim_style(state: &InteractiveState) -> Style {
    state.theme.style("inactive").unwrap_or_default()
}

// -----------------------------------------------------------------------
// The `ctrl+T` panel (`expandedView`)
// -----------------------------------------------------------------------

/// Rows the expanded panel occupies this frame, or `None` when nothing is
/// expanded.
///
/// This is the ONE computation of the panel, called by [`render`] to draw
/// it and by [`super::ui::viewport_height`] to reserve its rows. If they
/// disagreed, `InlineRenderer::draw` would erase a different number of rows
/// than it printed — the failure mode [`help_menu_lines`]' doc block
/// describes at length, and the reason that function has the same shape.
///
/// ## Where legacy puts it
///
/// Two placements, one list:
/// * busy — `Spinner.tsx:282-286` draws it **inside the spinner block**,
///   under the animation row and above the prompt;
/// * idle — `REPL.tsx:4662-4664` draws it in `bottom`, above the prompt.
///
/// Both are "directly above the prompt" in this port's flat viewport, which
/// is where [`render`] splices these rows. The busy case is also reachable
/// through the live band, but the band paints a *replacement* for the frame
/// the loop just erased, and the panel is not part of it — see the note on
/// [`Self::panel_paints_in_band`].
///
/// ## The empty case
///
/// Legacy hides the whole panel when the expanded list has no items:
/// `tasksV2 && tasksV2.length > 0` (`Spinner.tsx:284`) and
/// `hasRunningTeammates` for the tree (`:282`), plus `TaskListV2`'s own
/// early return on an empty list. `expandedView` is left alone, so the next
/// `ctrl+T` still advances the cycle — the state and the drawing disagree
/// on purpose, exactly as legacy does.
pub fn panel_lines(state: &InteractiveState) -> Option<Vec<Line<'static>>> {
    match state.expanded_view {
        super::ExpandedView::None => None,
        super::ExpandedView::Tasks if !state.todos.is_empty() => {
            Some(task_list_rows(state, &state.todos))
        }
        super::ExpandedView::Teammates if !state.teammates.is_empty() => {
            Some(teammate_tree_rows(state, &state.teammates))
        }
        _ => None,
    }
}

/// `TaskListV2` (`src/components/TaskListV2.tsx`).
///
/// Every text detail below is that file's:
/// * icon per status — `✔` / `◼` / `◻` (`figures.tick`,
///   `squareSmallFilled`, `squareSmall`), the completed one in `success`
///   and the in-progress one in `claude`;
/// * in-progress subject is BOLD, completed is struck through, and both
///   completed and blocked are dim;
/// * ` (@owner)` when the terminal is at least 60 columns
///   (`TaskItem`'s `columns >= 60 && task.owner && ownerActive` — the
///   `ownerActive` half needs the teammate registry, which a `TodoRow` does
///   not carry, so owner is shown whenever it is set);
/// * ` › blocked by #1, #2` for unresolved blockers, sorted numerically;
/// * when the list is truncated, ` … +N in progress, M pending, K completed`
///   with only the non-zero buckets, and the visible slice is
///   recently-completed → in-progress → pending → older-completed.
///
/// The truncation budget is legacy's: `rows <= 10 ? 0 : min(10, max(3, rows - 14))`.
/// Zero means "no rows at all", which legacy treats as "render nothing" —
/// the panel then still occupies the frame (legacy's `<Box>` is there), so
/// this returns an empty vector rather than `None`: the caller's height
/// arithmetic must stay honest either way.
fn task_list_rows(state: &InteractiveState, todos: &[super::TodoRow]) -> Vec<Line<'static>> {
    use crate::tools::TaskStatus;

    let rows = usize::from(state.size.1);
    let max_display = if rows <= 10 {
        0
    } else {
        10.min(3.max(rows.saturating_sub(14)))
    };
    if max_display == 0 {
        return Vec::new();
    }

    let unresolved: Vec<&str> = todos
        .iter()
        .filter(|todo| todo.status != TaskStatus::Completed)
        .map(|todo| todo.id.as_str())
        .collect();
    let (visible, hidden): (Vec<&super::TodoRow>, Vec<&super::TodoRow>) =
        if todos.len() > max_display {
            // Stable partition in legacy's priority order. `recently
            // completed` (a 30 s TTL) needs wall-clock history this port
            // does not keep, so completed tasks fall in id order into the
            // `older completed` bucket — the one difference from legacy's
            // slice, and it can only reorder two completed tasks.
            let mut prioritized: Vec<&super::TodoRow> = Vec::with_capacity(todos.len());
            prioritized.extend(
                todos
                    .iter()
                    .filter(|todo| todo.status == TaskStatus::InProgress),
            );
            prioritized.extend(
                todos
                    .iter()
                    .filter(|todo| todo.status == TaskStatus::Pending),
            );
            prioritized.extend(
                todos
                    .iter()
                    .filter(|todo| todo.status == TaskStatus::Completed),
            );
            let hidden = prioritized.split_off(max_display);
            (prioritized, hidden)
        } else {
            (todos.iter().collect(), Vec::new())
        };

    let dim = dim_style(state);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for todo in &visible {
        let (icon, icon_style) = match todo.status {
            TaskStatus::Completed => ("\u{2714}", state.theme.style("success").unwrap_or_default()),
            TaskStatus::InProgress => ("\u{25fc}", state.theme.style("claude").unwrap_or_default()),
            TaskStatus::Pending => ("\u{25fb}", Style::default()),
        };
        let blocked = todo
            .blocked_by
            .iter()
            .any(|id| unresolved.iter().any(|open| open == id));
        let subject_style = if todo.status == TaskStatus::Completed {
            dim.add_modifier(Modifier::CROSSED_OUT)
        } else if todo.status == TaskStatus::InProgress && !blocked {
            Style::default().add_modifier(Modifier::BOLD)
        } else if blocked {
            dim
        } else {
            Style::default()
        };
        let mut spans = vec![
            Span::styled(format!("  {icon} "), icon_style),
            Span::styled(todo.subject.clone(), subject_style),
        ];
        if state.size.0 >= 60 {
            if let Some(owner) = &todo.owner {
                spans.push(Span::styled(format!(" (@{owner})"), dim));
            }
        }
        if blocked {
            let mut blockers: Vec<&str> = todo
                .blocked_by
                .iter()
                .filter(|id| unresolved.iter().any(|open| *open == id.as_str()))
                .map(String::as_str)
                .collect();
            blockers.sort_by_key(|id| id.parse::<i64>().unwrap_or(i64::MAX));
            let listed = blockers
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", ");
            spans.push(Span::styled(format!(" \u{203a} blocked by {listed}"), dim));
        }
        lines.push(Line::from(spans));
    }

    if !hidden.is_empty() {
        let count = |status: TaskStatus| hidden.iter().filter(|todo| todo.status == status).count();
        let mut parts = Vec::new();
        for (status, label) in [
            (TaskStatus::InProgress, "in progress"),
            (TaskStatus::Pending, "pending"),
            (TaskStatus::Completed, "completed"),
        ] {
            let n = count(status);
            if n > 0 {
                parts.push(format!("{n} {label}"));
            }
        }
        if !parts.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  \u{2026} +{}", parts.join(", ")),
                dim,
            )));
        }
    }
    lines
}

/// `TeammateSpinnerTree` (`src/components/Spinner/TeammateSpinnerTree.tsx`)
/// plus `TeammateSpinnerLine`.
///
/// Legacy draws a `team-lead` row and one `@name` row per teammate under a
/// box-drawing tree. The characters are that file's: `┌─` for the first
/// branch, `├─` in the middle, `└─` for `isLast`. No row is highlighted here
/// — highlighting belongs to `viewSelectionMode`, which this port does not
/// implement — so the `╒═`/`╞═`/`╘═` variants are deliberately not emitted.
fn teammate_tree_rows(
    state: &InteractiveState,
    teammates: &[super::TeammateRow],
) -> Vec<Line<'static>> {
    let dim = dim_style(state);
    let mut lines: Vec<Line<'static>> = Vec::new();
    // `TeammateSpinnerTree`'s leader row. It is always present when the
    // tree is drawn, and its verb/idle text is the *leader's* state, which
    // the teammate rows cannot speak for; the port prints the plain name.
    lines.push(Line::from(vec![
        Span::styled("   \u{250c}\u{2500} ", dim),
        Span::styled(
            "team-lead",
            state
                .theme
                .style("cyan_FOR_SUBAGENTS_ONLY")
                .unwrap_or_else(|| Style::default().add_modifier(Modifier::BOLD)),
        ),
    ]));
    let last = teammates.len().saturating_sub(1);
    for (index, teammate) in teammates.iter().enumerate() {
        let branch = if index == last {
            "\u{2514}\u{2500} "
        } else {
            "\u{251c}\u{2500} "
        };
        let status = if teammate.stopping {
            "[stopping]".to_owned()
        } else if teammate.idle {
            "Idle".to_owned()
        } else {
            match &teammate.activity {
                Some(activity) if !activity.is_empty() => {
                    if activity.ends_with('\u{2026}') {
                        activity.clone()
                    } else {
                        format!("{activity}\u{2026}")
                    }
                }
                _ => state.spinner_verb.clone(),
            }
        };
        lines.push(Line::from(vec![
            Span::styled(format!("   {branch}"), dim),
            Span::styled(format!("@{}", teammate.agent_name), Style::default()),
            Span::styled(format!(": {status}"), dim),
        ]));
    }
    lines
}

/// Whether the expanded panel is part of the live band's paint.
///
/// It is not, and the answer is deliberate rather than an oversight:
/// [`super::ui::render`] erases the panel's rows at submit
/// (`renderer.clear()` vacates exactly the viewport it printed), the band
/// then owns those rows for the duration of the turn, and its budget is
/// spent on the status row, the running-tool rows and the tip. Adding a
/// multi-row panel to that budget would starve the spinner — the one thing
/// the band exists to show while the loop is blocked. Legacy can afford the
/// panel there because Ink re-lays-out the whole tree; this port has no
/// alternate screen and a fixed erase budget.
///
/// So while busy the panel is not painted, and it reappears the moment the
/// turn ends. Recorded as a deliberate divergence in `NOTES.md`.
#[allow(dead_code)]
fn panel_paints_in_band() -> bool {
    false
}

/// The footer's `ctrl+T` hint: `getSpinnerHintParts`'
/// `KeyboardShortcutHint { shortcut: todosShortcut, action: toggleAction }`
/// (`PromptInputFooterLeftSide.tsx:484-510`).
///
/// The action word is the three-state cycle, and the two-state variant when
/// no teammate is running:
///
/// | `has_teammates` | none | tasks | teammates |
/// |---|---|---|---|
/// | yes | `show tasks` | `show teammates` | `hide` |
/// | no | `show tasks` | `hide tasks` | `hide tasks` |
///
/// (`case 'teammates'` cannot be reached without teammates, but legacy
/// maps it through the `else` branch's ternary and this port keeps that.)
///
/// The hint is shown only when `hasTaskItems || hasTeammates`
/// (`:505`); with neither, the footer prints nothing about `ctrl+T`.
/// Legacy's `hasTaskItems` is `tasksV2 !== undefined && tasksV2.length > 0`,
/// whose Rust analogue is a non-empty [`InteractiveState::todos`].
pub fn toggle_hint(state: &InteractiveState) -> Option<String> {
    let show = !state.todos.is_empty() || state.has_teammates;
    if !show {
        return None;
    }
    let action = super::toggle_action(state.expanded_view, state.has_teammates);
    let shortcut = shortcut(state, "app:toggleTodos", "Global", "ctrl+t");
    Some(format!("{shortcut} to {action}"))
}

/// The `toggleAction` word `getSpinnerHintParts` computes
/// (`PromptInputFooterLeftSide.tsx:484-497`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn toggle_action(view: super::ExpandedView, has_teammates: bool) -> &'static str {
    super::toggle_action(view, has_teammates)
}

/// `PromptInputFooterSuggestions.tsx:105-110`: the inline footer shows
/// `Math.min(6, Math.max(1, rows - 3))` rows — one at a time when the
/// terminal is too short for the prompt plus a list, six on a tall one.
/// Overlay mode's fixed five (`OVERLAY_MAX_ITEMS`) is the fullscreen
/// picker, which this port draws as its own screen rather than a footer.
pub fn suggestion_footer_visible(state: &InteractiveState) -> usize {
    // Legacy's `PromptInputFooterSuggestions.tsx:224` shows the autocomplete
    // list up to 6 rows in a full terminal. At typical 24-40 row terminals,
    // the footer budget is `terminal_height - 3` (progress + input + status).
    // Clamp to [1, 6] so a 1-row terminal still shows the dismiss hint.
    usize::from(state.size.1.saturating_sub(3)).clamp(1, 6)
}

/// The idle footer row for the live suggestion list: as many rows as
/// [`suggestion_footer_visible`] allows, then the hidden remainder as
/// `… N more`. `None` when there is nothing to suggest, so the other
/// footer arms stay reachable.
pub fn suggestion_footer_text(state: &InteractiveState) -> Option<String> {
    if state.suggestions.is_empty() {
        return None;
    }
    let visible = suggestion_footer_visible(state);
    let listed = state
        .suggestions
        .iter()
        .take(visible)
        .map(|suggestion| match suggestion.kind {
            SuggestionKind::File => format!("+ {}", suggestion.display_text),
            SuggestionKind::Command => suggestion.display_text.clone(),
        })
        .collect::<Vec<_>>()
        .join("  ");
    let more = state.suggestions.len().saturating_sub(visible);
    let mut text = listed;
    if more > 0 {
        text.push_str(&format!("  … {more} more"));
    }
    text.push_str("   (Tab to complete)");
    Some(text)
}

/// Whether the footer is currently the legacy multi-row autocomplete menu
/// (`PromptInputFooterSuggestions.tsx:224`) rather than the one-line hint.
///
/// The composer remains mounted during a turn, so its command completion does
/// too. A modal, reverse search or exit hint still owns the footer.
fn suggestion_menu_active(state: &InteractiveState) -> bool {
    !state.suggestions.is_empty()
        && state.search.is_none()
        && state.status.is_none()
        && state.exit.key_name.is_none()
        && state.stash.is_none()
}

/// The command's `argumentHint` for the prompt row (`PromptInput`'s gray
/// hint after a completed `/name`). The value comes from the
/// `DiscoveredCommand` rows the completion refresh recorded in
/// [`InteractiveState::command_argument_hints`], so the declaration lives
/// in `command_registry::builtin_argument_hint` and there is no second
/// table here. A command with no declared hint (or the declared empty
/// string, `/rewind`) renders none — legacy gates the hint on truthiness.
fn prompt_argument_hint(
    input: &str,
    hints: &std::collections::HashMap<String, Option<&'static str>>,
) -> Option<&'static str> {
    // `useTypeahead.tsx:748-754`: the hint is set only for a command token
    // followed by exactly one space. A bare `/model` has no hint until the
    // user types the separator.
    let trimmed = input.strip_suffix(' ')?;
    if trimmed.ends_with(' ') || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let name = trimmed.strip_prefix('/')?;
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    hints
        .get(name)
        .copied()
        .flatten()
        .filter(|hint| !hint.is_empty())
}

/// Window around the selected autocomplete row. Narrow frames keep the
/// focus marker and name; descriptions use the second column when it fits.
fn suggestion_menu_lines(
    state: &InteractiveState,
    width: u16,
    budget: usize,
) -> Vec<Line<'static>> {
    let visible = suggestion_footer_visible(state).min(budget);
    let total = state.suggestions.len();
    let start = state
        .selected_suggestion
        .map(|index| (index + 1).saturating_sub(visible))
        .unwrap_or(0)
        .min(total.saturating_sub(visible));
    let content_width = usize::from(width);
    // `PromptInputFooterSuggestions`: `maxColumnWidth = max(displayText)+5`
    // capped at 40% of the terminal, so long skills widen the column.
    let name_column = state
        .suggestions
        .iter()
        .map(|suggestion| Span::raw(suggestion.display_text.as_str()).width() + 5)
        .max()
        .unwrap_or(24)
        .max(24)
        .min((content_width * 2 / 5).max(8));
    state
        .suggestions
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(index, suggestion)| {
            let selected = state.selected_suggestion == Some(index);
            let gutter = match (content_width, selected) {
                (1, false) => "",
                (1..=11, true) => ">",
                (2..=11, false) => " ",
                (_, true) => "› ",
                (_, false) => "  ",
            };
            let name = match suggestion.kind {
                SuggestionKind::Command => suggestion.display_text.clone(),
                SuggestionKind::File => format!("+ {}", suggestion.display_text),
            };
            let name_style = if selected {
                state.theme.style("suggestion").unwrap_or_default()
            } else {
                Style::default()
            };
            if content_width < 30 || suggestion.description.trim().is_empty() {
                return Line::from(Span::styled(
                    format!(
                        "{gutter}{}",
                        truncate_to_width(
                            &name,
                            content_width.saturating_sub(Span::raw(gutter).width())
                        )
                    ),
                    name_style,
                ));
            }
            let name = truncate_to_width(&name, name_column - 1);
            let padding = name_column - Span::raw(name.as_str()).width();
            let name_span =
                Span::styled(format!("{gutter}{name}{}", " ".repeat(padding)), name_style);
            // `PromptInputFooter.tsx` reserves one padding cell on each
            // side; the name column already carries the two-cell marker.
            // Without the right padding the description runs two columns
            // farther than codeness and truncates at a different glyph.
            let room = content_width.saturating_sub(4 + name_column).max(1);
            let description = truncate_to_width(
                &suggestion
                    .description
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                room,
            );
            Line::from(vec![
                name_span,
                Span::styled(
                    description,
                    if selected {
                        state.theme.style("suggestion").unwrap_or_default()
                    } else {
                        dim_style(state)
                    },
                ),
            ])
        })
        .collect()
}

/// One chrome row: `left` padded to the full terminal width, with the
/// optional right-hand segments right-aligned inside it.
fn chrome_row(width: u16, left: Line<'static>, segments: &[(String, Style)]) -> Line<'static> {
    let content = usize::from(width);
    // `PromptInputFooter.tsx:139` pads the row by two on BOTH sides; the
    // right padding applies to the notification column too.
    let right_edge = content.saturating_sub(2);
    let segment_text = segments
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let segment_width = Span::raw(segment_text.as_str()).width();
    let used = left.width();
    let mut spans = left.spans;
    if used > content {
        return Line::from(spans);
    }
    let segments_fit = !segments.is_empty()
        && segment_width > 0
        && used < right_edge.saturating_sub(segment_width);
    if segments_fit {
        spans.push(Span::raw(" ".repeat(right_edge - used - segment_width)));
        for (index, (text, style)) in segments.iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(text.clone(), *style));
        }
        spans.push(Span::raw(" ".repeat(content - right_edge)));
    } else {
        spans.push(Span::raw(" ".repeat(content - used)));
    }
    Line::from(spans)
}

fn chrome_header(state: &InteractiveState, width: u16, budget: usize) -> Vec<Line<'static>> {
    let editing_overlay = state.help_open
        || state.multiline.active()
        || state.search.is_some()
        || !state.suggestions.is_empty()
        || (state.vim.enabled && state.vim.mode == super::vim::VimMode::Normal);
    // Four rows is exactly the title, model, project and optional action row.
    // At that exact fit the action row would leave no breathing room in a
    // seven-row terminal, so keep the core identity and withhold the hint until
    // a fifth row is genuinely available. The same rule applies when the
    // session has no credential: a project tip or `Start` hint is not the next
    // action, and the status row already carries the one sign-in prompt.
    let credential_missing = credential_warning(state).is_some();
    let budget = if editing_overlay || credential_missing || budget == 4 {
        budget.min(3)
    } else {
        budget
    };
    if super::session_viewport::diagnostics().owned {
        let room = width.saturating_sub(4).min(104).max(1);
        let dim = state.theme.style("inactive").unwrap_or_default();
        let primary = state.theme.style("text").unwrap_or_default();
        let model = if credential_missing {
            "Not selected".to_owned()
        } else {
            super::request_footer::footer_model_label(state.identity.concrete_model())
        };
        let brand = state
            .theme
            .style("claude")
            .unwrap_or_default()
            .add_modifier(Modifier::BOLD);
        let title = format!(
            "{} · ",
            super::main_header::title(env!("CARGO_PKG_VERSION"))
        );
        let title = truncate_to_width(&title, usize::from(room));
        let model_room = usize::from(room).saturating_sub(Span::raw(title.as_str()).width());
        let first = Line::from(vec![
            Span::styled(title, brand),
            Span::styled(
                super::main_header::elide_middle(&model, model_room),
                primary.add_modifier(Modifier::BOLD),
            ),
        ]);
        let mut rows = vec![first];
        if rows.len() < budget {
            let cwd = super::clean_multiline_text(&state.project).replace(['\n', '\t'], " ");
            let label = if room >= 24 { "in " } else { "" };
            let path_room = usize::from(room).saturating_sub(Span::raw(label).width());
            rows.push(Line::from(vec![
                Span::styled(label, dim),
                Span::styled(super::main_header::truncate_path(&cwd, path_room), primary),
            ]));
        }
        return rows;
    }
    let data = super::logo_full::FullLogoData {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        cwd: state.project.clone(),
        // The header names the deployment the user selected. The tier word
        // fills the secondary ` · ` slot only while it is free: a provider or
        // subscription label takes precedence, which keeps the two-column
        // welcome layout from flipping to stacked when a tier is added.
        // A missing credential means there is no selected model either; the
        // placeholder capability label (`Balance`) would read as a real model
        // beside the credential prompt.
        model: if credential_missing {
            "Not selected".to_owned()
        } else {
            state.identity.header_model_display()
        },
        billing: if state.identity.billing.is_empty() {
            state
                .identity
                .tier_hint()
                .map_or_else(String::new, str::to_owned)
        } else {
            state.identity.billing.clone()
        },
        agent: state.identity.agent.clone(),
        git_branch: state.git_branch.clone(),
        git_modified_count: state.git_modified_count,
        tips: if state.show_full_logo && budget >= 4 {
            state
                .welcome_tips
                .iter()
                .filter(|tip| {
                    !tip.trim_start().starts_with('/')
                        || !crate::commands::slash_disable_slash_commands()
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        },
        submit_key: if budget >= 4 && state.show_shortcut_hint {
            submit_key(state)
        } else {
            None
        },
        ..Default::default()
    };
    super::logo_full::rows(&data, width, budget, &state.theme)
}

pub(super) fn session_header_rows(state: &InteractiveState, width: u16) -> Vec<Line<'static>> {
    let mut rows = super::main_header::session_header_rows(
        env!("CARGO_PKG_VERSION"),
        "",
        None,
        &state.project,
        width,
        &state.theme,
    );
    if let (Some(branch), Some(project)) = (state.git_branch.as_deref(), rows.get_mut(1)) {
        let badge = super::main_header::git_badge(branch, state.git_modified_count);
        *project = chrome_row(width, project.clone(), &[(badge, dim_style(state))]);
    }
    rows
}

/// Retain the startup header's styles when committing it after the first submit.
pub(super) fn header_rows(state: &InteractiveState, now: Instant) -> Vec<Line<'static>> {
    let width = state.size.0.max(1);
    let layout = prompt_layout(state, width, now);
    layout
        .lines
        .into_iter()
        .skip(layout.header.start)
        .take(layout.header.len())
        .collect()
}

/// A quiet upper separator for the composer.
fn chrome_rule(state: &InteractiveState, width: u16) -> Line<'static> {
    composer_separator(width, &state.theme)
}

pub(in crate::tty) fn composer_separator(width: u16, theme: &super::theme::Theme) -> Line<'static> {
    if width >= 40 {
        let style = theme
            .style("promptBorder")
            .unwrap_or_default()
            .add_modifier(Modifier::DIM);
        return Line::from(vec![
            Span::raw(" ".repeat(design::composer_outer_inset(width))),
            Span::styled("╭", style),
            Span::styled(
                "─".repeat(
                    usize::from(width).saturating_sub(2 * design::composer_outer_inset(width) + 2),
                ),
                style,
            ),
            Span::styled("╮", style),
        ]);
    }
    let inset = design::content_inset(width);
    Line::from(Span::styled(
        format!(
            "{}{}",
            " ".repeat(inset),
            "─".repeat(usize::from(width).saturating_sub(inset * 2))
        ),
        theme
            .style("promptBorder")
            .unwrap_or_default()
            .add_modifier(Modifier::DIM),
    ))
}

pub(in crate::tty) fn composer_bottom_rule(
    width: u16,
    theme: &super::theme::Theme,
) -> Line<'static> {
    if width < 40 {
        return composer_separator(width, theme);
    }
    let border = theme
        .style("promptBorder")
        .unwrap_or_default()
        .add_modifier(Modifier::DIM);
    let rule_width = usize::from(width).saturating_sub(2 * design::composer_outer_inset(width) + 2);
    let mut spans = vec![
        Span::raw(" ".repeat(design::composer_outer_inset(width))),
        Span::styled("╰", border),
        Span::styled("─".repeat(rule_width), border),
    ];
    spans.push(Span::styled("╯", border));
    Line::from(spans)
}

pub(in crate::tty) fn composer_frame_input(
    mut line: Line<'static>,
    width: u16,
    theme: &super::theme::Theme,
) -> Line<'static> {
    let border = theme
        .style("promptBorder")
        .unwrap_or_default()
        .add_modifier(Modifier::DIM);
    line.spans.insert(
        0,
        Span::raw(" ".repeat(design::composer_outer_inset(width))),
    );
    line.spans.insert(1, Span::styled("│", border));
    let right_edge = design::composer_right_edge(width);
    line = trim_line_with_style(
        &line,
        right_edge.saturating_add(2),
        ellipsis_style_for(theme),
    );
    let padding = right_edge.saturating_sub(line.width());
    if padding > 0 {
        line.spans.push(Span::raw(" ".repeat(padding)));
    }
    line.spans.push(Span::styled("│", border));
    line
}

/// The MCP list footer is one column left of the pane body in codeness's
/// `Manage MCP servers` frame. The list itself is painted into the same
/// indented pane, so move only its final row back by one cell.
fn unindent_last_row(mut rendered: Rendered, width: u16) -> Rendered {
    let Some(y) = rendered.buffer.area.height.checked_sub(1) else {
        return rendered;
    };
    let width = width.max(1);
    for x in 1..width {
        let source = rendered.buffer.cell(Position::new(x + 1, y)).cloned();
        let target = rendered.buffer.cell_mut(Position::new(x, y));
        if let (Some(cell), Some(target)) = (source, target) {
            *target = cell;
        }
    }
    if let Some(last) = rendered.buffer.cell_mut(Position::new(width - 1, y)) {
        *last = Default::default();
    }
    rendered
}

fn submit_key(state: &InteractiveState) -> Option<String> {
    use super::keybindings::{self, ResolveResult};
    let contexts = ["Global", "Chat"];
    for binding in state.user_bindings.iter().rev() {
        let [key] = binding.chord.as_slice() else {
            continue;
        };
        if binding.action.as_deref() == Some("chat:submit")
            && binding
                .context
                .as_deref()
                .is_some_and(|c| contexts.contains(&c))
            && matches!(keybindings::resolve_key(key, &contexts, &state.user_bindings), ResolveResult::Match(a) if a == "chat:submit")
        {
            return Some(keybindings::chord_to_string(&binding.chord));
        }
    }
    (state.user_bindings.is_empty()
        || matches!(
            keybindings::resolve_key(
                &keybindings::parse_keystroke("enter"),
                &contexts,
                &state.user_bindings
            ),
            ResolveResult::None
        ))
    .then(|| "Enter".to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusSeverity {
    Neutral,
    Warning,
    Error,
}

/// The startup credential warning (`rust/tty.rs` sets it once when the host
/// resolves no credential). It is rendered as one command-first prompt rather
/// than a status line that can crowd the whole message off a narrow terminal.
const CREDENTIAL_WARNING: &str = "No credential configured";

fn credential_warning(state: &InteractiveState) -> Option<&str> {
    state
        .status
        .as_deref()
        .filter(|status| status.trim_start().starts_with(CREDENTIAL_WARNING))
}

/// The widest credential prompt that fits `room`, in priority order: the
/// explanation first, then the two commands, then the commands alone. A narrow
/// terminal loses the prose before it loses `/login` and `/provider`.
fn credential_prompt(status: &str, room: usize) -> String {
    use ratatui::text::Span;
    let full = status.trim();
    // A near fit keeps the whole sentence shape; `/provider` ends at column 50
    // in the canonical warning, so below 51 (the command plus the ellipsis
    // cell) the compact arm is used instead of truncating the second command.
    const PROVIDER_END: usize = 51;
    if Span::raw(full).width() > room && room >= PROVIDER_END {
        return truncate_to_width(full, room);
    }
    let candidates = [
        full.to_owned(),
        format!("{CREDENTIAL_WARNING} \u{b7} /login or /provider"),
        "Run /login or /provider to sign in".to_owned(),
        "/login or /provider".to_owned(),
        "/login \u{b7} /provider".to_owned(),
        "/login /provider".to_owned(),
        "/login".to_owned(),
    ];
    for candidate in candidates {
        if Span::raw(candidate.as_str()).width() <= room {
            return candidate;
        }
    }
    truncate_to_width(full, room)
}

/// Classify the status row's message by the shape the CLI actually emits.
///
/// The renderer receives a single untyped string, so the words are the only
/// severity channel available. Keep this broader than a handful of exact
/// prefixes: failures also arrive as `Could not …`, `Model picker failed`,
/// `Permissions dialog unavailable`, and `Found N keybinding errors`, none of
/// which should keep the interactive accent used for ordinary notices.
fn status_severity(status: &str) -> StatusSeverity {
    let text = status.trim_start().to_ascii_lowercase();
    let prefix_error = [
        "error",
        "failed",
        "failure",
        "cannot",
        "can't",
        "could not",
        "unable to",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix));
    let embedded_error = [
        " failed",
        " error",
        " unavailable",
        " invalid ",
        " not saved",
        " timed out",
        " rejected",
        " denied",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    if prefix_error || embedded_error {
        return StatusSeverity::Error;
    }
    if text.starts_with("warning")
        || text.starts_with("interrupting")
        || text.contains("interrupted")
        || text.contains("request cancelled")
        || text.contains("queue full")
        || text.contains("already queued")
    {
        return StatusSeverity::Warning;
    }
    StatusSeverity::Neutral
}

/// Status messages carry severity without widening every setter's signature.
/// Failures render in the error role and recoverable interruptions or
/// rejected queue operations in the warning role; ordinary notices keep the
/// neutral suggestion colour.
fn status_style(state: &InteractiveState, status: &str) -> Style {
    let role = match status_severity(status) {
        StatusSeverity::Error => "error",
        StatusSeverity::Warning => "warning",
        StatusSeverity::Neutral => "suggestion",
    };
    state.theme.style(role).unwrap_or_default()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn status_line(state: &InteractiveState, input: &str, room: usize, right: usize) -> Line<'static> {
    status_line_with_hint(state, input, room, right, true)
}

fn status_line_with_hint(
    state: &InteractiveState,
    input: &str,
    room: usize,
    right: usize,
    show_shortcut_hint: bool,
) -> Line<'static> {
    if let Some(search) = &state.search {
        // `HistorySearchInput.tsx`: the label swaps to `no matching prompt:`
        // on `historyFailedMatch` — the only feedback a miss ever gave.
        let label = if search.failed {
            "no matching prompt: "
        } else {
            "search prompts: "
        };
        return Line::from(vec![
            Span::styled(
                label,
                state
                    .theme
                    .style(if search.failed { "error" } else { "permission" })
                    .unwrap_or_default(),
            ),
            Span::styled(
                format!("{}: ", search.query),
                state.theme.style("suggestion").unwrap_or_default(),
            ),
            Span::raw(search.current().unwrap_or("").to_owned()),
        ]);
    }
    if let Some(status) = &state.status {
        if credential_warning(state).is_some() {
            return Line::from(Span::styled(
                credential_prompt(status, room),
                status_style(state, status),
            ));
        }
        let mut line = Line::from(Span::styled(status.clone(), status_style(state, status)));
        let help = " · F1 for shortcuts";
        if status == super::CLIPBOARD_RECOVERY_NOTICE
            && show_shortcut_hint
            && state.show_shortcut_hint
            && !state.input.is_empty()
            && !state.multiline.active()
            && state.map_key(&super::KeyEvent::new(
                super::KeyCode::F(1),
                super::KeyModifiers::NONE,
            )) == super::InputEvent::ShortcutMenu
            && line.width() + Span::raw(help).width() <= room
        {
            line.spans.push(Span::styled(help, dim_style(state)));
        }
        return line;
    }
    if let Some(index) = state.selected_suggestion {
        if let Some(suggestion) = state.suggestions.get(index) {
            let name = match suggestion.kind {
                SuggestionKind::Command => {
                    format!("\u{25b8} {} ", suggestion.display_text)
                }
                SuggestionKind::File => {
                    format!("+ {} ", suggestion.display_text)
                }
            };
            return Line::from(vec![
                Span::styled(
                    name,
                    state
                        .theme
                        .style("suggestion")
                        .or_else(|| state.theme.style("success"))
                        .unwrap_or_default(),
                ),
                Span::styled(suggestion.description.clone(), dim_style(state)),
            ]);
        }
    }
    if let Some(text) = suggestion_footer_text(state) {
        return Line::from(Span::styled(text, dim_style(state)));
    }
    if state.pending_file_suggestions && !state.busy {
        let cancel = shortcut(state, "chat:cancel", "Chat", "esc");
        return Line::from(Span::styled(
            format!("Finding files… · {cancel} to dismiss"),
            dim_style(state),
        ));
    }
    if state.busy {
        // `getSpinnerHintParts` appends the `ctrl+T` hint to the same row
        // the interrupt hint lives on (`:494-509`), joined by `Byline`'s
        // ` · ` separator. Both are dim, so one span carries both.
        let mut parts = vec![busy_footer_text(state.spinner, &state.spinner_verb)];
        if let Some(toggle) = toggle_hint(state) {
            parts.push(toggle);
        }
        return Line::from(Span::styled(parts.join(" \u{b7} "), dim_style(state)));
    }
    if let Some(key) = state.exit.key_name {
        let name = match key {
            // Legacy's hyphen spelling (`Dialog.tsx:60`); the plus form
            // belonged to no legacy frame.
            ExitKey::CtrlC => "Ctrl-C",
            ExitKey::CtrlD => "Ctrl-D",
        };
        return Line::from(Span::styled(
            format!("Press {name} again to exit"),
            state.theme.style("warning").unwrap_or_default(),
        ));
    }
    if let Some(stashed) = &state.stash {
        return Line::from(Span::styled(
            format!(
                "stashed prompt ({}) · ctrl+s to restore",
                first_line(&stashed.text)
            ),
            dim_style(state),
        ));
    }
    // `PromptInputFooterLeftSide`: vim mode shows `-- INSERT --` while the
    // input is empty enough to fit the hint.
    if state.vim.enabled && state.vim.mode == super::vim::VimMode::Insert {
        return Line::from(Span::styled("-- INSERT --", dim_style(state)));
    }
    if state.vim.enabled {
        return Line::from(Span::styled("-- NORMAL --", dim_style(state)));
    }
    let empty = state.input.is_empty();
    let toggle = empty.then(|| toggle_hint(state)).flatten();
    let full_labels = design::show_full_status_labels(u16::try_from(room).unwrap_or(u16::MAX));
    let mut base = permission_mode_segment(state).unwrap_or_else(|| {
        if !show_shortcut_hint || !state.show_shortcut_hint {
            return Line::default();
        }
        let key = if empty { "?" } else { "F1" };
        let label = if !state.chrome || key.len() + " for shortcuts".len() <= room {
            " for shortcuts"
        } else if key.len() + " help".len() <= room {
            " help"
        } else {
            ""
        };
        Line::from(vec![
            Span::styled(
                key,
                state
                    .theme
                    .style("suggestion")
                    .unwrap_or_default()
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(label, state.theme.style("text").unwrap_or_default()),
        ])
    });
    if let Some(hint) = toggle {
        let separator = if base.width() == 0 { "" } else { " · " };
        base.spans
            .push(Span::styled(format!("{separator}{hint}"), dim_style(state)));
    }
    // These are optional editor labels. Never push working controls onto another row.
    if state.chrome
        && full_labels
        && state.permission_mode == crate::permissions::PermissionMode::Default
    {
        let tag = if input.trim().is_empty() {
            ""
        } else if input_mode(input) == InputMode::Bash {
            "Shell"
        } else if input.trim_start().starts_with('/') {
            "Command"
        } else {
            "Draft"
        };
        let available = if base.width() + right <= room {
            room - right
        } else {
            room
        };
        let separator = if base.width() == 0 { "" } else { " · " };
        if !tag.is_empty() && tag.len() + Span::raw(separator).width() + base.width() <= available {
            base.spans
                .insert(0, Span::styled(separator, dim_style(state)));
            base.spans.insert(
                0,
                Span::styled(
                    tag,
                    state
                        .theme
                        .style("text")
                        .unwrap_or_default()
                        .add_modifier(Modifier::BOLD),
                ),
            );
        }
        if tag == "Draft"
            && state.show_shortcut_hint
            && super::trailing_backslashes(input) % 2 == 0
            && let Some(key) = submit_key(state)
        {
            let hint = format!(" · {key} to send");
            if base.width() + Span::raw(&hint).width() <= available {
                base.spans.push(Span::styled(hint, dim_style(state)));
            }
        }
    }
    base
}

/// Styled [`super::permission_mode_indicator_text`] row: the legacy color
/// keys `autoAccept` / `planMode` / `error` (`PermissionMode.ts:42-79`)
/// map to the ansi theme's magenta / cyan / red
/// (`src/utils/theme.ts:198-206`).
pub(super) fn permission_mode_segment(state: &InteractiveState) -> Option<Line<'static>> {
    if let Some(mode) = super::busy_turn::current_mode() {
        let line = mode_segment(
            mode,
            &shortcut(state, "chat:cycleMode", "Chat", "shift+tab"),
            &state.theme,
        )?;
        return Some(compact_permission_segment(line));
    }
    if state.permission_mode == crate::permissions::PermissionMode::Default {
        return None;
    }
    let line = mode_segment(
        state.permission_mode,
        &shortcut(state, "chat:cycleMode", "Chat", "shift+tab"),
        &state.theme,
    )?;
    Some(if super::session_viewport::diagnostics().owned {
        compact_permission_segment(line)
    } else {
        line
    })
}

/// The busy footer can receive either the inline title or an already compact
/// label. Recognize both forms without treating activity text as a mode.
pub(super) fn permission_badge_label(text: &str) -> Option<&'static str> {
    let label = text.split(" on (").next().unwrap_or(text).trim();
    match label {
        "bypass permissions" | "Bypass" => Some("Bypass"),
        "accept edits" | "Edits" => Some("Edits"),
        "plan mode" | "Plan" => Some("Plan"),
        "don't ask" | "Don't ask" | "⏵⏵ don't ask" | "⊘ Don't ask" => Some("Don't ask"),
        "auto" | "Auto" | "default" | "" => Some("Auto"),
        _ => None,
    }
}

pub(super) fn compact_permission_segment(line: Line<'static>) -> Line<'static> {
    let text = line.to_string();
    let style = line
        .spans
        .first()
        .map_or(line.style, |span| line.style.patch(span.style))
        .add_modifier(Modifier::BOLD);
    if let Some(label) = permission_badge_label(&text) {
        return Line::from(Span::styled(label, style));
    }
    let title = text.split(" on (").next().unwrap_or(&text).trim();
    Line::from(Span::styled(title.to_owned(), style))
}

pub(super) fn compact_permission_segment_for_width(
    line: Line<'static>,
    width: usize,
) -> Line<'static> {
    let badge = compact_permission_segment(line);
    if badge.width() <= width {
        return badge;
    }
    let text = badge.to_string();
    let label = match text.as_str() {
        "Don't ask" => "No ask",
        "Bypass" => "Byp",
        "Edits" => "Edit",
        _ => text.as_str(),
    };
    let style = badge
        .spans
        .first()
        .map_or(badge.style, |span| badge.style.patch(span.style));
    Line::styled(truncate_to_width(label, width), style)
}

pub(super) fn mode_segment(
    mode: crate::permissions::PermissionMode,
    shortcut: &str,
    theme: &super::theme::Theme,
) -> Option<Line<'static>> {
    use crate::permissions::PermissionMode as Mode;
    let text = super::permission_mode_indicator_text(mode, shortcut)?;
    // `getModeColor` returns a theme KEY (`PermissionMode.ts:36-92`): plan ->
    // `planMode`, acceptEdits -> `autoAccept`, bypass/dontAsk -> `error`,
    // default -> `text`. The port had ratatui `Cyan`/`Magenta`/`Red`, which
    // matches no palette at all: `dark.autoAccept` is `rgb(175,135,255)`, and
    // even `dark-ansi.autoAccept` is `magentaBright`, not `magenta`. This
    // function's own doc comment already named the three keys; the literals
    // simply never resolved them.
    //
    let token = match mode {
        Mode::Plan => "planMode",
        Mode::AcceptEdits => "autoAccept",
        Mode::BypassPermissions | Mode::DontAsk => "error",
        Mode::Default | Mode::Auto => "inactive",
    };
    Some(Line::from(Span::styled(
        text,
        theme
            .style(token)
            .unwrap_or_else(|| theme.style("text").unwrap_or_default()),
    )))
}

/// The `?` shortcut menu that replaces the footer row while
/// [`InteractiveState::help_open`] is set.
///
/// Legacy's `PromptInputFooter.tsx:135-137` swaps the whole footer for
/// `<PromptInputHelpMenu>`, whose three columns are a HARDCODED list of
/// twelve literal strings (`! for bash mode`, `/ for commands`,
/// `ctrl + o for verbose output`, …) resolved through
/// `useShortcutDisplay` so each key reflects the user's own bindings.
/// This port keeps that fixed cheat sheet and its key-first wording, but
/// renders it through `keybindings_help`'s width-aware block layout. The box
/// chooses three, two or one column from the room inside its borders, reserves
/// the closing border whenever the budget can hold two rows, and keeps the
/// dismiss affordance in the title. That is the same fitting code path used by
/// the full keybindings help surface, so narrow widths cannot leave a
/// half-painted border behind.
///
/// `formatShortcut` (`PromptInputHelpMenu.tsx:13-15`) is the reason a
/// printed chord reads `ctrl + o` rather than `ctrl+o`; it is applied here
/// verbatim.
///
/// ## The row-count contract
///
/// This is the only frame element in the prompt whose height is not one, so
/// it is where the [`super::prompt_suggestion`] ghost-row bug shape would
/// recur: the rows drawn and the count erased must be the same number.
/// They cannot diverge here — [`render`] and [`viewport_height`] BOTH call
/// this one function and take its `len()`, with the SAME `rows_above`. The
/// vector is truncated to the budget before returning, so the menu can
/// never be taller than the space it is given. Every row is width-exact, so
/// ratatui's non-wrapping `Paragraph` cannot reflow one into extra rows.
///
/// The row count is deliberately a pure function of `state` — the fill
/// width comes from `state.size.0`, NOT the `width` argument a caller may
/// be rendering at. A fixture that renders narrower than the state's
/// reported terminal would otherwise get a different row count from
/// [`viewport_height`] than from [`render`], which is precisely the
/// one-computation-per-caller shape that breaks the erase.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn help_menu_lines(state: &InteractiveState, rows_above: usize) -> Vec<Line<'static>> {
    shortcut_menu_lines(
        state,
        state.size.0.max(1),
        surface_row_limit(state).saturating_sub(rows_above),
    )
}

fn shortcut_menu_lines(state: &InteractiveState, width: u16, budget: usize) -> Vec<Line<'static>> {
    let dim = dim_style(state);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let dismiss = shortcut(state, "help:dismiss", "Help", "escape");
    let key = if state.input.is_empty() { "?" } else { "F1" };
    let inner = usize::from(width.saturating_sub(2).max(2));
    let title = [
        format!("Shortcuts · {dismiss} or {key} to close"),
        format!("{dismiss} to close"),
        dismiss.clone(),
    ]
    .into_iter()
    .find(|candidate| Span::raw(format!("─ {candidate} ")).width() <= inner)
    .unwrap_or(dismiss);
    let multiline_hint = super::multiline::shortcut_label(&state.bindings);
    let shortcuts = super::help_shortcut_grid(&multiline_hint);
    super::keybindings_help::render_shortcut_menu_at(width, budget, &title, &shortcuts)
        .into_iter()
        .enumerate()
        .map(|(index, line)| Line::from(Span::styled(line, if index == 0 { bold } else { dim })))
        .collect()
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").chars().take(40).collect()
}

/// Flatten a rendered buffer to styled terminal lines.
///
/// The full-palette serialisation. Tests and any caller that wants bytes
/// independent of the terminal use this; the two paths that actually write to a
/// terminal go through [`lines_at`] so the colour decision applies.
pub fn lines(buffer: &Buffer) -> Vec<String> {
    lines_at(buffer, crate::tty::colour::LEVEL_TRUECOLOR)
}

/// Flatten a rendered buffer to styled terminal lines for a terminal that
/// supports [`colour`](crate::tty::colour)`::`[`level`](crate::tty::colour::level)
/// deep a palette. At level 0 no colour reaches the terminal, so every block
/// kind — prose, quote bar, border, tool status, spinner footer — loses its
/// colour while the text and the row count stay identical. Visibility overlays
/// (underline, reverse) are the exception: [`crate::tty::colour::encode`] keeps them so a
/// selection, find hit or focused dialog row remains discernible on a
/// monochrome terminal.
pub fn lines_at(buffer: &Buffer, level: i8) -> Vec<String> {
    let mut out = Vec::with_capacity(buffer.area.height as usize);
    for y in 0..buffer.area.height {
        let mut line = String::new();
        let mut current: Option<String> = None;
        for (_, cell, _) in row_cells(buffer, y) {
            let style = ansi_at(level, cell.style());
            if style != current {
                if current.is_some() {
                    line.push_str("\u{1b}[0m");
                }
                if let Some(code) = &style {
                    line.push_str(code);
                }
                current = style;
            }
            line.push_str(cell.symbol());
        }
        if current.is_some() {
            line.push_str("\u{1b}[0m");
        }
        let reset = "\u{1b}[0m";
        out.push(match line.strip_suffix(reset) {
            Some(head) => format!("{}{reset}", head.trim_end()),
            None => line.trim_end().to_owned(),
        });
    }
    out
}

pub(super) fn row_cells(
    buffer: &Buffer,
    row: u16,
) -> impl Iterator<Item = (u16, &ratatui::buffer::Cell, usize)> {
    let mut column = 0;
    std::iter::from_fn(move || {
        if column >= buffer.area.width {
            return None;
        }
        let start = column;
        let cell = buffer.cell(Position::new(buffer.area.x + start, buffer.area.y + row))?;
        let width = Span::raw(cell.symbol()).width().max(1);
        column += width.min(usize::from(buffer.area.width - column)) as u16;
        (width <= usize::from(buffer.area.width - start)).then_some((start, cell, width))
    })
}

/// Flatten a rendered buffer to PLAIN text rows, one per buffer row,
/// with trailing whitespace trimmed. This is the screen-buffer stand-in
/// mouse selection reads word bounds from ([`super::InteractiveState::handle_mouse`]):
/// legacy's `selectWordAt` scans the Ink screen buffer, and the ratatui
/// buffer is this port's equivalent. Copy and hit-testing measure these rows
/// in terminal columns, without inserting spaces after wide graphemes.
pub fn plain_rows(buffer: &Buffer) -> Vec<String> {
    let mut out = Vec::with_capacity(buffer.area.height as usize);
    for y in 0..buffer.area.height {
        let mut line = String::new();
        for (_, cell, _) in row_cells(buffer, y) {
            line.push_str(cell.symbol());
        }
        out.push(line.trim_end().to_owned());
    }
    out
}

/// Encode the style subset this viewport uses as an SGR sequence, assuming the
/// deepest palette. See [`ansi_at`] for the level-aware form.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn ansi(style: Style) -> Option<String> {
    ansi_at(crate::tty::colour::LEVEL_TRUECOLOR, style)
}

/// Encode `style` for a terminal at `level`. Delegates the whole palette
/// question — downgrade truecolor to 256 then to basic, leave indexed and named
/// colours alone, drop all colour at level 0 while keeping underline/reverse
/// overlays — to [`colour::encode`](crate::tty::colour::encode), which is where
/// it is measured against the legacy implementation.
pub fn ansi_at(level: i8, style: Style) -> Option<String> {
    crate::tty::colour::encode(level, style)
}

/// Rows the viewport occupies for the current state.
///
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn viewport_height(state: &InteractiveState, now: Instant) -> u16 {
    if let Some(dialog) = render_dialog(state, state.size.0) {
        return dialog
            .buffer
            .area
            .height
            .min(LayoutPlan::for_state(state).limit as u16);
    }
    if state.screen == Screen::Transcript {
        return transcript_frame_height(state.size.1);
    }
    prompt_layout(state, state.size.0.max(1), now).lines.len() as u16
}

struct DialogWindow {
    body: Range<usize>,
    first: usize,
    last: usize,
    pinned: bool,
    show_position: bool,
}

impl DialogWindow {
    fn new(frame: &Rendered, limit: usize, manual_start: Option<usize>) -> Self {
        let buffer = &frame.buffer;
        let total = usize::from(buffer.area.height);
        let pinned = limit >= 5;
        let digits = total.ilog10() as usize + 1;
        let show_position = limit >= 3 && usize::from(buffer.area.width) >= 3 * digits + 2;
        let nonempty = |row| {
            row_cells(buffer, row).any(|(_, cell, _)| {
                let symbol = cell.symbol();
                !symbol.trim().is_empty() && symbol != "─"
            })
        };
        let first = (0..buffer.area.height)
            .find(|&row| nonempty(row))
            .unwrap_or(0) as usize;
        let last = (0..buffer.area.height)
            .rev()
            .find(|&row| nonempty(row))
            .map_or(total - 1, usize::from);
        let pinned = pinned && last.saturating_sub(first) >= limit - 1;
        let bounds = if pinned { first + 1..last } else { 0..total };
        let size = (limit - usize::from(show_position) - 2 * usize::from(pinned)).max(1);
        // `limit` can be 1 on a two-row terminal, which makes `size` equal to
        // the whole budget; `bounds.end - size` then underflows `usize` and the
        // clamp panics. Both bounds are normalised here so the window is always
        // a valid, non-empty slice.
        let end = bounds.end.max(bounds.start + size);
        let start = manual_start
            .or_else(|| frame.focus().map(|row| row.saturating_sub((size - 1) / 2)))
            .unwrap_or_else(|| if pinned { bounds.start } else { first })
            .clamp(bounds.start, end - size);
        Self {
            body: start..start + size,
            first,
            last,
            pinned,
            show_position,
        }
    }

    fn screen_row(&self, source_row: usize, limit: usize) -> Option<usize> {
        if self.pinned && source_row == self.first {
            Some(0)
        } else if self.pinned && source_row == self.last {
            Some(limit - 1)
        } else if self.body.contains(&source_row) {
            Some(source_row - self.body.start + usize::from(self.pinned))
        } else {
            None
        }
    }
}

pub(super) fn scroll_dialog(state: &mut InteractiveState, direction: isize, page: bool) -> bool {
    let Some(dialog) = render_dialog(state, state.size.0) else {
        return false;
    };
    let limit = surface_row_limit(state);
    let Some(start) = dialog_scroll_start(&dialog, limit, state.overlay_scroll, direction, page)
    else {
        // The dialog still owns paging when its contents already fit. Letting
        // the event reach session history would hide the active input owner.
        return true;
    };
    state.overlay_scroll = Some(start);
    true
}

pub(super) fn dialog_scroll_start(
    rendered: &Rendered,
    limit: usize,
    previous: Option<usize>,
    direction: isize,
    page: bool,
) -> Option<usize> {
    let limit = limit.max(1);
    if usize::from(rendered.buffer.area.height) <= limit {
        return None;
    }
    let window = DialogWindow::new(rendered, limit, previous);
    let amount = if page {
        window.body.len().saturating_sub(1).max(1)
    } else {
        1
    };
    let proposed = window
        .body
        .start
        .saturating_add_signed(direction * amount as isize);
    Some(
        DialogWindow::new(rendered, limit, Some(proposed))
            .body
            .start,
    )
}

pub(super) fn dialog_focus_hidden(state: &InteractiveState, start: usize) -> bool {
    let Some(dialog) = render_dialog(state, state.size.0) else {
        return false;
    };
    let limit = surface_row_limit(state);
    usize::from(dialog.buffer.area.height) > limit
        && dialog.focus().is_some_and(|row| {
            DialogWindow::new(&dialog, limit, Some(start))
                .screen_row(row, limit)
                .is_none()
        })
}

pub(super) fn fit_to_viewport(
    mut rendered: Rendered,
    limit: usize,
    manual_start: Option<usize>,
    paging_keys: &str,
) -> Rendered {
    let limit = limit.max(1);
    let width = rendered.buffer.area.width.max(1);
    let current_rows = usize::from(rendered.buffer.area.height);
    rendered.caret = rendered.caret.map(|(x, y)| (x.min(width - 1), y));
    if current_rows <= limit {
        return rendered;
    }
    let window = DialogWindow::new(&rendered, limit, manual_start);
    let area = Rect::new(0, 0, width, limit as u16);
    let mut buffer = Buffer::empty(area);
    let body_offset = usize::from(window.pinned);
    if window.pinned {
        copy_buffer_row(&rendered.buffer, &mut buffer, window.first as u16, 0);
    }
    for (offset, source) in window.body.clone().enumerate() {
        copy_buffer_row(
            &rendered.buffer,
            &mut buffer,
            source as u16,
            (offset + body_offset) as u16,
        );
    }
    if window.pinned {
        copy_buffer_row(
            &rendered.buffer,
            &mut buffer,
            window.last as u16,
            (limit - 1) as u16,
        );
    }

    if window.show_position {
        let range = format!(
            "{}–{}/{current_rows}",
            window.body.start + 1,
            window.body.end
        );
        let hint = format!("{range} · {paging_keys}");
        let label = if Span::raw(hint.as_str()).width() <= usize::from(width) {
            hint
        } else {
            range
        };
        buffer.set_stringn(
            0,
            (window.body.len() + body_offset) as u16,
            label,
            usize::from(width),
            Style::default().add_modifier(Modifier::DIM),
        );
    }

    rendered.buffer = buffer;
    rendered.caret = rendered.caret.and_then(|(column, row)| {
        window
            .screen_row(usize::from(row), limit)
            .map(|row| (column, row as u16))
    });
    rendered.focus_row = rendered
        .focus_row
        .and_then(|row| window.screen_row(row, limit));
    rendered
}

fn copy_buffer_row(source: &Buffer, target: &mut Buffer, source_y: u16, target_y: u16) {
    let width = source.area.width.min(target.area.width);
    for x in 0..width {
        if let Some(cell) = source.cell(Position::new(source.area.x + x, source.area.y + source_y))
            && let Some(destination) =
                target.cell_mut(Position::new(target.area.x + x, target.area.y + target_y))
        {
            *destination = cell.clone();
        }
    }
}
