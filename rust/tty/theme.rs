//! Legacy's theme palettes (`src/utils/theme.ts`) as data, plus the read path that turns
//! the persisted `theme` setting into a colour.
//!
//! Two axes meet in this directory and must not be confused:
//!
//! * [`crate::tty::colour`] is the support **level** ladder — whether a terminal gets SGR
//!   at all and how deep (chalk's ladder, deliberately *not* `NO_COLOR`). Its
//!   `named_code` is the *encoder's own* colour→SGR table; it must never become a theme
//!   lookup, because it answers "what bytes does this colour print as", not "what colour is
//!   this role".
//! * This module is the **theme** axis — which colour a semantic role like `diffAdded` or
//!   `error` *is*, before the level is applied to it.
//!
//! # Palette data provenance
//!
//! The token strings in [`theme_corpus`] were generated from a historical `bun` capture of
//! `Object.keys(getTheme(name)).sort()` over legacy's `THEME_NAMES`, with SGR numbers from
//! chalk. The capture file and generator are not present in this checkout, and no active
//! test here replays that oracle. Treat the embedded tables as captured reference data, not
//! as a currently reproducible parity check.
//!
//! # Six palettes, seven settings — and `'auto'` is not a seventh row
//!
//! `THEME_NAMES` (`src/utils/theme.ts:91-98`) lists **six** names; that is the number of
//! palettes. The picker offers **seven** because `THEME_SETTINGS` (`:103`) prepends
//! `'auto'`, and `getTheme`'s parameter is typed `ThemeName`, so `'auto'` is outside its
//! input contract: `ThemeProvider.tsx:81` resolves
//! `activeSetting === 'auto' ? systemTheme : activeSetting` **before** `getTheme` is
//! called. Turning `'auto'` into a row of the colour table would freeze a resolution rule
//! into pixels and give a light-terminal user a dark palette with nothing to debug.
//!
//! So the two steps stay separate here: [`resolve_setting`] ports the resolution
//! (`src/utils/systemTheme.ts:42-47`), and [`theme_for_name`] ports `getTheme`'s switch
//! including its `default:` arm (`theme.ts:610-611`), which is a *safety* arm, not the
//! live `'auto'` path — historical capture data records the default arm separately.
//!
//! # What `'auto'` resolves to on this port, and the gap
//!
//! [`system_theme_name`] ports `getSystemThemeName`'s seed path only: `$COLORFGBG`, and
//! legacy's own `'dark'` fallback when that is absent or unparseable
//! (`systemTheme.ts:24-29`, `:104-118`). Legacy then *updates* the cached value over OSC 11
//! via a watcher; this port has no OSC 11 round-trip. A light-terminal user who has
//! `auto` and no `COLORFGBG` therefore sees the dark palette permanently, where legacy
//! would switch once the query answers. See `## Handoff` in
//! `.loop/r62-lanes/THEME-NOTES.md` — that is a named parity gap, not a silent alias.

use ratatui::style::{Color, Style};
use std::{collections::HashMap, sync::Arc};

type Overrides = HashMap<String, HashMap<String, Color>>;

include!("theme_corpus.rs");

/// The name legacy's `getTheme` `default:` arm renders (`theme.ts:610-611`).
pub const DEFAULT_THEME: &str = "dark";

/// `THEME_SETTINGS` (`src/utils/theme.ts:103`): `'auto'` prepended to
/// [`THEME_NAMES`]. This is the setting vocabulary — what a persisted `theme`
/// value is allowed to spell — while [`THEME_NAMES`] is the renderable subset.
/// `/theme`'s own picker list is `commands::THEME_OPTIONS`, which carries the
/// same seven names with labels. The setting list includes `auto`, while the renderable
/// palette names do not.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const THEME_SETTINGS: [&str; 7] = [
    "auto",
    "dark",
    "light",
    "light-daltonized",
    "dark-daltonized",
    "light-ansi",
    "dark-ansi",
];

/// Every setting an **extended** `/theme` selector may offer: `auto` followed by
/// every renderable palette — the legacy six, then the extended table.
///
/// `commands::THEME_OPTIONS` is the command surface and is outside this module's
/// edit scope, so it still lists only the legacy seven. This function is the
/// API that picker should consume: once it is wired, a user can select
/// `solarized-dark` or `nord` and the setter writes a value [`resolve_setting`]
/// already reads. Until then the extended names are still *reachable* — a
/// persisted value resolves and [`Theme::from_name`] renders it — they simply
/// have no row in the interactive picker.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn selectable_theme_settings() -> Vec<&'static str> {
    let mut settings =
        Vec::with_capacity(1 + crate::tty::theme_extended::EXTENDED_THEME_NAMES.len());
    settings.push("auto");
    settings.extend_from_slice(crate::tty::theme_extended::EXTENDED_THEME_NAMES);
    settings
}

