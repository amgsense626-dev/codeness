use std::sync::Arc;

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use super::super::design;
use super::{MessageRows, Prefix, Wrap, into_lines};
use crate::tty::{
    TranscriptEntry, band_width, copy_layout::MessageRow, display_multiline_text, markdown,
    theme::Theme, truncate_to_width,
};

/// The answer owns the screen; successful output is a preview, not a log dump.
/// Ctrl+O / Ctrl+E still expose the complete stored result.
const PREVIEW_LINES: usize = 1;

#[derive(Clone, Debug)]
pub(in crate::tty) struct Call {
    name: String,
    argument: String,
}

impl Call {
    pub(in crate::tty) fn new(entry: &TranscriptEntry) -> Self {
        let display_name = entry.tool.as_deref().unwrap_or("Tool");
        let argument = call_argument(entry);
        Self {
            name: display_multiline_text(display_name)
                .lines()
                .next()
                .unwrap_or("Tool")
                .to_owned(),
            argument,
        }
    }

    pub(in crate::tty) fn running_summary(&self) -> &str {
        &self.argument
    }

    pub(in crate::tty) fn rows(
        &self,
        width: u16,
        theme: &Theme,
        level: i8,
        failed: Option<bool>,
    ) -> Vec<Line<'static>> {
        self.rows_in_room(usize::from(width), theme, level, failed)
    }

    pub(in crate::tty) fn copy_rows(
        &self,
        width: u16,
        theme: &Theme,
        failed: Option<bool>,
    ) -> Vec<MessageRow> {
        self.rows(width, theme, 0, failed)
            .into_iter()
            .map(|line| {
                let prefix = line.spans.first().map_or(0, Span::width);
                MessageRow {
                    line,
                    copy: crate::tty::copy_layout::CopyLayout {
                        prefix,
                        suffix: 0,
                        before: crate::tty::copy_layout::RowBreak::Hard,
                    },
                }
            })
            .collect()
    }

    fn rows_in_room(
        &self,
        room: usize,
        theme: &Theme,
        _level: i8,
        failed: Option<bool>,
    ) -> Vec<Line<'static>> {
        let room = design::conversation_width(room);
        let (marker, status_style) = call_marker(room, theme, failed);
        let body_room = room.saturating_sub(band_width(&marker));
        let name = truncate_to_width(&self.name, body_room);
        let separator = if self.argument.is_empty() { "" } else { "  " };
        let argument_room = body_room
            .saturating_sub(Span::raw(name.as_str()).width() + Span::raw(separator).width());
        let argument = ArgumentCell::new(&self.argument, argument_room);
        let mut spans = vec![
            Span::styled(marker, status_style),
            Span::styled(
                name,
                design::primary_text(theme).add_modifier(Modifier::BOLD),
            ),
        ];
        if !argument.is_empty() {
            spans.push(Span::raw(separator));
            spans.push(Span::styled(
                argument.into_string(),
                design::secondary_text(theme),
            ));
        }
        vec![Line::from(spans)]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ArgumentCell(String);

