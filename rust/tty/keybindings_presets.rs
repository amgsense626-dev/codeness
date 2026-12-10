//! Preset keybinding schemes (Vim, Emacs, VS Code styles) for rapid onboarding.
//!
//! Each preset is a full keybindings.json structure that users can apply with
//! a single command, then customize further. Presets modify only the most
//! common actions while preserving system bindings (ctrl+c/ctrl+d).

use crate::tty::keybindings::{Binding, parse_chord};

/// Available preset schemes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PresetScheme {
    Default,
    Vim,
    Emacs,
    VsCode,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PresetScheme {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn all() -> &'static [PresetScheme] {
        &[
            PresetScheme::Default,
            PresetScheme::Vim,
            PresetScheme::Emacs,
            PresetScheme::VsCode,
        ]
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Vim => "Vim",
            Self::Emacs => "Emacs",
            Self::VsCode => "VS Code",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Default => "Claude's default keybindings",
            Self::Vim => "Vim-style navigation (hjkl, visual mode keys)",
            Self::Emacs => "Emacs-style bindings (ctrl+p/n, meta+f/b)",
            Self::VsCode => "VS Code familiar shortcuts",
        }
    }

    /// Parse a preset name from user input.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_lowercase().as_str() {
            "default" => Some(Self::Default),
            "vim" => Some(Self::Vim),
            "emacs" => Some(Self::Emacs),
            "vscode" | "vs-code" | "code" => Some(Self::VsCode),
            _ => None,
        }
    }

    /// Generate the full bindings for this preset.
    pub fn bindings(&self) -> Vec<Binding> {
        match self {
            Self::Default => crate::tty::keybindings::default_bindings(),
            Self::Vim => vim_bindings(),
            Self::Emacs => emacs_bindings(),
            Self::VsCode => vscode_bindings(),
        }
    }

    /// Generate a keybindings.json template for this preset.
    pub fn to_json(&self) -> String {
        let bindings = self.bindings();
        generate_preset_json(self.name(), bindings)
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn binding(context: &str, keys: &str, action: &str) -> Binding {
    Binding {
        chord: parse_chord(keys),
        action: Some(action.to_owned()),
        context: Some(context.to_owned()),
    }
}

/// Vim-style bindings: hjkl navigation, visual mode patterns.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn vim_bindings() -> Vec<Binding> {
    let mut out = Vec::new();
    macro_rules! bind {
        ($context:expr, $keys:expr, $action:expr) => {
            out.push(binding($context, $keys, $action))
        };
    }

    // Global - keep system bindings
    bind!("Global", "ctrl+c", "app:interrupt");
    bind!("Global", "ctrl+d", "app:exit");
    bind!("Global", "ctrl+l", "app:redraw");
    bind!("Global", "ctrl+t", "app:toggleTodos");
    bind!("Global", "ctrl+o", "app:toggleTranscript");
    bind!("Global", "ctrl+shift+o", "app:toggleTeammatePreview");
    bind!("Global", "ctrl+r", "history:search");

    // Chat - Vim-style command mode feel
    bind!("Chat", "escape", "chat:cancel");
    bind!("Chat", "ctrl+x ctrl+k", "chat:killAgents");
    bind!("Chat", "shift+tab", "chat:cycleMode");
    bind!("Chat", "ctrl+p", "chat:modelPicker");
    bind!("Chat", "ctrl+f", "chat:fastMode");
    bind!("Chat", "enter", "chat:submit");
    bind!("Chat", "k", "history:previous"); // Vim: k = up
    bind!("Chat", "j", "history:next"); // Vim: j = down
    bind!("Chat", "u", "chat:undo"); // Vim: u = undo
    bind!("Chat", "ctrl+e", "chat:externalEditor");
    bind!("Chat", "ctrl+s", "chat:stash");
    bind!("Chat", "alt+v", "chat:imagePaste");

    // Autocomplete - Vim-style accept/navigate
    bind!("Autocomplete", "tab", "autocomplete:accept");
    bind!("Autocomplete", "ctrl+c", "autocomplete:dismiss");
    bind!("Autocomplete", "escape", "autocomplete:dismiss");
    bind!("Autocomplete", "k", "autocomplete:previous");
    bind!("Autocomplete", "j", "autocomplete:next");

    // Settings - Vim navigation
    bind!("Settings", "escape", "confirm:no");
    bind!("Settings", "k", "select:previous");
    bind!("Settings", "j", "select:next");
    bind!("Settings", "ctrl+u", "select:previous");
    bind!("Settings", "ctrl+d", "select:next");
    bind!("Settings", "space", "select:accept");
    bind!("Settings", "enter", "settings:close");
    bind!("Settings", "/", "settings:search"); // Vim: / = search
    bind!("Settings", "r", "settings:retry");

    // Confirmation - Vim-style y/n
    bind!("Confirmation", "y", "confirm:yes");
    bind!("Confirmation", "n", "confirm:no");
    bind!("Confirmation", "enter", "confirm:yes");
    bind!("Confirmation", "escape", "confirm:no");
    bind!("Confirmation", "k", "confirm:previous");
    bind!("Confirmation", "j", "confirm:next");
    bind!("Confirmation", "tab", "confirm:nextField");
    bind!("Confirmation", "space", "confirm:toggle");
    bind!("Confirmation", "shift+tab", "confirm:cycleMode");
    bind!("Confirmation", "ctrl+e", "confirm:toggleExplanation");

    // Tabs
    bind!("Tabs", "tab", "tabs:next");
    bind!("Tabs", "shift+tab", "tabs:previous");
    bind!("Tabs", "l", "tabs:next"); // Vim: l = right
    bind!("Tabs", "h", "tabs:previous"); // Vim: h = left

    // Transcript - Vim-style quit
    bind!("Transcript", "/", "transcript:find");
    bind!("Transcript", "n", "transcript:findNext");
    bind!("Transcript", "shift+n", "transcript:findPrevious");
    bind!("Transcript", "ctrl+e", "transcript:toggleShowAll");
    bind!("Transcript", "ctrl+c", "transcript:exit");
    bind!("Transcript", "escape", "transcript:exit");
    bind!("Transcript", "q", "transcript:exit"); // Vim: q = quit

    // HistorySearch
    bind!("HistorySearch", "ctrl+r", "historySearch:next");
    bind!("HistorySearch", "escape", "historySearch:accept");
    bind!("HistorySearch", "tab", "historySearch:accept");
    bind!("HistorySearch", "ctrl+c", "historySearch:cancel");
    bind!("HistorySearch", "enter", "historySearch:execute");

    // Task
    bind!("Task", "ctrl+z", "task:background"); // Vim: ctrl+z = background

    // ThemePicker
    bind!("ThemePicker", "ctrl+t", "theme:toggleSyntaxHighlighting");

    // Scroll - Vim-style
    bind!("Scroll", "ctrl+u", "scroll:pageUp"); // Vim: ctrl+u = half page up
    bind!("Scroll", "ctrl+d", "scroll:pageDown"); // Vim: ctrl+d = half page down
    bind!("Scroll", "wheelup", "scroll:lineUp");
    bind!("Scroll", "wheeldown", "scroll:lineDown");
    bind!("Scroll", "g g", "scroll:top"); // Vim: gg = top
    bind!("Scroll", "shift+g", "scroll:bottom"); // Vim: G = bottom
    bind!("Scroll", "y", "selection:copy"); // Vim: y = yank

    // Help
    bind!("Help", "escape", "help:dismiss");
    bind!("Help", "q", "help:dismiss");

    // Attachments - Vim hjkl
    bind!("Attachments", "l", "attachments:next");
    bind!("Attachments", "h", "attachments:previous");
    bind!("Attachments", "x", "attachments:remove");
    bind!("Attachments", "j", "attachments:exit");
    bind!("Attachments", "escape", "attachments:exit");

    // Footer - Vim navigation
    bind!("Footer", "k", "footer:up");
    bind!("Footer", "ctrl+p", "footer:up");
    bind!("Footer", "j", "footer:down");
    bind!("Footer", "ctrl+n", "footer:down");
    bind!("Footer", "l", "footer:next");
    bind!("Footer", "h", "footer:previous");
    bind!("Footer", "enter", "footer:openSelected");
    bind!("Footer", "escape", "footer:clearSelection");

    // MessageSelector - Vim navigation
    bind!("MessageSelector", "k", "messageSelector:up");
    bind!("MessageSelector", "j", "messageSelector:down");
    bind!("MessageSelector", "ctrl+u", "messageSelector:up");
    bind!("MessageSelector", "ctrl+d", "messageSelector:down");
    bind!("MessageSelector", "g g", "messageSelector:top");
    bind!("MessageSelector", "shift+g", "messageSelector:bottom");
    bind!("MessageSelector", "enter", "messageSelector:select");

    // DiffDialog - Vim navigation
    bind!("DiffDialog", "escape", "diff:dismiss");
    bind!("DiffDialog", "h", "diff:previousSource");
    bind!("DiffDialog", "l", "diff:nextSource");
    bind!("DiffDialog", "k", "diff:previousFile");
    bind!("DiffDialog", "j", "diff:nextFile");
    bind!("DiffDialog", "enter", "diff:viewDetails");

    // ModelPicker
    bind!("ModelPicker", "h", "modelPicker:decreaseEffort");
    bind!("ModelPicker", "l", "modelPicker:increaseEffort");

    // Select - Vim navigation
    bind!("Select", "k", "select:previous");
    bind!("Select", "j", "select:next");
    bind!("Select", "ctrl+u", "select:previous");
    bind!("Select", "ctrl+d", "select:next");
    bind!("Select", "enter", "select:accept");
    bind!("Select", "escape", "select:cancel");

    // Plugin
    bind!("Plugin", "space", "plugin:toggle");
    bind!("Plugin", "i", "plugin:install");

    out
}

