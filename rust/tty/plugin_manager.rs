use std::path::{Path, PathBuf};

use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use super::{MultiLineInput, OverlayKey, picker_frame, picker_styles, ui};
use crate::plugins::{AvailablePlugin, KnownMarketplace};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginTab {
    Discover,
    Installed,
    Marketplaces,
    Errors,
}

impl PluginTab {
    const ALL: [Self; 4] = [
        Self::Discover,
        Self::Installed,
        Self::Marketplaces,
        Self::Errors,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Discover => "Discover",
            Self::Installed => "Installed",
            Self::Marketplaces => "Marketplaces",
            Self::Errors => "Errors",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|tab| *tab == self).unwrap()
    }
}

#[derive(Clone, Debug)]
struct PluginRow {
    id: String,
    version: Option<String>,
    description: Option<String>,
    enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    List,
    Detail,
    AddMarketplace,
    ConfirmPluginRemoval,
    ConfirmMarketplaceRemoval,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginManagerOutcome {
    Redraw,
    Close,
}

#[derive(Clone, Debug)]
pub struct PluginManagerState {
    config_root: PathBuf,
    available: Vec<AvailablePlugin>,
    installed: Vec<PluginRow>,
    marketplaces: Vec<KnownMarketplace>,
    errors: Vec<String>,
    tab: PluginTab,
    focus: usize,
    menu_focus: usize,
    view: View,
    input: MultiLineInput,
    status: Option<String>,
}

impl PluginManagerState {
    pub fn new(config_root: &Path, manage: bool) -> Self {
        let mut state = Self {
            config_root: config_root.to_path_buf(),
            available: Vec::new(),
            installed: Vec::new(),
            marketplaces: Vec::new(),
            errors: Vec::new(),
            tab: if manage {
                PluginTab::Installed
            } else {
                PluginTab::Discover
            },
            focus: 0,
            menu_focus: 0,
            view: View::List,
            input: MultiLineInput::new(),
            status: None,
        };
        state.reload();
        state
    }

    fn reload(&mut self) {
        self.errors.clear();
        match crate::plugins::available_plugins(&self.config_root) {
            Ok(available) => self.available = available,
            Err(error) => {
                self.available.clear();
                self.errors.push(format!("Available plugins: {error:#}"));
            }
        }
        let enabled = match crate::plugins::enabled_plugin_ids(&self.config_root) {
            Ok(enabled) => enabled,
            Err(error) => {
                self.errors.push(format!("Enabled plugins: {error:#}"));
                Default::default()
            }
        };
        match crate::plugins::load_installed_plugins(&self.config_root) {
            Ok(installed) => {
                self.installed = installed
                    .installed_ids()
                    .into_iter()
                    .map(|id| {
                        let available = self.available.iter().find(|plugin| plugin.id == id);
                        PluginRow {
                            version: available.and_then(|plugin| plugin.version.clone()),
                            description: available.and_then(|plugin| plugin.description.clone()),
                            enabled: enabled.contains(&id),
                            id,
                        }
                    })
                    .collect();
            }
            Err(error) => {
                self.installed.clear();
                self.errors.push(format!("Installed plugins: {error:#}"));
            }
        }
        match crate::plugins::read_known_marketplaces(&self.config_root) {
            Ok(marketplaces) => self.marketplaces = marketplaces.into_values().collect(),
            Err(error) => {
                self.marketplaces.clear();
                self.errors.push(format!("Marketplaces: {error:#}"));
            }
        }
        self.clamp_focus();
    }

    fn discover_rows(&self) -> impl Iterator<Item = &AvailablePlugin> {
        self.available.iter().filter(|plugin| !plugin.installed)
    }

    fn row_count(&self) -> usize {
        match self.tab {
            PluginTab::Discover => self.discover_rows().count(),
            PluginTab::Installed => self.installed.len(),
            PluginTab::Marketplaces => self.marketplaces.len() + 1,
            PluginTab::Errors => self.errors.len(),
        }
    }

    fn clamp_focus(&mut self) {
        self.focus = self.focus.min(self.row_count().saturating_sub(1));
        self.menu_focus = self
            .menu_focus
            .min(self.menu_items().len().saturating_sub(1));
    }

    fn selected_plugin(&self) -> Option<&AvailablePlugin> {
        self.discover_rows().nth(self.focus)
    }

    fn selected_installed(&self) -> Option<&PluginRow> {
        self.installed.get(self.focus)
    }

