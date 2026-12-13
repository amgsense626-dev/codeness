//! STT language normalization (`src/hooks/useVoice.ts:42-134`).
//!
//! The voice_stream backend rejects codes outside its allowlist by closing the
//! socket with 1008 "Unsupported language". This module therefore reduces a
//! user preference to a supported BCP-47 code, in legacy's order: an exact
//! supported code, a language name (English or native), the primary subtag,
//! then `en`. Unsupported-but-non-empty input reports `fell_back_from` so a
//! caller can tell the user what was ignored.

pub const DEFAULT_STT_LANGUAGE: &str = "en";

/// Subset of GrowthBook `speech_to_text_voice_stream_config`.
pub const SUPPORTED_LANGUAGE_CODES: [&str; 20] = [
    "en", "es", "fr", "ja", "de", "pt", "it", "ko", "hi", "id", "ru", "pl", "tr", "nl", "uk", "el",
    "cs", "da", "sv", "no",
];

/// `normalizeLanguageForSTT`'s return shape. Legacy omits `fellBackFrom`
/// unless the input was non-empty and unsupported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedLanguage {
    pub code: String,
    pub fell_back_from: Option<String>,
}

/// `LANGUAGE_NAME_TO_CODE` (`useVoice.ts:49-97`); keys are lowercase.
fn name_to_code(name: &str) -> Option<&'static str> {
    Some(match name {
        "english" => "en",
        "spanish" | "español" | "espanol" => "es",
        "french" | "français" | "francais" => "fr",
        "japanese" | "日本語" => "ja",
        "german" | "deutsch" => "de",
        "portuguese" | "português" | "portugues" => "pt",
        "italian" | "italiano" => "it",
        "korean" | "한국어" => "ko",
        "hindi" | "हिन्दी" | "हिंदी" => "hi",
        "indonesian" | "bahasa indonesia" | "bahasa" => "id",
        "russian" | "русский" => "ru",
        "polish" | "polski" => "pl",
        "turkish" | "türkçe" | "turkce" => "tr",
        "dutch" | "nederlands" => "nl",
        "ukrainian" | "українська" => "uk",
        "greek" | "ελληνικά" => "el",
        "czech" | "čeština" | "cestina" => "cs",
        "danish" | "dansk" => "da",
        "swedish" | "svenska" => "sv",
        "norwegian" | "norsk" => "no",
        _ => return None,
    })
}

/// `normalizeLanguageForSTT` (`useVoice.ts:114-134`).
pub fn normalize_language(language: Option<&str>) -> NormalizedLanguage {
    let Some(language) = language else {
        return NormalizedLanguage {
            code: DEFAULT_STT_LANGUAGE.to_owned(),
            fell_back_from: None,
        };
    };
    let lower = language.to_lowercase().trim().to_owned();
    if lower.is_empty() {
        return NormalizedLanguage {
            code: DEFAULT_STT_LANGUAGE.to_owned(),
            fell_back_from: None,
        };
    }
    if SUPPORTED_LANGUAGE_CODES.contains(&lower.as_str()) {
        return NormalizedLanguage {
            code: lower,
            fell_back_from: None,
        };
    }
    if let Some(code) = name_to_code(&lower) {
        return NormalizedLanguage {
            code: code.to_owned(),
            fell_back_from: None,
        };
    }
    // `lower.split('-')[0]` before falling back: `en-US` and `pt-BR` work.
    let base = lower.split('-').next().unwrap_or("");
    if SUPPORTED_LANGUAGE_CODES.contains(&base) {
        return NormalizedLanguage {
            code: base.to_owned(),
            fell_back_from: None,
        };
    }
    NormalizedLanguage {
        code: DEFAULT_STT_LANGUAGE.to_owned(),
        fell_back_from: Some(language.to_owned()),
    }
}

/// `LANG_HINT_MAX_SHOWS` (`src/commands/voice/voice.ts:14`): the
/// "Dictation language: …" note is shown at most twice per resolved language.
pub const LANG_HINT_MAX_SHOWS: u64 = 2;

/// The global-config keys the note's counter lives under
/// (`src/utils/config.ts:358-359`, written by `voice.ts:139-145`).
pub const LANG_HINT_COUNT_KEY: &str = "voiceLangHintShownCount";
pub const LANG_HINT_LANGUAGE_KEY: &str = "voiceLangHintLastLanguage";

/// What `/voice`'s enable arm must write back to the global config, if anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LangHintState {
    pub shown_count: u64,
    pub last_language: String,
}

/// The enable confirmation's language suffix plus the counter write it implies.
///
/// `note` is appended verbatim to `Voice mode enabled. Hold … to record.`
/// (`voice.ts:148`), leading space included, so an empty `note` leaves the base
/// sentence byte-identical to legacy's hint-free arm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictationLanguageNote {
    pub note: String,
    /// `None` when legacy's `langChanged || showHint` guard is false, i.e. the
    /// counter must keep its stored values untouched.
    pub persist: Option<LangHintState>,
}

