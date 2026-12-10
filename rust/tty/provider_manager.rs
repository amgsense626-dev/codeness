use super::{MultiLineInput, OverlayKey, picker_frame, picker_styles, ui};
use crate::{
    config::{ProviderCatalog, ProviderCatalogEntry},
    provider_types::ApiFormat,
    provider_types::ProviderKind,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderManagerField {
    Name,
    BaseUrl,
    ApiKey,
    Model,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderManagerAction {
    Add,
    Edit {
        provider_id: String,
        field: ProviderManagerField,
        value: String,
    },
    EditType {
        provider_id: String,
        format: String,
    },
    Delete {
        provider_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderManagerOutcome {
    Ignore,
    Redraw,
    Close,
    Action(ProviderManagerAction),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProviderManagerScreen {
    List,
    Detail(String),
    EditType(String),
    EditText {
        provider_id: String,
        field: ProviderManagerField,
        title: String,
        placeholder: String,
    },
    ConfirmDelete(String),
}

#[derive(Clone, Debug)]
pub struct ProviderManagerState {
    catalog: ProviderCatalog,
    screen: ProviderManagerScreen,
    focus: usize,
    input: MultiLineInput,
}

impl ProviderManagerState {
    pub fn new(catalog: ProviderCatalog) -> Self {
        Self {
            catalog,
            screen: ProviderManagerScreen::List,
            focus: 0,
            input: MultiLineInput::new(),
        }
    }

    pub fn reload(&mut self, catalog: ProviderCatalog) {
        self.catalog = catalog;
        let id = match &self.screen {
            ProviderManagerScreen::Detail(id)
            | ProviderManagerScreen::EditType(id)
            | ProviderManagerScreen::EditText {
                provider_id: id, ..
            }
            | ProviderManagerScreen::ConfirmDelete(id) => Some(id.clone()),
            ProviderManagerScreen::List => None,
        };
        if id.is_some_and(|id| self.catalog.provider(&id).is_none()) {
            self.screen = ProviderManagerScreen::List;
            self.focus = 0;
        }
    }

    pub fn show_detail(&mut self, provider_id: &str) {
        if self.catalog.provider(provider_id).is_some() {
            self.screen = ProviderManagerScreen::Detail(provider_id.to_owned());
            self.focus = 0;
        }
    }

    fn move_focus(&mut self, delta: isize) {
        let len = match &self.screen {
            ProviderManagerScreen::List => self.catalog.providers.len() + 1,
            ProviderManagerScreen::Detail(_) => 6,
            ProviderManagerScreen::EditType(_) => 4,
            ProviderManagerScreen::EditText { .. } => return,
            ProviderManagerScreen::ConfirmDelete(_) => 2,
        };
        if len > 0 {
            self.focus = ((self.focus as isize + delta).rem_euclid(len as isize)) as usize;
        }
    }

    fn edit_text(&mut self, field: ProviderManagerField) {
        let ProviderManagerScreen::Detail(provider_id) = &self.screen else {
            return;
        };
        let (title, placeholder, value) = match field {
            ProviderManagerField::Name => (
                "Edit provider name",
                "Enter provider name",
                self.current_provider().map(|entry| entry.name.clone()),
            ),
            ProviderManagerField::BaseUrl => (
                "Edit base URL",
                "Enter base URL",
                self.current_provider()
                    .and_then(|entry| entry.base_url.clone()),
            ),
            ProviderManagerField::ApiKey => (
                "Edit API key",
                "Enter API key",
                self.current_provider()
                    .and_then(|entry| self.catalog.stored_api_key(&entry.id)),
            ),
            ProviderManagerField::Model => (
                "Edit default model",
                "Enter model ID",
                self.current_provider()
                    .and_then(|entry| entry.model.clone()),
            ),
        };
        self.input.set_text(&value.unwrap_or_default());
        self.input.end();
        self.screen = ProviderManagerScreen::EditText {
            provider_id: provider_id.clone(),
            field,
            title: title.to_owned(),
            placeholder: placeholder.to_owned(),
        };
    }

    fn current_provider(&self) -> Option<&ProviderCatalogEntry> {
        let id = match &self.screen {
            ProviderManagerScreen::Detail(id)
            | ProviderManagerScreen::EditType(id)
            | ProviderManagerScreen::EditText {
                provider_id: id, ..
            }
            | ProviderManagerScreen::ConfirmDelete(id) => id,
            ProviderManagerScreen::List => return None,
        };
        self.catalog.provider(id)
    }

    pub(super) fn text_input_active(&self) -> bool {
        matches!(self.screen, ProviderManagerScreen::EditText { .. })
    }

    pub(super) fn insert_text(&mut self, text: &str) -> ProviderManagerOutcome {
        if self.text_input_active() {
            self.input.insert_str(text);
            ProviderManagerOutcome::Redraw
        } else {
            ProviderManagerOutcome::Ignore
        }
    }

    pub fn apply(&mut self, key: OverlayKey) -> ProviderManagerOutcome {
        match key {
            OverlayKey::Char(character)
                if matches!(self.screen, ProviderManagerScreen::EditText { .. }) =>
            {
                self.input.insert_char(character);
                ProviderManagerOutcome::Redraw
            }
            OverlayKey::Up | OverlayKey::Char('k') => {
                self.move_focus(-1);
                ProviderManagerOutcome::Redraw
            }
            OverlayKey::Down | OverlayKey::Char('j') => {
                self.move_focus(1);
                ProviderManagerOutcome::Redraw
            }
            OverlayKey::Cancel => {
                self.screen = match &self.screen {
                    ProviderManagerScreen::List => return ProviderManagerOutcome::Close,
                    ProviderManagerScreen::Detail(_) => ProviderManagerScreen::List,
                    ProviderManagerScreen::EditType(id)
                    | ProviderManagerScreen::EditText {
                        provider_id: id, ..
                    }
                    | ProviderManagerScreen::ConfirmDelete(id) => {
                        ProviderManagerScreen::Detail(id.clone())
                    }
                };
                self.focus = 0;
                ProviderManagerOutcome::Redraw
            }
            OverlayKey::Backspace => {
                if matches!(self.screen, ProviderManagerScreen::EditText { .. }) {
                    self.input.backspace();
                    ProviderManagerOutcome::Redraw
                } else {
                    ProviderManagerOutcome::Ignore
                }
            }
            OverlayKey::Left => {
                if matches!(self.screen, ProviderManagerScreen::EditText { .. }) {
                    self.input.move_left();
                    ProviderManagerOutcome::Redraw
                } else {
                    ProviderManagerOutcome::Ignore
                }
            }
            OverlayKey::Right => {
                if matches!(self.screen, ProviderManagerScreen::EditText { .. }) {
                    self.input.move_right();
                    ProviderManagerOutcome::Redraw
                } else {
                    ProviderManagerOutcome::Ignore
                }
            }
            OverlayKey::Submit => self.submit(),
            _ => ProviderManagerOutcome::Ignore,
        }
    }

    fn submit(&mut self) -> ProviderManagerOutcome {
        match &self.screen {
            ProviderManagerScreen::List => {
                if let Some(entry) = self.catalog.providers.get(self.focus) {
                    let id = entry.id.clone();
                    self.screen = ProviderManagerScreen::Detail(id);
                    self.focus = 0;
                    ProviderManagerOutcome::Redraw
                } else {
                    ProviderManagerOutcome::Action(ProviderManagerAction::Add)
                }
            }
            ProviderManagerScreen::Detail(_) => {
                match self.focus {
                    0 => self.edit_text(ProviderManagerField::Name),
                    1 => {
                        let ProviderManagerScreen::Detail(id) = &self.screen else {
                            return ProviderManagerOutcome::Ignore;
                        };
                        self.screen = ProviderManagerScreen::EditType(id.clone());
                        self.focus = 0;
                    }
                    2 => self.edit_text(ProviderManagerField::BaseUrl),
                    3 => self.edit_text(ProviderManagerField::ApiKey),
                    4 => self.edit_text(ProviderManagerField::Model),
                    5 => {
                        let ProviderManagerScreen::Detail(id) = &self.screen else {
                            return ProviderManagerOutcome::Ignore;
                        };
                        self.screen = ProviderManagerScreen::ConfirmDelete(id.clone());
                        self.focus = 0;
                    }
                    _ => return ProviderManagerOutcome::Ignore,
                }
                ProviderManagerOutcome::Redraw
            }
            ProviderManagerScreen::EditType(provider_id) => {
                let format = match self.focus {
                    0 => "anthropic",
                    1 => "openai",
                    2 => "openai-responses",
                    3 => "gemini",
                    _ => return ProviderManagerOutcome::Ignore,
                };
                ProviderManagerOutcome::Action(ProviderManagerAction::EditType {
                    provider_id: provider_id.clone(),
                    format: format.to_owned(),
                })
            }
            ProviderManagerScreen::EditText {
                provider_id, field, ..
            } => ProviderManagerOutcome::Action(ProviderManagerAction::Edit {
                provider_id: provider_id.clone(),
                field: *field,
                value: self.input.text().trim().to_owned(),
            }),
            ProviderManagerScreen::ConfirmDelete(provider_id) => {
                if self.focus == 0 {
                    self.screen = ProviderManagerScreen::Detail(provider_id.clone());
                    self.focus = 0;
                    ProviderManagerOutcome::Redraw
                } else {
                    ProviderManagerOutcome::Action(ProviderManagerAction::Delete {
                        provider_id: provider_id.clone(),
                    })
                }
            }
        }
    }

    pub fn render(&self, width: u16, theme: &crate::tty::theme::Theme) -> ui::Rendered {
        use ratatui::{
            style::Modifier,
            text::{Line, Span},
        };
        let (subtle, highlight, selected) = picker_styles(theme);
        let mut lines = Vec::new();
        let title = match &self.screen {
            ProviderManagerScreen::List => "Providers".to_owned(),
            ProviderManagerScreen::Detail(_) => {
                let name = self
                    .current_provider()
                    .map(|entry| entry.name.as_str())
                    .unwrap_or("Provider");
                let index = self
                    .current_provider()
                    .and_then(|entry| {
                        self.catalog
                            .providers
                            .iter()
                            .position(|candidate| candidate.id == entry.id)
                    })
                    .unwrap_or(0);
                format!("{name} (#{:03})", index + 1)
            }
            ProviderManagerScreen::EditType(_) => "Edit API format".to_owned(),
            ProviderManagerScreen::EditText { title, .. } => title.clone(),
            ProviderManagerScreen::ConfirmDelete(_) => "Delete provider".to_owned(),
        };
        let subtitle = match &self.screen {
            ProviderManagerScreen::List => "Enter to view and edit a provider.".to_owned(),
            ProviderManagerScreen::Detail(_) => "Enter to edit a field. Esc to go back.".to_owned(),
            ProviderManagerScreen::EditType(_) => "Select the provider API type.".to_owned(),
            ProviderManagerScreen::EditText { .. } => "Enter to save. Esc to cancel.".to_owned(),
            ProviderManagerScreen::ConfirmDelete(_) => format!(
                "Delete {}?",
                self.current_provider()
                    .map(|entry| entry.name.as_str())
                    .unwrap_or("this provider")
            ),
        };
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "─".repeat(usize::from(width.max(1))),
            theme.style("permission").unwrap_or_else(|| {
                ratatui::style::Style::default().fg(ratatui::style::Color::Cyan)
            }),
        )));
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(title, highlight.add_modifier(Modifier::BOLD)),
        ]));
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(subtitle, subtle),
        ]));
        lines.push(Line::default());
        match &self.screen {
            ProviderManagerScreen::List => {
                let mut rows = self
                    .catalog
                    .providers
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| {
                        let current =
                            self.catalog.current_provider_id.as_deref() == Some(entry.id.as_str());
                        (
                            format!("{}{}", entry.name, if current { " *" } else { "" }),
                            format!("#{:03} · {}", index + 1, provider_list_format(entry)),
                        )
                    })
                    .collect::<Vec<_>>();
                rows.push((
                    "Add Provider...".to_owned(),
                    "Create a new provider".to_owned(),
                ));
                lines.extend(select_lines(&rows, self.focus, selected, subtle));
            }
            ProviderManagerScreen::Detail(_) => {
                if let Some(entry) = self.current_provider() {
                    let rows = [
                        format!("Name: {}", entry.name),
                        format!("API format: {}", provider_format(entry)),
                        format!(
                            "Base URL: {}",
                            entry.base_url.as_deref().unwrap_or("Not set")
                        ),
                        format!(
                            "API Key: {}",
                            if entry.has_api_key {
                                "Configured"
                            } else {
                                "Not set"
                            }
                        ),
                        format!(
                            "Default model: {}",
                            entry.model.as_deref().unwrap_or("Not set")
                        ),
                        "Delete provider".to_owned(),
                    ];
                    let descriptions = [
                        "Rename provider",
                        "Change API type",
                        "Edit endpoint URL",
                        "Edit API key",
                        "Edit default model",
                        "Remove this provider",
                    ];
                    let rows = rows
                        .into_iter()
                        .zip(descriptions)
                        .map(|(label, description)| (label, description.to_owned()))
                        .collect::<Vec<_>>();
                    lines.extend(select_lines(&rows, self.focus, selected, subtle));
                }
            }
            ProviderManagerScreen::EditType(_) => {
                let rows = [
                    ("Anthropic-compatible", "Anthropic API-compatible endpoint"),
                    (
                        "OpenAI Chat Completions",
                        "OpenAI-compatible Chat Completions API",
                    ),
                    ("OpenAI Responses API", "OpenAI-compatible Responses API"),
                    ("Gemini API", "Gemini-compatible endpoint"),
                ]
                .into_iter()
                .map(|(label, description)| (label.to_owned(), description.to_owned()))
                .collect::<Vec<_>>();
                lines.extend(select_lines(&rows, self.focus, selected, subtle));
            }
            ProviderManagerScreen::EditText {
                placeholder, field, ..
            } => {
                let value = self.input.text();
                let empty = value.is_empty();
                let masked = (*field == ProviderManagerField::ApiKey)
                    .then(|| "•".repeat(value.chars().count()));
                let shown = if empty {
                    placeholder.as_str()
                } else if let Some(masked) = masked.as_deref() {
                    masked
                } else {
                    value.as_str()
                };
                // `Dialog` renders inside `Pane`'s `paddingX={2}`, and the
                // rounded box spans that content width. The old arithmetic
                // wrote two columns past the frame, clipping the right edge.
                let card_width = usize::from(width.max(1)).saturating_sub(2);
                let border_fill = card_width.saturating_sub(4);
                let input_width = card_width.saturating_sub(5);
                lines.push(Line::from(Span::styled(
                    format!("  ╭{}╮", "─".repeat(border_fill)),
                    subtle,
                )));
                lines.push(Line::from(vec![
                    Span::styled("  │ ", subtle),
                    Span::styled(
                        format!("{shown:<input_width$}"),
                        if empty { subtle } else { selected },
                    ),
                    Span::styled("│", subtle),
                ]));
                lines.push(Line::from(Span::styled(
                    format!("  ╰{}╯", "─".repeat(border_fill)),
                    subtle,
                )));
                lines.push(Line::default());
                lines.push(Line::from(Span::styled(
                    "  Enter to save · Esc to cancel".to_owned(),
                    subtle,
                )));
            }
            ProviderManagerScreen::ConfirmDelete(_) => {
                let rows = [
                    ("Cancel", "Go back without deleting"),
                    ("Delete provider", "Remove this provider permanently"),
                ]
                .into_iter()
                .map(|(label, description)| (label.to_owned(), description.to_owned()))
                .collect::<Vec<_>>();
                lines.extend(select_lines(&rows, self.focus, selected, subtle));
            }
        }
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "Enter to confirm · Esc to cancel",
                subtle.add_modifier(Modifier::ITALIC),
            ),
        ]));
        if matches!(self.screen, ProviderManagerScreen::EditText { .. }) {
            // The input owns a real caret (including middle-of-string edits).
            // Keep its row/column in terminal cells instead of relying on the
            // selectable-row marker heuristic used by picker_frame.
            let input_width = usize::from(width.max(1)).saturating_sub(7).max(1);
            let layout = self.input.visual_layout_for(input_width as u16, false);
            ui::dialog_frame_with_text_caret_at(
                lines,
                width,
                6 + layout.caret_row,
                4 + layout.caret_column,
            )
        } else {
            picker_frame(lines, width)
        }
    }
}

