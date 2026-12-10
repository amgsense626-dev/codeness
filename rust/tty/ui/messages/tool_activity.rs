use std::sync::Arc;

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use super::super::design::{self, MessageRole};
use super::{MessageRows, Prefix, Wrap, into_lines};
use crate::tty::{
    TranscriptEntry, TranscriptKind, band_width, copy_layout::MessageRow, display_multiline_text,
    markdown, theme::Theme, truncate_to_width,
};

const PREVIEW_LINES: usize = 10;

#[derive(Clone, Debug)]
pub(in crate::tty) struct Call {
    name: String,
    argument: String,
}

impl Call {
    pub(in crate::tty) fn new(entry: &TranscriptEntry) -> Self {
        let name = entry.tool.as_deref().unwrap_or("Tool");
        let raw = matches!(name, "Bash" | "PowerShell")
            .then(|| entry.input.as_ref()?.get("command")?.as_str())
            .flatten()
            .unwrap_or(&entry.text);
        let clean = display_multiline_text(raw);
        let mut argument = String::new();
        let mut remaining = 160usize;
        'preview: for (index, line) in clean.lines().enumerate() {
            if index == 2 {
                argument.push('…');
                break;
            }
            if index > 0 {
                argument.push('\n');
            }
            for glyph in Span::raw(line).styled_graphemes(Style::default()) {
                let Some(left) = remaining.checked_sub(glyph.symbol.chars().count()) else {
                    argument.push('…');
                    break 'preview;
                };
                argument.push_str(glyph.symbol);
                remaining = left;
            }
        }
        Self {
            name: display_multiline_text(name)
                .lines()
                .next()
                .unwrap_or("Tool")
                .to_owned(),
            argument,
        }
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

    /// Preserve the existing two-line argument preview independently of the
    /// viewport. Unlike an unbounded room, its natural width does not create a
    /// terminal-sized run of padding before the status chip.
    pub(in crate::tty) fn session_rows(
        &self,
        theme: &Theme,
        level: i8,
        failed: Option<bool>,
    ) -> Vec<Line<'static>> {
        let argument = self.argument.split('\n').map(band_width).max().unwrap_or(0);
        let status = design::tool_status(theme, failed.map(|failed| !failed))
            .map_or(0, |(text, _)| band_width(&text).saturating_add(3));
        let room = band_width(TranscriptKind::ToolUse.marker())
            .saturating_add(band_width(&self.name))
            .saturating_add(argument)
            .saturating_add(2)
            .saturating_add(status)
            .max(56);
        self.rows_in_room(room, theme, level, failed)
    }

    fn rows_in_room(
        &self,
        room: usize,
        theme: &Theme,
        _level: i8,
        failed: Option<bool>,
    ) -> Vec<Line<'static>> {
        let marker = TranscriptKind::ToolUse.marker_for_width(room);
        let status = if room >= 56 {
            design::tool_status(theme, failed.map(|failed| !failed))
        } else if failed == Some(true) && room >= 20 {
            // The full chip is dropped on narrow rows to protect the command
            // text. Keep a one-cell failure mark: colour alone disappears on
            // monochrome terminals, leaving a failed call indistinguishable
            // from a completed one.
            Some((
                "\u{2717}".to_owned(),
                theme.style("error").unwrap_or_default(),
            ))
        } else {
            None
        };
        // Keep status attached to the call instead of stretching it to the
        // terminal edge. A full-width, right-aligned chip made every tool
        // invocation look like a fixed card and pushed the transcript away
        // from its natural timeline. The separator is part of the reserved
        // width so clipping never leaves a dangling dot.
        let status_width = status
            .as_ref()
            .map_or(0, |(text, _)| band_width(text).saturating_add(3));
        let mut label_style = theme
            .style(match failed {
                Some(true) => "error",
                Some(false) => "success",
                None => "inactive",
            })
            .unwrap_or_default();
        if failed.is_none() {
            label_style = design::message_marker(theme, MessageRole::Tool);
        }
        let name_style = theme
            .style("text")
            .unwrap_or_default()
            .add_modifier(Modifier::BOLD);
        let mut lines = self.argument.splitn(2, '\n');
        let head = lines.next().unwrap_or_default();
        let tail = lines.next();
        let text = format!(
            "{}({head}{}",
            self.name,
            if tail.is_some() { "" } else { ")" }
        );
        let body_room = room.saturating_sub(band_width(marker) + status_width);
        let clipped = truncate_to_width(&text, body_room.max(1));
        let mut spans = vec![Span::styled(marker, label_style)];
        if let Some(body) = clipped.strip_prefix(&self.name) {
            spans.push(Span::styled(self.name.clone(), name_style));
            spans.push(Span::raw(body.to_owned()));
        } else {
            spans.push(Span::styled(clipped, name_style));
        }
        let used: usize = spans.iter().map(Span::width).sum();
        if status_width > 0
            && let Some((text, style)) = status
            && used.saturating_add(status_width) <= room
        {
            spans.push(Span::styled(
                " · ",
                theme.style("inactive").unwrap_or_default(),
            ));
            spans.push(Span::styled(text, style));
        }
        let mut rows = vec![Line::from(spans)];
        if let Some(tail) = tail {
            let indent =
                (band_width(marker) + band_width(&self.name) + 1).min(room.saturating_sub(3));
            rows.push(Line::from(format!(
                "{}{}",
                " ".repeat(indent),
                truncate_to_width(&format!("{tail})"), room - indent)
            )));
        }
        rows
    }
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

