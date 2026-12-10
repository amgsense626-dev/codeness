//! ThemePicker selection model, ported from `src/components/ThemePicker.tsx`.
//!
//! This is the `/theme` dialog's model **and** its rendered body
//! (`src/commands/theme/theme.tsx`): the option list, the focused row, the
//! preview/save/cancel state machine, the syntax-highlighting toggle, the
//! footer status line, and the dialog lines measured from the legacy capture
//! ([`ThemePickerState::dialog_lines`], see the "rendered dialog" section).
//! The React/Ink chrome is not recreated: `tty.rs` supplies the frame and the
//! `OverlayKey` vocabulary, while this module owns every byte of the dialog
//! body. The `ThemePicker` keybinding context is declared in the table
//! (`tty.rs:21047`) and resolved here ([`PickerInput::resolve`]). The data
//! contract has several known legacy quirks the port must not smooth over:
//!
//! * The option order is **not** [`crate::tty::theme::THEME_SETTINGS`]'s
//!   prepend order. Legacy lists `auto`, `dark`, `light`,
//!   `dark-daltonized`, `light-daltonized`, `dark-ansi`, `light-ansi`
//!   (`ThemePicker.tsx:113-134`), with the daltonized pair swapped relative
//!   to the settings vocabulary (`theme.rs` documents the settings order).
//!   The `/theme` command's own list (`commands::THEME_OPTIONS`) preserves
//!   the picker spelling, so the two lists are pinned to one another by
//!   test rather than assumed equal.
//! * `visibleOptionCount={themeOptions.length}` (`ThemePicker.tsx:212`):
//!   the picker never scrolls — every option is always on screen.
//! * The focused row starts on the **persisted** setting, not on the first
//!   row (`defaultValue={themeSetting} defaultFocusValue={themeSetting}`,
//!   `:212`). When the persisted value is not in the option map — the
//!   compiled build has no `auto` row but `auto` is a valid setting, and a
//!   hand-edited config can name anything — `createDefaultState`
//!   (`use-select-navigation.ts:439-441`) falls back to
//!   `optionMap.first?.value`. So `auto` opens with the first row focused,
//!   not with no focus.
//! * `useSelectNavigation`'s mount effect (`:614-618`) calls `onFocus` with
//!   the focused value, and `ThemePicker`'s `onFocus` is
//!   `setPreviewTheme` (`ThemePicker.tsx:174-180`) — so the focused row is
//!   staged as a preview **before any keypress**, including the fallback
//!   row. Accepting then commits that row; cancelling drops the preview.
//! * Focus **wraps** at both ends (`use-select-navigation.ts:74-76, 131-133`:
//!   `item.next || state.optionMap.first` / `item.previous ||
//!   state.optionMap.last`), and wrapping snaps the viewport to the start
//!   or end — moot while every option is visible, but the wrap itself is
//!   the behaviour.
//! * [`feature("AUTO_THEME")]` is `FALSE` in this build
//!   (`.tmp-vim-probe/feature-all-gates.json`), so the `auto` row is
//!   **absent** from the compiled picker. The port exposes both lists
//!   ([`theme_options`] for today's build, [`theme_options_with_auto`]
//!   for the gated form) and takes an `auto_theme_enabled` flag, so a
//!   gate flip is a one-line callsite change — not a rewrite.
//! * Accepting saves the preview (`savePreview()` then
//!   `onThemeSelect(setting)`, `ThemePicker.tsx:183-193`); cancelling
//!   **discards** it (`cancelPreview()`, `:199`/`:204`) and, outside
//!   `skipExitHandling`, exits the process (`gracefulShutdown(0)`,
//!   `:201`). The live `Theme::from_settings` is read-once
//!   (`theme.rs::current`), so a cancelled preview must leave the
//!   persisted value untouched.
//! * The `ctrl+t` toggle writes `syntaxHighlightingDisabled` straight to
//!   user settings (`updateSettingsForSource("userSettings", …)`,
//!   `ThemePicker.tsx:82-91`) and is a **no-op** while the colour module
//!   is unavailable (`colorModuleUnavailableReason !== null`, `:80`) —
//!   the env-disabled arm is stronger than the persisted flag.
//!
//! The demo patch the footer previews (`ThemePicker.tsx:233-243`) is a
//! constant: a 4-line `greet()` diff in `demo.js`, rendered through
//! `StructuredDiff` with `dim={false}`. The port carries the patch bytes;
//! the syntax-highlighted rendering belongs to the future interactive
//! lane.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::attachments::is_env_defined_falsy;
use crate::config::{SettingSource, SettingsPaths, update_settings_for_source};
use crate::tty::keybindings;
use crate::tty::theme;

/// `ThemePicker.tsx:76` — the shortcut the footer names.
pub const SYNTAX_TOGGLE_SHORTCUT_DISPLAY: &str = "ctrl+t";

/// The keybinding context the picker registers (`ThemePicker.tsx:75`) and
/// the action its `ctrl+t` binding resolves to
/// (`defaultBindings.ts:190-194`, `schema.ts:123`).
pub const KEYBINDING_CONTEXT: &str = "ThemePicker";

/// The three contexts the mounted picker resolves against. Legacy's
/// `useKeybinding` builds `[...activeContexts, context, 'Global']`
/// (`useKeybinding.ts:64-72`): `ThemePicker` is the registered context
/// (`ThemePicker.tsx:75`), `Select` carries the navigation rows the
/// `Select` component registers (`use-select-input.ts:163-165`), and
/// `Global` is the fallback every hook appends. Order is immaterial to
/// [`keybindings::resolve_key`], which scans the table and keeps the last
/// match — so the `ThemePicker` row shadows `Global`'s `ctrl+t`
/// (`app:toggleTodos`, `defaultBindings.ts:44`) whenever both are active.
pub const KEYBINDING_CONTEXTS: [&str; 3] = ["Select", "ThemePicker", "Global"];

/// The action the `ctrl+t` binding dispatches.
pub const TOGGLE_SYNTAX_HIGHLIGHTING_ACTION: &str = "theme:toggleSyntaxHighlighting";

// ---------------------------------------------------------------------------
// The option list
// ---------------------------------------------------------------------------

/// One row of the picker: the label the user reads and the
/// [`theme::THEME_SETTINGS`] value it persists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemeOption {
    pub label: &'static str,
    pub value: &'static str,
}

