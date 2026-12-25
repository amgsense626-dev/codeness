use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use serde_json::Value;

// -----------------------------------------------------------------------
// Keystrokes (`types.ts`, `parser.ts`)
// -----------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keystroke {
    pub key: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub super_: bool,
}

impl Keystroke {
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            ..Default::default()
        }
    }

    /// Alt and meta are one logical modifier in terminals.
    fn needs_meta(&self) -> bool {
        self.alt || self.meta
    }
}

/// Parse a keystroke string like `"ctrl+shift+k"` into a [`Keystroke`].
/// Modifier aliases (ctrl/control, alt/opt/option/meta, cmd/command/super/
/// win) and the `esc`/`return`/`space`/arrow-glyph key names match legacy.
pub fn parse_keystroke(input: &str) -> Keystroke {
    let mut keystroke = Keystroke::default();
    for part in input.split('+') {
        match part.to_lowercase().as_str() {
            "ctrl" | "control" => keystroke.ctrl = true,
            "alt" | "opt" | "option" => keystroke.alt = true,
            "shift" => keystroke.shift = true,
            "meta" => keystroke.meta = true,
            "cmd" | "command" | "super" | "win" => keystroke.super_ = true,
            "esc" => keystroke.key = "escape".to_owned(),
            "return" => keystroke.key = "enter".to_owned(),
            "space" => keystroke.key = " ".to_owned(),
            "↑" => keystroke.key = "up".to_owned(),
            "↓" => keystroke.key = "down".to_owned(),
            "←" => keystroke.key = "left".to_owned(),
            "→" => keystroke.key = "right".to_owned(),
            other => keystroke.key = other.to_owned(),
        }
    }
    keystroke
}

/// Parse a chord like `"ctrl+k ctrl+s"`. A lone space is the space key.
pub fn parse_chord(input: &str) -> Vec<Keystroke> {
    if input == " " {
        return vec![parse_keystroke("space")];
    }
    input
        .trim()
        .split_whitespace()
        .map(parse_keystroke)
        .collect()
}

fn key_to_display_name(key: &str) -> String {
    match key {
        "escape" => "Esc".to_owned(),
        " " => "Space".to_owned(),
        "tab" => "tab".to_owned(),
        "enter" => "Enter".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "delete" => "Delete".to_owned(),
        "up" => "↑".to_owned(),
        "down" => "↓".to_owned(),
        "left" => "←".to_owned(),
        "right" => "→".to_owned(),
        "pageup" => "PageUp".to_owned(),
        "pagedown" => "PageDown".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        key if key
            .strip_prefix('f')
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=24).contains(&n)) =>
        {
            key.to_ascii_uppercase()
        }
        other => other.to_owned(),
    }
}

