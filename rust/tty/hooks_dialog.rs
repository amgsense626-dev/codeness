//! The read-only `/hooks` browser, following codeness's
//! `HooksConfigMenu.tsx` / `SelectEventMode.tsx` / `SelectMatcherMode.tsx` /
//! `SelectHookMode.tsx` / `ViewHookMode.tsx`.
//!
//! The dialog is deliberately read-only: codeness removed the old add/delete
//! flow and points users at `settings.json` instead. Configuration rows come
//! from [`crate::commands::hook_menu_entries`], which keeps the same file
//! precedence as the rest of the Rust port. The nested screens mirror codeness:
//! event list -> matcher list -> hook list -> hook detail. Esc walks back one
//! screen and closes from the event list.

use std::path::{Path, PathBuf};

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use super::{OverlayKey, picker_frame, picker_styles, truncate_to_width, ui};
use crate::{
    commands::{HookMenuDetail, HookMenuSource, hook_menu_details},
    tty::theme::Theme,
};

pub const TITLE: &str = "Hooks";
pub const READ_ONLY_HINT: &str = "\u{2139} This menu is read-only. To add or modify hooks, edit settings.json directly or ask Claude. Learn more";
pub const EMPTY_EVENT_MESSAGE: &str = "No hooks configured for this event.";
pub const ADD_HOOKS_HINT: &str = "To add hooks, edit settings.json directly or ask Claude.";
pub const BACK_HINT: &str = "Esc to go back";
pub const EVENTS_FOOTER: &str = "Enter to confirm \u{b7} Esc to cancel";
pub const DISMISS_MESSAGE: &str = "Hooks dialog dismissed";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HooksDialogOutcome {
    Redraw,
    Ignore,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    Events,
    Matchers,
    Hooks,
    HookDetail,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HookEntry {
    event: String,
    hook_type: String,
    content: String,
    matcher: String,
    source: HookMenuSource,
    plugin_name: Option<String>,
    status_message: Option<String>,
    path: PathBuf,
}

impl From<HookMenuDetail> for HookEntry {
    fn from(entry: HookMenuDetail) -> Self {
        Self {
            event: entry.event,
            hook_type: entry.hook_type,
            content: entry.content,
            matcher: entry.matcher.unwrap_or_default(),
            source: entry.source,
            plugin_name: entry.plugin_name,
            status_message: entry.status_message,
            path: entry.path,
        }
    }
}

impl HookEntry {
    fn content_label(&self) -> &'static str {
        match self.hook_type.as_str() {
            "prompt" | "agent" => "Prompt",
            "http" => "URL",
            "command" => "Command",
            _ => "Content",
        }
    }

    fn display_text(&self) -> &str {
        self.status_message
            .as_deref()
            .filter(|message| !message.is_empty())
            .unwrap_or(&self.content)
    }

    fn source_description(&self) -> String {
        if self.source == HookMenuSource::Custom {
            format!("Custom hook config ({})", self.path.display())
        } else {
            self.source.description().to_owned()
        }
    }

    fn source_header(&self) -> String {
        match (self.source, self.plugin_name.as_deref()) {
            (HookMenuSource::PluginHook, Some(plugin)) => {
                format!("{} ({plugin})", self.source.header())
            }
            _ => self.source.header().to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct HookEventInfo {
    name: &'static str,
    summary: &'static str,
    description: &'static str,
}

/// codeness's `getHookEventMetadata` order and copy. Descriptions are the
/// user-facing contract for exit-code handling, so the events users reach
/// most often keep codeness's full text.
const HOOK_EVENTS: &[HookEventInfo] = &[
    HookEventInfo {
        name: "PreToolUse",
        summary: "Before tool execution",
        description: "Input to command is JSON of tool call arguments.\nExit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to model and block tool call\nOther exit codes - show stderr to user only but continue with tool call",
    },
    HookEventInfo {
        name: "PostToolUse",
        summary: "After tool execution",
        description: "Input to command is JSON with fields \"inputs\" (tool call arguments) and \"response\" (tool call response).\nExit code 0 - stdout shown in transcript mode (ctrl+o)\nExit code 2 - show stderr to model immediately\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "PostToolUseFailure",
        summary: "After tool execution fails",
        description: "Input to command is JSON with tool_name, tool_input, tool_use_id, error, error_type, is_interrupt, and is_timeout.\nExit code 0 - stdout shown in transcript mode (ctrl+o)\nExit code 2 - show stderr to model immediately\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "PermissionDenied",
        summary: "After auto mode classifier denies a tool call",
        description: "Input to command is JSON with tool_name, tool_input, tool_use_id, and reason.\nReturn {\"hookSpecificOutput\":{\"hookEventName\":\"PermissionDenied\",\"retry\":true}} to tell the model it may retry.\nExit code 0 - stdout shown in transcript mode (ctrl+o)\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "Notification",
        summary: "When notifications are sent",
        description: "Input to command is JSON with notification message and type.\nExit code 0 - stdout/stderr not shown\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "UserPromptSubmit",
        summary: "When the user submits a prompt",
        description: "Input to command is JSON with original user prompt text.\nExit code 0 - stdout shown to Claude\nExit code 2 - block processing, erase original prompt, and show stderr to user only\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "SessionStart",
        summary: "When a new session is started",
        description: "Input to command is JSON with session start source.\nExit code 0 - stdout shown to Claude\nBlocking errors are ignored\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "Stop",
        summary: "Right before Claude concludes its response",
        description: "Exit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to model and continue conversation\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "StopFailure",
        summary: "When the turn ends due to an API error",
        description: "Fires instead of Stop when an API error ended the turn. Hook output and exit codes are ignored.",
    },
    HookEventInfo {
        name: "SubagentStart",
        summary: "When a subagent is started",
        description: "Input to command is JSON with agent_id and agent_type.\nExit code 0 - stdout shown to subagent\nBlocking errors are ignored\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "SubagentStop",
        summary: "Right before a subagent concludes its response",
        description: "Input to command is JSON with agent_id, agent_type, and agent_transcript_path.\nExit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to subagent and continue having it run\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "PreCompact",
        summary: "Before conversation compaction",
        description: "Input to command is JSON with compaction details.\nExit code 0 - stdout appended as custom compact instructions\nExit code 2 - block compaction\nOther exit codes - show stderr to user only but continue with compaction",
    },
    HookEventInfo {
        name: "PostCompact",
        summary: "After conversation compaction",
        description: "Input to command is JSON with compaction details and the summary.\nExit code 0 - stdout shown to user\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "SessionEnd",
        summary: "When a session is ending",
        description: "Input to command is JSON with session end reason.\nExit code 0 - command completes successfully\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "PermissionRequest",
        summary: "When a permission dialog is displayed",
        description: "Input to command is JSON with tool_name, tool_input, and tool_use_id.\nOutput JSON with hookSpecificOutput containing decision to allow or deny.\nExit code 0 - use hook decision if provided\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "Setup",
        summary: "Repo setup hooks for init and maintenance",
        description: "Input to command is JSON with trigger (init or maintenance).\nExit code 0 - stdout shown to Claude\nBlocking errors are ignored\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "TeammateIdle",
        summary: "When a teammate is about to go idle",
        description: "Input to command is JSON with teammate_name and team_name.\nExit code 2 - prevent idle and show stderr to the teammate\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "TaskCreated",
        summary: "When a task is being created",
        description: "Input to command is JSON with task_id, task_subject, task_description, teammate_name, and team_name.\nExit code 2 - prevent task creation and show stderr to the model\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "TaskCompleted",
        summary: "When a task is being marked as completed",
        description: "Input to command is JSON with task_id, task_subject, task_description, teammate_name, and team_name.\nExit code 2 - prevent task completion and show stderr to the model\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "Elicitation",
        summary: "When an MCP server requests user input",
        description: "Input to command is JSON with mcp_server_name and message.\nExit code 0 - use hook response if provided\nExit code 2 - deny the elicitation\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "ElicitationResult",
        summary: "After a user responds to an MCP elicitation",
        description: "Input to command is JSON with mcp_server_name, action, content, mode, and elicitation_id.\nExit code 0 - use hook response if provided\nExit code 2 - block the response\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "ConfigChange",
        summary: "When configuration files change during a session",
        description: "Input to command is JSON with source and file_path.\nExit code 0 - allow the change\nExit code 2 - block the change from being applied to the session\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "InstructionsLoaded",
        summary: "When an instruction file is loaded",
        description: "Input to command is JSON describing the instruction file and why it was loaded.\nThis hook is observability-only and does not support blocking.",
    },
    HookEventInfo {
        name: "WorktreeCreate",
        summary: "Create an isolated worktree",
        description: "Input to command is JSON with a suggested worktree slug.\nStdout should contain the absolute path to the created worktree directory.\nOther exit codes - worktree creation failed",
    },
    HookEventInfo {
        name: "WorktreeRemove",
        summary: "Remove a previously created worktree",
        description: "Input to command is JSON with the absolute worktree path.\nExit code 0 - worktree removed successfully\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "CwdChanged",
        summary: "After the working directory changes",
        description: "Input to command is JSON with old_cwd and new_cwd.\nCLAUDE_ENV_FILE is set for subsequent BashTool commands.\nOther exit codes - show stderr to user only",
    },
    HookEventInfo {
        name: "FileChanged",
        summary: "When a watched file changes",
        description: "Input to command is JSON with file_path and event.\nCLAUDE_ENV_FILE is set for subsequent BashTool commands.\nOther exit codes - show stderr to user only",
    },
];

#[derive(Clone, Debug)]
pub struct HooksDialogState {
    entries: Vec<HookEntry>,
    events: Vec<String>,
    selected_event: usize,
    selected_matcher: usize,
    selected_hook: usize,
    screen: Screen,
    load_error: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl HooksDialogState {
    pub fn load(project: &Path) -> Self {
        match hook_menu_details(project) {
            Ok(entries) => Self::from_entries(entries),
            Err(error) => {
                let mut state = Self::from_entries(Vec::new());
                state.load_error = Some(format!("Could not load hooks: {error}"));
                state
            }
        }
    }

    pub fn apply(&mut self, key: OverlayKey) -> HooksDialogOutcome {
        match key {
            OverlayKey::Up | OverlayKey::Char('k') => {
                let len = self.current_len();
                self.move_selection(-1, len);
                HooksDialogOutcome::Redraw
            }
            OverlayKey::Down | OverlayKey::Char('j') => {
                let len = self.current_len();
                self.move_selection(1, len);
                HooksDialogOutcome::Redraw
            }
            OverlayKey::Submit | OverlayKey::Right => {
                self.open_selected();
                HooksDialogOutcome::Redraw
            }
            OverlayKey::Cancel => {
                if self.screen == Screen::Events {
                    HooksDialogOutcome::Close
                } else {
                    self.go_back();
                    HooksDialogOutcome::Redraw
                }
            }
            _ => HooksDialogOutcome::Ignore,
        }
    }

    pub fn render(&self, width: u16, theme: &Theme) -> ui::Rendered {
        let (subtle, highlight, selected) = picker_styles(theme);
        let normal = Style::default();
        let width_usize = usize::from(width.max(1));
        let mut lines = Vec::new();

        match self.screen {
            Screen::Events => self.render_events(&mut lines, subtle, highlight, selected, normal),
            Screen::Matchers => {
                self.render_matchers(&mut lines, subtle, highlight, selected, normal)
            }
            Screen::Hooks => self.render_hooks(&mut lines, subtle, highlight, selected, normal),
            Screen::HookDetail => self.render_hook_detail(
                &mut lines,
                width_usize,
                subtle,
                highlight,
                selected,
                normal,
            ),
        }

        if !matches!(self.screen, Screen::HookDetail) {
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                truncate_to_width(
                    if self.screen == Screen::Events {
                        EVENTS_FOOTER
                    } else {
                        BACK_HINT
                    },
                    width_usize,
                ),
                subtle.add_modifier(Modifier::ITALIC),
            )));
        }
        picker_frame(lines, width)
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn selected_event_name(&self) -> Option<&str> {
        self.events.get(self.selected_event).map(String::as_str)
    }

    fn from_entries(entries: Vec<HookMenuDetail>) -> Self {
        let entries = entries.into_iter().map(HookEntry::from).collect::<Vec<_>>();
        let mut events = HOOK_EVENTS
            .iter()
            .map(|info| info.name.to_owned())
            .collect::<Vec<_>>();
        let mut extra = entries
            .iter()
            .map(|entry| entry.event.clone())
            .filter(|event| !events.iter().any(|known| known == event))
            .collect::<Vec<_>>();
        extra.sort_by(|left, right| left.to_lowercase().cmp(&right.to_lowercase()));
        extra.dedup();
        events.extend(extra);
        Self {
            entries,
            events,
            selected_event: 0,
            selected_matcher: 0,
            selected_hook: 0,
            screen: Screen::Events,
            load_error: None,
        }
    }

    fn render_events(
        &self,
        lines: &mut Vec<Line<'static>>,
        subtle: Style,
        highlight: Style,
        selected: Style,
        normal: Style,
    ) {
        lines.push(Line::from(Span::styled(
            TITLE.to_owned(),
            highlight.add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            format!(
                "{} {} configured",
                self.entries.len(),
                plural(self.entries.len(), "hook")
            ),
            subtle,
        )));
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(READ_ONLY_HINT.to_owned(), subtle)));
        if let Some(error) = &self.load_error {
            lines.push(Line::from(Span::styled(error.clone(), subtle)));
        }
        lines.push(Line::default());

        let start = self.selected_event.saturating_sub(4);
        let end = (start + 5).min(self.events.len());
        for (offset, index) in (start..end).enumerate() {
            let event = &self.events[index];
            let focused = index == self.selected_event;
            let count = self.count_for_event(event);
            let label = if count > 0 {
                format!("{event} ({count})")
            } else {
                event.clone()
            };
            let summary = event_info(event)
                .map(|info| info.summary)
                .unwrap_or("Custom hook event");
            let marker = if focused {
                "\u{276f} "
            } else if offset == 4 && end < self.events.len() {
                "\u{2193} "
            } else {
                "  "
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{marker}{}.  ", start + offset + 1), selected),
                Span::styled(
                    format!("{label:<20}"),
                    if focused { selected } else { normal },
                ),
                Span::styled(summary.to_owned(), subtle),
            ]));
        }
    }

    fn render_matchers(
        &self,
        lines: &mut Vec<Line<'static>>,
        subtle: Style,
        highlight: Style,
        selected: Style,
        normal: Style,
    ) {
        let Some(event) = self.selected_event_name() else {
            return;
        };
        let info = event_info(event);
        lines.push(Line::from(Span::styled(
            format!("{event} - Matchers"),
            highlight.add_modifier(Modifier::BOLD),
        )));
        if let Some(info) = info {
            push_description(lines, info.description, subtle);
        }
        lines.push(Line::default());

        let matchers = self.matchers_for_event(event);
        if matchers.is_empty() {
            lines.push(Line::from(Span::styled(
                EMPTY_EVENT_MESSAGE.to_owned(),
                subtle,
            )));
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(ADD_HOOKS_HINT.to_owned(), subtle)));
            return;
        }

        for (index, matcher) in matchers.iter().enumerate() {
            let focused = index == self.selected_matcher;
            let count = self.hooks_for(event, matcher).len();
            lines.push(Line::from(vec![
                Span::styled(
                    if focused { "\u{276f} " } else { "  " }.to_owned(),
                    selected,
                ),
                Span::styled(
                    display_matcher(matcher),
                    if focused { selected } else { normal },
                ),
                Span::styled(
                    format!(" \u{b7} {} {}", count, plural(count, "hook")),
                    subtle,
                ),
            ]));
        }
    }

    fn render_hooks(
        &self,
        lines: &mut Vec<Line<'static>>,
        subtle: Style,
        highlight: Style,
        selected: Style,
        normal: Style,
    ) {
        let Some(event) = self.selected_event_name() else {
            return;
        };
        let Some(matcher) = self.selected_matcher_key() else {
            return;
        };
        let info = event_info(event);
        let title = if event_supports_matcher(event) {
            format!("{event} - Matcher: {}", display_matcher(&matcher))
        } else {
            event.to_owned()
        };
        lines.push(Line::from(Span::styled(
            title,
            highlight.add_modifier(Modifier::BOLD),
        )));
        if let Some(info) = info {
            push_description(lines, info.description, subtle);
        }
        lines.push(Line::default());

        let hooks = self.hooks_for(event, &matcher);
        if hooks.is_empty() {
            lines.push(Line::from(Span::styled(
                EMPTY_EVENT_MESSAGE.to_owned(),
                subtle,
            )));
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(ADD_HOOKS_HINT.to_owned(), subtle)));
            return;
        }

        for (index, hook) in hooks.iter().enumerate() {
            let focused = index == self.selected_hook;
            lines.push(Line::from(vec![
                Span::styled(
                    if focused { "\u{276f} " } else { "  " }.to_owned(),
                    selected,
                ),
                Span::styled(hook_label(hook), if focused { selected } else { normal }),
            ]));
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(hook.source_header(), subtle),
            ]));
        }
    }

    fn render_hook_detail(
        &self,
        lines: &mut Vec<Line<'static>>,
        width: usize,
        subtle: Style,
        highlight: Style,
        _selected: Style,
        normal: Style,
    ) {
        let Some(event) = self.selected_event_name() else {
            return;
        };
        let Some(matcher) = self.selected_matcher_key() else {
            return;
        };
        let hooks = self.hooks_for(event, &matcher);
        let Some(hook) = hooks.get(self.selected_hook) else {
            return;
        };

        lines.push(Line::from(Span::styled(
            "Hook details".to_owned(),
            highlight.add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled("Event: ".to_owned(), subtle),
            Span::styled(event.to_owned(), normal.add_modifier(Modifier::BOLD)),
        ]));
        if event_supports_matcher(event) {
            lines.push(Line::from(vec![
                Span::styled("Matcher: ".to_owned(), subtle),
                Span::styled(
                    display_matcher(&matcher),
                    normal.add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        lines.push(Line::from(vec![
            Span::styled("Type: ".to_owned(), subtle),
            Span::styled(hook.hook_type.clone(), normal.add_modifier(Modifier::BOLD)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Source: ".to_owned(), subtle),
            Span::styled(hook.source_description(), subtle),
        ]));
        if let Some(plugin) = &hook.plugin_name {
            lines.push(Line::from(vec![
                Span::styled("Plugin: ".to_owned(), subtle),
                Span::styled(plugin.clone(), subtle),
            ]));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!("{}:", hook.content_label()),
            subtle,
        )));
        push_rounded_value(lines, &hook.content, width, subtle, normal);
        if let Some(message) = hook
            .status_message
            .as_deref()
            .filter(|message| !message.is_empty())
        {
            lines.push(Line::default());
            lines.push(Line::from(vec![
                Span::styled("Status message: ".to_owned(), subtle),
                Span::styled(message.to_owned(), subtle),
            ]));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "To modify or remove this hook, edit settings.json directly or ask Claude to help."
                .to_owned(),
            subtle,
        )));
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            BACK_HINT.to_owned(),
            subtle.add_modifier(Modifier::ITALIC),
        )));
    }

    fn current_len(&self) -> usize {
        match self.screen {
            Screen::Events => self.events.len(),
            Screen::Matchers => self
                .selected_event_name()
                .map(|event| self.matchers_for_event(event).len())
                .unwrap_or(0),
            Screen::Hooks => {
                let Some(event) = self.selected_event_name() else {
                    return 0;
                };
                let Some(matcher) = self.selected_matcher_key() else {
                    return 0;
                };
                self.hooks_for(event, &matcher).len()
            }
            Screen::HookDetail => 1,
        }
    }

    fn move_selection(&mut self, delta: isize, len: usize) {
        let selection = match self.screen {
            Screen::Events => &mut self.selected_event,
            Screen::Matchers => &mut self.selected_matcher,
            Screen::Hooks => &mut self.selected_hook,
            Screen::HookDetail => return,
        };
        if len == 0 {
            *selection = 0;
            return;
        }
        if delta < 0 {
            *selection = selection.saturating_sub(1);
        } else {
            *selection = (*selection + 1).min(len - 1);
        }
    }

    fn open_selected(&mut self) {
        match self.screen {
            Screen::Events => {
                let supports_matcher = self
                    .selected_event_name()
                    .is_some_and(event_supports_matcher);
                self.screen = if supports_matcher {
                    Screen::Matchers
                } else {
                    Screen::Hooks
                };
                self.selected_matcher = 0;
                self.selected_hook = 0;
            }
            Screen::Matchers => {
                if self.current_len() > 0 {
                    self.screen = Screen::Hooks;
                    self.selected_hook = 0;
                }
            }
            Screen::Hooks => {
                if self.current_len() > 0 {
                    self.screen = Screen::HookDetail;
                }
            }
            Screen::HookDetail => {}
        }
    }

    fn go_back(&mut self) {
        self.screen = match self.screen {
            Screen::Events => return,
            Screen::Matchers => Screen::Events,
            Screen::Hooks => {
                if self
                    .selected_event_name()
                    .is_some_and(event_supports_matcher)
                {
                    Screen::Matchers
                } else {
                    Screen::Events
                }
            }
            Screen::HookDetail => Screen::Hooks,
        };
    }

    fn count_for_event(&self, event: &str) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.event == event)
            .count()
    }

    fn matchers_for_event(&self, event: &str) -> Vec<String> {
        if !event_supports_matcher(event) {
            return vec![String::new()];
        }
        let mut matchers = self
            .entries
            .iter()
            .filter(|entry| entry.event == event)
            .map(|entry| entry.matcher.clone())
            .collect::<Vec<_>>();
        matchers.sort_by(|left, right| {
            let left_wildcard = left.is_empty();
            let right_wildcard = right.is_empty();
            right_wildcard
                .cmp(&left_wildcard)
                .then_with(|| left.to_lowercase().cmp(&right.to_lowercase()))
                .then_with(|| left.cmp(right))
        });
        matchers.dedup();
        matchers
    }

    fn selected_matcher_key(&self) -> Option<String> {
        let event = self.selected_event_name()?;
        self.matchers_for_event(event)
            .get(self.selected_matcher)
            .cloned()
    }

    fn hooks_for(&self, event: &str, matcher: &str) -> Vec<&HookEntry> {
        self.entries
            .iter()
            .filter(|entry| {
                entry.event == event && (!event_supports_matcher(event) || entry.matcher == matcher)
            })
            .collect()
    }
}