/// Emacs-style bindings: ctrl+p/n navigation, meta key usage.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn emacs_bindings() -> Vec<Binding> {
    let mut out = Vec::new();
    macro_rules! bind {
        ($context:expr, $keys:expr, $action:expr) => {
            out.push(binding($context, $keys, $action))
        };
    }

    // Global - keep system bindings
    bind!("Global", "ctrl+c", "app:interrupt");
    bind!("Global", "ctrl+d", "app:exit");
    bind!("Global", "ctrl+l", "app:redraw");
    bind!("Global", "meta+t", "app:toggleTodos");
    bind!("Global", "ctrl+x o", "app:toggleTranscript");
    bind!("Global", "ctrl+x shift+o", "app:toggleTeammatePreview");
    bind!("Global", "ctrl+r", "history:search");

    // Chat - Emacs-style
    bind!("Chat", "ctrl+g", "chat:cancel"); // Emacs: ctrl+g = cancel
    bind!("Chat", "ctrl+x ctrl+k", "chat:killAgents");
    bind!("Chat", "shift+tab", "chat:cycleMode");
    bind!("Chat", "meta+p", "chat:modelPicker");
    bind!("Chat", "meta+f", "chat:fastMode");
    bind!("Chat", "meta+t", "chat:thinkingToggle");
    bind!("Chat", "enter", "chat:submit");
    bind!("Chat", "ctrl+p", "history:previous"); // Emacs: ctrl+p = previous
    bind!("Chat", "ctrl+n", "history:next"); // Emacs: ctrl+n = next
    bind!("Chat", "ctrl+_", "chat:undo");
    bind!("Chat", "ctrl+x ctrl+e", "chat:externalEditor"); // Emacs: ctrl+x ctrl+e = edit
    bind!("Chat", "ctrl+x ctrl+s", "chat:stash");
    bind!("Chat", "alt+v", "chat:imagePaste");

    // Autocomplete - Emacs navigation
    bind!("Autocomplete", "tab", "autocomplete:accept");
    bind!("Autocomplete", "ctrl+g", "autocomplete:dismiss");
    bind!("Autocomplete", "ctrl+p", "autocomplete:previous");
    bind!("Autocomplete", "ctrl+n", "autocomplete:next");

    // Settings
    bind!("Settings", "ctrl+g", "confirm:no");
    bind!("Settings", "ctrl+p", "select:previous");
    bind!("Settings", "ctrl+n", "select:next");
    bind!("Settings", "meta+v", "select:previous");
    bind!("Settings", "ctrl+v", "select:next");
    bind!("Settings", "space", "select:accept");
    bind!("Settings", "enter", "settings:close");
    bind!("Settings", "ctrl+s", "settings:search"); // Emacs: ctrl+s = search
    bind!("Settings", "r", "settings:retry");

    // Confirmation - Emacs y/n
    bind!("Confirmation", "y", "confirm:yes");
    bind!("Confirmation", "n", "confirm:no");
    bind!("Confirmation", "enter", "confirm:yes");
    bind!("Confirmation", "ctrl+g", "confirm:no");
    bind!("Confirmation", "ctrl+p", "confirm:previous");
    bind!("Confirmation", "ctrl+n", "confirm:next");
    bind!("Confirmation", "tab", "confirm:nextField");
    bind!("Confirmation", "space", "confirm:toggle");
    bind!("Confirmation", "shift+tab", "confirm:cycleMode");
    bind!("Confirmation", "ctrl+e", "confirm:toggleExplanation");

    // Tabs
    bind!("Tabs", "tab", "tabs:next");
    bind!("Tabs", "shift+tab", "tabs:previous");
    bind!("Tabs", "meta+right", "tabs:next");
    bind!("Tabs", "meta+left", "tabs:previous");

    // Transcript
    bind!("Transcript", "/", "transcript:find");
    bind!("Transcript", "n", "transcript:findNext");
    bind!("Transcript", "shift+n", "transcript:findPrevious");
    bind!("Transcript", "ctrl+e", "transcript:toggleShowAll");
    bind!("Transcript", "ctrl+c", "transcript:exit");
    bind!("Transcript", "ctrl+g", "transcript:exit");
    bind!("Transcript", "q", "transcript:exit");

    // HistorySearch
    bind!("HistorySearch", "ctrl+r", "historySearch:next");
    bind!("HistorySearch", "ctrl+g", "historySearch:cancel");
    bind!("HistorySearch", "tab", "historySearch:accept");
    bind!("HistorySearch", "enter", "historySearch:execute");

    // Task
    bind!("Task", "ctrl+z", "task:background");

    // ThemePicker
    bind!("ThemePicker", "ctrl+t", "theme:toggleSyntaxHighlighting");

    // Scroll - Emacs-style
    bind!("Scroll", "meta+v", "scroll:pageUp"); // Emacs: meta+v = page up
    bind!("Scroll", "ctrl+v", "scroll:pageDown"); // Emacs: ctrl+v = page down
    bind!("Scroll", "wheelup", "scroll:lineUp");
    bind!("Scroll", "wheeldown", "scroll:lineDown");
    bind!("Scroll", "meta+<", "scroll:top"); // Emacs: meta+< = beginning
    bind!("Scroll", "meta+>", "scroll:bottom"); // Emacs: meta+> = end
    bind!("Scroll", "meta+w", "selection:copy"); // Emacs: meta+w = copy

    // Help
    bind!("Help", "ctrl+g", "help:dismiss");
    bind!("Help", "q", "help:dismiss");

    // Attachments
    bind!("Attachments", "meta+right", "attachments:next");
    bind!("Attachments", "meta+left", "attachments:previous");
    bind!("Attachments", "ctrl+d", "attachments:remove");
    bind!("Attachments", "ctrl+n", "attachments:exit");
    bind!("Attachments", "ctrl+g", "attachments:exit");

    // Footer - Emacs navigation
    bind!("Footer", "ctrl+p", "footer:up");
    bind!("Footer", "ctrl+n", "footer:down");
    bind!("Footer", "meta+right", "footer:next");
    bind!("Footer", "meta+left", "footer:previous");
    bind!("Footer", "enter", "footer:openSelected");
    bind!("Footer", "ctrl+g", "footer:clearSelection");

    // MessageSelector - Emacs navigation
    bind!("MessageSelector", "ctrl+p", "messageSelector:up");
    bind!("MessageSelector", "ctrl+n", "messageSelector:down");
    bind!("MessageSelector", "meta+<", "messageSelector:top");
    bind!("MessageSelector", "meta+>", "messageSelector:bottom");
    bind!("MessageSelector", "enter", "messageSelector:select");

    // DiffDialog
    bind!("DiffDialog", "ctrl+g", "diff:dismiss");
    bind!("DiffDialog", "meta+left", "diff:previousSource");
    bind!("DiffDialog", "meta+right", "diff:nextSource");
    bind!("DiffDialog", "ctrl+p", "diff:previousFile");
    bind!("DiffDialog", "ctrl+n", "diff:nextFile");
    bind!("DiffDialog", "enter", "diff:viewDetails");

    // ModelPicker
    bind!("ModelPicker", "meta+left", "modelPicker:decreaseEffort");
    bind!("ModelPicker", "meta+right", "modelPicker:increaseEffort");

    // Select - Emacs navigation
    bind!("Select", "ctrl+p", "select:previous");
    bind!("Select", "ctrl+n", "select:next");
    bind!("Select", "enter", "select:accept");
    bind!("Select", "ctrl+g", "select:cancel");

    // Plugin
    bind!("Plugin", "space", "plugin:toggle");
    bind!("Plugin", "i", "plugin:install");

    out
}

