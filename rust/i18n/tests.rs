// Integration tests for the i18n system

#[cfg(test)]
mod i18n_integration_tests {
    use crate::i18n::config::I18nConfig;
    use crate::i18n::ui::LanguageSelector;
    use crate::i18n::*;
    use chrono::{Local, Utc};

    #[test]
    fn test_full_i18n_workflow() {
        // Initialize with auto-detection
        let i18n = I18n::new().expect("Failed to create i18n");

        // Should have a valid locale
        let locale = i18n.current_locale();
        assert!(I18n::available_locales().contains(&locale));

        // Should be able to translate
        let welcome = i18n.t("messages.welcome");
        assert!(!welcome.is_empty());
        assert_ne!(welcome, "messages.welcome"); // Should not return key

        // Should be able to switch languages
        i18n.set_locale(Locale::Japanese)
            .expect("Failed to set locale");
        assert_eq!(i18n.current_locale(), Locale::Japanese);

        let welcome_ja = i18n.t("messages.welcome");
        assert!(welcome_ja.contains("Claude Code"));
    }

    #[test]
    fn test_all_locales_load() {
        for locale in I18n::available_locales() {
            let i18n = I18n::with_locale(locale).expect(&format!("Failed to load {}", locale));

            // Check common keys exist
            assert!(!i18n.t("app.title").is_empty());
            assert!(!i18n.t("menu.file").is_empty());
            assert!(!i18n.t("dialog.ok").is_empty());
            assert!(!i18n.t("messages.welcome").is_empty());
        }
    }

    #[test]
    fn test_translation_with_params() {
        let i18n = I18n::with_locale(Locale::English).unwrap();

        let result = i18n.t_with("time.minutes_ago", &[("minutes", "5")]);
        assert!(result.contains("5"));
        assert!(result.contains("minutes"));
    }

    #[test]
    fn test_locale_detection() {
        let detector = LocaleDetector::new();
        let locale = detector.detect();

        // Should return a valid locale
        assert!(I18n::available_locales().contains(&locale));
    }

    #[test]
    fn test_locale_parsing() {
        assert_eq!("en".parse::<Locale>().unwrap(), Locale::English);
        assert_eq!(
            "zh-CN".parse::<Locale>().unwrap(),
            Locale::ChineseSimplified
        );
        assert_eq!("ja".parse::<Locale>().unwrap(), Locale::Japanese);
        assert_eq!("es".parse::<Locale>().unwrap(), Locale::Spanish);

        // Case insensitive
        assert_eq!("EN".parse::<Locale>().unwrap(), Locale::English);
        assert_eq!("SPANISH".parse::<Locale>().unwrap(), Locale::Spanish);

        // Invalid
        assert!("invalid".parse::<Locale>().is_err());
    }

    #[test]
    fn test_formatter_numbers() {
        let formatter_en = LocaleFormatter::new(Locale::English);
        assert_eq!(formatter_en.format_number(1000), "1,000");
        assert_eq!(formatter_en.format_number(1000000), "1,000,000");

        let formatter_es = LocaleFormatter::new(Locale::Spanish);
        assert_eq!(formatter_es.format_number(1000), "1.000");
        assert_eq!(formatter_es.format_number(1000000), "1.000.000");
    }

    #[test]
    fn test_formatter_file_sizes() {
        let formatter = LocaleFormatter::new(Locale::English);

        assert_eq!(formatter.format_file_size(0), "0 B");
        assert_eq!(formatter.format_file_size(1023), "1023 B");
        assert_eq!(formatter.format_file_size(1024), "1.00 KB");
        assert_eq!(formatter.format_file_size(1024 * 1024), "1.00 MB");
        assert_eq!(formatter.format_file_size(1024 * 1024 * 1024), "1.00 GB");
    }