/// The picker rows **without** the `AUTO_THEME` gate (`ThemePicker.tsx:
/// 117-134`). This is the list the compiled build renders — the gate is
/// `FALSE`, so today this is also [`theme_options`].
pub const THEME_OPTIONS_WITHOUT_AUTO: [ThemeOption; 6] = [
    ThemeOption {
        label: "Dark mode",
        value: "dark",
    },
    ThemeOption {
        label: "Light mode",
        value: "light",
    },
    ThemeOption {
        label: "Dark mode (colorblind-friendly)",
        value: "dark-daltonized",
    },
    ThemeOption {
        label: "Light mode (colorblind-friendly)",
        value: "light-daltonized",
    },
    ThemeOption {
        label: "Dark mode (ANSI colors only)",
        value: "dark-ansi",
    },
    ThemeOption {
        label: "Light mode (ANSI colors only)",
        value: "light-ansi",
    },
];

/// The picker rows **with** the `AUTO_THEME` gate open (`ThemePicker.tsx:
/// 113-116`): the `auto` row prepended to [`THEME_OPTIONS_WITHOUT_AUTO`].
pub const THEME_OPTIONS_WITH_AUTO: [ThemeOption; 7] = [
    ThemeOption {
        label: "Auto (match terminal)",
        value: "auto",
    },
    THEME_OPTIONS_WITHOUT_AUTO[0],
    THEME_OPTIONS_WITHOUT_AUTO[1],
    THEME_OPTIONS_WITHOUT_AUTO[2],
    THEME_OPTIONS_WITHOUT_AUTO[3],
    THEME_OPTIONS_WITHOUT_AUTO[4],
    THEME_OPTIONS_WITHOUT_AUTO[5],
];

/// The rows the compiled picker renders, given the `AUTO_THEME` build
/// gate. Takes the gate as a flag because `feature("AUTO_THEME")` is a
/// compile-time constant in legacy — the port cannot read it, so the
/// caller names it.
pub fn theme_options(auto_theme_enabled: bool) -> &'static [ThemeOption] {
    if auto_theme_enabled {
        &THEME_OPTIONS_WITH_AUTO
    } else {
        &THEME_OPTIONS_WITHOUT_AUTO
    }
}

// ---------------------------------------------------------------------------
// Colour-module availability (StructuredDiff/colorDiff.ts)
// ---------------------------------------------------------------------------

/// Why the syntax-highlighting colour module is unavailable
/// (`colorDiff.ts:9-23`): only one reason exists — the
/// `CLAUDE_CODE_SYNTAX_HIGHLIGHT` environment variable is *defined and
/// falsy* (`isEnvDefinedFalsy`: `"0" | "false" | "no" | "off"` after
/// trim+lowercase). An unset variable is **not** disabling — that is the
/// whole difference from `!is_env_truthy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorModuleUnavailable {
    Env,
}

/// Port of `getColorModuleUnavailableReason` (`colorDiff.ts:18-23`). Takes
/// the raw environment value (not `std::env::var`) so the rule is testable
/// without mutating process environment.
pub fn color_module_unavailable_reason(env_value: Option<&str>) -> Option<ColorModuleUnavailable> {
    if is_env_defined_falsy(env_value) {
        Some(ColorModuleUnavailable::Env)
    } else {
        None
    }
}

/// Whether the colour module is available for a live environment read.
/// Thin wrapper over [`color_module_unavailable_reason`] for callers that
/// cannot thread the value.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn color_module_available() -> bool {
    color_module_unavailable_reason_from_env().is_none()
}

/// [`color_module_unavailable_reason`] against the process environment, i.e.
/// legacy's `getColorModuleUnavailableReason()` (`colorDiff.ts:18-23`) read
/// live. The mount needs the *reason* (the footer prints the raw env value),
/// which is why this returns the enum rather than a bool.
pub fn color_module_unavailable_reason_from_env() -> Option<ColorModuleUnavailable> {
    color_module_unavailable_reason(
        std::env::var("CLAUDE_CODE_SYNTAX_HIGHLIGHT")
            .ok()
            .as_deref(),
    )
}

// ---------------------------------------------------------------------------
// The `ctrl+t` toggle (`ThemePicker.tsx:73-99`, footer at `:252`)
// ---------------------------------------------------------------------------

/// The settings key the toggle writes (`ThemePicker.tsx:82-84`,
/// `src/utils/config.ts:244`).
pub const SYNTAX_HIGHLIGHTING_DISABLED_KEY: &str = "syntaxHighlightingDisabled";

/// The app-state value the toggle starts from
/// (`useAppState(s => s.settings.syntaxHighlightingDisabled) ?? false`,
/// `ThemePicker.tsx:73`), read from the user-settings chain the write in
/// [`SyntaxHighlightingState::toggle_and_persist`] targets. `false` covers a
/// missing key and a non-boolean value, matching the `?? false` fallback.
pub fn syntax_highlighting_disabled_from_settings(paths: &SettingsPaths) -> bool {
    paths
        .read_user_setting(SYNTAX_HIGHLIGHTING_DISABLED_KEY)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// The shortcut the footer names, resolved from the binding table — legacy's
/// `useShortcutDisplay('theme:toggleSyntaxHighlighting', 'ThemePicker',
/// 'ctrl+t')` (`ThemePicker.tsx:76`). Falls back to
/// [`SYNTAX_TOGGLE_SHORTCUT_DISPLAY`] when the table has no row, exactly as
/// `useShortcutDisplay`'s third argument does.
pub fn toggle_shortcut_display(bindings: &[keybindings::Binding]) -> String {
    keybindings::get_shortcut_display(
        TOGGLE_SYNTAX_HIGHLIGHTING_ACTION,
        KEYBINDING_CONTEXT,
        SYNTAX_TOGGLE_SHORTCUT_DISPLAY,
        bindings,
    )
}

/// The `theme:toggleSyntaxHighlighting` half of the picker, on its own so a
/// mount that renders its own row list can still wire the toggle — the one part
/// of `ThemePicker.tsx` that has a side effect outside the dialog.
///
/// Legacy's handler is small but ordered, and both halves of the order are
/// observable:
///
/// ```text
/// if (colorModuleUnavailableReason === null) {          // :80 — the guard
///   const newValue = !syntaxHighlightingDisabled        // :81 — app state read
///   updateSettingsForSource('userSettings', {…})        // :82-84 — write FIRST
///   setAppState(prev => ({…}))                          // :85-91 — then state
/// }
/// ```
///
/// So an unavailable colour module is a **no-op** (not even a redundant write),
/// and a failed write must leave the in-memory flag untouched — legacy throws
/// out of the handler before `setAppState` runs, which is why
/// [`Self::toggle_and_persist`] persists before flipping and hands the error
/// back instead of swallowing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntaxHighlightingState {
    disabled: bool,
    color_module_reason: Option<ColorModuleUnavailable>,
}

impl SyntaxHighlightingState {
    /// `disabled` is the app-state value
    /// (`useAppState(s => s.settings.syntaxHighlightingDisabled) ?? false`,
    /// `:73`); `color_module_reason` is `getColorModuleUnavailableReason()`
    /// (`:53`). Both are threaded rather than read here so tests never touch
    /// process state.
    pub fn new(disabled: bool, color_module_reason: Option<ColorModuleUnavailable>) -> Self {
        Self {
            disabled,
            color_module_reason,
        }
    }

