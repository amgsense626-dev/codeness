//! The `/mcp` server manager, following codeness's `MCPListPanel.tsx` and
//! `MCPStdioServerMenu.tsx`.
//!
//! Rows are supplied by the caller from the live [`crate::mcp::McpRegistry`].
//! This module never invents a server: a Rust registry without the built-in
//! `computer-use` entry renders the ordinary empty/list state, while a row
//! with [`McpScope::Dynamic`] renders codeness's
//! `Built-in MCPs (always available)` section and `name · ◯ disabled` line.
//! Enter opens the rounded detail card; the toggle itself stays outside this
//! module and is reported as [`McpDialogOutcome::Toggle`].

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use super::{OverlayKey, picker_frame, picker_styles, truncate_to_width, ui};
use crate::tty::theme::Theme;

pub const TITLE: &str = "Manage MCP servers";
pub const EMPTY_MESSAGE: &str = "No MCP servers configured.";
pub const LIST_FOOTER: &str =
    "\u{2191}\u{2193} to navigate \u{b7} Enter to confirm \u{b7} Esc to cancel";
pub const DETAIL_FOOTER: &str =
    "\u{2191}\u{2193} to navigate \u{b7} Enter to select \u{b7} Esc to back";
pub const DISMISS_MESSAGE: &str = "MCP dialog dismissed";
pub const BUILT_IN_HEADING: &str = "Built-in MCPs";
pub const BUILT_IN_PATH: &str = "always available";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpDialogOutcome {
    Redraw,
    Toggle { name: String, enable: bool },
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpScope {
    Project,
    Local,
    User,
    Enterprise,
    ClaudeAi,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Agent,
    Dynamic,
    Other,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl McpScope {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const ALL: [Self; 8] = [
        Self::Project,
        Self::Local,
        Self::User,
        Self::Enterprise,
        Self::ClaudeAi,
        Self::Agent,
        Self::Dynamic,
        Self::Other,
    ];

    pub fn rank(self) -> u8 {
        match self {
            Self::Project => 0,
            Self::Local => 1,
            Self::User => 2,
            Self::Enterprise => 3,
            Self::ClaudeAi => 4,
            Self::Agent => 5,
            Self::Dynamic => 6,
            Self::Other => 7,
        }
    }

    pub fn heading(self) -> &'static str {
        match self {
            Self::Project => "Project MCPs",
            Self::Local => "Local MCPs",
            Self::User => "User MCPs",
            Self::Enterprise => "Enterprise MCPs",
            Self::ClaudeAi => "claude.ai",
            Self::Agent => "Agent MCPs",
            Self::Dynamic => BUILT_IN_HEADING,
            Self::Other => "MCPs",
        }
    }

    pub fn heading_path(self) -> Option<&'static str> {
        match self {
            Self::Project => Some(".mcp.json"),
            Self::Local | Self::User => Some("~/.claude.json"),
            Self::Enterprise => Some("managed settings"),
            Self::Agent => Some("agent configuration"),
            Self::Dynamic => Some(BUILT_IN_PATH),
            Self::ClaudeAi | Self::Other => None,
        }
    }

    pub fn default_location(self) -> &'static str {
        match self {
            Self::Project => ".mcp.json",
            Self::Local | Self::User => "~/.claude.json",
            Self::Enterprise => "Managed settings",
            Self::ClaudeAi => "claude.ai",
            Self::Agent => "Agent configuration",
            Self::Dynamic => "Dynamically configured",
            Self::Other => "Unknown",
        }
    }

    pub fn from_label(label: &str) -> Self {
        match label.trim().to_lowercase().as_str() {
            "project" => Self::Project,
            "local" => Self::Local,
            "user" => Self::User,
            "enterprise" | "managed" | "policy" => Self::Enterprise,
            "claudeai" | "claude.ai" | "claude-ai" => Self::ClaudeAi,
            "agent" | "agent-mcp" | "agent mcp" => Self::Agent,
            "dynamic" | "built-in" | "builtin" | "built in" => Self::Dynamic,
            _ => Self::Other,
        }
    }
}

