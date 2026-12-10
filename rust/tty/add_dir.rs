use super::{MultiLineInput, OverlayKey, picker_frame, picker_styles, ui};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddDirState {
    input: MultiLineInput,
    remember: bool,
}

impl AddDirState {
    pub fn new(initial: &str) -> Self {
        let mut state = Self {
            input: MultiLineInput::new(),
            remember: false,
        };
        state.input.set_text(initial);
        state.input.end();
        state
    }

    pub(super) fn insert_text(&mut self, text: &str) {
        self.input.insert_str(text);
    }

    pub fn apply(&mut self, key: OverlayKey) -> Option<Option<(String, bool)>> {
        match key {
            OverlayKey::Char(character) => {
                self.input.insert_char(character);
                None
            }
            OverlayKey::Backspace => {
                self.input.backspace();
                None
            }
            OverlayKey::Left => {
                self.input.move_left();
                None
            }
            OverlayKey::Right => {
                self.input.move_right();
                None
            }
            OverlayKey::Tab | OverlayKey::BackTab => {
                self.remember = !self.remember;
                None
            }
            OverlayKey::Submit => {
                let path = self.input.text().trim().to_owned();
                (!path.is_empty()).then_some(Some((path, self.remember)))
            }
            OverlayKey::Cancel => Some(None),
            _ => None,
        }
    }

    pub fn render(&self, width: u16, theme: &crate::tty::theme::Theme) -> ui::Rendered {
        use ratatui::{
            style::Modifier,
            text::{Line, Span},
        };
        let (subtle, highlight, selected) = picker_styles(theme);
        let value = self.input.text();
        let lines = vec![
            Line::from(Span::styled(
                "Add working directory".to_owned(),
                highlight.add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Enter a directory path to grant access.".to_owned(),
                subtle,
            )),
            Line::default(),
            Line::from(Span::styled(
                format!(
                    "❯ {}",
                    if value.is_empty() {
                        "Enter directory path"
                    } else {
                        value.as_str()
                    }
                ),
                selected,
            )),
            Line::from(Span::styled(
                format!(
                    "[{}] Remember to local settings (Tab to change)",
                    if self.remember { "x" } else { " " }
                ),
                subtle,
            )),
            Line::from(Span::styled(
                "Enter to save · Esc to cancel".to_owned(),
                subtle,
            )),
        ];
        picker_frame(lines, width)
    }
}


















 