/// Canonical string form used by `chordToString` (display names included).
pub fn keystroke_to_string(keystroke: &Keystroke) -> String {
    let mut parts = Vec::new();
    if keystroke.ctrl {
        parts.push("ctrl".to_owned());
    }
    if keystroke.alt {
        parts.push("alt".to_owned());
    }
    if keystroke.shift {
        parts.push("shift".to_owned());
    }
    if keystroke.meta {
        parts.push("meta".to_owned());
    }
    if keystroke.super_ {
        parts.push("cmd".to_owned());
    }
    parts.push(key_to_display_name(&keystroke.key));
    parts.join("+")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayPlatform {
    Windows,
}

/// Windows is the only supported display platform.
pub fn current_platform() -> DisplayPlatform {
    DisplayPlatform::Windows
}

/// Windows display: meta keys use `alt`; super keys use `super`.
pub fn keystroke_to_display_string(keystroke: &Keystroke, _platform: DisplayPlatform) -> String {
    let mut parts = Vec::new();
    if keystroke.ctrl {
        parts.push("ctrl".to_owned());
    }
    if keystroke.needs_meta() {
        parts.push("alt".to_owned());
    }
    if keystroke.shift {
        parts.push("shift".to_owned());
    }
    if keystroke.super_ {
        parts.push("super".to_owned());
    }
    parts.push(key_to_display_name(&keystroke.key));
    parts.join("+")
}

pub fn chord_to_string(chord: &[Keystroke]) -> String {
    chord
        .iter()
        .map(keystroke_to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

fn key_to_raw_name(key: &str) -> String {
    match key {
        " " => "space".to_owned(),
        other => other.to_owned(),
    }
}

/// Inverse of [`parse_keystroke`]: the literal key spelling `DEFAULT_BINDINGS`
/// uses (`escape`, `enter`, `space`, `up`, …) rather than the display names
/// `chord_to_string` produces (`Esc`, `Enter`, `↑`, …).
pub fn keystroke_to_raw_string(keystroke: &Keystroke) -> String {
    let mut parts = Vec::new();
    if keystroke.ctrl {
        parts.push("ctrl".to_owned());
    }
    if keystroke.alt {
        parts.push("alt".to_owned());
    }
    if keystroke.shift {
        parts.push("shift".to_owned());
    }
    if keystroke.meta {
        parts.push("meta".to_owned());
    }
    if keystroke.super_ {
        parts.push("cmd".to_owned());
    }
    parts.push(key_to_raw_name(&keystroke.key));
    parts.join("+")
}

pub fn chord_to_raw_string(chord: &[Keystroke]) -> String {
    chord
        .iter()
        .map(keystroke_to_raw_string)
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn chord_to_display_string(chord: &[Keystroke], platform: DisplayPlatform) -> String {
    chord
        .iter()
        .map(|keystroke| keystroke_to_display_string(keystroke, platform))
        .collect::<Vec<_>>()
        .join(" ")
}

// -----------------------------------------------------------------------
// Matching (`match.ts`, `resolver.ts`)
// -----------------------------------------------------------------------

/// Build the normalized keystroke for a terminal key event, mirroring
/// `buildKeystroke` in `resolver.ts`.
///
/// Two legacy quirks are preserved:
///  * Ink sets `key.meta` when Escape is pressed; that modifier is dropped
///    for the escape key itself so plain `escape` bindings still match.
///  * `shift+tab` may arrive as `BackTab`; it is normalized to
///    `tab` + shift so the `shift+tab` binding matches.
pub fn keystroke_from_event(key: &KeyEvent) -> Option<Keystroke> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let super_ = key.modifiers.contains(KeyModifiers::SUPER);
    let (name, shift, alt) = match key.code {
        KeyCode::Esc => ("escape".to_owned(), shift, false),
        KeyCode::Enter => ("enter".to_owned(), shift, alt),
        KeyCode::Tab => ("tab".to_owned(), shift, alt),
        KeyCode::BackTab => ("tab".to_owned(), true, alt),
        KeyCode::Backspace => ("backspace".to_owned(), shift, alt),
        KeyCode::Delete => ("delete".to_owned(), shift, alt),
        KeyCode::Up => ("up".to_owned(), shift, alt),
        KeyCode::Down => ("down".to_owned(), shift, alt),
        KeyCode::Left => ("left".to_owned(), shift, alt),
        KeyCode::Right => ("right".to_owned(), shift, alt),
        KeyCode::PageUp => ("pageup".to_owned(), shift, alt),
        KeyCode::PageDown => ("pagedown".to_owned(), shift, alt),
        KeyCode::Home => ("home".to_owned(), shift, alt),
        KeyCode::End => ("end".to_owned(), shift, alt),
        KeyCode::F(number @ 1..=24) => (format!("f{number}"), shift, alt),
        KeyCode::Char(character) => (character.to_lowercase().to_string(), shift, alt),
        _ => return None,
    };
    Some(Keystroke {
        key: name,
        ctrl: control,
        alt,
        meta: alt,
        shift,
        super_,
    })
}

/// `getKeyName` equivalent for a mouse wheel event (`wheelup`/`wheeldown`).
pub fn keystroke_from_mouse(event: &MouseEvent) -> Option<Keystroke> {
    match event.kind {
        MouseEventKind::ScrollUp => Some(Keystroke::new("wheelup")),
        MouseEventKind::ScrollDown => Some(Keystroke::new("wheeldown")),
        _ => None,
    }
}

/// `keystrokesEqual`: alt/meta collapse into one logical modifier.
pub fn keystrokes_equal(left: &Keystroke, right: &Keystroke) -> bool {
    left.key == right.key
        && left.ctrl == right.ctrl
        && left.shift == right.shift
        && left.needs_meta() == right.needs_meta()
        && left.super_ == right.super_
}

pub fn matches_keystroke(actual: &Keystroke, target: &Keystroke) -> bool {
    keystrokes_equal(actual, target)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub chord: Vec<Keystroke>,
    /// `None` is the legacy `null` action: an explicit unbind.
    pub action: Option<String>,
    pub context: Option<String>,
}

pub fn matches_binding(actual: &Keystroke, binding: &Binding) -> bool {
    binding.chord.len() == 1
        && binding
            .chord
            .first()
            .is_some_and(|target| matches_keystroke(actual, target))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveResult {
    Match(String),
    None,
    Unbound,
}

/// `resolveKey`: single-keystroke bindings only, last match wins.
pub fn resolve_key(
    actual: &Keystroke,
    active_contexts: &[&str],
    bindings: &[Binding],
) -> ResolveResult {
    let mut matched: Option<&Binding> = None;
    for binding in bindings {
        if binding.chord.len() != 1 {
            continue;
        }
        let Some(context) = binding.context.as_deref() else {
            continue;
        };
        if !active_contexts.contains(&context) {
            continue;
        }
        if matches_binding(actual, binding) {
            matched = Some(binding);
        }
    }
    match matched {
        None => ResolveResult::None,
        Some(binding) => match &binding.action {
            None => ResolveResult::Unbound,
            Some(action) => ResolveResult::Match(action.clone()),
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ChordResult {
    Match(String),
    None,
    Unbound,
    ChordStarted(Vec<Keystroke>),
    ChordCancelled,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn chord_prefix_matches(prefix: &[Keystroke], binding: &Binding) -> bool {
    if prefix.len() >= binding.chord.len() {
        return false;
    }
    for (index, keystroke) in prefix.iter().enumerate() {
        let Some(binding_key) = binding.chord.get(index) else {
            return false;
        };
        if !keystrokes_equal(keystroke, binding_key) {
            return false;
        }
    }
    true
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn chord_exactly_matches(chord: &[Keystroke], binding: &Binding) -> bool {
    if chord.len() != binding.chord.len() {
        return false;
    }
    chord
        .iter()
        .zip(&binding.chord)
        .all(|(left, right)| keystrokes_equal(left, right))
}

/// `resolveKeyWithChordState`: chord prefixes win over exact matches, a
/// later `null` override shadows the default it unbinds, and Escape
/// cancels a pending chord.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_key_with_chord_state(
    actual: &Keystroke,
    active_contexts: &[&str],
    bindings: &[Binding],
    pending: Option<&[Keystroke]>,
) -> ChordResult {
    if actual.key == "escape" && pending.is_some() {
        return ChordResult::ChordCancelled;
    }

    let mut test_chord: Vec<Keystroke> =
        pending.map(|pending| pending.to_vec()).unwrap_or_default();
    test_chord.push(actual.clone());

    let context_bindings: Vec<&Binding> = bindings
        .iter()
        .filter(|binding| {
            binding
                .context
                .as_deref()
                .is_some_and(|context| active_contexts.contains(&context))
        })
        .collect();

    // Group longer chords by their chord string so a later null-override
    // shadows the default it unbinds.
    let mut chord_winners: Vec<(String, Option<String>)> = Vec::new();
    for binding in &context_bindings {
        if binding.chord.len() > test_chord.len() && chord_prefix_matches(&test_chord, binding) {
            let key = chord_to_string(&binding.chord);
            match chord_winners
                .iter_mut()
                .find(|(existing, _)| *existing == key)
            {
                Some(entry) => entry.1 = binding.action.clone(),
                None => chord_winners.push((key, binding.action.clone())),
            }
        }
    }
    if chord_winners
        .iter()
        .any(|(_, action)| action.as_deref().is_some())
    {
        return ChordResult::ChordStarted(test_chord);
    }

    let mut exact: Option<&Binding> = None;
    for binding in &context_bindings {
        if chord_exactly_matches(&test_chord, binding) {
            exact = Some(binding);
        }
    }
    if let Some(binding) = exact {
        return match &binding.action {
            None => ChordResult::Unbound,
            Some(action) => ChordResult::Match(action.clone()),
        };
    }

    if pending.is_some() {
        return ChordResult::ChordCancelled;
    }
    ChordResult::None
}

/// `getBindingDisplayText`: the last binding for an action+context wins,
/// so user overrides shadow defaults.
pub fn get_binding_display_text(
    action: &str,
    context: &str,
    bindings: &[Binding],
) -> Option<String> {
    bindings
        .iter()
        .rev()
        .find(|binding| {
            binding.action.as_deref() == Some(action) && binding.context.as_deref() == Some(context)
        })
        .map(|binding| chord_to_string(&binding.chord))
}

/// `getShortcutDisplay` with the legacy fallback contract: an unknown
/// action falls back to the caller-provided literal.
pub fn get_shortcut_display(
    action: &str,
    context: &str,
    fallback: &str,
    bindings: &[Binding],
) -> String {
    get_binding_display_text(action, context, bindings).unwrap_or_else(|| fallback.to_owned())
}

// -----------------------------------------------------------------------
// Reserved shortcuts (`reservedShortcuts.ts`)
// -----------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReservedShortcut {
    pub key: &'static str,
    pub reason: &'static str,
    pub severity: Severity,
}

pub const NON_REBINDABLE: &[ReservedShortcut] = &[
    ReservedShortcut {
        key: "ctrl+c",
        reason: "Cannot be rebound - used for interrupt/exit (hardcoded)",
        severity: Severity::Error,
    },
    ReservedShortcut {
        key: "ctrl+d",
        reason: "Cannot be rebound - used for exit (hardcoded)",
        severity: Severity::Error,
    },
    ReservedShortcut {
        key: "ctrl+m",
        reason: "Cannot be rebound - identical to Enter in terminals (both send CR)",
        severity: Severity::Error,
    },
];

pub const TERMINAL_RESERVED: &[ReservedShortcut] = &[
    ReservedShortcut {
        key: "ctrl+z",
        reason: "Unix process suspend (SIGTSTP)",
        severity: Severity::Warning,
    },
    ReservedShortcut {
        key: "ctrl+\\",
        reason: "Terminal quit signal (SIGQUIT)",
        severity: Severity::Error,
    },
];

/// `getReservedShortcuts`: non-rebindable first, then terminal-reserved.
/// Windows-only build: no additional OS-specific set.
pub fn get_reserved_shortcuts(_platform: DisplayPlatform) -> Vec<ReservedShortcut> {
    let mut reserved: Vec<ReservedShortcut> = NON_REBINDABLE.to_vec();
    reserved.extend_from_slice(TERMINAL_RESERVED);
    reserved
}

fn normalize_step(step: &str) -> String {
    let mut modifiers: Vec<String> = Vec::new();
    let mut main_key = String::new();
    for part in step.split('+') {
        let lower = part.trim().to_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => modifiers.push("ctrl".to_owned()),
            "alt" | "opt" | "option" => modifiers.push("alt".to_owned()),
            "meta" => modifiers.push("meta".to_owned()),
            "cmd" | "command" => modifiers.push("cmd".to_owned()),
            "shift" => modifiers.push("shift".to_owned()),
            other => main_key = other.to_owned(),
        }
    }
    modifiers.sort();
    modifiers.push(main_key);
    modifiers.join("+")
}

/// `normalizeKeyForComparison`: chords are normalized per step.
pub fn normalize_key_for_comparison(key: &str) -> String {
    key.trim()
        .split_whitespace()
        .map(normalize_step)
        .collect::<Vec<_>>()
        .join(" ")
}

// -----------------------------------------------------------------------
// Validation (`validate.ts`, `schema.ts`)
// -----------------------------------------------------------------------

pub const VALID_CONTEXTS: &[&str] = &[
    "Global",
    "Chat",
    "Autocomplete",
    "Confirmation",
    "Help",
    "Transcript",
    "HistorySearch",
    "Task",
    "ThemePicker",
    "Settings",
    "Tabs",
    "Attachments",
    "Footer",
    "MessageSelector",
    "DiffDialog",
    "ModelPicker",
    "Select",
    "Plugin",
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const KEYBINDING_ACTIONS: &[&str] = &[
    "app:interrupt",
    "app:exit",
    "app:toggleTodos",
    "app:toggleTranscript",
    "app:toggleBrief",
    "app:toggleTeammatePreview",
    "app:toggleTerminal",
    "app:redraw",
    "app:globalSearch",
    "app:quickOpen",
    "history:search",
    "history:previous",
    "history:next",
    "chat:cancel",
    "chat:killAgents",
    "chat:cycleMode",
    "chat:modelPicker",
    "chat:fastMode",
    "chat:thinkingToggle",
    "chat:submit",
    "chat:newline",
    "chat:toggleMultiline",
    "chat:undo",
    "chat:externalEditor",
    "chat:stash",
    "chat:imagePaste",
    "chat:messageActions",
    "autocomplete:accept",
    "autocomplete:dismiss",
    "autocomplete:previous",
    "autocomplete:next",
    "confirm:yes",
    "confirm:no",
    "confirm:previous",
    "confirm:next",
    "confirm:nextField",
    "confirm:previousField",
    "confirm:cycleMode",
    "confirm:toggle",
    "confirm:toggleExplanation",
    "tabs:next",
    "tabs:previous",
    "transcript:toggleShowAll",
    "transcript:find",
    "transcript:findNext",
    "transcript:findPrevious",
    "transcript:exit",
    "historySearch:next",
    "historySearch:accept",
    "historySearch:cancel",
    "historySearch:execute",
    "task:background",
    "theme:toggleSyntaxHighlighting",
    "help:dismiss",
    "attachments:next",
    "attachments:previous",
    "attachments:remove",
    "attachments:exit",
    "footer:up",
    "footer:down",
    "footer:next",
    "footer:previous",
    "footer:openSelected",
    "footer:clearSelection",
    "footer:close",
    "messageSelector:up",
    "messageSelector:down",
    "messageSelector:top",
    "messageSelector:bottom",
    "messageSelector:select",
    "diff:dismiss",
    "diff:previousSource",
    "diff:nextSource",
    "diff:back",
    "diff:viewDetails",
    "diff:previousFile",
    "diff:nextFile",
    "modelPicker:decreaseEffort",
    "modelPicker:increaseEffort",
    "select:next",
    "select:previous",
    "select:accept",
    "select:cancel",
    "plugin:toggle",
    "plugin:install",
    "permission:toggleDebug",
    "settings:search",
    "settings:retry",
    "settings:close",
    "voice:pushToTalk",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeybindingWarningType {
    ParseError,
    Duplicate,
    Reserved,
    InvalidContext,
    InvalidAction,
}

impl KeybindingWarningType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ParseError => "parse_error",
            Self::Duplicate => "duplicate",
            Self::Reserved => "reserved",
            Self::InvalidContext => "invalid_context",
            Self::InvalidAction => "invalid_action",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeybindingWarning {
    pub kind: KeybindingWarningType,
    pub severity: Severity,
    pub message: String,
    pub key: Option<String>,
    pub context: Option<String>,
    pub action: Option<String>,
    pub suggestion: Option<String>,
}

impl KeybindingWarning {
    pub fn new(kind: KeybindingWarningType, severity: Severity, message: String) -> Self {
        Self {
            kind,
            severity,
            message,
            key: None,
            context: None,
            action: None,
            suggestion: None,
        }
    }

    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = Some(context.into());
        self
    }

    pub fn with_action(mut self, action: impl Into<String>) -> Self {
        self.action = Some(action.into());
        self
    }

    pub fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }
}

/// A user keybindings block: `{ "context": "...", "bindings": { ... } }`.
/// Bindings keep their raw key strings so duplicate/reserved checks can
/// normalize them the way legacy does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeybindingBlock {
    pub context: String,
    pub bindings: Vec<(String, Option<String>)>,
}

fn is_keystroke_valid(keystroke: &str) -> Option<KeybindingWarning> {
    for part in keystroke.to_lowercase().split('+') {
        if part.trim().is_empty() {
            return Some(
                KeybindingWarning::new(
                    KeybindingWarningType::ParseError,
                    Severity::Error,
                    format!("Empty key part in \"{keystroke}\""),
                )
                .with_key(keystroke)
                .with_suggestion("Remove extra \"+\" characters"),
            );
        }
    }
    let parsed = parse_keystroke(keystroke);
    if parsed.key.is_empty() && !parsed.ctrl && !parsed.alt && !parsed.shift && !parsed.meta {
        return Some(
            KeybindingWarning::new(
                KeybindingWarningType::ParseError,
                Severity::Error,
                format!("Could not parse keystroke \"{keystroke}\""),
            )
            .with_key(keystroke),
        );
    }
    None
}

/// Parse the `bindings` value of a keybindings.json document.
pub fn parse_keybinding_blocks(value: &Value) -> Result<Vec<KeybindingBlock>, KeybindingWarning> {
    let array = value.as_array().ok_or_else(|| {
        KeybindingWarning::new(
            KeybindingWarningType::ParseError,
            Severity::Error,
            "keybindings.json must contain an array".to_owned(),
        )
        .with_suggestion("Wrap your bindings in [ ]")
    })?;
    let mut blocks = Vec::new();
    for entry in array {
        let Some(object) = entry.as_object() else {
            return Err(KeybindingWarning::new(
                KeybindingWarningType::ParseError,
                Severity::Error,
                "keybindings.json contains invalid block structure".to_owned(),
            )
            .with_suggestion(
                "Each block must have \"context\" (string) and \"bindings\" (object)",
            ));
        };
        let Some(context) = object.get("context").and_then(Value::as_str) else {
            return Err(KeybindingWarning::new(
                KeybindingWarningType::ParseError,
                Severity::Error,
                "keybindings.json contains invalid block structure".to_owned(),
            )
            .with_suggestion(
                "Each block must have \"context\" (string) and \"bindings\" (object)",
            ));
        };
        let Some(bindings) = object.get("bindings").and_then(Value::as_object) else {
            return Err(KeybindingWarning::new(
                KeybindingWarningType::ParseError,
                Severity::Error,
                "keybindings.json contains invalid block structure".to_owned(),
            )
            .with_suggestion(
                "Each block must have \"context\" (string) and \"bindings\" (object)",
            ));
        };
        let mut parsed = Vec::new();
        for (key, action) in bindings {
            let action = match action {
                Value::Null => None,
                Value::String(text) => Some(text.clone()),
                _ => {
                    return Err(KeybindingWarning::new(
                        KeybindingWarningType::ParseError,
                        Severity::Error,
                        format!("Invalid action for \"{key}\": must be a string or null"),
                    )
                    .with_key(key)
                    .with_context(context));
                }
            };
            parsed.push((key.clone(), action));
        }
        blocks.push(KeybindingBlock {
            context: context.to_owned(),
            bindings: parsed,
        });
    }
    Ok(blocks)
}

/// Flatten user blocks into bindings (chords parsed per whitespace step,
/// matching `getUserBindingsForValidation`).
///
/// The chords go through [`parse_chord`], i.e. legacy `parseChord`
/// (`parser.ts:80-84`): the whole key is trimmed, steps split on
/// whitespace runs, and a lone `" "` is the space key, not two empty
/// steps. That is the parser the MERGED table must match — user rows
/// reach it through `parseBindings` (`parser.ts:191-203`), which calls
/// `parseChord` (`loadUserBindings.ts:191`). The old inline
/// `key.split(' ')` matched `getUserBindingsForValidation`
/// (`validate.ts:411`) instead, so `{" ": "chat:submit"}` produced a
/// two-step chord of empty keystrokes and the binding never fired.
/// Legacy's validate-side `split(' ')` differs from `parseChord` only on
/// whitespace irregularities (double spaces, lone space), and its own
/// comment says the separate parser exists "to avoid importing it"
/// (`validate.ts:402-404`) — an implementation accident, not semantics.
pub fn bindings_from_blocks(blocks: &[KeybindingBlock]) -> Vec<Binding> {
    let mut bindings = Vec::new();
    for block in blocks {
        for (key, action) in &block.bindings {
            bindings.push(Binding {
                chord: parse_chord(key),
                action: action.clone(),
                context: Some(block.context.clone()),
            });
        }
    }
    bindings
}

fn validate_block(block: &Value, block_index: usize) -> Vec<KeybindingWarning> {
    let mut warnings = Vec::new();
    let Some(object) = block.as_object() else {
        warnings.push(KeybindingWarning::new(
            KeybindingWarningType::ParseError,
            Severity::Error,
            format!("Keybinding block {} is not an object", block_index + 1),
        ));
        return warnings;
    };

    let mut context_name = None;
    match object.get("context").and_then(Value::as_str) {
        None => warnings.push(KeybindingWarning::new(
            KeybindingWarningType::ParseError,
            Severity::Error,
            format!(
                "Keybinding block {} missing \"context\" field",
                block_index + 1
            ),
        )),
        Some(context) if !VALID_CONTEXTS.contains(&context) => {
            warnings.push(
                KeybindingWarning::new(
                    KeybindingWarningType::InvalidContext,
                    Severity::Error,
                    format!("Unknown context \"{context}\""),
                )
                .with_context(context)
                .with_suggestion(format!("Valid contexts: {}", VALID_CONTEXTS.join(", "))),
            );
        }
        Some(context) => context_name = Some(context.to_owned()),
    }

    let Some(bindings) = object.get("bindings").and_then(Value::as_object) else {
        warnings.push(KeybindingWarning::new(
            KeybindingWarningType::ParseError,
            Severity::Error,
            format!(
                "Keybinding block {} missing \"bindings\" field",
                block_index + 1
            ),
        ));
        return warnings;
    };

    for (key, action) in bindings {
        if let Some(mut warning) = is_keystroke_valid(key) {
            if let Some(context) = &context_name {
                warning = warning.with_context(context.clone());
            }
            warnings.push(warning);
        }
        match action {
            Value::Null | Value::String(_) => {}
            _ => warnings.push(
                KeybindingWarning::new(
                    KeybindingWarningType::InvalidAction,
                    Severity::Error,
                    format!("Invalid action for \"{key}\": must be a string or null"),
                )
                .with_key(key)
                .with_context(context_name.clone().unwrap_or_default()),
            ),
        }
        if let Value::String(action) = action {
            if let Some(command) = action.strip_prefix("command:") {
                let valid = !command.is_empty()
                    && command.chars().all(|character| {
                        character.is_ascii_alphanumeric() || matches!(character, ':' | '-' | '_')
                    });
                if !valid {
                    warnings.push(
                        KeybindingWarning::new(
                            KeybindingWarningType::InvalidAction,
                            Severity::Warning,
                            format!("Invalid command binding \"{action}\" for \"{key}\": command name may only contain alphanumeric characters, colons, hyphens, and underscores"),
                        )
                        .with_key(key)
                        .with_context(context_name.clone().unwrap_or_default())
                        .with_action(action),
                    );
                }
                if let Some(context) = &context_name {
                    if context != "Chat" {
                        warnings.push(
                            KeybindingWarning::new(
                                KeybindingWarningType::InvalidAction,
                                Severity::Warning,
                                format!("Command binding \"{action}\" must be in \"Chat\" context, not \"{context}\""),
                            )
                            .with_key(key)
                            .with_context(context)
                            .with_action(action)
                            .with_suggestion("Move this binding to a block with \"context\": \"Chat\""),
                        );
                    }
                }
            }
            if action == "voice:pushToTalk" {
                let chord = parse_chord(key);
                let bare_letter = chord.first().is_some_and(|keystroke| {
                    !keystroke.ctrl
                        && !keystroke.alt
                        && !keystroke.shift
                        && !keystroke.meta
                        && !keystroke.super_
                        && keystroke.key.len() == 1
                        && keystroke
                            .key
                            .chars()
                            .all(|character| character.is_ascii_lowercase())
                });
                if bare_letter {
                    warnings.push(
                        KeybindingWarning::new(
                            KeybindingWarningType::InvalidAction,
                            Severity::Warning,
                            format!("Binding \"{key}\" to voice:pushToTalk prints into the input during warmup; use space or a modifier combo like meta+k"),
                        )
                        .with_key(key)
                        .with_context(context_name.clone().unwrap_or_default())
                        .with_action(action),
                    );
                }
            }
        }
    }
    warnings
}

/// `validateUserConfig`: array shape plus per-block checks.
pub fn validate_user_config(user_blocks: &Value) -> Vec<KeybindingWarning> {
    let Some(array) = user_blocks.as_array() else {
        return vec![
            KeybindingWarning::new(
                KeybindingWarningType::ParseError,
                Severity::Error,
                "keybindings.json must contain an array".to_owned(),
            )
            .with_suggestion("Wrap your bindings in [ ]"),
        ];
    };
    let mut warnings = Vec::new();
    for (index, block) in array.iter().enumerate() {
        warnings.extend(validate_block(block, index));
    }
    warnings
}

/// `checkDuplicates`: same normalized key inside one context.
///
/// The seen-map stores the RAW action, with a `null` unbind substituted
/// by the literal `"null"` (`contextMap.set(normalizedKey, action ??
/// 'null')`, `validate.ts:363`), while the warning's action field keeps
/// the distinct `null (unbind)` label (`validate.ts:358`). The duplicate
/// test is `existingAction && existingAction !== action`
/// (`validate.ts:351`) with `action` being `string | null`: a stored
/// string is never equal to `null`, so ANY rebind over an existing row
/// warns — including a null unbind over a null unbind (stored `"null"`
/// vs current `null`) and a null unbind onto a real action. Storing the
/// display label instead made a null→null rebind silent and rewrote the
/// suggestion to `Previously bound to "null (unbind)"` where legacy says
/// `Previously bound to "null"`.
pub fn check_duplicates(blocks: &[KeybindingBlock]) -> Vec<KeybindingWarning> {
    let mut warnings = Vec::new();
    let mut seen: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for block in blocks {
        let entry = match seen
            .iter_mut()
            .find(|(context, _)| *context == block.context)
        {
            Some(entry) => entry,
            None => {
                seen.push((block.context.clone(), Vec::new()));
                seen.last_mut().expect("just pushed")
            }
        };
        for (key, action) in &block.bindings {
            let normalized = normalize_key_for_comparison(key);
            if let Some((_, existing)) = entry
                .1
                .iter()
                .find(|(existing_key, _)| *existing_key == normalized)
            {
                // A string is never equal to `null`, so `existing !=
                // action` is always true when the current action is a
                // null unbind (validate.ts:351).
                let differs = match action {
                    None => true,
                    Some(action) => existing != action,
                };
                if differs {
                    warnings.push(
                        KeybindingWarning::new(
                            KeybindingWarningType::Duplicate,
                            Severity::Warning,
                            format!("Duplicate binding \"{key}\" in {} context", block.context),
                        )
                        .with_key(key)
                        .with_context(block.context.clone())
                        .with_action(
                            action.clone().unwrap_or_else(|| "null (unbind)".to_owned()),
                        )
                        .with_suggestion(format!(
                            "Previously bound to \"{existing}\". Only the last binding will be used."
                        )),
                    );
                }
            }
            entry
                .1
                .retain(|(existing_key, _)| *existing_key != normalized);
            entry.1.push((
                normalized,
                action.clone().unwrap_or_else(|| "null".to_owned()),
            ));
        }
    }
    warnings
}

/// `checkReservedShortcuts`: warnings for keys the terminal/OS intercepts.
pub fn check_reserved_shortcuts(
    bindings: &[Binding],
    platform: DisplayPlatform,
) -> Vec<KeybindingWarning> {
    let reserved = get_reserved_shortcuts(platform);
    let mut warnings = Vec::new();
    for binding in bindings {
        let display = chord_to_string(&binding.chord);
        let normalized = normalize_key_for_comparison(&display);
        for entry in &reserved {
            if normalize_key_for_comparison(entry.key) == normalized {
                let mut warning = KeybindingWarning::new(
                    KeybindingWarningType::Reserved,
                    entry.severity,
                    format!("\"{display}\" may not work: {}", entry.reason),
                )
                .with_key(display.clone());
                if let Some(context) = &binding.context {
                    warning = warning.with_context(context.clone());
                }
                if let Some(action) = &binding.action {
                    warning = warning.with_action(action.clone());
                }
                warnings.push(warning);
            }
        }
    }
    warnings
}

/// `checkDuplicateKeysInJson`: JSON.parse silently keeps the last value of
/// a duplicate key, so the raw text is scanned for a warning.
pub fn check_duplicate_keys_in_json(json: &str) -> Vec<KeybindingWarning> {
    let mut warnings = Vec::new();
    let bytes = json.as_bytes();
    let key_pattern = regex::Regex::new(r#""([^"]+)"\s*:"#).expect("static pattern");
    let context_pattern =
        regex::Regex::new(r#""context"\s*:\s*"([^"]+)"[^{]*$"#).expect("static pattern");
    let mut search_from = 0;
    while let Some(found) = json[search_from..].find("\"bindings\"") {
        let bindings_at = search_from + found;
        search_from = bindings_at + "\"bindings\"".len();
        let Some(colon) = json[search_from..].find(':') else {
            continue;
        };
        let mut index = search_from + colon + 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'{' {
            continue;
        }
        let block_start = index;
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        while index < bytes.len() {
            let byte = bytes[index];
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
            } else {
                match byte {
                    b'"' => in_string = true,
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            index += 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            index += 1;
        }
        let block = &json[block_start..index.min(json.len())];
        let context = context_pattern
            .captures(&json[..block_start])
            .and_then(|captures| captures.get(1))
            .map(|capture| capture.as_str().to_owned())
            .unwrap_or_else(|| "unknown".to_owned());
        let mut counts: Vec<(String, usize)> = Vec::new();
        for capture in key_pattern.captures_iter(block) {
            let Some(key) = capture.get(1) else {
                continue;
            };
            let key = key.as_str().to_owned();
            match counts.iter_mut().find(|(existing, _)| *existing == key) {
                Some(entry) => {
                    entry.1 += 1;
                    if entry.1 == 2 {
                        warnings.push(
                            KeybindingWarning::new(
                                KeybindingWarningType::Duplicate,
                                Severity::Warning,
                                format!("Duplicate key \"{key}\" in {context} bindings"),
                            )
                            .with_key(&key)
                            .with_context(&context)
                            .with_suggestion("This key appears multiple times in the same context. JSON uses the last value, earlier values are ignored."),
                        );
                    }
                }
                None => counts.push((key, 1)),
            }
        }
    }
    warnings
}

/// `validateBindings`: user config checks plus duplicate/reserved checks,
/// deduplicated by `type:key:context`.
pub fn validate_bindings(
    user_blocks: &Value,
    _parsed: &[Binding],
    platform: DisplayPlatform,
) -> Vec<KeybindingWarning> {
    let mut warnings = validate_user_config(user_blocks);
    if let Ok(blocks) = parse_keybinding_blocks(user_blocks) {
        warnings.extend(check_duplicates(&blocks));
        warnings.extend(check_reserved_shortcuts(
            &bindings_from_blocks(&blocks),
            platform,
        ));
    }
    let mut seen = HashSet::new();
    warnings.retain(|warning| {
        seen.insert(format!(
            "{}:{}:{}",
            warning.kind.as_str(),
            warning.key.clone().unwrap_or_default(),
            warning.context.clone().unwrap_or_default()
        ))
    });
    warnings
}

/// `formatWarning`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_warning(warning: &KeybindingWarning) -> String {
    let icon = if warning.severity == Severity::Error {
        '✗'
    } else {
        '⚠'
    };
    let mut message = format!(
        "{icon} Keybinding {}: {}",
        warning.severity.as_str(),
        warning.message
    );
    if let Some(suggestion) = &warning.suggestion {
        message.push_str(&format!("\n  {suggestion}"));
    }
    message
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn plural(count: usize, word: &str) -> String {
    if count == 1 {
        word.to_owned()
    } else {
        format!("{word}s")
    }
}

/// `formatWarnings`: errors block first, then warnings.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_warnings(warnings: &[KeybindingWarning]) -> String {
    if warnings.is_empty() {
        return String::new();
    }
    let errors: Vec<&KeybindingWarning> = warnings
        .iter()
        .filter(|warning| warning.severity == Severity::Error)
        .collect();
    let others: Vec<&KeybindingWarning> = warnings
        .iter()
        .filter(|warning| warning.severity == Severity::Warning)
        .collect();
    let mut lines = Vec::new();
    if !errors.is_empty() {
        lines.push(format!(
            "Found {} keybinding {}:",
            errors.len(),
            plural(errors.len(), "error")
        ));
        for error in &errors {
            lines.push(format_warning(error));
        }
    }
    if !others.is_empty() {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(format!(
            "Found {} keybinding {}:",
            others.len(),
            plural(others.len(), "warning")
        ));
        for warning in &others {
            lines.push(format_warning(warning));
        }
    }
    lines.join("\n")
}

// -----------------------------------------------------------------------
// Default bindings (`defaultBindings.ts`)
// -----------------------------------------------------------------------

/// `IMAGE_PASTE_KEY`: `alt+v` on Windows (ctrl+v is system paste).
pub fn platform_image_paste_key() -> &'static str {
    if cfg!(windows) { "alt+v" } else { "ctrl+v" }
}

/// `MODE_CYCLE_KEY = SUPPORTS_TERMINAL_VT_MODE ? 'shift+tab' : 'meta+m'`.
/// crossterm normalizes `shift+tab` to a `BackTab` key event, so a VT-mode
/// terminal always gets the portable binding.
pub fn mode_cycle_key_for_vt_mode(supports_vt_mode: bool) -> &'static str {
    if supports_vt_mode {
        "shift+tab"
    } else {
        "meta+m"
    }
}

/// `CODENESS_MODE_CYCLE_KEY` escape hatch for terminals that never deliver
/// `shift+tab`; a blank value means "derive it from the terminal".
pub fn mode_cycle_key_override(value: Option<&str>) -> Option<String> {
    value
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
}

pub fn platform_mode_cycle_key() -> String {
    mode_cycle_key_override(std::env::var("CODENESS_MODE_CYCLE_KEY").ok().as_deref())
        .unwrap_or_else(|| mode_cycle_key_for_vt_mode(true).to_owned())
}

fn binding(context: &str, keys: &str, action: &str) -> Binding {
    Binding {
        chord: parse_chord(keys),
        action: Some(action.to_owned()),
        context: Some(context.to_owned()),
    }
}

/// The full `DEFAULT_BINDINGS` table, feature-gated entries excluded (the
/// Rust CLI has no KAIROS/QUICK_SEARCH/TERMINAL_PANEL/VOICE_MODE surfaces).
pub fn default_bindings() -> Vec<Binding> {
    let mode_cycle = platform_mode_cycle_key();
    let image_paste = platform_image_paste_key();
    let mut out = Vec::new();
    macro_rules! bind {
        ($context:expr, $keys:expr, $action:expr) => {
            out.push(binding($context, $keys, $action))
        };
    }

    // Global
    bind!("Global", "ctrl+c", "app:interrupt");
    bind!("Global", "ctrl+d", "app:exit");
    bind!("Global", "ctrl+l", "app:redraw");
    bind!("Global", "ctrl+t", "app:toggleTodos");
    bind!("Global", "ctrl+o", "app:toggleTranscript");
    bind!("Global", "ctrl+shift+o", "app:toggleTeammatePreview");
    bind!("Global", "ctrl+r", "history:search");

    // Chat
    bind!("Chat", "escape", "chat:cancel");
    bind!("Chat", "ctrl+x ctrl+k", "chat:killAgents");
    bind!("Chat", &mode_cycle, "chat:cycleMode");
    bind!("Chat", "meta+p", "chat:modelPicker");
    bind!("Chat", "meta+o", "chat:fastMode");
    bind!("Chat", "meta+t", "chat:thinkingToggle");
    bind!("Chat", "enter", "chat:submit");
    bind!("Chat", "up", "history:previous");
    bind!("Chat", "down", "history:next");
    bind!("Chat", "ctrl+_", "chat:undo");
    bind!("Chat", "ctrl+shift+-", "chat:undo");
    bind!("Chat", "ctrl+x ctrl+e", "chat:externalEditor");
    bind!("Chat", "ctrl+g", "chat:externalEditor");
    bind!("Chat", "ctrl+s", "chat:stash");
    bind!("Chat", image_paste, "chat:imagePaste");
    bind!("Chat", "f6", "chat:toggleMultiline");
    // `voice:pushToTalk`. Legacy binds a bare `space` here
    // (`defaultBindings.ts:96`, behind `feature('VOICE_MODE')`), which eats
    // every typed space; this port uses the modifier chord
    // `validate.ts:220-237` recommends instead. Gated on the same switch
    // that closes `/voice`, so a build with voice switched off has no
    // hidden chord and `map_key_for_screen` sees `alt+k` exactly as before.
    if crate::voice::gates::voice_allowed() {
        bind!("Chat", "meta+k", "voice:pushToTalk");
    }

    // Autocomplete
    bind!("Autocomplete", "tab", "autocomplete:accept");
    bind!("Autocomplete", "escape", "autocomplete:dismiss");
    bind!("Autocomplete", "up", "autocomplete:previous");
    bind!("Autocomplete", "down", "autocomplete:next");

    // Settings
    bind!("Settings", "escape", "confirm:no");
    bind!("Settings", "up", "select:previous");
    bind!("Settings", "down", "select:next");
    bind!("Settings", "k", "select:previous");
    bind!("Settings", "j", "select:next");
    bind!("Settings", "ctrl+p", "select:previous");
    bind!("Settings", "ctrl+n", "select:next");
    bind!("Settings", "space", "select:accept");
    bind!("Settings", "enter", "settings:close");
    bind!("Settings", "/", "settings:search");
    bind!("Settings", "r", "settings:retry");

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
    bind!("Confirmation", "ctrl+d", "permission:toggleDebug");

    // Tabs
    bind!("Tabs", "tab", "tabs:next");
    bind!("Tabs", "shift+tab", "tabs:previous");
    bind!("Tabs", "right", "tabs:next");
    bind!("Tabs", "left", "tabs:previous");

    // Transcript
    bind!("Transcript", "/", "transcript:find");
    bind!("Transcript", "n", "transcript:findNext");
    bind!("Transcript", "shift+n", "transcript:findPrevious");
    bind!("Transcript", "ctrl+e", "transcript:toggleShowAll");
    bind!("Transcript", "ctrl+c", "transcript:exit");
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
    bind!("ThemePicker", "ctrl+t", "theme:toggleSyntaxHighlighting");

    // Scroll
    bind!("Scroll", "pageup", "scroll:pageUp");
    bind!("Scroll", "pagedown", "scroll:pageDown");
    bind!("Scroll", "wheelup", "scroll:lineUp");
    bind!("Scroll", "wheeldown", "scroll:lineDown");
    bind!("Scroll", "ctrl+home", "scroll:top");
    bind!("Scroll", "ctrl+end", "scroll:bottom");
    bind!("Scroll", "ctrl+shift+c", "selection:copy");
    bind!("Scroll", "cmd+c", "selection:copy");

    // Help
    bind!("Help", "escape", "help:dismiss");

    // Attachments
    bind!("Attachments", "right", "attachments:next");
    bind!("Attachments", "left", "attachments:previous");
    bind!("Attachments", "backspace", "attachments:remove");
    bind!("Attachments", "delete", "attachments:remove");
    bind!("Attachments", "down", "attachments:exit");
    bind!("Attachments", "escape", "attachments:exit");

    // Footer
    bind!("Footer", "up", "footer:up");
    bind!("Footer", "ctrl+p", "footer:up");
    bind!("Footer", "down", "footer:down");
    bind!("Footer", "ctrl+n", "footer:down");
    bind!("Footer", "right", "footer:next");
    bind!("Footer", "left", "footer:previous");
    bind!("Footer", "enter", "footer:openSelected");
    bind!("Footer", "escape", "footer:clearSelection");

    // MessageSelector
    bind!("MessageSelector", "up", "messageSelector:up");
    bind!("MessageSelector", "down", "messageSelector:down");
    bind!("MessageSelector", "k", "messageSelector:up");
    bind!("MessageSelector", "j", "messageSelector:down");
    bind!("MessageSelector", "ctrl+p", "messageSelector:up");
    bind!("MessageSelector", "ctrl+n", "messageSelector:down");
    bind!("MessageSelector", "ctrl+up", "messageSelector:top");
    bind!("MessageSelector", "shift+up", "messageSelector:top");
    bind!("MessageSelector", "meta+up", "messageSelector:top");
    bind!("MessageSelector", "shift+k", "messageSelector:top");
    bind!("MessageSelector", "ctrl+down", "messageSelector:bottom");
    bind!("MessageSelector", "shift+down", "messageSelector:bottom");
    bind!("MessageSelector", "meta+down", "messageSelector:bottom");
    bind!("MessageSelector", "shift+j", "messageSelector:bottom");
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
    bind!("Select", "j", "select:next");
    bind!("Select", "k", "select:previous");
    bind!("Select", "ctrl+n", "select:next");
    bind!("Select", "ctrl+p", "select:previous");
    bind!("Select", "enter", "select:accept");
    bind!("Select", "escape", "select:cancel");

    // Plugin
    bind!("Plugin", "space", "plugin:toggle");
    bind!("Plugin", "i", "plugin:install");

    out
}

// -----------------------------------------------------------------------
// Loading (`loadUserBindings.ts`) and template (`template.ts`)
// -----------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct LoadedKeybindings {
    pub bindings: Vec<Binding>,
    /// The user's own rows from the file, with the non-rebindable chords
    /// dropped — the part of `bindings` that came from the user, not from
    /// `default_bindings()`. Kept so the prompt can consult what the user
    /// actually wrote without also matching the default rows that the
    /// `map_key` switch already implements. See
    /// [`crate::tty::InteractiveState::resolve_user_binding`].
    pub user_bindings: Vec<Binding>,
    pub warnings: Vec<KeybindingWarning>,
}

/// The chords a user may NOT rebind at the prompt: `NON_REBINDABLE`,
/// normalized for comparison. Legacy only WARNS about these
/// (`check_reserved_shortcuts`) because its hardcoded `useExitOnCtrlCD`
/// handler still wins; this port's `apply` arms have no such guard, so the
/// rows are dropped instead — a `keybindings.json` that rebinds `ctrl+c`
/// must not be able to take the interrupt/exit path away.
fn non_rebindable_chords() -> HashSet<String> {
    NON_REBINDABLE
        .iter()
        .map(|entry| normalize_key_for_comparison(entry.key))
        .collect()
}

/// Everything in `user` a user is allowed to rebind at the prompt: their own
/// rows, minus the `NON_REBINDABLE` chords.
///
/// Defaults are NOT subtracted — a row the user wrote that happens to
/// reproduce a default resolves to the same `InputEvent` the switch would
/// have produced, so keeping it costs nothing and avoids comparing chord
/// spellings (`ctrl+shift+o` vs `ctrl+O`+SHIFT is already ambiguous by the
/// time a terminal reports it). What IS dropped are the reserved chords:
/// legacy only WARNS about those (`check_reserved_shortcuts`) because its
/// hardcoded `useExitOnCtrlCD` handler still wins, and this port's `apply`
/// arms have no such guard — so a `keybindings.json` that rebinds `ctrl+c`
/// must not be able to take the interrupt/exit path away.
pub fn prompt_user_bindings(user: &[Binding]) -> Vec<Binding> {
    let reserved = non_rebindable_chords();
    user.iter()
        .filter(|binding| {
            binding.chord.len() != 1
                || !reserved.contains(&normalize_key_for_comparison(&chord_to_string(
                    &binding.chord,
                )))
        })
        .cloned()
        .collect()
}

/// `<config_dir>/keybindings.json`, matching `getKeybindingsPath()`.
pub fn keybindings_path() -> Option<std::path::PathBuf> {
    crate::bootstrap::LifecyclePaths::resolve()
        .ok()
        .map(|paths| paths.config_dir.join("keybindings.json"))
}

/// Whether user keybinding customization is enabled. Legacy gates this on
/// the `tengu_keybinding_customization_release` GrowthBook gate, which is
/// off for external users; the Rust CLI keeps the same default and reads
/// `CODENESS_KEYBINDING_CUSTOMIZATION` as the local override.
pub fn customization_enabled() -> bool {
    std::env::var("CODENESS_KEYBINDING_CUSTOMIZATION")
        .map(|value| !value.is_empty() && value != "0" && value != "false")
        .unwrap_or(false)
}

/// `loadKeybindings`: defaults first, user bindings after (they win), and
/// a malformed file falls back to defaults with one parse_error warning.
/// `contents == None` is the "file does not exist" path: defaults, no
/// warnings.
///
/// The read is JSONC, not JSON: `keybindings.json` is the same file
/// VS Code-family editors write and the terminal-setup installer edits
/// (`terminalSetup.tsx:225`), so comments, trailing commas and a BOM are
/// accepted. Legacy's loader used `JSON.parse` here; the editor-side
/// `safeParseJSONC` is the contract this port keeps.
pub fn load_keybindings(
    contents: Option<&str>,
    customization_enabled: bool,
    platform: DisplayPlatform,
) -> LoadedKeybindings {
    let defaults = default_bindings();
    if !customization_enabled {
        return LoadedKeybindings {
            bindings: defaults,
            user_bindings: Vec::new(),
            warnings: Vec::new(),
        };
    }
    let Some(contents) = contents else {
        return LoadedKeybindings {
            bindings: defaults,
            user_bindings: Vec::new(),
            warnings: Vec::new(),
        };
    };
    let parsed: Value = match crate::json::safe_parse_jsonc(contents) {
        Some(value) => value,
        None => {
            return LoadedKeybindings {
                bindings: defaults,
                user_bindings: Vec::new(),
                warnings: vec![KeybindingWarning::new(
                    KeybindingWarningType::ParseError,
                    Severity::Error,
                    "Failed to parse keybindings.json: not valid JSONC".to_owned(),
                )],
            };
        }
    };
    let user_blocks = match parsed.get("bindings") {
        Some(value) => value.clone(),
        None => {
            return LoadedKeybindings {
                bindings: defaults,
                user_bindings: Vec::new(),
                warnings: vec![
                    KeybindingWarning::new(
                        KeybindingWarningType::ParseError,
                        Severity::Error,
                        "keybindings.json must have a \"bindings\" array".to_owned(),
                    )
                    .with_suggestion("Use format: { \"bindings\": [ ... ] }"),
                ],
            };
        }
    };
    let blocks = match parse_keybinding_blocks(&user_blocks) {
        Ok(blocks) => blocks,
        Err(warning) => {
            // The message AND the suggestion are chosen together by the
            // array check (`loadUserBindings.ts:170-188`): a non-array
            // value suggests wrapping the array, an array with malformed
            // blocks suggests the per-block shape.
            let (message, suggestion) = if user_blocks.is_array() {
                (
                    "keybindings.json contains invalid block structure".to_owned(),
                    "Each block must have \"context\" (string) and \"bindings\" (object)"
                        .to_owned(),
                )
            } else {
                (
                    "\"bindings\" must be an array".to_owned(),
                    "Set \"bindings\" to an array of keybinding blocks".to_owned(),
                )
            };
            return LoadedKeybindings {
                bindings: defaults,
                user_bindings: Vec::new(),
                warnings: vec![KeybindingWarning {
                    message,
                    suggestion: Some(suggestion),
                    ..warning
                }],
            };
        }
    };
    let user_rows = bindings_from_blocks(&blocks);
    let mut merged = defaults;
    merged.extend(user_rows.clone());
    let mut warnings = check_duplicate_keys_in_json(contents);
    warnings.extend(validate_bindings(&user_blocks, &merged, platform));
    LoadedKeybindings {
        bindings: merged,
        user_bindings: prompt_user_bindings(&user_rows),
        warnings,
    }
}

/// Read and load `<config_dir>/keybindings.json`.
pub fn load_keybindings_from_disk(
    customization_enabled: bool,
    platform: DisplayPlatform,
) -> LoadedKeybindings {
    let contents = keybindings_path().and_then(|path| read_keybindings_file(&path).ok().flatten());
    load_keybindings(contents.as_deref(), customization_enabled, platform)
}

/// Maximum size of the user-maintained keybindings document. This is much
/// larger than normal keybinding files while bounding accidental or hostile
/// files in both startup and hot-reload paths.
pub(crate) const MAX_KEYBINDINGS_FILE_BYTES: u64 = 1024 * 1024;

/// Read keybindings through one opened handle so a replacement or growth after
/// metadata inspection cannot turn this configuration read into an unbounded
/// allocation. Missing files retain the legacy defaults-without-warning path.
pub(crate) fn read_keybindings_file(path: &std::path::Path) -> std::io::Result<Option<String>> {
    use std::io::ErrorKind;

    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "keybindings.json is not a regular file",
        ));
    }
    let bytes = read_keybindings_bytes(&mut file, metadata.len(), MAX_KEYBINDINGS_FILE_BYTES)?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "keybindings.json is not UTF-8"))
}