/// `voice.ts:126-145`'s note logic, with the global config injected.
///
/// * an unsupported-but-non-empty preference always explains the fallback and
///   never counts as a hint (`showHint` requires `!fellBackFrom`);
/// * otherwise the language is named while `priorCount < LANG_HINT_MAX_SHOWS`;
/// * `priorCount` resets to 0 whenever the resolved code differs from the one
///   the last hint was shown for (`voiceLangHintLastLanguage`), which is what
///   re-arms the two shows after a `/config` change.
pub fn dictation_language_note(
    stt: &NormalizedLanguage,
    shown_count: u64,
    last_language: Option<&str>,
) -> DictationLanguageNote {
    let lang_changed = last_language != Some(stt.code.as_str());
    let prior_count = if lang_changed { 0 } else { shown_count };
    let show_hint = stt.fell_back_from.is_none() && prior_count < LANG_HINT_MAX_SHOWS;
    let note = match &stt.fell_back_from {
        Some(fell_back) => format!(
            " Note: \"{fell_back}\" is not a supported dictation language; using English. \
             Change it via /config."
        ),
        None if show_hint => {
            format!(" Dictation language: {} (/config to change).", stt.code)
        }
        None => String::new(),
    };
    let persist = (lang_changed || show_hint).then(|| LangHintState {
        shown_count: prior_count + u64::from(show_hint),
        last_language: stt.code.clone(),
    });
    DictationLanguageNote { note, persist }
}

/// The counters `/voice`'s hint reads and writes, out of the global config
/// (`voiceLangHintShownCount` / `voiceLangHintLastLanguage`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LangHintCounters {
    pub shown_count: u64,
    pub last_language: Option<String>,
}

impl LangHintCounters {
    /// Read both keys out of a global-config object. A non-numeric count reads
    /// as 0 and a non-string language as absent, so a hand-edited config
    /// degrades to "show the hint twice again" rather than refusing to enable.
    pub fn from_config(global: &serde_json::Value) -> Self {
        Self {
            shown_count: global
                .get(LANG_HINT_COUNT_KEY)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            last_language: global
                .get(LANG_HINT_LANGUAGE_KEY)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        }
    }

    /// Apply [`DictationLanguageNote::persist`]'s write as legacy's
    /// `saveGlobalConfig(prev => ({...prev, ...}))` spread: every other key is
    /// preserved.
    pub fn apply(global: &mut serde_json::Value, state: &LangHintState) {
        if let Some(object) = global.as_object_mut() {
            object.insert(
                LANG_HINT_COUNT_KEY.to_owned(),
                serde_json::Value::from(state.shown_count),
            );
            object.insert(
                LANG_HINT_LANGUAGE_KEY.to_owned(),
                serde_json::Value::from(state.last_language.clone()),
            );
        }
    }
}

/// `voice.ts:126-148`'s `langNote` for `/voice`'s enable arm, including the
/// counter write legacy performs at `:139-145`.
///
/// `paths` supplies the legacy-shaped global config (`~/.codeness/.claude.json`, or the
/// `CLAUDE_CONFIG_DIR` variant). An unreadable or absent config is treated as
/// "no counters", so a first-ever enable shows the hint; a failed *write* is
/// swallowed because legacy's `saveGlobalConfig` cannot fail the command either
/// — the note is cosmetic and `/voice` must still enable.
///
/// This is the whole note, not the base sentence: the caller appends it to
/// `Voice mode enabled. Hold … to record.` verbatim, exactly as `voice.ts:148`
/// interpolates it.
pub fn enable_note(paths: &crate::config::SettingsPaths, language: Option<&str>) -> String {
    let stt = normalize_language(language);
    let file = paths.legacy_global_config_file();
    let defaults = crate::config::default_global_config();
    let backup_dir = paths.backup_dir();
    let make_note = |global: &serde_json::Value| {
        let counters = LangHintCounters::from_config(global);
        dictation_language_note(
            &stt,
            counters.shown_count,
            counters.last_language.as_deref(),
        )
    };
    // Keep the computed note even if commit fails; a cosmetic hint must not
    // disable /voice. If load/lock fails, use a tolerant read for display only.
    let mut computed_note = None;
    let result =
        crate::config::update_global_config(&file, &defaults, Some(&backup_dir), |global| {
            let note = make_note(global);
            if let Some(state) = &note.persist {
                LangHintCounters::apply(global, state);
            }
            computed_note = Some(note.note);
            Ok(())
        });
    let _ = result;
    computed_note.unwrap_or_else(|| {
        let global = crate::config::load_global_config(&file, &defaults, &backup_dir, 0).config;
        make_note(&global).note
    })
}