    fn selected_marketplace(&self) -> Option<&KnownMarketplace> {
        self.focus
            .checked_sub(1)
            .and_then(|index| self.marketplaces.get(index))
    }

    fn menu_items(&self) -> Vec<String> {
        match self.tab {
            PluginTab::Discover => self
                .selected_plugin()
                .map(|_| vec!["Install plugin".to_owned()])
                .unwrap_or_default(),
            PluginTab::Installed => self
                .selected_installed()
                .map(|plugin| {
                    vec![
                        if plugin.enabled {
                            "Disable plugin"
                        } else {
                            "Enable plugin"
                        }
                        .to_owned(),
                        "Uninstall".to_owned(),
                    ]
                })
                .unwrap_or_default(),
            PluginTab::Marketplaces => self
                .selected_marketplace()
                .map(|_| {
                    vec![
                        "Update marketplace".to_owned(),
                        "Remove marketplace".to_owned(),
                    ]
                })
                .unwrap_or_default(),
            PluginTab::Errors => Vec::new(),
        }
    }

    fn apply_result(&mut self, result: anyhow::Result<String>) {
        self.status = Some(match result {
            Ok(message) => format!("{message} · Run /reload-plugins to apply changes."),
            Err(error) => format!("{error:#}"),
        });
        self.view = View::List;
        self.menu_focus = 0;
        self.reload();
    }

    fn activate(&mut self) {
        match self.tab {
            PluginTab::Discover => {
                let Some(id) = self.selected_plugin().map(|plugin| plugin.id.clone()) else {
                    return;
                };
                self.apply_result(crate::commands::plugin_install_text(&[id]));
            }
            PluginTab::Installed => {
                let Some(plugin) = self.selected_installed().cloned() else {
                    return;
                };
                if self.menu_focus == 0 {
                    self.apply_result(crate::commands::plugin_toggle_text(
                        &[plugin.id],
                        if plugin.enabled { "disable" } else { "enable" },
                    ));
                } else {
                    self.view = View::ConfirmPluginRemoval;
                }
            }
            PluginTab::Marketplaces => {
                let Some(marketplace) = self.selected_marketplace().map(|row| row.name.clone())
                else {
                    return;
                };
                if self.menu_focus == 0 {
                    self.apply_result(crate::commands::plugin_slash_text(&format!(
                        "marketplace update {marketplace}"
                    )));
                } else {
                    self.view = View::ConfirmMarketplaceRemoval;
                }
            }
            PluginTab::Errors => {}
        }
    }

    pub fn apply(&mut self, key: OverlayKey) -> PluginManagerOutcome {
        if self.view == View::AddMarketplace {
            match key {
                OverlayKey::Char(character) => self.input.insert_char(character),
                OverlayKey::Backspace => {
                    self.input.backspace();
                }
                OverlayKey::Left => {
                    self.input.move_left();
                }
                OverlayKey::Right => {
                    self.input.move_right();
                }
                OverlayKey::Cancel => self.view = View::List,
                OverlayKey::Submit => {
                    let path = self.input.text().trim().to_owned();
                    if !path.is_empty() {
                        self.apply_result(crate::commands::plugin_slash_text(&format!(
                            "marketplace add {path}"
                        )));
                    }
                }
                _ => {}
            }
            return PluginManagerOutcome::Redraw;
        }
        if matches!(
            self.view,
            View::ConfirmPluginRemoval | View::ConfirmMarketplaceRemoval
        ) {
            match key {
                OverlayKey::Cancel | OverlayKey::Char('n') => self.view = View::Detail,
                OverlayKey::Char('y') | OverlayKey::Submit => {
                    if self.view == View::ConfirmPluginRemoval {
                        let Some(id) = self.selected_installed().map(|plugin| plugin.id.clone())
                        else {
                            return PluginManagerOutcome::Redraw;
                        };
                        self.apply_result(crate::commands::plugin_uninstall_text(&[id]));
                    } else {
                        let Some(name) = self.selected_marketplace().map(|row| row.name.clone())
                        else {
                            return PluginManagerOutcome::Redraw;
                        };
                        self.apply_result(crate::commands::plugin_slash_text(&format!(
                            "marketplace remove {name}"
                        )));
                    }
                }
                _ => {}
            }
            return PluginManagerOutcome::Redraw;
        }
        if self.view == View::Detail {
            match key {
                OverlayKey::Cancel | OverlayKey::Left => {
                    self.view = View::List;
                    self.menu_focus = 0;
                }
                OverlayKey::Up => self.menu_focus = self.menu_focus.saturating_sub(1),
                OverlayKey::Down => {
                    self.menu_focus = self
                        .menu_focus
                        .saturating_add(1)
                        .min(self.menu_items().len().saturating_sub(1));
                }
                OverlayKey::Submit => self.activate(),
                _ => {}
            }
            return PluginManagerOutcome::Redraw;
        }
        match key {
            OverlayKey::Cancel => return PluginManagerOutcome::Close,
            OverlayKey::Left | OverlayKey::BackTab => {
                self.tab = PluginTab::ALL[(self.tab.index() + 3) % 4];
                self.focus = 0;
                self.status = None;
            }
            OverlayKey::Right | OverlayKey::Tab => {
                self.tab = PluginTab::ALL[(self.tab.index() + 1) % 4];
                self.focus = 0;
                self.status = None;
            }
            OverlayKey::Up => self.focus = self.focus.saturating_sub(1),
            OverlayKey::Down => {
                self.focus = self
                    .focus
                    .saturating_add(1)
                    .min(self.row_count().saturating_sub(1));
            }
            OverlayKey::Submit if self.row_count() > 0 => {
                if self.tab == PluginTab::Marketplaces && self.focus == 0 {
                    self.input.set_text("");
                    self.view = View::AddMarketplace;
                } else if self.tab != PluginTab::Errors {
                    self.menu_focus = 0;
                    self.view = View::Detail;
                }
            }
            _ => {}
        }
        PluginManagerOutcome::Redraw
    }