/// A human label for a [`selectable_theme_settings`] value, for a `/theme`
/// picker row. Unknown values get a generic label so a future palette cannot
/// become unreachable merely by lacking a label here; the settings list is the
/// source of truth for which names exist.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn selectable_theme_label(name: &str) -> &'static str {
    match name {
        "auto" => "Auto (match terminal)",
        "dark" => "Dark mode",
        "light" => "Light mode",
        "dark-daltonized" => "Dark mode (colorblind-friendly)",
        "light-daltonized" => "Light mode (colorblind-friendly)",
        "dark-ansi" => "Dark mode (ANSI colors only)",
        "light-ansi" => "Light mode (ANSI colors only)",
        "solarized-dark" => "Solarized Dark",
        "solarized-light" => "Solarized Light",
        "nord" => "Nord",
        "eye-care" => "Eye Care",
        "high-contrast-dark" => "High Contrast Dark",
        "high-contrast-light" => "High Contrast Light",
        _ => "Theme",
    }
}

/// The rows an extended picker renders: `(setting, label)` in selector order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn selectable_themes() -> Vec<(&'static str, &'static str)> {
    selectable_theme_settings()
        .into_iter()
        .map(|name| (name, selectable_theme_label(name)))
        .collect()
}

/// A terminal's own dark/light answer — the value `'auto'` follows. Both arms are renderable
/// [`THEME_NAMES`], which is why the resolution step can return a name directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemTheme {
    Dark,
    Light,
}

impl SystemTheme {
    /// The renderable theme name this answer selects.
    pub fn theme_name(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

/// Port of `getSystemThemeName` (`src/utils/systemTheme.ts:24-29`) **seed path only**:
/// `detectFromColorFgBg() ?? 'dark'`.
///
/// `$COLORFGBG` is `fg;bg` (or `fg;other;bg`) with ANSI indices; the rxvt convention
/// legacy documents is bg `0-6` or `8` dark, bg `7` and `9-15` light. The OSC 11 watcher
/// that later refines this value is NOT ported — see this module's header and `## Handoff`.
/// Cached like legacy's module-level `cachedSystemTheme`, because the environment does not
/// change mid-session and a per-render read would make `'auto'` flicker.
pub fn system_theme_name() -> SystemTheme {
    static SYSTEM: std::sync::OnceLock<SystemTheme> = std::sync::OnceLock::new();
    *SYSTEM.get_or_init(|| {
        detect_system_theme(
            std::env::var("COLORFGBG")
                .ok()
                .as_deref()
                .unwrap_or_default(),
        )
    })
}

/// The pure half of [`system_theme_name`], so the rule is testable without mutating
/// process environment: `detectFromColorFgBg` (`systemTheme.ts:104-118`) plus its `'dark'`
/// fallback.
pub fn detect_system_theme(colorfgbg: &str) -> SystemTheme {
    let Some(bg) = parse_colorfgbg_bg(colorfgbg) else {
        return SystemTheme::Dark;
    };
    if bg <= 6 || bg == 8 {
        SystemTheme::Dark
    } else {
        SystemTheme::Light
    }
}

/// The trailing field of `$COLORFGBG` as an ANSI index, or `None` where legacy bails:
/// unset, empty, non-integer, negative, or above 15.
fn parse_colorfgbg_bg(value: &str) -> Option<u8> {
    let last = value.split(';').next_back()?.trim();
    if last.is_empty() {
        return None;
    }
    // legacy's `Number(bg)` accepts a decimal with an optional sign and rejects anything
    // else, then `Number.isInteger` plus the 0..15 range. `-0` parses to 0 → dark.
    let number: f64 = last.parse().ok()?;
    if number.fract() != 0.0 || !(0.0..=15.0).contains(&number) {
        return None;
    }
    Some(number as u8)
}

/// Resolve a persisted `theme` **setting** to a renderable theme **name**, porting
/// `resolveThemeSetting` (`src/utils/systemTheme.ts:42-47`) and `ThemeProvider.tsx:81`:
/// `'auto'` follows the terminal, every other value is itself a name.
///
/// A value outside the seven settings and the extended names — hand-edited, or written by a
/// future legacy version — falls back to legacy's safety arm ([`DEFAULT_THEME`]) rather than
/// resolving to nothing, so a corrupt setting cannot leave the renderer colourless.
pub fn resolve_setting(setting: &str) -> &'static str {
    match setting {
        "auto" => system_theme_name().theme_name(),
        other => theme_for_name(other),
    }
}

/// `getTheme`'s switch (`src/utils/theme.ts:598-613`): the five non-default cases map
/// one-to-one, and the legacy fallback — including `'dark'`, which is why `darkTheme` is the
/// `default:` arm and not a case — resolves to [`DEFAULT_THEME`]. Total by construction; the
/// result is always a name with a palette.
///
/// The extended palettes live in [`crate::tty::theme_extended`]. They are reached through
/// this same function rather than a second resolver, so a persisted `solarized-dark` (or a
/// `themeOverrides` key) resolves to a palette instead of silently collapsing to `dark`.
/// `extended_theme_for_name` is total over the legacy names and its own names, with the same
/// `dark` fallback, so it can stand in for the switch above without changing any legacy arm.
pub fn theme_for_name(name: &str) -> &'static str {
    crate::tty::theme_extended::extended_theme_for_name(name)
}