impl From<crate::mcp::McpScope> for McpScope {
    fn from(scope: crate::mcp::McpScope) -> Self {
        match scope {
            crate::mcp::McpScope::Project => Self::Project,
            crate::mcp::McpScope::Local => Self::Local,
            crate::mcp::McpScope::User => Self::User,
            crate::mcp::McpScope::Enterprise | crate::mcp::McpScope::Managed => Self::Enterprise,
            crate::mcp::McpScope::ClaudeAi => Self::ClaudeAi,
            crate::mcp::McpScope::Dynamic => Self::Dynamic,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpStatus {
    Connected,
    Disabled,
    Pending,
    NeedsAuth,
    Failed,
    Unknown,
}

impl McpStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Disabled => "disabled",
            Self::Pending => "connecting\u{2026}",
            Self::NeedsAuth => "needs authentication",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Connected => "\u{2713}",
            Self::Disabled | Self::Pending => "\u{25ef}",
            Self::NeedsAuth => "\u{26a0}",
            Self::Failed => "\u{2717}",
            Self::Unknown => "\u{25ef}",
        }
    }

    pub fn display(self) -> String {
        format!("{} {}", self.icon(), self.label())
    }

    pub fn from_label(label: &str) -> Self {
        match label.trim().to_lowercase().as_str() {
            "connected" | "ready" | "ok" => Self::Connected,
            "disabled" | "off" | "inactive" => Self::Disabled,
            "pending" | "connecting" | "connecting\u{2026}" | "reconnecting" => Self::Pending,
            "needs authentication" | "needs-auth" | "needs_auth" | "needs auth" | "auth" => {
                Self::NeedsAuth
            }
            "failed" | "error" => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

/// One `/mcp` list row. The fields are public so the host can build rows
/// directly from its registry snapshot; [`Self::from_menu`] is the compact
/// conversion for the existing `status`/`transport`/`tools` row shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpDialogRow {
    pub name: String,
    pub scope: McpScope,
    pub status: McpStatus,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub config_location: Option<String>,
    pub enabled: bool,
    pub tools: usize,
    pub transport: String,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl McpDialogRow {
    pub fn new(name: impl Into<String>, scope: McpScope, status: McpStatus) -> Self {
        Self {
            name: name.into(),
            scope,
            status,
            command: None,
            args: Vec::new(),
            config_location: None,
            enabled: status != McpStatus::Disabled,
            tools: 0,
            transport: String::new(),
        }
    }

    pub fn from_menu(
        name: impl Into<String>,
        status: &str,
        transport: impl Into<String>,
        tools: usize,
    ) -> Self {
        let status = McpStatus::from_label(status);
        Self {
            name: name.into(),
            scope: McpScope::Other,
            status,
            command: None,
            args: Vec::new(),
            config_location: None,
            enabled: status != McpStatus::Disabled,
            tools,
            transport: transport.into(),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_scope(mut self, scope: McpScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_status(mut self, status: McpStatus) -> Self {
        self.status = status;
        self.enabled = status != McpStatus::Disabled;
        self
    }

    pub fn with_command(mut self, command: impl Into<String>) -> Self {
        self.command = Some(command.into());
        self
    }

    pub fn with_args(mut self, args: Vec<String>) -> Self {
        self.args = args;
        self
    }

    pub fn with_config_location(mut self, location: impl Into<String>) -> Self {
        self.config_location = Some(location.into());
        self
    }

    pub fn with_transport(mut self, transport: impl Into<String>) -> Self {
        self.transport = transport.into();
        self
    }

    pub fn with_tools(mut self, tools: usize) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn command_label(&self) -> &str {
        self.command.as_deref().unwrap_or("(not specified)")
    }

    pub fn args_label(&self) -> String {
        if self.args.is_empty() {
            "(none)".to_owned()
        } else {
            self.args.join(" ")
        }
    }

    pub fn config_location(&self) -> &str {
        self.config_location
            .as_deref()
            .unwrap_or(self.scope.default_location())
    }
}

#[derive(Clone, Debug)]
pub struct McpDialogState {
    rows: Vec<McpDialogRow>,
    selected: usize,
    detail: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl McpDialogState {
    pub fn load(mut rows: Vec<McpDialogRow>) -> Self {
        rows.sort_by(|left, right| {
            left.scope
                .rank()
                .cmp(&right.scope.rank())
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
                .then_with(|| left.name.cmp(&right.name))
        });
        Self {
            rows,
            selected: 0,
            detail: false,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn empty() -> Self {
        Self::load(Vec::new())
    }

    pub fn apply(&mut self, key: OverlayKey) -> McpDialogOutcome {
        match key {
            OverlayKey::Up | OverlayKey::Char('k') => {
                if !self.detail {
                    self.selected = self.selected.saturating_sub(1);
                }
                McpDialogOutcome::Redraw
            }
            OverlayKey::Down | OverlayKey::Char('j') => {
                if !self.detail {
                    self.selected = self
                        .selected
                        .saturating_add(1)
                        .min(self.rows.len().saturating_sub(1));
                }
                McpDialogOutcome::Redraw
            }
            OverlayKey::Submit | OverlayKey::Right => {
                if self.detail {
                    self.selected_row()
                        .map(|row| McpDialogOutcome::Toggle {
                            name: row.name.clone(),
                            enable: !row.enabled,
                        })
                        .unwrap_or(McpDialogOutcome::Redraw)
                } else if !self.rows.is_empty() {
                    self.detail = true;
                    McpDialogOutcome::Redraw
                } else {
                    McpDialogOutcome::Redraw
                }
            }
            OverlayKey::Cancel | OverlayKey::Left => {
                if self.detail {
                    self.detail = false;
                    McpDialogOutcome::Redraw
                } else {
                    McpDialogOutcome::Close
                }
            }
            _ => McpDialogOutcome::Redraw,
        }
    }

    pub fn render(&self, width: u16, theme: &Theme) -> ui::Rendered {
        let (subtle, highlight, selected) = picker_styles(theme);
        if self.detail {
            return self.render_detail(width, subtle, highlight, selected);
        }
        self.render_list(width, subtle, highlight, selected)
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn set_enabled(&mut self, name: &str, enabled: bool) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.name == name) {
            row.enabled = enabled;
            row.status = if enabled {
                McpStatus::Connected
            } else {
                McpStatus::Disabled
            };
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn selected_index(&self) -> Option<usize> {
        (!self.rows.is_empty()).then_some(self.selected)
    }

    pub fn selected_name(&self) -> Option<&str> {
        self.rows.get(self.selected).map(|row| row.name.as_str())
    }

    pub fn detail_open(&self) -> bool {
        self.detail
    }

    fn selected_row(&self) -> Option<&McpDialogRow> {
        self.rows.get(self.selected)
    }

    fn render_list(
        &self,
        width: u16,
        subtle: Style,
        highlight: Style,
        selected: Style,
    ) -> ui::Rendered {
        let normal = Style::default();
        let width_usize = usize::from(width.max(1));
        let clip = |line: Line<'static>| ui::trim_line_with_style(&line, width_usize, subtle);
        let mut lines = vec![
            clip(Line::from(Span::styled(
                TITLE.to_owned(),
                highlight.add_modifier(Modifier::BOLD),
            ))),
            Line::from(Span::styled(
                format!(
                    "{} {}",
                    self.rows.len(),
                    if self.rows.len() == 1 {
                        "server"
                    } else {
                        "servers"
                    }
                ),
                subtle,
            )),
            Line::default(),
        ];

        if self.rows.is_empty() {
            lines.push(Line::from(Span::styled(EMPTY_MESSAGE.to_owned(), subtle)));
        } else {
            let mut current_scope = None;
            for (index, row) in self.rows.iter().enumerate() {
                if current_scope != Some(row.scope) {
                    if current_scope.is_some() {
                        lines.push(Line::default());
                    }
                    let mut heading = vec![Span::styled(
                        format!("  {}", row.scope.heading()),
                        highlight.add_modifier(Modifier::BOLD),
                    )];
                    if let Some(path) = row.scope.heading_path() {
                        heading.push(Span::styled(format!(" ({path})"), subtle));
                    }
                    lines.push(clip(Line::from(heading)));
                    current_scope = Some(row.scope);
                }
                let focused = index == self.selected;
                // The status is short and carries whether the server is
                // usable; the name yields first so a long MCP name cannot
                // push the status past the right edge.
                let mut suffix = format!(" \u{b7} {}", row.status.display());
                if 2 + Span::raw(suffix.as_str()).width() + 3 > width_usize {
                    // Too narrow for both a name and the status word: keep the
                    // state icon and give the name the row.
                    suffix = format!(" \u{b7} {}", row.status.icon());
                }
                let name_room = width_usize
                    .saturating_sub(2 + Span::raw(suffix.as_str()).width())
                    .max(1);
                let name = truncate_to_width(&row.name, name_room);
                lines.push(clip(Line::from(vec![
                    Span::styled(
                        if focused { "\u{276f} " } else { "  " }.to_owned(),
                        selected,
                    ),
                    Span::styled(name, if focused { selected } else { normal }),
                    Span::styled(suffix, subtle),
                ])));
            }
        }

        lines.push(Line::default());
        lines.push(clip(Line::from(Span::styled(
            "https://code.claude.com/docs/en/mcp for help".to_owned(),
            subtle,
        ))));
        let footer = if Span::raw(LIST_FOOTER).width() <= width_usize {
            LIST_FOOTER
        } else {
            "\u{2191}\u{2193} \u{b7} Enter \u{b7} Esc"
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(footer, width_usize),
            subtle.add_modifier(Modifier::ITALIC),
        )));
        picker_frame(lines, width)
    }

    fn render_detail(
        &self,
        width: u16,
        subtle: Style,
        highlight: Style,
        selected: Style,
    ) -> ui::Rendered {
        let Some(row) = self.selected_row() else {
            return self.render_list(width, subtle, highlight, selected);
        };
        let normal = Style::default();
        let action = if row.enabled {
            "\u{276f} 1. Disable"
        } else {
            "\u{276f} 1. Enable"
        };
        let content = vec![
            (
                format!("{} MCP Server", capitalize_first(&row.name)),
                highlight.add_modifier(Modifier::BOLD),
            ),
            (String::new(), normal),
            (format!("Status: {}", row.status.display()), normal),
            (format!("Command: {}", row.command_label()), normal),
            (format!("Args: {}", row.args_label()), normal),
            (
                format!("Config location: {}", row.config_location()),
                normal,
            ),
            (String::new(), normal),
            (action.to_owned(), selected),
        ];
        let mut lines = rounded_card(content, width, subtle, normal);
        lines.push(Line::default());
        let footer_room = usize::from(width.max(1));
        let footer = if Span::raw(DETAIL_FOOTER).width() <= footer_room {
            DETAIL_FOOTER
        } else {
            "Enter \u{b7} Esc"
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(footer, footer_room),
            subtle.add_modifier(Modifier::ITALIC),
        )));
        picker_frame(lines, width)
    }
}

fn capitalize_first(value: &str) -> String {
    let mut characters = value.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().chain(characters).collect(),
        None => String::new(),
    }
}

fn rounded_card(
    content: Vec<(String, Style)>,
    width: u16,
    border: Style,
    body: Style,
) -> Vec<Line<'static>> {
    let card_width = usize::from(width.max(1));
    if card_width < 8 {
        return content
            .into_iter()
            .map(|(text, style)| Line::from(Span::styled(text, style)))
            .collect();
    }
    let inner_width = card_width - 4;
    let horizontal = "\u{2500}".repeat(card_width - 2);
    let mut lines = vec![Line::from(Span::styled(
        format!("\u{256d}{horizontal}\u{256e}"),
        border,
    ))];
    for (text, style) in content {
        let text = truncate_to_width(&text, inner_width);
        let padding = inner_width.saturating_sub(text_width(&text));
        let interior = format!(" {text}{} ", " ".repeat(padding));
        let style = if text.is_empty() { body } else { style };
        lines.push(Line::from(vec![
            Span::styled("\u{2502}".to_owned(), border),
            Span::styled(interior, style),
            Span::styled("\u{2502}".to_owned(), border),
        ]));
    }
    lines.push(Line::from(Span::styled(
        format!("\u{2570}{horizontal}\u{256f}"),
        border,
    )));
    lines
}

fn text_width(text: &str) -> usize {
    Span::raw(text.to_owned()).width()
}


















































































































































































 
