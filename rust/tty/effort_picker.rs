//! Local `/effort` chooser. Moving the cursor never changes the live request.

use super::{OverlayKey, picker_styles, ui};

const LEVELS: [&str; 7] = ["auto", "none", "low", "medium", "high", "xhigh", "max"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortSelection {
    pub level: String,
    pub persist: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffortPickerOutcome {
    Redraw,
    Ignore,
    Cancel,
    Select(EffortSelection),
}

#[derive(Clone, Debug)]
pub struct EffortPickerState {
    focus: usize,
    current: String,
    report: String,
    override_note: Option<String>,
    error: Option<String>,
}

impl EffortPickerState {
    pub fn new(level: Option<&str>, report: String, override_note: Option<String>) -> Self {
        let current = level.unwrap_or("auto").to_owned();
        Self {
            focus: LEVELS
                .iter()
                .position(|&level| level == current)
                .unwrap_or(0),
            current,
            report,
            override_note,
            error: None,
        }
    }

    pub fn set_error(&mut self, error: String) {
        self.error = Some(error);
    }

    pub fn apply(&mut self, key: OverlayKey) -> EffortPickerOutcome {
        match key {
            OverlayKey::Left | OverlayKey::Up | OverlayKey::Char('h' | 'k') => {
                self.focus = self.focus.saturating_sub(1);
            }
            OverlayKey::Right | OverlayKey::Down | OverlayKey::Char('l' | 'j') => {
                self.focus = (self.focus + 1).min(LEVELS.len() - 1);
            }
            OverlayKey::Top => self.focus = 0,
            OverlayKey::Bottom => self.focus = LEVELS.len() - 1,
            OverlayKey::Submit | OverlayKey::Char('s') => {
                let level = LEVELS[self.focus];
                return EffortPickerOutcome::Select(EffortSelection {
                    level: level.to_owned(),
                    persist: key == OverlayKey::Submit && level != "max",
                });
            }
            OverlayKey::Cancel => return EffortPickerOutcome::Cancel,
            _ => return EffortPickerOutcome::Ignore,
        }
        self.error = None;
        EffortPickerOutcome::Redraw
    }

    pub fn render(&self, width: u16, theme: &crate::tty::theme::Theme) -> ui::Rendered {
        use ratatui::{
            style::Modifier,
            text::{Line, Span},
        };

        let width = width.max(1);
        let (subtle, highlight, selected) = picker_styles(theme);
        let level = LEVELS[self.focus];
        let active = if level == "max" {
            super::ui::design::max_effort_style(theme)
        } else {
            selected.add_modifier(Modifier::BOLD)
        };
        let mut lines = vec![
            Line::from(Span::styled("Effort", highlight)),
            Line::from(Span::styled(
                format!("Selected: {} · Request: {}", self.current, self.report),
                subtle,
            )),
            Line::default(),
        ];
        let focus_row;
        if width >= 60 {
            let slot = (usize::from(width).saturating_sub(4) / LEVELS.len()).min(10);
            let scale_width = slot * LEVELS.len();
            let indent = " ".repeat((usize::from(width) - scale_width) / 2);
            lines.push(Line::from(Span::styled(
                format!("{indent}Faster{}Smarter", " ".repeat(scale_width - 13)),
                subtle,
            )));
            lines.push(Line::from(Span::styled(
                format!(
                    "{indent}{}▲{}",
                    "─".repeat(self.focus * slot + slot / 2),
                    "─".repeat(scale_width - self.focus * slot - slot / 2 - 1),
                ),
                subtle,
            )));
            focus_row = lines.len();
            let mut labels = vec![Span::raw(indent)];
            for (index, label) in LEVELS.iter().enumerate() {
                labels.push(Span::styled(
                    format!("{label:^slot$}"),
                    if index == self.focus { active } else { subtle },
                ));
            }
            lines.push(Line::from(labels));
        } else {
            // A stacked scale keeps every label readable on narrow terminals.
            focus_row = lines.len() + self.focus;
            for (index, label) in LEVELS.iter().enumerate() {
                lines.push(Line::from(Span::styled(
                    format!("{} {label}", if index == self.focus { "❯" } else { " " }),
                    if index == self.focus { active } else { subtle },
                )));
            }
        }
        lines.push(Line::default());
        match level {
            "max" => lines.push(Line::from(Span::styled(
                "May use excessive tokens and cause long response times or overthinking. Use sparingly for the hardest tasks. Max applies to this session only.",
                subtle,
            ))),
            "auto" => lines.push(Line::from(Span::styled(
                "The provider chooses the effort level.",
                subtle,
            ))),
            "none" => lines.push(Line::from(Span::styled(
                "Disable thinking when supported; auto instead leaves the effort level unset.",
                subtle,
            ))),
            _ => {}
        }
        if let Some(note) = &self.override_note {
            lines.push(Line::from(Span::styled(note.clone(), subtle)));
        }
        if let Some(error) = &self.error {
            lines.push(Line::from(Span::styled(
                error.clone(),
                theme.style("error").unwrap_or(subtle),
            )));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            if level == "max" {
                "←/→ to adjust · Enter to use this session only · Esc to cancel"
            } else {
                "←/→ to adjust · s for this session only · Enter to save · Esc to cancel"
            },
            subtle,
        )));
        ui::dialog_frame_with_focus(lines, width, Some(focus_row))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker(level: Option<&str>) -> EffortPickerState {
        EffortPickerState::new(level, "test provider".into(), None)
    }

    #[test]
    fn opens_at_current_level_and_confirms_without_moving() {
        for level in LEVELS {
            let mut state = picker(Some(level));
            assert_eq!(
                state.apply(OverlayKey::Submit),
                EffortPickerOutcome::Select(EffortSelection {
                    level: level.into(),
                    persist: level != "max",
                })
            );
        }
        assert_eq!(picker(None).focus, 0);
    }

    #[test]
    fn arrows_clamp_and_session_shortcut_never_saves() {
        let mut state = picker(Some("high"));
        state.apply(OverlayKey::Right);
        assert_eq!(LEVELS[state.focus], "xhigh");
        assert_eq!(
            state.apply(OverlayKey::Char('s')),
            EffortPickerOutcome::Select(EffortSelection {
                level: "xhigh".into(),
                persist: false,
            })
        );
        for _ in 0..20 {
            state.apply(OverlayKey::Right);
        }
        assert_eq!(LEVELS[state.focus], "max");
        for _ in 0..20 {
            state.apply(OverlayKey::Left);
        }
        assert_eq!(LEVELS[state.focus], "auto");
        assert_eq!(state.current, "high", "navigation is only a preview");
        assert_eq!(state.apply(OverlayKey::Cancel), EffortPickerOutcome::Cancel);
    }

    #[test]
    fn vertical_navigation_and_ignored_keys() {
        let mut state = picker(Some("high"));
        state.apply(OverlayKey::Up);
        assert_eq!(LEVELS[state.focus], "medium");
        state.apply(OverlayKey::Down);
        assert_eq!(LEVELS[state.focus], "high");
        assert_eq!(state.apply(OverlayKey::Tab), EffortPickerOutcome::Ignore);
        assert_eq!(LEVELS[state.focus], "high");
    }

    #[test]
    fn render_keeps_labels_warning_and_override_visible() {
        let mut state = EffortPickerState::new(
            Some("max"),
            "requested high".into(),
            Some("CLAUDE_CODE_EFFORT_LEVEL=high overrides this preference.".into()),
        );
        state.set_error("Could not save: read-only settings".into());
        let theme = crate::tty::theme::Theme::from_name("dark");
        for width in [1, 20, 59, 60, 80, 140] {
            let rendered = state.render(width, &theme);
            assert_eq!(rendered.buffer.area.width, width);
            assert!(rendered.caret.is_none());
            let text = rendered
                .buffer
                .content
                .chunks(usize::from(width))
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join(" ");
            if width >= 60 {
                for label in LEVELS {
                    assert!(text.contains(label));
                }
                assert!(text.contains("excessive tokens"));
                assert!(text.contains("CLAUDE_CODE_EFFORT_LEVEL=high"));
                assert!(text.contains("Could not save"));
                assert!(!text.contains("Enter to save"));
            }
        }
    }

    #[test]
    fn max_selection_matches_xhigh_color_and_uses_subtle_explanation() {
        let theme = crate::tty::theme::Theme::from_name("dark");
        let selected_color = |level| {
            let rendered = picker(Some(level)).render(100, &theme);
            let rows = rendered.buffer.content.chunks(100).collect::<Vec<_>>();
            let (row, column) = rows
                .iter()
                .enumerate()
                .find_map(|(row, cells)| {
                    let text = cells.iter().map(|cell| cell.symbol()).collect::<String>();
                    let is_effort_scale = LEVELS.iter().all(|label| text.contains(label));
                    is_effort_scale
                        .then(|| text.find(level).map(|column| (row, column)))
                        .flatten()
                })
                .expect("selected effort label");
            rendered.buffer[(column as u16, row as u16)].fg
        };

        assert_eq!(selected_color("max"), selected_color("xhigh"));
        assert_eq!(
            selected_color("max"),
            crate::tty::ui::design::max_effort_style(&theme).fg.unwrap()
        );

        let rendered = picker(Some("max")).render(100, &theme);
        let rows = rendered.buffer.content.chunks(100).collect::<Vec<_>>();
        let (row, column) = rows
            .iter()
            .enumerate()
            .find_map(|(row, cells)| {
                let text = cells.iter().map(|cell| cell.symbol()).collect::<String>();
                text.find("May use excessive tokens")
                    .map(|column| (row, column))
            })
            .expect("max explanation");
        assert_eq!(
            rendered.buffer[(column as u16, row as u16)].fg,
            theme.color("subtle").unwrap_or_default()
        );
    }

    fn viewport() -> super::super::InteractiveState {
        super::super::InteractiveState::with_history(
            super::super::HistoryStore::in_memory("effort-test", None),
            (80, 24),
        )
    }

    fn mount(state: &mut super::super::InteractiveState) {
        use super::super::{InteractiveReply, InteractiveRequest};
        assert!(super::super::mount_effort_picker(state, &mut |request| {
            assert_eq!(request, InteractiveRequest::LoadEffortPicker);
            crate::async_host::immediate(Ok(InteractiveReply::EffortPicker {
                level: Some("high".into()),
                report: "requested high".into(),
                override_note: None,
            }))
        }));
    }

    #[test]
    fn real_enter_submit_opens_picker_and_confirm_emits_only_local_selection() {
        use super::super::{InputEvent, InteractiveOutcome};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use std::time::Instant;

        let mut state = viewport();
        state.input.set_text("/effort");
        let event = state.map_key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            state.apply(event, Instant::now()),
            InteractiveOutcome::Submit("/effort".into())
        );
        mount(&mut state);
        assert!(!state.accepts_queued_host_command());
        for code in [KeyCode::Char('x'), KeyCode::Tab] {
            let event = state.map_key(&KeyEvent::new(code, KeyModifiers::NONE));
            assert_eq!(
                state.apply(event, Instant::now()),
                InteractiveOutcome::Ignore
            );
        }
        let event = state.map_key(&KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(
            state.apply(event, Instant::now()),
            InteractiveOutcome::Redraw
        );
        let event = state.map_key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            state.apply(event, Instant::now()),
            InteractiveOutcome::SelectEffort(EffortSelection {
                level: "xhigh".into(),
                persist: true,
            })
        );
        assert!(state.input.is_empty());
        // The picker stays mounted until the host acknowledges the write.
        assert!(state.effort_picker.is_some());
        assert_eq!(
            state.apply(InputEvent::Paste("/effort low".into()), Instant::now()),
            InteractiveOutcome::Ignore
        );
    }

    #[test]
    fn escape_and_control_c_cancel_without_touching_the_draft() {
        use super::super::InteractiveOutcome;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use std::time::Instant;

        for (code, modifiers) in [
            (KeyCode::Esc, KeyModifiers::NONE),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut state = viewport();
            state.input.set_text("draft");
            mount(&mut state);
            let event = state.map_key(&KeyEvent::new(code, modifiers));
            assert_eq!(
                state.apply(event, Instant::now()),
                InteractiveOutcome::Redraw
            );
            assert!(state.effort_picker.is_none());
            assert_eq!(state.input.text(), "draft");
        }
    }

    #[test]
    fn failed_save_keeps_picker_open_and_success_refreshes_identity() {
        use super::super::{ClientIdentity, CredentialStatus, InteractiveReply};

        let mut state = viewport();
        mount(&mut state);
        state
            .effort_picker
            .as_mut()
            .unwrap()
            .apply(OverlayKey::Right);
        assert!(
            super::super::apply_effort_selection_result(
                &mut state,
                Err(anyhow::anyhow!(
                    "could not save selected effort level to session"
                )),
            )
            .is_none()
        );
        assert_eq!(
            state.effort_picker.as_ref().unwrap().error.as_deref(),
            Some("Could not set effort: could not save selected effort level to session")
        );
        assert_eq!(LEVELS[state.effort_picker.as_ref().unwrap().focus], "xhigh");
        let notice = super::super::apply_effort_selection_result(
            &mut state,
            Ok(InteractiveReply::EffortSelected {
                client: ClientIdentity {
                    model_id: "test-model".into(),
                    deployment_origin: None,
                    model: "test-model".into(),
                    usage: None,
                    wire: crate::api::ProviderKind::Anthropic,
                    profile: None,
                    credential: CredentialStatus::NotChecked,
                    account_route: false,
                    effort: crate::api::EffortReport::Requested("low".into()),
                },
                notice: "Effort set to low (saved).".into(),
            }),
        );
        assert_eq!(notice.as_deref(), Some("Effort set to low (saved)."));
        assert!(state.effort_picker.is_none());
        assert_eq!(
            state.identity.effort,
            crate::api::EffortReport::Requested("low".into())
        );
        assert!(
            state
                .transcript
                .last()
                .unwrap()
                .text
                .contains("Effort set to low")
        );
    }

    #[test]
    fn full_viewport_renders_at_small_sizes() {
        use std::time::Instant;

        let mut state = viewport();
        mount(&mut state);
        state
            .effort_picker
            .as_mut()
            .unwrap()
            .apply(OverlayKey::Bottom);
        for width in [1, 20, 60, 80, 140] {
            for height in [3, 12, 24] {
                state.size = (width, height);
                let frame = ui::render(&state, width, Instant::now());
                assert_eq!(frame.buffer.area.width, width);
                assert!(frame.buffer.area.height <= height);
            }
        }
    }
}
