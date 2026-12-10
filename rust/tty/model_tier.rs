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
        let (subtle, highlight, selected) = picker_styles(theme);
        let mut lines = vec![
            Line::default(),
            Line::from(Span::styled(
                "─".repeat(usize::from(width.max(1))),
                theme.style("permission").unwrap_or_else(|| {
                    ratatui::style::Style::default().fg(ratatui::style::Color::Cyan)
                }),
            )),
            Line::from(Span::styled(
                "  Model Selection".to_owned(),
                highlight.add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "  Configure global Fast / Balance / Quality model mappings for Agent tasks."
                    .to_owned(),
                subtle,
            )),
            Line::default(),
            Line::from(Span::styled(
                "  Current model and mappings".to_owned(),
                highlight,
            )),
            Line::from(Span::styled(format!("  {}", self.summary), subtle)),
            Line::default(),
        ];
        let rows = [
            (
                "Fast Model",
                format!("Fast tier → {}", self.mapping("Fast")),
            ),
            (
                "Balance Model",
                format!("Balance tier → {}", self.mapping("Balance")),
            ),
            (
                "Quality Model",
                format!("Quality tier → {}", self.mapping("Quality")),
            ),
            ("Done", "Close model selection.".to_owned()),
        ];
        let index_width = rows.len().to_string().len() + 2;
        let label_width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
        for (index, (label, description)) in rows.into_iter().enumerate() {
            let marker = if self.focus == index { "❯" } else { " " };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(marker.to_owned(), selected),
                Span::raw(" "),
                Span::styled(
                    format!("{:<width$}", format!("{}.", index + 1), width = index_width),
                    subtle,
                ),
                Span::styled(
                    format!("{label:<label_width$}"),
                    if self.focus == index {
                        selected
                    } else {
                        ratatui::style::Style::default()
                    },
                ),
                Span::raw("  "),
                Span::styled(description, subtle),
            ]));
        }
        lines.push(Line::from(Span::styled(
            "  Enter to select · Esc to cancel",
            subtle.add_modifier(Modifier::ITALIC),
        )));
        picker_frame(lines, width)
    }
}



































































 
