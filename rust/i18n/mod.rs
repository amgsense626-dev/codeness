pub mod config;
mod formatter;
mod loader;
mod locale;
pub mod ui;

#[cfg(test)]
mod tests;

pub use formatter::LocaleFormatter;
pub use loader::TranslationLoader;
pub use locale::{Locale, LocaleDetector};

use anyhow::{Context, Result};
use std::sync::{Arc, OnceLock, RwLock};

/// Normalize a translated value for a single-line terminal surface.
///
/// Locale packs are user-editable data. Treating them as untrusted input keeps a
/// translation from emitting terminal control sequences, changing line layout,
/// or injecting explicit bidi overrides. Text is normalized to NFC first so the
/// same accented key/value compares identically whether it was authored in
/// composed or decomposed form.
pub fn normalize_translation(text: &str) -> String {
    let normalized = icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(text)
        .into_owned();
    let mut safe = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        match ch {
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => safe.push(' '),
            // C0/C1 controls include ESC, BEL, NUL and the 8-bit CSI. None of
            // them have a place in a label.
            ch if ch.is_control() => safe.push(' '),
            // Explicit bidi controls can visually reorder surrounding UI. Keep
            // natural RTL text, but never let a pack choose its own embedding.
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200b}'
            | '\u{feff}' => {}
            _ => safe.push(ch),
        }
    }
    safe
}

/// Width-aware truncation for translated text.
///
/// The value is sanitized before measurement, truncation keeps whole terminal
/// graphemes, and the ellipsis counts against `max_width`. A zero budget yields
/// an empty string; a one-column budget is the ellipsis alone.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn truncate_to_width(text: &str, max_width: usize) -> String {
    use ratatui::{style::Style, text::Span};

    let text = normalize_translation(text);
    if max_width == 0 {
        return String::new();
    }
    let span = Span::raw(text.as_str());
    if span.width() <= max_width {
        return text;
    }

    let mut kept = String::new();
    let mut used = 0usize;
    for grapheme in span.styled_graphemes(Style::default()) {
        let width = Span::raw(grapheme.symbol).width();
        if used + width >= max_width {
            break;
        }
        kept.push_str(grapheme.symbol);
        used += width;
    }
    kept.push('\u{2026}');
    kept
}

/// Where the effective UI locale came from.
///
/// The order below is also the startup precedence: an explicit flag wins over
/// an explicit environment override, which wins over the persisted setting, and
/// the system locale only fills the gap before the English default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocaleSource {
    Flag,
    Environment,
    Settings,
    System,
    Default,
    /// A locale selected at runtime by a command and persisted for next launch.
    Runtime,
}

impl LocaleSource {
    /// Stable machine-readable name. Never localized.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Environment => "environment",
            Self::Settings => "setting",
            Self::System => "system",
            Self::Default => "default",
            Self::Runtime => "runtime",
        }
    }
}

/// The effective locale and the source that supplied it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocaleResolution {
    pub locale: Locale,
    pub source: LocaleSource,
}

/// Resolve a locale from the precedence ladder without touching process state.
///
/// * `flag` is `--locale`; an invalid value is an error because the user asked
///   for a specific locale and silently choosing another would hide the typo.
/// * `env` is `CODENESS_LANG`/`CODENESS_LOCALE`; a malformed value is ignored so a
///   stray shell variable cannot stop startup.
/// * `setting` is the persisted `uiLanguage` value.
/// * `system` is `LANG`/`LC_ALL`/`LC_MESSAGES` plus platform detection.
pub fn resolve_locale_precedence(
    flag: Option<&str>,
    env: Option<&str>,
    setting: Option<Locale>,
    system: Option<Locale>,
) -> Result<LocaleResolution> {
    if let Some(raw) = flag {
        let locale = raw.parse::<Locale>().with_context(|| {
            format!(
                "unknown locale {raw:?}; supported locales: {}",
                supported_locale_codes()
            )
        })?;
        return Ok(LocaleResolution {
            locale,
            source: LocaleSource::Flag,
        });
    }
    if let Some(raw) = env {
        if let Ok(locale) = raw.parse::<Locale>() {
            return Ok(LocaleResolution {
                locale,
                source: LocaleSource::Environment,
            });
        }
    }
    if let Some(locale) = setting {
        return Ok(LocaleResolution {
            locale,
            source: LocaleSource::Settings,
        });
    }
    if let Some(locale) = system {
        return Ok(LocaleResolution {
            locale,
            source: LocaleSource::System,
        });
    }
    Ok(LocaleResolution {
        locale: Locale::English,
        source: LocaleSource::Default,
    })
}

/// Resolve using the live process environment and a prepared setting value.
pub fn resolve_locale(flag: Option<&str>, setting: Option<Locale>) -> Result<LocaleResolution> {
    let detector = LocaleDetector::new();
    let env = detector.explicit_env_value();
    resolve_locale_precedence(flag, env.as_deref(), setting, detector.detect_system())
}