fn select_lines(
    rows: &[(String, String)],
    focus: usize,
    selected: ratatui::style::Style,
    subtle: ratatui::style::Style,
) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::text::{Line, Span};

    const VISIBLE: usize = 10;
    let total = rows.len();
    if total == 0 {
        return Vec::new();
    }
    let start = focus
        .saturating_sub(VISIBLE - 1)
        .min(total.saturating_sub(VISIBLE));
    let end = (start + VISIBLE).min(total);
    let index_width = total.to_string().len() + 2;
    let max_label = (start..end)
        .filter_map(|index| rows.get(index))
        .map(|(label, _)| 2 + index_width + Span::raw(label.as_str()).width())
        .max()
        .unwrap_or(0);
    let indent = Span::raw("  ");
    let mut lines = Vec::with_capacity(end - start);
    for index in start..end {
        let (label, description) = &rows[index];
        let focused = index == focus;
        let marker = if focused {
            Span::styled("❯", selected)
        } else if index + 1 == end && end < total {
            Span::styled("↓", subtle)
        } else if index == start && start > 0 {
            Span::styled("↑", subtle)
        } else {
            Span::raw(" ")
        };
        let mut spans = vec![
            indent.clone(),
            marker,
            Span::raw(" "),
            Span::styled(
                format!("{:<width$}", format!("{}.", index + 1), width = index_width),
                subtle,
            ),
            Span::styled(
                label.clone(),
                if focused {
                    selected
                } else {
                    ratatui::style::Style::default()
                },
            ),
        ];
        let used = 2 + index_width + Span::raw(label.as_str()).width();
        if used < max_label {
            spans.push(Span::raw(" ".repeat(max_label - used)));
        }
        spans.push(Span::raw("  "));
        spans.push(Span::styled(description.clone(), subtle));
        lines.push(Line::from(spans));
    }
    lines
}

