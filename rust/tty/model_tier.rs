use super::model_picker::{ModelPickerCatalog, ModelPickerOption, ModelTier};
use super::{OverlayKey, picker_frame, picker_styles, ui};

pub(crate) fn picker_catalog(
    mut catalog: ModelPickerCatalog,
    mapping: Option<&serde_json::Value>,
) -> super::InteractiveReply {
    let model = mapping.and_then(|v| v.as_str().or_else(|| v.get("model")?.as_str()));
    let provider = mapping.and_then(|v| v.get("providerId")?.as_str());
    let default = ModelPickerOption {
        model: None,
        is_literal_model: false,
        provider_id: None,
        label: "Default".into(),
        description: "Clear this tier mapping (inherits the main model unless mapped elsewhere)."
            .into(),
        effort: Default::default(),
    };
    catalog.options.retain(|row| row.model.is_some());
    catalog.options.insert(0, default);
    catalog.initial = model.map(str::to_owned);
    catalog.initial_provider_id = provider.map(str::to_owned);
    catalog.current_label = catalog.initial.clone();
    if !catalog
        .options
        .iter()
        .any(|row| row.model.as_deref() == model && row.provider_id.as_deref() == provider)
    {
        catalog.options.push(ModelPickerOption {
            model: catalog.initial.clone(),
            is_literal_model: false,
            provider_id: catalog.initial_provider_id.clone(),
            label: model.unwrap_or("Default").to_owned(),
            description: "Current tier mapping".into(),
            effort: Default::default(),
        });
    }
    // Selecting a tier does not change the main session's effort or fast mode.
    for row in &mut catalog.options {
        row.effort.supported = false;
    }
    catalog.fast_mode_notice = None;
    super::InteractiveReply::ModelCatalog(catalog)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelTierOutcome {
    Choose(ModelTier),
    Done(String),
    Cancel,
}

#[derive(Clone, Debug)]
pub struct ModelTierState {
    summary: String,
    focus: usize,
}

impl ModelTierState {
    pub fn new(summary: String) -> Self {
        Self { summary, focus: 0 }
    }

    pub fn apply(&mut self, key: OverlayKey) -> Option<ModelTierOutcome> {
        match key {
            OverlayKey::Up | OverlayKey::Char('k') => {
                self.focus = (self.focus + 3) % 4;
                None
            }
            OverlayKey::Down | OverlayKey::Char('j') => {
                self.focus = (self.focus + 1) % 4;
                None
            }
            OverlayKey::Submit => Some(match ModelTier::ALL.get(self.focus) {
                Some(&tier) => ModelTierOutcome::Choose(tier),
                None => ModelTierOutcome::Done(format!("Updated model mappings: {}", self.summary)),
            }),
            OverlayKey::Cancel => Some(ModelTierOutcome::Cancel),
            _ => None,
        }
    }

    fn mapping(&self, tier: &str) -> &str {
        self.summary
            .split(" · ")
            .find_map(|part| part.strip_prefix(tier))
            .unwrap_or("Default")
            .trim()
    }

    pub fn render(&self, width: u16, theme: &crate::tty::theme::Theme) -> ui::Rendered {
        use ratatui::{
            style::Modifier,
            text::{Line, Span},
        };
        let width = width.max(1);
        let (subtle, _highlight, selected) = picker_styles(theme);
        let inset = usize::from(width >= 16);
        let labels = ["Fast", "Balance", "Quality", "Done"];
        let mut lines = vec![Line::from(vec![
            Span::raw(" ".repeat(inset)),
            Span::styled("Model tiers", selected.add_modifier(Modifier::BOLD)),
        ])];
        let subtitle = "Choose a default model for each task tier.";
        if Span::raw(subtitle).width() + inset <= usize::from(width) {
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(inset)),
                Span::styled(subtitle, subtle),
            ]));
        }
        let index_width = 1;
        let label_width = 7;
        let value_width = usize::from(width)
            .saturating_sub(inset + 1 + 1 + index_width + 1 + label_width + 2)
            .max(1);
        for (index, label) in labels.iter().enumerate() {
            let focused = self.focus == index;
            let marker = if focused { "›" } else { " " };
            let value = match index {
                0 => self.mapping("Fast"),
                1 => self.mapping("Balance"),
                2 => self.mapping("Quality"),
                _ => "Close model tiers",
            };
            let label_style = if focused {
                selected.add_modifier(Modifier::BOLD)
            } else {
                ratatui::style::Style::default()
            };
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(inset)),
                Span::styled(marker, selected),
                Span::raw(" "),
                Span::styled(format!("{}.", index + 1), subtle),
                Span::raw(" "),
                Span::styled(format!("{label:<label_width$}"), label_style),
                Span::raw("  "),
                Span::styled(super::truncate_to_width(value, value_width), subtle),
            ]));
        }
        let footer = if width <= 40 {
            "Enter choose · Esc close"
        } else {
            "↑/↓ move · Enter choose · Esc close"
        };
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(inset)),
            Span::styled(
                super::truncate_to_width(footer, usize::from(width).saturating_sub(inset)),
                subtle,
            ),
        ]));
        picker_frame(lines, width)
    }
}

#[cfg(test)]
mod model_tier_render_tests {
    use super::ModelTierState;
    use crate::tty::theme::Theme;
    use ratatui::layout::Position;

    fn rows(rendered: &crate::tty::ui::Rendered) -> Vec<String> {
        (0..rendered.buffer.area.height)
            .map(|y| {
                let mut row = String::new();
                for x in 0..rendered.buffer.area.width {
                    if let Some(cell) = rendered.buffer.cell(Position::new(x, y)) {
                        row.push_str(cell.symbol());
                    }
                }
                row
            })
            .collect()
    }

    #[test]
    fn tier_picker_stays_bounded_at_common_terminal_widths() {
        let picker =
            ModelTierState::new("Fast model-a · Balance model-b · Quality model-c".to_owned());
        let theme = Theme::default();
        for width in [30, 40, 80, 120] {
            let rendered = picker.render(width, &theme);
            let text = rows(&rendered).join("\n");
            assert_eq!(rendered.buffer.area.width, width);
            for label in ["Fast", "Balance", "Quality", "Done"] {
                assert!(text.contains(label));
            }
        }
    }
}
