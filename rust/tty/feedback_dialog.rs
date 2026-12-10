use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use super::{MultiLineInput, OverlayKey, picker_frame, picker_styles, ui};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Input,
    Consent,
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedbackOutcome {
    Redraw,
    Close(String),
}

#[derive(Clone, Debug)]
pub struct FeedbackDialogState {
    input: MultiLineInput,
    step: Step,
}

impl FeedbackDialogState {
    pub fn new(initial: &str) -> Self {
        let mut input = MultiLineInput::new();
        input.set_text(initial);
        input.end();
        Self {
            input,
            step: Step::Input,
        }
    }

    pub fn apply(&mut self, key: OverlayKey) -> FeedbackOutcome {
        match self.step {
            Step::Input => match key {
                OverlayKey::Char(character) => {
                    self.input.insert_char(character);
                }
                OverlayKey::Backspace => {
                    self.input.backspace();
                }
                OverlayKey::Left => {
                    self.input.move_left();
                }
                OverlayKey::Right => {
                    self.input.move_right();
                }
                OverlayKey::Submit => self.step = Step::Consent,
                OverlayKey::Cancel => {
                    return FeedbackOutcome::Close("Feedback / bug report cancelled".to_owned());
                }
                _ => {}
            },
            Step::Consent => match key {
                OverlayKey::Submit | OverlayKey::Char(' ') => self.step = Step::Done,
                OverlayKey::Cancel => {
                    return FeedbackOutcome::Close("Feedback / bug report cancelled".to_owned());
                }
                _ => {}
            },
            Step::Done => {
                if key == OverlayKey::Submit {
                    let description = self.input.text();
                    let url = crate::commands::feedback_issue_url(&description);
                    return FeedbackOutcome::Close(match crate::commands::open_browser(&url) {
                        Ok(()) => "GitHub issue draft opened".to_owned(),
                        Err(error) => format!("Could not open browser: {error:#}\n{url}"),
                    });
                }
                return FeedbackOutcome::Close("Feedback / bug report closed".to_owned());
            }
        }
        FeedbackOutcome::Redraw
    }

    pub fn render(&self, width: u16, theme: &crate::tty::theme::Theme) -> ui::Rendered {
        let (subtle, highlight, selected) = picker_styles(theme);
        let mut lines = vec![
            Line::from(Span::styled(
                "Submit Feedback / Bug Report",
                highlight.add_modifier(Modifier::BOLD),
            )),
            Line::default(),
        ];
        match self.step {
            Step::Input => {
                lines.push(Line::from("Describe the issue below:"));
                lines.push(Line::default());
                let value = self.input.text();
                let empty = value.is_empty();
                lines.push(Line::from(Span::styled(
                    if empty {
                        "Type your feedback…".to_owned()
                    } else {
                        value
                    },
                    if empty { subtle } else { selected },
                )));
                lines.push(Line::default());
                lines.push(Line::from(Span::styled(
                    "Enter to continue · Esc to cancel",
                    subtle,
                )));
            }
            Step::Consent => {
                lines.push(Line::from("The GitHub issue draft will include:"));
                lines.push(Line::from(vec![
                    Span::raw("  - Your feedback / bug description: "),
                    Span::styled(self.input.text().to_owned(), subtle),
                ]));
                lines.push(Line::from(vec![
                    Span::raw("  - Environment info: "),
                    Span::styled(
                        format!(
                            "{}, {}, v{}",
                            std::env::consts::OS,
                            crate::commands::detect_terminal()
                                .unwrap_or_else(|| "(undetected)".to_owned()),
                            env!("CARGO_PKG_VERSION")
                        ),
                        subtle,
                    ),
                ]));
                lines.push(Line::from(Span::styled(
                    "No conversation content, files, or credentials are attached.",
                    subtle,
                )));
                lines.push(Line::default());
                lines.push(Line::from("Press Enter to confirm and prepare the draft."));
                lines.push(Line::from(Span::styled(
                    "Enter to continue · Esc to cancel",
                    subtle,
                )));
            }
            Step::Done => {
                lines.push(Line::from(Span::styled(
                    "GitHub issue draft ready.",
                    theme.style("success").unwrap_or_default(),
                )));
                lines.push(Line::default());
                lines.push(Line::from(
                    "Press Enter to open your browser and draft a GitHub issue, or any other key to close.",
                ));
            }
        }
        picker_frame(lines, width)
    }
}



































 