    #[test]
    fn test_formatter_dates() {
        let formatter_en = LocaleFormatter::new(Locale::English);
        let formatter_zh = LocaleFormatter::new(Locale::ChineseSimplified);
        let formatter_ja = LocaleFormatter::new(Locale::Japanese);
        let formatter_es = LocaleFormatter::new(Locale::Spanish);

        let now = Local::now();

        // All should produce non-empty strings
        assert!(!formatter_en.format_date(&now).is_empty());
        assert!(!formatter_zh.format_date(&now).is_empty());
        assert!(!formatter_ja.format_date(&now).is_empty());
        assert!(!formatter_es.format_date(&now).is_empty());

        // Short formats
        assert!(!formatter_en.format_date_short(&now).is_empty());
        assert!(!formatter_zh.format_date_short(&now).is_empty());
    }

    #[test]
    fn test_formatter_relative_time() {
        let formatter = LocaleFormatter::new(Locale::English);

        let now = Utc::now();
        let result = formatter.format_relative_time(&now);
        assert!(result.contains("Just now") || result.contains("刚刚"));

        // Test time in the past
        let one_hour_ago = now - chrono::Duration::hours(1);
        let result = formatter.format_relative_time(&one_hour_ago);
        assert!(result.contains("hour") || result.contains("ago"));
    }

    #[test]
    fn test_formatter_locale_switch() {
        let formatter = LocaleFormatter::new(Locale::English);
        assert_eq!(formatter.get_locale(), Locale::English);

        formatter.set_locale(Locale::Japanese);
        assert_eq!(formatter.get_locale(), Locale::Japanese);

        // Number formatting should change
        let num = formatter.format_number(1000);
        assert_eq!(num, "1,000"); // Japanese uses comma separator
    }

    #[test]
    fn test_config_persistence() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("i18n.json");

        // Create and save config
        let config = I18nConfig::new(Locale::Spanish);
        config.save(&config_path).expect("Failed to save config");

        // Load config
        let loaded = I18nConfig::load(&config_path).expect("Failed to load config");
        assert_eq!(loaded.get_locale().unwrap(), Locale::Spanish);
    }

    #[test]
    fn test_config_default() {
        let config = I18nConfig::default();
        assert_eq!(config.get_locale().unwrap(), Locale::English);
        assert!(!config.use_24h);
        assert!(!config.include_seconds);
    }

    #[test]
    fn test_fallback_to_english() {
        let i18n = I18n::with_locale(Locale::Japanese).unwrap();

        // Existing key
        let title = i18n.t("app.title");
        assert_eq!(title, "Claude Code");

        // Non-existent key should fallback
        let missing = i18n.t("nonexistent.key");
        assert_eq!(missing, "nonexistent.key"); // Returns key as fallback
    }

    #[test]
    fn test_language_selector_creation() {
        let i18n = I18n::with_locale(Locale::English).unwrap();
        let selector = LanguageSelector::new(i18n);

        assert!(!selector.is_visible());
        assert_eq!(selector.selected_locale(), Locale::English);
    }

    #[test]
    fn test_language_selector_visibility() {
        let i18n = I18n::with_locale(Locale::English).unwrap();
        let mut selector = LanguageSelector::new(i18n);

        assert!(!selector.is_visible());

        selector.show();
        assert!(selector.is_visible());

        selector.hide();
        assert!(!selector.is_visible());

        selector.toggle();
        assert!(selector.is_visible());

        selector.toggle();
        assert!(!selector.is_visible());
    }

    #[test]
    fn test_all_translations_have_common_keys() {
        let common_keys = vec![
            "app.title",
            "app.description",
            "menu.file",
            "menu.edit",
            "menu.view",
            "menu.help",
            "menu.settings",
            "menu.language",
            "dialog.confirm",
            "dialog.cancel",
            "dialog.ok",
            "messages.welcome",
            "messages.loading",
            "messages.error",
        ];

        for locale in I18n::available_locales() {
            let i18n = I18n::with_locale(locale).unwrap();

            for key in &common_keys {
                let translation = i18n.t(key);
                assert!(
                    !translation.is_empty() && translation != *key,
                    "Missing translation for '{}' in locale {}",
                    key,
                    locale
                );
            }
        }
    }
}