fn read_keybindings_bytes(
    reader: &mut impl std::io::Read,
    metadata_len: u64,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read as _};

    if metadata_len > max_bytes {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "keybindings.json exceeds its 1 MiB size limit",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata_len).unwrap_or(0));
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "keybindings.json exceeds its 1 MiB size limit",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod bounded_keybindings_read_tests {
    use super::{MAX_KEYBINDINGS_FILE_BYTES, read_keybindings_bytes, read_keybindings_file};
    use std::io::{self, Read};

    struct GrowingReader {
        remaining: usize,
        bytes_read: usize,
    }

    impl Read for GrowingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(buffer.len());
            buffer[..count].fill(b'x');
            self.remaining -= count;
            self.bytes_read += count;
            Ok(count)
        }
    }

    #[test]
    fn reader_accepts_exact_limit_and_rejects_one_byte_over() {
        let exact = vec![b'x'; 4];
        assert_eq!(
            read_keybindings_bytes(&mut exact.as_slice(), 4, 4).unwrap(),
            exact
        );
        let over = vec![b'x'; 5];
        assert!(read_keybindings_bytes(&mut over.as_slice(), 5, 4).is_err());
    }

    #[test]
    fn reader_checks_metadata_and_stops_growth_at_cap_plus_one() {
        let mut oversized = GrowingReader {
            remaining: 100,
            bytes_read: 0,
        };
        assert!(read_keybindings_bytes(&mut oversized, 5, 4).is_err());
        assert_eq!(oversized.bytes_read, 0);

        let mut growing = GrowingReader {
            remaining: 100,
            bytes_read: 0,
        };
        assert!(read_keybindings_bytes(&mut growing, 1, 4).is_err());
        assert_eq!(growing.bytes_read, 5);
    }

    #[test]
    fn file_reader_preserves_missing_and_rejects_invalid_utf8() {
        let directory = tempfile::tempdir().expect("temporary keybindings directory");
        let path = directory.path().join("keybindings.json");
        assert_eq!(read_keybindings_file(&path).unwrap(), None);
        std::fs::write(&path, [0xff]).unwrap();
        assert!(read_keybindings_file(&path).is_err());
    }

    #[test]
    fn file_reader_accepts_a_real_exact_limit_document_and_rejects_one_byte_over() {
        let directory = tempfile::tempdir().expect("temporary keybindings directory");
        let path = directory.path().join("keybindings.json");
        std::fs::write(&path, vec![b'x'; MAX_KEYBINDINGS_FILE_BYTES as usize]).unwrap();
        assert_eq!(
            read_keybindings_file(&path).unwrap().unwrap().len() as u64,
            MAX_KEYBINDINGS_FILE_BYTES
        );

        std::fs::write(&path, vec![b'x'; MAX_KEYBINDINGS_FILE_BYTES as usize + 1]).unwrap();
        assert!(read_keybindings_file(&path).is_err());
    }
}