/// The palette for a renderable theme name, or `None` if `name` is not one of
/// [`THEME_NAMES`] or the extended names.
pub fn palette(name: &str) -> Option<Palette> {
    PALETTES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, table)| *table)
        .or_else(|| crate::tty::theme_extended::extended_palette(name))
}

/// Index of a colour-token key within a palette. [`TOKEN_KEYS`] is the capture's own sorted
/// order, so a binary search is valid and a `Palette` row indexes against it.
fn locate(token: &str) -> Option<usize> {
    TOKEN_KEYS.binary_search(&token).ok()
}

/// A resolved theme: a renderable palette, the setting that selected it, and how.
///
/// This is the read-once object. Legacy holds the setting in React context for the life of
/// the session; this port builds its renderer once per session, so resolving here is what
/// turns the setter's promise — *takes effect on the next session* — into behaviour instead
/// of prose.
#[derive(Clone, Debug)]
pub struct Theme {
    /// The raw persisted setting, `"auto"` when nothing was ever configured.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub setting: String,
    /// The renderable name [`Self::setting`] resolved to.
    pub name: &'static str,
    overrides: Option<Arc<Overrides>>,
}

impl Default for Theme {
    /// No config file, no `theme` key, or an unreadable one: the setting is absent, which
    /// is `'auto'`, which resolves normally — see [`Self::from_settings`].
    fn default() -> Self {
        Self::new("auto")
    }
}

impl Theme {
    /// Run one setting value through the full live chain: [`resolve_setting`] then the
    /// palette. `'auto'` here means "follow the terminal", NOT "dark".
    pub fn new(setting: &str) -> Self {
        Self {
            setting: setting.to_owned(),
            name: resolve_setting(setting),
            overrides: None,
        }
    }

    /// Build directly from a renderable name, skipping resolution, for callers that already
    /// hold a `ThemeName`.
    pub fn from_name(name: &str) -> Self {
        Self {
            setting: name.to_owned(),
            name: theme_for_name(name),
            overrides: None,
        }
    }

    /// Read the persisted `theme` setting **once** and resolve it.
    ///
    /// The same document the `/theme` setter writes: `config.json` under
    /// [`crate::config::codeness_home`] — `$CODENESS_CONFIG_DIR`, else `~/.codeness`.
    /// The key is read exactly as `commands.rs`'s private
    /// `config_string("theme")` reads it: a JSON string member named `theme`, anything else
    /// treated as unset (which is `'auto'`). So a theme set with `/theme` is what the next
    /// session resolves, and a hand-edited `"theme": 5` cannot wedge the renderer.
    pub fn from_settings() -> Self {
        crate::config::codeness_home()
            .map(|dir| Self::from_config_path(&dir.join("config.json")))
            .unwrap_or_default()
    }

    fn from_config_path(path: &std::path::Path) -> Self {
        let config = read_theme_config(path).unwrap_or_default();
        Self::from_config(&config)
    }

    fn from_config(config: &serde_json::Value) -> Self {
        let mut theme = Self::new(config["theme"].as_str().unwrap_or("auto"));
        let mut overrides = Overrides::new();
        if let Some(palettes) = config["themeOverrides"].as_object() {
            for (name, roles) in palettes {
                let Some(roles) = roles.as_object() else {
                    continue;
                };
                if palette(name).is_none() {
                    continue;
                }
                let mut colors = HashMap::new();
                for (role, value) in roles {
                    if locate(role).is_none()
                        && !matches!(
                            role.as_str(),
                            "syntaxKeyword" | "syntaxFunction" | "syntaxString"
                        )
                    {
                        continue;
                    }
                    if let Some(color) = value.as_str().and_then(parse_override) {
                        colors.insert(role.clone(), color);
                    }
                }
                if !colors.is_empty() {
                    overrides.insert(name.clone(), colors);
                }
            }
        }
        if !overrides.is_empty() {
            theme.overrides = Some(Arc::new(overrides));
        }
        theme
    }

