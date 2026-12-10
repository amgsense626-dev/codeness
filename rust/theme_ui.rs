//! UI component integration for theme system
//!
//! Adapts the theme system to work with existing UI components and renderers

use crate::themes::current;
use crate::tty::theme::Theme;
use ratatui::style::{Color, Style};

/// Apply theme to a UI component's rendering
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn apply_theme_style(theme: &Theme, token: &str) -> Style {
    if let Some(color_str) = theme.token(token) {
        parse_color(color_str)
    } else {
        Style::default()
    }
}

/// Parse color string from theme palette
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_color(color_str: &str) -> Style {
    // Handle "rgb(...)" format
    if let Some(rgb_part) = color_str.strip_prefix("rgb(") {
        if let Some(rgb) = rgb_part.strip_suffix(")") {
            let parts: Vec<&str> = rgb.split(',').map(|s| s.trim()).collect();
            if parts.len() == 3 {
                if let (Ok(r), Ok(g), Ok(b)) = (
                    parts[0].parse::<u8>(),
                    parts[1].parse::<u8>(),
                    parts[2].parse::<u8>(),
                ) {
                    return Style::default().fg(Color::Rgb(r, g, b));
                }
            }
        }
    }

    // Handle "ansi:color" format
    if let Some(ansi_part) = color_str.strip_prefix("ansi:") {
        if let Some(code) = parse_ansi_color(ansi_part) {
            return Style::default().fg(code);
        }
    }

    Style::default()
}

/// Parse ANSI color name to ratatui Color
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_ansi_color(name: &str) -> Option<Color> {
    match name {
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "white" => Some(Color::White),
        "gray" | "grey" => Some(Color::Gray),
        "redBright" => Some(Color::LightRed),
        "greenBright" => Some(Color::LightGreen),
        "yellowBright" => Some(Color::LightYellow),
        "blueBright" => Some(Color::LightBlue),
        "magentaBright" => Some(Color::LightMagenta),
        "cyanBright" => Some(Color::LightCyan),
        "whiteBright" => Some(Color::White),
        "blackBright" => Some(Color::DarkGray),
        _ => None,
    }
}

/// Get spacing from current theme
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_spacing() -> (u16, u16, u16) {
    let config = current();
    (
        config.spacing.padding,
        config.spacing.section_margin,
        config.spacing.input_height,
    )
}

/// Apply theme colors to entire UI state
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sync_ui_colors() -> Result<(), String> {
    // This would be called after theme switch to update all UI components
    // Implementation depends on how UI components are structured
    Ok(())
}


















 