/// `generateKeybindingsTemplate`: reserved (non-rebindable) keys are
/// filtered out so `/doctor` does not flag the generated file.
///
/// The output is built as text rather than through `serde_json::Value`:
/// `serde_json::Map` is a `BTreeMap` here, so serializing a `Value` would
/// sort `$schema`/`$docs` and every block's keys alphabetically, while
/// `jsonStringify` (plain `JSON.stringify`) preserves insertion order.
/// Legacy keeps raw key spellings (`escape`, `enter`, `up`), not the
/// display names `chord_to_string` renders (`Esc`, `Enter`, `↑`).
pub fn generate_keybindings_template() -> String {
    let reserved: HashSet<String> = NON_REBINDABLE
        .iter()
        .map(|entry| normalize_key_for_comparison(entry.key))
        .collect();
    let mut order: Vec<String> = Vec::new();
    let mut blocks: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for binding in default_bindings() {
        let Some(context) = binding.context.clone() else {
            continue;
        };
        let Some(action) = binding.action.clone() else {
            continue;
        };
        let key = chord_to_raw_string(&binding.chord);
        if reserved.contains(&normalize_key_for_comparison(&key)) {
            continue;
        }
        match order.iter().position(|existing| *existing == context) {
            Some(index) => blocks[index].1.push((key, action)),
            None => {
                order.push(context.clone());
                blocks.push((context, vec![(key, action)]));
            }
        }
    }
    let mut lines: Vec<String> = vec![
        "{".to_owned(),
        "  \"$schema\": \"https://www.schemastore.org/claude-code-keybindings.json\",".to_owned(),
        "  \"$docs\": \"https://code.claude.com/docs/en/keybindings\",".to_owned(),
        "  \"bindings\": [".to_owned(),
    ];
    let blocks: Vec<(String, Vec<(String, String)>)> = blocks
        .into_iter()
        .filter(|(_, bindings)| !bindings.is_empty())
        .collect();
    // `serde_json`'s string encoder matches `JSON.stringify` for the ASCII
    // keys and actions in the default table.
    let json_string = |value: &str| serde_json::to_string(value).unwrap_or_default();
    for (index, (context, bindings)) in blocks.iter().enumerate() {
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
                "        {}: {}{comma}",
                json_string(key),
                json_string(action)
            ));
        }
        lines.push("      }".to_owned());
        lines.push(if index + 1 == blocks.len() {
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