    pub(crate) fn with_setting(&self, setting: &str) -> Self {
        Self {
            overrides: self.overrides.clone(),
            ..Self::new(setting)
        }
    }

    /// Legacy's **raw** string spelling for a colour token (`'rgb(0,204,204)'`,
    /// `'ansi:magenta'`), or `None` for a key the palettes do not carry.
    ///
    /// This answers "what does the embedded `getTheme(name)[token]` table contain". It is
    /// deliberately **not** the paint path — [`Self::color`] is. A token can legitimately
    /// differ between the two (the default RGB themes pair their own surfaces in
    /// `themes::default_colors`, and `syntax*`/`subtle` have semantic aliases), so UI code
    /// must ask [`Self::color`], never parse this string itself.
    pub fn token(&self, token: &str) -> Option<&'static str> {
        let table = palette(self.name)?;
        locate(token).map(|index| table[index].1)
    }

    /// The render colour before terminal depth is applied.
    ///
    /// # One resolution order
    ///
    /// Every lookup — picker, transcript, diff, dialogs — walks this exact chain, so a
    /// token cannot mean one colour here and another colour at a render site:
    ///
    /// 1. `themeOverrides[self.name][token]` (user configuration always wins),
    /// 2. `resolve_raw`'s semantic aliases (`syntax*` → the matching role, `subtle` → the
    ///    neutral grey),
    /// 3. the paired RGB defaults in `themes::default_colors` for `dark`/`light`,
    /// 4. the legacy corpus spelling through [`Self::token`] and [`parse_color`].
    ///
    /// Surface tokens then pass through `separate_surface`, which keeps a bubble or code
    /// block at least [`MIN_SURFACE_CONTRAST`] away from the theme's own `background`. The
    /// adjustment is derived from the resolved theme colours rather than a fixed per-theme
    /// colour, and a `themeOverrides` value is returned verbatim (the user asked for it), so
    /// every surface stays configurable.
    pub fn color(&self, token: &str) -> Option<Color> {
        let color = self.resolve_raw(token)?;
        let overridden = self
            .overrides
            .as_ref()
            .and_then(|map| map.get(self.name))
            .is_some_and(|roles| roles.contains_key(token));
        if !overridden && is_surface_token(token) {
            if let Some(background) = self.resolve_raw("background") {
                return Some(separate_surface(background, color));
            }
        }
        Some(color)
    }

    /// Steps 1-4 of [`Self::color`] without the surface-separation pass. Kept private so
    /// the only public door is `color()`: a caller cannot accidentally bypass the surface
    /// rule by reaching for an intermediate.
    fn resolve_raw(&self, token: &str) -> Option<Color> {
        if let Some(color) = self
            .overrides
            .as_ref()
            .and_then(|map| map.get(self.name))
            .and_then(|roles| roles.get(token))
        {
            return Some(*color);
        }
        match (token, self.name) {
            ("syntaxKeyword", _) => return self.resolve_raw("permission"),
            ("syntaxFunction", _) => return self.resolve_raw("suggestion"),
            ("syntaxString", _) => return self.resolve_raw("success"),
            ("subtle", "dark" | "dark-daltonized") => return Some(Color::Rgb(138, 138, 138)),
            ("subtle", "light" | "light-daltonized") => return Some(Color::Rgb(108, 108, 108)),
            _ => {}
        }
        if let Some(color) = crate::themes::default_colors::color(self.name, token) {
            return Some(color);
        }
        self.token(token).and_then(parse_color)
    }

    pub(super) fn shares_palette(&self, other: &Self) -> bool {
        self.name == other.name
            && match (&self.overrides, &other.overrides) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }

    pub(crate) fn surface_style(&self) -> Style {
        let bg = if matches!(self.name, "dark" | "light")
            || crate::tty::theme_extended::is_extended_theme(self.name)
        {
            // The extended palettes carry their own `background`; the four legacy
            // non-`dark`/`light` palettes keep the ANSI black/white fallback because their
            // corpus `background` is a syntax accent (`rgb(0,153,153)`), not a surface.
            self.color("background").unwrap_or(Color::Reset)
        } else if self.name.starts_with("light") {
            Color::White
        } else {
            Color::Black
        };
        self.style("text").unwrap_or_default().bg(bg)
    }

    /// A [`Style`] carrying only this token's foreground, so render sites do not each
    /// re-derive `Style::default().fg(..)`. `None` when the token is unknown, which lets a
    /// call site keep its current behaviour instead of inventing a colour.
    pub fn style(&self, token: &str) -> Option<Style> {
        self.color(token).map(|color| Style::default().fg(color))
    }

    /// The foreground to paint on top of `background`, preferring the theme's
    /// own `text` when it is legible there.
    ///
    /// Semantic diff surfaces (`diffAdded`/`diffRemoved`) are chosen for their
    /// hue, not their luminance, and several extended palettes pair a mid-tone
    /// text with a mid-tone tint. Painting `text` verbatim left added/removed
    /// lines as low as 1.5:1. When the theme's text fails
    /// [`MIN_DIFF_TEXT_CONTRAST`], fall back to whichever of black/white reads
    /// better on that surface. ANSI themes keep their named `text` because the
    /// terminal owns both colours and this cannot measure them.
    pub(crate) fn readable_foreground_on(&self, background: Color) -> Color {
        let text = self.color("text").unwrap_or(Color::Reset);
        let Some(background_luminance) = relative_luminance(background) else {
            return text;
        };
        let Some(text_luminance) = relative_luminance(text) else {
            return text;
        };
        if contrast_ratio(text_luminance, background_luminance) >= MIN_DIFF_TEXT_CONTRAST {
            return text;
        }
        let black = contrast_ratio(0.0, background_luminance);
        let white = contrast_ratio(1.0, background_luminance);
        if black >= white {
            Color::Rgb(0, 0, 0)
        } else {
            Color::Rgb(255, 255, 255)
        }
    }
}