/// Comma-separated supported locale codes, for diagnostics.
pub fn supported_locale_codes() -> String {
    I18n::available_locales()
        .into_iter()
        .map(|locale| locale.code())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Main i18n manager for the application
#[derive(Clone)]
pub struct I18n {
    current_locale: Arc<RwLock<Locale>>,
    translations: Arc<TranslationLoader>,
    formatter: Arc<LocaleFormatter>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl I18n {
    /// Create a new i18n instance with the system default locale
    pub fn new() -> Result<Self> {
        Self::with_locale_detection()
    }

    /// Create with automatic locale detection
    pub fn with_locale_detection() -> Result<Self> {
        let detector = LocaleDetector::new();
        let locale = detector.detect();
        Self::with_locale(locale)
    }

    /// Create with a specific locale
    pub fn with_locale(locale: Locale) -> Result<Self> {
        let translations = TranslationLoader::new().context("Failed to load translations")?;
        Ok(Self::with_loader(locale, translations))
    }

    /// Create with an already prepared loader. Useful for validated locale
    /// overlays and for focused tests that need a custom catalog.
    pub fn with_loader(locale: Locale, translations: TranslationLoader) -> Self {
        let formatter = LocaleFormatter::new(locale.clone());

        Self {
            current_locale: Arc::new(RwLock::new(locale)),
            translations: Arc::new(translations),
            formatter: Arc::new(formatter),
        }
    }

    /// Get the current locale
    pub fn current_locale(&self) -> Locale {
        *self
            .current_locale
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Set a new locale and update formatter
    pub fn set_locale(&self, locale: Locale) -> Result<()> {
        *self
            .current_locale
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = locale;
        self.formatter.set_locale(locale);
        Ok(())
    }

    /// Translate a key
    pub fn t(&self, key: &str) -> String {
        let locale = self.current_locale();
        if let Some(value) = self.non_empty_translation(locale, key) {
            return value;
        }
        if locale != Locale::English {
            if let Some(value) = self.non_empty_translation(Locale::English, key) {
                return value;
            }
        }
        normalize_translation(key)
    }

    fn non_empty_translation(&self, locale: Locale, key: &str) -> Option<String> {
        self.translations
            .get(locale, key)
            .filter(|value| !value.trim().is_empty())
    }

    /// Translate with parameter substitution
    /// Parameters are in the format {param_name}
    pub fn t_with(&self, key: &str, params: &[(&str, &str)]) -> String {
        let mut translation = self.t(key);
        for (name, value) in params {
            let placeholder = format!("{{{}}}", name);
            translation = translation.replace(&placeholder, &normalize_translation(value));
        }
        normalize_translation(&translation)
    }

    /// Translate with count-based pluralization
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn t_plural(&self, key: &str, count: usize) -> String {
        let locale = self.current_locale();
        if let Some(value) = self.plural_translation(locale, key, count) {
            return value;
        }
        if locale != Locale::English {
            if let Some(value) = self.plural_translation(Locale::English, key, count) {
                return value;
            }
        }

        normalize_translation(&key.replace("{count}", &count.to_string()))
    }

    fn plural_translation(&self, locale: Locale, key: &str, count: usize) -> Option<String> {
        let category = locale.plural_category(count);
        let category_key = format!("{key}.{}", category.as_str());
        let other_key = format!("{key}.other");
        for candidate in [category_key.as_str(), other_key.as_str(), key] {
            if let Some(value) = self.non_empty_translation(locale, candidate) {
                return Some(normalize_translation(
                    &value.replace("{count}", &count.to_string()),
                ));
            }
        }
        None
    }

    /// Translate and truncate to a terminal column budget.
    pub fn t_truncated(&self, key: &str, max_width: usize) -> String {
        truncate_to_width(&self.t(key), max_width)
    }

    /// Get the formatter for dates/times/numbers
    pub fn formatter(&self) -> &LocaleFormatter {
        &self.formatter
    }

    /// List all available locales
    pub fn available_locales() -> Vec<Locale> {
        vec![
            Locale::English,
            Locale::ChineseSimplified,
            Locale::Japanese,
            Locale::Spanish,
        ]
    }
}

impl Default for I18n {
    fn default() -> Self {
        Self::new().unwrap_or_else(|_| {
            // Ultimate fallback: English with empty translations
            Self::with_locale(Locale::English).unwrap()
        })
    }
}

struct ActiveLocale {
    i18n: I18n,
    source: LocaleSource,
}

static ACTIVE_LOCALE: OnceLock<RwLock<ActiveLocale>> = OnceLock::new();

/// Install the process-wide locale used by production surfaces.
///
/// Idempotent: the first installation wins for the life of the process. Later
/// locale changes go through [`set_active_locale`] so existing clones see the
/// new value.
pub fn install(resolution: LocaleResolution) -> Result<()> {
    let i18n = I18n::with_locale(resolution.locale)?;
    let _ = ACTIVE_LOCALE.set(RwLock::new(ActiveLocale {
        i18n,
        source: resolution.source,
    }));
    Ok(())
}

/// Resolve and install the startup locale from the CLI flag and settings.
///
/// The settings read is deliberately fail-open: an unreadable or malformed
/// settings chain leaves `setting` as `None`, and resolution continues through
/// environment, system and English instead of refusing to start.
pub fn install_startup_locale(
    flag: Option<&str>,
    settings_override: Option<&str>,
) -> Result<LocaleResolution> {
    let setting = crate::config::ui_locale_for_settings(settings_override);
    let resolution = resolve_locale(flag, setting)?;
    install(resolution)?;
    Ok(resolution)
}

/// The installed process-wide manager, if startup reached installation.
pub fn active_i18n() -> Option<I18n> {
    ACTIVE_LOCALE.get().map(|state| {
        state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .i18n
            .clone()
    })
}

pub fn active_locale() -> Option<Locale> {
    active_i18n().map(|i18n| i18n.current_locale())
}

pub fn active_source() -> Option<LocaleSource> {
    ACTIVE_LOCALE.get().map(|state| {
        state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .source
    })
}

/// Change the process-wide locale without restarting.
///
/// If startup has not installed a manager yet (as in a focused unit test), this
/// installs one so callers still observe the requested locale.
pub fn set_active_locale(locale: Locale, source: LocaleSource) -> Result<()> {
    match ACTIVE_LOCALE.get() {
        Some(state) => {
            let mut state = state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.i18n.set_locale(locale)?;
            state.source = source;
            Ok(())
        }
        None => install(LocaleResolution { locale, source }),
    }
}






















































































































































































 