/// VS Code-style bindings: familiar ctrl+key patterns.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn vscode_bindings() -> Vec<Binding> {
    let mut out = Vec::new();
    macro_rules! bind {
        ($context:expr, $keys:expr, $action:expr) => {
            out.push(binding($context, $keys, $action))
        };
    }

    // Global - VS Code-like
    bind!("Global", "ctrl+c", "app:interrupt");
    bind!("Global", "ctrl+d", "app:exit");
    bind!("Global", "ctrl+l", "app:redraw");
    bind!("Global", "ctrl+shift+t", "app:toggleTodos");
    bind!("Global", "ctrl+shift+o", "app:toggleTranscript");
    bind!("Global", "ctrl+shift+p", "app:toggleTeammatePreview");
    bind!("Global", "ctrl+r", "history:search");

    // Chat - VS Code-like
    bind!("Chat", "escape", "chat:cancel");
    bind!("Chat", "ctrl+shift+k", "chat:killAgents");
    bind!("Chat", "shift+tab", "chat:cycleMode");
    bind!("Chat", "ctrl+shift+m", "chat:modelPicker");
    bind!("Chat", "ctrl+shift+f", "chat:fastMode");
    bind!("Chat", "ctrl+shift+t", "chat:thinkingToggle");
    bind!("Chat", "ctrl+enter", "chat:submit"); // VS Code: ctrl+enter = submit
    bind!("Chat", "up", "history:previous");
    bind!("Chat", "down", "history:next");
    bind!("Chat", "ctrl+z", "chat:undo");
    bind!("Chat", "ctrl+shift+e", "chat:externalEditor");
    bind!("Chat", "ctrl+s", "chat:stash");
    bind!("Chat", "ctrl+v", "chat:imagePaste");

    // Autocomplete - VS Code-like
    bind!("Autocomplete", "tab", "autocomplete:accept");
    bind!("Autocomplete", "escape", "autocomplete:dismiss");
    bind!("Autocomplete", "up", "autocomplete:previous");
    bind!("Autocomplete", "down", "autocomplete:next");

    // Settings
    bind!("Settings", "escape", "confirm:no");
    bind!("Settings", "up", "select:previous");
    bind!("Settings", "down", "select:next");
    bind!("Settings", "ctrl+up", "select:previous");
    bind!("Settings", "ctrl+down", "select:next");
    bind!("Settings", "space", "select:accept");
    bind!("Settings", "enter", "settings:close");
    bind!("Settings", "ctrl+f", "settings:search");
    bind!("Settings", "ctrl+r", "settings:retry");

    // Confirmation
    bind!("Confirmation", "y", "confirm:yes");
    bind!("Confirmation", "n", "confirm:no");
    bind!("Confirmation", "enter", "confirm:yes");
    bind!("Confirmation", "escape", "confirm:no");
    bind!("Confirmation", "up", "confirm:previous");
    bind!("Confirmation", "down", "confirm:next");
    bind!("Confirmation", "tab", "confirm:nextField");
    bind!("Confirmation", "space", "confirm:toggle");
    bind!("Confirmation", "shift+tab", "confirm:cycleMode");
    bind!("Confirmation", "ctrl+e", "confirm:toggleExplanation");

    // Tabs - VS Code-like tab switching
    bind!("Tabs", "ctrl+tab", "tabs:next");
    bind!("Tabs", "ctrl+shift+tab", "tabs:previous");
    bind!("Tabs", "right", "tabs:next");
    bind!("Tabs", "left", "tabs:previous");

    // Transcript
    bind!("Transcript", "/", "transcript:find");
    bind!("Transcript", "n", "transcript:findNext");
    bind!("Transcript", "shift+n", "transcript:findPrevious");
    bind!("Transcript", "ctrl+e", "transcript:toggleShowAll");
    bind!("Transcript", "ctrl+w", "transcript:exit"); // VS Code: ctrl+w = close
    bind!("Transcript", "escape", "transcript:exit");
    bind!("Transcript", "q", "transcript:exit");

    // HistorySearch
    bind!("HistorySearch", "ctrl+r", "historySearch:next");
    bind!("HistorySearch", "escape", "historySearch:accept");
    bind!("HistorySearch", "tab", "historySearch:accept");
    bind!("HistorySearch", "ctrl+c", "historySearch:cancel");
    bind!("HistorySearch", "enter", "historySearch:execute");

    // Task
    bind!("Task", "ctrl+b", "task:background");

    // ThemePicker
    bind!(
        "ThemePicker",
        "ctrl+k ctrl+t",
        "theme:toggleSyntaxHighlighting"
    );

    // Scroll - VS Code-like
    bind!("Scroll", "pageup", "scroll:pageUp");
    bind!("Scroll", "pagedown", "scroll:pageDown");
    bind!("Scroll", "wheelup", "scroll:lineUp");
    bind!("Scroll", "wheeldown", "scroll:lineDown");
    bind!("Scroll", "ctrl+home", "scroll:top");
    bind!("Scroll", "ctrl+end", "scroll:bottom");
    bind!("Scroll", "ctrl+c", "selection:copy");

    // Help
    bind!("Help", "escape", "help:dismiss");

    // Attachments
    bind!("Attachments", "right", "attachments:next");
    bind!("Attachments", "left", "attachments:previous");
    bind!("Attachments", "delete", "attachments:remove");
    bind!("Attachments", "down", "attachments:exit");
    bind!("Attachments", "escape", "attachments:exit");

    // Footer
    bind!("Footer", "up", "footer:up");
    bind!("Footer", "ctrl+up", "footer:up");
    bind!("Footer", "down", "footer:down");
    bind!("Footer", "ctrl+down", "footer:down");
    bind!("Footer", "right", "footer:next");
    bind!("Footer", "left", "footer:previous");
    bind!("Footer", "enter", "footer:openSelected");
    bind!("Footer", "escape", "footer:clearSelection");

    // MessageSelector
    bind!("MessageSelector", "up", "messageSelector:up");
    bind!("MessageSelector", "down", "messageSelector:down");
    bind!("MessageSelector", "ctrl+up", "messageSelector:up");
    bind!("MessageSelector", "ctrl+down", "messageSelector:down");
    bind!("MessageSelector", "ctrl+home", "messageSelector:top");
    bind!("MessageSelector", "ctrl+end", "messageSelector:bottom");
    bind!("MessageSelector", "enter", "messageSelector:select");

    // DiffDialog
    bind!("DiffDialog", "escape", "diff:dismiss");
    bind!("DiffDialog", "left", "diff:previousSource");
    bind!("DiffDialog", "right", "diff:nextSource");
    bind!("DiffDialog", "up", "diff:previousFile");
    bind!("DiffDialog", "down", "diff:nextFile");
    bind!("DiffDialog", "enter", "diff:viewDetails");

    // ModelPicker
    bind!("ModelPicker", "left", "modelPicker:decreaseEffort");
    bind!("ModelPicker", "right", "modelPicker:increaseEffort");

    // Select
    bind!("Select", "up", "select:previous");
    bind!("Select", "down", "select:next");
    bind!("Select", "ctrl+up", "select:previous");
    bind!("Select", "ctrl+down", "select:next");
    bind!("Select", "enter", "select:accept");
    bind!("Select", "escape", "select:cancel");

    // Plugin
    bind!("Plugin", "space", "plugin:toggle");
    bind!("Plugin", "i", "plugin:install");

    out
}

