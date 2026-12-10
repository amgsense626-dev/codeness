//! Command handlers for keybindings management.
//!
//! Integration points for `/keybindings` commands:
//! - `/keybindings` or `/keybindings help` - Show help panel
//! - `/keybindings preset <vim|emacs|vscode|default>` - Apply preset
//! - `/keybindings reset` - Reset to defaults
//!
//! ## Integration Steps
//!
//! 1. Add to command registry in `commands.rs` or `slash.rs`
//! 2. Wire dialog mounting in TUI main loop (see other dialogs in `tty.rs`)
//! 3. Add to HEADLESS_SLASH_COMMANDS if needed for CLI usage

use anyhow::{Result, bail};
use std::path::PathBuf;

use crate::tty::keybindings;
use crate::tty::keybindings_presets::PresetScheme;

/// Handle `/keybindings` command family.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn handle_keybindings_command(args: &str) -> Result<KeybindingsAction> {
    let trimmed = args.trim();

    if trimmed.is_empty() || trimmed == "help" {
        return Ok(KeybindingsAction::ShowHelp);
    }

    if trimmed == "reset" {
        return Ok(KeybindingsAction::Reset);
    }

    if let Some(preset_name) = trimmed.strip_prefix("preset ") {
        let preset = PresetScheme::from_name(preset_name.trim()).ok_or_else(|| {
            anyhow::anyhow!(
                "Unknown preset: {}. Available: vim, emacs, vscode, default",
                preset_name
            )
        })?;
        return Ok(KeybindingsAction::ApplyPreset(preset));
    }

    bail!(
        "Unknown keybindings command: {}. Try /keybindings help",
        trimmed
    )
}

/// Action to take after parsing a keybindings command.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum KeybindingsAction {
    /// Show the keybindings help panel.
    ShowHelp,
    /// Apply a preset scheme.
    ApplyPreset(PresetScheme),
    /// Reset to default keybindings (delete user config).
    Reset,
}

/// Apply a preset by writing it to the user's keybindings.json file.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn apply_preset(preset: PresetScheme) -> Result<PathBuf> {
    let path = keybindings::keybindings_path()
        .ok_or_else(|| anyhow::anyhow!("Cannot determine keybindings.json path"))?;

    let json = preset.to_json();
    std::fs::write(&path, json)?;

    Ok(path)
}

/// Reset keybindings by removing the user config file.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn reset_keybindings() -> Result<Option<PathBuf>> {
    let Some(path) = keybindings::keybindings_path() else {
        return Ok(None);
    };

    if !path.exists() {
        return Ok(None);
    }

    std::fs::remove_file(&path)?;
    Ok(Some(path))
}




































































 