    /// The persisted/app-state flag.
    pub fn disabled(&self) -> bool {
        self.disabled
    }

    /// Why the colour module is unavailable, when it is.
    pub fn color_module_reason(&self) -> Option<ColorModuleUnavailable> {
        self.color_module_reason
    }

    /// `colorModuleUnavailableReason === null` (`:80`) — the guard the whole
    /// handler body sits inside. **Not** the inverse of [`Self::disabled`]: the
    /// env-disabled arm is stronger than the persisted flag.
    pub fn available(&self) -> bool {
        self.color_module_reason.is_none()
    }

    /// The `updateSettingsForSource('userSettings', …)` payload (`:82-84`).
    /// One key, the new flag — the spread of the existing user settings happens
    /// inside `update_settings_for_source`, not here.
    pub fn settings_payload(disabled: bool) -> serde_json::Value {
        serde_json::json!({ SYNTAX_HIGHLIGHTING_DISABLED_KEY: disabled })
    }

    /// The handler **without** the write: `Some(new_value)` when the flag
    /// would flip, `None` when the colour module is unavailable (`:80`), which
    /// is a no-op rather than a re-write of the current value.
    pub fn toggle(&mut self) -> Option<bool> {
        if !self.available() {
            return None;
        }
        self.disabled = !self.disabled;
        Some(self.disabled)
    }

    /// The whole `theme:toggleSyntaxHighlighting` handler (`:79-99`) against a
    /// real settings path set: decide, **write user settings**, then flip the
    /// in-memory value — legacy's order.
    ///
    /// * `Ok(None)` — colour module unavailable: nothing was written and
    ///   nothing changed.
    /// * `Ok(Some(new_value))` — the write landed; the caller mirrors
    ///   `new_value` into its own app state (`setAppState`).
    /// * `Err(..)` — the write failed (unreadable/invalid settings JSON), so
    ///   the flag is **not** flipped; legacy throws before `setAppState`.
    pub fn toggle_and_persist(&mut self, paths: &SettingsPaths) -> anyhow::Result<Option<bool>> {
        if !self.available() {
            return Ok(None);
        }
        let new_value = !self.disabled;
        update_settings_for_source(
            paths,
            SettingSource::User,
            &Self::settings_payload(new_value),
        )?;
        self.disabled = new_value;
        Ok(Some(new_value))
    }

    /// The footer's syntax line (`ThemePicker.tsx:252`), byte-for-byte for the
    /// arms the port can answer, in legacy's `?:` order:
    ///
    /// * module unavailable via env — `Syntax highlighting disabled (via
    ///   CLAUDE_CODE_SYNTAX_HIGHLIGHT={value})`, `{value}` the **raw** env value
    ///   (legacy interpolates `process.env.X` verbatim);
    /// * disabled via the toggle — `Syntax highlighting disabled (ctrl+t to
    ///   enable)`;
    /// * a rendered syntax theme — the caller's pre-formatted line, which wins
    ///   over the enabled arm;
    /// * enabled — `Syntax highlighting enabled (ctrl+t to disable)`.
    ///
    /// `ctrl+t` is the default spelling only. A `keybindings.json` row can
    /// rebind `theme:toggleSyntaxHighlighting`; legacy asks
    /// `useShortcutDisplay` (`ThemePicker.tsx:76`) and prints the resolved
    /// chord, which is what [`Self::status_line_with_shortcut`] takes.
    pub fn status_line(&self, env_value: Option<&str>, syntax_theme: Option<&str>) -> String {
        self.status_line_with_shortcut(SYNTAX_TOGGLE_SHORTCUT_DISPLAY, env_value, syntax_theme)
    }

    /// [`Self::status_line`] with the resolved shortcut
    /// ([`toggle_shortcut_display`]). The env arm never uses the shortcut:
    /// legacy interpolates the variable there, not the binding.
    pub fn status_line_with_shortcut(
        &self,
        shortcut: &str,
        env_value: Option<&str>,
        syntax_theme: Option<&str>,
    ) -> String {
        if self.color_module_reason == Some(ColorModuleUnavailable::Env) {
            return format!(
                "Syntax highlighting disabled (via CLAUDE_CODE_SYNTAX_HIGHLIGHT={})",
                env_value.unwrap_or_default()
            );
        }
        if self.disabled {
            return format!("Syntax highlighting disabled ({shortcut} to enable)");
        }
        if let Some(line) = syntax_theme {
            return line.to_owned();
        }
        format!("Syntax highlighting enabled ({shortcut} to disable)")
    }
}
// ---------------------------------------------------------------------------
// The preview state machine (ThemeProvider usePreviewTheme)
// ---------------------------------------------------------------------------

/// The preview/save/cancel contract of `ThemeProvider.tsx:49-114`:
///
/// * `setPreviewTheme(setting)` — stage a theme; `activeSetting` becomes
///   `preview ?? themeSetting` (`:56`), so the live render follows the
///   focused row while the picker is open.
/// * `savePreview()` — commit: `setThemeSetting(preview)`,
///   `setPreviewTheme(null)`, `onThemeSave?.(preview)` (`:101-107`).
///   **No-op when there is no preview** — accepting a row the user never
///   focused over still routes through the picker callback, which reads
///   the committed value, not a staged one.
/// * `cancelPreview()` — discard: `setPreviewTheme(null)` (`:108-112`),
///   leaving the persisted setting untouched. The read-once live theme
///   (`theme::current`) means nothing needs replaying.
///
/// The picker-specific tail (who writes the persisted value, who exits)
/// is the caller's; the machine's only job is to decide *which* value is
/// committed and *whether* the discard touched disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemePreviewMachine {
    persisted: String,
    preview: Option<String>,
}

impl ThemePreviewMachine {
    /// A machine over the persisted setting — `useThemeSetting()`'s
    /// value. An empty string is treated as absent config and normalised
    /// to `"auto"`, matching `theme::Theme::from_settings`'s default arm.
    pub fn new(persisted: &str) -> Self {
        let persisted = if persisted.trim().is_empty() {
            "auto"
        } else {
            persisted
        };
        Self {
            persisted: persisted.to_owned(),
            preview: None,
        }
    }

    /// The persisted setting — what `onThemeSave` receives on commit and
    /// what the next session reads.
    pub fn persisted(&self) -> &str {
        &self.persisted
    }

    /// What the live render follows (`activeSetting = preview ??
    /// themeSetting`, `ThemeProvider.tsx:56`).
    pub fn active_setting(&self) -> &str {
        self.preview.as_deref().unwrap_or(&self.persisted)
    }

