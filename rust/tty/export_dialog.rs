//! `/export`'s two-step dialog.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{OverlayKey, picker_frame, picker_styles, ui};
use crate::tty::theme::Theme;

pub const CANCELLED: &str = "Export cancelled";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportDialogOutcome {
    Redraw,
    CopyToClipboard(String),
    SaveFile(String),
    Close(String),
    Ignore,
}

#[derive(Clone, Debug)]
pub struct ExportDialogState {
    content: String,
    filename: String,
    cursor: usize,
    selected: usize,
    show_filename: bool,
}

impl ExportDialogState {
    pub fn new(content: String, filename: String) -> Self {
        let cursor = filename.len();
        Self {
            content,
            filename,
            cursor,
            selected: 0,
            show_filename: false,
        }
    }

    pub fn apply(&mut self, key: OverlayKey) -> ExportDialogOutcome {
        if self.show_filename {
            return match key {
                OverlayKey::Submit => {
                    ExportDialogOutcome::SaveFile(normalize_export_filename(&self.filename))
                }
                OverlayKey::Cancel => {
                    self.show_filename = false;
                    ExportDialogOutcome::Redraw
                }
                OverlayKey::Backspace => {
                    if let Some((start, _)) =
                        self.filename[..self.cursor].char_indices().next_back()
                    {
                        self.filename.replace_range(start..self.cursor, "");
                        self.cursor = start;
                    }
                    ExportDialogOutcome::Redraw
                }
                OverlayKey::Delete => {
                    if let Some(character) = self.filename[self.cursor..].chars().next() {
                        let end = self.cursor + character.len_utf8();
                        self.filename.replace_range(self.cursor..end, "");
                    }
                    ExportDialogOutcome::Redraw
                }
                OverlayKey::Left => {
                    if let Some((start, _)) =
                        self.filename[..self.cursor].char_indices().next_back()
                    {
                        self.cursor = start;
                    }
                    ExportDialogOutcome::Redraw
                }
                OverlayKey::Right => {
                    if let Some(character) = self.filename[self.cursor..].chars().next() {
                        self.cursor += character.len_utf8();
                    }
                    ExportDialogOutcome::Redraw
                }
                OverlayKey::Char(character) if !character.is_control() => {
                    self.filename.insert(self.cursor, character);
                    self.cursor += character.len_utf8();
                    ExportDialogOutcome::Redraw
                }
                _ => ExportDialogOutcome::Ignore,
            };
        }
        match key {
            OverlayKey::Up | OverlayKey::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                ExportDialogOutcome::Redraw
            }
            OverlayKey::Down | OverlayKey::Char('j') => {
                self.selected = self.selected.saturating_add(1).min(1);
                ExportDialogOutcome::Redraw
            }
            OverlayKey::Submit if self.selected == 0 => {
                ExportDialogOutcome::CopyToClipboard(self.content.clone())
            }
            OverlayKey::Submit => {
                self.show_filename = true;
                ExportDialogOutcome::Redraw
            }
            OverlayKey::Cancel => ExportDialogOutcome::Close(CANCELLED.to_owned()),
            _ => ExportDialogOutcome::Ignore,
        }
    }

    pub fn render(&self, width: u16, theme: &Theme) -> ui::Rendered {
        let (subtle, highlight, selected) = picker_styles(theme);
        let mut lines = vec![
            Line::from(Span::styled(
                "Export Conversation".to_owned(),
                highlight.add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled("Select export method:".to_owned(), subtle)),
            Line::default(),
        ];
        if self.show_filename {
            lines.push(Line::from("Enter filename:"));
            lines.push(Line::default());
            lines.push(Line::from(vec![
                Span::raw("> "),
                Span::styled(self.filename.clone(), selected),
            ]));
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "Enter to save · Esc to go back".to_owned(),
                subtle.add_modifier(Modifier::ITALIC),
            )));
        } else {
            for (index, (label, description)) in [
                (
                    "Copy to clipboard",
                    "Copy the conversation to your system clipboard",
                ),
                (
                    "Save to file",
                    "Save the conversation to a file in the current directory",
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let focused = index == self.selected;
                let option = format!("{}. {label}", index + 1);
                lines.push(Line::from(vec![
                    Span::styled(if focused { "❯ " } else { "  " }, selected),
                    Span::styled(
                        format!("{option:<20}  "),
                        if focused { selected } else { Style::default() },
                    ),
                    Span::styled(description.to_owned(), subtle),
                ]));
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "Esc to cancel".to_owned(),
                subtle.add_modifier(Modifier::ITALIC),
            )));
        }
        if self.show_filename {
            // Keep the hardware caret at the actual insertion point. The
            // filename editor uses a byte cursor, while ratatui positions in
            // terminal cells, so measure the prefix in display columns.
            let column = 2 + ratatui::text::Span::raw(&self.filename[..self.cursor]).width();
            ui::dialog_frame_with_text_caret_at(lines, width, 5, column)
        } else {
            picker_frame(lines, width)
        }
    }
}

