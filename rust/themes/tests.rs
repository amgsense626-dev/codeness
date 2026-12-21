//! Theme integration tests

#[cfg(test)]
mod tests {
    use crate::themes::config::{FontConfig, SpacingConfig};
    use crate::themes::{ThemeConfig, ThemeSwitcher};

    #[test]
    fn test_theme_creation() {
        let theme = ThemeConfig::from_name("dark").expect("Should create dark theme");
        assert_eq!(theme.name, "dark");
        assert_eq!(theme.palette, "dark");
    }

    #[test]
    fn test_new_theme_creation() {
        let theme = ThemeConfig::from_name("nord").expect("Should create Nord theme");
        assert_eq!(theme.name, "nord");
        assert_eq!(theme.palette, "nord");
    }

    #[test]
    fn test_solarized_theme_creation() {
        let theme =
            ThemeConfig::from_name("solarized-dark").expect("Should create Solarized Dark theme");
        assert_eq!(theme.name, "solarized-dark");
        assert_eq!(theme.palette, "solarized-dark");
    }

    #[test]
    fn test_eye_care_theme_creation() {
        let theme = ThemeConfig::from_name("eye-care").expect("Should create Eye Care theme");
        assert_eq!(theme.name, "eye-care");
        assert_eq!(theme.palette, "eye-care");
    }

    #[test]
    fn test_high_contrast_theme_creation() {
        let theme = ThemeConfig::from_name("high-contrast-dark")
            .expect("Should create High Contrast Dark theme");
        assert_eq!(theme.name, "high-contrast-dark");
        assert_eq!(theme.palette, "high-contrast-dark");
    }

    #[test]
    fn test_default_theme() {
        let theme = ThemeConfig::default();
        assert_eq!(theme.name, "dark");
        assert_eq!(theme.palette, "dark");
        assert_eq!(theme.spacing.input_height, 8);
        assert_eq!(theme.spacing.section_margin, 1);
    }

    #[test]
    fn test_theme_switcher() {
        let mut switcher = ThemeSwitcher::new();
        assert!(switcher.switch_to("nord", false).is_ok());
    }

    #[test]
    fn test_available_themes() {
        let themes = ThemeSwitcher::available_themes();
        assert!(themes.len() >= 10); // At least original 7 + 3 new
        assert!(themes.iter().any(|(name, _)| *name == "nord"));
        assert!(themes.iter().any(|(name, _)| *name == "eye-care"));
        assert!(themes.iter().any(|(name, _)| *name == "solarized-dark"));
    }

    #[test]
    fn test_font_config_default() {
        let font = FontConfig::default();
        assert_eq!(font.size, 0);
        assert_eq!(font.weight, "normal");
        assert_eq!(font.line_height, 1.0);
    }

    #[test]
    fn test_spacing_config_default() {
        let spacing = SpacingConfig::default();
        assert_eq!(spacing.padding, 0);
        assert_eq!(spacing.section_margin, 1);
        assert_eq!(spacing.input_height, 8);
        assert_eq!(spacing.max_progress_rows, 3);
    }
}