fn event_info(name: &str) -> Option<&'static HookEventInfo> {
    HOOK_EVENTS.iter().find(|info| info.name == name)
}

fn push_description(lines: &mut Vec<Line<'static>>, description: &str, style: Style) {
    for line in description.lines() {
        lines.push(Line::from(Span::styled(line.to_owned(), style)));
    }
}

fn plural(count: usize, singular: &str) -> String {
    if count == 1 {
        singular.to_owned()
    } else {
        format!("{singular}s")
    }
}

fn display_matcher(matcher: &str) -> String {
    if matcher.is_empty() {
        "(all)".to_owned()
    } else {
        matcher.to_owned()
    }
}

fn event_supports_matcher(event: &str) -> bool {
    matches!(
        event,
        "PreToolUse"
            | "PostToolUse"
            | "PostToolUseFailure"
            | "PermissionDenied"
            | "Notification"
            | "SessionStart"
            | "StopFailure"
            | "SubagentStart"
            | "SubagentStop"
            | "PreCompact"
            | "PostCompact"
            | "SessionEnd"
            | "PermissionRequest"
            | "Setup"
            | "Elicitation"
            | "ElicitationResult"
            | "ConfigChange"
            | "InstructionsLoaded"
    )
}

fn hook_label(hook: &HookEntry) -> String {
    format!("[{}] {}", hook.hook_type, hook.display_text())
}

fn push_rounded_value(
    lines: &mut Vec<Line<'static>>,
    value: &str,
    width: usize,
    border: Style,
    body: Style,
) {
    if width < 8 {
        lines.push(Line::from(Span::styled(
            truncate_to_width(value, width.max(1)),
            body,
        )));
        return;
    }
    let inner_width = width - 4;
    let horizontal = "\u{2500}".repeat(width - 2);
    lines.push(Line::from(Span::styled(
        format!("\u{256d}{horizontal}\u{256e}"),
        border,
    )));
    let wrapped = super::wrap::wrap(value, inner_width);
    for row in wrapped.split('\n') {
        let text = truncate_to_width(row, inner_width);
        let padding = inner_width.saturating_sub(Span::raw(text.clone()).width());
        lines.push(Line::from(vec![
            Span::styled("\u{2502}".to_owned(), border),
            Span::styled(format!(" {text}{} ", " ".repeat(padding)), body),
            Span::styled("\u{2502}".to_owned(), border),
        ]));
    }
    lines.push(Line::from(Span::styled(
        format!("\u{2570}{horizontal}\u{256f}"),
        border,
    )));
}

























































































































































































































































































































 