/// Generate a keybindings.json template from a binding list.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn generate_preset_json(preset_name: &str, bindings: Vec<Binding>) -> String {
    use crate::tty::keybindings::{
        NON_REBINDABLE, chord_to_raw_string, normalize_key_for_comparison,
    };
    use std::collections::HashMap;

    // Filter out non-rebindable keys
    let reserved: std::collections::HashSet<String> = NON_REBINDABLE
        .iter()
        .map(|entry| normalize_key_for_comparison(entry.key))
        .collect();

    // Group by context
    let mut contexts: Vec<String> = Vec::new();
    let mut context_bindings: HashMap<String, Vec<(String, String)>> = HashMap::new();

    for binding in bindings {
        let Some(context) = binding.context else {
            continue;
        };
        let Some(action) = binding.action else {
            continue;
        };
        let key = chord_to_raw_string(&binding.chord);

        if reserved.contains(&normalize_key_for_comparison(&key)) {
            continue;
        }

        if !contexts.contains(&context) {
            contexts.push(context.clone());
        }

        context_bindings
            .entry(context)
            .or_insert_with(Vec::new)
            .push((key, action));
    }

    // Build JSON manually to preserve order
    let mut lines = vec![
        "{".to_owned(),
        "  \"$schema\": \"https://www.schemastore.org/claude-code-keybindings.json\",".to_owned(),
        format!("  \"$preset\": \"{}\",", preset_name),
        "  \"bindings\": [".to_owned(),
    ];

    let json_string = |value: &str| serde_json::to_string(value).unwrap_or_default();

    for (index, context) in contexts.iter().enumerate() {
        let bindings = context_bindings.get(context).unwrap();
        lines.push("    {".to_owned());
        lines.push(format!("      \"context\": {},", json_string(context)));
        lines.push("      \"bindings\": {".to_owned());

        for (position, (key, action)) in bindings.iter().enumerate() {
            let comma = if position + 1 == bindings.len() {
                ""
            } else {
                ","
            };
            lines.push(format!(
                "        {}: {}{}",
                json_string(key),
                json_string(action),
                comma
            ));
        }

        lines.push("      }".to_owned());
        lines.push(if index + 1 == contexts.len() {
            "    }".to_owned()
        } else {
            "    },".to_owned()
        });
    }

    lines.push("  ]".to_owned());
    lines.push("}".to_owned());
    let mut encoded = lines.join("\n");
    encoded.push('\n');
    encoded
}
























































































 