/// Keep the existing result preview's source-line limit, but leave viewport
/// wrapping and clipping to the session renderer.
pub(in crate::tty) fn session_result_rows(
    entry: &TranscriptEntry,
    theme: &Theme,
) -> Vec<Line<'static>> {
    into_lines(result_copy_rows_with_layout(
        entry,
        usize::MAX,
        theme,
        false,
        true,
    ))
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
    let dim = theme.style("inactive").unwrap_or_default();
    let body = if entry.error {
        entry.body_style(theme)
    } else {
        dim
    };
    let content = display_multiline_text(&entry.text);
    if content.trim().is_empty() && entry.created_file.is_none() {
        return Vec::new();
    }
    let mut rows = MessageRows::new(room, TranscriptKind::ToolResult.marker_for_width(room), dim);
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
                    format!("… +{} lines (ctrl+o to expand)", count - PREVIEW_LINES),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tty::{copy_layout::RowBreak, selection, ui};

    #[test]
    fn session_call_rows_keep_unicode_preview_and_natural_status_padding() {
        let theme = Theme::from_name("dark");
        let call = Call::new(&TranscriptEntry::tool_call(
            "PowerShell",
            &serde_json::json!({"command": "中文 e\u{301} 👩‍💻\n第二行 😀"}),
        ));
        let rows = call.session_rows(&theme, 3, Some(false));
        assert_eq!(rows.len(), 2);
        assert!(
            rows[0]
                .to_string()
                .starts_with("Tool: PowerShell(中文 e\u{301} 👩‍💻")
        );
        assert!(rows[0].to_string().ends_with("✓ done"));
        assert!(rows[1].to_string().ends_with("第二行 😀)"));
        assert!(rows.iter().all(|row| row.width() < 100));
        assert_ne!(rows, call.rows(1, &theme, 3, Some(false)));
        assert!(rows[0].spans[1].style.add_modifier.contains(Modifier::BOLD));

        // Name width is also source-derived, without passing through u16.
        let name = "Tool".repeat(17_000);
        let call = Call {
            name: name.clone(),
            argument: "中文😀".to_owned(),
        };
        let rows = call.session_rows(&theme, 0, Some(false));
        assert!(
            rows[0]
                .to_string()
                .starts_with(&format!("Tool: {name}(中文😀)"))
        );
        assert!(rows[0].width() > usize::from(u16::MAX));
        assert!(rows[0].to_string().ends_with("✓ done"));
    }

    #[test]
    fn session_result_rows_preserve_long_unicode_lines_and_existing_preview_limit() {
        let theme = Theme::from_name("dark");
        let head = format!("{} 中文 e\u{301} 👩‍💻", "x".repeat(70_000));
        let source = std::iter::once(head.clone())
            .chain((1..=12).map(|index| format!("line {index}")))
            .collect::<Vec<_>>()
            .join("\n");
        let entry = TranscriptEntry::tool_result(source);
        let rows = session_result_rows(&entry, &theme);
        assert_eq!(rows.len(), PREVIEW_LINES + 1);
        assert_eq!(rows[0].to_string(), format!("  ⎿  {head}"));
        assert!(rows[0].width() > usize::from(u16::MAX));
        assert_eq!(rows[9].to_string(), "     line 9");
        assert!(
            rows[10]
                .to_string()
                .contains("… +3 lines (ctrl+o, ctrl+e to expand)")
        );
        assert_ne!(rows, result_rows(&entry, 1, &theme, false));
    }

    #[test]
    fn session_created_file_rows_keep_unicode_source_and_numbered_preview() {
        let theme = Theme::from_name("dark");
        let source = "中文 e\u{301} 👩‍💻";
        let content = std::iter::repeat_n(source, 12)
            .collect::<Vec<_>>()
            .join("\n");
        let mut entry = TranscriptEntry::tool_result("File created successfully");
        entry.created_file = Some(CreatedFile::new("目录/😀.txt", &content));
        let rows = session_result_rows(&entry, &theme);
        assert_eq!(rows.len(), 12);
        assert_eq!(rows[0].to_string(), "  ⎿  Wrote 12 lines to 目录/😀.txt");
        assert!(rows[1].to_string().ends_with(&format!(" 1 {source}")));
        assert!(rows[10].to_string().ends_with(&format!("10 {source}")));
        assert!(
            rows[11]
                .to_string()
                .contains("… +2 lines (ctrl+o to expand)")
        );
    }

    #[test]
    fn powershell_calls_use_two_lines_and_only_completed_calls_use_result_colours() {
        let entry = TranscriptEntry::tool_call(
            "PowerShell",
            &serde_json::json!({
                "description":"summary, not the command", "command":"one\ntwo\nthree"
            }),
        );
        let call = Call::new(&entry);
        let theme = Theme::from_name("dark");
        for (failed, token) in [
            (None, "professionalBlue"),
            (Some(false), "success"),
            (Some(true), "error"),
        ] {
            for level in 0..=3 {
                for (width, marker) in [(47, "◇ "), (48, "Tool: "), (80, "Tool: ")] {
                    let rows = call.rows(width, &theme, level, failed);
                    let expected_status = match failed {
                        Some(true) => "\u{2717} failed",
                        Some(false) => "\u{2713} done",
                        None => "\u{25cc} running",
                    };
                    let head = rows[0].to_string();
                    assert!(
                        head.starts_with(&format!("{marker}PowerShell(one")),
                        "{head}"
                    );
                    if width >= 56 {
                        assert!(
                            head.trim_end().ends_with(expected_status),
                            "{width}: {head:?}"
                        );
                    } else if failed == Some(true) {
                        assert!(
                            head.trim_end().ends_with('\u{2717}'),
                            "{width}: a failed call lost its narrow error mark: {head:?}"
                        );
                    } else {
                        assert_eq!(head, format!("{marker}PowerShell(one"));
                    }
                    assert_eq!(
                        rows[1].to_string(),
                        format!("{}two…)", " ".repeat(band_width(marker) + 11))
                    );
                    assert_eq!(rows[0].spans[0].style.fg, theme.color(token));
                    assert!(rows[0].spans[1].style.add_modifier.contains(Modifier::BOLD));
                    assert!(rows[0].spans[2].style.add_modifier.is_empty());
                }
            }
        }
    }

    #[test]
    fn narrow_failed_calls_keep_their_error_state_visible() {
        let entry = TranscriptEntry::tool_call(
            "Bash",
            &serde_json::json!({"command": "cargo test --all-targets"}),
        );
        let call = Call::new(&entry);
        let theme = Theme::from_name("dark");
        for width in [20, 32, 47, 48, 55] {
            let failed = call.rows(width, &theme, 3, Some(true));
            let success = call.rows(width, &theme, 3, Some(false));
            assert!(
                failed[0].to_string().trim_end().ends_with('\u{2717}'),
                "{width}: {failed:?}"
            );
            assert!(
                failed[0]
                    .spans
                    .last()
                    .is_some_and(|span| span.style.fg == theme.color("error")),
                "{width}: the error mark is not in the error role: {failed:?}"
            );
            assert!(
                !success[0].to_string().contains('\u{2717}'),
                "{width}: a completed call claimed failure: {success:?}"
            );
            assert!(
                failed.iter().all(|row| row.width() <= usize::from(width)),
                "{width}: {failed:?}"
            );
        }
        for width in [8, 12, 19] {
            assert!(
                !call.rows(width, &theme, 3, Some(true))[0]
                    .to_string()
                    .contains('\u{2717}'),
                "{width}: the mark crowded out the command identity"
            );
        }
    }

    #[test]
    fn command_preview_limits_never_split_a_grapheme_or_leak_terminal_controls() {
        let leading = "x".repeat(159);
        for glyph in ["e\u{301}", "👩‍💻", "🇹🇼"] {
            let command = format!("{leading}{glyph}\x1b]0;ignored\non a new line\x07end");
            let call = Call::new(&TranscriptEntry::tool_call(
                "Bash",
                &serde_json::json!({"command":command}),
            ));
            assert_eq!(call.argument, format!("{leading}…"));
            for width in [1, 2, 3, 6, 47, 48, 75] {
                assert!(
                    call.rows(width, &Theme::from_name("dark"), 0, None)
                        .iter()
                        .all(|r| r.width() <= usize::from(width))
                );
            }
        }
    }

    #[test]
    fn selecting_a_numbered_file_copies_source_lines_not_gutters_or_soft_breaks() {
        let raw = "  let 界 = \"👩‍💻e\u{301}\";  \r\n\r\n\treturn 出力\r下一行\x1b]0;not code\nagain\x07末尾\n";
        let expected = "  let 界 = \"👩‍💻e\u{301}\";  \n\n    return 出力\n下一行末尾";
        let mut entry = TranscriptEntry::tool_result("File created successfully");
        entry.created_file = Some(CreatedFile::new("目录/新.rs", raw));
        for width in [2, 3, 8, 12, 48] {
            let mut state = super::super::tests::state();
            state.resize(width, 100);
            state.set_transcript(vec![entry.clone()]);
            state.show_all_in_transcript = true;
            let rows = ui::transcript_rows_tagged(&state, width, true);
            assert!(rows.iter().all(|r| r.line.width() <= usize::from(width)));
            let first = rows
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, r)| r.copy.before == RowBreak::Hard)
                .unwrap()
                .0;
            if width >= 12 {
                assert!(rows[first].line.to_string().contains("1   let"));
                assert!(
                    rows[first].copy.prefix
                        > band_width(
                            TranscriptKind::ToolResult.marker_for_width(usize::from(width))
                        )
                );
            }
            let last = rows.len() as i32;
            let frame =
                ui::plain_rows(&ui::render(&state, width, std::time::Instant::now()).buffer);
            selection::start_selection(&mut state.selection, i32::from(width) - 1, last);
            selection::update_selection(&mut state.selection, 0, first as i32 + 1);
            selection::finish_selection(&mut state.selection);
            assert!(state.copy_selection(&frame));
            assert_eq!(
                state.take_clipboard_text().as_deref(),
                Some(expected),
                "width={width}"
            );
        }
    }
}