    /// The resolved renderable name for [`Self::active_setting`]
    /// ([`theme::resolve_setting`]).
    pub fn active_theme_name(&self) -> &'static str {
        theme::resolve_setting(self.active_setting())
    }

    /// Whether a preview is staged.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn has_preview(&self) -> bool {
        self.preview.is_some()
    }

    /// `setPreviewTheme(setting)` (`ThemeProvider.tsx:95-97`). `Select`'s
    /// `onFocus` fires on every focus change (`ThemePicker.tsx:174-180`),
    /// so this is called for the focused row, not the accepted one.
    pub fn set_preview(&mut self, setting: &str) {
        self.preview = Some(setting.to_owned());
    }

    /// `savePreview()` (`ThemeProvider.tsx:101-107`). Returns the
    /// committed value when a preview existed, `None` when it was a
    /// no-op — so the caller can tell "committed `dark`" from "nothing
    /// to commit" without peeking at [`Self::has_preview`] first. The
    /// picker callback then receives the committed value
    /// (`ThemePicker.tsx:187`), which after a no-op save is the
    /// persisted one.
    pub fn save_preview(&mut self) -> Option<String> {
        let committed = self.preview.take()?;
        self.persisted.clone_from(&committed);
        Some(committed)
    }

    /// `cancelPreview()` (`ThemeProvider.tsx:108-112`). Returns `true`
    /// when a preview was discarded — the caller's cue that the escape
    /// arm did something (as opposed to the legacy `gracefulShutdown`
    /// arm, which runs regardless).
    pub fn cancel_preview(&mut self) -> bool {
        self.preview.take().is_some()
    }
}

// ---------------------------------------------------------------------------
// The selection model
// ---------------------------------------------------------------------------

/// What a keypress does to the picker. Mirrors the `select:` action
/// vocabulary `Select` resolves (`schema.ts:157-160`) plus the picker's
/// own `theme:toggleSyntaxHighlighting`.
///
/// Enter is absent on purpose: the picker never binds it — `Select`
/// accepts on Enter as its built-in confirm key (`ThemePicker.tsx:300`
/// renders the hint `Enter → select`), and the model exposes
/// [`ThemePickerState::accept`] for the caller to dispatch it to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerInput {
    /// `select:next` — `down`/`j`/`ctrl+n`.
    Next,
    /// `select:previous` — `up`/`k`/`ctrl+p`.
    Previous,
    /// `select:accept` — `Enter`.
    Accept,
    /// `select:cancel` — `Esc`; also the `onExit` path `Select` wires to
    /// the picker's `onCancel`.
    Cancel,
    /// `theme:toggleSyntaxHighlighting` — `ctrl+t` (`defaultBindings.ts:
    /// 191-193`), registered while the `ThemePicker` context is active.
    ToggleSyntaxHighlighting,
}

impl PickerInput {
    /// Resolve one terminal keystroke the way `Select` plus the `ThemePicker`
    /// keybinding context do, so a mount never re-derives the table:
    ///
    /// * `up` / `k` / `ctrl+p` → [`Self::Previous`], `down` / `j` / `ctrl+n` →
    ///   [`Self::Next`] — the `Select` block at `defaultBindings.ts:321-326`;
    /// * `enter` → [`Self::Accept`], `escape` → [`Self::Cancel`] — `:327-328`;
    /// * `ctrl+t` → [`Self::ToggleSyntaxHighlighting`] — `:192`, the
    ///   `ThemePicker` block, which is last in the table and therefore shadows
    ///   `Global`'s `ctrl+t` (`app:toggleTodos`) while the picker is open.
    ///
    /// `None` is "unbound" — the picker keeps painting, exactly as
    /// `use-select-navigation` ignores keys with no binding. `alt+…` is never
    /// bound in either block, so it resolves to `None` however the character
    /// arrives.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn from_key_event(key: &KeyEvent) -> Option<Self> {
        if key.modifiers.contains(KeyModifiers::ALT) {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up => Some(Self::Previous),
            KeyCode::Down => Some(Self::Next),
            KeyCode::Enter => Some(Self::Accept),
            KeyCode::Esc => Some(Self::Cancel),
            KeyCode::Char('k') if ctrl => Some(Self::Previous),
            KeyCode::Char('p') if ctrl => Some(Self::Previous),
            KeyCode::Char('j') if ctrl => Some(Self::Next),
            KeyCode::Char('n') if ctrl => Some(Self::Next),
            KeyCode::Char('t') if ctrl => Some(Self::ToggleSyntaxHighlighting),
            KeyCode::Char('k') => Some(Self::Previous),
            KeyCode::Char('j') => Some(Self::Next),
            _ => None,
        }
    }

    /// The action names this surface answers, and nothing else: the four
    /// `Select` actions (`schema.ts:157-160`) plus its own toggle
    /// (`schema.ts:123`). Any other resolved action — most importantly the
    /// `Global` `ctrl+t` (`app:toggleTodos`) the `ThemePicker` row shadows —
    /// leaves the key unbound **for the picker**; legacy's handler only runs
    /// when `result.action === action` (`useKeybinding.ts:79-84`), so it does
    /// not consume another context's action either.
    pub fn from_action(action: &str) -> Option<Self> {
        match action {
            "select:next" => Some(Self::Next),
            "select:previous" => Some(Self::Previous),
            "select:accept" => Some(Self::Accept),
            "select:cancel" => Some(Self::Cancel),
            TOGGLE_SYNTAX_HIGHLIGHTING_ACTION => Some(Self::ToggleSyntaxHighlighting),
            _ => None,
        }
    }

    /// Resolve one normalized keystroke against the loaded table — defaults
    /// plus `keybindings.json` — over [`KEYBINDING_CONTEXTS`]. This is the
    /// path a mount should use: a rebind of `theme:toggleSyntaxHighlighting`
    /// moves the toggle, and once the default chord is explicitly unbound
    /// (legacy's documented `null` row, `keybindings.ts:191`) `ctrl+t` stops
    /// matching the picker instead of falling back to a hardcoded chord.
    pub fn resolve(
        stroke: &keybindings::Keystroke,
        bindings: &[keybindings::Binding],
    ) -> Option<Self> {
        match keybindings::resolve_key(stroke, &KEYBINDING_CONTEXTS, bindings) {
            keybindings::ResolveResult::Match(action) => Self::from_action(&action),
            keybindings::ResolveResult::None | keybindings::ResolveResult::Unbound => None,
        }
    }

    /// [`Self::from_key_event`] through the binding table: builds the
    /// normalized keystroke the way `buildKeystroke` does
    /// (`keybindings::keystroke_from_event`) and resolves it with
    /// [`Self::resolve`]. With `keybindings::default_bindings()` this answers
    /// exactly what [`Self::from_key_event`] does, which the tests pin.
    pub fn from_key_event_with_bindings(
        key: &KeyEvent,
        bindings: &[keybindings::Binding],
    ) -> Option<Self> {
        let stroke = keybindings::keystroke_from_event(key)?;
        Self::resolve(&stroke, bindings)
    }
}