fn normalize_export_filename(filename: &str) -> String {
    if filename.ends_with(".txt") {
        return filename.to_owned();
    }
    match filename.rfind('.') {
        Some(index) if index + 1 < filename.len() => format!("{}.txt", &filename[..index]),
        _ => format!("{filename}.txt"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_choice_copies_to_the_clipboard() {
        let mut state = ExportDialogState {
            content: "hello".to_owned(),
            filename: "conversation.txt".to_owned(),
            cursor: "conversation.txt".len(),
            selected: 0,
            show_filename: false,
        };
        assert_eq!(
            state.apply(OverlayKey::Submit),
            ExportDialogOutcome::CopyToClipboard("hello".to_owned())
        );
    }

    #[test]
    fn file_choice_edits_a_filename_before_saving() {
        let mut state = ExportDialogState {
            content: "hello".to_owned(),
            filename: "conversation.txt".to_owned(),
            cursor: "conversation.txt".len(),
            selected: 0,
            show_filename: false,
        };
        state.apply(OverlayKey::Down);
        assert_eq!(state.apply(OverlayKey::Submit), ExportDialogOutcome::Redraw);
        state.apply(OverlayKey::Backspace);
        state.apply(OverlayKey::Char('x'));
        assert_eq!(
            state.apply(OverlayKey::Submit),
            ExportDialogOutcome::SaveFile("conversation.txt".to_owned())
        );
    }

    #[test]
    fn filenames_are_normalized_like_the_legacy_dialog() {
        for (input, expected) in [
            ("foo.json", "foo.txt"),
            ("foo", "foo.txt"),
            ("foo.tar.gz", "foo.tar.txt"),
            ("conversation.txx", "conversation.txt"),
            ("kept.txt", "kept.txt"),
            (".env", ".txt"),
            ("foo.", "foo..txt"),
        ] {
            assert_eq!(normalize_export_filename(input), expected, "{input}");
        }
    }

    #[test]
    fn filename_input_edits_at_the_cursor() {
        let mut state = ExportDialogState::new("hello".to_owned(), "abc.txt".to_owned());
        state.apply(OverlayKey::Down);
        state.apply(OverlayKey::Submit);
        for _ in 0..4 {
            state.apply(OverlayKey::Left);
        }
        state.apply(OverlayKey::Char('X'));
        assert_eq!(
            state.apply(OverlayKey::Submit),
            ExportDialogOutcome::SaveFile("abcX.txt".to_owned())
        );
    }

    #[test]
    fn filename_step_keeps_the_export_method_subtitle() {
        let mut state = ExportDialogState::new("hello".to_owned(), "a.txt".to_owned());
        state.apply(OverlayKey::Down);
        state.apply(OverlayKey::Submit);
        let rendered = state.render(80, &crate::tty::theme::Theme::from_name("dark"));
        let lines = ui::lines_at(&rendered.buffer, crate::tty::colour::LEVEL_NONE);
        assert_eq!(lines[0], "Export Conversation");
        assert_eq!(lines[1], "Select export method:");
        assert_eq!(lines[2], "");
        assert_eq!(lines[3], "Enter filename:");
        assert_eq!(lines[4], "");
        assert_eq!(lines[5], "> a.txt");
    }
}
