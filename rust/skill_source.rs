use serde::{Deserialize, Serialize};

/// Legacy `Command.source` for a skill (`src/types/command.ts:32`):
/// `SettingSource | 'builtin' | 'mcp' | 'plugin' | 'bundled'`, where the
/// `SettingSource` half is the five-entry list at
/// `src/utils/settings/constants.ts:7-24`. This is the **configuration scope**
/// the skill came from — which settings layer owns it — and legacy supplies it
/// per discovery root: `getSkillDirCommands` passes `'policySettings'` for the
/// managed directory, `'userSettings'` for `<config home>/skills` and
/// `'projectSettings'` for each walked project directory
/// (`src/skills/loadSkillsDir.ts:688`, `:690`, `:695`, `:704`), while the plugin
/// loader hard-codes `source: 'plugin'` (`src/utils/plugins/loadPluginCommands.ts:315`)
/// and bundled skills hard-code `source: 'bundled'`
/// (`src/skills/bundledSkills.ts:88`).
///
/// Only the arms Rust's two discovery engines actually produce are listed.
/// `localSettings`/`flagSettings` are omitted because no legacy skill loader
/// ever passes them (`loadSkillsDir.ts:688-708` names three arms and no more),
/// and `'builtin'` is omitted because a built-in *command* is not a skill — it
/// is the value the skills filter explicitly rejects (`cmd.source !== 'builtin'`,
/// `src/commands.ts:578`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkillSource {
    /// `<config home>/skills` (or an equivalent home-level root). Legacy
    /// `'userSettings'`.
    #[serde(rename = "userSettings")]
    UserSettings,
    /// A `.claude/skills` (or `.codeness/skills`) directory at or above the
    /// session cwd. Legacy `'projectSettings'`.
    #[serde(rename = "projectSettings")]
    ProjectSettings,
    /// The admin-owned policy directory. Legacy `'policySettings'`,
    /// `loadSkillsDir.ts:688`.
    #[serde(rename = "policySettings")]
    PolicySettings,
    /// A skill shipped inside a plugin. Legacy `'plugin'`.
    #[serde(rename = "plugin")]
    Plugin,
    /// A skill compiled into the binary. Legacy `'bundled'`.
    #[serde(rename = "bundled")]
    Bundled,
}

impl SkillSource {
    /// Legacy `getSourceDisplayName` (`src/utils/settings/constants.ts:46-65`),
    /// the capitalized label the `/skills` menu and the context table render.
    /// The legacy function is typed over `SettingSource | 'plugin' | 'built-in'`
    /// and has no `'bundled'` arm, because the menu's filter
    /// (`SkillsMenu.tsx:235`) never admits a bundled skill — `bundled` is not a
    /// `loadedFrom` the menu keeps. The arm below is therefore unreachable in
    /// the panel; it exists so a `SkillSource` can always be named without a
    /// `format!("{:?}")` leak of the Rust identifier (`PolicySettings` for
    /// legacy's `'Managed'`).
    pub fn display_name(&self) -> &'static str {
        match self {
            SkillSource::UserSettings => "User",
            SkillSource::ProjectSettings => "Project",
            SkillSource::PolicySettings => "Managed",
            SkillSource::Plugin => "Plugin",
            SkillSource::Bundled => "Bundled",
        }
    }
}