    pub fn render(&self, width: u16, theme: &crate::tty::theme::Theme) -> ui::Rendered {
        let (subtle, highlight, selected) = picker_styles(theme);
        // `Pane color="suggestion"` draws one full-width rule above its
        // `paddingX={2}` content box. `Tabs` then lays the title and each
        // labelled tab out in one row with a one-column gap.
        let mut lines = vec![
            Line::default(),
            Line::from(Span::styled(
                "─".repeat(usize::from(width.max(1))),
                theme.style("permission").unwrap_or_else(|| {
                    ratatui::style::Style::default().fg(ratatui::style::Color::Cyan)
                }),
            )),
        ];
        let mut tabs = vec![
            Span::raw("  "),
            Span::styled("Plugins", highlight.add_modifier(Modifier::BOLD)),
            Span::raw(" "),
        ];
        for (index, tab) in PluginTab::ALL.into_iter().enumerate() {
            if index > 0 {
                tabs.push(Span::raw(" "));
            }
            let label = if tab == PluginTab::Errors && !self.errors.is_empty() {
                format!("Errors ({})", self.errors.len())
            } else {
                tab.label().to_owned()
            };
            tabs.push(Span::styled(
                format!(" {label} "),
                if tab == self.tab {
                    selected.add_modifier(Modifier::BOLD | Modifier::REVERSED)
                } else {
                    subtle
                },
            ));
        }
        lines.push(Line::from(tabs));
        lines.push(Line::default());
        if let Some(status) = &self.status {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(status.clone(), subtle),
            ]));
            lines.push(Line::default());
        }
        match self.view {
            View::AddMarketplace => {
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled("Add Marketplace", highlight),
                ]));
                lines.push(Line::from(Span::styled(
                    "  Enter a local path, GitHub repository, or git URL.",
                    subtle,
                )));
                let value = self.input.text();
                lines.push(Line::from(Span::styled(
                    if value.is_empty() {
                        "  Marketplace path or URL".to_owned()
                    } else {
                        format!("  {value}")
                    },
                    selected,
                )));
                lines.push(Line::from(Span::styled(
                    "  Enter to add · Esc to back",
                    subtle,
                )));
            }
            View::ConfirmPluginRemoval | View::ConfirmMarketplaceRemoval => {
                let name = if self.view == View::ConfirmPluginRemoval {
                    self.selected_installed().map(|plugin| plugin.id.as_str())
                } else {
                    self.selected_marketplace()
                        .map(|marketplace| marketplace.name.as_str())
                };
                lines.push(Line::from(Span::styled(
                    format!("  Remove {}?", name.unwrap_or("selection")),
                    highlight,
                )));
                lines.push(Line::from(Span::styled(
                    "  y to confirm · n/Esc to cancel",
                    subtle,
                )));
            }
            View::Detail => {
                let title = match self.tab {
                    PluginTab::Discover => self.selected_plugin().map(|plugin| plugin.id.as_str()),
                    PluginTab::Installed => {
                        self.selected_installed().map(|plugin| plugin.id.as_str())
                    }
                    PluginTab::Marketplaces => {
                        self.selected_marketplace().map(|row| row.name.as_str())
                    }
                    PluginTab::Errors => None,
                };
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(title.unwrap_or("Details").to_owned(), highlight),
                ]));
                if let Some(description) = match self.tab {
                    PluginTab::Discover => self
                        .selected_plugin()
                        .and_then(|plugin| plugin.description.as_deref()),
                    PluginTab::Installed => self
                        .selected_installed()
                        .and_then(|plugin| plugin.description.as_deref()),
                    _ => None,
                } {
                    lines.push(Line::from(Span::styled(format!("  {description}"), subtle)));
                }
                lines.push(Line::default());
                for (index, item) in self.menu_items().into_iter().enumerate() {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  {} {item}",
                            if index == self.menu_focus { "❯" } else { " " }
                        ),
                        if index == self.menu_focus {
                            selected
                        } else {
                            ratatui::style::Style::default()
                        },
                    )));
                }
                lines.push(Line::default());
                lines.push(Line::from(Span::styled(
                    "  Enter to select · Esc to back",
                    subtle,
                )));
            }
            View::List => {
                if self.row_count() == 0 {
                    if self.tab == PluginTab::Discover {
                        // `DiscoverPlugins.tsx:556-567` empty state.
                        lines.push(Line::from(Span::styled(
                            "  Discover plugins".to_owned(),
                            highlight.add_modifier(Modifier::BOLD),
                        )));
                        lines.push(Line::default());
                        lines.push(Line::from(Span::styled("  No plugins available.", subtle)));
                        lines.push(Line::from(Span::styled(
                            "  Add a marketplace first using the Marketplaces tab.",
                            subtle,
                        )));
                        lines.push(Line::default());
                        lines.push(Line::from(Span::styled(
                            "  Esc to go back",
                            subtle.add_modifier(Modifier::ITALIC),
                        )));
                        return picker_frame(lines, width);
                    }
                    let empty = match self.tab {
                        PluginTab::Installed => "No plugins installed",
                        PluginTab::Errors => "No plugin errors",
                        PluginTab::Discover | PluginTab::Marketplaces => unreachable!(),
                    };
                    lines.push(Line::from(Span::styled(format!("  {empty}"), subtle)));
                } else {
                    if self.tab == PluginTab::Discover {
                        lines.push(Line::from(Span::styled(
                            "  Discover plugins".to_owned(),
                            highlight.add_modifier(Modifier::BOLD),
                        )));
                        lines.push(Line::default());
                    }
                    let count = self.row_count();
                    let start = self.focus.saturating_sub(4).min(count.saturating_sub(10));
                    let end = (start + 10).min(count);
                    for index in start..end {
                        let focused = index == self.focus;
                        let text = match self.tab {
                            PluginTab::Discover => self
                                .discover_rows()
                                .nth(index)
                                .map(|plugin| {
                                    format!(
                                        "{}  {}  {}",
                                        plugin.id,
                                        plugin.version.as_deref().unwrap_or("-"),
                                        plugin.description.as_deref().unwrap_or("")
                                    )
                                })
                                .unwrap_or_default(),
                            PluginTab::Installed => self
                                .installed
                                .get(index)
                                .map(|plugin| {
                                    format!(
                                        "{}  {}  {}",
                                        plugin.id,
                                        plugin.version.as_deref().unwrap_or("-"),
                                        if plugin.enabled {
                                            "enabled"
                                        } else {
                                            "disabled"
                                        }
                                    )
                                })
                                .unwrap_or_default(),
                            PluginTab::Marketplaces if index == 0 => "Add Marketplace…".to_owned(),
                            PluginTab::Marketplaces => self
                                .marketplaces
                                .get(index - 1)
                                .map(|marketplace| {
                                    format!(
                                        "{}  {}",
                                        marketplace.name,
                                        marketplace.install_location.display()
                                    )
                                })
                                .unwrap_or_default(),
                            PluginTab::Errors => {
                                self.errors.get(index).cloned().unwrap_or_default()
                            }
                        };
                        lines.push(Line::from(Span::styled(
                            format!("  {} {text}", if focused { "❯" } else { " " }),
                            if focused {
                                selected
                            } else {
                                ratatui::style::Style::default()
                            },
                        )));
                    }
                }
                lines.push(Line::default());
                lines.push(Line::from(Span::styled(
                    "  Esc to go back",
                    subtle.add_modifier(Modifier::ITALIC),
                )));
            }
        }
        picker_frame(lines, width)
    }
}








































































 