/// Read the user-editable theme settings through the shared public-config
/// reader. Missing, oversized, unreadable, and malformed documents all keep
/// the renderer's existing default-theme fallback.
fn read_theme_config(path: &std::path::Path) -> Option<serde_json::Value> {
    let bytes = crate::config::read_public_config_bytes(path)
        .ok()
        .flatten()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod settings_read_bounds_tests {
    use super::{Theme, read_theme_config};

    #[test]
    fn theme_settings_keep_valid_config_and_default_for_missing_or_malformed_files() {
        let directory = tempfile::tempdir().expect("create theme settings fixture");
        let path = directory.path().join("config.json");

        assert!(read_theme_config(&path).is_none());
        std::fs::write(&path, r#"{"theme":"light"}"#).expect("write valid theme config");
        assert_eq!(Theme::from_config_path(&path).setting, "light");

        std::fs::write(&path, b"not json").expect("write malformed theme config");
        assert!(read_theme_config(&path).is_none());
        assert_eq!(Theme::from_config_path(&path).setting, "auto");
    }

    #[test]
    fn oversized_theme_config_keeps_the_default_fallback_without_loading_it() {
        let directory = tempfile::tempdir().expect("create oversized theme fixture");
        let path = directory.path().join("config.json");
        let file = std::fs::File::create(&path).expect("create sparse config");
        file.set_len(crate::config::MAX_PUBLIC_CONFIG_BYTES + 1)
            .expect("make config exceed public-config limit");

        assert!(read_theme_config(&path).is_none());
        assert_eq!(Theme::from_config_path(&path).setting, "auto");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("oversized config remains")
                .len(),
            crate::config::MAX_PUBLIC_CONFIG_BYTES + 1
        );
    }
}

/// Minimum perceptual separation between a surface token (code block, user bubble) and the
/// theme's `background`. The legacy light palette sinks below it: its
/// `bashMessageBackgroundColor` is `rgb(250,245,250)` on a `#FAFAF8` field.
pub const MIN_SURFACE_CONTRAST: f64 = 1.2;

/// Minimum contrast for text painted on a semantic diff surface. This is WCAG
/// AA for normal-size text; the plain `text` token is kept whenever it already
/// clears the bar, so only the extended palettes that ship a low-contrast
/// pairing are corrected.
pub const MIN_DIFF_TEXT_CONTRAST: f64 = 4.5;

/// Tokens painted *behind* text. They are the only ones that must stay visibly distinct
/// from `background`; a foreground token deliberately sits close to it.
const SURFACE_TOKENS: [&str; 6] = [
    "bashMessageBackgroundColor",
    "memoryBackgroundColor",
    "messageActionsBackground",
    "selectionBg",
    "userMessageBackground",
    "userMessageBackgroundHover",
];

fn is_surface_token(token: &str) -> bool {
    SURFACE_TOKENS.contains(&token)
}

/// WCAG relative luminance, or `None` for a named ANSI colour whose RGB a terminal decides.
fn relative_luminance(color: Color) -> Option<f64> {
    let Color::Rgb(red, green, blue) = color else {
        return None;
    };
    let linear = |channel: u8| {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    Some(0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue))
}

fn contrast_ratio(first: f64, second: f64) -> f64 {
    (first.max(second) + 0.05) / (first.min(second) + 0.05)
}

fn blend(from: Color, to: Color, amount: f64) -> Color {
    let (Color::Rgb(fr, fg, fb), Color::Rgb(tr, tg, tb)) = (from, to) else {
        return from;
    };
    let mix = |a: u8, b: u8| {
        (f64::from(a) + (f64::from(b) - f64::from(a)) * amount)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color::Rgb(mix(fr, tr), mix(fg, tg), mix(fb, tb))
}

/// Move `surface` just far enough toward black or white to reach
/// [`MIN_SURFACE_CONTRAST`], preserving its hue on the way. Themes whose surface already
/// clears the bar (every current dark palette) are returned unchanged, as are ANSI
/// surfaces, whose RGB is the terminal's to choose.
fn separate_surface(background: Color, surface: Color) -> Color {
    let (Some(background_luminance), Some(surface_luminance)) =
        (relative_luminance(background), relative_luminance(surface))
    else {
        return surface;
    };
    if contrast_ratio(background_luminance, surface_luminance) >= MIN_SURFACE_CONTRAST {
        return surface;
    }
    let toward = if background_luminance >= 0.5 {
        Color::Rgb(0, 0, 0)
    } else {
        Color::Rgb(255, 255, 255)
    };
    // Smallest blend that clears the threshold, with rounding headroom: the final u8
    // channels can only move the ratio by a fraction of a percent.
    let (mut low, mut high) = (0.0_f64, 1.0_f64);
    for _ in 0..24 {
        let middle = (low + high) / 2.0;
        let candidate = blend(surface, toward, middle);
        let reaches = relative_luminance(candidate).is_some_and(|luminance| {
            contrast_ratio(background_luminance, luminance) >= MIN_SURFACE_CONTRAST + 0.001
        });
        if reaches {
            high = middle;
        } else {
            low = middle;
        }
    }
    blend(surface, toward, high)
}

/// Overrides accept exactly six ASCII hex digits or a named ANSI color.
fn parse_override(value: &str) -> Option<Color> {
    if let Some(name) = value.strip_prefix("ansi:") {
        return ansi_color(name);
    }
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
    Some(Color::Rgb(r, g, b))
}

// # The paint decision, in one call
//
// Everything above answers "what colour *is* this role" as data. This is where the
// renderer actually asks — and it is deliberately the only place the two concerns meet.
//
// There is intentionally **no** `style_of(token)` convenience that reaches for the
// process theme itself. The first version of this seam had one, and the dialog used it
// row by row, which meant (a) a render resolved the setting repeatedly for an answer
// that cannot change mid-session and (b) the palette a row painted was invisible in the
// function's own signature. Every non-state caller now resolves [`current`] ONCE into a
// local and threads a `&Theme`, exactly as `InteractiveState::open` threads it into the
// state — so the palette in force is always an argument, never a global a reader has to
// go and find.

/// The palette shared by sessions and dialogs without their own state.
pub fn current() -> Theme {
    process_theme().read().clone()
}

pub(crate) fn set_current(theme: &Theme) {
    *process_theme().write() = theme.clone();
}

fn process_theme() -> &'static parking_lot::RwLock<Theme> {
    static PROCESS: std::sync::OnceLock<parking_lot::RwLock<Theme>> = std::sync::OnceLock::new();
    PROCESS.get_or_init(|| parking_lot::RwLock::new(Theme::from_settings()))
}

/// Parse legacy's colour spelling into a ratatui [`Color`].
///
/// * `rgb(r,g,b)` → [`Color::Rgb`]. Surrounding whitespace is accepted because legacy
///   spells it **both** ways: `rgb(175,135,255)` for most tokens, `rgb(55, 55, 55)` for the
///   background-ish ones (`theme.ts:488-492`). Both spellings are preserved verbatim in the
///   corpus from the historical capture and normalised only here.
/// * `ansi:<name>` → the named colour matching the SGR mapping recorded in [`ANSI_SGR`].
/// * Anything else → `None`: no colour, rather than a guessed one.
pub fn parse_color(value: &str) -> Option<Color> {
    if let Some(rest) = value.strip_prefix("ansi:") {
        return ansi_color(rest);
    }
    let inner = value.strip_prefix("rgb(")?.strip_suffix(')')?;
    let mut parts = inner.split(',').map(str::trim);
    Some(Color::Rgb(
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ))
}

/// The `ansi:<name>` → [`Color`] mapping. Ratatui's names are offset from chalk's by a row
/// of the palette: chalk's `white` is SGR **37**, which ratatui calls `Gray`, and chalk's
/// `whiteBright` is **97**, which ratatui calls `White`. Mapping by English similarity would
/// print the wrong number, so each arm below is the colour whose SGR — as
/// [`crate::tty::colour`] will actually encode it — matches the historical chalk mapping
/// recorded in [`ANSI_SGR`].
fn ansi_color(name: &str) -> Option<Color> {
    Some(match name {
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "white" => Color::Gray,
        "blackBright" | "gray" | "grey" => Color::DarkGray,
        "redBright" => Color::LightRed,
        "greenBright" => Color::LightGreen,
        "yellowBright" => Color::LightYellow,
        "blueBright" => Color::LightBlue,
        "magentaBright" => Color::LightMagenta,
        "cyanBright" => Color::LightCyan,
        "whiteBright" => Color::White,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// `themeColorToAnsi` (`src/utils/theme.ts:615-639`)
//
// Legacy's one consumer is the `/stats` cost chart (`components/Stats.tsx:969`
// feeds `themeColorToAnsi(theme.…)` to `asciichart.plot`), which needs the
// colour as a raw SGR *prefix* to paint plot characters with. The chart half
// is not ported, but the conversion is a pure string function of the theme
// corpus, so it ports and pins here rather than with the chart.
// ---------------------------------------------------------------------------

/// `themeColorToAnsi` (`src/utils/theme.ts:626-639`): the SGR prefix that paints
/// text in this theme colour, or legacy's magenta fallback for anything that is
/// not an `rgb(...)` spelling.
///
/// Two legacy decisions are reproduced exactly:
///
/// * **Apple Terminal is forced to 256 colours** (`theme.ts:617-620`) — the
///   chart chalk instance is built with `level: 2` regardless of what
///   `supports-color` detected, so a piped Apple Terminal run still emits
///   escapes. Every other terminal uses the ambient chalk level, which is
///   [`crate::tty::colour::level`]'s own detector.
/// * **`ansi:` tokens fall back to magenta** — legacy's regex only matches
///   `rgb(...)`, so a palette token like `dark-ansi.text` (`ansi:whiteBright`)
///   converts to the same byte string the fallback produces, not to its named
///   colour. That lossiness is legacy's.
///
/// Correctly absent from production callers by design: legacy's only consumer
/// is the unported `/stats` asciichart (`src/components/Stats.tsx:969`), so
/// this stays as the pinned port of `src/utils/theme.ts:626-639` until the
/// chart lands — not dead code to remove.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn theme_color_to_ansi(theme_color: &str) -> String {
    let level = if env_terminal_is_apple_terminal() {
        crate::tty::colour::LEVEL_256
    } else {
        crate::tty::colour::level()
    };
    theme_color_to_ansi_at(level, theme_color)
}

/// [`theme_color_to_ansi`] with the chalk level supplied, so the level ladder
/// itself is testable without mutating the process environment: legacy's
/// `chalkForChart.rgb(r, g, b)('X').slice(0, indexOf('X'))` is exactly the
/// opening sequence [`crate::tty::colour::encode`] emits for a foreground
/// [`Color::Rgb`] at that level, and an empty string at level 0 (chalk emits no
/// escapes there, so legacy's slice is empty too).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn theme_color_to_ansi_at(level: i8, theme_color: &str) -> String {
    match parse_rgb_token(theme_color) {
        Some((red, green, blue)) => crate::tty::colour::encode(
            level,
            ratatui::style::Style::default().fg(ratatui::style::Color::Rgb(red, green, blue)),
        )
        .unwrap_or_default(),
        // `theme.ts:638`: "Fallback to magenta if parsing fails".
        None => "\u{1b}[35m".to_owned(),
    }
}

/// The `rgb` half of legacy's regex, spelled out: `/rgb\(\s?(\d+),\s?(\d+),
/// \s?(\d+)\s?\)/` searched anywhere in the input, first match wins.
///
/// The optional `\s?` is JS `\s`, not ASCII space — both palette spellings
/// legacy uses (`rgb(175,135,255)` and `rgb(55, 55, 55)`, `theme.ts:441` and
/// `:488`) match, while a space *before* a comma does not, because the regex
/// puts `\s?` only after `(`, after each `,`, and before `)`.
///
/// Divergence from legacy: this implementation clamps channels beyond a byte.
/// legacy's `parseInt` passes channels above 255 straight into the escape
/// (`\x1b[38;2;300;…`), which ratatui's `u8` channels cannot express; this port
/// clamps. Unreachable from the palettes themselves — every corpus value is
/// 0-255 — and the clamp only changes bytes for inputs legacy itself would
/// render as terminal garbage.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_rgb_token(value: &str) -> Option<(u8, u8, u8)> {
    let chars: Vec<char> = value.chars().collect();
    // Search candidates in char space: the marker is ASCII, so a char-window
    // compare is the regex's "first match anywhere" without a byte↔char
    // conversion.
    'candidate: for start in 0..chars.len().saturating_sub(3) {
        if chars[start..start + 4] != ['r', 'g', 'b', '('] {
            continue;
        }
        let mut i = start + 4;
        let mut channels = [0u64; 3];
        for (channel, slot) in channels.iter_mut().enumerate() {
            if channel > 0 {
                match chars.get(i) {
                    Some(',') => i += 1,
                    _ => continue 'candidate,
                }
            }
            if chars.get(i).is_some_and(|c| is_js_whitespace(*c)) {
                i += 1;
            }
            let first_digit = i;
            while chars.get(i).is_some_and(char::is_ascii_digit) {
                i += 1;
            }
            if i == first_digit {
                continue 'candidate;
            }
            let mut number: u64 = 0;
            for digit in &chars[first_digit..i] {
                number = number
                    .saturating_mul(10)
                    .saturating_add(digit.to_digit(10).unwrap() as u64);
            }
            *slot = number;
        }
        if chars.get(i).is_some_and(|c| is_js_whitespace(*c)) {
            i += 1;
        }
        if chars.get(i) == Some(&')') {
            let [red, green, blue] = channels;
            return Some((
                red.min(255) as u8,
                green.min(255) as u8,
                blue.min(255) as u8,
            ));
        }
    }
    None
}