fn provider_list_format(entry: &ProviderCatalogEntry) -> String {
    match entry.provider {
        Some(ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses) => {
            "OpenAI-compatible".to_owned()
        }
        None if matches!(
            entry.api_format,
            ApiFormat::Openai | ApiFormat::OpenaiResponses
        ) =>
        {
            "OpenAI-compatible".to_owned()
        }
        _ => provider_format(entry),
    }
}

fn provider_format(entry: &ProviderCatalogEntry) -> String {
    match entry.provider {
        Some(ProviderKind::Anthropic) => "Anthropic-compatible".to_owned(),
        Some(ProviderKind::OpenAiChat) => "OpenAI Chat Completions".to_owned(),
        Some(ProviderKind::OpenAiResponses) => "OpenAI Responses API".to_owned(),
        Some(ProviderKind::Gemini) => "Gemini API".to_owned(),
        Some(kind) => kind.as_str().to_owned(),
        None => match entry.api_format {
            ApiFormat::Anthropic => "Anthropic-compatible".to_owned(),
            ApiFormat::Openai => "OpenAI Chat Completions".to_owned(),
            ApiFormat::OpenaiResponses => "OpenAI Responses API".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderCatalogBackend;

    fn plain_rows(rendered: &ui::Rendered) -> Vec<String> {
        ui::lines(&rendered.buffer)
            .iter()
            .map(|row| crate::tty::strip_ansi_sequences(row))
            .collect()
    }

    fn catalog() -> ProviderCatalog {
        ProviderCatalog {
            backend: ProviderCatalogBackend::Native,
            current_provider_id: Some("one".to_owned()),
            providers: vec![ProviderCatalogEntry {
                id: "one".to_owned(),
                name: "Provider 1".to_owned(),
                api_format: ApiFormat::Openai,
                provider: Some(ProviderKind::OpenAiChat),
                base_url: Some("http://127.0.0.1:9/v1".to_owned()),
                model: Some("demo".to_owned()),
                saved_models: vec!["demo".to_owned()],
                has_api_key: true,
            }],
        }
    }

    #[test]
    fn list_formats_openai_by_api_format_when_the_kind_field_is_absent() {
        let mut catalog = catalog();
        let mut entry = catalog.providers.remove(0);
        entry.provider = None;
        entry.api_format = ApiFormat::Openai;
        assert_eq!(provider_list_format(&entry), "OpenAI-compatible");
        assert_eq!(provider_format(&entry), "OpenAI Chat Completions");
        entry.api_format = ApiFormat::OpenaiResponses;
        assert_eq!(provider_list_format(&entry), "OpenAI-compatible");
    }

    #[test]
    fn list_enters_detail_and_exposes_every_legacy_field() {
        let mut state = ProviderManagerState::new(catalog());
        assert_eq!(
            state.apply(OverlayKey::Submit),
            ProviderManagerOutcome::Redraw
        );
        assert!(matches!(state.screen, ProviderManagerScreen::Detail(_)));
        let rendered = state.render(100, &crate::tty::theme::Theme::from_name("dark"));
        let rows = plain_rows(&rendered);
        let text = rows.join("\n");
        for expected in [
            "Name: Provider 1",
            "API format:",
            "Base URL:",
            "API Key: Configured",
            "Default model: demo",
            "Delete provider",
            "Enter to confirm · Esc to cancel",
        ] {
            assert!(text.contains(expected), "{expected} missing from {text}");
        }
        assert_eq!(rows[0], "", "Pane's paddingTop");
        assert!(
            rows[1].chars().all(|character| character == '─'),
            "{rows:?}"
        );
        assert!(rows[2].starts_with("  Provider 1"), "{rows:?}");
    }

    #[test]
    fn list_and_confirm_pages_use_doge_indexes_and_delete_copy() {
        let mut state = ProviderManagerState::new(catalog());
        let rendered = state.render(100, &crate::tty::theme::Theme::from_name("dark"));
        let text = plain_rows(&rendered).join("\n");
        assert!(text.contains("❯ 1. Provider 1 *"), "{text}");
        assert!(text.contains("#001 · OpenAI-compatible"), "{text}");
        assert!(text.contains("2. Add Provider..."), "{text}");

        state.show_detail("one");
        for _ in 0..5 {
            state.apply(OverlayKey::Down);
        }
        state.apply(OverlayKey::Submit);
        let text =
            plain_rows(&state.render(100, &crate::tty::theme::Theme::from_name("dark"))).join("\n");
        assert!(text.contains("Delete Provider 1?"), "{text}");
        assert!(text.contains("Delete provider"), "{text}");
        assert!(text.contains("Remove this provider permanently"), "{text}");
    }

    #[test]
    fn add_and_delete_are_actions_not_fake_local_writes() {
        let mut state = ProviderManagerState::new(catalog());
        state.apply(OverlayKey::Down);
        assert_eq!(
            state.apply(OverlayKey::Submit),
            ProviderManagerOutcome::Action(ProviderManagerAction::Add)
        );
        state.show_detail("one");
        for _ in 0..5 {
            state.apply(OverlayKey::Down);
        }
        state.apply(OverlayKey::Submit);
        state.apply(OverlayKey::Down);
        assert_eq!(
            state.apply(OverlayKey::Submit),
            ProviderManagerOutcome::Action(ProviderManagerAction::Delete {
                provider_id: "one".to_owned()
            })
        );
    }

    #[test]
    fn text_edit_preserves_the_typed_value_and_cancel_returns_to_detail() {
        let mut state = ProviderManagerState::new(catalog());
        state.show_detail("one");
        state.apply(OverlayKey::Down);
        state.apply(OverlayKey::Down);
        state.apply(OverlayKey::Submit);
        for _ in 0..64 {
            state.apply(OverlayKey::Backspace);
        }
        for character in "new-url".chars() {
            state.apply(OverlayKey::Char(character));
        }
        assert_eq!(
            state.apply(OverlayKey::Submit),
            ProviderManagerOutcome::Action(ProviderManagerAction::Edit {
                provider_id: "one".to_owned(),
                field: ProviderManagerField::BaseUrl,
                value: "new-url".to_owned(),
            })
        );
        state.apply(OverlayKey::Cancel);
        assert!(matches!(state.screen, ProviderManagerScreen::Detail(_)));
    }

    #[test]
    fn provider_text_editor_accepts_pasted_text_and_treats_jk_as_text() {
        let mut state = ProviderManagerState::new(catalog());
        assert_eq!(state.insert_text("ignored"), ProviderManagerOutcome::Ignore);
        state.show_detail("one");
        state.apply(OverlayKey::Down);
        state.apply(OverlayKey::Down);
        state.apply(OverlayKey::Submit);
        state.input.set_text("/v1/");
        state.input.end();
        state.input.move_left();
        assert_eq!(state.insert_text("界jk"), ProviderManagerOutcome::Redraw);
        assert_eq!(state.input.text(), "/v1界jk/");
        assert_eq!(
            state.apply(OverlayKey::Char('k')),
            ProviderManagerOutcome::Redraw
        );
        assert_eq!(state.input.text(), "/v1界jkk/");
        assert_eq!(
            state.apply(OverlayKey::Char('j')),
            ProviderManagerOutcome::Redraw
        );
        assert_eq!(state.input.text(), "/v1界jkkj/");
    }

    #[test]
    fn host_routes_paste_only_to_the_active_provider_text_editor() {
        use super::super::{HistoryStore, InputEvent, InteractiveOutcome, InteractiveState};

        let now = std::time::Instant::now();
        let mut catalog = catalog();
        catalog.providers[0].base_url = None;
        let mut state = InteractiveState::with_history(
            HistoryStore::in_memory("project", Some("s".into())),
            (100, 24),
        );
        state.provider_manager = Some(ProviderManagerState::new(catalog));
        assert_eq!(
            state.apply(InputEvent::Paste("ignored".into()), now),
            InteractiveOutcome::Ignore
        );
        for event in [
            InputEvent::Submit,
            InputEvent::Down,
            InputEvent::Down,
            InputEvent::Submit,
        ] {
            state.apply(event, now);
        }
        assert_eq!(
            state.apply(InputEvent::Paste("one\ntwo".into()), now),
            InteractiveOutcome::Ignore
        );
        let url = "http://127.0.0.1:9/v1";
        assert_eq!(
            state.apply(InputEvent::Paste(url.into()), now),
            InteractiveOutcome::Redraw
        );
        assert_eq!(
            state.apply(InputEvent::Submit, now),
            InteractiveOutcome::ProviderManager(ProviderManagerAction::Edit {
                provider_id: "one".into(),
                field: ProviderManagerField::BaseUrl,
                value: url.into(),
            })
        );
    }

    #[test]
    fn edit_card_closes_its_right_border_and_indents_its_footer() {
        let mut state = ProviderManagerState::new(catalog());
        state.show_detail("one");
        state.apply(OverlayKey::Submit);
        let rendered = state.render(100, &crate::tty::theme::Theme::from_name("dark"));
        let rows = plain_rows(&rendered);
        let top = rows
            .iter()
            .position(|row| row.trim_start().starts_with('╭'))
            .expect("edit card top border");
        assert!(rows[top].ends_with('╮'), "{rows:?}");
        assert_eq!(rows[top].chars().count(), 98, "{rows:?}");
        assert!(rows[top + 1].ends_with('│'), "{rows:?}");
        assert_eq!(rows[top + 1].chars().count(), 98, "{rows:?}");
        assert!(rows[top + 2].ends_with('╯'), "{rows:?}");
        assert_eq!(rows[top + 3], "");
        assert_eq!(rows[top + 4], "  Enter to save · Esc to cancel");
    }

    #[test]
    fn api_key_edit_prefills_the_stored_value_and_masks_it() {
        struct EnvRestore(Option<std::ffi::OsString>);
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(value) => std::env::set_var("CLAUDE_CONFIG_DIR", value),
                        None => std::env::remove_var("CLAUDE_CONFIG_DIR"),
                    }
                }
            }
        }

        let _serial = crate::test_support::process_env_guard();
        let _restore = EnvRestore(std::env::var_os("CLAUDE_CONFIG_DIR"));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".credentials.json"),
            serde_json::json!({
                "customApiEndpoint": {
                    "providers": [{"id": "one", "apiKey": "stored-secret-key"}]
                }
            })
            .to_string(),
        )
        .unwrap();
        unsafe {
            std::env::set_var("CLAUDE_CONFIG_DIR", dir.path());
        }

        let mut catalog = catalog();
        catalog.backend = ProviderCatalogBackend::Doge;
        let mut state = ProviderManagerState::new(catalog);
        state.show_detail("one");
        for _ in 0..3 {
            state.apply(OverlayKey::Down);
        }
        state.apply(OverlayKey::Submit);

        assert_eq!(state.input.text(), "stored-secret-key");
        let text =
            plain_rows(&state.render(100, &crate::tty::theme::Theme::from_name("dark"))).join("\n");
        assert!(!text.contains("stored-secret-key"), "{text}");
        assert!(text.contains("••••••••••••••••"), "{text}");
        assert_eq!(
            state.apply(OverlayKey::Submit),
            ProviderManagerOutcome::Action(ProviderManagerAction::Edit {
                provider_id: "one".to_owned(),
                field: ProviderManagerField::ApiKey,
                value: "stored-secret-key".to_owned(),
            })
        );
    }
}