/// What the picker hands back after an input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerOutcome {
    /// Re-render with the same committed state.
    Redraw,
    /// The `onCancel` arm ran: the preview was discarded
    /// ([`ThemePreviewMachine::cancel_preview`]); the caller decides the
    /// tail (`onCancel` callback vs `gracefulShutdown(0)`).
    Cancel,
    /// The `onThemeSelect` arm ran: the preview was saved and the
    /// committed setting is carried so the caller can persist and
    /// confirm (`Theme set to {setting}` in `theme.tsx:23`). When no
    /// preview was staged the carried value is the persisted one — the
    /// same value `savePreview` no-ops into.
    Select(String),
}

/// What a *mounted* picker did with one keystroke. Wider than
/// [`PickerOutcome`] because the toggle has a disk half: legacy writes user
/// settings **before** flipping app state (`ThemePicker.tsx:80-92`), so a
/// caller that owns the settings path set needs to know whether the write
/// happened, and whether it failed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PickerKeyOutcome {
    /// Repaint; nothing to persist.
    Redraw,
    /// `theme:toggleSyntaxHighlighting` landed: the user-settings write
    /// succeeded and the flag is now `disabled`. The caller mirrors it into
    /// its own app state (`setAppState`, `:85-91`).
    SyntaxToggled { disabled: bool },
    /// The colour module was available but the user-settings write failed.
    /// The flag is **unchanged** — legacy throws out of the handler before
    /// `setAppState`, and a TTY has to report that instead of exiting.
    SyntaxToggleFailed { message: String },
    /// The `onThemeSelect` arm ran; carries the committed setting.
    Select(String),
    /// The `onCancel` arm ran.
    Cancel,
}

/// The full picker model: the option list, the focused row, and the
/// preview machine. A pure value — no terminal, no settings writes. The
/// caller owns the side effects (persisting `theme` and
/// `syntaxHighlightingDisabled`, reading the environment, exiting).
#[derive(Clone, Debug)]
pub struct ThemePickerState {
    options: &'static [ThemeOption],
    focused: Option<usize>,
    machine: ThemePreviewMachine,
    syntax: SyntaxHighlightingState,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ThemePickerState {
    /// Build the picker as `ThemePicker` renders it: the rows for the
    /// `AUTO_THEME` gate, the focus on the persisted setting
    /// (`defaultFocusValue={themeSetting}`, `ThemePicker.tsx:212`), falling
    /// back to the first row when the setting is not in the option map
    /// (`use-select-navigation.ts:439-441`), and the preview machine seeded
    /// from that setting.
    ///
    /// The constructor also stages the focused row as the preview, because
    /// `useSelectNavigation`'s mount effect fires `onFocus` immediately
    /// (`use-select-navigation.ts:614-618`) and `ThemePicker` wires that to
    /// `setPreviewTheme` (`ThemePicker.tsx:174-180`). This is observable
    /// when the persisted setting is not one of the rows (`auto` in this
    /// build): the first row is focused and previewed, and accepting commits
    /// the first row rather than the unknown persisted value.
    ///
    /// `syntax_highlighting_disabled` is the app-state value
    /// (`useAppState(s => s.settings.syntaxHighlightingDisabled)`,
    /// `ThemePicker.tsx:73`); `color_module_reason` is
    /// `getColorModuleUnavailableReason()` (`:53`). Both are threaded
    /// rather than read here so tests never touch process state.
    pub fn new(
        current_setting: &str,
        auto_theme_enabled: bool,
        syntax_highlighting_disabled: bool,
        color_module_reason: Option<ColorModuleUnavailable>,
    ) -> Self {
        let options = theme_options(auto_theme_enabled);
        let focused = if options.is_empty() {
            None
        } else {
            Some(
                options
                    .iter()
                    .position(|option| option.value == current_setting)
                    .unwrap_or(0),
            )
        };
        let mut machine = ThemePreviewMachine::new(current_setting);
        if let Some(index) = focused {
            machine.set_preview(options[index].value);
        }
        Self {
            options,
            focused,
            machine,
            syntax: SyntaxHighlightingState::new(syntax_highlighting_disabled, color_module_reason),
        }
    }

    /// The rows the picker renders.
    pub fn options(&self) -> &'static [ThemeOption] {
        self.options
    }