/// JS `\s` (`ECMAScript WhiteSpace ∪ LineTerminator`), the class legacy's
/// `\s?` matches. `stripTrailingWhitespace`'s round-81 enumeration of the same
/// class is the precedent (`ROUND81_EVIDENCE.md`, "spelled out as ECMAScript
/// `\s`").
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_js_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `env.terminal === 'Apple_Terminal'` (`theme.ts:618`), where `env.terminal`
/// is `detectTerminal()` (`src/utils/env.ts:143-191`).
///
/// The answer only depends on the chain **up to `TERM_PROGRAM`**: every branch
/// before it returns a name that is not `Apple_Terminal`, and every branch
/// after it (`TMUX`, `STY`, the Linux terminal variables) only runs when
/// `TERM_PROGRAM` is unset, which also answers "not Apple Terminal". So this
/// ports the prefix chain and stops there.
///
/// No production caller beyond [`theme_color_to_ansi`] above, which is itself
/// kept for the unported `/stats` chart (`src/components/Stats.tsx:969`);
/// legacy anchor `src/utils/theme.ts:618` (`env.terminal === 'Apple_Terminal'`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn env_terminal_is_apple_terminal() -> bool {
    terminal_name_is_apple(&|key| std::env::var(key).ok())
}

/// The pure half of [`env_terminal_is_apple_terminal`], over an env lookup, so
/// the branch order is testable without touching the process environment (the
/// `OnceLock` in [`crate::tty::colour::level`] samples `TERM_PROGRAM` too, and
/// a test that mutated it could race that init).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn terminal_name_is_apple(env_get: &dyn Fn(&str) -> Option<String>) -> bool {
    // env.ts:144 — `if (process.env.CURSOR_TRACE_ID) return 'cursor'`.
    if env_get("CURSOR_TRACE_ID").is_some() {
        return false;
    }
    // env.ts:146-154 — Cursor/Windsurf/Antigravity under WSL via the askpass path.
    if let Some(askpass) = env_get("VSCODE_GIT_ASKPASS_MAIN") {
        if askpass.contains("cursor")
            || askpass.contains("windsurf")
            || askpass.contains("antigravity")
        {
            return false;
        }
    }
    // env.ts:155-164 — bundle-id detection: vscodium, windsurf, Android Studio,
    // then the JetBrains list.
    if let Some(bundle) = env_get("__CFBundleIdentifier") {
        let bundle = bundle.to_lowercase();
        if bundle.contains("vscodium")
            || bundle.contains("windsurf")
            || bundle.contains("com.google.android.studio")
            || JETBRAINS_IDES.iter().any(|ide| bundle.contains(ide))
        {
            return false;
        }
    }
    // env.ts:166-169 — desktop Visual Studio, not VS Code.
    if env_get("VisualStudioVersion").is_some() {
        return false;
    }
    // env.ts:172-178 — JetBrains-JediTerm.
    if env_get("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm") {
        return false;
    }
    // env.ts:182-187 — TERM checks that outrank TERM_PROGRAM.
    if let Some(term) = env_get("TERM") {
        if term == "xterm-ghostty" || term.contains("kitty") {
            return false;
        }
    }
    // env.ts:189-191 — `return process.env.TERM_PROGRAM`.
    env_get("TERM_PROGRAM").as_deref() == Some("Apple_Terminal")
}

/// `JETBRAINS_IDES` (`src/utils/env.ts:123-140`), in file order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const JETBRAINS_IDES: [&str; 16] = [
    "pycharm",
    "intellij",
    "webstorm",
    "phpstorm",
    "rubymine",
    "clion",
    "goland",
    "rider",
    "datagrip",
    "appcode",
    "dataspell",
    "aqua",
    "gateway",
    "fleet",
    "jetbrains",
    "androidstudio",
];
