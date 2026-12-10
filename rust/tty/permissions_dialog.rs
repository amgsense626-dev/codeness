//! The `/permissions` dialog, following doge's
//! `src/components/permissions/rules/PermissionRuleList.tsx`.
//!
//! It loads the rule list through [`crate::commands::permission_editor_rules`]
//! and renders the five doge tabs (`Recently denied`, `Allow`, `Ask`, `Deny`,
//! `Workspace`). Detail, confirmation and input screens report outcomes for the
//! host to persist; this module never writes a settings file.
//!
//! The visual strings are doge's verbatim: the title, the per-tab description,
//! the `⌕ Search…` placeholder, the `Add a new rule…` / `Add directory…`
//! labels, the recently-denied empty text, and the four footer variants.

use std::path::{Path, PathBuf};

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use super::{OverlayKey, picker_frame, picker_styles, ui};
use crate::{
    auto_mode::AutoModeDenial,
    commands::{
        AddDirectoryResult, PermissionEditorRule, add_dir_help_message,
        configured_additional_directories, lexical_absolute, permission_editor_rule_editable,
        permission_editor_rules, validate_directory_for_workspace,
    },
    permissions::{
        PermissionRuleBehavior, PermissionRuleSource, permission_rule_source_display_string,
    },
    tty::theme::Theme,
};

pub const TITLE: &str = "Permissions:";
pub const SEARCH_PLACEHOLDER: &str = "\u{2315} Search\u{2026}";
pub const ADD_RULE_LABEL: &str = "Add a new rule\u{2026}";
pub const ADD_DIRECTORY_LABEL: &str = "Add directory\u{2026}";
pub const EMPTY_RECENT_DENIALS: &str =
    "No recent denials. Commands denied by the auto mode classifier will appear here.";
pub const ORIGINAL_WORKING_DIRECTORY: &str = "(Original working directory)";
pub const DISMISS_MESSAGE: &str = "Permissions dialog dismissed";
pub const NO_MATCHES: &str = "No matching rules.";

pub const HEADER_FOOTER: &str =
    "\u{2190}/\u{2192} tab switch \u{b7} \u{2193} return \u{b7} Esc cancel";
pub const SEARCH_FOOTER: &str =
    "Type to filter \u{b7} Enter/\u{2193} select \u{b7} \u{2191} tabs \u{b7} Esc clear";
pub const RECENT_FOOTER: &str = "Enter approve \u{b7} r retry \u{b7} \u{2191}\u{2193} navigate \u{b7} \u{2190}/\u{2192} switch \u{b7} Esc cancel";
pub const LIST_FOOTER: &str = "\u{2191}\u{2193} navigate \u{b7} Enter select \u{b7} Type to search \u{b7} \u{2190}/\u{2192} switch \u{b7} Esc cancel";
pub const RULE_DETAIL_FOOTER: &str = "\u{2191}\u{2193} choose \u{b7} Enter confirm \u{b7} Esc back";
pub const PROTECTED_RULE_FOOTER: &str = "Esc back";
pub const ADD_DIRECTORY_FOOTER: &str = "Enter add \u{b7} Esc cancel";
pub const REMOVE_DIRECTORY_FOOTER: &str =
    "\u{2191}\u{2193} choose \u{b7} Enter confirm \u{b7} Esc back";
pub const MANAGED_RULE_NOTICE: &str =
    "This rule is configured by managed settings and cannot be modified.";
pub const MANAGED_RULE_CONTACT: &str = "Contact your system administrator for more information.";
pub const READ_ONLY_RULE_NOTICE: &str =
    "This rule comes from a read-only source and cannot be modified from this dialog.";
pub const ADD_DIRECTORY_PROMPT: &str = "Enter the path to the directory:";
pub const ADD_DIRECTORY_PLACEHOLDER: &str = "Directory path\u{2026}";
pub const RULE_SAVE_PROMPT: &str = "Where should this rule be saved?";
pub const RULE_SAVE_FOOTER: &str = "\u{2191}\u{2193} choose \u{b7} Enter confirm \u{b7} Esc back";
pub const REMOVE_DIRECTORY_TITLE: &str = "Remove directory from workspace?";
pub const REMOVE_DIRECTORY_DESCRIPTION: &str =
    "Claude Code will no longer have access to files in this directory.";

const RULE_SAVE_DESTINATIONS: [(PermissionRuleSource, &str, &str); 3] = [
    (
        PermissionRuleSource::LocalSettings,
        "Project settings (local)",
        "Saved in .claude/settings.local.json",
    ),
    (
        PermissionRuleSource::ProjectSettings,
        "Project settings",
        "Checked in at .claude/settings.json",
    ),
    (
        PermissionRuleSource::UserSettings,
        "User settings",
        "Saved in ~/.claude/settings.json",
    ),
];

const VISIBLE_OPTIONS: usize = 10;
const POINTER: &str = "\u{276f}";
const ARROW_DOWN: &str = "\u{2193}";
const ARROW_UP: &str = "\u{2191}";

/// One of the five tabs in doge's `PermissionRuleList`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionsTab {
    RecentlyDenied,
    Allow,
    Ask,
    Deny,
    Workspace,
}

impl PermissionsTab {
    pub const ALL: [Self; 5] = [
        Self::RecentlyDenied,
        Self::Allow,
        Self::Ask,
        Self::Deny,
        Self::Workspace,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::RecentlyDenied => "Recently denied",
            Self::Allow => "Allow",
            Self::Ask => "Ask",
            Self::Deny => "Deny",
            Self::Workspace => "Workspace",
        }
    }

    pub const fn is_rules_tab(self) -> bool {
        matches!(self, Self::Allow | Self::Ask | Self::Deny)
    }

    pub const fn behavior(self) -> Option<PermissionRuleBehavior> {
        match self {
            Self::Allow => Some(PermissionRuleBehavior::Allow),
            Self::Ask => Some(PermissionRuleBehavior::Ask),
            Self::Deny => Some(PermissionRuleBehavior::Deny),
            Self::RecentlyDenied | Self::Workspace => None,
        }
    }

    /// `PermissionRulesTab`'s description map (`PermissionRuleList.tsx:310-315`).
    pub const fn description(self) -> Option<&'static str> {
        match self {
            Self::Allow => Some("Claude Code won't ask before using allowed tools."),
            Self::Ask => {
                Some("Claude Code will always ask for confirmation before using these tools.")
            }
            Self::Deny => Some("Claude Code will always reject requests to use denied tools."),
            Self::RecentlyDenied | Self::Workspace => None,
        }
    }
}

/// Which pane currently owns the arrow keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionsFocus {
    Header,
    Search,
    List,
    RuleInput,
    RuleSource,
}