    /// How many rows are always visible — `visibleOptionCount=
    /// {themeOptions.length}` (`ThemePicker.tsx:212`). No scrolling, ever.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn visible_option_count(&self) -> usize {
        self.options.len()
    }

    /// The focused row. `None` only when the option list is empty; a
    /// persisted setting outside the rows (`auto`, a hand-edited value)
    /// focuses the first row, as `createDefaultState` falls back to
    /// `optionMap.first?.value` (`use-select-navigation.ts:439-441`).
    pub fn focused(&self) -> Option<usize> {
        self.focused
    }

    /// The focused row's value, for the footer's "current" marker.
    pub fn focused_value(&self) -> Option<&'static str> {
        self.focused.map(|index| self.options[index].value)
    }

    /// The preview machine.
    pub fn machine(&self) -> &ThemePreviewMachine {
        &self.machine
    }

    /// The `ctrl+t` toggle's state (`ThemePicker.tsx:73-99`).
    pub fn syntax(&self) -> &SyntaxHighlightingState {
        &self.syntax
    }

    /// The toggle's state, mutably — the seam a mount uses to run
    /// [`SyntaxHighlightingState::toggle_and_persist`] without rebuilding the
    /// picker.
    pub fn syntax_mut(&mut self) -> &mut SyntaxHighlightingState {
        &mut self.syntax
    }

    /// Whether `syntaxHighlightingDisabled` is on.
    pub fn syntax_highlighting_disabled(&self) -> bool {
        self.syntax.disabled()
    }

    /// Whether the colour module is unavailable, and why.
    pub fn color_module_reason(&self) -> Option<ColorModuleUnavailable> {
        self.syntax.color_module_reason()
    }

    /// Move the focus by one row, **wrapping** at both ends and staging
    /// the focused row as the preview — the two halves of a `Select`
    /// navigation tick (`use-select-navigation.ts:74-83` wraps;
    /// `ThemePicker.tsx:174-180` previews on focus). No-op only when the
    /// list is empty, because [`Self::new`] always gives a non-empty list
    /// a focused row.
    pub fn move_focus(&mut self, next: bool) {
        let Some(focused) = self.focused else { return };
        let last = self.options.len() - 1;
        let target = if next {
            if focused == last { 0 } else { focused + 1 }
        } else if focused == 0 {
            last
        } else {
            focused - 1
        };
        self.focused = Some(target);
        self.machine.set_preview(self.options[target].value);
    }

    /// The `onChange` arm (`ThemePicker.tsx:183-193`): save the preview,
    /// then hand the committed value to `onThemeSelect`. When no preview
    /// was staged the save is a no-op and the persisted value is carried
    /// — the same value legacy's callback would receive by re-reading
    /// the committed setting.
    pub fn accept(&mut self) -> PickerOutcome {
        let committed = self
            .machine
            .save_preview()
            .unwrap_or_else(|| self.machine.persisted().to_owned());
        PickerOutcome::Select(committed)
    }

    /// The `onCancel` arm (`ThemePicker.tsx:199-208`): discard the
    /// preview. `skipExitHandling` decides the caller's tail — `onCancel`
    /// callback, or `gracefulShutdown(0)` — never the model.
    pub fn cancel(&mut self) -> PickerOutcome {
        self.machine.cancel_preview();
        PickerOutcome::Cancel
    }

    /// The `theme:toggleSyntaxHighlighting` arm
    /// (`ThemePicker.tsx:79-99`): flip `syntaxHighlightingDisabled` and
    /// return the new value for the caller to write to user settings and
    /// app state. **No-op returning the current value** while the colour
    /// module is unavailable — legacy guards the whole body on
    /// `colorModuleUnavailableReason === null` (`:80`).
    ///
    /// In-memory only: this is the model half of the handler. A mount that owns
    /// the settings write calls [`Self::handle_syntax_toggle`] instead, which
    /// writes first and flips second (legacy's order).
    pub fn toggle_syntax_highlighting(&mut self) -> bool {
        match self.syntax.toggle() {
            Some(disabled) => disabled,
            None => self.syntax.disabled(),
        }
    }

    /// The whole `ctrl+t` handler against a settings path set: the
    /// user-settings write (`ThemePicker.tsx:82-84`) then the app-state flip
    /// (`:85-91`). See [`SyntaxHighlightingState::toggle_and_persist`] for the
    /// three outcomes; `Ok(None)` is the module-unavailable no-op.
    pub fn handle_syntax_toggle(&mut self, paths: &SettingsPaths) -> anyhow::Result<Option<bool>> {
        self.syntax.toggle_and_persist(paths)
    }

    /// One terminal keystroke, resolved the way the `ThemePicker` keybinding
    /// context resolves it ([`PickerInput::from_key_event`]). `None` means the
    /// key is unbound and the surface keeps painting — `Select` ignores
    /// unbound keys too.
    ///
    /// The `ctrl+t` arm returns [`PickerOutcome::Redraw`] *after* the in-memory
    /// flip; a mount that wants the settings write routes the same input through
    /// [`Self::handle_syntax_toggle`].
    pub fn handle_key_event(&mut self, key: &KeyEvent) -> Option<PickerOutcome> {
        let input = PickerInput::from_key_event(key)?;
        Some(self.apply(input))
    }

    /// The mounted key path: resolve through the loaded binding table
    /// ([`PickerInput::from_key_event_with_bindings`]) and run the toggle
    /// **with** its settings write. Every other input goes through
    /// [`Self::apply`], which never touches disk, so navigation and accept
    /// cannot write `syntaxHighlightingDisabled` by accident.
    ///
    /// `None` means the key is unbound for the picker — an unknown key, a
    /// chord the user nulled, or an action another context owns. A rebind
    /// alone does not remove the old default row (the merged table keeps
    /// both), so the picker keeps answering `ctrl+t` until that row is
    /// nulled; legacy behaves the same way.
    pub fn handle_key_with_bindings(
        &mut self,
        key: &KeyEvent,
        bindings: &[keybindings::Binding],
        paths: &SettingsPaths,
    ) -> Option<PickerKeyOutcome> {
        let input = PickerInput::from_key_event_with_bindings(key, bindings)?;
        Some(match input {
            PickerInput::ToggleSyntaxHighlighting => match self.handle_syntax_toggle(paths) {
                Ok(Some(disabled)) => PickerKeyOutcome::SyntaxToggled { disabled },
                // Module unavailable: legacy's whole body is guarded, so this
                // is a repaint with no write and no flag change.
                Ok(None) => PickerKeyOutcome::Redraw,
                Err(error) => PickerKeyOutcome::SyntaxToggleFailed {
                    message: error.to_string(),
                },
            },
            other => match self.apply(other) {
                PickerOutcome::Redraw => PickerKeyOutcome::Redraw,
                PickerOutcome::Cancel => PickerKeyOutcome::Cancel,
                PickerOutcome::Select(setting) => PickerKeyOutcome::Select(setting),
            },
        })
    }

    /// Drive the model from an input. The returned outcome carries
    /// everything the caller needs for the side effects
    /// ([`PickerOutcome::Select`] carries the committed setting;
    /// [`PickerOutcome::Redraw`] after a toggle means the caller should
    /// write the new `syntaxHighlightingDisabled` — see
    /// [`Self::syntax_highlighting_disabled`]).
    pub fn apply(&mut self, input: PickerInput) -> PickerOutcome {
        match input {
            PickerInput::Next => {
                self.move_focus(true);
                PickerOutcome::Redraw
            }
            PickerInput::Previous => {
                self.move_focus(false);
                PickerOutcome::Redraw
            }
            PickerInput::Accept => self.accept(),
            PickerInput::Cancel => self.cancel(),
            PickerInput::ToggleSyntaxHighlighting => {
                self.toggle_syntax_highlighting();
                PickerOutcome::Redraw
            }
        }
    }

    /// The focus marker for a row: `" (current)"` on the focused row's
    /// value, `""` elsewhere — the same suffix the non-interactive
    /// `/theme` list appends (`commands::theme_text`), so the two surfaces
    /// mark the same row. The mark follows the **persisted** value, not
    /// the staged preview: legacy marks nothing per-row (the `Select`
    /// highlights the focused row) and the `/theme` list marks the
    /// persisted one.
    pub fn current_marker(&self, index: usize) -> &'static str {
        if self.options[index].value == self.machine.persisted() {
            " (current)"
        } else {
            ""
        }
    }

    /// The footer's syntax line (`ThemePicker.tsx:252`). Delegates to
    /// [`SyntaxHighlightingState::status_line`], which carries the four arms and
    /// their order; kept here because every render call site already holds a
    /// picker, not the toggle state.
    /// [`SyntaxHighlightingState::status_line`], which carries the four arms and
    /// their order; kept here because every existing render call site already
    /// holds a picker, not the toggle state.
    ///
    /// `syntax_theme` is `getSyntaxTheme(theme)` (`:67`): legacy renders
    /// `Syntax theme: {theme}{source} (ctrl+t to disable)` when the
    /// native `color-diff-napi` module answers. The port has no
    /// `color-diff-napi` twin, so the caller passes the already-formatted
    /// `Some("Syntax theme: …")` line — or `None` — and it wins over the
    /// enabled arm exactly as `:252` orders it. Pass the rendered theme
    /// *name* (pre-resolution `theme`, `:46` — `useTheme()`'s value),
    /// never the resolved palette name.
    pub fn syntax_status_line(
        &self,
        env_value: Option<&str>,
        syntax_theme: Option<&str>,
    ) -> String {
        self.syntax.status_line(env_value, syntax_theme)
    }

    /// [`Self::syntax_status_line`] with the resolved shortcut
    /// ([`toggle_shortcut_display`]) — the footer a mounted picker prints.
    pub fn syntax_status_line_with_shortcut(
        &self,
        shortcut: &str,
        env_value: Option<&str>,
        syntax_theme: Option<&str>,
    ) -> String {
        self.syntax
            .status_line_with_shortcut(shortcut, env_value, syntax_theme)
    }
}

