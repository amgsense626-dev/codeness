use crate::i18n::{I18n, Locale, truncate_to_width};
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph},
};

/// Language selection UI component
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LanguageSelector {
    i18n: I18n,
    selected_index: usize,
    locales: Vec<Locale>,
    is_visible: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LanguageSelector {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(i18n: I18n) -> Self {
        let locales = I18n::available_locales();
        let current = i18n.current_locale();
        let selected_index = locales.iter().position(|l| *l == current).unwrap_or(0);

        Self {
            i18n,
            selected_index,
            locales,
            is_visible: false,
        }
    }

    pub fn show(&mut self) {
        self.is_visible = true;
    }

    pub fn hide(&mut self) {
        self.is_visible = false;
    }

    pub fn is_visible(&self) -> bool {
        self.is_visible
    }

    pub fn toggle(&mut self) {
        self.is_visible = !self.is_visible;
    }

    /// Handle keyboard input
    pub fn handle_key(&mut self, key: KeyEvent) -> Result<Option<Locale>> {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if self.selected_index > 0 {
                    self.selected_index -= 1;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected_index < self.locales.len() - 1 {
                    self.selected_index += 1;
                }
            }
            KeyCode::Enter => {
                let selected = self.locales[self.selected_index];
                self.hide();
                return Ok(Some(selected));
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                self.hide();
            }
            _ => {}
        }
        Ok(None)
    }

    /// Render the language selector
    pub fn render(&mut self, f: &mut Frame, area: Rect) {
        if !self.is_visible {
            return;
        }

        // Create centered dialog
        let dialog_width = 40;
        let dialog_height = 12;

        let dialog_area = Rect {
            x: (area.width.saturating_sub(dialog_width)) / 2,
            y: (area.height.saturating_sub(dialog_height)) / 2,
            width: dialog_width.min(area.width),
            height: dialog_height.min(area.height),
        };

        // Clear the background
        f.render_widget(Clear, dialog_area);

        // Create the dialog layout
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3), // Title
                Constraint::Min(5),    // List
                Constraint::Length(2), // Help text
            ])
            .split(dialog_area);

        // Render title
        let title = truncate_to_width(
            &self.i18n.t("menu.language"),
            usize::from(chunks[0].width.saturating_sub(2).max(1)),
        );
        let title_widget = Paragraph::new(title)
            .style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
            .alignment(Alignment::Center)
            .block(Block::default().borders(Borders::TOP | Borders::LEFT | Borders::RIGHT));

        f.render_widget(title_widget, chunks[0]);

        // Create list items
        let items: Vec<ListItem> = self
            .locales
            .iter()
            .enumerate()
            .map(|(i, locale)| {
                let is_selected = i == self.selected_index;
                let is_current = *locale == self.i18n.current_locale();

                let display = truncate_to_width(
                    &language_row_label(is_selected, is_current, locale.native_name()),
                    usize::from(chunks[1].width.saturating_sub(2).max(1)),
                );

                let style = if is_selected {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else if is_current {
                    Style::default().fg(Color::Green)
                } else {
                    Style::default()
                };

                ListItem::new(display).style(style)
            })
            .collect();

        let list = List::new(items)
            .block(Block::default().borders(Borders::LEFT | Borders::RIGHT))
            .highlight_style(
                Style::default()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            );

        let mut state = ListState::default();
        state.select(Some(self.selected_index));

        f.render_stateful_widget(list, chunks[1], &mut state);

        // Render help text
        let help_spans = vec![
            Span::styled("↑↓", Style::default().fg(Color::Cyan)),
            Span::raw(" Navigate  "),
            Span::styled("Enter", Style::default().fg(Color::Cyan)),
            Span::raw(" Select  "),
            Span::styled("Esc", Style::default().fg(Color::Cyan)),
            Span::raw(" Cancel"),
        ];

        let help = Paragraph::new(Line::from(help_spans))
            .alignment(Alignment::Center)
            .block(Block::default().borders(Borders::BOTTOM | Borders::LEFT | Borders::RIGHT));

        f.render_widget(help, chunks[2]);
    }

    /// Get current selection index
    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// Get selected locale
    pub fn selected_locale(&self) -> Locale {
        self.locales[self.selected_index]
    }
}

/// Helper function to create a language menu item for integration
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_language_menu_item(i18n: &I18n) -> String {
    let label = i18n.t("menu.language");
    let current = i18n.current_locale().native_name();
    format!("{}: {}", label, current)
}

/// A language row carries focus and selection as text, not colour alone.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn language_row_label(selected: bool, current: bool, native_name: &str) -> String {
    let pointer = if selected { "\u{276f} " } else { "  " };
    let marker = if current { "\u{25cf} " } else { "  " };
    format!("{pointer}{marker}{native_name}")
}




























































 