impl ArgumentCell {
    pub(super) fn new(text: &str, width: usize) -> Self {
        Self(if width == 0 {
            String::new()
        } else {
            truncate_to_width(text, width)
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn into_string(self) -> String {
        self.0
    }

    #[cfg(test)]
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

fn call_argument(entry: &TranscriptEntry) -> String {
    let input = entry.input.as_ref();
    let tool_name = entry
        .tool_name
        .as_deref()
        .or(entry.tool.as_deref())
        .unwrap_or_default();
    let field = |name: &str| {
        input
            .and_then(|value| value.get(name))
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let raw = match tool_name {
        "Read" | "Edit" | "Write" | "NotebookEdit" | "Update" | "Create" => field("file_path"),
        "Bash" | "PowerShell" => field("description").or_else(|| field("command")),
        "Glob" | "Grep" | "Search" => field("pattern"),
        "WebFetch" => field("url"),
        "WebSearch" => field("query"),
        "Task" | "Agent" => field("description").or_else(|| field("prompt")),
        _ => [
            "file_path",
            "path",
            "url",
            "command",
            "description",
            "query",
            "pattern",
            "prompt",
        ]
        .into_iter()
        .find_map(field),
    }
    .unwrap_or(entry.text.as_str());
    let clean = display_multiline_text(raw);
    let more = clean.lines().nth(1).is_some();
    let first = clean
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    let mut argument = truncate_to_width(first, if more { 119 } else { 120 });
    if more {
        let first = argument.trim_end_matches('…');
        argument = format!("{first}…");
    }
    argument
}

fn call_marker(room: usize, theme: &Theme, failed: Option<bool>) -> (&'static str, Style) {
    let style = match failed {
        Some(true) => theme.style("error").unwrap_or_default(),
        Some(false) => theme.style("success").unwrap_or_default(),
        None => design::secondary_text(theme),
    };
    let marker = match (failed, room) {
        (Some(true), 8..) => "  ✗ ",
        (Some(false), 8..) => "  ✓ ",
        (None, 8..) => "  ◌ ",
        (Some(true), 4..=7) => "✗ ",
        (Some(false), 4..=7) => "✓ ",
        (None, 4..=7) => "◌ ",
        _ => "",
    };
    (marker, style)
}

/// Expanded transcript rows expose the full raw tool input; compact previews
/// remain summaries and never replace the stored arguments.
pub(in crate::tty) fn expanded_call_rows(
    entry: &TranscriptEntry,
    width: u16,
    theme: &Theme,
    failed: Option<bool>,
) -> Vec<MessageRow> {
    let room = design::conversation_width(usize::from(width));
    let (marker, style) = call_marker(room, theme, failed);
    let mut rows = MessageRows::new(room, marker, style);
    let name = display_multiline_text(entry.tool.as_deref().unwrap_or("Tool"));
    let api_name = entry
        .tool_name
        .as_deref()
        .or(entry.tool.as_deref())
        .unwrap_or_default();
    let text = if let Some(input) = &entry.input {
        if matches!(api_name, "Bash" | "PowerShell")
            && let Some(command) = input.get("command").and_then(serde_json::Value::as_str)
        {
            let mut additional = input.clone();
            if let Some(object) = additional.as_object_mut() {
                object.remove("command");
            }
            let command = display_multiline_text(command);
            if additional
                .as_object()
                .is_some_and(|object| !object.is_empty())
            {
                let additional = serde_json::to_string_pretty(&additional)
                    .unwrap_or_else(|_| additional.to_string());
                format!(
                    "{}  {}\nAdditional input:\n{}",
                    name.replace('\n', " "),
                    command,
                    additional
                )
            } else {
                format!("{}  {}", name.replace('\n', " "), command)
            }
        } else {
            let input = serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string());
            format!("{}\n{}", name.replace('\n', " "), input)
        }
    } else {
        format!(
            "{}  {}",
            name.replace('\n', " "),
            display_multiline_text(&entry.text)
        )
    };
    for line in text.split('\n') {
        rows.push(
            vec![Span::styled(line.to_owned(), style)],
            None,
            Wrap::Literal,
        );
    }
    rows.lines
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CreatedFile {
    path: String,
    content: Arc<str>,
}

impl CreatedFile {
    pub(crate) fn new(path: &str, content: &str) -> Self {
        Self {
            path: display_multiline_text(path).replace('\n', " "),
            content: Arc::from(display_multiline_text(content).as_ref()),
        }
    }
}

pub(in crate::tty) fn result_rows(
    entry: &TranscriptEntry,
    width: u16,
    theme: &Theme,
    expanded: bool,
) -> Vec<Line<'static>> {
    into_lines(result_copy_rows(entry, width, theme, expanded))
}

pub(in crate::tty) fn session_result_rows(
    entry: &TranscriptEntry,
    width: u16,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let room = design::conversation_width(usize::from(width.max(1)));
    let marker = if entry.error { "  ! " } else { "  ⎿  " };
    let marker_style = if entry.error {
        entry.body_style(theme)
    } else {
        design::secondary_text(theme)
    };
    let body_style = if entry.error {
        entry.body_style(theme)
    } else {
        design::primary_text(theme)
    };
    let content = if let Some(file) = entry.created_file.as_ref() {
        let count = file.content.lines().count();
        format!(
            "Wrote {count} {} to {}",
            if count == 1 { "line" } else { "lines" },
            file.path
        )
    } else {
        display_multiline_text(&entry.text).into_owned()
    };
    let mut lines = content.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = lines.next() else {
        return Vec::new();
    };
    let has_more = lines.next().is_some();
    let suffix = " · Ctrl+O";
    let suffix_width = if has_more { band_width(suffix) } else { 0 };
    let body_room = room
        .saturating_sub(band_width(marker))
        .saturating_sub(suffix_width);
    let mut spans = vec![
        Span::styled(marker, marker_style),
        Span::styled(truncate_to_width(first, body_room), body_style),
    ];
    if has_more {
        let suffix_room = room
            .saturating_sub(band_width(marker))
            .saturating_sub(Span::raw(first).width().min(body_room));
        spans.push(Span::styled(
            truncate_to_width(suffix, suffix_room),
            theme.style("inactive").unwrap_or_default(),
        ));
    }
    vec![Line::from(spans)]
}

pub(in crate::tty) fn result_copy_rows(
    entry: &TranscriptEntry,
    width: u16,
    theme: &Theme,
    expanded: bool,
) -> Vec<MessageRow> {
    let room = usize::from(width.max(1));
    result_copy_rows_with_layout(entry, room, theme, expanded, false)
}

fn result_copy_rows_with_layout(
    entry: &TranscriptEntry,
    room: usize,
    theme: &Theme,
    expanded: bool,
    logical: bool,
) -> Vec<MessageRow> {
    let room = design::conversation_width(room);
    let dim = theme.style("inactive").unwrap_or_default();
    let body = if entry.error {
        entry.body_style(theme)
    } else {
        design::primary_text(theme)
    };
    let content = display_multiline_text(&entry.text);
    if content.trim().is_empty() && entry.created_file.is_none() {
        return Vec::new();
    }
    let marker = if entry.error { "  ! " } else { "  ⎿  " };
    let mut rows = MessageRows::new(room, marker, if entry.error { body } else { dim });
    rows.logical = logical;
    if let Some(file) = &entry.created_file {
        let count = file.content.lines().count();
        let digits = count
            .min(if expanded { usize::MAX } else { PREVIEW_LINES })
            .to_string()
            .len();
        let bold = body.add_modifier(Modifier::BOLD);
        rows.push(
            vec![
                Span::raw("Wrote "),
                Span::styled(count.to_string(), bold),
                Span::raw(if count == 1 {
                    " line to "
                } else {
                    " lines to "
                }),
                Span::styled(file.path.clone(), bold),
            ],
            None,
            Wrap::Prose,
        );
        let ext = std::path::Path::new(&file.path)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        for (i, line) in file
            .content
            .lines()
            .take(if expanded { usize::MAX } else { PREVIEW_LINES })
            .enumerate()
        {
            let numbered = digits + 3 <= rows.body_room;
            let gutter = numbered.then(|| {
                (
                    Prefix::Gutter,
                    Span::styled(format!("{:>digits$} ", i + 1), dim),
                )
            });
            let available = rows.body_room - if numbered { digits + 1 } else { 0 };
            let clipped;
            let text = if expanded || logical {
                line
            } else {
                clipped = truncate_to_width(line, available);
                &clipped
            };
            rows.push(
                markdown::file_code_line(ext, text, theme),
                gutter,
                Wrap::Literal,
            );
        }
        if !expanded && count > PREVIEW_LINES {
            rows.push(
                vec![Span::styled(
                    format!(
                        "… +{} lines (ctrl+o, ctrl+e to expand)",
                        count - PREVIEW_LINES
                    ),
                    dim,
                )],
                None,
                Wrap::Prose,
            );
        }
    } else {
        let mut hidden = 0;
        for (i, line) in content.lines().enumerate() {
            if !expanded && i >= PREVIEW_LINES {
                hidden += 1;
                continue;
            }
            let text = if expanded || logical {
                line.to_owned()
            } else {
                truncate_to_width(line, rows.body_room * 2)
            };
            rows.push(vec![Span::styled(text, body)], None, Wrap::Literal);
        }
        if hidden > 0 {
            rows.push(
                vec![Span::styled(
                    format!("… +{hidden} lines (ctrl+o, ctrl+e to expand)"),
                    dim,
                )],
                None,
                Wrap::Prose,
            );
        }
    }
    rows.lines
}
