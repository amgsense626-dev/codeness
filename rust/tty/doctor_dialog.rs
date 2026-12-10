//! `/doctor`'s interactive Diagnostics pane.
//!
//! The headless command keeps the exhaustive text report; this pane mirrors the
//! compact `Doctor.tsx` surface users see in the TUI.

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use super::{OverlayKey, picker_frame, picker_styles, ui};
use crate::tty::theme::Theme;

pub const DISMISS_MESSAGE: &str = "Claude Code diagnostics dismissed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorDialogOutcome {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Redraw,
    Close,
    Ignore,
}

#[derive(Clone, Debug)]
pub struct DoctorDialogState {
    lines: Vec<String>,
}

impl DoctorDialogState {
    pub fn load() -> Self {
        Self {
            lines: crate::commands::doctor_dialog_lines(),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn apply(&mut self, key: OverlayKey) -> DoctorDialogOutcome {
        match key {
            OverlayKey::Submit | OverlayKey::Cancel => DoctorDialogOutcome::Close,
            _ => DoctorDialogOutcome::Ignore,
        }
    }

    pub fn render(&self, width: u16, theme: &Theme) -> ui::Rendered {
        let (subtle, highlight, _) = picker_styles(theme);
        let mut lines = Vec::with_capacity(self.lines.len());
        for (index, text) in self.lines.iter().enumerate() {
            let style = if index == 0 {
                highlight.add_modifier(Modifier::BOLD)
            } else {
                subtle
            };
            lines.push(Line::from(Span::styled(text.clone(), style)));
        }
        picker_frame(lines, width)
    }
}

































 
