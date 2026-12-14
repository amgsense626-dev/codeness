//! Session permission-mode values and their display mappings.

use serde::{Deserialize, Serialize};

/// The permission mode a session runs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionMode {
    Default,
    AcceptEdits,
    Plan,
    Auto,
    BypassPermissions,
    /// Headless mode: anything that would prompt is denied instead.
    DontAsk,
}

impl PermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::Auto => "auto",
            Self::BypassPermissions => "bypassPermissions",
            Self::DontAsk => "dontAsk",
        }
    }

    /// Parse the CLI spelling, accepting the kebab-case aliases.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "default" => Some(Self::Default),
            "acceptEdits" | "accept-edits" => Some(Self::AcceptEdits),
            "plan" => Some(Self::Plan),
            "auto" => Some(Self::Auto),
            "bypassPermissions" | "bypass-permissions" => Some(Self::BypassPermissions),
            "dontAsk" | "dont-ask" => Some(Self::DontAsk),
            _ => None,
        }
    }

    pub fn is_plan(self) -> bool {
        self == Self::Plan
    }
}

/// `permissionModeTitle` (`PermissionMode.ts:123-125`): the title used inside
/// approval messages, e.g. `Current permission mode (Plan Mode) requires …`.
pub fn permission_mode_title(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Default => "Default",
        PermissionMode::AcceptEdits => "Accept edits",
        PermissionMode::Plan => "Plan Mode",
        PermissionMode::BypassPermissions => "Bypass Permissions",
        PermissionMode::DontAsk => "Don't Ask",
        PermissionMode::Auto => "Auto mode",
    }
}