/// The result of one `/permissions` keystroke.
///
/// Persistence outcomes (`DeleteRule`, `SaveRule`, `SaveWorkspaceDirectory`,
/// `DeleteWorkspaceDirectory`) are handled by the host; this module only keeps
/// the in-memory cursor and view state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionsDialogOutcome {
    Redraw,
    Ignore,
    Close(String),
    AddRuleRequested(PermissionsTab),
    SelectRule {
        tab: PermissionsTab,
        rule: String,
        source: PermissionRuleSource,
    },
    DeleteRule {
        tab: PermissionsTab,
        behavior: PermissionRuleBehavior,
        rule: String,
        source: PermissionRuleSource,
    },
    AddWorkspaceDirectoryRequested,
    SaveWorkspaceDirectory(PathBuf),
    RemoveWorkspaceDirectoryRequested(PathBuf),
    DeleteWorkspaceDirectory(PathBuf),
    ToggleDenial {
        index: usize,
        approved: bool,
        display: String,
    },
    RetryDenial {
        index: usize,
        retry: bool,
        display: String,
    },
    SaveRule {
        tab: PermissionsTab,
        rule: String,
        source: PermissionRuleSource,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    AddRule,
    Rule(usize),
    AddDirectory,
    Directory(PathBuf),
    Denial(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RuleDetailState {
    tab: PermissionsTab,
    behavior: PermissionRuleBehavior,
    rule: String,
    source: PermissionRuleSource,
    choice: usize,
    editable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceInputState {
    input: String,
    error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DirectoryRemovalState {
    path: PathBuf,
    choice: usize,
}

/// State for the five-tab `/permissions` pane.
#[derive(Clone, Debug)]
pub struct PermissionsDialogState {
    project: PathBuf,
    rules: Vec<PermissionEditorRule>,
    denials: Vec<AutoModeDenial>,
    approved_denials: Vec<bool>,
    retry_denials: Vec<bool>,
    workspace_dirs: Vec<PathBuf>,
    /// Directories removed for THIS session only (`RemoveWorkspaceDirectory.tsx`
    /// applies `removeDirectories` with `destination: "session"`). The saved
    /// settings chain is never rewritten by a removal.
    session_removed_dirs: Vec<PathBuf>,
    tab: PermissionsTab,
    focus: PermissionsFocus,
    selected: usize,
    query: String,
    rule_input: Option<String>,
    pending_rule: Option<String>,
    rule_source_focus: usize,
    rule_detail: Option<RuleDetailState>,
    workspace_input: Option<WorkspaceInputState>,
    directory_removal: Option<DirectoryRemovalState>,
    load_error: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PermissionsDialogState {
    /// Load the dialog from the enabled settings chain.
    ///
    /// Rules come from the same read path `/permissions` already used
    /// (`commands::permission_editor_rules`), and workspace rows come from the
    /// project's `permissions.additionalDirectories` entries. Nothing here
    /// opens a file for writing.
    pub fn load(project: &Path) -> Self {
        let (rules, load_error) = read_rules();
        let mut state = Self::from_parts(project, rules, Vec::new());
        state.workspace_dirs = configured_additional_directories(project);
        state.load_error = load_error;
        state
    }

    /// Load a dialog from an already-read rule list.
    ///
    /// Kept public for callers that cache the settings chain, and used by the
    /// tests so they do not depend on the host's real settings.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn from_rules(project: &Path, rules: Vec<PermissionEditorRule>) -> Self {
        let mut state = Self::from_parts(project, rules, Vec::new());
        state.workspace_dirs = configured_additional_directories(project);
        state
    }

    /// Re-read rules and workspace directories after a persisted edit,
    /// preserving the active tab and cursor.
    pub fn reload(&mut self) {
        let (rules, load_error) = read_rules();
        self.rules = rules;
        self.workspace_dirs = configured_additional_directories(&self.project);
        self.load_error = load_error;
        self.rule_input = None;
        self.pending_rule = None;
        self.rule_source_focus = 0;
        self.rule_detail = None;
        self.workspace_input = None;
        self.directory_removal = None;
        let len = self.visible_rows().len();
        if len == 0 {
            self.selected = 0;
            if self.focus == PermissionsFocus::List {
                self.focus = PermissionsFocus::Header;
            }
        } else {
            self.selected = self.selected.min(len - 1);
        }
    }

    fn from_parts(
        project: &Path,
        rules: Vec<PermissionEditorRule>,
        denials: Vec<AutoModeDenial>,
    ) -> Self {
        let approved_denials = vec![false; denials.len()];
        let retry_denials = vec![false; denials.len()];
        let has_denials = !denials.is_empty();
        Self {
            project: project.to_path_buf(),
            rules,
            denials,
            approved_denials,
            retry_denials,
            workspace_dirs: Vec::new(),
            session_removed_dirs: Vec::new(),
            tab: if has_denials {
                PermissionsTab::RecentlyDenied
            } else {
                PermissionsTab::Allow
            },
            focus: if has_denials {
                PermissionsFocus::List
            } else {
                PermissionsFocus::Header
            },
            selected: 0,
            query: String::new(),
            rule_input: None,
            pending_rule: None,
            rule_source_focus: 0,
            rule_detail: None,
            workspace_input: None,
            directory_removal: None,
            load_error: None,
        }
    }

    /// Attach the most recent auto-mode denials.
    ///
    /// doge's default tab is `Recently denied` when the log is non-empty, so
    /// the same rule is applied here.
    pub fn with_denials(mut self, denials: Vec<AutoModeDenial>) -> Self {
        self.set_denials(denials);
        self
    }

    pub fn set_denials(&mut self, denials: Vec<AutoModeDenial>) {
        self.denials = denials;
        self.approved_denials = vec![false; self.denials.len()];
        self.retry_denials = vec![false; self.denials.len()];
        if !self.denials.is_empty() {
            self.tab = PermissionsTab::RecentlyDenied;
            self.focus = PermissionsFocus::List;
            self.selected = 0;
            self.query.clear();
            self.rule_detail = None;
            self.workspace_input = None;
            self.directory_removal = None;
        }
    }

    pub fn active_tab(&self) -> PermissionsTab {
        self.tab
    }

    pub fn focus(&self) -> PermissionsFocus {
        self.focus
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn selected_index(&self) -> Option<usize> {
        let len = self.visible_rows().len();
        (len > 0).then_some(self.selected.min(len - 1))
    }

    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Switch tabs without a key press. The header takes focus, matching
    /// `handleTabChange` in doge's `Tabs`.
    pub fn select_tab(&mut self, tab: PermissionsTab) {
        self.tab = tab;
        self.focus = PermissionsFocus::Header;
        self.selected = 0;
        self.query.clear();
        self.rule_input = None;
        self.pending_rule = None;
        self.rule_source_focus = 0;
        self.rule_detail = None;
        self.workspace_input = None;
        self.directory_removal = None;
    }

    pub fn apply(&mut self, key: OverlayKey) -> PermissionsDialogOutcome {
        if self.pending_rule.is_some() && self.focus == PermissionsFocus::RuleSource {
            return self.apply_rule_source(key);
        }
        if self.rule_detail.is_some() {
            return self.apply_rule_detail(key);
        }
        if self.workspace_input.is_some() {
            return self.apply_workspace_input(key);
        }
        if self.directory_removal.is_some() {
            return self.apply_directory_removal(key);
        }
        match self.focus {
            PermissionsFocus::Search => self.apply_search(key),
            PermissionsFocus::Header => self.apply_header(key),
            PermissionsFocus::List => self.apply_list(key),
            PermissionsFocus::RuleInput => self.apply_rule_input(key),
            PermissionsFocus::RuleSource => PermissionsDialogOutcome::Ignore,
        }
    }

    /// Whether the current screen owns raw text input. The host maps `/` and
    /// pasted text through this before its global key bindings.
    pub fn text_input_active(&self) -> bool {
        self.focus == PermissionsFocus::RuleInput || self.workspace_input.is_some()
    }

    /// Session-only workspace removal (`RemoveWorkspaceDirectory.tsx:27-35`):
    /// hide the row and stop using the directory for validation, but leave the
    /// user/project/local settings untouched.
    pub fn remove_workspace_directory(&mut self, path: &Path) {
        if !self
            .session_removed_dirs
            .iter()
            .any(|existing| existing == path)
        {
            self.session_removed_dirs.push(path.to_path_buf());
        }
        self.directory_removal = None;
        let len = self.visible_rows().len();
        if len > 0 {
            self.selected = self.selected.min(len - 1);
        }
    }

    fn apply_rule_source(&mut self, key: OverlayKey) -> PermissionsDialogOutcome {
        match key {
            OverlayKey::Up | OverlayKey::Char('k') => {
                self.rule_source_focus = (self.rule_source_focus + RULE_SAVE_DESTINATIONS.len()
                    - 1)
                    % RULE_SAVE_DESTINATIONS.len();
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Down | OverlayKey::Char('j') => {
                self.rule_source_focus =
                    (self.rule_source_focus + 1) % RULE_SAVE_DESTINATIONS.len();
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Submit => {
                let Some(rule) = self.pending_rule.take() else {
                    return PermissionsDialogOutcome::Ignore;
                };
                let source = RULE_SAVE_DESTINATIONS[self.rule_source_focus].0;
                self.focus = PermissionsFocus::List;
                PermissionsDialogOutcome::SaveRule {
                    tab: self.tab,
                    rule,
                    source,
                }
            }
            OverlayKey::Cancel => {
                self.pending_rule = None;
                self.rule_source_focus = 0;
                self.focus = PermissionsFocus::List;
                PermissionsDialogOutcome::Redraw
            }
            _ => PermissionsDialogOutcome::Ignore,
        }
    }

    fn apply_rule_detail(&mut self, key: OverlayKey) -> PermissionsDialogOutcome {
        let Some(detail) = self.rule_detail.as_mut() else {
            return PermissionsDialogOutcome::Ignore;
        };
        if !detail.editable {
            if key == OverlayKey::Cancel {
                self.rule_detail = None;
                return PermissionsDialogOutcome::Redraw;
            }
            return PermissionsDialogOutcome::Ignore;
        }
        match key {
            OverlayKey::Up | OverlayKey::Char('k') => {
                detail.choice = 0;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Down | OverlayKey::Char('j') => {
                detail.choice = 1;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Left | OverlayKey::Right | OverlayKey::Tab | OverlayKey::BackTab => {
                detail.choice = 1 - detail.choice.min(1);
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Submit => {
                let tab = detail.tab;
                let behavior = detail.behavior;
                let rule = detail.rule.clone();
                let source = detail.source;
                let delete = detail.choice == 0;
                self.rule_detail = None;
                if delete {
                    PermissionsDialogOutcome::DeleteRule {
                        tab,
                        behavior,
                        rule,
                        source,
                    }
                } else {
                    PermissionsDialogOutcome::Redraw
                }
            }
            OverlayKey::Cancel => {
                self.rule_detail = None;
                PermissionsDialogOutcome::Redraw
            }
            _ => PermissionsDialogOutcome::Ignore,
        }
    }

    fn apply_workspace_input(&mut self, key: OverlayKey) -> PermissionsDialogOutcome {
        let Some(input) = self.workspace_input.as_mut() else {
            return PermissionsDialogOutcome::Ignore;
        };
        match key {
            OverlayKey::Char(character) => {
                input.input.push(character);
                input.error = None;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Backspace => {
                input.input.pop();
                input.error = None;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Cancel => {
                self.workspace_input = None;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Submit => {
                let raw = input.input.trim().to_owned();
                let mut working_dirs = vec![lexical_absolute(&self.project)];
                working_dirs.extend(
                    self.workspace_dirs
                        .iter()
                        .filter(|path| !self.session_removed_dirs.contains(path))
                        .cloned(),
                );
                match validate_directory_for_workspace(&raw, &working_dirs) {
                    AddDirectoryResult::Success { absolute_path } => {
                        self.workspace_input = None;
                        PermissionsDialogOutcome::SaveWorkspaceDirectory(absolute_path)
                    }
                    other => {
                        input.error = Some(add_dir_help_message(&other));
                        PermissionsDialogOutcome::Redraw
                    }
                }
            }
            _ => PermissionsDialogOutcome::Ignore,
        }
    }

    fn apply_directory_removal(&mut self, key: OverlayKey) -> PermissionsDialogOutcome {
        let Some(removal) = self.directory_removal.as_mut() else {
            return PermissionsDialogOutcome::Ignore;
        };
        match key {
            OverlayKey::Up | OverlayKey::Char('k') => {
                removal.choice = 0;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Down | OverlayKey::Char('j') => {
                removal.choice = 1;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Left | OverlayKey::Right | OverlayKey::Tab | OverlayKey::BackTab => {
                removal.choice = 1 - removal.choice.min(1);
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Submit => {
                let path = removal.path.clone();
                let delete = removal.choice == 0;
                self.directory_removal = None;
                if delete {
                    PermissionsDialogOutcome::DeleteWorkspaceDirectory(path)
                } else {
                    PermissionsDialogOutcome::Redraw
                }
            }
            OverlayKey::Cancel => {
                self.directory_removal = None;
                PermissionsDialogOutcome::Redraw
            }
            _ => PermissionsDialogOutcome::Ignore,
        }
    }

    fn apply_rule_input(&mut self, key: OverlayKey) -> PermissionsDialogOutcome {
        match key {
            OverlayKey::Char(character) => {
                if let Some(input) = self.rule_input.as_mut() {
                    input.push(character);
                }
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Backspace => {
                if let Some(input) = self.rule_input.as_mut() {
                    input.pop();
                }
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Cancel => {
                self.rule_input = None;
                self.focus = PermissionsFocus::List;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Submit => {
                let rule = self.rule_input.take().unwrap_or_default().trim().to_owned();
                if rule.is_empty() {
                    self.focus = PermissionsFocus::List;
                    PermissionsDialogOutcome::Ignore
                } else {
                    self.pending_rule = Some(rule);
                    self.rule_source_focus = 0;
                    self.focus = PermissionsFocus::RuleSource;
                    PermissionsDialogOutcome::Redraw
                }
            }
            _ => PermissionsDialogOutcome::Ignore,
        }
    }

    fn apply_search(&mut self, key: OverlayKey) -> PermissionsDialogOutcome {
        match key {
            OverlayKey::Char(character) => {
                self.query.push(character);
                self.selected = 0;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Backspace => {
                self.query.pop();
                self.selected = 0;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Cancel => {
                self.query.clear();
                self.focus = PermissionsFocus::Header;
                self.selected = 0;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Up => {
                self.focus = PermissionsFocus::Header;
                self.selected = 0;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Down | OverlayKey::Submit => {
                if !self.visible_rows().is_empty() {
                    self.focus = PermissionsFocus::List;
                    self.selected = 0;
                    PermissionsDialogOutcome::Redraw
                } else {
                    PermissionsDialogOutcome::Ignore
                }
            }
            _ => PermissionsDialogOutcome::Ignore,
        }
    }

    fn apply_header(&mut self, key: OverlayKey) -> PermissionsDialogOutcome {
        match key {
            OverlayKey::Left | OverlayKey::BackTab => {
                self.switch_tab(-1);
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Right | OverlayKey::Tab => {
                self.switch_tab(1);
                PermissionsDialogOutcome::Redraw
            }
            // Tabs only advertise `↓ return`, and legacy's header does not
            // bind Enter. Keeping Enter here meant the submit keystroke that
            // mounted `/permissions` (when it also reached the dialog) dropped
            // straight into the rule list, so the dialog opened list-focused
            // with a cursor legacy never showed.
            OverlayKey::Down => {
                if self.visible_rows().is_empty() {
                    return PermissionsDialogOutcome::Ignore;
                }
                self.focus = PermissionsFocus::List;
                self.selected = 0;
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Search => self.start_search(""),
            OverlayKey::Char('/') => self.start_search(""),
            OverlayKey::Char(character) if starts_search(character) => {
                self.start_search(&character.to_string())
            }
            OverlayKey::Cancel => PermissionsDialogOutcome::Close(DISMISS_MESSAGE.to_owned()),
            _ => PermissionsDialogOutcome::Ignore,
        }
    }

    fn apply_list(&mut self, key: OverlayKey) -> PermissionsDialogOutcome {
        match key {
            OverlayKey::Up => {
                if self.selected == 0 {
                    self.focus = PermissionsFocus::Header;
                    PermissionsDialogOutcome::Redraw
                } else {
                    self.selected -= 1;
                    PermissionsDialogOutcome::Redraw
                }
            }
            OverlayKey::Down => {
                let len = self.visible_rows().len();
                if len == 0 {
                    return PermissionsDialogOutcome::Ignore;
                }
                self.selected = (self.selected + 1).min(len - 1);
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Left => {
                self.focus = PermissionsFocus::Header;
                self.switch_tab(-1);
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Right => {
                self.focus = PermissionsFocus::Header;
                self.switch_tab(1);
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Tab => {
                self.focus = PermissionsFocus::Header;
                self.switch_tab(1);
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::BackTab => {
                self.focus = PermissionsFocus::Header;
                self.switch_tab(-1);
                PermissionsDialogOutcome::Redraw
            }
            OverlayKey::Submit => self.activate_selected(),
            OverlayKey::Search => self.start_search(""),
            OverlayKey::Char('/') => self.start_search(""),
            OverlayKey::Char('r') if self.tab == PermissionsTab::RecentlyDenied => {
                self.retry_selected()
            }
            OverlayKey::Char(character) if starts_search(character) => {
                self.start_search(&character.to_string())
            }
            OverlayKey::Cancel => PermissionsDialogOutcome::Close(DISMISS_MESSAGE.to_owned()),
            _ => PermissionsDialogOutcome::Ignore,
        }
    }

    fn switch_tab(&mut self, delta: isize) {
        let current = PermissionsTab::ALL
            .iter()
            .position(|tab| *tab == self.tab)
            .unwrap_or(0);
        let len = PermissionsTab::ALL.len() as isize;
        let next = (current as isize + delta).rem_euclid(len) as usize;
        self.select_tab(PermissionsTab::ALL[next]);
    }

    fn start_search(&mut self, initial: &str) -> PermissionsDialogOutcome {
        if !self.tab.is_rules_tab() {
            return PermissionsDialogOutcome::Ignore;
        }
        self.focus = PermissionsFocus::Search;
        self.query.clear();
        self.query.push_str(initial);
        self.selected = 0;
        PermissionsDialogOutcome::Redraw
    }

    fn activate_selected(&mut self) -> PermissionsDialogOutcome {
        let Some(row) = self.selected_row() else {
            return PermissionsDialogOutcome::Ignore;
        };
        match (self.tab, row) {
            (_, Row::AddRule) => {
                self.rule_input = Some(String::new());
                self.focus = PermissionsFocus::RuleInput;
                PermissionsDialogOutcome::AddRuleRequested(self.tab)
            }
            (tab, Row::Rule(index)) => {
                let Some(rule) = self.rules.get(index) else {
                    return PermissionsDialogOutcome::Ignore;
                };
                let behavior = rule.behavior;
                let rule_text = rule.rule.clone();
                let source = rule.source;
                self.rule_detail = Some(RuleDetailState {
                    tab,
                    behavior,
                    rule: rule_text.clone(),
                    source,
                    choice: 0,
                    editable: permission_editor_rule_editable(source),
                });
                PermissionsDialogOutcome::SelectRule {
                    tab,
                    rule: rule_text,
                    source,
                }
            }
            (_, Row::AddDirectory) => {
                self.workspace_input = Some(WorkspaceInputState {
                    input: String::new(),
                    error: None,
                });
                PermissionsDialogOutcome::AddWorkspaceDirectoryRequested
            }
            (_, Row::Directory(path)) => {
                let requested = path.clone();
                self.directory_removal = Some(DirectoryRemovalState { path, choice: 0 });
                PermissionsDialogOutcome::RemoveWorkspaceDirectoryRequested(requested)
            }
            (_, Row::Denial(index)) => {
                let display = self
                    .denials
                    .get(index)
                    .map(|denial| denial.display.clone())
                    .unwrap_or_default();
                let Some(approved) = self.approved_denials.get_mut(index) else {
                    return PermissionsDialogOutcome::Ignore;
                };
                *approved = !*approved;
                PermissionsDialogOutcome::ToggleDenial {
                    index,
                    approved: *approved,
                    display,
                }
            }
        }
    }

    fn retry_selected(&mut self) -> PermissionsDialogOutcome {
        let Some(Row::Denial(index)) = self.selected_row() else {
            return PermissionsDialogOutcome::Ignore;
        };
        let display = self
            .denials
            .get(index)
            .map(|denial| denial.display.clone())
            .unwrap_or_default();
        let Some(retry) = self.retry_denials.get_mut(index) else {
            return PermissionsDialogOutcome::Ignore;
        };
        *retry = !*retry;
        let retry = *retry;
        if let Some(approved) = self.approved_denials.get_mut(index) {
            *approved = true;
        }
        PermissionsDialogOutcome::RetryDenial {
            index,
            retry,
            display,
        }
    }

    fn selected_row(&self) -> Option<Row> {
        let rows = self.visible_rows();
        rows.get(self.selected.min(rows.len().saturating_sub(1)))
            .cloned()
    }

    fn visible_rows(&self) -> Vec<Row> {
        match self.tab {
            PermissionsTab::RecentlyDenied => (0..self.denials.len()).map(Row::Denial).collect(),
            PermissionsTab::Workspace => {
                let mut rows: Vec<Row> = self
                    .workspace_dirs
                    .iter()
                    .filter(|path| !self.session_removed_dirs.contains(path))
                    .cloned()
                    .map(Row::Directory)
                    .collect();
                rows.push(Row::AddDirectory);
                rows
            }
            PermissionsTab::Allow | PermissionsTab::Ask | PermissionsTab::Deny => {
                let mut rows = Vec::new();
                if self.query.is_empty() {
                    rows.push(Row::AddRule);
                }
                let Some(behavior) = self.tab.behavior() else {
                    return rows;
                };
                let query = self.query.to_lowercase();
                let mut indices: Vec<usize> = self
                    .rules
                    .iter()
                    .enumerate()
                    .filter(|(_, rule)| rule.behavior == behavior)
                    .filter(|(_, rule)| {
                        query.is_empty() || rule.rule.to_lowercase().contains(&query)
                    })
                    .map(|(index, _)| index)
                    .collect();
                indices.sort_by(|left, right| {
                    let left = &self.rules[*left].rule;
                    let right = &self.rules[*right].rule;
                    left.to_lowercase()
                        .cmp(&right.to_lowercase())
                        .then_with(|| left.cmp(right))
                });
                rows.extend(indices.into_iter().map(Row::Rule));
                rows
            }
        }
    }

    fn row_label(&self, row: &Row) -> String {
        match row {
            Row::AddRule => ADD_RULE_LABEL.to_owned(),
            Row::Rule(index) => self
                .rules
                .get(*index)
                .map(|rule| rule.rule.clone())
                .unwrap_or_default(),
            Row::AddDirectory => ADD_DIRECTORY_LABEL.to_owned(),
            Row::Directory(path) => path.display().to_string(),
            Row::Denial(index) => {
                let denial = &self.denials[*index];
                let status = if self.approved_denials.get(*index).copied().unwrap_or(false) {
                    "\u{2713}"
                } else {
                    "\u{2717}"
                };
                let suffix = if self.retry_denials.get(*index).copied().unwrap_or(false) {
                    " (retry)"
                } else {
                    ""
                };
                format!("{status} {}{suffix}", denial.display)
            }
        }
    }

    /// Render the dialog at `width`. The caller owns the surrounding rule and
    /// the two-column indent, as with the other `/permissions`-sized panes.
    pub fn render(&self, width: u16, theme: &Theme) -> ui::Rendered {
        let (subtle, highlight, selected_style) = picker_styles(theme);
        if let Some(detail) = &self.rule_detail {
            return self.render_rule_detail(width, detail, subtle, selected_style);
        }
        if let Some(rule) = self.pending_rule.as_deref() {
            return self.render_rule_source(width, rule, subtle, highlight, selected_style);
        }
        if let Some(input) = &self.workspace_input {
            return self.render_workspace_input(width, input, subtle, highlight, selected_style);
        }
        if let Some(removal) = &self.directory_removal {
            return self.render_directory_removal(width, removal, subtle, selected_style);
        }
        let width_usize = usize::from(width.max(1));
        let mut lines: Vec<Line<'static>> = Vec::new();

        lines.push(self.header_line(width_usize, highlight, selected_style));
        lines.push(Line::default());

        let mut input_row = (self.focus == PermissionsFocus::Header).then_some(0);
        let rows = self.visible_rows();
        match self.tab {
            PermissionsTab::RecentlyDenied => {
                if rows.is_empty() {
                    push_wrapped(&mut lines, EMPTY_RECENT_DENIALS, width_usize, subtle);
                } else {
                    self.push_rows(&mut lines, &rows, width_usize, selected_style);
                }
            }
            PermissionsTab::Workspace => {
                lines.push(Line::from(vec![
                    Span::raw(format!("  -  {}", self.project.display())),
                    Span::styled(format!(" {ORIGINAL_WORKING_DIRECTORY}"), subtle),
                ]));
                self.push_rows(&mut lines, &rows, width_usize, selected_style);
            }
            PermissionsTab::Allow | PermissionsTab::Ask | PermissionsTab::Deny => {
                if let Some(description) = self.tab.description() {
                    push_wrapped(&mut lines, description, width_usize, Style::default());
                }
                if let Some(error) = &self.load_error {
                    push_wrapped(
                        &mut lines,
                        &format!("Could not load permission rules: {error}"),
                        width_usize,
                        subtle,
                    );
                }
                let box_width = self.search_box_width(&rows, width_usize);
                if self.focus == PermissionsFocus::Search {
                    input_row = Some(lines.len() + usize::from(box_width >= 5));
                }
                lines.extend(search_box_lines(
                    box_width,
                    &self.query,
                    self.focus == PermissionsFocus::Search,
                    subtle,
                    selected_style,
                ));
                if let Some(input) = &self.rule_input {
                    input_row = Some(lines.len());
                    let label = format!("New {} rule: ", self.tab.label().to_ascii_lowercase());
                    // One row, and the end the user is typing is the end that
                    // has to stay on screen: the dialog has no horizontal scroll,
                    // and a row wider than the pane is wrapped by the frame,
                    // which steals a body row from the rule list.
                    let room = width_usize.saturating_sub(2 + display_width(&label));
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
                        Span::styled(tail_to_width(input, room), selected_style),
                    ]));
                }
                lines.push(Line::default());
                if rows.is_empty() {
                    push_wrapped(&mut lines, NO_MATCHES, width_usize, subtle);
                } else {
                    self.push_rows(&mut lines, &rows, width_usize, selected_style);
                }
            }
        }

        lines.push(Line::default());
        // The footer is one row of chrome: prefer the full hint, fall back to
        // the compact one, and only then clip, rather than letting the frame
        // wrap the hint onto a second, unindented row.
        let full = format!(" {}", self.footer());
        let text = if display_width(&full) <= width_usize {
            full
        } else {
            let compact = format!(" {}", self.compact_footer());
            if display_width(&compact) <= width_usize {
                compact
            } else {
                clip_row(&compact, width_usize)
            }
        };
        lines.push(Line::from(Span::styled(
            text,
            subtle.add_modifier(Modifier::ITALIC),
        )));
        match input_row {
            Some(row) => ui::dialog_frame_with_text_caret(lines, width, Some(row)),
            // Selectable lists/header rows may expose focus styling, but must
            // not request a blinking hardware caret.
            None => ui::dialog_frame_with_focus(lines, width, None),
        }
    }

    fn render_rule_source(
        &self,
        width: u16,
        rule: &str,
        subtle: Style,
        highlight: Style,
        selected: Style,
    ) -> ui::Rendered {
        let width_usize = usize::from(width.max(1));
        let mut lines = vec![
            Line::from(Span::styled(
                format!(
                    "Add {} permission rule",
                    self.tab.label().to_ascii_lowercase()
                ),
                highlight.add_modifier(Modifier::BOLD),
            )),
            Line::default(),
            Line::from(Span::styled(
                format!("  {}", clip_row(rule, width_usize.saturating_sub(2))),
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::default(),
            Line::from(RULE_SAVE_PROMPT.to_owned()),
            Line::default(),
        ];
        let label_width = RULE_SAVE_DESTINATIONS
            .iter()
            .map(|(_, label, _)| label.len())
            .max()
            .unwrap_or(0);
        for (index, (_, label, description)) in RULE_SAVE_DESTINATIONS.iter().enumerate() {
            let focused = index == self.rule_source_focus;
            let padding = " ".repeat(label_width.saturating_sub(label.len()));
            lines.push(Line::from(vec![
                Span::styled(
                    format!(
                        "  {}{}. {label}{padding}  ",
                        if focused { "\u{276f} " } else { "  " },
                        index + 1
                    ),
                    if focused { selected } else { Style::default() },
                ),
                Span::styled((*description).to_owned(), subtle),
            ]));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!(" {RULE_SAVE_FOOTER}"),
            subtle.add_modifier(Modifier::ITALIC),
        )));
        let _ = width_usize;
        picker_frame(lines, width)
    }

    fn render_rule_detail(
        &self,
        width: u16,
        detail: &RuleDetailState,
        subtle: Style,
        selected: Style,
    ) -> ui::Rendered {
        let width_usize = usize::from(width.max(1));
        let mut lines = vec![
            Line::from(Span::styled(
                "Rule details".to_owned(),
                selected.add_modifier(Modifier::BOLD),
            )),
            Line::default(),
            Line::from(Span::styled(
                format!(
                    "  {}",
                    clip_row(&detail.rule, width_usize.saturating_sub(2))
                ),
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!("  {}", rule_description(&detail.rule)),
                subtle,
            )),
            Line::from(Span::styled(
                format!(
                    "  From {}",
                    permission_rule_source_display_string(detail.source)
                ),
                subtle,
            )),
            Line::default(),
        ];
        if detail.editable {
            lines.push(Line::from(Span::styled(
                format!("Delete {} tool?", behavior_label(detail.behavior)),
                Style::default().add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(
                "Are you sure you want to delete this permission rule?".to_owned(),
            ));
        } else if detail.source == PermissionRuleSource::PolicySettings {
            push_wrapped(&mut lines, MANAGED_RULE_NOTICE, width_usize, subtle);
            push_wrapped(&mut lines, MANAGED_RULE_CONTACT, width_usize, subtle);
        } else {
            push_wrapped(&mut lines, READ_ONLY_RULE_NOTICE, width_usize, subtle);
        }
        if detail.editable {
            lines.push(Line::default());
            push_choices(&mut lines, detail.choice, selected);
        }
        lines.push(Line::default());
        let footer = if detail.editable {
            RULE_DETAIL_FOOTER
        } else {
            PROTECTED_RULE_FOOTER
        };
        lines.push(Line::from(Span::styled(
            format!(" {footer}"),
            subtle.add_modifier(Modifier::ITALIC),
        )));
        picker_frame(lines, width)
    }

    fn render_workspace_input(
        &self,
        width: u16,
        input: &WorkspaceInputState,
        subtle: Style,
        highlight: Style,
        selected: Style,
    ) -> ui::Rendered {
        let width_usize = usize::from(width.max(1));
        // The typed path is one row and the tail is what the user is editing;
        // a longer path wrapped the frame and moved the prompt row down.
        let value = if input.input.is_empty() {
            ADD_DIRECTORY_PLACEHOLDER
        } else {
            &input.input
        };
        let mut lines = vec![
            Line::from(Span::styled("Add directory".to_owned(), highlight)),
            Line::default(),
            Line::from(ADD_DIRECTORY_PROMPT.to_owned()),
            Line::from(Span::styled(
                format!("  {}", tail_to_width(value, width_usize.saturating_sub(2))),
                selected,
            )),
        ];
        if let Some(error) = &input.error {
            push_wrapped(&mut lines, error, width_usize, subtle);
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!(" {ADD_DIRECTORY_FOOTER}"),
            subtle.add_modifier(Modifier::ITALIC),
        )));
        ui::dialog_frame_with_focus(lines, width, Some(3))
    }

    fn render_directory_removal(
        &self,
        width: u16,
        removal: &DirectoryRemovalState,
        subtle: Style,
        selected: Style,
    ) -> ui::Rendered {
        let width_usize = usize::from(width.max(1));
        let mut lines = vec![
            Line::from(Span::styled(
                REMOVE_DIRECTORY_TITLE.to_owned(),
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::default(),
            Line::from(Span::styled(
                format!(
                    "  {}",
                    clip_row(
                        &removal.path.display().to_string(),
                        width_usize.saturating_sub(2)
                    )
                ),
                Style::default().add_modifier(Modifier::BOLD),
            )),
        ];
        push_wrapped(
            &mut lines,
            REMOVE_DIRECTORY_DESCRIPTION,
            width_usize,
            subtle,
        );
        lines.push(Line::default());
        push_choices(&mut lines, removal.choice, selected);
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!(" {REMOVE_DIRECTORY_FOOTER}"),
            subtle.add_modifier(Modifier::ITALIC),
        )));
        picker_frame(lines, width)
    }

    fn header_line(&self, width: usize, highlight: Style, selected: Style) -> Line<'static> {
        let mut spans = vec![Span::styled(TITLE.to_owned(), highlight)];
        for tab in PermissionsTab::ALL {
            spans.push(Span::raw(" "));
            let style = if tab == self.tab {
                selected.add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
            };
            spans.push(Span::styled(format!(" {} ", tab.label()), style));
        }
        let full = Line::from(spans);
        if full.width() <= width {
            return full;
        }
        let label = self.tab.label();
        let active = selected.add_modifier(Modifier::BOLD | Modifier::REVERSED);
        let compact = Line::from(vec![
            Span::styled(TITLE.to_owned(), highlight),
            Span::styled(format!(" {label}"), active),
            Span::raw("  ←/→"),
        ]);
        if compact.width() <= width {
            compact
        } else if TITLE.len() + 1 + label.len() <= width {
            Line::from(vec![
                Span::styled(TITLE.to_owned(), highlight),
                Span::styled(format!(" {label}"), active),
            ])
        } else {
            Line::from(Span::styled(super::truncate_to_width(label, width), active))
        }
    }

    fn footer(&self) -> &'static str {
        match self.focus {
            PermissionsFocus::Header => HEADER_FOOTER,
            PermissionsFocus::Search => SEARCH_FOOTER,
            PermissionsFocus::RuleInput => "Enter add \u{b7} Esc cancel",
            PermissionsFocus::RuleSource => RULE_SAVE_FOOTER,
            PermissionsFocus::List
                if self.tab == PermissionsTab::RecentlyDenied && !self.denials.is_empty() =>
            {
                RECENT_FOOTER
            }
            PermissionsFocus::List => LIST_FOOTER,
        }
    }

    /// The footer's escape hatch survives a narrow pane: when the full hint
    /// does not fit, this keeps the focused pane's primary action and `Esc`
    /// instead of clipping the tail, which is where `Esc` lived.
    fn compact_footer(&self) -> &'static str {
        match self.focus {
            PermissionsFocus::Header => "\u{2190}/\u{2192} tabs \u{b7} Esc",
            PermissionsFocus::Search => "Type \u{b7} Enter \u{b7} Esc",
            PermissionsFocus::RuleInput => "Enter add \u{b7} Esc",
            PermissionsFocus::RuleSource => "Enter \u{b7} Esc",
            PermissionsFocus::List
                if self.tab == PermissionsTab::RecentlyDenied && !self.denials.is_empty() =>
            {
                "Enter \u{b7} r \u{b7} Esc"
            }
            PermissionsFocus::List => "\u{2191}\u{2193} \u{b7} Enter \u{b7} Esc",
        }
    }

    fn search_box_width(&self, _rows: &[Row], width: usize) -> usize {
        let description_width = self
            .tab
            .description()
            .map(display_width)
            .unwrap_or_default();
        description_width
            .max(display_width(SEARCH_PLACEHOLDER) + 2)
            .max(12)
            .min(width.max(1))
    }

    fn push_rows(
        &self,
        lines: &mut Vec<Line<'static>>,
        rows: &[Row],
        width: usize,
        selected: Style,
    ) {
        if rows.is_empty() {
            return;
        }
        let (start, end) = if self.focus == PermissionsFocus::List {
            let start = if self.selected >= VISIBLE_OPTIONS {
                self.selected + 1 - VISIBLE_OPTIONS
            } else {
                0
            };
            (start, (start + VISIBLE_OPTIONS).min(rows.len()))
        } else {
            (0, VISIBLE_OPTIONS.min(rows.len()))
        };
        let max_index_width = max_index_width(rows.len());
        for position in start..end {
            let focused = self.focus == PermissionsFocus::List && position == self.selected;
            let marker = if focused {
                POINTER
            } else if position + 1 == end && end < rows.len() {
                ARROW_DOWN
            } else if position == start && start > 0 {
                ARROW_UP
            } else {
                " "
            };
            let index = format!("{}.", position + 1);
            let padding = max_index_width + 2 - index.chars().count();
            let label = format!(
                "{marker} {index}{}{}",
                " ".repeat(padding),
                self.row_label(&rows[position])
            );
            let style = if focused { selected } else { Style::default() };
            lines.push(Line::from(Span::styled(
                truncate_to_width(&label, width),
                style,
            )));
        }
    }
}

fn read_rules() -> (Vec<PermissionEditorRule>, Option<String>) {
    let (mut rules, load_error) = match permission_editor_rules() {
        Ok(rules) => (rules, None),
        Err(error) => (Vec::new(), Some(format!("{error:#}"))),
    };
    for rule in crate::computer_use::setup_computer_use_mcp().allowed_tools {
        if rules.iter().any(|entry| entry.rule == rule) {
            continue;
        }
        rules.push(PermissionEditorRule {
            source: PermissionRuleSource::Session,
            behavior: PermissionRuleBehavior::Allow,
            rule,
        });
    }
    (rules, load_error)
}

fn behavior_label(behavior: PermissionRuleBehavior) -> &'static str {
    match behavior {
        PermissionRuleBehavior::Allow => "allowed",
        PermissionRuleBehavior::Deny => "denied",
        PermissionRuleBehavior::Ask => "ask",
    }
}

/// `PermissionRuleDescription.tsx`: a short explanation of what a rule covers.
fn rule_description(rule: &str) -> String {
    let (tool_name, content) = crate::config::split_permission_rule(rule);
    match content {
        Some(content) if tool_name == "Bash" => {
            if let Some(prefix) = content.strip_suffix(":*") {
                format!("Any Bash command starting with {prefix}")
            } else {
                format!("The Bash command {content}")
            }
        }
        Some(content) => format!("The {tool_name} tool with {content}"),
        None if tool_name == "Bash" => "Any Bash command".to_owned(),
        None => format!("Any use of the {tool_name} tool"),
    }
}

fn push_choices(lines: &mut Vec<Line<'static>>, choice: usize, selected: Style) {
    for (index, label) in ["Yes", "No"].iter().enumerate() {
        let marker = if index == choice { POINTER } else { " " };
        let style = if index == choice {
            selected
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(
            format!("  {marker} {label}"),
            style,
        )));
    }
}

fn starts_search(character: char) -> bool {
    character.is_ascii_graphic()
        && character != '/'
        && !matches!(character, 'j' | 'k' | 'm' | 'i' | 'r' | ' ')
}

/// doge's `Select` pads every index to the widest visible index, and the
/// reference frame always has `1.  ` (two spaces) because ten options are
/// visible. Reserving the ten-option width keeps the short-list layout identical
/// to the reference instead of collapsing to `1. `.
fn max_index_width(rows: usize) -> usize {
    rows.max(VISIBLE_OPTIONS).to_string().len()
}

fn search_box_lines(
    width: usize,
    query: &str,
    focused: bool,
    subtle: Style,
    selected: Style,
) -> Vec<Line<'static>> {
    if width < 5 {
        let text = if query.is_empty() {
            SEARCH_PLACEHOLDER
        } else {
            query
        };
        return vec![Line::from(Span::styled(
            truncate_to_width(text, width),
            if focused { selected } else { subtle },
        ))];
    }
    let text_area = width.saturating_sub(4);
    let text = if query.is_empty() {
        SEARCH_PLACEHOLDER.to_owned()
    } else {
        format!("\u{2315} {query}")
    };
    let text = truncate_to_width(&text, text_area);
    let padding = text_area.saturating_sub(display_width(&text));
    let style = if focused { selected } else { subtle };
    vec![
        Line::from(Span::styled(
            format!("\u{256d}{}\u{256e}", "\u{2500}".repeat(width - 2)),
            style,
        )),
        Line::from(Span::styled(
            format!("\u{2502} {text}{} \u{2502}", " ".repeat(padding)),
            style,
        )),
        Line::from(Span::styled(
            format!("\u{2570}{}\u{256f}", "\u{2500}".repeat(width - 2)),
            style,
        )),
    ]
}

fn push_wrapped(lines: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    if width == 0 {
        lines.push(Line::from(Span::styled(text.to_owned(), style)));
        return;
    }
    let mut current = String::new();
    for word in text.split(' ') {
        if current.is_empty() {
            current.push_str(word);
        } else if display_width(&current) + 1 + display_width(word) <= width {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(Line::from(Span::styled(
                std::mem::take(&mut current),
                style,
            )));
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        lines.push(Line::from(Span::styled(current, style)));
    }
}

fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

fn truncate_to_width(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_owned();
    }
    let mut out = String::new();
    for character in text.chars() {
        let mut candidate = out.clone();
        candidate.push(character);
        if display_width(&candidate) > width {
            break;
        }
        out.push(character);
    }
    out
}

/// One row of a value the dialog only *shows* (a rule, a directory): cut to
/// `width` cells with an ellipsis so the closing marker means "there is more"
/// rather than "the pane ends here". The dialog is fitted to a row budget, so a
/// value that wraps costs the list body a row.
fn clip_row(text: &str, width: usize) -> String {
    let text = text.replace(['\r', '\n'], " ");
    if display_width(&text) <= width {
        return text;
    }
    if width <= 1 {
        return "\u{2026}".to_owned();
    }
    format!("{}\u{2026}", truncate_to_width(&text, width - 1))
}

/// One row of a value the user is *editing*: keep the tail, like the transcript
/// find bar's query row, because the characters just typed are the ones that
/// have to stay visible — the dialog has no horizontal scroll.
fn tail_to_width(text: &str, width: usize) -> String {
    let text = text.replace(['\r', '\n'], " ");
    if display_width(&text) <= width {
        return text;
    }
    if width <= 1 {
        return "\u{2026}".to_owned();
    }
    let span = Span::raw(text);
    let glyphs: Vec<&str> = span
        .styled_graphemes(Style::default())
        .map(|glyph| glyph.symbol)
        .collect();
    let mut start = glyphs.len();
    let mut used = 0;
    while start > 0 {
        let following = display_width(glyphs[start - 1]);
        if used + following > width - 1 {
            break;
        }
        used += following;
        start -= 1;
    }
    let mut out = String::from("\u{2026}");
    for glyph in &glyphs[start..] {
        out.push_str(glyph);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(behavior: PermissionRuleBehavior, rule: &str) -> PermissionEditorRule {
        PermissionEditorRule {
            source: PermissionRuleSource::UserSettings,
            behavior,
            rule: rule.to_owned(),
        }
    }

    fn dialog_state(rules: Vec<PermissionEditorRule>) -> PermissionsDialogState {
        PermissionsDialogState::from_parts(Path::new("E:/proj"), rules, Vec::new())
    }

    fn lines(state: &PermissionsDialogState, width: u16) -> Vec<String> {
        ui::lines_at(
            &state.render(width, &Theme::default()).buffer,
            crate::tty::colour::LEVEL_NONE,
        )
    }

    fn joined(state: &PermissionsDialogState, width: u16) -> String {
        lines(state, width).join("\n")
    }

    #[test]
    fn empty_allow_tab_has_the_doge_scaffold_and_no_fabricated_rules() {
        let state = dialog_state(Vec::new());
        let text = joined(&state, 80);
        assert!(text.contains("Permissions:  Recently denied"));
        assert!(text.contains("Claude Code won't ask before using allowed tools."));
        assert!(text.contains(SEARCH_PLACEHOLDER));
        assert!(text.contains("1.  Add a new rule\u{2026}"), "{text}");
        assert!(
            !text.contains("2."),
            "no rule rows when the bucket is empty"
        );
        assert!(
            text.contains(HEADER_FOOTER),
            "header owns the footer at mount"
        );
    }

    #[test]
    fn narrow_headers_keep_the_active_tab_on_the_focused_row() {
        let mut state = dialog_state(Vec::new());
        for tab in PermissionsTab::ALL {
            state.select_tab(tab);
            for width in [20, 30, 48] {
                let frame = state.render(width, &Theme::default());
                let lines = ui::plain_rows(&frame.buffer);
                assert_eq!(frame.focus(), Some(0));
                assert!(lines[0].contains(tab.label()), "{width}: {lines:?}");
            }
        }
    }

    #[test]
    fn tabs_cycle_in_doge_order_in_both_directions() {
        let mut state = dialog_state(Vec::new());
        assert_eq!(state.active_tab(), PermissionsTab::Allow);

        for expected in [
            PermissionsTab::Ask,
            PermissionsTab::Deny,
            PermissionsTab::Workspace,
            PermissionsTab::RecentlyDenied,
            PermissionsTab::Allow,
        ] {
            assert_eq!(
                state.apply(OverlayKey::Right),
                PermissionsDialogOutcome::Redraw
            );
            assert_eq!(state.active_tab(), expected);
        }

        assert_eq!(
            state.apply(OverlayKey::Left),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.active_tab(), PermissionsTab::RecentlyDenied);

        state.select_tab(PermissionsTab::Allow);
        assert_eq!(
            state.apply(OverlayKey::Tab),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.active_tab(), PermissionsTab::Ask);
        assert_eq!(
            state.apply(OverlayKey::BackTab),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.active_tab(), PermissionsTab::Allow);
    }

    #[test]
    fn down_enters_the_list_and_up_returns_to_the_tabs() {
        let mut state = dialog_state(vec![
            rule(PermissionRuleBehavior::Allow, "Read"),
            rule(PermissionRuleBehavior::Allow, "Bash"),
        ]);
        assert_eq!(state.focus(), PermissionsFocus::Header);
        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.focus(), PermissionsFocus::List);
        assert_eq!(state.selected_index(), Some(0));
        assert!(joined(&state, 80).contains("\u{276f} 1.  Add a new rule\u{2026}"));

        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.selected_index(), Some(1));
        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.selected_index(), Some(2));
        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.selected_index(),
            Some(2),
            "Down clamps at the last row"
        );

        assert_eq!(
            state.apply(OverlayKey::Up),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.selected_index(), Some(1));
        assert_eq!(
            state.apply(OverlayKey::Up),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.selected_index(), Some(0));
        assert_eq!(
            state.apply(OverlayKey::Up),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.focus(), PermissionsFocus::Header);
    }

    #[test]
    fn rule_rows_sort_case_insensitively_and_show_the_more_arrow() {
        let mut rules = Vec::new();
        for index in 0..12 {
            rules.push(rule(
                PermissionRuleBehavior::Allow,
                &format!("Tool{index:02}"),
            ));
        }
        let mut state = dialog_state(rules);
        let text = joined(&state, 80);
        assert!(text.contains("Tool00"), "{text}");
        assert!(
            text.contains("\u{2193} 10."),
            "the last visible row marks more below: {text}"
        );
        assert!(!text.contains("Tool10"), "only the first ten options fit");

        state.select_tab(PermissionsTab::Deny);
        assert!(joined(&state, 80).contains("1.  Add a new rule\u{2026}"));
    }

    #[test]
    fn add_rule_row_opens_an_input_and_emits_a_save_request() {
        // `from_rules` reads settings under `project`; hold the process cwd
        // lock so a parallel `set_current_dir` cannot move relative resolution.
        let _process = crate::test_support::CwdGuard::hold();
        let project = crate::test_support::tempdir();
        let mut state = PermissionsDialogState::from_rules(project.path(), Vec::new());
        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::AddRuleRequested(PermissionsTab::Allow)
        );
        for character in "Bash(echo hi)".chars() {
            state.apply(OverlayKey::Char(character));
        }
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::Redraw
        );
        let text = joined(&state, 80);
        assert!(text.contains(RULE_SAVE_PROMPT), "{text}");
        assert!(text.contains("Project settings (local)"), "{text}");
        assert!(text.contains("User settings"), "{text}");
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::SaveRule {
                tab: PermissionsTab::Allow,
                rule: "Bash(echo hi)".to_owned(),
                source: PermissionRuleSource::LocalSettings,
            }
        );
    }

    #[test]
    fn rule_save_destination_can_be_changed_to_project_settings() {
        let _process = crate::test_support::CwdGuard::hold();
        let project = crate::test_support::tempdir();
        let mut state = PermissionsDialogState::from_rules(project.path(), Vec::new());
        state.apply(OverlayKey::Down);
        state.apply(OverlayKey::Submit);
        for character in "Bash(make test)".chars() {
            state.apply(OverlayKey::Char(character));
        }
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::SaveRule {
                tab: PermissionsTab::Allow,
                rule: "Bash(make test)".to_owned(),
                source: PermissionRuleSource::ProjectSettings,
            }
        );
    }

    #[test]
    fn search_filters_rules_and_add_row_disappears() {
        let mut state = dialog_state(vec![
            rule(PermissionRuleBehavior::Allow, "Bash"),
            rule(PermissionRuleBehavior::Allow, "Read"),
        ]);
        assert_eq!(
            state.apply(OverlayKey::Search),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.focus(), PermissionsFocus::Search);
        for character in ['r', 'e', 'a'] {
            assert_eq!(
                state.apply(OverlayKey::Char(character)),
                PermissionsDialogOutcome::Redraw
            );
        }
        assert_eq!(state.query(), "rea");
        let text = joined(&state, 120);
        assert!(text.contains("1.  Read"), "{text}");
        assert!(!text.contains(ADD_RULE_LABEL), "search hides the add row");
        assert!(!text.contains("Bash"), "the non-matching rule is filtered");
        assert!(text.contains(SEARCH_FOOTER));

        assert_eq!(
            state.apply(OverlayKey::Cancel),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.focus(), PermissionsFocus::Header);
        assert_eq!(state.query(), "");
    }

    #[test]
    fn recently_denied_and_workspace_render_real_empty_states() {
        let mut state = dialog_state(Vec::new());
        state.select_tab(PermissionsTab::RecentlyDenied);
        let recent = joined(&state, 80);
        assert!(recent.contains(EMPTY_RECENT_DENIALS), "{recent}");
        assert!(!recent.contains(ADD_RULE_LABEL));

        state.select_tab(PermissionsTab::Workspace);
        let workspace = joined(&state, 80);
        assert!(workspace.contains("E:/proj"), "{workspace}");
        assert!(workspace.contains(ORIGINAL_WORKING_DIRECTORY));
        assert!(workspace.contains("1.  Add directory\u{2026}"));
        assert!(
            !workspace.contains(ADD_RULE_LABEL),
            "workspace lists directories, not rules"
        );
    }

    #[test]
    fn esc_clears_search_first_and_then_closes() {
        let mut state = dialog_state(vec![rule(PermissionRuleBehavior::Allow, "Bash")]);
        assert_eq!(
            state.apply(OverlayKey::Cancel),
            PermissionsDialogOutcome::Close(DISMISS_MESSAGE.to_owned())
        );

        assert_eq!(
            state.apply(OverlayKey::Search),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.apply(OverlayKey::Char('b')),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.query(), "b");
        assert_eq!(
            state.apply(OverlayKey::Cancel),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(state.query(), "");
        assert_eq!(state.focus(), PermissionsFocus::Header);
        assert_eq!(
            state.apply(OverlayKey::Cancel),
            PermissionsDialogOutcome::Close(DISMISS_MESSAGE.to_owned())
        );
    }

    #[test]
    fn rule_detail_confirmation_deletes_only_on_yes_and_esc_returns() {
        let mut state = dialog_state(vec![rule(PermissionRuleBehavior::Allow, "Bash")]);
        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::SelectRule {
                tab: PermissionsTab::Allow,
                rule: "Bash".to_owned(),
                source: PermissionRuleSource::UserSettings,
            }
        );
        let detail = joined(&state, 80);
        assert!(detail.contains("Rule details"), "{detail}");
        assert!(detail.contains("Delete allowed tool?"), "{detail}");
        assert!(
            detail.contains("Are you sure you want to delete this permission rule?"),
            "{detail}"
        );
        assert!(detail.contains("From user settings"), "{detail}");
        assert!(detail.contains("\u{276f} Yes"), "{detail}");
        assert!(detail.contains("No"), "{detail}");

        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::Redraw,
            "choosing No returns to the list without deleting"
        );
        assert!(joined(&state, 80).contains("Permissions:"));

        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::SelectRule {
                tab: PermissionsTab::Allow,
                rule: "Bash".to_owned(),
                source: PermissionRuleSource::UserSettings,
            }
        );
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::DeleteRule {
                tab: PermissionsTab::Allow,
                behavior: PermissionRuleBehavior::Allow,
                rule: "Bash".to_owned(),
                source: PermissionRuleSource::UserSettings,
            }
        );
        assert!(!joined(&state, 80).contains("Rule details"));

        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::SelectRule {
                tab: PermissionsTab::Allow,
                rule: "Bash".to_owned(),
                source: PermissionRuleSource::UserSettings,
            }
        );
        assert_eq!(
            state.apply(OverlayKey::Cancel),
            PermissionsDialogOutcome::Redraw
        );
        assert!(joined(&state, 80).contains("Permissions:"));
    }

    #[test]
    fn managed_rule_details_are_read_only_and_escape_returns() {
        let mut state = dialog_state(vec![PermissionEditorRule {
            source: PermissionRuleSource::PolicySettings,
            behavior: PermissionRuleBehavior::Allow,
            rule: "Bash".to_owned(),
        }]);
        state.apply(OverlayKey::Down);
        state.apply(OverlayKey::Down);
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::SelectRule {
                tab: PermissionsTab::Allow,
                rule: "Bash".to_owned(),
                source: PermissionRuleSource::PolicySettings,
            }
        );
        let detail = joined(&state, 80);
        assert!(detail.contains(MANAGED_RULE_NOTICE), "{detail}");
        assert!(detail.contains(MANAGED_RULE_CONTACT), "{detail}");
        assert!(detail.contains("enterprise managed settings"), "{detail}");
        assert!(!detail.contains("Delete allowed tool?"), "{detail}");
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::Ignore
        );
        assert_eq!(
            state.apply(OverlayKey::Cancel),
            PermissionsDialogOutcome::Redraw
        );
        assert!(joined(&state, 80).contains("Permissions:"));
    }

    #[test]
    fn workspace_directory_input_validates_persists_and_escapes() {
        let _process = crate::test_support::CwdGuard::hold();
        let project = crate::test_support::tempdir();
        let extra = crate::test_support::tempdir();
        let mut state = PermissionsDialogState::from_rules(project.path(), Vec::new());
        state.select_tab(PermissionsTab::Workspace);
        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::AddWorkspaceDirectoryRequested
        );
        let form = joined(&state, 80);
        assert!(form.contains(ADD_DIRECTORY_PROMPT), "{form}");
        assert!(form.contains(ADD_DIRECTORY_PLACEHOLDER), "{form}");

        for character in "missing-directory".chars() {
            state.apply(OverlayKey::Char(character));
        }
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::Redraw
        );
        assert!(joined(&state, 80).contains("was not found."));

        assert_eq!(
            state.apply(OverlayKey::Cancel),
            PermissionsDialogOutcome::Redraw
        );
        assert!(joined(&state, 80).contains("Add directory"));

        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::AddWorkspaceDirectoryRequested
        );
        for character in extra.path().to_string_lossy().chars() {
            state.apply(OverlayKey::Char(character));
        }
        let expected = extra.path().canonicalize().unwrap();
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::SaveWorkspaceDirectory(expected)
        );
    }

    #[test]
    fn workspace_directory_removal_confirms_then_deletes_and_escapes() {
        let _process = crate::test_support::CwdGuard::hold();
        let project = crate::test_support::tempdir();
        let extra = crate::test_support::tempdir();
        let mut state = PermissionsDialogState::from_rules(project.path(), Vec::new());
        state.workspace_dirs = vec![extra.path().to_path_buf()];
        state.select_tab(PermissionsTab::Workspace);
        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::RemoveWorkspaceDirectoryRequested(extra.path().to_path_buf())
        );
        let confirm = joined(&state, 100);
        assert!(confirm.contains(REMOVE_DIRECTORY_TITLE), "{confirm}");
        assert!(confirm.contains(REMOVE_DIRECTORY_DESCRIPTION), "{confirm}");
        assert!(confirm.contains("\u{276f} Yes"), "{confirm}");

        assert_eq!(
            state.apply(OverlayKey::Down),
            PermissionsDialogOutcome::Redraw
        );
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::Redraw
        );
        assert!(joined(&state, 100).contains("Permissions:"));
        assert_eq!(state.workspace_dirs, vec![extra.path().to_path_buf()]);

        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::RemoveWorkspaceDirectoryRequested(extra.path().to_path_buf())
        );
        assert_eq!(
            state.apply(OverlayKey::Cancel),
            PermissionsDialogOutcome::Redraw,
            "Esc returns to the workspace list"
        );
        assert!(joined(&state, 100).contains("Add directory"));

        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::RemoveWorkspaceDirectoryRequested(extra.path().to_path_buf())
        );
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::DeleteWorkspaceDirectory(extra.path().to_path_buf())
        );
    }

    #[test]
    fn recent_denials_expose_approval_and_retry_state() {
        let denial = AutoModeDenial {
            tool_name: "Bash".to_owned(),
            display: "rm -rf build".to_owned(),
            reason: "destructive".to_owned(),
            timestamp: 1,
        };
        let mut state = dialog_state(Vec::new()).with_denials(vec![denial]);
        assert_eq!(state.active_tab(), PermissionsTab::RecentlyDenied);
        assert!(joined(&state, 80).contains("\u{2717} rm -rf build"));
        assert_eq!(
            state.apply(OverlayKey::Submit),
            PermissionsDialogOutcome::ToggleDenial {
                index: 0,
                approved: true,
                display: "rm -rf build".to_owned(),
            }
        );
        assert!(joined(&state, 80).contains("\u{2713} rm -rf build"));
        assert_eq!(
            state.apply(OverlayKey::Char('r')),
            PermissionsDialogOutcome::RetryDenial {
                index: 0,
                retry: true,
                display: "rm -rf build".to_owned(),
            }
        );
        assert!(joined(&state, 80).contains("rm -rf build (retry)"));
        assert_eq!(
            state.apply(OverlayKey::Char('r')),
            PermissionsDialogOutcome::RetryDenial {
                index: 0,
                retry: false,
                display: "rm -rf build".to_owned(),
            }
        );
        assert!(!joined(&state, 80).contains("(retry)"));
    }

    #[test]
    fn a_value_wider_than_the_pane_stays_one_row_and_typing_keeps_its_tail() {
        // `dialog_frame` wraps anything wider than the pane, so before the clip a
        // long rule or path split across rows: the list body lost a row and the
        // continuation carried no marker saying the value was cut.
        let wide = format!("Bash(npm run {})", "build ".repeat(20));
        let mut state = dialog_state(Vec::new());
        state.pending_rule = Some(wide.clone());
        for width in [24u16, 32, 48] {
            let rows = ui::plain_rows(&state.render(width, &Theme::default()).buffer);
            let row = rows
                .iter()
                .find(|row| row.contains("Bash(npm run"))
                .expect("the pending rule is painted");
            assert!(row.trim_end().ends_with('\u{2026}'), "{width}: {row:?}");
            assert!(
                Span::raw(row.as_str()).width() <= usize::from(width),
                "{width}: {row:?}"
            );
            assert_eq!(
                rows.iter().filter(|row| row.contains("build")).count(),
                1,
                "the rule wrapped onto another row at {width}: {rows:?}"
            );
        }
        // The editor row shows the tail: the characters just typed are the ones
        // that must stay visible, exactly like the transcript find bar's query.
        let mut state = dialog_state(Vec::new());
        state.tab = PermissionsTab::Allow;
        state.rule_input = Some(format!("{wide}{}", "尾".repeat(8)));
        let rows = ui::plain_rows(&state.render(30, &Theme::default()).buffer);
        let row = rows
            .iter()
            .find(|row| row.contains("New allow rule:"))
            .expect("the input row is painted");
        assert!(row.contains('\u{2026}'), "{row:?}");
        assert!(row.trim_end().ends_with('尾'), "{row:?}");
        assert!(Span::raw(row.as_str()).width() <= 30, "{row:?}");
        assert_eq!(
            rows.iter().filter(|row| row.contains('尾')).count(),
            1,
            "the typed value wrapped: {rows:?}"
        );
    }

    #[test]
    fn width_sweep_keeps_every_row_and_the_footer_inside_the_pane() {
        let rule = PermissionEditorRule {
            source: PermissionRuleSource::ProjectSettings,
            behavior: PermissionRuleBehavior::Allow,
            rule: format!("mcp__{}__tool-name-with-a-long-suffix", "服务器".repeat(12)),
        };
        let state = dialog_state(vec![rule]);
        for width in [24u16, 40, 60, 80, 120] {
            let rows = ui::plain_rows(&state.render(width, &Theme::default()).buffer);
            assert!(
                rows.iter()
                    .all(|row| Span::raw(row.as_str()).width() <= usize::from(width)),
                "{width}: {rows:?}"
            );
            let footer_rows = rows.iter().filter(|row| row.contains("Esc")).count();
            assert_eq!(
                footer_rows, 1,
                "{width}: footer wrapped or lost Esc: {rows:?}"
            );
        }
    }
}