// ---------------------------------------------------------------------------
// The demo patch the footer previews (ThemePicker.tsx:233-243)
// ---------------------------------------------------------------------------

/// The `demo.js` patch the picker renders through `StructuredDiff`
/// (`ThemePicker.tsx:233-243`): a constant `greet()` diff. Carried so the
/// future interactive lane renders the same bytes; the port does not
/// syntax-highlight it.
pub const DEMO_PATCH_LINES: [&str; 4] = [
    " function greet() {",
    "-  console.log(\"Hello, World!\");",
    "+  console.log(\"Hello, Claude!\");",
    " }",
];

/// The demo file path and first line (`:245-251`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEMO_FILE_PATH: &str = "demo.js";

/// The `oldStart/newStart/oldLines/newLines` quadruple (`:234-237`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEMO_PATCH_RANGE: (usize, usize, usize, usize) = (1, 1, 3, 3);

// ---------------------------------------------------------------------------
// The rendered `/theme` dialog (legacy `Pane` → `ThemePicker` → `Select`)
// ---------------------------------------------------------------------------
//
// Everything below is the *visual* contract measured from
// `.loop/parity-loop/probes/tui/theme.legacy.txt` (case `theme`, snapshots
// `theme-open` / `theme-down1`):
//
//   * `Pane` draws the content with `paddingX={2}` and the top divider spans
//     the prompt width, so every dialog line starts with two spaces;
//   * `Select` numbers the rows (`${index}.` left-padded to
//     `maxIndexWidth + 2`), puts `❯` in the two-cell pointer column of the
//     focused row, and appends ` ✔` to the row whose value is the *committed*
//     setting (`isSelected`), which is not necessarily the focused row;
//   * the preview is a `StructuredDiff` whose top and bottom borders are
//     dashed `╌` rules `columns - 4` wide, followed by the `getSyntaxTheme`
//     status line;
//   * the footer is `Enter to select · Esc to cancel`.
//
// The probe capture also shows two redraw residues (`Themee`,
// `…(ctrl+t to disable)o disable)`). They are stale cells left by Ink's line
// diffing, so the renderer emits the live strings; the tests keep the capture
// verbatim and name the residue explicitly rather than silently correcting
// the fixture.

/// The bold dialog title (`ThemePicker.tsx:194`). The captured `Themee` is
/// the title plus one stale cell — see the module note above.
pub const DIALOG_TITLE: &str = "Theme";

/// `ThemePicker.tsx:199` — the bold subtitle.
pub const DIALOG_SUBTITLE: &str = "Choose the text style that looks best with your terminal";

/// `Byline`'s two `KeyboardShortcutHint`s (`ThemePicker.tsx:300-301`).
pub const DIALOG_SELECT_HINT: &str = "Enter to select";
pub const DIALOG_CANCEL_HINT: &str = "Esc to cancel";
/// `Byline` separates the hints with ` · `.
pub const DIALOG_HINT_SEPARATOR: &str = " \u{b7} ";

/// `figures.pointer` (`ListItem.tsx`), the focus column.
pub const SELECT_POINTER: char = '\u{276f}';
/// `figures.tick` (`ListItem.tsx`), the committed-setting marker.
pub const SELECT_TICK: char = '\u{2714}';
/// The `borderStyle="dashed"` horizontal (`ThemePicker.tsx:259`).
pub const PREVIEW_RULE_CHAR: char = '\u{254c}';

/// `Pane`'s `paddingX={2}` — every dialog line's left margin.
pub const PANE_PADDING: usize = 2;

/// The gutter numbers `StructuredDiff` prints for [`DEMO_PATCH_LINES`]:
/// a context line, the `-`/`+` pair sharing the old/new line number, and the
/// trailing context line (`DEMO_PATCH_RANGE` is `1/1/3/3`).
pub const DEMO_PATCH_LINE_NUMBERS: [usize; 4] = [1, 2, 2, 3];

/// The syntax theme `getSyntaxTheme` reports for the two settings the probe
/// captured. The native module owns the full map; only these two answers were
/// measured, so nothing else is guessed here.
pub const LEGACY_SYNTAX_THEMES: [(&str, &str); 2] =
    [("dark", "Monokai Extended"), ("light", "GitHub")];

/// The captured `getSyntaxTheme(resolved_theme)` answer. `setting` must be the
/// **resolved** renderable name (`theme::Theme::name`), because legacy's
/// `useTheme()` resolves `auto` before the native module sees it.
pub fn legacy_syntax_theme_name(setting: &str) -> Option<&'static str> {
    LEGACY_SYNTAX_THEMES
        .iter()
        .find(|(name, _)| *name == setting)
        .map(|(_, syntax)| *syntax)
}

/// The `getSyntaxTheme` status arm (`ThemePicker.tsx:252`):
/// `Syntax theme: {theme} ({shortcut} to disable)`. `None` when the theme has
/// no captured native answer — the caller then falls back to
/// [`SyntaxHighlightingState::status_line_with_shortcut`]'s enabled arm.
pub fn legacy_syntax_theme_line(setting: &str, shortcut: &str) -> Option<String> {
    legacy_syntax_theme_name(setting)
        .map(|name| format!("Syntax theme: {name} ({shortcut} to disable)"))
}

/// The token classes the preview highlights. Color assignment belongs to the
/// renderer (which owns the palette); this module only splits the demo patch
/// so the same bytes can be styled without ever changing them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntaxKind {
    Plain,
    Keyword,
    Identifier,
    Function,
    Punctuation,
    StringLiteral,
}

