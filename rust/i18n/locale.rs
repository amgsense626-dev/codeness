use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// CLDR cardinal plural categories used by the supported locales.
///
/// The shipped locales only need `one` and `other`, but keeping the complete
/// vocabulary here means a future locale can select another category without a
/// second plural API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PluralCategory {
    Zero,
    One,
    Two,
    Few,
    Many,
    Other,
}

impl PluralCategory {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Zero => "zero",
            Self::One => "one",
            Self::Two => "two",
            Self::Few => "few",
            Self::Many => "many",
            Self::Other => "other",
        }
    }
}

/// Supported locales in codeness
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Locale {
    #[serde(rename = "en")]
    English,
    #[serde(rename = "zh-CN")]
    ChineseSimplified,
    #[serde(rename = "ja")]
    Japanese,
    #[serde(rename = "es")]
    Spanish,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Locale {
    /// Get language code (e.g., "en", "zh-CN")
    pub fn code(&self) -> &'static str {
        match self {
            Locale::English => "en",
            Locale::ChineseSimplified => "zh-CN",
            Locale::Japanese => "ja",
            Locale::Spanish => "es",
        }
    }

    /// Get display name in English
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn display_name(&self) -> &'static str {
        match self {
            Locale::English => "English",
            Locale::ChineseSimplified => "中文 (简体)",
            Locale::Japanese => "日本語",
            Locale::Spanish => "Español",
        }
    }

    /// Get display name in the locale's own language
    pub fn native_name(&self) -> &'static str {
        match self {
            Locale::English => "English",
            Locale::ChineseSimplified => "简体中文",
            Locale::Japanese => "日本語",
            Locale::Spanish => "Español",
        }
    }

    /// Get region code for formatting
    pub fn region(&self) -> &'static str {
        match self {
            Locale::English => "US",
            Locale::ChineseSimplified => "CN",
            Locale::Japanese => "JP",
            Locale::Spanish => "ES",
        }
    }

    /// Get locale identifier (e.g., "en_US", "zh_CN")
    ///
    /// A hyphenated code already names the language *and* the region
    /// (`zh-CN`), so only its language half is combined with [`Self::region`];
    /// keeping the whole code produced `zh_CN_CN`.
    pub fn identifier(&self) -> String {
        let language = self.code().split('-').next().unwrap_or_default();
        format!("{language}_{}", self.region())
    }

    /// The CLDR cardinal plural category for `count`.
    ///
    /// Chinese and Japanese have no grammatical singular, so every count is
    /// `other`. English and Spanish use `one` only for exactly one. This is
    /// intentionally a small, deterministic subset rather than a guessed
    /// locale database.
    pub fn plural_category(&self, count: usize) -> PluralCategory {
        match self {
            Self::ChineseSimplified | Self::Japanese => PluralCategory::Other,
            Self::English | Self::Spanish if count == 1 => PluralCategory::One,
            Self::English | Self::Spanish => PluralCategory::Other,
        }
    }
}

impl Default for Locale {
    fn default() -> Self {
        Locale::English
    }
}

impl FromStr for Locale {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s
            .trim()
            .split(['.', '@'])
            .next()
            .unwrap_or_default()
            .replace('_', "-")
            .to_ascii_lowercase();
        match normalized.as_str() {
            "en" | "en-us" | "english" => Ok(Locale::English),
            "zh" | "zh-cn" | "zh-hans" | "zh-hans-cn" | "chinese" | "simplified" => {
                Ok(Locale::ChineseSimplified)
            }
            "ja" | "jp" | "japanese" => Ok(Locale::Japanese),
            "es" | "spanish" => Ok(Locale::Spanish),
            _ => Err(anyhow::anyhow!("Unknown locale: {}", s)),
        }
    }
}

impl std::fmt::Display for Locale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.code())
    }
}

/// Detects the system locale
pub struct LocaleDetector;

impl LocaleDetector {
    pub fn new() -> Self {
        Self
    }

    /// The raw value of an explicit UI-language environment override.
    ///
    /// `CODENESS_LANG` is the documented spelling; `CODENESS_LOCALE` is accepted
    /// as a synonym because the setting and the CLI flag both call the value a
    /// locale. The raw string is returned (rather than a parsed locale) so the
    /// precedence helper can ignore a malformed override and continue to the
    /// next source instead of failing startup.
    pub fn explicit_env_value(&self) -> Option<String> {
        for var in ["CODENESS_LANG", "CODENESS_LOCALE"] {
            if let Ok(value) = std::env::var(var) {
                return Some(value);
            }
        }
        None
    }

    /// The explicit environment override, when it parses.
    pub fn detect_explicit(&self) -> Option<Locale> {
        self.explicit_env_value()
            .and_then(|value| value.parse::<Locale>().ok())
    }

    /// The system locale, without the process-wide "default to English" step.
    pub fn detect_system(&self) -> Option<Locale> {
        // Check standard locale env vars
        for var in &["LANG", "LC_ALL", "LC_MESSAGES"] {
            if let Ok(lang) = std::env::var(var) {
                if let Some(locale) = self.parse_lang_var(&lang) {
                    return Some(locale);
                }
            }
        }

        // Platform-specific detection
        #[cfg(target_os = "windows")]
        {
            if let Some(locale) = self.detect_windows_locale() {
                return Some(locale);
            }
        }

        None
    }

    /// Detect locale from environment variables
    pub fn detect(&self) -> Locale {
        self.detect_explicit()
            .or_else(|| self.detect_system())
            .unwrap_or(Locale::English)
    }

    fn parse_lang_var(&self, lang: &str) -> Option<Locale> {
        let normalized = lang
            .trim()
            .split(['.', '@'])
            .next()
            .unwrap_or_default()
            .replace('_', "-")
            .to_ascii_lowercase();
        let primary = normalized.split('-').next().unwrap_or_default();
        primary.parse::<Locale>().ok()
    }

    #[cfg(target_os = "windows")]
    fn detect_windows_locale(&self) -> Option<Locale> {
        // Try to get Windows locale using Windows API would go here
        // For now, we'll use environment variables as the primary method
        None
    }

    #[cfg(not(target_os = "windows"))]
    fn detect_windows_locale(&self) -> Option<Locale> {
        None
    }
}

impl Default for LocaleDetector {
    fn default() -> Self {
        Self::new()
    }
}























































































 
