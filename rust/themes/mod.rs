//! Extended theme system with colors, fonts, and spacing.
//!
//! This module extends the existing `tty::theme` color system with:
//! - Additional built-in themes (Solarized, Nord, eye-care)
//! - Font configuration (family, size, weight)
//! - Spacing/layout properties
//! - Runtime theme switching (via Arc<RwLock<ThemeConfig>>)
//!
//! The original color token system (69 tokens per palette) is preserved
//! for compatibility with existing UI code.

use std::sync::{Arc, OnceLock};

pub mod config;
pub(crate) mod default_colors;
pub mod palettes;
pub mod switcher;

#[cfg(test)]
mod tests;


          

pub use config::ThemeConfig;

                                            
pub use switcher::ThemeSwitcher;

use parking_lot::RwLock;

/// Global theme instance for runtime switching
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
static THEME: OnceLock<Arc<RwLock<ThemeConfig>>> = OnceLock::new();

/// Initialize theme system
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn init_theme() -> Arc<RwLock<ThemeConfig>> {
    Arc::new(RwLock::new(ThemeConfig::from_settings()))
}

/// Get theme instance
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn theme() -> &'static Arc<RwLock<ThemeConfig>> {
    THEME.get_or_init(init_theme)
}

/// Get current theme configuration (read lock)
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn current() -> ThemeConfig {
    theme().read().clone()
}

/// Switch to a new theme at runtime
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn switch_to(name: &str) -> Result<(), String> {
    let mut theme_lock = theme().write();
    *theme_lock = ThemeConfig::from_name(name)?;
    Ok(())
}

/// Save current theme to config
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn save_current() -> Result<(), String> {
    let theme_config = current();
    theme_config.save_to_config()
}