/// One contiguous run of [`SyntaxKind`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxSpan {
    pub text: String,
    pub kind: SyntaxKind,
}

fn push_span(spans: &mut Vec<SyntaxSpan>, text: String, kind: SyntaxKind) {
    if text.is_empty() {
        return;
    }
    spans.push(SyntaxSpan { text, kind });
}

/// Split one demo-patch line into syntax spans. Concatenating the spans
/// reproduces the line byte-for-byte; only the class changes. The classifier
/// follows the shape of the sample (`function greet() {`,
/// `console.log("…")`) rather than a language grammar, which is all the four
/// fixed preview lines need.
pub fn tokenize_demo_line(line: &str) -> Vec<SyntaxSpan> {
    const KEYWORDS: [&str; 6] = ["function", "const", "let", "var", "return", "if"];
    let chars: Vec<char> = line.chars().collect();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_whitespace() {
            let start = index;
            while index < chars.len() && chars[index].is_whitespace() {
                index += 1;
            }
            push_span(
                &mut spans,
                chars[start..index].iter().collect(),
                SyntaxKind::Plain,
            );
            continue;
        }
        if ch == '"' || ch == '\'' {
            let quote = ch;
            let start = index;
            index += 1;
            while index < chars.len() {
                let current = chars[index];
                index += 1;
                if current == '\\' && index < chars.len() {
                    index += 1;
                    continue;
                }
                if current == quote {
                    break;
                }
            }
            push_span(
                &mut spans,
                chars[start..index].iter().collect(),
                SyntaxKind::StringLiteral,
            );
            continue;
        }
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            let start = index;
            while index < chars.len()
                && (chars[index].is_alphanumeric() || chars[index] == '_' || chars[index] == '$')
            {
                index += 1;
            }
            let word: String = chars[start..index].iter().collect();
            let kind = if KEYWORDS.contains(&word.as_str()) {
                SyntaxKind::Keyword
            } else if chars.get(index) == Some(&'(') {
                SyntaxKind::Function
            } else {
                SyntaxKind::Identifier
            };
            push_span(&mut spans, word, kind);
            continue;
        }
        push_span(&mut spans, ch.to_string(), SyntaxKind::Punctuation);
        index += 1;
    }
    spans
}

impl ThemePickerState {
    /// The title row: `Theme` at column 2.
    pub fn dialog_title_line(&self) -> String {
        format!("  {DIALOG_TITLE}")
    }

    /// ` ✔` when the row's value is the committed setting, `""` otherwise —
    /// `Select`'s `isSelected` marker (`ThemePicker.tsx:442` passes
    /// `defaultValue={themeSetting}`). It follows the **persisted** value, so
    /// a previewed row does not steal the tick.
    pub fn dialog_checkmark(&self, index: usize) -> &'static str {
        if self
            .options
            .get(index)
            .is_some_and(|option| option.value == self.machine.persisted())
        {
            " \u{2714}"
        } else {
            ""
        }
    }

    /// One `Select` row, including [`PANE_PADDING`]: `❯` in the pointer column
    /// of the focused row, `${index}.` left-padded to `maxIndexWidth + 2`, the
    /// label, and the committed-row tick.
    pub fn dialog_option_line(&self, index: usize) -> String {
        let Some(option) = self.options.get(index) else {
            return String::new();
        };
        let pointer = if self.focused == Some(index) {
            format!("{SELECT_POINTER} ")
        } else {
            "  ".to_owned()
        };
        // `maxIndexWidth = hideIndexes ? 0 : options.length.toString().length`
        // and `padEnd(maxIndexWidth + 2)` (`select.tsx:461-462`).
        let number_width = self.options.len().to_string().len() + 2;
        let number = format!("{}.", index + 1);
        format!(
            "  {pointer}{number:<number_width$}{label}{tick}",
            number_width = number_width,
            pointer = pointer,
            number = number,
            label = option.label,
            tick = self.dialog_checkmark(index),
        )
    }

    /// The `StructuredDiff` preview: the dashed rule, the four demo-patch
    /// lines with their `StructuredDiff` gutter, and the closing rule.
    /// `width` is the pane's content width (`columns - 4` in the capture:
    /// 96 on a 100-column terminal).
    pub fn dialog_preview_lines(&self, width: usize) -> Vec<String> {
        let rule = format!(
            "{:width$}{}",
            "",
            PREVIEW_RULE_CHAR.to_string().repeat(width),
            width = PANE_PADDING
        );
        let gutter = DEMO_PATCH_LINE_NUMBERS
            .iter()
            .copied()
            .max()
            .unwrap_or(1)
            .to_string()
            .len()
            + 1;
        let mut lines = vec![rule.clone()];
        for (number, patch) in DEMO_PATCH_LINE_NUMBERS.iter().zip(DEMO_PATCH_LINES) {
            lines.push(format!(
                "{:width$}{number:>gutter$} {patch}",
                "",
                width = PANE_PADDING,
                number = number,
                gutter = gutter,
                patch = patch,
            ));
        }
        lines.push(rule);
        lines
    }

    /// The whole dialog body in legacy's line order: title row, subtitle,
    /// blank, numbered options, blank, preview, syntax status, blank, hint.
    /// Every line carries [`PANE_PADDING`], so a caller that renders into a
    /// pane body can concatenate the result without adding its own padding.
    ///
    /// `syntax_theme_line` is the preformatted `getSyntaxTheme` arm
    /// ([`legacy_syntax_theme_line`]); `env_value` is the raw
    /// `CLAUDE_CODE_SYNTAX_HIGHLIGHT` value so the env-disabled arm stays
    /// byte-identical to [`SyntaxHighlightingState::status_line_with_shortcut`].
    pub fn dialog_lines(
        &self,
        width: usize,
        shortcut: &str,
        env_value: Option<&str>,
        syntax_theme_line: Option<&str>,
    ) -> Vec<String> {
        let mut lines = Vec::with_capacity(self.options.len() + 14);
        lines.push(self.dialog_title_line());
        lines.push(String::new());
        lines.push(format!(
            "{:width$}{DIALOG_SUBTITLE}",
            "",
            width = PANE_PADDING
        ));
        lines.push(String::new());
        for index in 0..self.options.len() {
            lines.push(self.dialog_option_line(index));
        }
        lines.push(String::new());
        lines.extend(self.dialog_preview_lines(width));
        let status = self.syntax_status_line_with_shortcut(shortcut, env_value, syntax_theme_line);
        lines.push(format!("{:width$} {status}", "", width = PANE_PADDING));
        lines.push(String::new());
        lines.push(format!(
            "{:width$}{DIALOG_SELECT_HINT}{DIALOG_HINT_SEPARATOR}{DIALOG_CANCEL_HINT}",
            "",
            width = PANE_PADDING
        ));
        lines
    }
}
















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
