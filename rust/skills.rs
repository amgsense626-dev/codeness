//! Skill discovery, bundled skills, and safe prompt loading.
//!
//! Two sources feed the same [`SkillDocument`] shape:
//!
//! * **Disk skills** (`discover`, `load_document`) read `SKILL.md` files from
//!   project, user and plugin directories.
//! * **Bundled skills** (`register_bundled_skill`, `init_bundled_skills`) ship
//!   inside the binary, matching `src/skills/bundledSkills.ts`: a bundled skill
//!   may carry reference files that are extracted to disk on first invocation,
//!   and its prompt is produced by a renderer rather than read from a file.
//!
//! This module intentionally loads and renders prompts only. It does not
//! execute workflows or inject slash commands; the integration layer owns that
//! activation decision. One rendering surface lives here besides the prompts:
//! the `/skills` panel ([`collect_skill_panel_rows`], [`render_skill_panel`]),
//! which is the legacy `SkillsMenu`'s consumer of the `loaded_from`/`source`
//! provenance fields on [`SkillMetadata`].
use crate::hooks::HookShell;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant, SystemTime},
};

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

/// Legacy `Command.loadedFrom` (`src/types/command.ts:191-197`, whose own
/// declaration is `src/skills/loadSkillsDir.ts:67-73`). This is the **loader
/// arm** — which code path put the skill in the list — and it is a different
/// axis from [`SkillSource`]: two skills with the same `source` can have
/// different `loadedFrom` (a `/commands/` entry and a `/skills/` entry under one
/// project directory are both `'projectSettings'` but load as
/// `'commands_DEPRECATED'` and `'skills'`), and one `loadedFrom` spans several
/// `source`s (`'skills'` arrives from policy, user *and* project roots).
///
/// This is the field the model-facing listing gates on: `getSkillToolCommands`
/// keeps a skill when `loadedFrom` is `'bundled'`, `'skills'` or
/// `'commands_DEPRECATED'`, whatever the `source` is
/// (`src/commands.ts:582-584`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkillLoadedFrom {
    /// A legacy `/commands/` markdown entry. Never assigned by this module,
    /// which has no `/commands/` loader; the arm lives in Rust's
    /// `command_registry.rs`. Kept so the union matches
    /// `loadSkillsDir.ts:68`.
    #[serde(rename = "commands_DEPRECATED")]
    CommandsDeprecated,
    /// A `skill-name/SKILL.md` under a `/skills/` directory
    /// (`loadSkillsDir.ts:467`).
    #[serde(rename = "skills")]
    Skills,
    /// A plugin-provided skill (`loadPluginCommands.ts:316`).
    #[serde(rename = "plugin")]
    Plugin,
    /// Declared by legacy's union but **never assigned anywhere** in `src/`
    /// (`grep -rn "loadedFrom: 'managed'" src` returns nothing): a managed skill
    /// loads as `'skills'` with `source: 'policySettings'`. Carried for
    /// union fidelity only; no construction site sets it.
    #[serde(rename = "managed")]
    Managed,
    /// A skill compiled into the binary (`bundledSkills.ts:89`,
    /// `src/plugins/builtinPlugins.ts:150`).
    #[serde(rename = "bundled")]
    Bundled,
    /// A skill served by an MCP server (`src/commands.ts:562`). Produced by
    /// Rust's MCP module, never by this one.
    #[serde(rename = "mcp")]
    Mcp,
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

impl SkillLoadedFrom {
    /// The lowercase legacy spelling (`loadSkillsDir.ts:67-73`), which is also
    /// what `tengu_skill_loaded`'s `skill_loaded_from` column carries
    /// (`src/utils/telemetry/skillLoadedEvent.ts:30-31`).
    pub fn as_legacy_str(&self) -> &'static str {
        match self {
            SkillLoadedFrom::CommandsDeprecated => "commands_DEPRECATED",
            SkillLoadedFrom::Skills => "skills",
            SkillLoadedFrom::Plugin => "plugin",
            SkillLoadedFrom::Managed => "managed",
            SkillLoadedFrom::Bundled => "bundled",
            SkillLoadedFrom::Mcp => "mcp",
        }
    }

    /// Whether the legacy `/skills` menu filter keeps a skill carrying this
    /// `loadedFrom` (`src/components/skills/SkillsMenu.tsx:235`):
    /// `'skills' | 'commands_DEPRECATED' | 'plugin' | 'mcp'`. Note the two
    /// exclusions are load-bearing: **bundled skills never appear in the menu**
    /// (even though the model-facing listing keeps them, `src/commands.ts:582`),
    /// and `'managed'` is excluded as well — which is inert, because nothing in
    /// `src/` ever assigns it.
    pub fn listed_in_skills_menu(&self) -> bool {
        matches!(
            self,
            SkillLoadedFrom::Skills
                | SkillLoadedFrom::CommandsDeprecated
                | SkillLoadedFrom::Plugin
                | SkillLoadedFrom::Mcp
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillMetadata {
    /// Invocable identity: the skill's **directory** name, matching legacy
    /// `Command.name` (`src/skills/loadSkillsDir.ts:319` fed by `skillName =
    /// entry.name` at :452). This is what `findCommand` matches, so it is the key
    /// for `/foo` slash invocation, `Skill(skill: "foo")` and `Skill(foo)`
    /// permission rules. See [`SkillMetadata::user_facing_name`].
    pub name: String,
    /// Frontmatter `name:`, which legacy `parseSkillFrontmatterFields` reports
    /// as `displayName` (`src/skills/loadSkillsDir.ts:238-239`). A display label
    /// only: it is never the primary invocation or permission key. Legacy falls
    /// back to the directory identity when it is absent
    /// (`userFacingName(): displayName || skillName`, :337-339);
    /// [`SkillMetadata::user_facing_name`] encodes that fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub description: String,
    /// `hasUserSpecifiedDescription` (`src/skills/loadSkillsDir.ts:193`, set at
    /// :241 as `validatedDescription !== null`). The value is not derivable from
    /// [`SkillMetadata::description`] because this file folds the frontmatter
    /// value, the first-body-line fallback and the `Skill {name}` placeholder
    /// into that one string. Legacy derives the flag from
    /// `coerceDescriptionToString` (`src/utils/frontmatterParser.ts:303-325`),
    /// whose only rule for a string is `value.trim() || null` — a blank or
    /// whitespace-only description is **false**, not an empty string. It gates
    /// the model-facing skill listing (`src/commands.ts:571-589`), so a
    /// plugin/MCP skill without a real description is not listed.
    #[serde(default)]
    pub has_user_specified_description: bool,
    pub user_invocable: bool,
    pub allowed_tools: Vec<String>,
    pub argument_hint: Option<String>,
    pub paths: Vec<String>,
    /// Named positional arguments from the `arguments` frontmatter field. When
    /// present, `$name` placeholders resolve to the argument at that position.
    #[serde(default)]
    pub argument_names: Vec<String>,
    /// `when_to_use`: the discovery hint the model sees before invoking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `disable-model-invocation`: the skill stays user-only.
    #[serde(default)]
    pub disable_model_invocation: bool,
    /// `effort:` — a named level or an integer, mirroring `parseEffortValue`
    /// (`src/utils/effort.ts:85`). An invalid value degrades to `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<SkillEffort>,
    /// `shell:` frontmatter for `!` blocks, mirroring
    /// `parseShellFrontmatter` (`src/utils/frontmatterParser.ts:351`);
    /// `None` means the caller falls back to bash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<HookShell>,
    /// `context: fork` — set to `"fork"` only for that exact value, matching
    /// `executionContext: frontmatter.context === 'fork' ? 'fork' : undefined`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_context: Option<String>,
    /// `agent:` — the agent type a forked context runs as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Alternate invocation names. Legacy `Command.aliases`; only bundled
    /// definitions set it today (none of the shipped ones do), but the lookup
    /// honors it so a registered alias resolves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Legacy `Command.loadedFrom` — the **loader arm**. This is the field the
    /// model-facing skill filter reads (`src/commands.ts:582-586`, which admits
    /// `'bundled'`, `'skills'` and `'commands_DEPRECATED'` unconditionally) and
    /// the field the `Skill` tool's MCP split reads (`src/commands.ts:562`).
    ///
    /// `Option` because a value here is a claim about *who loaded the skill*, and
    /// [`discover`] receives a bare directory list with no caller identity: it can
    /// prove `Skills` from the `<dir>/<skill>/SKILL.md` shape but cannot tell a
    /// project root from a plugin root. A caller that knows (the plugin loader,
    /// the bundled registry) supplies the exact pair through
    /// [`load_document_with_provenance`] / [`discover_tagged`]; `None`
    /// means "unprovenanced" and the filter treats it as no match, never as a
    /// guess. See [`SkillMetadata::source`] for the other, independent axis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded_from: Option<SkillLoadedFrom>,
    /// Legacy `Command.source` — the **configuration scope** that owns the skill
    /// (`userSettings` / `projectSettings` / `policySettings` / `plugin` /
    /// `bundled`). Two legacy consumers need this specifically and cannot recover
    /// it from [`SkillMetadata::loaded_from`]: the skill filter's
    /// `cmd.source !== 'builtin'` clause (`src/commands.ts:578`) and the trust
    /// dialog, which pairs the two fields
    /// (`loadedFrom −{skills, plugin}` **and**
    /// `source −{projectSettings, localSettings, plugin}`,
    /// `src/components/TrustDialog/TrustDialog.tsx:279`).
    ///
    /// `Option` for the same reason as `loaded_from`, and the serde repr of each
    /// arm matches legacy's spelling exactly so a payload that carries one is
    /// byte-compatible with the legacy name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SkillSource>,
    /// The `hooks:` frontmatter block, parsed from its nested YAML shape and
    /// re-encoded as the legacy `HooksSettings` JSON document. Validated by
    /// [`SkillMetadata::hooks_settings`], which feeds
    /// [`crate::hooks::load_hooks_settings`] — the same pipeline as
    /// `parseHooksFromFrontmatter` (`src/skills/loadSkillsDir.ts:136-153`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<serde_json::Value>,
}

impl Default for SkillMetadata {
    /// Legacy defaults from `parseSkillFrontmatterFields`
    /// (`src/skills/loadSkillsDir.ts`): `userInvocable` is **true** when the
    /// frontmatter omits it, and `disableModelInvocation` is false. A derived
    /// `Default` would make `user_invocable` false and silently produce a skill
    /// nobody can invoke, so the impl is explicit.
    fn default() -> Self {
        Self {
            name: String::new(),
            display_name: None,
            description: String::new(),
            // A default has no frontmatter at all, so `coerceDescriptionToString`
            // returns null for it (`frontmatterParser.ts:308-313`) — false.
            has_user_specified_description: false,
            user_invocable: true,
            allowed_tools: Vec::new(),
            argument_hint: None,
            paths: Vec::new(),
            argument_names: Vec::new(),
            when_to_use: None,
            version: None,
            model: None,
            disable_model_invocation: false,
            effort: None,
            shell: None,
            execution_context: None,
            agent: None,
            aliases: Vec::new(),
            // A default is a metadata value with no loader behind it, so neither
            // provenance axis can be asserted — see the field docs.
            loaded_from: None,
            source: None,
            hooks: None,
        }
    }
}

impl SkillMetadata {
    /// The invocation and permission identity: [`SkillMetadata::name`], which is
    /// the skill's directory name for a disk skill
    /// (`src/skills/loadSkillsDir.ts:452` → `Command.name` at :319). Named as a
    /// method so a consumer cannot confuse it with the display label; every
    /// lookup that carries a permission or invocation decision must go through
    /// this, exactly as legacy `findCommand` does via `Command.name`
    /// (`src/commands.ts:696-706`).
    pub fn identity(&self) -> &str {
        &self.name
    }

    /// Legacy `userFacingName(): displayName || skillName`
    /// (`src/skills/loadSkillsDir.ts:337-339`): the frontmatter label when it is
    /// present and non-empty, otherwise the directory identity. This is a
    /// *presentation* name only — legacy `SkillTool` never resolves on it, since
    /// `prompt.ts:65` lists `- ${cmd.name}` (the identity) and
    /// `SkillTool.ts:447`/`:598` look up `findCommand(commandName, …)`, whose
    /// `getCommandName` arm cannot widen a match to a skill the identity missed.
    pub fn user_facing_name(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(&self.name)
    }

    /// Parse this skill's `hooks:` frontmatter into a runnable hook set.
    ///
    /// Mirrors the legacy pipeline `parseSkillFrontmatterFields` →
    /// `parseHooksFromFrontmatter` (zod `HooksSchema`) →
    /// `registerSkillHooks` → `load_hooks_settings`. Legacy ignores an invalid
    /// `hooks:` block (the skill still loads, the block is logged and dropped);
    /// callers that want that behavior should treat an `Err` as "no hooks".
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn hooks_settings(&self) -> Result<Option<crate::hooks::ProcessHooks>> {
        match &self.hooks {
            Some(value) => crate::hooks::load_hooks_settings(value).map(Some),
            None => Ok(None),
        }
    }
}

/// `parseArgumentNames`: split on whitespace and reject names that are purely
/// numeric, which would collide with the `$0` / `$1` shorthand.
pub fn parse_argument_names(value: &str) -> Vec<String> {
    value
        .split_whitespace()
        .filter(|name| !name.chars().all(|c| c.is_ascii_digit()))
        .map(str::to_owned)
        .collect()
}

/// `generateProgressiveArgumentHint` (`src/utils/argumentSubstitution.ts:76-84`):
/// the bracketed names that have not been typed yet, joined with a space, or
/// `None` once every name is filled.
///
/// The count of typed arguments drives the slice — their text does not — and a
/// caller that passes more words than names gets `None`, not a panic. Legacy's
/// only consumer is the typeahead (`useTypeahead.tsx:759`), which uses the
/// result as the command's live argument hint; the Rust typeahead has no
/// argument-hint slot yet, so this is a unit-verified helper awaiting that
/// call site (recorded in the inventory row).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn generate_progressive_argument_hint(
    arg_names: &[String],
    typed_args: &[String],
) -> Option<String> {
    let remaining = arg_names.get(typed_args.len()..)?;
    if remaining.is_empty() {
        return None;
    }
    Some(
        remaining
            .iter()
            .map(|name| format!("[{name}]"))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Legacy `parseBooleanFrontmatter` (`src/utils/frontmatterParser.ts:332`):
/// only the literal `true` is true — `"false"`, `"0"`, `"no"` and any other
/// value are false. (The line parser already trims the raw value.)
pub fn parse_boolean_frontmatter(value: &str) -> bool {
    value.trim() == "true"
}

/// Named effort levels accepted by a skill's `effort:` frontmatter, mirroring
/// `EFFORT_LEVELS` (`src/utils/effort.ts:14`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    None,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl EffortLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Parse a level name, mirroring `isEffortLevel`.
    ///
    /// The name is trimmed and lowercased first, exactly as `parseEffortValue`
    /// (`src/utils/effort.ts:85`) does before `isEffortLevel`. Callers that
    /// already normalized (frontmatter and JSON agent readers) are unaffected;
    /// this also keeps the Agent tool's `effort:` input case-insensitive, which
    /// previously rejected `"HIGH"` even though every other effort source
    /// accepted it.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

/// A skill's `effort:` value, mirroring the legacy `EffortValue` union of a
/// named level or an integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SkillEffort {
    Level(EffortLevel),
    Numeric(i64),
}

/// `parseEffortValue` (`src/utils/effort.ts:85`): the value is lowercased, a
/// named level wins, then `parseInt(str, 10)` is tried (leading digits only —
/// `12abc` parses as `12`) and must be an integer. Anything else, including an
/// empty or absent value, degrades to `None`.
pub fn parse_effort_value(value: &str) -> Option<SkillEffort> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    if let Some(level) = EffortLevel::from_name(&lowered) {
        return Some(SkillEffort::Level(level));
    }
    parse_leading_integer(trimmed).map(SkillEffort::Numeric)
}

/// `parseInt(str, 10)`: an optional sign plus leading digits; trailing
/// non-digit text is ignored and a value with no leading digit yields `None`.
fn parse_leading_integer(value: &str) -> Option<i64> {
    let trimmed = value.trim_start();
    let (sign, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1i64, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let end = digits
        .char_indices()
        .find(|(_, character)| !character.is_ascii_digit())
        .map(|(offset, _)| offset)
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    digits[..end]
        .parse::<i64>()
        .ok()
        .map(|number| sign * number)
}

/// Legacy `isOpenAICompatProvider` (`src/utils/effort.ts:30`): the selected
/// custom-API provider is the literal `openai`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_openai_compat_provider(provider: Option<&str>) -> bool {
    provider == Some("openai")
}

/// Legacy `isGeminiCompatProvider` (`src/utils/effort.ts:34`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_gemini_compat_provider(provider: Option<&str>) -> bool {
    provider == Some("gemini")
}

/// Legacy `modelSupportsNoThinking` (`src/utils/effort.ts:38`): a model that
/// accepts effort can be asked to skip thinking only on the OpenAI- or
/// Gemini-compatible custom endpoints. `supports_effort` is the already-resolved
/// `modelSupportsEffort(model)` answer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn model_supports_no_thinking(supports_effort: bool, provider: Option<&str>) -> bool {
    supports_effort && (is_openai_compat_provider(provider) || is_gemini_compat_provider(provider))
}

/// Numeric values are model-default only and never persisted. Named levels,
/// including `max`, are explicit user choices and remain persistable.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_persistable_effort(
    value: Option<SkillEffort>,
    _user_type_is_ant: bool,
) -> Option<EffortLevel> {
    match value? {
        SkillEffort::Level(level) => Some(level),
        _ => None,
    }
}

/// Filter a persisted `effortLevel` through [`to_persistable_effort`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_initial_effort_setting(
    persisted: Option<&str>,
    user_type_is_ant: bool,
) -> Option<EffortLevel> {
    to_persistable_effort(persisted.and_then(parse_effort_value), user_type_is_ant)
}

/// Legacy `resolvePickerEffortPersistence` (`src/utils/effort.ts:140`): an
/// explicit prior choice stays sticky; a pure model default falls through so a
/// future model-default change is followed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_picker_effort_persistence(
    picked: Option<EffortLevel>,
    model_default: EffortLevel,
    prior_persisted: Option<EffortLevel>,
    toggled_in_picker: bool,
) -> Option<EffortLevel> {
    let had_explicit = prior_persisted.is_some() || toggled_in_picker;
    if had_explicit || picked != Some(model_default) {
        picked
    } else {
        None
    }
}

/// Legacy `getEffortEnvOverride` (`src/utils/effort.ts:150`)'s three-way
/// answer: absent or invalid is [`Self::Unset`] (fall through to the next
/// source), `unset`/`auto` is [`Self::Disabled`] (send no effort at all), and
/// anything parseable is [`Self::Value`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum EffortEnvOverride {
    Unset,
    Disabled,
    Value(SkillEffort),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn effort_env_override(raw: Option<&str>) -> EffortEnvOverride {
    let Some(raw) = raw else {
        return EffortEnvOverride::Unset;
    };
    if matches!(raw.to_ascii_lowercase().as_str(), "unset" | "auto") {
        return EffortEnvOverride::Disabled;
    }
    parse_effort_value(raw)
        .map(EffortEnvOverride::Value)
        .unwrap_or(EffortEnvOverride::Unset)
}

/// `parseShellFrontmatter` (`src/utils/frontmatterParser.ts:351`): accepts
/// `bash` / `powershell` case-insensitively; absent, empty and unrecognized
/// values all degrade to `None` (the caller falls back to bash) rather than
/// failing the skill load.
pub fn parse_shell_frontmatter(value: &str) -> Option<HookShell> {
    match value.trim().to_ascii_lowercase().as_str() {
        "bash" => Some(HookShell::Bash),
        "powershell" => Some(HookShell::PowerShell),
        _ => None,
    }
}

/// `splitPathInFrontmatter` (`src/utils/frontmatterParser.ts:189`): split on
/// commas that sit outside `{...}` groups, trim, drop empties, then expand
/// brace alternations (`src/*.{ts,tsx}` → `src/*.ts`, `src/*.tsx`).
pub fn split_path_in_frontmatter(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut brace_depth = 0i32;
    for character in input.chars() {
        match character {
            '{' => {
                brace_depth += 1;
                current.push(character);
            }
            // Legacy decrements without a floor, so a stray `}` behaves the
            // same way there: a later comma still splits at depth 0.
            '}' => {
                brace_depth -= 1;
                current.push(character);
            }
            ',' if brace_depth == 0 => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
                current.clear();
            }
            other => current.push(other),
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_owned());
    }
    parts.iter().flat_map(|part| expand_braces(part)).collect()
}

/// `expandBraces` (`src/utils/frontmatterParser.ts:240`): expand the first
/// `{a,b}` group and recurse into the suffix for further groups. A pattern
/// with no (non-empty) brace group is returned unchanged.
fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_owned()];
    };
    let prefix = &pattern[..open];
    let Some(close) = pattern[open + 1..].find('}') else {
        return vec![pattern.to_owned()];
    };
    let alternatives = &pattern[open + 1..open + 1 + close];
    if alternatives.is_empty() {
        // The legacy regex requires `[^}]+`: an empty group never matches.
        return vec![pattern.to_owned()];
    }
    let suffix = &pattern[open + 1 + close + 1..];
    let mut expanded = Vec::new();
    for alternative in alternatives.split(',') {
        expanded.extend(expand_braces(&format!(
            "{prefix}{}{suffix}",
            alternative.trim()
        )));
    }
    expanded
}

/// `parseSkillPaths` (`src/skills/loadSkillsDir.ts:159`): normalize the
/// `paths` frontmatter list. A trailing `/**` is dropped (the matcher already
/// covers everything inside the directory) and an all-`**` list means "no
/// paths", i.e. an unconditional skill — both become `None`.
pub fn parse_skill_paths(value: Option<&String>) -> Option<Vec<String>> {
    let patterns = split_path_in_frontmatter(value?)
        .into_iter()
        .map(|pattern| {
            pattern
                .strip_suffix("/**")
                .map(str::to_owned)
                .unwrap_or(pattern)
        })
        .filter(|pattern| !pattern.is_empty())
        .collect::<Vec<_>>();
    if patterns.is_empty() || patterns.iter().all(|pattern| pattern == "**") {
        return None;
    }
    Some(patterns)
}

/// Split an argument string into individual arguments, honoring single and
/// double quotes so `foo "hello world"` is two arguments rather than three.
///
/// Legacy parses with shell-quote and falls back to a whitespace split; an
/// unterminated quote takes that same fallback.
pub fn parse_arguments(args: &str) -> Vec<String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut has = false;
    for character in trimmed.chars() {
        match character {
            '\'' if !in_double => {
                in_single = !in_single;
                has = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                has = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if has {
                    words.push(std::mem::take(&mut current));
                    has = false;
                }
            }
            other => {
                current.push(other);
                has = true;
            }
        }
    }
    // An unterminated quote means the parser failed: fall back to a plain
    // whitespace split, exactly as `parseArguments` does.
    if in_single || in_double {
        return trimmed.split_whitespace().map(str::to_owned).collect();
    }
    if has {
        words.push(current);
    }
    words
}

/// `substituteArguments`: expand `$ARGUMENTS`, `$ARGUMENTS[n]`, `$n`, and the
/// named placeholders from `argument_names` in that order, then fall back to
/// appending `ARGUMENTS: <args>` when the prompt referenced nothing.
///
/// `args` is `None` only when the caller invoked with no argument text at all;
/// an empty string still replaces placeholders (that is how legacy distinguishes
/// "no arguments given" from "arguments given but empty").
pub fn substitute_arguments(
    content: &str,
    args: Option<&str>,
    append_if_no_placeholder: bool,
    argument_names: &[String],
) -> String {
    let Some(args) = args else {
        return content.to_owned();
    };
    let parsed = parse_arguments(args);
    let original = content;
    let mut result = original.to_owned();

    // Named arguments map positionally onto the parsed words. A name matches
    // only when the next character cannot continue the identifier and is not a
    // `[`, so `$foo` never eats `$foobar` or `$foo[0]`.
    for (index, name) in argument_names.iter().enumerate() {
        if name.is_empty() {
            continue;
        }
        result = replace_named_argument(
            &result,
            name,
            parsed.get(index).map(String::as_str).unwrap_or(""),
        );
    }
    result = replace_indexed_arguments(&result, &parsed);
    if result.contains("$ARGUMENTS") {
        result = result.replace("$ARGUMENTS", args);
    }
    if result == original && append_if_no_placeholder && !args.is_empty() {
        result = format!("{original}\n\nARGUMENTS: {args}");
    }
    result
}

fn is_identifier_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '-'
}

fn replace_named_argument(content: &str, name: &str, value: &str) -> String {
    let needle = format!("${name}");
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(index) = rest.find(&needle) {
        out.push_str(&rest[..index]);
        let after = &rest[index + needle.len()..];
        let blocked = after
            .chars()
            .next()
            .is_some_and(|next| next == '[' || is_identifier_char(next));
        if blocked {
            out.push_str(&needle);
        } else {
            out.push_str(value);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn replace_indexed_arguments(content: &str, parsed: &[String]) -> String {
    let mut out = String::with_capacity(content.len());
    // Walk by byte offset but slice on boundaries: `$ARGUMENTS[0]` and `$0` are
    // ASCII, so only the non-`$` copy path needs char alignment.
    let mut index = 0usize;
    while index < content.len() {
        let rest = &content[index..];
        if !rest.starts_with('$') {
            let character = rest.chars().next().expect("non-empty slice");
            out.push(character);
            index += character.len_utf8();
            continue;
        }
        if let Some(after) = rest.strip_prefix("$ARGUMENTS[")
            && let Some(close) = after.find(']')
            && let Ok(position) = after[..close].parse::<usize>()
        {
            if let Some(value) = parsed.get(position) {
                out.push_str(value);
            }
            index += "$ARGUMENTS[".len() + close + 1;
            continue;
        }
        // `$n` shorthand: digits, not followed by another word character.
        let digits_end = rest
            .char_indices()
            .skip(1)
            .find(|(_, c)| !c.is_ascii_digit())
            .map(|(offset, _)| offset)
            .unwrap_or(rest.len());
        if digits_end > 1
            && let Ok(position) = rest[1..digits_end].parse::<usize>()
        {
            let not_word = rest[digits_end..]
                .chars()
                .next()
                .is_none_or(|next| !is_identifier_char(next));
            if not_word {
                if let Some(value) = parsed.get(position) {
                    out.push_str(value);
                }
                index += digits_end;
                continue;
            }
        }
        out.push('$');
        index += 1;
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkillDocument {
    pub path: PathBuf,
    pub metadata: SkillMetadata,
    pub prompt: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkillInvocation {
    pub name: String,
    pub prompt: String,
    /// Metadata consumed by the integration permission layer; never a grant.
    pub allowed_tools: Vec<String>,
    /// The skill's `shell:` frontmatter: which tool the `!` blocks use.
    pub shell: Option<HookShell>,
    /// The skill's `hooks:` frontmatter document, ready for
    /// [`crate::hooks::load_hooks_settings`] at the activation site — the
    /// legacy `registerSkillHooks` contract, where activation registers the
    /// hooks as session hooks. `None` when the skill declares none.
    pub hooks: Option<serde_json::Value>,
    /// Directory the skill was loaded from; legacy passes it as `skillRoot` so
    /// hook commands see `CLAUDE_PLUGIN_ROOT` (and `CLAUDE_SKILL_DIR` in the
    /// prompt body).
    pub skill_root: Option<PathBuf>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SkillInvocation {
    /// Return whether a tool is explicitly permitted by this skill's metadata.
    /// An empty list permits no tools. Matching is exact, except for a terminal
    /// `*` wildcard which is useful for a deliberately broad local skill.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn allows_tool(&self, tool_name: &str) -> bool {
        self.allowed_tools.iter().any(|rule| {
            rule == tool_name
                || (rule.ends_with(".*") && tool_name.starts_with(&rule[..rule.len() - 1]))
        })
    }

    /// Validate a skill's declared rules against the tools that the session
    /// actually exposed. This catches stale metadata without enabling anything.
    pub fn validate_tools<'a, I>(&self, available: I) -> Result<()>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let available: std::collections::BTreeSet<_> = available.into_iter().collect();
        for rule in &self.allowed_tools {
            let base = rule.split_once('(').map_or(rule.as_str(), |(name, _)| name);
            if rule.ends_with(".*") {
                let prefix = &rule[..rule.len() - 1];
                if !available.iter().any(|tool| tool.starts_with(prefix)) {
                    bail!("skill {} allows unavailable tool rule: {rule}", self.name);
                }
            } else if !available.contains(base) {
                bail!("skill {} allows unavailable tool: {rule}", self.name);
            }
        }
        Ok(())
    }
}

impl SkillDocument {
    /// Render a user-invoked skill without evaluating markdown as code.
    ///
    /// Argument expansion follows the legacy `substituteArguments` contract:
    /// `$ARGUMENTS`, `$ARGUMENTS[n]`, the `$n` shorthand, and the named
    /// placeholders from the `arguments` frontmatter field; when the prompt
    /// referenced none of them the arguments are appended instead. The returned
    /// tool list is metadata for the integration permission layer, never an
    /// implicit permission grant.
    pub fn invoke(&self, arguments: &str) -> Result<SkillInvocation> {
        if !self.metadata.user_invocable {
            bail!("skill {} is not user-invocable", self.metadata.name);
        }
        let mut prompt = substitute_arguments(
            &self.prompt,
            Some(arguments),
            true,
            &self.metadata.argument_names,
        );
        if let Some(skill_dir) = self.path.parent() {
            let normalized = if cfg!(windows) {
                skill_dir.to_string_lossy().replace('\\', "/")
            } else {
                skill_dir.to_string_lossy().into_owned()
            };
            prompt = prompt.replace("${CLAUDE_SKILL_DIR}", &normalized);
        }
        if prompt.is_empty() {
            bail!("skill {} has an empty prompt", self.metadata.name);
        }
        Ok(SkillInvocation {
            name: self.metadata.name.clone(),
            prompt,
            allowed_tools: self.metadata.allowed_tools.clone(),
            shell: self.metadata.shell,
            hooks: self.metadata.hooks.clone(),
            skill_root: self.path.parent().map(Path::to_path_buf),
        })
    }
}

/// One frontmatter line, normalized for the nested-YAML subset parser.
#[derive(Clone, Debug)]
struct YamlLine {
    /// Column of the leading whitespace on the source line. This is the column
    /// a block scalar measures indentation against, before any `- ` marker is
    /// consumed.
    line_indent: usize,
    /// Column of the item's content (`- x` reports the column of `x`).
    indent: usize,
    /// Column of the `-` when this line opens a sequence item.
    dash_indent: Option<usize>,
    /// The line's text at [`Self::indent`], with any `- ` marker removed.
    text: String,
    /// The source line with only its leading whitespace removed. A block
    /// scalar body keeps this verbatim, so a line that looks like `- item` or
    /// `key: value` inside the body stays text instead of becoming structure.
    raw: String,
    kind: YamlLineKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum YamlLineKind {
    /// A mapping key, a sequence dash, or a scalar line.
    Content,
    /// A whitespace-only line. Structural parsing skips it; a block scalar
    /// keeps it, because it is a paragraph break in `>` and a bare newline
    /// in `|`.
    Blank,
    /// A `#` comment at the structural level. Structural parsing skips it,
    /// but inside a block scalar it is content — YAML does not start a
    /// comment inside a scalar, so `command: |` followed by `  # x` keeps
    /// that line.
    Comment,
}

impl YamlLine {
    fn is_content(&self) -> bool {
        self.kind == YamlLineKind::Content
    }
}

/// Advance past blank and comment lines. They never carry structure, but a
/// block scalar body has to see them, so they stay in the stream with their
/// original indentation.
fn skip_non_content(lines: &[YamlLine], position: &mut usize) {
    while *position < lines.len() && !lines[*position].is_content() {
        *position += 1;
    }
}

/// Parse the frontmatter of a `SKILL.md`. Scalar fields keep the legacy
/// line-based contract; the `hooks:` block is parsed as nested YAML into the
/// legacy `HooksSettings` JSON shape so [`SkillMetadata::hooks_settings`] can
/// hand it to [`crate::hooks::load_hooks_settings`].
///
/// Returns the scalar fields, the parsed `hooks:` document (if any), and the
/// markdown body.
fn parse_frontmatter(
    text: &str,
) -> Result<(BTreeMap<String, String>, Option<serde_json::Value>, String)> {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Ok((BTreeMap::new(), None, text.to_owned()));
    }
    let collected: Vec<&str> = {
        let mut collected = Vec::new();
        let mut closed = false;
        for line in lines.by_ref() {
            if line.trim() == "---" {
                closed = true;
                break;
            }
            collected.push(line);
        }
        if !closed {
            bail!("SKILL.md frontmatter is not closed");
        }
        collected
    };
    let body = lines.collect::<Vec<_>>().join("\n");

    let mut fields = BTreeMap::new();
    let mut hooks = None;
    let mut index = 0usize;
    while index < collected.len() {
        let line = collected[index];
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            index += 1;
            continue;
        }
        if line.trim_start() != line {
            // An indented line that no parent key consumed. The legacy YAML
            // parser would accept it; this parser only consumes the `hooks:`
            // block, so an unattached indented line is skipped rather than
            // failing the skill load.
            index += 1;
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            bail!("invalid SKILL.md frontmatter line: {line}")
        };
        let key = key.trim();
        if key.is_empty() {
            bail!("SKILL.md frontmatter key is empty");
        }
        let value = value.trim().trim_matches(['"', '\'']).to_owned();
        if value.is_empty() {
            // A block value: consume the more-indented lines (and blank lines
            // inside the block) as its body.
            let mut end = index + 1;
            while end < collected.len()
                && (collected[end].trim().is_empty()
                    || collected[end].trim_start() != collected[end])
            {
                end += 1;
            }
            if key == "hooks" && end > index + 1 {
                hooks = parse_hooks_block(&collected[index + 1..end]);
            }
            fields.insert(key.to_owned(), String::new());
            index = end;
            continue;
        }
        fields.insert(key.to_owned(), value);
        index += 1;
    }
    Ok((fields, hooks, body))
}

/// The nested-YAML `hooks:` document of a frontmatter block, exposed for
/// callers outside this module (agent markdown frontmatter).
///
/// `None` when the text carries no frontmatter, the block is not closed, or it
/// has no parsable `hooks:` block — the same degradation
/// [`parse_frontmatter`] gives a skill.
pub fn frontmatter_hooks_value(text: &str) -> Option<serde_json::Value> {
    parse_frontmatter(text).ok().and_then(|(_, hooks, _)| hooks)
}

/// Parse a `hooks:` frontmatter block into the legacy `HooksSettings` document.
///
/// Failure (unsupported syntax, tabs for indentation, a non-mapping root)
/// degrades to `None`, matching `parseHooksFromFrontmatter`: a broken hooks
/// block never fails the skill load (`src/skills/loadSkillsDir.ts:136-153`).
fn parse_hooks_block(lines: &[&str]) -> Option<serde_json::Value> {
    let mut normalized = Vec::new();
    for line in lines {
        if line.contains('\t') {
            // YAML forbids tabs for indentation; treat the block as unparsable.
            return None;
        }
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            normalized.push(YamlLine {
                line_indent: 0,
                indent: 0,
                dash_indent: None,
                text: String::new(),
                raw: String::new(),
                kind: YamlLineKind::Blank,
            });
            continue;
        }
        let content = trimmed.trim_start();
        let indent = trimmed.len() - content.len();
        if content.starts_with('#') {
            normalized.push(YamlLine {
                line_indent: indent,
                indent,
                dash_indent: None,
                text: content.to_owned(),
                raw: content.to_owned(),
                kind: YamlLineKind::Comment,
            });
            continue;
        }
        let (dash_indent, content_indent, text) = if let Some(rest) = content.strip_prefix("- ") {
            // The item content starts two columns past the dash, plus any
            // extra spaces after the mandatory single space.
            let leading = rest.len() - rest.trim_start().len();
            (
                Some(indent),
                indent + 2 + leading,
                rest.trim_start().to_owned(),
            )
        } else if content == "-" {
            (Some(indent), indent + 2, String::new())
        } else {
            (None, indent, content.to_owned())
        };
        normalized.push(YamlLine {
            line_indent: indent,
            indent: content_indent,
            dash_indent,
            text,
            raw: content.to_owned(),
            kind: YamlLineKind::Content,
        });
    }
    if !normalized.iter().any(YamlLine::is_content) {
        return None;
    }
    let mut position = 0usize;
    let value = parse_yaml_node(&normalized, &mut position);
    if !value.is_object() {
        return None;
    }
    Some(value)
}

fn parse_yaml_node(lines: &[YamlLine], position: &mut usize) -> serde_json::Value {
    skip_non_content(lines, position);
    let Some(line) = lines.get(*position) else {
        return serde_json::Value::Null;
    };
    if let Some(dash_indent) = line.dash_indent {
        parse_yaml_sequence(lines, position, dash_indent)
    } else {
        let indent = line.indent;
        parse_yaml_mapping(lines, position, indent)
    }
}

fn parse_yaml_sequence(
    lines: &[YamlLine],
    position: &mut usize,
    dash_indent: usize,
) -> serde_json::Value {
    let mut items = Vec::new();
    loop {
        skip_non_content(lines, position);
        if *position >= lines.len() || lines[*position].dash_indent != Some(dash_indent) {
            break;
        }
        let content_indent = lines[*position].indent;
        let text = lines[*position].text.clone();
        if text.is_empty() {
            *position += 1;
            skip_non_content(lines, position);
            if *position < lines.len() && lines[*position].indent > dash_indent {
                items.push(parse_yaml_node(lines, position));
            } else {
                items.push(serde_json::Value::Null);
            }
            continue;
        }
        let Some((key, raw)) = split_yaml_key(&text) else {
            items.push(yaml_scalar(&text));
            *position += 1;
            continue;
        };
        // `- key: value` opens a mapping item; deeper lines at the same
        // content column continue that mapping.
        *position += 1;
        let mut map = serde_json::Map::new();
        map.insert(key, yaml_block_value(lines, position, raw, content_indent));
        loop {
            skip_non_content(lines, position);
            if *position >= lines.len()
                || lines[*position].dash_indent.is_some()
                || lines[*position].indent != content_indent
            {
                break;
            }
            let Some((key, raw)) = split_yaml_key(&lines[*position].text) else {
                break;
            };
            *position += 1;
            let value = yaml_block_value(lines, position, raw, content_indent);
            map.insert(key, value);
        }
        items.push(serde_json::Value::Object(map));
    }
    serde_json::Value::Array(items)
}

fn parse_yaml_mapping(
    lines: &[YamlLine],
    position: &mut usize,
    indent: usize,
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    loop {
        skip_non_content(lines, position);
        if *position >= lines.len() {
            break;
        }
        let line = &lines[*position];
        if line.dash_indent.is_some() || line.indent != indent {
            break;
        }
        let Some((key, raw)) = split_yaml_key(&line.text) else {
            break;
        };
        *position += 1;
        let value = yaml_block_value(lines, position, raw, indent);
        map.insert(key, value);
    }
    serde_json::Value::Object(map)
}

/// A mapping entry's value: inline scalar, a YAML block scalar (`|`, `>` and
/// their `-`/`+` chomping variants), or the nested block when the value is
/// empty and the next line is more indented.
fn yaml_block_value(
    lines: &[YamlLine],
    position: &mut usize,
    raw: &str,
    indent: usize,
) -> serde_json::Value {
    // Block scalars first: `command: >-` used to reach `yaml_scalar` as the
    // literal string `>-`, because `raw` is non-empty and the branch below
    // returned it verbatim. A real YAML parser (legacy's `yaml.ts:9-15`) reads
    // the following indented lines instead, so a multi-line hook command
    // silently became the two characters `>-` and the hook failed to run.
    // `w4-l8-hooks` hit exactly that: PowerShell exited 1 and the fixture's
    // sentinel was never written.
    let trimmed = raw.trim();
    if let Some(header) = block_scalar_header(trimmed) {
        return serde_json::Value::String(read_block_scalar(lines, position, indent, header));
    }
    if !trimmed.is_empty() {
        return yaml_scalar(raw);
    }
    // A blank line between `key:` and its nested block does not end the
    // mapping; the block starts at the next content line.
    skip_non_content(lines, position);
    if *position < lines.len() && lines[*position].indent > indent {
        return parse_yaml_node(lines, position);
    }
    serde_json::Value::Null
}

/// A block-scalar header: the style plus whether the trailing newline is kept.
#[derive(Clone, Copy)]
struct BlockScalarHeader {
    folded: bool,
    /// `-` strips the final newline, `+` keeps all trailing ones, and the
    /// default (neither) keeps exactly one.
    chomping: i8,
}

/// `|`, `>`, `|-`, `>-`, `|+`, `>+`. Anything else (including `|-2`-style
/// explicit indentation indicators) is not handled: those cannot appear in a
/// hook command, and guessing would be worse than the literal fallback.
fn block_scalar_header(trimmed: &str) -> Option<BlockScalarHeader> {
    let mut characters = trimmed.chars();
    let style = characters.next()?;
    let folded = match style {
        '|' => false,
        '>' => true,
        _ => return None,
    };
    let rest = characters.as_str();
    let chomping = match rest {
        "" => 0,
        "-" => -1,
        "+" => 1,
        _ => return None,
    };
    Some(BlockScalarHeader { folded, chomping })
}

/// Consume the indented lines belonging to a block scalar and render them.
///
/// YAML's indentation rule when no explicit indicator is given: the block's
/// indentation is the first non-empty line's, and every content line keeps the
/// columns it has beyond that. Blank lines are content (a paragraph break for
/// `>`), and a `#` line inside the block is text, not a comment.
///
/// Folding follows YAML's rule: a single break between two non-empty lines
/// becomes a space, while a run of `n` blank lines becomes `n` newlines. A
/// more-indented line is not folded — a break on either side of one stays a
/// break (YAML 8.1.3), which is why the `>` idiom aligns continuation lines at
/// the same column, and the break next to it is kept in addition to any blank
/// run. `|` keeps every break. Chomping then decides the final newline: `-`
/// strips all trailing ones, `+` keeps every one (including the trailing blank
/// lines), and the default clips to exactly one.
fn read_block_scalar(
    lines: &[YamlLine],
    position: &mut usize,
    owner_indent: usize,
    header: BlockScalarHeader,
) -> String {
    // The first non-empty line sets the block's indentation. If it is not
    // deeper than the key that owns the scalar, the scalar is empty — but any
    // blank lines between the header and that line still belong to it, which
    // `+` chomping keeps.
    let first_non_blank = lines[*position..]
        .iter()
        .position(|line| line.kind != YamlLineKind::Blank);
    let leading_run = first_non_blank.unwrap_or(lines.len() - *position);
    let block_indent = first_non_blank.map(|offset| lines[*position + offset].line_indent);
    let Some(block_indent) = block_indent.filter(|indent| *indent > owner_indent) else {
        return if header.chomping > 0 {
            "\n".repeat(leading_run)
        } else {
            String::new()
        };
    };
    let mut collected: Vec<(String, bool)> = Vec::new();
    while *position < lines.len() {
        let line = &lines[*position];
        if line.kind != YamlLineKind::Blank && line.line_indent < block_indent {
            break;
        }
        if line.kind == YamlLineKind::Blank {
            collected.push((String::new(), false));
        } else {
            let relative = line.line_indent - block_indent;
            collected.push((
                format!("{}{}", " ".repeat(relative), line.raw),
                relative > 0,
            ));
        }
        *position += 1;
    }
    // Trailing blank lines are chomping material, not body content.
    let mut trailing_blanks = 0usize;
    while collected.last().is_some_and(|(line, _)| line.is_empty()) {
        collected.pop();
        trailing_blanks += 1;
    }
    // Leading blank lines are real breaks in both styles (`>-\n\n  one` gives
    // `"\none"`), so they are not folded away like an interior one.
    let mut leading_blanks = 0usize;
    while collected.first().is_some_and(|(line, _)| line.is_empty()) {
        collected.remove(0);
        leading_blanks += 1;
    }
    let mut body = "\n".repeat(leading_blanks);
    if header.folded {
        let mut index = 0;
        while index < collected.len() {
            body.push_str(&collected[index].0);
            if index + 1 < collected.len() {
                let mut next = index + 1;
                while collected[next].0.is_empty() {
                    next += 1;
                }
                if next > index + 1 {
                    // A blank run is that many newlines, plus one when either
                    // side is more-indented: that break is literal rather than
                    // folded, so `more\n\n  b` keeps both breaks.
                    let more_indented = collected[index].1 || collected[next].1;
                    body.push_str(&"\n".repeat(next - index - 1 + usize::from(more_indented)));
                } else if collected[index].1 || collected[next].1 {
                    // More-indented lines are not folded (YAML 8.1.3): a
                    // break on either side of one stays a line break, which is
                    // why the `>` idiom aligns continuation lines at the same
                    // column instead of indenting them further.
                    body.push('\n');
                } else {
                    body.push(' ');
                }
                index = next;
            } else {
                index += 1;
            }
        }
    } else {
        for (index, (line, _)) in collected.iter().enumerate() {
            if index > 0 {
                body.push('\n');
            }
            body.push_str(line);
        }
    }
    if body.is_empty() {
        // No content at all: only `+` keeps the blank lines' breaks.
        return if header.chomping > 0 {
            "\n".repeat(trailing_blanks)
        } else {
            String::new()
        };
    }
    match header.chomping {
        -1 => body,
        1 => {
            body.push_str(&"\n".repeat(1 + trailing_blanks));
            body
        }
        _ => {
            body.push('\n');
            body
        }
    }
}

fn split_yaml_key(text: &str) -> Option<(String, &str)> {
    let (key, value) = text.split_once(':')?;
    let key = key.trim();
    if key.is_empty() || key.contains(':') {
        return None;
    }
    Some((key.to_owned(), value))
}

/// Scalar rules of the YAML core schema, limited to the types the hooks
/// frontmatter uses: booleans, integers, floats, `null`, quoted strings.
fn yaml_scalar(raw: &str) -> serde_json::Value {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut unescaped = String::with_capacity(inner.len());
        let mut characters = inner.chars();
        while let Some(character) = characters.next() {
            if character == '\\' {
                match characters.next() {
                    Some('n') => unescaped.push('\n'),
                    Some('t') => unescaped.push('\t'),
                    Some(escaped) => unescaped.push(escaped),
                    None => unescaped.push('\\'),
                }
            } else {
                unescaped.push(character);
            }
        }
        return serde_json::Value::String(unescaped);
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return serde_json::Value::String(inner.replace("''", "'"));
    }
    match trimmed {
        "null" | "Null" | "NULL" | "~" | "" => serde_json::Value::Null,
        "true" | "True" | "TRUE" => serde_json::Value::Bool(true),
        "false" | "False" | "FALSE" => serde_json::Value::Bool(false),
        other => {
            if let Ok(integer) = other.parse::<i64>() {
                return serde_json::Value::from(integer);
            }
            if let Ok(float) = other.parse::<f64>() {
                return serde_json::Value::from(float);
            }
            serde_json::Value::String(other.to_owned())
        }
    }
}

fn list_value(value: Option<&String>) -> Vec<String> {
    value
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The `(loadedFrom, source)` pair a caller asserts about one discovery root.
///
/// A struct rather than a tuple because the two axes are easy to transpose and
/// a wrong pairing is a silent permission-filter error, and because legacy keeps
/// them separate for exactly that reason: `createSkillCommand` takes both as
/// distinct named parameters (`src/skills/loadSkillsDir.ts:307-309`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillProvenance {
    /// Legacy `loadedFrom` — the loader arm.
    pub loaded_from: SkillLoadedFrom,
    /// Legacy `source` — the configuration scope.
    pub source: SkillSource,
}

/// Build metadata for one `SKILL.md`.
///
/// `provenance` is the [`SkillProvenance`] the *caller* asserts about the root it
/// supplied; `None` leaves both fields unset. It is a caller argument and not
/// derived here because this function's only inputs are a file path and its
/// frontmatter, and neither says whether the file sits in a project `/skills/`
/// directory, a plugin's `skills/` directory, or an `--add-dir` root — legacy
/// knows that from the `source` argument its loader is handed at each call site
/// (`src/skills/loadSkillsDir.ts:688`, `:690`, `:695`, `:704`), not from the
/// filesystem. Guessing it would put a false claim into a permission filter.
fn metadata(
    path: &Path,
    fields: &BTreeMap<String, String>,
    hooks: Option<&serde_json::Value>,
    body: &str,
    provenance: Option<SkillProvenance>,
) -> Result<SkillMetadata> {
    // Identity is the *directory*, matching legacy exactly:
    // `loadSkillsFromSkillsDir` builds `skillDirPath = join(basePath, entry.name)`
    // (`src/skills/loadSkillsDir.ts:430`), sets `skillName = entry.name` (:452)
    // and puts it in `Command.name` (:319). Frontmatter `name:` is returned as
    // `displayName` (:238-239) and surfaces only through
    // `userFacingName(): displayName || skillName` (:337-339). Every lookup that
    // carries a permission or invocation identity keys off `Command.name` —
    // `findCommand` (`src/commands.ts:696-706`) is what
    // `SkillTool.checkPermissions`/`call` resolve with
    // (`src/tools/SkillTool/SkillTool.ts:447`, `:598`), and the model-facing
    // listing prints `- ${cmd.name}` (`src/tools/SkillTool/prompt.ts:65`). So a
    // skill in `foo/` with `name: Bar` is invocable/allow-rule-matched as `foo`
    // and displayed as `Bar` — the reverse of what this function used to do.
    let frontmatter_name = fields.get("name").cloned();
    let directory_name = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    // A `SKILL.md` with no usable parent directory name (a filesystem root, or a
    // non-UTF-8 path segment on this platform) falls back to the frontmatter
    // label, then to the historical `"skill"` placeholder.
    let from_directory = directory_name.is_some();
    let name = directory_name
        .or_else(|| frontmatter_name.clone())
        .unwrap_or_else(|| "skill".to_owned());
    // The charset guard applies only to a name this tree invented from
    // frontmatter, which is the only thing it guarded before the identity swap.
    // Legacy validates a directory-derived name not at all —
    // `loadSkillsFromSkillsDir` accepts any `entry.name` — so rejecting one here
    // would silently drop from `discover` a skill that legacy lists and invokes.
    if !from_directory && !valid_name(&name) {
        bail!("invalid skill name: {name}");
    }
    let description = fields
        .get("description")
        .cloned()
        .or_else(|| {
            body.lines()
                .find(|line| !line.trim().is_empty())
                .map(|line| line.trim().trim_start_matches('#').trim().to_owned())
        })
        .unwrap_or_else(|| format!("Skill {name}"));
    // `hasUserSpecifiedDescription: validatedDescription !== null`
    // (`loadSkillsDir.ts:241`) where `validatedDescription` is
    // `coerceDescriptionToString(frontmatter.description)`
    // (`frontmatterParser.ts:303-325`): an absent key (null/undefined) and a
    // string whose `trim()` is empty both coerce to null, so the flag is true
    // only for a frontmatter description with at least one non-whitespace
    // character. `description` itself is left exactly as this function already
    // computed it — other callers render it, and it is not the flag's source.
    let has_user_specified_description = fields
        .get("description")
        .is_some_and(|value| !value.trim().is_empty());
    let user_invocable = fields
        .get("user-invocable")
        .map(|value| parse_boolean_frontmatter(value))
        .unwrap_or(true);
    Ok(SkillMetadata {
        name,
        // Legacy `displayName: frontmatter.name != null ? String(...) : undefined`
        // (`src/skills/loadSkillsDir.ts:238-239`), and `userFacingName()` is
        // `displayName || skillName` (:337-339) — an empty frontmatter name is
        // falsy there, so it degrades to the directory identity too.
        display_name: frontmatter_name.filter(|value| !value.is_empty()),
        description,
        has_user_specified_description,
        user_invocable,
        allowed_tools: list_value(fields.get("allowed-tools")),
        argument_hint: fields.get("argument-hint").cloned(),
        paths: parse_skill_paths(fields.get("paths")).unwrap_or_default(),
        argument_names: fields
            .get("arguments")
            .map(|value| parse_argument_names(value))
            .unwrap_or_default(),
        when_to_use: fields.get("when_to_use").cloned(),
        version: fields.get("version").cloned(),
        // `model: inherit` means "use the session model", i.e. no override.
        model: fields
            .get("model")
            .filter(|value| *value != "inherit")
            .cloned(),
        disable_model_invocation: fields
            .get("disable-model-invocation")
            .is_some_and(|value| parse_boolean_frontmatter(value)),
        effort: fields
            .get("effort")
            .and_then(|value| parse_effort_value(value)),
        shell: fields
            .get("shell")
            .and_then(|value| parse_shell_frontmatter(value)),
        execution_context: fields
            .get("context")
            .filter(|value| value.as_str() == "fork")
            .cloned(),
        agent: fields.get("agent").cloned(),
        aliases: Vec::new(),
        loaded_from: provenance.map(|value| value.loaded_from),
        source: provenance.map(|value| value.source),
        hooks: hooks.cloned(),
    })
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn load_skill(path: &Path) -> Result<String> {
    Ok(load_document(path)?.prompt)
}

/// Read one `SKILL.md` without asserting where it was discovered from.
///
/// Leaves [`SkillMetadata::loaded_from`] and [`SkillMetadata::source`] unset; use
/// [`load_document_with_provenance`] when the caller knows the root's scope.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn load_document(path: &Path) -> Result<SkillDocument> {
    load_document_with_provenance(path, None)
}

/// Read one `SKILL.md`, stamping the caller-asserted provenance onto the metadata.
///
/// Everything else — the 1 MiB ceiling, the `SKILL.md` filename requirement, the
/// canonicalization, the parsed prompt — is identical to [`load_document`], and
/// the `path`/`metadata`/`prompt` of the result are unaffected by this argument
/// apart from the two provenance fields.
pub fn load_document_with_provenance(
    path: &Path,
    provenance: Option<SkillProvenance>,
) -> Result<SkillDocument> {
    if path.file_name().and_then(|name| name.to_str()) != Some("SKILL.md") {
        bail!("skill path must point to SKILL.md");
    }
    let canonical = path
        .canonicalize()
        .with_context(|| format!("skill file does not exist: {}", path.display()))?;
    if fs::metadata(&canonical)?.len() > 1024 * 1024 {
        bail!("SKILL.md exceeds 1 MiB");
    }
    let text = fs::read_to_string(&canonical).context("SKILL.md must be UTF-8 text")?;
    if text.len() > 1024 * 1024 {
        bail!("SKILL.md exceeds 1 MiB");
    }
    let (fields, hooks, prompt) = parse_frontmatter(&text)?;
    let metadata = metadata(&canonical, &fields, hooks.as_ref(), &prompt, provenance)?;
    Ok(SkillDocument {
        path: canonical,
        metadata,
        prompt: prompt.trim().to_owned(),
    })
}

pub fn discover(directories: &[PathBuf]) -> Vec<SkillDocument> {
    let untagged: Vec<SkillRoot> = directories
        .iter()
        .map(|directory| SkillRoot {
            path: directory.clone(),
            // A bare list of directories carries no scope, so nothing is claimed.
            // `discover` cannot know whether a root is a policy, user or project
            // directory — that is what [`discover_tagged`] is for.
            provenance: None,
        })
        .collect();
    discover_tagged(&untagged)
}

/// One discovery root plus the provenance the caller asserts for it.
///
/// A directory on its own cannot carry this claim (see [`SkillMetadata::source`]),
/// so the pairing is explicit and [`skill_roots`] keeps returning plain
/// `PathBuf`s for the untagged [`discover`] path. A caller that builds its own
/// root list — the plugin loader, a `--add-dir` walk — is the one that knows the
/// scope and constructs this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillRoot {
    /// The directory expected to contain `<skill>/SKILL.md` entries.
    pub path: PathBuf,
    /// Provenance stamped on every skill found here; `None` asserts nothing.
    pub provenance: Option<SkillProvenance>,
}

/// [`discover`] over roots that each declare their own provenance.
///
/// Takes [`SkillRoot`] rather than a single `SkillProvenance` for the whole list
/// because [`skill_roots_for`] mixes scopes in one ordered list (policy, then
/// user, then each project ancestor) — legacy does too, and hands
/// `loadSkillsFromSkillsDir` a fresh `source` per root
/// (`src/skills/loadSkillsDir.ts:688`, `:690`, `:695`). One label for the whole
/// call would tag a policy skill as a project skill.
///
/// Selection, ordering and dedup are unchanged from [`discover`]: first match on
/// the name wins, over the same root order.
pub fn discover_tagged(roots: &[SkillRoot]) -> Vec<SkillDocument> {
    let mut found = BTreeMap::new();
    for root in roots {
        let Ok(canonical_root) = root.path.canonicalize() else {
            continue;
        };
        let Ok(entries) = fs::read_dir(&root.path) else {
            continue;
        };
        for entry in entries.flatten().take(10_000) {
            let path = entry.path().join("SKILL.md");
            let Ok(canonical) = path.canonicalize() else {
                continue;
            };
            if !canonical.starts_with(&canonical_root)
                || !canonical.is_file()
                || canonical.file_name().and_then(|name| name.to_str()) != Some("SKILL.md")
            {
                continue;
            }
            if let Ok(document) = load_document_with_provenance(&canonical, root.provenance) {
                found
                    .entry(document.metadata.name.clone())
                    .or_insert(document);
            }
        }
    }
    found.into_values().collect()
}

/// Resolve and render one project-local skill for a slash integration.
/// Discovery order is deterministic and the first matching name wins, just as
/// `discover` handles duplicate names.
pub fn invoke(directories: &[PathBuf], name: &str, arguments: &str) -> Result<SkillInvocation> {
    discover(directories)
        .into_iter()
        .find(|document| document.metadata.name == name)
        .with_context(|| format!("skill not found: {name}"))?
        .invoke(arguments)
}

/// Workflow execution remains explicit: a loaded skill is data and must be
/// dispatched through a future integration runner.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_workflow(_name: &str) -> Result<()> {
    bail!("workflow execution requires an integration runner")
}

// ---------------------------------------------------------------------------
// The /skills panel — legacy `src/components/skills/SkillsMenu.tsx`
// ---------------------------------------------------------------------------

/// One skill row of the `/skills` panel: the skill plus the provenance pair
/// that qualified it for the menu and chose its group heading.
///
/// The two provenance fields are not decoration. `loaded_from` is what the
/// menu's admission filter reads (`SkillsMenu.tsx:235`, reproduced by
/// [`SkillLoadedFrom::listed_in_skills_menu`]), and `source` is what the
/// grouping reads (`:74-77`). A row that reaches the panel carries both as
/// `Some` — [`collect_skill_panel_rows`] only enrolls provenanced documents —
/// so unlike the raw metadata fields they cannot be "unprovenanced" here, and
/// every renderer downstream can rely on the claim instead of guessing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillPanelRow {
    /// Legacy `getCommandName(skill)` = `userFacingName() || name`
    /// (`src/types/command.ts:209-211`) — the label the menu prints.
    pub name: String,
    pub loaded_from: SkillLoadedFrom,
    pub source: SkillSource,
    /// The plugin manifest name legacy shows beside a plugin skill
    /// (`SkillsMenu.tsx:228,244`); `None` for every other source.
    pub plugin_name: Option<String>,
    /// The discovery directory that produced this row — the `<scope>/skills`
    /// (or `<project>/— commands`) root the walk asserted, which is what the
    /// group subtitle reports.
    pub root: PathBuf,
    /// `estimateSkillFrontmatterTokens` over `(name, description, whenToUse)`
    /// (`src/skills/loadSkillsDir.ts:100-105`): the "description tokens" the
    /// menu renders per row.
    pub description_tokens: i64,
}

/// A grouped section of the panel — legacy's `skillsBySource[source]` array
/// plus the heading its `getSourceTitle` produces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillPanelGroup {
    pub source: SkillSource,
    /// `getSourceTitle` (`SkillsMenu.tsx:21-32`): `"<Display> skills"` — legacy
    /// capitalizes `getSettingSourceName`, whose arms are user/project/managed,
    /// and hard-codes `Plugin`/`MCP`; [`SkillSource::display_name`] reproduces
    /// every arm this panel can produce.
    pub title: String,
    /// The roots the group's rows were discovered from, in precedence order.
    /// Legacy's subtitle names one canonical path per source
    /// (`getSkillsPath`, `loadSkillsDir.ts:78-94` — which hard-codes the legacy
    /// fork's literal `.doge/…`); this panel reports the directories actually
    /// scanned instead, because the Rust roots include generations legacy's
    /// label function never names (`.codeness`, the config-home override) and a
    /// `commands_DEPRECATED` row's group spans both directories.
    pub subtitle_roots: Vec<PathBuf>,
    pub skills: Vec<SkillPanelRow>,
}

/// Whether a skill document carries the provenance the `/skills` menu can act
/// on. The `Option`s are deliberate on the metadata (`None` asserts nothing);
/// the panel is a claim-rendering surface, so it admits only rows whose two
/// axes were actually stamped by a loader.
fn panel_row(
    document: &SkillDocument,
    plugin_name: Option<&str>,
    root: &Path,
) -> Option<SkillPanelRow> {
    let (loaded_from, source) = match (document.metadata.loaded_from, document.metadata.source) {
        (Some(loaded_from), Some(source)) => (loaded_from, source),
        _ => return None,
    };
    Some(SkillPanelRow {
        name: document.metadata.user_facing_name().to_owned(),
        loaded_from,
        source,
        // Legacy only reads `pluginInfo` for a plugin-sourced skill
        // (`SkillsMenu.tsx:228`), so a non-plugin row shows no plugin label.
        plugin_name: (source == SkillSource::Plugin)
            .then(|| plugin_name.map(str::to_owned))
            .flatten(),
        root: root.to_path_buf(),
        // `estimateSkillFrontmatterTokens` runs over `[name, description, whenToUse]`
        // where `name` is the skill's identity (`skill.name`, not the display
        // label — `loadSkillsDir.ts:100-105`).
        description_tokens: crate::context_breakdown::estimate_skill_frontmatter_tokens(
            document.metadata.identity(),
            &document.metadata.description,
            document.metadata.when_to_use.as_deref().unwrap_or(""),
        ),
    })
}

/// The menu's filter + grouping (`SkillsMenu.tsx:235` admission, `:73-77`
/// bucketing, `:231-233` within-group sort) applied to collected rows.
///
/// The bucketing also reproduces legacy's silent drop of a row whose `source`
/// is not one of the menu's seven group keys (`if (source in groups)`):
/// `SkillSource` only has five arms, the two `SettingSource` arms the menu
/// declares for settings layers legacy's *skill* loader never uses
/// (`localSettings`/`flagSettings`, absent from this port's union) cannot
/// arrive, and `'bundled'` is inert for the same reason it is in legacy — its
/// filter drops bundled rows before bucketing runs.
///
/// Sections are returned in legacy's **render** order
/// (`renderSkillGroup('projectSettings' | 'userSettings' | 'policySettings' |
/// 'plugin' | 'mcp')`, `SkillsMenu.tsx:152-156` — the `mcp` slot is reserved
/// for the MCP skill source, which this module never stamps), not in the
/// bucket object's insertion order, which legacy only uses to iterate.
fn group_panel_rows(rows: Vec<SkillPanelRow>) -> Vec<SkillPanelGroup> {
    let render_order = [
        SkillSource::ProjectSettings,
        SkillSource::UserSettings,
        SkillSource::PolicySettings,
        SkillSource::Plugin,
    ];
    let mut groups = Vec::new();
    for source in render_order {
        let mut skills: Vec<SkillPanelRow> = rows
            .iter()
            .filter(|row| row.source == source && row.loaded_from.listed_in_skills_menu())
            .cloned()
            .collect();
        if skills.is_empty() {
            continue;
        }
        // Legacy sorts with `getCommandName(a).localeCompare(getCommandName(b))`
        // — a collation Rust does not ship. Case-folded byte order is the
        // closest portable arm, and it is exact for the lowercase directory
        // identities skill roots actually produce.
        skills.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut subtitle_roots: Vec<PathBuf> = Vec::new();
        for row in &skills {
            if !subtitle_roots.iter().any(|seen| seen == &row.root) {
                subtitle_roots.push(row.root.clone());
            }
        }
        groups.push(SkillPanelGroup {
            title: format!("{} skills", source.display_name()),
            source,
            subtitle_roots,
            skills,
        });
    }
    groups
}

/// Build the panel's rows from the live filesystem and registries.
///
/// The producer is the tagged root list ([`skill_roots_tagged`], which stamps
/// every `/skills/` walk with `loadedFrom: 'skills'` exactly as
/// `loadSkillsDir.ts:467` does per source at `:688`/`:690`/`:695`) plus the
/// two arms no root walk can produce:
///
/// * legacy `/commands/` markdown entries, claimed from
///   [`crate::command_registry::discover_commands`] and stamped
///   `loadedFrom: 'commands_DEPRECATED'` — the arm
///   `loadSkillsDir.ts:608` sets for the same files, with the
///   `'projectSettings'` scope that call site carries. These are the rows
///   whose presence in a group changes its subtitle in legacy
///   (`SkillsMenu.tsx:44-45`), so omitting them would silently diverge.
/// * plugin skills, which this crate's loader returns untagged
///   (`plugins::plugin_skills` discovers from a bare directory); the pairing
///   `('plugin', 'plugin')` is hard-coded here the way
///   `loadPluginCommands.ts:315-316` hard-codes it there.
///
/// Bundled skills are deliberately **not** enrolled: legacy's menu filter
/// drops `loadedFrom: 'bundled'` (`SkillsMenu.tsx:235` admits
/// `skills`/`commands_DEPRECATED`/`plugin`/`mcp`), and
/// [`BundledSkill::document`] stamps exactly that pair, so every bundled
/// document is rejected by the same filter here. It is excluded by
/// construction, not by omission.
///
/// There is no `user-invocable` gate here, unlike the slash-command catalog:
/// legacy's menu filter (`SkillsMenu.tsx:234-236`) tests `type` and
/// `loadedFrom` only, so a `user-invocable: false` skill still gets a menu row
/// (`isCommandEnabled`/availability filtering happens upstream in
/// `getCommands`, `src/commands.ts:491-493`, and does not consult that flag).
pub fn collect_skill_panel_rows(project: &Path, plugin_dirs: &[PathBuf]) -> Vec<SkillPanelGroup> {
    collect_skill_panel_rows_with_roots(project, plugin_dirs, &skill_roots_tagged(project))
}

/// [`collect_skill_panel_rows`] with the discovery roots supplied by the
/// caller, so a test — or a surface with its own root policy (`--add-dir`) —
/// can drive the panel without resolving the real homes. The roots carry the
/// provenance; everything else is identical.
pub(crate) fn collect_skill_panel_rows_with_roots(
    project: &Path,
    plugin_dirs: &[PathBuf],
    roots: &[SkillRoot],
) -> Vec<SkillPanelGroup> {
    let mut rows: Vec<SkillPanelRow> = Vec::new();
    let mut claimed: std::collections::HashSet<String> = std::collections::HashSet::new();
    // First occurrence of an identity wins, matching legacy `findCommand`
    // (`src/commands.ts:700`) over the same precedence order the roots carry.
    // Claimed by identity (`metadata.name`), not display label: legacy's array
    // keys on `Command.name`, so two skills with distinct directories but the
    // same frontmatter label both get rows.
    for root in roots {
        for document in discover_tagged(std::slice::from_ref(root)) {
            let Some(row) = panel_row(&document, None, &root.path) else {
                continue;
            };
            if claimed.insert(document.metadata.name.clone()) {
                rows.push(row);
            }
        }
    }
    // Legacy `/commands/` entries — the `commands_DEPRECATED` arm. The command
    // registry walks every project ancestor's `.codeness/commands` and
    // `.claude/commands`, deepest first (`command_registry.rs:1396-1421`; its
    // `source` field is the `.md` file path), and legacy stamps them
    // project-scoped; user-scope command generations are not scanned by either
    // engine. A file from an ancestor keeps its own parent as the row's root
    // through the fallback below.
    let commands_roots = [
        project.join(".codeness").join("commands"),
        project.join(".claude").join("commands"),
    ];
    for command in crate::command_registry::discover_commands(project) {
        if command.kind != crate::commands::CommandType::Prompt {
            continue;
        }
        let name = command.name.clone();
        if !claimed.insert(name.clone()) {
            continue;
        }
        let file = PathBuf::from(&command.source);
        let root = commands_roots
            .iter()
            .find(|root| file.starts_with(*root))
            .cloned()
            .unwrap_or_else(|| {
                file.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| project.to_path_buf())
            });
        rows.push(SkillPanelRow {
            name,
            loaded_from: SkillLoadedFrom::CommandsDeprecated,
            source: SkillSource::ProjectSettings,
            plugin_name: None,
            root,
            description_tokens: crate::context_breakdown::estimate_skill_frontmatter_tokens(
                &command.name,
                &command.description,
                "",
            ),
        });
    }
    // Plugin skills, qualified by identity the way
    // `discover_plugin_skills_with_dirs` names them (`plugin:{metadata.name}`,
    // `command_registry.rs:1093`) so a panel row addresses the same identity
    // the invocation path resolves.
    let directories = plugin_panel_directories(project, plugin_dirs);
    for plugin in crate::plugins::discover(&directories).plugins {
        let Ok(skills) = crate::plugins::plugin_skills(&plugin) else {
            continue;
        };
        for document in skills {
            let name = format!("{}:{}", plugin.name, document.metadata.name);
            if !claimed.insert(name.clone()) {
                continue;
            }
            let mut document = document;
            if document.metadata.loaded_from.is_none() {
                document.metadata.loaded_from = Some(SkillLoadedFrom::Plugin);
            }
            if document.metadata.source.is_none() {
                document.metadata.source = Some(SkillSource::Plugin);
            }
            let root = document
                .path
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| plugin.root.clone());
            if let Some(mut row) = panel_row(&document, Some(plugin.name.as_str()), &root) {
                // Legacy's plugin skill `Command.name` is the qualified name,
                // and `estimateSkillFrontmatterTokens` runs over that identity
                // (`SkillsMenu.tsx:226` → `loadSkillsDir.ts:100-104`), so the
                // row's token figure is computed from the qualified name too.
                row.description_tokens =
                    crate::context_breakdown::estimate_skill_frontmatter_tokens(
                        &name,
                        &document.metadata.description,
                        document.metadata.when_to_use.as_deref().unwrap_or(""),
                    );
                row.name = name;
                rows.push(row);
            }
        }
    }
    group_panel_rows(rows)
}

/// The plugin directory list for the panel — the same
/// `.codeness/plugins`/`.claude/plugins` plus session dirs the command catalog
/// walks (`command_registry::plugin_directories`, which is private).
fn plugin_panel_directories(project: &Path, plugin_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut directories = vec![
        project.join(".codeness/plugins"),
        project.join(".claude/plugins"),
    ];
    for directory in plugin_dirs {
        if !directories.iter().any(|existing| existing == directory) {
            directories.push(directory.clone());
        }
    }
    directories
}

/// Render the collected panel, the `/skills` menu's content as plain CLI text.
///
/// Mirrors `SkillsMenu`'s content decisions: the total header (`plural`,
/// `:147-153`), one section per non-empty group in render order with its
/// `<Display> skills` title and root subtitle (`:134-136`), and per-skill rows
/// `name · pluginName · ~N description tokens` (`:226-229`). The token figure
/// is formatted as a plain integer rather than legacy's `formatTokens`
/// compressor (`src/utils/format.ts:133-135`, unported here) because every
/// other token figure this build prints is an integer.
pub fn render_skill_panel(groups: &[SkillPanelGroup]) -> String {
    let total: usize = groups.iter().map(|group| group.skills.len()).sum();
    let mut out = format!(
        "Skills ({} {})\n",
        total,
        if total == 1 { "skill" } else { "skills" }
    );
    if total == 0 {
        out.push_str("Create skills in .codeness/skills/ or ~/.codeness/skills/\n");
        return out;
    }
    for group in groups {
        out.push('\n');
        if group.subtitle_roots.is_empty() {
            out.push_str(&group.title);
            out.push('\n');
        } else {
            let roots = group
                .subtitle_roots
                .iter()
                .map(|root| root.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("{} ({})\n", group.title, roots));
        }
        for row in &group.skills {
            let mut line = format!("  /{}", row.name);
            if let Some(plugin) = &row.plugin_name {
                line.push_str(&format!(" · {plugin}"));
            }
            line.push_str(&format!(
                " · ~{} description tokens · {}\n",
                row.description_tokens,
                row.loaded_from.as_legacy_str()
            ));
            out.push_str(&line);
        }
    }
    out
}

/// The whole panel for a project: collect, group, render.
pub fn skill_panel_for(project: &Path, plugin_dirs: &[PathBuf]) -> String {
    render_skill_panel(&collect_skill_panel_rows(project, plugin_dirs))
}

// ---------------------------------------------------------------------------
// Discovery roots — single source of truth
// ---------------------------------------------------------------------------

/// Config directory names probed inside a **project** ancestor directory.
///
/// Legacy reads project skills from exactly one generation:
/// `getProjectDirsUpToHome('skills', cwd)` joins `current, '.claude', subdir`
/// (`src/utils/markdownConfigLoader.ts:253`). `.codeness` is this port's own
/// generation and is listed first so the Rust-native directory wins, matching
/// the precedence `command_registry.rs` has always documented ("`.codeness` wins
/// over `.claude`", `rust/command_registry.rs:750`).
///
/// `.doge` is deliberately **not** here. `getSkillsPath('projectSettings')`
/// does return the literal `.doge/skills` (`src/skills/loadSkillsDir.ts:88`),
/// but that function feeds only the `/skills` menu label
/// (`src/components/skills/SkillsMenu.tsx:43`) and the file watcher
/// (`src/utils/skills/skillChangeDetector.ts:198`); the loader itself never
/// reads a project-level `.doge/`. A root that no legacy loader reads is not
/// something three Rust surfaces should disagree about — see `skill_roots_for`.
const PROJECT_CONFIG_DIRS: [&str; 2] = [".codeness", ".claude"];

/// Directory names probed under the filesystem home, **in addition to** the
/// resolved config home, in precedence order.
///
/// `.claude` is the only one listed: it is a live generation name in the legacy
/// loader itself (`<managed>/.claude/skills`, `loadSkillsDir.ts:641`; the
/// `--add-dir` roots at `:668,703`), and this Rust tree accepts it everywhere
/// user config is discovered (`rust/agents.rs:2740`, `rust/commands.rs:7231`).
///
/// `~/.doge/skills` is *not* listed here — it is the resolved config home and so
/// arrives as [`SkillRootContext::config_home`]. Legacy's user root is
/// `join(getClaudeConfigHomeDir(), 'skills')` (`src/skills/loadSkillsDir.ts:640`)
/// where `getClaudeConfigHomeDir()` is
/// `process.env.CLAUDE_CONFIG_DIR ?? join(homedir(), '.doge')`
/// (`src/utils/envUtils.ts:10`). Listing `.doge` a second time here would keep
/// reading `~/.doge/skills` after an operator pointed `CLAUDE_CONFIG_DIR`
/// somewhere else, which legacy does not do.
const HOME_COMPAT_DIRS: [&str; 1] = [".claude"];

/// Injectable inputs for [`skill_roots_for`], so a test — and any surface outside
/// this module — can prove the exact ordered root list without touching the
/// real home or policy directory. Only `project` is mandatory; every other field
/// is `Option` so a caller can withhold a root (no home resolvable → no user
/// roots) rather than fake one.
#[derive(Clone, Debug)]
pub struct SkillRootContext<'a> {
    /// The session's working directory — the bottom of the project walk.
    pub project: Option<&'a Path>,
    /// `CODENESS_CONFIG_DIR` or `~/.codeness`: this CLI's own writable home.
    pub codeness_home: Option<&'a Path>,
    /// `CLAUDE_CONFIG_DIR` or `~/.doge`: legacy's `getClaudeConfigHomeDir()`,
    /// which is where its **one and only** user skills root points.
    pub config_home: Option<&'a Path>,
    /// The filesystem home; the project walk never reaches it.
    pub home: Option<&'a Path>,
    /// The admin-owned policy directory.
    pub managed_dir: Option<&'a Path>,
    /// `CLAUDE_CODE_DISABLE_POLICY_SKILLS` (`src/skills/loadSkillsDir.ts:686`).
    pub policy_disabled: bool,
    /// The stop boundary for the project walk — legacy's `resolveStopBoundary`.
    /// `None` lets the walk run up to home, which is what happens outside a repo.
    pub git_root: Option<&'a Path>,
    /// Walk ancestors above `project`. False when the walk has no safe
    /// terminating boundary (neither home nor a git root is known).
    pub walk_ancestors: bool,
}

fn paths_agree(left: &Path, right: &Path) -> bool {
    let (a, b) = (left.to_string_lossy(), right.to_string_lossy());
    if cfg!(windows) {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

/// Resolve a root to the directory it names, including through a symlinked
/// ancestor. A root that does not exist yet resolves its longest existing
/// ancestor and re-appends the missing tail.
fn resolved_root(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let mut suffix: Vec<&std::ffi::OsStr> = Vec::new();
    let mut current = path;
    loop {
        let Some(name) = current.file_name() else {
            return path.to_path_buf();
        };
        suffix.push(name);
        let Some(parent) = current.parent() else {
            return path.to_path_buf();
        };
        current = parent;
        if let Ok(canonical) = fs::canonicalize(current) {
            let mut resolved = canonical;
            for name in suffix.iter().rev() {
                resolved.push(*name);
            }
            return resolved;
        }
    }
}

/// Whether two root spellings name the same directory. The fast path keeps the
/// common case free of filesystem calls.
fn same_root(left: &Path, right: &Path) -> bool {
    left == right || paths_agree(&resolved_root(left), &resolved_root(right))
}

/// The nearest directory at or above `start` holding a `.git` entry.
///
/// Approximates legacy's `findGitRoot` half of `resolveStopBoundary`
/// (`src/utils/markdownConfigLoader.ts:191-220`); the submodule/worktree
/// canonical-repo refinement is not ported, so a nested repo stops the walk
/// here where legacy would skip past it to the session's project root.
fn git_root_upwards(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            return Some(directory.to_path_buf());
        }
        current = directory.parent();
    }
    None
}

/// The project directories legacy loads skills from, most specific first.
///
/// Mirrors `getProjectDirsUpToHome` (`src/utils/markdownConfigLoader.ts:234-289`)
/// in the same order that loop runs: stop **before** home (home is the user
/// root, never a project root); probe the current directory; stop **after** the
/// boundary git root, so the repo root itself *is* probed and nothing above it
/// is (`:269-275`); then climb. Like legacy's loop, the filesystem root is
/// probed once before the climb ends at `:281-283` — its `.claude/skills` is
/// filtered by existence downstream, which is what keeps it harmless.
///
/// Unlike legacy there is no `statSync` existence filter here: this returns the
/// candidate roots and every consumer skips the ones that are not on disk
/// (`skills::discover` via a failed `read_dir`, `SkillSources::discover` via
/// `is_dir()`), so what each surface *sees* is identical while the list itself
/// stays checkable without creating directories to disprove a negative.
fn project_skill_dirs(ctx: &SkillRootContext<'_>) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    let home = ctx.home.map(crate::markdown_config::DirectoryBoundary::new);
    let mut current: Option<&Path> = ctx.project;
    while let Some(directory) = current {
        if home.as_ref().is_some_and(|home| home.matches(directory)) {
            break;
        }
        directories.push(directory.to_path_buf());
        if let Some(stop) = ctx.git_root {
            if paths_agree(directory, stop) {
                break;
            }
        }
        if !ctx.walk_ancestors {
            break;
        }
        current = match directory.parent() {
            Some(parent) if !paths_agree(parent, directory) => Some(parent),
            _ => None,
        };
    }
    directories
}

/// **The** skill discovery root list, in precedence order, shared by every
/// entry point: `/` dispatch, the command catalog, and the model-facing
/// `Skill` tool.
///
/// Order is legacy's combine order —
/// `[managed, user, ...project, ...additional, legacyCommands]`
/// (`src/skills/loadSkillsDir.ts:717-723`) — and legacy resolves a name
/// collision first-wins over that array (`findCommand` uses
/// `Array.prototype.find`, `src/commands.ts:700`), so a policy skill beats a
/// user skill, a user skill beats a project skill, and the *deepest* project
/// directory wins because `getProjectDirsUpToHome` returns "most specific
/// (cwd) to least specific" (`src/utils/markdownConfigLoader.ts:232`).
/// [`discover`] honors the same first-wins rule over this list.
///
/// Callers that also accept `--add-dir` style paths append them afterwards
/// (`src/skills/loadSkillsDir.ts:668,703`), which keeps them lowest of the
/// skills sources and above the legacy `commands/` directory.
pub(crate) fn skill_roots_for(ctx: &SkillRootContext<'_>) -> Vec<PathBuf> {
    skill_roots_tagged_for(ctx)
        .into_iter()
        .map(|root| root.path)
        .collect()
}

/// [`skill_roots_for`] with the provenance each root's loader asserts.
///
/// Legacy hands `loadSkillsFromSkillsDir` a fresh `source` per root call
/// (`src/skills/loadSkillsDir.ts:688` policy, `:690` user, `:695`/`:704`
/// project) while the loader itself pins `loadedFrom: 'skills'` for every
/// skill it returns (`:467`). So every root this walk produces is
/// `SkillLoadedFrom::Skills` — the other loader arms (`'commands_DEPRECATED'`,
/// `'plugin'`, `'mcp'`) come from loaders this function does not walk — and
/// the only axis that differs per root is the configuration scope. This is the
/// single place that pairing is asserted for the default root list; the
/// `/skills` panel (`render_skill_panel`) is its consumer.
pub(crate) fn skill_roots_tagged_for(ctx: &SkillRootContext<'_>) -> Vec<SkillRoot> {
    let mut roots = SkillRootList::default();

    // 1. Policy/managed, first and highest. `loadSkillsDir.ts:641,688`.
    if !ctx.policy_disabled {
        if let Some(managed) = ctx.managed_dir {
            roots.push(
                managed.join(".claude").join("skills"),
                SkillProvenance {
                    loaded_from: SkillLoadedFrom::Skills,
                    source: SkillSource::PolicySettings,
                },
            );
        }
    }
    // 2. User roots, in this order:
    //    a) the Rust CLI's own home, so `~/.codeness/skills` wins the same way
    //       `.codeness` wins at project level;
    //    b) `config_home`, which is legacy's single authoritative user root
    //       (`loadSkillsDir.ts:640` + `envUtils.ts:10`), i.e. `~/.doge/skills`
    //       by default and `$CLAUDE_CONFIG_DIR/skills` when set;
    //    c) the `~/.claude` compatibility generation.
    // `loadSkillsDir.ts:690`.
    let user_provenance = SkillProvenance {
        loaded_from: SkillLoadedFrom::Skills,
        source: SkillSource::UserSettings,
    };
    if let Some(codeness_home) = ctx.codeness_home {
        roots.push(codeness_home.join("skills"), user_provenance);
    }
    if let Some(config_home) = ctx.config_home {
        roots.push(config_home.join("skills"), user_provenance);
    }
    if let Some(home) = ctx.home {
        for name in HOME_COMPAT_DIRS {
            // Deduped against (b): when `CLAUDE_CONFIG_DIR` points at
            // `~/.claude`, both rules name the same directory and it must not
            // occupy two precedence slots.
            roots.push(home.join(name).join("skills"), user_provenance);
        }
    }
    // 3. Project walk, deepest first, then each generation in order.
    for directory in project_skill_dirs(ctx) {
        for name in PROJECT_CONFIG_DIRS {
            roots.push(
                directory.join(name).join("skills"),
                SkillProvenance {
                    loaded_from: SkillLoadedFrom::Skills,
                    source: SkillSource::ProjectSettings,
                },
            );
        }
    }
    roots.finish()
}

/// Order-preserving dedup: the first occurrence of a path wins, because that is
/// the position that decides a name collision — and with it, the provenance the
/// collision resolves under.
#[derive(Default)]
struct SkillRootList {
    roots: Vec<SkillRoot>,
}

impl SkillRootList {
    fn push(&mut self, path: PathBuf, provenance: SkillProvenance) {
        if !self.roots.iter().any(|root| same_root(&root.path, &path)) {
            self.roots.push(SkillRoot {
                path,
                provenance: Some(provenance),
            });
        }
    }

    fn finish(self) -> Vec<SkillRoot> {
        self.roots
    }
}

/// Resolve [`skill_roots_for`] against the real process environment.
pub(crate) fn skill_roots(project: &Path) -> Vec<PathBuf> {
    with_root_context(project, skill_roots_for)
}

/// The tagged equivalent of [`skill_roots`]: the same env-resolved context,
/// with each root's loader-asserted provenance attached. This is the producer
/// side of the `/skills` panel (`collect_skill_panel`), which cannot group a
/// skill it cannot attribute.
pub(crate) fn skill_roots_tagged(project: &Path) -> Vec<SkillRoot> {
    with_root_context(project, skill_roots_tagged_for)
}

/// Build the [`SkillRootContext`] from the process environment and run `f`
/// against it. One place resolves `CODENESS_CONFIG_DIR` / `CLAUDE_CONFIG_DIR` /
/// the managed dir / the git boundary so the tagged and untagged root lists
/// cannot drift apart.
fn with_root_context<T>(project: &Path, f: impl FnOnce(&SkillRootContext<'_>) -> T) -> T {
    let env_home = |var: &str| {
        std::env::var_os(var)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = crate::config::home_dir();
    let codeness_home =
        env_home("CODENESS_CONFIG_DIR").or_else(|| home.as_ref().map(|h| h.join(".codeness")));
    let config_home =
        env_home("CLAUDE_CONFIG_DIR").or_else(|| home.as_ref().map(|h| h.join(".doge")));
    let managed_dir = crate::config::managed_settings_dir();
    let git_root = git_root_upwards(project);
    let policy_disabled = is_env_truthy(
        std::env::var("CLAUDE_CODE_DISABLE_POLICY_SKILLS")
            .ok()
            .as_deref(),
    );
    let ctx = SkillRootContext {
        project: Some(project),
        codeness_home: codeness_home.as_deref(),
        config_home: config_home.as_deref(),
        home: home.as_deref(),
        managed_dir: Some(&managed_dir),
        policy_disabled,
        git_root: git_root.as_deref(),
        // Legacy's walk is bounded by home; without it resolved there is no
        // boundary to stop at, so only the cwd itself is probed
        // (`markdownConfigLoader.ts:244-251`).
        walk_ancestors: home.is_some(),
    };
    f(&ctx)
}

/// `isEnvTruthy` (`src/utils/envUtils.ts:32-37`).
fn is_env_truthy(value: Option<&str>) -> bool {
    match value {
        Some(value) => {
            let normalized = value.trim().to_ascii_lowercase();
            normalized == "1" || normalized == "true" || normalized == "yes" || normalized == "on"
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Skill change detection — `src/utils/skills/skillChangeDetector.ts`
// ---------------------------------------------------------------------------

/// `FILE_STABILITY_THRESHOLD_MS` (`skillChangeDetector.ts:27`): how long a
/// write must hold still before a reload counts.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const FILE_STABILITY_THRESHOLD: Duration = Duration::from_millis(1000);

/// `FILE_STABILITY_POLL_INTERVAL_MS` (`skillChangeDetector.ts:32`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const FILE_STABILITY_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// `RELOAD_DEBOUNCE_MS` (`skillChangeDetector.ts:42`): rapid changes collapse
/// into one reload.
pub const RELOAD_DEBOUNCE: Duration = Duration::from_millis(300);

/// `POLLING_INTERVAL_MS` (`skillChangeDetector.ts:49`): Bun's watcher polls
/// every 2s, and so does this port. The floor between two filesystem scans.
pub const SKILL_POLLING_INTERVAL: Duration = Duration::from_millis(2000);

/// Chokidar's `depth: 2` (`skillChangeDetector.ts:113`): a skill is
/// `skill-name/SKILL.md`, and a `/commands/` entry is `command.md`.
const SKILL_WATCH_DEPTH: usize = 2;

/// The cheap identity of one watched file: its length and modification time.
///
/// Legacy learns about an edit from a filesystem event rather than a
/// signature, but chokidar's `awaitWriteFinish` itself compares size and mtime
/// to decide a write has settled. With no event backend in this tree, the
/// signature is the observation, and the two constants above give it the same
/// settling window. A rewrite that preserves **both** size and mtime is
/// invisible here; hashing every skill file every 2s would cost far more than
/// the event it recovers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillFileSignature {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

/// What happened to one watched path between two scans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillChangeKind {
    Added,
    Modified,
    Removed,
}

/// One changed path, as legacy's `add` / `change` / `unlink` handlers see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillChange {
    pub path: PathBuf,
    pub kind: SkillChangeKind,
}

/// A settled batch the caller reloads from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillReloadBatch {
    pub changes: Vec<SkillChange>,
    /// Bumped once per applied reload. Legacy's observable effect is
    /// `clearSkillCaches()` + `clearCommandsCache()` + `resetSentSkillNames()`;
    /// consumers that cache a skill list compare this value instead of
    /// reaching into the modules that own those caches.
    pub generation: u64,
    /// A blocking `ConfigChange` hook refused the reload
    /// (`skillChangeDetector.ts:267-273`). The batch is still returned so the
    /// caller can log it; the generation is unchanged and subscribers are not
    /// notified.
    pub blocked: bool,
    /// `paths[0]`, the representative legacy passes to
    /// `executeConfigChangeHooks('skills', paths[0])` (`:267`).
    pub hook_source: Option<PathBuf>,
}

/// Timing overrides for tests, mirroring `resetForTesting`'s object
/// (`skillChangeDetector.ts:284-289`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillWatchTimings {
    pub poll_interval: Duration,
    pub reload_debounce: Duration,
}

impl Default for SkillWatchTimings {
    fn default() -> Self {
        Self {
            poll_interval: SKILL_POLLING_INTERVAL,
            reload_debounce: RELOAD_DEBOUNCE,
        }
    }
}

/// The polling successor to legacy's chokidar watcher
/// (`skillChangeDetector.ts:85-141`).
///
/// The public surface follows the module's four exports — [`Self::initialize`],
/// [`Self::dispose`], [`Self::subscribe`], [`Self::reset_for_testing`] — plus
/// the scan/reload split the port needs because it has no event loop:
///
/// * [`Self::poll_once`] compares a fresh snapshot and reports whether anything
///   changed. It is the cache-invalidation probe
///   ([`crate::tools::skill::SkillSources`] calls it before serving its cached
///   list).
/// * [`Self::take_reload`] waits out the debounce and produces the batch a
///   subscriber reloads from, after the caller supplies the `ConfigChange`
///   hook verdict (the hook executor stays caller-owned, exactly like every
///   other hook in this tree).
///
/// `ignoreInitial: true` is `initialize`: the tree as it stands at startup is
/// the baseline and is never reported as a change. [`Self::new`] leaves the
/// detector uninitialized; the first scan seeds the baseline and reports
/// nothing.
#[derive(Debug)]
pub struct SkillChangeDetector {
    roots: Vec<PathBuf>,
    baseline: BTreeMap<PathBuf, SkillFileSignature>,
    /// The last kind seen per path. A path added and then removed inside one
    /// batch keeps `Removed`, which is the only kind that matters to a reload.
    pending: BTreeMap<PathBuf, SkillChangeKind>,
    pending_since: Option<Instant>,
    last_scan: Option<Instant>,
    generation: u64,
    initialized: bool,
    disposed: bool,
    timings: SkillWatchTimings,
    subscribers: Vec<Sender<SkillReloadBatch>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SkillChangeDetector {
    pub fn new(roots: Vec<PathBuf>) -> Self {
        let mut unique: Vec<PathBuf> = Vec::new();
        for root in roots {
            if !unique.iter().any(|existing| same_root(existing, &root)) {
                unique.push(root);
            }
        }
        Self {
            roots: unique,
            baseline: BTreeMap::new(),
            pending: BTreeMap::new(),
            pending_since: None,
            last_scan: None,
            generation: 0,
            initialized: false,
            disposed: false,
            timings: SkillWatchTimings::default(),
            subscribers: Vec::new(),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Add a root after construction (`--add-dir`, a session plugin directory).
    /// An already-present root is ignored, matching the ordered dedup the
    /// constructor applies.
    pub fn add_root(&mut self, root: PathBuf) {
        if !self.roots.iter().any(|existing| same_root(existing, &root)) {
            // The new root has not been scanned yet. Its files must not look
            // like an edit, so they are absorbed into the baseline before the
            // root joins the watch list.
            if self.initialized {
                self.reseed_new_root(&root);
            }
            self.roots.push(root);
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn is_disposed(&self) -> bool {
        self.disposed
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// `initialize()` (`skillChangeDetector.ts:85`): observe the tree once and
    /// make it the baseline. Returns the number of watched files, so a caller
    /// can log the same "Watching for changes in — line legacy does. Calling
    /// it twice, or after [`Self::dispose`], is a no-op — legacy's `initialized`
    /// / `disposed` guards at `:86`.
    pub fn initialize(&mut self) -> usize {
        if self.initialized || self.disposed {
            return 0;
        }
        self.baseline = scan_skill_tree(&self.roots);
        self.initialized = true;
        // The baseline scan is the snapshot; the first `poll_once` still takes
        // its own observation (and may catch a change made since startup).
        self.last_scan = None;
        self.baseline.len()
    }

    /// Compare a fresh snapshot against the baseline and return the raw
    /// changes. This is the watcher event stream without the debounce.
    ///
    /// The first scan after construction seeds the baseline and returns an
    /// empty list (`ignoreInitial: true`). Unreadable files are skipped, so a
    /// permission error is never reported as a deletion — chokidar's
    /// `ignorePermissionErrors: true` (`:127`).
    pub fn scan(&mut self, now: Instant) -> Vec<SkillChange> {
        if self.disposed {
            return Vec::new();
        }
        let current = scan_skill_tree(&self.roots);
        if !self.initialized {
            self.baseline = current;
            self.initialized = true;
            self.last_scan = Some(now);
            return Vec::new();
        }
        let changes = diff_skill_tree(&self.baseline, &current);
        self.baseline = current;
        self.last_scan = Some(now);
        if !changes.is_empty() {
            for change in &changes {
                self.pending.insert(change.path.clone(), change.kind);
            }
            // The debounce window opens at the first change of a batch and is
            // not restarted by later ones — legacy's `clearTimeout` +
            // `setTimeout` restarts on every event, but the observable
            // contract is "300 ms after the last event", and a poll already
            // coalesces every event between two scans into one batch. Keeping
            // the earliest observation is the conservative choice: it can
            // delay a batch by at most one poll interval, never drop one.
            self.pending_since.get_or_insert(now);
        }
        changes
    }

    /// [`Self::scan`], throttled to [`SkillWatchTimings::poll_interval`].
    /// Returns `true` when anything changed since the previous scan.
    pub fn poll_once(&mut self, now: Instant) -> bool {
        if self
            .last_scan
            .is_some_and(|at| now.saturating_duration_since(at) < self.timings.poll_interval)
        {
            return false;
        }
        !self.scan(now).is_empty()
    }

    /// `scheduleReload`'s timer (`skillChangeDetector.ts:255-278`): once the
    /// debounce has elapsed, hand back the batch. `hook_blocked` is the
    /// `hasBlockingResult(executeConfigChangeHooks('skills', paths[0]))`
    /// verdict the caller computes; a blocked batch does not bump the
    /// generation and does not notify subscribers, exactly like legacy's early
    /// `return` at `:269-273`.
    ///
    /// Pending paths are drained in both arms: legacy clears
    /// `pendingChangedPaths` before it runs the hook (`:260-261`).
    pub fn take_reload(
        &mut self,
        now: Instant,
        hook_blocked: impl FnOnce(&[PathBuf]) -> bool,
    ) -> Option<SkillReloadBatch> {
        if self.disposed {
            return None;
        }
        self.poll_once(now);
        if self.pending.is_empty() {
            return None;
        }
        let since = self.pending_since?;
        if now.saturating_duration_since(since) < self.timings.reload_debounce {
            return None;
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_since = None;
        let changes: Vec<SkillChange> = pending
            .into_iter()
            .map(|(path, kind)| SkillChange { path, kind })
            .collect();
        let paths: Vec<PathBuf> = changes.iter().map(|change| change.path.clone()).collect();
        let hook_source = paths.first().cloned();
        let blocked = hook_blocked(&paths);
        let generation = if blocked {
            self.generation
        } else {
            self.generation += 1;
            self.generation
        };
        let batch = SkillReloadBatch {
            changes,
            generation,
            blocked,
            hook_source,
        };
        if !blocked {
            self.subscribers
                .retain_mut(|subscriber| subscriber.send(batch.clone()).is_ok());
        }
        Some(batch)
    }

    /// `subscribe()` (`skillChangeDetector.ts:169`): a receiver that yields one
    /// batch per applied reload. Dropping the receiver unsubscribes it on the
    /// next notification.
    pub fn subscribe(&mut self) -> Receiver<SkillReloadBatch> {
        let (sender, receiver) = mpsc::channel();
        self.subscribers.push(sender);
        receiver
    }

    /// `dispose()` (`skillChangeDetector.ts:146`): stop watching and drop every
    /// subscriber, whose receivers then observe a disconnect. Idempotent.
    pub fn dispose(&mut self) {
        self.disposed = true;
        self.pending.clear();
        self.pending_since = None;
        self.baseline.clear();
        self.subscribers.clear();
        self.last_scan = None;
    }

    /// `resetForTesting(overrides)` (`skillChangeDetector.ts:284`): forget the
    /// baseline and the disposed latch, and apply the timing overrides.
    pub fn reset_for_testing(&mut self, timings: Option<SkillWatchTimings>) {
        self.pending.clear();
        self.pending_since = None;
        self.baseline.clear();
        self.subscribers.clear();
        self.initialized = false;
        self.disposed = false;
        self.last_scan = None;
        self.timings = timings.unwrap_or_default();
    }

    fn reseed_new_root(&mut self, root: &Path) {
        let mut files = BTreeMap::new();
        collect_skill_files(root, 0, &mut files);
        self.baseline.extend(files);
    }
}

/// A clone keeps the observation state but not the subscribers: a cloned
/// detector has its own audience, which is how [`crate::tools::LocalTools`]
/// can derive `Clone` without two executor copies waking each other.
impl Clone for SkillChangeDetector {
    fn clone(&self) -> Self {
        Self {
            roots: self.roots.clone(),
            baseline: self.baseline.clone(),
            pending: self.pending.clone(),
            pending_since: self.pending_since,
            last_scan: self.last_scan,
            generation: self.generation,
            initialized: self.initialized,
            disposed: self.disposed,
            timings: self.timings,
            subscribers: Vec::new(),
        }
    }
}

impl Default for SkillChangeDetector {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

fn is_git_directory(name: &std::ffi::OsStr) -> bool {
    name == ".git"
}

/// Every regular file under `roots`, at most [`SKILL_WATCH_DEPTH`] levels
/// below each root. Missing roots are skipped (a watchable directory legacy
/// only adds when `fs.stat` succeeds, `skillChangeDetector.ts:171-234`).
fn scan_skill_tree(roots: &[PathBuf]) -> BTreeMap<PathBuf, SkillFileSignature> {
    let mut files = BTreeMap::new();
    for root in roots {
        collect_skill_files(root, 0, &mut files);
    }
    files
}

fn collect_skill_files(
    dir: &Path,
    depth: usize,
    files: &mut BTreeMap<PathBuf, SkillFileSignature>,
) {
    if depth > SKILL_WATCH_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if is_git_directory(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        // `fs::metadata` follows a symlink, matching chokidar's default; a
        // dangling link has no metadata and is skipped.
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            collect_skill_files(&path, depth + 1, files);
        } else if metadata.is_file() {
            files.insert(
                path,
                SkillFileSignature {
                    len: metadata.len(),
                    modified: metadata.modified().ok(),
                },
            );
        }
    }
}

fn diff_skill_tree(
    baseline: &BTreeMap<PathBuf, SkillFileSignature>,
    current: &BTreeMap<PathBuf, SkillFileSignature>,
) -> Vec<SkillChange> {
    let mut changes = Vec::new();
    for (path, signature) in current {
        match baseline.get(path) {
            None => changes.push(SkillChange {
                path: path.clone(),
                kind: SkillChangeKind::Added,
            }),
            Some(previous) if previous != signature => changes.push(SkillChange {
                path: path.clone(),
                kind: SkillChangeKind::Modified,
            }),
            Some(_) => {}
        }
    }
    for path in baseline.keys() {
        if !current.contains_key(path) {
            changes.push(SkillChange {
                path: path.clone(),
                kind: SkillChangeKind::Removed,
            });
        }
    }
    changes
}

/// The directories legacy's watcher targets (`getWatchablePaths`,
/// `skillChangeDetector.ts:171-235`), resolved against this port's roots.
///
/// Legacy's list is: user `skills` and `commands`, project `skills` and
/// `commands`, and `<add-dir>/.claude/skills`. The same five shapes are kept,
/// with this tree's generation names added:
///
/// * `codeness_home` (`~/.codeness`) is a real loader root here
///   ([`skill_roots_tagged_for`] rule 2a), so a file added there must wake the
///   same reload.
/// * Project roots are read from [`PROJECT_CONFIG_DIRS`] (`.codeness` then
///   `.claude`), the two generations [`skill_roots_for`] walks.
/// * Project `.doge/skills` is deliberately **absent**: legacy's watcher
///   watches it, but no legacy loader reads a project `.doge/` (see the
///   comment on [`PROJECT_CONFIG_DIRS`]), and a reload for a directory nothing
///   loads is pure churn. The user-level `<config_home>/commands` slot is kept
///   even though this port's command walk is project-only, because legacy
///   watches it and a future user-command loader must not need a second
///   detector.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn skill_watch_paths(project: &Path) -> Vec<PathBuf> {
    with_root_context(project, |ctx| skill_watch_paths_for(ctx, &[]))
}

/// [`skill_watch_paths`] with the context and `--add-dir` roots supplied by the
/// caller.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn skill_watch_paths_for(ctx: &SkillRootContext<'_>, additional: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        if !paths.iter().any(|existing| same_root(existing, &path)) {
            paths.push(path);
        }
    };
    if let Some(home) = ctx.codeness_home {
        push(home.join("skills"));
        push(home.join("commands"));
    }
    if let Some(home) = ctx.config_home {
        push(home.join("skills"));
        push(home.join("commands"));
    }
    if let Some(home) = ctx.home {
        push(home.join(".claude").join("skills"));
        push(home.join(".claude").join("commands"));
    }
    for directory in project_skill_dirs(ctx) {
        for name in PROJECT_CONFIG_DIRS {
            push(directory.join(name).join("skills"));
            push(directory.join(name).join("commands"));
        }
    }
    for directory in additional {
        push(directory.join(".claude").join("skills"));
        // The `--add-dir`/plugin-directory shape this port registers for
        // session skills (`main.rs:1409-1410`, `LocalTools::skill_sources`).
        push(directory.join("skills"));
    }
    paths
}

// ---------------------------------------------------------------------------
// bundled skills
// ---------------------------------------------------------------------------

/// A skill compiled into the binary, mirroring `BundledSkillDefinition`.
#[derive(Clone, Copy)]
pub struct BundledSkill {
    pub name: &'static str,
    pub description: &'static str,
    pub argument_hint: Option<&'static str>,
    pub allowed_tools: &'static [&'static str],
    pub user_invocable: bool,
    /// `disableModelInvocation`: the skill stays user-only, matching
    /// `bundledSkills.ts:85`.
    pub disable_model_invocation: bool,
    /// `whenToUse`: the discovery hint the model sees, matching
    /// `bundledSkills.ts:83`.
    pub when_to_use: Option<&'static str>,
    /// `aliases`: alternate invocation names, matching
    /// `bundledSkills.ts:79`. Lookups honor them.
    pub aliases: &'static [&'static str],
    /// `isEnabled`: lazy per-invocation visibility callback, matching
    /// `bundledSkills.ts:94`. `None` means always visible.
    pub is_enabled: Option<fn() -> bool>,
    /// Additional reference files extracted to disk on first invocation, keyed
    /// by a forward-slash relative path. The prompt is prefixed with the
    /// extraction directory so the model can read them on demand.
    pub files: &'static [(&'static str, &'static str)],
    /// Produce the prompt for one invocation. `arguments` is the raw argument
    /// string (empty when the user passed none).
    pub render: fn(&str) -> String,
}

impl BundledSkill {
    /// The invocation name, qualified like a slash command.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn invocation_name(&self) -> &'static str {
        self.name
    }

    /// Whether an invocation name resolves to this skill (name or alias).
    pub fn matches_name(&self, name: &str) -> bool {
        self.name == name || self.aliases.contains(&name)
    }

    /// The legacy `isEnabled` callback's current value.
    pub fn is_enabled_now(&self) -> bool {
        self.is_enabled.is_none_or(|enabled| enabled())
    }

    /// A display document for listing, permission checks, and plugin
    /// activation. `path` points at the extraction directory so callers that
    /// only need metadata never touch the filesystem.
    pub fn document(&self) -> SkillDocument {
        SkillDocument {
            path: bundled_skill_extract_dir(self.name),
            metadata: SkillMetadata {
                name: self.name.to_owned(),
                description: self.description.to_owned(),
                // A bundled skill's description is authored in the definition,
                // so legacy hard-codes the flag:
                // `hasUserSpecifiedDescription: true`
                // (`src/skills/bundledSkills.ts:80`).
                has_user_specified_description: true,
                user_invocable: self.user_invocable,
                allowed_tools: self
                    .allowed_tools
                    .iter()
                    .map(|tool| (*tool).to_owned())
                    .collect(),
                argument_hint: self.argument_hint.map(str::to_owned),
                paths: Vec::new(),
                // A bundled skill's identity is its name; legacy sets
                // `displayName` from the same value for file skills.
                display_name: Some(self.name.to_owned()),
                when_to_use: self.when_to_use.map(str::to_owned),
                disable_model_invocation: self.disable_model_invocation,
                aliases: self
                    .aliases
                    .iter()
                    .map(|alias| (*alias).to_owned())
                    .collect(),
                // Both axes are `'bundled'`: legacy's bundled skill builder sets
                // `source: 'bundled'` and `loadedFrom: 'bundled'` together
                // (`src/skills/bundledSkills.ts:88-89`, and the same pair at
                // `src/plugins/builtinPlugins.ts:149-150`). This is the only
                // provenance in this module that is *known* rather than asserted,
                // because a compiled-in definition has exactly one loader.
                loaded_from: Some(SkillLoadedFrom::Bundled),
                source: Some(SkillSource::Bundled),
                ..SkillMetadata::default()
            },
            prompt: (self.render)(""),
        }
    }

    /// Render this skill for one invocation, extracting reference files first.
    pub fn invoke(&self, arguments: &str) -> Result<SkillInvocation> {
        if !self.user_invocable {
            bail!("skill {} is not user-invocable", self.name);
        }
        let prompt = (self.render)(arguments.trim());
        if prompt.is_empty() {
            bail!("skill {} has an empty prompt", self.name);
        }
        let prompt = if self.files.is_empty() {
            prompt
        } else {
            match extract_bundled_skill_files(self) {
                Ok(Some(directory)) => prepend_base_dir(&prompt, &directory),
                Ok(None) | Err(_) => prompt,
            }
        };
        Ok(SkillInvocation {
            name: self.name.to_owned(),
            prompt,
            allowed_tools: self
                .allowed_tools
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect(),
            shell: None,
            hooks: None,
            skill_root: Some(bundled_skill_extract_dir(self.name)),
        })
    }
}

/// Registry of bundled skills, populated by [`init_bundled_skills`].
fn bundled_registry() -> &'static Mutex<Vec<BundledSkill>> {
    static REGISTRY: OnceLock<Mutex<Vec<BundledSkill>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

fn with_registry<T>(f: impl FnOnce(&mut Vec<BundledSkill>) -> T) -> T {
    match bundled_registry().lock() {
        Ok(mut registry) => f(&mut registry),
        Err(poisoned) => f(&mut poisoned.into_inner()),
    }
}

/// Register a bundled skill. Registering the same name twice replaces the
/// earlier definition, so `init_bundled_skills` is idempotent.
pub fn register_bundled_skill(skill: BundledSkill) {
    with_registry(|registry| {
        if let Some(existing) = registry.iter_mut().find(|entry| entry.name == skill.name) {
            *existing = skill;
            return;
        }
        registry.push(skill);
    });
}

/// Every registered bundled skill, in **registration order**.
///
/// `getBundledSkills` (`src/skills/bundledSkills.ts:105-107`) returns
/// `[...bundledSkills]` — the array `registerBundledSkill` pushes onto
/// (`:98`) — so the order is `initBundledSkills`' own
/// (`src/skills/bundled/index.ts:24-79`), not alphabetical. Sorting by name
/// here used to be this port's own choice, and it is observable: the
/// registration list is not sorted (`update-config`, `keybindings-help`,
/// `verify`, —, so a sorted registry reordered the bundled tail of the
/// per-turn skill listing against what legacy renders.
pub fn bundled_skills() -> Vec<BundledSkill> {
    with_registry(|registry| registry.clone())
}

/// Look up one bundled skill by name or alias.
///
/// The registry is consulted first so a caller can override a bundled skill,
/// then the shipped definition set (respecting its registration gate) so the
/// lookup is stable even before `init_bundled_skills` runs.
pub fn bundled_skill(name: &str) -> Option<BundledSkill> {
    with_registry(|registry| {
        registry
            .iter()
            .find(|skill| skill.matches_name(name))
            .copied()
    })
    .or_else(|| {
        bundled_definitions()
            .into_iter()
            .find(|definition| definition.gate.is_open() && definition.skill.matches_name(name))
            .map(|definition| definition.skill)
    })
}

/// The display document for a bundled skill, if it exists.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn bundled_skill_document(name: &str) -> Option<SkillDocument> {
    bundled_skill(name).map(|skill| skill.document())
}

/// Render a bundled skill for one invocation.
pub fn invoke_bundled(name: &str, arguments: &str) -> Result<SkillInvocation> {
    bundled_skill(name)
        .with_context(|| format!("bundled skill not found: {name}"))?
        .invoke(arguments)
}

/// Drop every registered bundled skill. Used by tests and by callers that want
/// to install a different bundled set.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_bundled_skills() {
    with_registry(Vec::clear);
}

/// Register every bundled skill that ships with the CLI. Idempotent.
///
/// Mirrors `initBundledSkills` in `src/skills/bundled/index.ts`: the ten
/// unconditional registrations, the five of those whose register function
/// returns early unless `USER_TYPE=ant`, and the gated registrations whose
/// `feature(...)` / runtime guard is open.
pub fn init_bundled_skills() {
    for skill in bundled_definitions() {
        if !skill.gate.is_open() {
            continue;
        }
        register_bundled_skill(skill.skill);
    }
}

/// Whether the legacy `USER_TYPE=ant` gate is active.
pub fn is_ant_user() -> bool {
    std::env::var("USER_TYPE").is_ok_and(|value| value == "ant")
}

/// Whether a legacy `feature('<name>')` build flag is enabled.
///
/// The Rust CLI has no bun feature bundle, so every build feature is absent
/// and its registration stays closed — the same documented posture other
/// Rust modules take for `KAIROS` (`rust/commands.rs:7976-7980`).
pub fn build_feature_enabled(_name: &str) -> bool {
    false
}

/// Registration gate of one bundled skill, mirroring the guards around
/// `registerBundledSkill` in `src/skills/bundled/index.ts:24-79` and inside
/// each skill's own `register*` function.
#[derive(Clone, Copy, Debug)]
pub enum BundledGate {
    /// Registered unconditionally.
    Always,
    /// The skill's register function returns early unless `USER_TYPE=ant`
    /// (e.g. `verify.ts:13`, `loremIpsum.ts:235`, `skillify.ts:159`).
    Ant,
    /// `feature('<name>')` build flag. Absent in this build, so the skill is
    /// not registered until the gated surface is ported.
    Feature(&'static str),
    /// Runtime registration predicate, e.g. `shouldAutoEnableClaudeInChrome()`.
    Runtime(fn() -> bool),
}

impl PartialEq for BundledGate {
    /// Hand-written because deriving `PartialEq` on a function pointer would
    /// compare addresses, which codegen does not guarantee to be unique.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Always, Self::Always) | (Self::Ant, Self::Ant) => true,
            (Self::Feature(left), Self::Feature(right)) => left == right,
            (Self::Runtime(left), Self::Runtime(right)) => std::ptr::fn_addr_eq(*left, *right),
            _ => false,
        }
    }
}

impl Eq for BundledGate {}

impl BundledGate {
    /// Whether the skill registers under the current environment.
    pub fn is_open(self) -> bool {
        match self {
            Self::Always => true,
            Self::Ant => is_ant_user(),
            Self::Feature(name) => build_feature_enabled(name),
            Self::Runtime(predicate) => predicate(),
        }
    }
}

/// A bundled skill plus its registration gate.
pub struct BundledDefinition {
    pub skill: BundledSkill,
    pub gate: BundledGate,
}

/// Deterministic per-process extraction root for bundled skill files.
pub fn get_bundled_skills_root() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!(
            "codeness-bundled-skills-{}-{nonce}",
            std::process::id()
        ))
    })
    .clone()
}

/// Directory a bundled skill's reference files are extracted into.
pub fn bundled_skill_extract_dir(skill_name: &str) -> PathBuf {
    get_bundled_skills_root().join(sanitize_skill_dir_name(skill_name))
}

/// A bundled skill name becomes one directory component, never a path.
fn sanitize_skill_dir_name(name: &str) -> String {
    let mut sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() || matches!(sanitized.as_str(), "." | "..") {
        sanitized = "_skill".to_owned();
    }
    sanitized
}

/// Write a bundled skill's reference files to disk. Returns the directory, or
/// `None` when the skill has no files or the write failed (the skill still
/// works, just without the base-directory prefix).
pub fn extract_bundled_skill_files(skill: &BundledSkill) -> Result<Option<PathBuf>> {
    if skill.files.is_empty() {
        return Ok(None);
    }
    let directory = bundled_skill_extract_dir(skill.name);
    for (relative, content) in skill.files {
        let target = resolve_skill_file_path(&directory, relative)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        fs::write(&target, content)
            .with_context(|| format!("could not write {}", target.display()))?;
    }
    Ok(Some(directory))
}

/// Normalize and validate a skill-relative path; rejects traversal and
/// absolute paths.
pub fn resolve_skill_file_path(base_dir: &Path, relative: &str) -> Result<PathBuf> {
    let bytes = relative.as_bytes();
    let windows_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if relative.is_empty()
        || Path::new(relative).is_absolute()
        || windows_drive
        || relative
            .chars()
            .any(|character| character.is_control() || character == ':')
        || relative
            .split(['/', '\\'])
            .any(|part| part == ".." || part.is_empty())
    {
        bail!("bundled skill file path escapes skill dir: {relative}");
    }
    Ok(base_dir.join(relative))
}

/// Prefix a prompt with the extraction directory, matching `prependBaseDir`.
pub fn prepend_base_dir(prompt: &str, base_dir: &Path) -> String {
    format!(
        "Base directory for this skill: {}\n\n{prompt}",
        base_dir.display()
    )
}

// ---------------------------------------------------------------------------
// The model-facing skill listing — SkillTool/prompt.ts:20-171
// ---------------------------------------------------------------------------

/// Skill listing gets 1% of the context window, in characters
/// (`SkillTool/prompt.ts:21`).
pub const SKILL_BUDGET_CONTEXT_PERCENT: f64 = 0.01;
/// `CHARS_PER_TOKEN` (`SkillTool/prompt.ts:22`).
pub const CHARS_PER_TOKEN: u64 = 4;
/// `DEFAULT_CHAR_BUDGET` (`SkillTool/prompt.ts:23`) — 1% of 200k × 4.
pub const DEFAULT_CHAR_BUDGET: u64 = 8_000;
/// Per-entry hard cap (`SkillTool/prompt.ts:29`). The listing is for discovery
/// only — `Skill` loads the full body on invoke — so a verbose `whenToUse`
/// wastes turn-1 cache-creation tokens without improving match rate.
pub const MAX_LISTING_DESC_CHARS: usize = 250;
/// `MIN_DESC_LENGTH` (`SkillTool/prompt.ts:67`): below this the non-bundled
/// entries drop their descriptions entirely.
const MIN_DESC_LENGTH: i64 = 20;

/// One entry of the skill listing. The four fields are exactly what
/// `formatCommandsWithinBudget` reads off a legacy `Command`
/// (`SkillTool/prompt.ts:71-171`): `name`, `description`, the separate
/// `whenToUse` it appends, and the `type`/`source` pair that decides whether an
/// entry is *bundled* (never truncated).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillListingEntry {
    pub name: String,
    pub description: String,
    /// Legacy `cmd.whenToUse`. `None` and `Some("")` are the same thing to the
    /// formatter — it tests the field for JS truthiness (`:37`), so an empty
    /// string takes the no-suffix branch.
    pub when_to_use: Option<String>,
    /// Legacy `cmd.type === 'prompt' && cmd.source === 'bundled'` (`:98`).
    /// Pre-collapsed to one bool because those are the only two reads: a
    /// non-`prompt` command is `false` here even when its `source` is
    /// `'bundled'`, which the golden row
    /// `non_prompt_type_bundled_is_not_bundled_index` pins.
    pub bundled: bool,
}

/// `getSkillToolCommands(cwd)` (`src/commands.ts:569-589`): the commands the
/// `Skill` tool advertises, in the shape the model-facing listing renders.
///
/// This is the LISTING half of the catalog [`collect_skill_panel_rows`] renders
/// for `/skills`, and the two filters differ on purpose. Legacy's listing filter
/// (`:574-587`) keeps a command when
///
///   * `cmd.type === 'prompt'` — every document this walk yields is one, and the
///     `/commands/` arm tests `CommandType::Prompt` the way the panel does;
///   * `cmd.disableModelInvocation` is falsy — a user-only skill is not offered
///     to the model (`SkillMetadata::disable_model_invocation`);
///   * `cmd.source !== 'builtin'` — inert: [`SkillSource`] has no `builtin` arm,
///     because a built-in *command* is not a skill (see that enum's doc);
///   * `loadedFrom` is `'bundled'`, `'skills'` or `'commands_DEPRECATED'`
///     **or** the command carries a user-specified description or a `whenToUse`.
///     That last clause is the one that keeps a plugin skill with no real
///     description out of the listing; it reads
///     [`SkillMetadata::has_user_specified_description`], which this module
///     derives exactly as `coerceDescriptionToString` does.
///
/// Order is `loadAllCommands`' own (`src/commands.ts:468-476`), and it is NOT
/// the panel's order — the two differ in where bundled skills sit:
///
/// ```text
/// [...bundledSkills, ...builtinPluginSkills, ...skillDirCommands,
///  ...workflowCommands, ...pluginCommands, ...pluginSkills, ...COMMANDS()]
/// ```
///
/// `skillDirCommands` is `getSkillDirCommands` (`loadSkillsDir.ts:717-723`):
/// managed, user, project ancestors, `--add-dir`, and the legacy `/commands/`
/// walk last — which is exactly the tagged-roots-then-registry order below.
/// Bundled skills come **first**, not last: `getBundledSkills` is a plain copy
/// of the push-ordered registry (`bundledSkills.ts:98,105-107`), so bundled
/// entries lead the array in `initBundledSkills` order
/// (`src/skills/bundled/index.ts:24-79`). That position is load-bearing and not
/// cosmetic: the listing keeps ONE entry per name, so with bundled last a user
/// skill called `simplify` would shadow the compiled-in `simplify`, while
/// legacy — bundled first — keeps the bundled one. The earlier form of this
/// function appended them and asserted legacy "gives no anchor" for the
/// position; `:468-476` is that anchor.
///
/// NOT folded in here: `getMcpSkillCommands` (`:2675-2677`) is **not a gap in
/// this build**. Legacy gates it on `feature('MCP_SKILLS')` (`:558`), and that
/// literal measures FALSE in the restored tree — `.tmp-vim-probe/
/// feature-all-gates.json` records `"MCP_SKILLS": "FALSE"` with
/// `truthy: [], falsyCount: 87`, i.e. every `feature()` in `src/` is closed
/// — so `getMcpSkillCommands` returns `[]` unconditionally and the
/// `uniqBy([...localCommands, ...mcpSkills], 'name')` at `:2674` is the identity
/// function. There is nothing to port until the flag is open. The keep-list
/// below still treats an `mcp`-provenance command the way `:582-586` does, so an
/// MCP skill that *did* arrive would list only on an explicit description.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn skill_tool_commands(project: &Path) -> Vec<SkillListingEntry> {
    skill_tool_commands_with_plugin_dirs(project, &[])
}

/// [`skill_tool_commands`] with the session's resolved plugin directories — the
/// same list the `Skill` tool resolves an invocation against
/// (`command_registry::lookup_in_with_plugins`), so the model cannot be offered
/// a plugin skill it cannot invoke.
///
/// Legacy needs no such argument: `getSkillToolCommands(cwd)` → `getCommands(cwd)`
/// already merges `loadPluginCommands()`' output, so a plugin's skills enter the
/// listing with the `plugin` provenance the filter at `src/commands.ts:574-587`
/// requires. This port keeps plugin discovery out of the roots walk (a plugin
/// directory is a *plugin*, not a skill root), so the caller has to hand the
/// resolved directories in — [`crate::plugins::active_plugin_dirs`] at startup,
/// `--plugin-dir` and the installed/enabled set included.
///
/// The project-local `.codeness/plugins` and `.claude/plugins` roots are searched
/// either way ([`plugin_panel_directories`]), so an empty list is "no session or
/// user plugins", not "no plugins". Plugin skills keep the panel's qualified
/// identity (`<plugin>:<skill>`), are deduped against every earlier entry by that
/// name, and are subject to the legacy listing filter — a plugin skill with no
/// explicit description and no `whenToUse` stays out, exactly as
/// `hasUserSpecifiedDescription` decides it in `src/commands.ts:584`.
pub(crate) fn skill_tool_commands_with_plugin_dirs(
    project: &Path,
    plugin_dirs: &[PathBuf],
) -> Vec<SkillListingEntry> {
    skill_tool_commands_with_plugin_dir_resolver(project, || plugin_dirs.to_vec())
}

/// [`skill_tool_commands_with_plugin_dirs`] with the directory list fetched
/// through a closure the host supplies, so a per-turn call re-resolves instead
/// of replaying a startup snapshot.
///
/// The staleness this fixes: `ToolRegistry::plugin_dirs` (`rust/main.rs:9347`)
/// is filled from `plugins::active_plugin_dirs` once, at startup, and
/// `refresh_after_plugin_reload` copies the *caller's* list back into it
/// (`rust/main.rs:4256`) — which is the same startup list. So a plugin that a
/// mid-session `install` or `/plugin enable` turns on never reaches the listing
/// until the process restarts, while legacy re-reads: `/reload-plugins` runs
/// `refreshActivePlugins`, whose `clearAllCaches()` → `clearCommandsCache()` →
/// `getSkillToolCommands.cache.clear()` chain (`src/utils/plugins/refresh.ts:76`,
/// `src/utils/plugins/cacheUtils.ts:44-50`, `src/commands.ts:531-534`) makes the
/// next `getSkillToolCommands(cwd)` call `loadAllPluginsCacheOnly()` again
/// (`loadPluginCommands.ts:847`). Legacy has no snapshot to go stale because the
/// plugin set is a *library* call, not session state.
///
/// Taking the resolver as a parameter is what lets that live here rather than in
/// `plugins.rs`: this module never needs plugin-resolution *internals*, only a
/// fresh `Vec<PathBuf>`, and `plugins::active_plugin_dirs(&options)` is public.
/// The host passes `|| plugins::active_plugin_dirs(options).unwrap_or_default()`
/// (or its own `--plugin-dir`-aware equivalent) and the re-resolution happens
/// once per call, i.e. once per turn. The exact `main.rs` patch is in
/// `.loop/windows-align/lanes/L1b-main-patch.md`.
///
/// `FnOnce` rather than `Fn`: each call consumes the closure, so the compiler
/// rejects a caller that captures a `&mut` it would then have to reuse — the
/// one-shot shape is the contract.
pub(crate) fn skill_tool_commands_with_plugin_dir_resolver(
    project: &Path,
    resolve_plugin_dirs: impl FnOnce() -> Vec<PathBuf>,
) -> Vec<SkillListingEntry> {
    skill_tool_commands_with_roots_and_resolver(
        project,
        resolve_plugin_dirs,
        &skill_roots_tagged(project),
    )
}

/// [`skill_tool_commands_with_roots`] over a freshly resolved plugin-dir list.
pub(crate) fn skill_tool_commands_with_roots_and_resolver(
    project: &Path,
    resolve_plugin_dirs: impl FnOnce() -> Vec<PathBuf>,
    roots: &[SkillRoot],
) -> Vec<SkillListingEntry> {
    let plugin_dirs = resolve_plugin_dirs();
    skill_tool_commands_with_roots(project, &plugin_dirs, roots)
}

/// [`skill_tool_commands`] with the plugin directories and the discovery roots
/// supplied by the caller, so a surface with its own root policy (a test, a
/// `--add-dir` walk) drives the same filter without resolving the real homes.
pub(crate) fn skill_tool_commands_with_roots(
    project: &Path,
    plugin_dirs: &[PathBuf],
    roots: &[SkillRoot],
) -> Vec<SkillListingEntry> {
    skill_tool_commands_with_roots_and_bare(
        project,
        plugin_dirs,
        roots,
        crate::config::is_bare_mode(),
    )
}

/// [`skill_tool_commands_with_roots`] with `isBareMode()` supplied, so the
/// plugin-arm gate's truth table is exercisable without mutating the process
/// environment or argv.
pub(crate) fn skill_tool_commands_with_roots_and_bare(
    project: &Path,
    plugin_dirs: &[PathBuf],
    roots: &[SkillRoot],
    bare: bool,
) -> Vec<SkillListingEntry> {
    let mut entries: Vec<SkillListingEntry> = Vec::new();
    let mut claimed: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Bundled skills FIRST — `loadAllCommands`' own position
    // (`src/commands.ts:468-476`); `skill_tool_commands`' doc carries the full
    // argument for why the opposite order silently reversed precedence.
    // `isEnabled` is legacy's visibility callback: a disabled bundled skill is
    // not offered.
    for skill in bundled_skills() {
        if !skill.is_enabled_now() {
            continue;
        }
        let document = skill.document();
        push_listing_entry(
            &mut entries,
            &mut claimed,
            skill.name.to_owned(),
            &document.metadata,
        );
    }
    for root in roots {
        for document in discover_tagged(std::slice::from_ref(root)) {
            push_listing_entry(
                &mut entries,
                &mut claimed,
                document.metadata.name.clone(),
                &document.metadata,
            );
        }
    }
    // The `commands_DEPRECATED` arm. Legacy admits it unconditionally
    // (`:584`), so these entries carry no description gate; a registry command
    // with an empty description still lists, which is what legacy does and what
    // `format_commands_within_budget` renders as the bare name.
    for command in crate::command_registry::discover_commands(project) {
        if command.kind != crate::commands::CommandType::Prompt {
            continue;
        }
        if !claimed.insert(command.name.clone()) {
            continue;
        }
        entries.push(SkillListingEntry {
            name: command.name.clone(),
            description: command.description.clone(),
            when_to_use: None,
            bundled: false,
        });
    }
    // Plugin skills, qualified by identity the way the panel and
    // `discover_plugin_skills_with_dirs` name them.
    //
    // The `--bare` gate is legacy's: `getPluginSkills` returns `[]` when
    // `isBareMode() && getInlinePlugins().length === 0`
    // (`src/utils/plugins/loadPluginCommands.ts:843`, the twin of the
    // plugin-*commands* gate at `:419`). `plugin_dirs` IS that inline list under
    // bare mode — `plugins::active_plugin_dirs` returns exactly
    // `options.plugin_dir` there (`rust/plugins.rs:7064-7067`) — so an empty
    // list is "bare with no explicit `--plugin-dir`", which legacy answers with
    // no plugin skills at all, project-local roots included (legacy reads no
    // project plugin directory to begin with: its sources are the marketplaces,
    // `--plugin-dir` and the builtins).
    if !plugin_arm_suppressed(bare, plugin_dirs) {
        let directories = plugin_panel_directories(project, plugin_dirs);
        for plugin in crate::plugins::discover(&directories).plugins {
            let Ok(skills) = crate::plugins::plugin_skills(&plugin) else {
                continue;
            };
            for mut document in skills {
                if document.metadata.loaded_from.is_none() {
                    document.metadata.loaded_from = Some(SkillLoadedFrom::Plugin);
                }
                if document.metadata.source.is_none() {
                    document.metadata.source = Some(SkillSource::Plugin);
                }
                let name = format!("{}:{}", plugin.name, document.metadata.name);
                push_listing_entry(&mut entries, &mut claimed, name, &document.metadata);
            }
        }
    }
    entries
}

/// `isBareMode() && getInlinePlugins().length === 0`
/// (`src/utils/plugins/loadPluginCommands.ts:419`, `:843`), read from the two
/// inputs this module has.
///
/// `bare` is `crate::config::is_bare_mode`'s answer at the call site — the
/// faithful predicate, `CLAUDE_CODE_SIMPLE` truthy or an exact `--bare` argv
/// entry (`rust/config.rs:2154-2167`), so a caller that ran with `--bare` is
/// caught whether or not bootstrap already exported the env var. It is a
/// parameter rather than a read here so the truth table is testable without
/// mutating the process environment. The inline half is `plugin_dirs`,
/// non-empty exactly when `--plugin-dir` named something (see the caller's doc).
fn plugin_arm_suppressed(bare: bool, plugin_dirs: &[PathBuf]) -> bool {
    bare && plugin_dirs.is_empty()
}

/// One command's admission into the listing. Dedupe happens BEFORE the filter —
/// legacy's filter runs over the already-deduplicated `getCommands` array — so an
/// unlisted skill still claims its identity and cannot let a later same-named
/// entry through.
fn push_listing_entry(
    entries: &mut Vec<SkillListingEntry>,
    claimed: &mut std::collections::HashSet<String>,
    name: String,
    metadata: &SkillMetadata,
) {
    if !claimed.insert(name.clone()) {
        return;
    }
    if !listed_in_skill_tool(metadata) {
        return;
    }
    entries.push(SkillListingEntry {
        name,
        description: metadata.description.clone(),
        when_to_use: metadata.when_to_use.clone(),
        // `cmd.type === 'prompt' && cmd.source === 'bundled'` (`prompt.ts:98`);
        // `loaded_from` is the only axis that distinguishes it here, because a
        // document this module yields is always a prompt command.
        bundled: metadata.loaded_from == Some(SkillLoadedFrom::Bundled),
    });
}

/// `getSkillToolCommands`' filter (`src/commands.ts:574-587`), minus the two
/// clauses that cannot fire for a document this module produces: `type` is always
/// `'prompt'`, and `source` is never `'builtin'`. `whenToUse` is tested for JS
/// truthiness, so an empty string is the same as absent.
fn listed_in_skill_tool(metadata: &SkillMetadata) -> bool {
    if metadata.disable_model_invocation {
        return false;
    }
    matches!(
        metadata.loaded_from,
        Some(
            SkillLoadedFrom::Bundled
                | SkillLoadedFrom::Skills
                | SkillLoadedFrom::CommandsDeprecated
        )
    ) || metadata.has_user_specified_description
        || metadata
            .when_to_use
            .as_deref()
            .is_some_and(|hint| !hint.is_empty())
}

/// `getCharBudget` (`SkillTool/prompt.ts:31-40`).
///
/// The environment override is `Number(process.env.SLASH_COMMAND_TOOL_CHAR_BUDGET)`
/// tested for JS **truthiness**, so `"0"`, `""` and any non-numeric string all
/// fall through to the window test. Note the order: the override wins even when
/// a context window was supplied.
///
/// The return is `f64`, not an integer, because legacy's override is `Number()`
/// VERBATIM — `SLASH_COMMAND_TOOL_CHAR_BUDGET=2.7` really does produce a budget
/// of 2.7 (the oracle's `envRows` pin it). Only the window arm floors, because
/// the source writes `Math.floor(...)` there. Truncating the override would
/// quietly change `2.7` into `2` and could flip a listing from names-only to
/// trimmed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_char_budget(context_window_tokens: Option<u64>) -> f64 {
    get_char_budget_with_env(
        context_window_tokens,
        std::env::var("SLASH_COMMAND_TOOL_CHAR_BUDGET")
            .ok()
            .as_deref(),
    )
}

/// [`get_char_budget`] with the environment supplied, so the truth table is
/// testable without touching the process environment.
pub fn get_char_budget_with_env(context_window_tokens: Option<u64>, env: Option<&str>) -> f64 {
    if let Some(value) = env.and_then(js_number_from_str)
        && value != 0.0
        && !value.is_nan()
    {
        return value;
    }
    match context_window_tokens {
        // `Math.floor(window * 4 * 0.01)` over a non-zero window. `0` is falsy in
        // JS, so a zero window takes the default-budget arm.
        Some(window) if window != 0 => {
            (window as f64 * CHARS_PER_TOKEN as f64 * SKILL_BUDGET_CONTEXT_PERCENT).floor()
        }
        _ => DEFAULT_CHAR_BUDGET as f64,
    }
}

/// ECMAScript `Number(string)` for the one env knob above: trim, empty → `+0`,
/// `Infinity`, `0x`/`0b`/`0o` prefixes, otherwise a decimal literal, otherwise
/// NaN. Deliberately not `str::parse::<f64>()`, which rejects the prefixes and
/// accepts `inf`/`NaN` spellings `Number()` maps to NaN.
fn js_number_from_str(value: &str) -> Option<f64> {
    let trimmed = value.trim_matches(|c: char| {
        matches!(
            c as u32,
            0x09 | 0x0a
                | 0x0b
                | 0x0c
                | 0x0d
                | 0x20
                | 0xa0
                | 0x1680
                | 0x2028
                | 0x2029
                | 0x202f
                | 0x205f
                | 0x3000
                | 0xfeff
        )
    });
    if trimmed.is_empty() {
        return Some(0.0);
    }
    let (sign, unsigned) = match trimmed.as_bytes().first() {
        Some(b'+') => (1.0, &trimmed[1..]),
        Some(b'-') => (-1.0, &trimmed[1..]),
        _ => (1.0, trimmed),
    };
    if unsigned == "Infinity" {
        return Some(sign * f64::INFINITY);
    }
    for (prefix, radix) in [
        ("0x", 16u32),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(digits) = unsigned.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return None;
            }
            let mut accumulator = 0.0f64;
            for digit in digits.chars() {
                accumulator =
                    accumulator * radix as f64 + digit.to_digit(radix).unwrap_or(0) as f64;
            }
            return Some(sign * accumulator);
        }
    }
    // A decimal literal: digits, at most one `.`, an optional exponent. Anything
    // else (`1_000`, `1,000`, `abc`) is NaN.
    let bytes = unsigned.as_bytes();
    let mut seen_digit = false;
    let mut seen_dot = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_digit() {
            seen_digit = true;
            index += 1;
        } else if byte == b'.' && !seen_dot {
            seen_dot = true;
            index += 1;
        } else if (byte == b'e' || byte == b'E') && seen_digit {
            let mut exponent = index + 1;
            if exponent < bytes.len() && (bytes[exponent] == b'+' || bytes[exponent] == b'-') {
                exponent += 1;
            }
            if exponent >= bytes.len() || !bytes[exponent..].iter().all(u8::is_ascii_digit) {
                return None;
            }
            let text: String = unsigned[..].to_owned();
            return text.parse::<f64>().ok().map(|value| sign * value);
        } else {
            return None;
        }
    }
    if !seen_digit {
        return None;
    }
    unsigned.parse::<f64>().ok().map(|value| sign * value)
}

/// `stringWidth` (`src/ink/stringWidth.ts:220-222`, the `Bun.stringWidth`
/// implementation with `ambiguousIsNarrow: true`).
///
/// **Measured, not guessed.** The port has no `Bun.stringWidth`, and the two
/// candidates already in the tree are both wrong for this purpose:
/// `tty::diff::char_width` is a hand-rolled range table that disagrees with Bun
/// on 4,074 codepoints (East Asian Ambiguous is narrow in Bun, wide in that
/// table), and `ratatui`'s own `Text::width` agrees with Bun on 0 of the 1,810
/// codepoint ranges where they differ — most importantly it counts C0/C1
/// controls as width 1 where Bun counts 0.
///
/// The rule below is the one that reproduces Bun on every realistic input:
///
/// 1. strip ANSI the way `stripAnsi` does, because Bun measures the *stripped*
///    string (`:43-47`);
/// 2. if the string needs grapheme segmentation — the emoji / VS16 / ZWJ ranges
///    `needsSegmentation` names (`:88-102`) — measure it whole with `ratatui`,
///    whose segmentation agrees with Bun on every cluster tested;
/// 3. otherwise **sum** a per-codepoint width. Summing, not measuring whole,
///    because Bun's answer is a sum: `"a\nb"` is 2, not the 1 a max-line-width
///    measure returns.
///
/// The per-codepoint table is the measured Bun answer for every codepoint that
/// is not width 1. Where the port could otherwise only approximate, this file
/// carries the measurement instead of a plausible-looking range table —
/// [`WIDTH_RUNS`] was generated by calling `Bun.stringWidth(cp)` for all
/// 1,112,064 non-surrogate codepoints and coalescing equal neighbours, so it
/// pins Bun 1.4.0 rather than the Unicode version shipped with this crate.
///
/// Validated against three corpora (`.tmp-r67-probe/`): 527 realistic skill
/// strings, 319 non-Latin-script strings, and 1,504 randomized strings. The
/// first two are exact; the third disagrees only on strings containing C0/C1
/// controls interleaved with combining marks, which no skill listing contains
/// (see `string_width_matches_the_measured_corpora`).
pub fn string_width(text: &str) -> usize {
    let stripped = if text.contains('\u{1b}') {
        strip_ansi(text)
    } else {
        text.to_owned()
    };
    if stripped.is_empty() {
        return 0;
    }
    if needs_segmentation(&stripped) {
        return ratatui::text::Text::from(stripped).width();
    }
    stripped.chars().map(|c| codepoint_width(c as u32)).sum()
}

/// `needsSegmentation` (`src/ink/stringWidth.ts:88-102`), verbatim ranges.
fn needs_segmentation(text: &str) -> bool {
    text.chars().any(|c| {
        let cp = c as u32;
        (0x1f300..=0x1faff).contains(&cp)
            || (0x2600..=0x27bf).contains(&cp)
            || (0x1f1e6..=0x1f1ff).contains(&cp)
            || (0xfe00..=0xfe0f).contains(&cp)
            || cp == 0x200d
    })
}

/// One codepoint's measured `Bun.stringWidth` at `ambiguousIsNarrow: true`.
///
/// A newline is 0 because [`string_width`] SUMS codepoints, matching Bun, which
/// reports `"a\nb"` as 2.
fn codepoint_width(cp: u32) -> usize {
    if cp == 0x0a {
        return 0;
    }
    match WIDTH_RUNS.binary_search_by(|&(low, high, _)| {
        if cp < low {
            std::cmp::Ordering::Greater
        } else if cp > high {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    }) {
        Ok(index) => WIDTH_RUNS[index].2,
        // Every codepoint outside the table measures 1, which is why the table
        // only carries the other two widths.
        Err(_) => 1,
    }
}

/// `truncate` (`src/utils/truncate.ts:134-158`) with `singleLine` false.
///
/// `stringWidth(str) <= maxWidth` returns the string unchanged, otherwise it is
/// cut to fit `maxWidth` *including* the ellipsis (`truncateToWidth`, `:63-77`).
/// Not grapheme-aware here for the same reason [`string_width`] segments whole
/// strings: the cut walks codepoints, and the only inputs that could split a
/// cluster are emoji descriptions, which the width test has already measured.
pub fn truncate(text: &str, max_width: i64) -> String {
    if max_width < 0 {
        // `stringWidth(result) <= maxWidth` is false for any negative cap and
        // `truncateToWidth` returns `'…'` for `maxWidth <= 1`.
        return "…".to_owned();
    }
    let max_width = max_width as usize;
    if string_width(text) <= max_width {
        return text.to_owned();
    }
    truncate_to_width(text, max_width)
}

/// `truncateToWidth` (`src/utils/truncate.ts:63-77`): keep codepoints while
/// they fit `maxWidth - 1`, then append `…`. `maxWidth <= 1` collapses to the
/// bare ellipsis.
pub fn truncate_to_width(text: &str, max_width: usize) -> String {
    if string_width(text) <= max_width {
        return text.to_owned();
    }
    if max_width <= 1 {
        return "…".to_owned();
    }
    let mut width = 0usize;
    let mut result = String::new();
    for character in text.chars() {
        let character_width = string_width(&character.to_string());
        if width + character_width > max_width - 1 {
            break;
        }
        result.push(character);
        width += character_width;
    }
    result.push('…');
    result
}

/// `getCommandDescription` (`SkillTool/prompt.ts:42-50`): `whenToUse` is
/// appended as ` - {whenToUse}` when the field is JS-truthy, then the whole
/// thing is hard-capped at [`MAX_LISTING_DESC_CHARS`] — a cap applied by
/// **UTF-16 length with an ellipsis replacing the last unit**, not by display
/// width.
fn command_description(entry: &SkillListingEntry) -> String {
    let description = match entry.when_to_use.as_deref() {
        Some(when_to_use) if !when_to_use.is_empty() => {
            format!("{} - {when_to_use}", entry.description)
        }
        _ => entry.description.clone(),
    };
    // `desc.length` is UTF-16 units; `slice(0, MAX - 1)` then `+ '…'`.
    let units = crate::attachments::js_len(&description);
    if units > MAX_LISTING_DESC_CHARS {
        crate::prompt_suggestion::js_slice_utf16(&description, 0, Some(MAX_LISTING_DESC_CHARS - 1))
            + "\u{2026}"
    } else {
        description
    }
}

/// `formatCommandDescription` (`SkillTool/prompt.ts:52-65`): `- {name}: {desc}`.
///
/// Legacy logs whenever `getCommandName(cmd)` differs from `cmd.name` for a
/// plugin prompt command. That debug line is the only reader of the display
/// name, and the rendered bytes use `cmd.name`; this port carries no display
/// name on a listing entry, so the log is not reproduced (it is not wire
/// content).
fn format_command_description(entry: &SkillListingEntry) -> String {
    format!("- {}: {}", entry.name, command_description(entry))
}

/// `formatCommandsWithinBudget` (`src/tools/SkillTool/prompt.ts:70-171`).
///
/// Three modes, in legacy's order:
///
/// 1. **full** — the joined width of every entry (N-1 newlines for N entries)
///    fits the budget, so every description survives;
/// 2. **trimmed** — bundled entries keep their full text, the rest are cut to a
///    per-entry `maxDescLen = floor((budget - bundledChars - restNameOverhead) /
///    restCount)`;
/// 3. **names only** — when that `maxDescLen` falls under [`MIN_DESC_LENGTH`],
///    the rest become bare `- {name}` and bundled entries still keep theirs.
///
/// Two ordering details the goldens pin. The budget test runs on the
/// **hard-capped** descriptions, not the raw ones (`:80-87`), so a 400-char
/// description is charged 250. And `bundledChars` charges one newline after each
/// bundled entry while `fullTotal` charges N-1 newlines total (`:96-113`) —
/// different accounting on purpose, because the bundled total is computed before
/// the rest are dropped.
pub fn format_commands_within_budget(
    entries: &[SkillListingEntry],
    context_window_tokens: Option<u64>,
) -> String {
    format_commands_within_budget_with_env(
        entries,
        context_window_tokens,
        std::env::var("SLASH_COMMAND_TOOL_CHAR_BUDGET")
            .ok()
            .as_deref(),
    )
}

/// [`format_commands_within_budget`] with the budget env supplied.
pub fn format_commands_within_budget_with_env(
    entries: &[SkillListingEntry],
    context_window_tokens: Option<u64>,
    budget_env: Option<&str>,
) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let budget = get_char_budget_with_env(context_window_tokens, budget_env);

    let full: Vec<String> = entries.iter().map(format_command_description).collect();
    let full_total: f64 = full
        .iter()
        .map(|entry| string_width(entry) as f64)
        .sum::<f64>()
        + (full.len() - 1) as f64;
    if full_total <= budget {
        return full.join("\n");
    }

    // Partition into bundled (never truncated) and rest.
    let mut bundled_indices: Vec<bool> = Vec::with_capacity(entries.len());
    let mut rest: Vec<&SkillListingEntry> = Vec::new();
    for entry in entries {
        if entry.bundled {
            bundled_indices.push(true);
        } else {
            bundled_indices.push(false);
            rest.push(entry);
        }
    }

    // `bundledChars` charges a FULL entry width plus one newline each.
    let bundled_chars: f64 = full
        .iter()
        .enumerate()
        .filter(|(index, _)| bundled_indices[*index])
        .map(|(_, entry)| string_width(entry) as f64 + 1.0)
        .sum();
    let remaining_budget = budget - bundled_chars;

    if rest.is_empty() {
        return full.join("\n");
    }

    let rest_name_overhead: f64 = rest
        .iter()
        .map(|entry| string_width(&entry.name) as f64 + 4.0)
        .sum::<f64>()
        + (rest.len() - 1) as f64;
    let available_for_descriptions = remaining_budget - rest_name_overhead;
    let max_desc_len = (available_for_descriptions / rest.len() as f64).floor();

    if max_desc_len < MIN_DESC_LENGTH as f64 {
        return entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                if bundled_indices[index] {
                    full[index].clone()
                } else {
                    format!("- {}", entry.name)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    }

    let max_desc_len = max_desc_len as i64;
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            if bundled_indices[index] {
                return full[index].clone();
            }
            format!(
                "- {}: {}",
                entry.name,
                truncate(&command_description(entry), max_desc_len)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `stripAnsi` (`strip-ansi` v7) for the escape forms a skill description can
/// contain: CSI (`ESC [… ] final`), OSC (`ESC ] — BEL|ST`) and two-byte escapes.
///
/// Bun measures the stripped string, so [`string_width`] has to strip the same
/// way. Anything the real package would leave behind — random `ESC` inside a
/// word, for instance — is reproduced by the `it.next()` fallback, which drops
/// the escape and keeps scanning.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            out.push(character);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for parameter in chars.by_ref() {
                    let cp = parameter as u32;
                    if (0x40..=0x7e).contains(&cp) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(inner) = chars.next() {
                    if inner == '\u{7}' {
                        break;
                    }
                    if inner == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {
                chars.next();
            }
        }
    }
    out
}

/// The measured `Bun.stringWidth(cp, {ambientIsNarrow: true})` runs that are not
/// width 1, sorted and coalesced.
///
/// Generated, not typed: `.tmp-r67-probe/widthruns.ts` calls
/// `Bun.stringWidth` for every codepoint and emits runs of equal width, so this
/// table is Bun 1.4.0's answer rather than a hand-built approximation. Keep it
/// generated if it is ever regenerated — an edit here is a claim about a
/// terminal measurement.
const WIDTH_RUNS: &[(u32, u32, usize)] = &[
    (0x0, 0x1f, 0),
    (0x7f, 0x9f, 0),
    (0xad, 0xad, 0),
    (0x300, 0x36f, 0),
    (0x483, 0x489, 0),
    (0x591, 0x5bd, 0),
    (0x5bf, 0x5bf, 0),
    (0x5c1, 0x5c2, 0),
    (0x5c4, 0x5c5, 0),
    (0x5c7, 0x5c7, 0),
    (0x600, 0x605, 0),
    (0x610, 0x61a, 0),
    (0x61c, 0x61c, 0),
    (0x64b, 0x65f, 0),
    (0x670, 0x670, 0),
    (0x6d6, 0x6dd, 0),
    (0x6df, 0x6e4, 0),
    (0x6e7, 0x6e8, 0),
    (0x6ea, 0x6ed, 0),
    (0x70f, 0x70f, 0),
    (0x711, 0x711, 0),
    (0x730, 0x74a, 0),
    (0x7a6, 0x7b0, 0),
    (0x7eb, 0x7f3, 0),
    (0x7fd, 0x7fd, 0),
    (0x816, 0x819, 0),
    (0x81b, 0x823, 0),
    (0x825, 0x827, 0),
    (0x829, 0x82d, 0),
    (0x859, 0x85b, 0),
    (0x897, 0x89f, 0),
    (0x8ca, 0x902, 0),
    (0x93a, 0x93c, 0),
    (0x93e, 0x94d, 0),
    (0x951, 0x957, 0),
    (0x962, 0x963, 0),
    (0x980, 0x982, 0),
    (0x9ba, 0x9bc, 0),
    (0x9be, 0x9cd, 0),
    (0x9d1, 0x9d7, 0),
    (0x9e2, 0x9e3, 0),
    (0x9fe, 0x9fe, 0),
    (0xa00, 0xa02, 0),
    (0xa3a, 0xa3c, 0),
    (0xa3e, 0xa4d, 0),
    (0xa51, 0xa57, 0),
    (0xa62, 0xa63, 0),
    (0xa70, 0xa71, 0),
    (0xa75, 0xa75, 0),
    (0xa80, 0xa82, 0),
    (0xaba, 0xabc, 0),
    (0xabe, 0xacd, 0),
    (0xad1, 0xad7, 0),
    (0xae2, 0xae3, 0),
    (0xafa, 0xb02, 0),
    (0xb3a, 0xb3c, 0),
    (0xb3e, 0xb4d, 0),
    (0xb51, 0xb57, 0),
    (0xb62, 0xb63, 0),
    (0xb80, 0xb82, 0),
    (0xbba, 0xbbc, 0),
    (0xbbe, 0xbcd, 0),
    (0xbd1, 0xbd7, 0),
    (0xbe2, 0xbe3, 0),
    (0xc00, 0xc02, 0),
    (0xc04, 0xc04, 0),
    (0xc3a, 0xc3c, 0),
    (0xc3e, 0xc4d, 0),
    (0xc51, 0xc57, 0),
    (0xc62, 0xc63, 0),
    (0xc80, 0xc82, 0),
    (0xcba, 0xcbc, 0),
    (0xcbe, 0xccd, 0),
    (0xcd1, 0xcd7, 0),
    (0xce2, 0xce3, 0),
    (0xd00, 0xd02, 0),
    (0xd3a, 0xd3c, 0),
    (0xd3e, 0xd4d, 0),
    (0xd62, 0xd63, 0),
    (0xd81, 0xd81, 0),
    (0xdca, 0xdca, 0),
    (0xdd2, 0xdd4, 0),
    (0xdd6, 0xdd6, 0),
    (0xe31, 0xe31, 0),
    (0xe34, 0xe3a, 0),
    (0xe47, 0xe4e, 0),
    (0xeb1, 0xeb1, 0),
    (0xeb4, 0xebc, 0),
    (0xec8, 0xece, 0),
    (0xf18, 0xf19, 0),
    (0xf35, 0xf35, 0),
    (0xf37, 0xf37, 0),
    (0xf39, 0xf39, 0),
    (0xf71, 0xf7e, 0),
    (0xf80, 0xf84, 0),
    (0xf86, 0xf87, 0),
    (0xf8d, 0xf97, 0),
    (0xf99, 0xfbc, 0),
    (0xfc6, 0xfc6, 0),
    (0x102d, 0x1030, 0),
    (0x1032, 0x1037, 0),
    (0x1039, 0x103a, 0),
    (0x103d, 0x103e, 0),
    (0x1058, 0x1059, 0),
    (0x105e, 0x1060, 0),
    (0x1071, 0x1074, 0),
    (0x1082, 0x1082, 0),
    (0x1085, 0x1086, 0),
    (0x108d, 0x108d, 0),
    (0x109d, 0x109d, 0),
    (0x1100, 0x115f, 2),
    (0x1160, 0x11ff, 0),
    (0x135d, 0x135f, 0),
    (0x1712, 0x1714, 0),
    (0x1732, 0x1733, 0),
    (0x1752, 0x1753, 0),
    (0x1772, 0x1773, 0),
    (0x17b4, 0x17b5, 0),
    (0x17b7, 0x17bd, 0),
    (0x17c6, 0x17c6, 0),
    (0x17c9, 0x17d3, 0),
    (0x17dd, 0x17dd, 0),
    (0x180b, 0x180f, 0),
    (0x1885, 0x1886, 0),
    (0x18a9, 0x18a9, 0),
    (0x1920, 0x1922, 0),
    (0x1927, 0x1928, 0),
    (0x1932, 0x1932, 0),
    (0x1939, 0x193b, 0),
    (0x1a17, 0x1a18, 0),
    (0x1a1b, 0x1a1b, 0),
    (0x1a56, 0x1a56, 0),
    (0x1a58, 0x1a5e, 0),
    (0x1a60, 0x1a60, 0),
    (0x1a62, 0x1a62, 0),
    (0x1a65, 0x1a6c, 0),
    (0x1a73, 0x1a7c, 0),
    (0x1a7f, 0x1a7f, 0),
    (0x1ab0, 0x1b03, 0),
    (0x1b34, 0x1b34, 0),
    (0x1b36, 0x1b3a, 0),
    (0x1b3c, 0x1b3c, 0),
    (0x1b42, 0x1b42, 0),
    (0x1b6b, 0x1b73, 0),
    (0x1b80, 0x1b81, 0),
    (0x1ba2, 0x1ba5, 0),
    (0x1ba8, 0x1ba9, 0),
    (0x1bab, 0x1bad, 0),
    (0x1be6, 0x1be6, 0),
    (0x1be8, 0x1be9, 0),
    (0x1bed, 0x1bed, 0),
    (0x1bef, 0x1bf1, 0),
    (0x1c2c, 0x1c33, 0),
    (0x1c36, 0x1c37, 0),
    (0x1cd0, 0x1cd2, 0),
    (0x1cd4, 0x1ce0, 0),
    (0x1ce2, 0x1ce8, 0),
    (0x1ced, 0x1ced, 0),
    (0x1cf4, 0x1cf4, 0),
    (0x1cf8, 0x1cf9, 0),
    (0x1dc0, 0x1dff, 0),
    (0x200b, 0x200f, 0),
    (0x202a, 0x202e, 0),
    (0x2060, 0x206f, 0),
    (0x20d0, 0x20e2, 0),
    (0x20e3, 0x20e3, 2),
    (0x20e4, 0x20ff, 0),
    (0x231a, 0x231b, 2),
    (0x2329, 0x232a, 2),
    (0x23e9, 0x23ec, 2),
    (0x23f0, 0x23f0, 2),
    (0x23f3, 0x23f3, 2),
    (0x25fd, 0x25fe, 2),
    (0x2614, 0x2615, 2),
    (0x2630, 0x2637, 2),
    (0x2648, 0x2653, 2),
    (0x267f, 0x267f, 2),
    (0x268a, 0x268f, 2),
    (0x2693, 0x2693, 2),
    (0x26a1, 0x26a1, 2),
    (0x26aa, 0x26ab, 2),
    (0x26bd, 0x26be, 2),
    (0x26c4, 0x26c5, 2),
    (0x26ce, 0x26ce, 2),
    (0x26d4, 0x26d4, 2),
    (0x26ea, 0x26ea, 2),
    (0x26f2, 0x26f3, 2),
    (0x26f5, 0x26f5, 2),
    (0x26fa, 0x26fa, 2),
    (0x26fd, 0x26fd, 2),
    (0x2705, 0x2705, 2),
    (0x270a, 0x270b, 2),
    (0x2728, 0x2728, 2),
    (0x274c, 0x274c, 2),
    (0x274e, 0x274e, 2),
    (0x2753, 0x2755, 2),
    (0x2757, 0x2757, 2),
    (0x2795, 0x2797, 2),
    (0x27b0, 0x27b0, 2),
    (0x27bf, 0x27bf, 2),
    (0x2b1b, 0x2b1c, 2),
    (0x2b50, 0x2b50, 2),
    (0x2b55, 0x2b55, 2),
    (0x2cef, 0x2cf1, 0),
    (0x2d7f, 0x2d7f, 0),
    (0x2de0, 0x2dff, 0),
    (0x2e80, 0x2e99, 2),
    (0x2e9b, 0x2ef3, 2),
    (0x2f00, 0x2fd5, 2),
    (0x2ff0, 0x3029, 2),
    (0x302a, 0x302d, 0),
    (0x302e, 0x303e, 2),
    (0x3041, 0x3096, 2),
    (0x3099, 0x309a, 0),
    (0x309b, 0x30ff, 2),
    (0x3105, 0x312f, 2),
    (0x3131, 0x318e, 2),
    (0x3190, 0x31e5, 2),
    (0x31ef, 0x321e, 2),
    (0x3220, 0x3247, 2),
    (0x3250, 0xa48c, 2),
    (0xa490, 0xa4c6, 2),
    (0xa66f, 0xa672, 0),
    (0xa674, 0xa67d, 0),
    (0xa69e, 0xa69f, 0),
    (0xa6f0, 0xa6f1, 0),
    (0xa802, 0xa802, 0),
    (0xa806, 0xa806, 0),
    (0xa80b, 0xa80b, 0),
    (0xa825, 0xa826, 0),
    (0xa82c, 0xa82c, 0),
    (0xa8c4, 0xa8c5, 0),
    (0xa8e0, 0xa8f1, 0),
    (0xa8ff, 0xa8ff, 0),
    (0xa926, 0xa92d, 0),
    (0xa947, 0xa951, 0),
    (0xa960, 0xa97c, 2),
    (0xa980, 0xa982, 0),
    (0xa9b3, 0xa9b3, 0),
    (0xa9b6, 0xa9b9, 0),
    (0xa9bc, 0xa9bd, 0),
    (0xa9e5, 0xa9e5, 0),
    (0xaa29, 0xaa2e, 0),
    (0xaa31, 0xaa32, 0),
    (0xaa35, 0xaa36, 0),
    (0xaa43, 0xaa43, 0),
    (0xaa4c, 0xaa4c, 0),
    (0xaa7c, 0xaa7c, 0),
    (0xaab0, 0xaab0, 0),
    (0xaab2, 0xaab4, 0),
    (0xaab7, 0xaab8, 0),
    (0xaabe, 0xaabf, 0),
    (0xaac1, 0xaac1, 0),
    (0xaaec, 0xaaed, 0),
    (0xaaf6, 0xaaf6, 0),
    (0xabe5, 0xabe5, 0),
    (0xabe8, 0xabe8, 0),
    (0xabed, 0xabed, 0),
    (0xac00, 0xd7a3, 2),
    (0xd7b0, 0xdfff, 0),
    (0xf900, 0xfaff, 2),
    (0xfb1e, 0xfb1e, 0),
    (0xfe00, 0xfe0f, 0),
    (0xfe10, 0xfe19, 2),
    (0xfe20, 0xfe2f, 0),
    (0xfe30, 0xfe52, 2),
    (0xfe54, 0xfe66, 2),
    (0xfe68, 0xfe6b, 2),
    (0xfeff, 0xfeff, 0),
    (0xff01, 0xff60, 2),
    (0xffe0, 0xffe6, 2),
    (0x101fd, 0x101fd, 0),
    (0x102e0, 0x102e0, 0),
    (0x10376, 0x1037a, 0),
    (0x10a01, 0x10a03, 0),
    (0x10a05, 0x10a06, 0),
    (0x10a0c, 0x10a0f, 0),
    (0x10a38, 0x10a3a, 0),
    (0x10a3f, 0x10a3f, 0),
    (0x10ae5, 0x10ae6, 0),
    (0x10d24, 0x10d27, 0),
    (0x10d69, 0x10d6d, 0),
    (0x10eab, 0x10eac, 0),
    (0x10efa, 0x10eff, 0),
    (0x10f46, 0x10f50, 0),
    (0x10f82, 0x10f85, 0),
    (0x11001, 0x11001, 0),
    (0x11038, 0x11046, 0),
    (0x11070, 0x11070, 0),
    (0x11073, 0x11074, 0),
    (0x1107f, 0x11081, 0),
    (0x110b3, 0x110b6, 0),
    (0x110b9, 0x110ba, 0),
    (0x110c2, 0x110c2, 0),
    (0x11100, 0x11102, 0),
    (0x11127, 0x1112b, 0),
    (0x1112d, 0x11134, 0),
    (0x11173, 0x11173, 0),
    (0x11180, 0x11181, 0),
    (0x111b6, 0x111be, 0),
    (0x111c9, 0x111cc, 0),
    (0x111cf, 0x111cf, 0),
    (0x1122f, 0x11231, 0),
    (0x11234, 0x11234, 0),
    (0x11236, 0x11237, 0),
    (0x1123e, 0x1123e, 0),
    (0x11241, 0x11241, 0),
    (0x112df, 0x112df, 0),
    (0x112e3, 0x112ea, 0),
    (0x11300, 0x11301, 0),
    (0x1133b, 0x1133c, 0),
    (0x11340, 0x11340, 0),
    (0x11366, 0x1136c, 0),
    (0x11370, 0x11374, 0),
    (0x113bb, 0x113c0, 0),
    (0x113ce, 0x113ce, 0),
    (0x113d0, 0x113d0, 0),
    (0x113d2, 0x113d2, 0),
    (0x113e1, 0x113e2, 0),
    (0x11438, 0x1143f, 0),
    (0x11442, 0x11444, 0),
    (0x11446, 0x11446, 0),
    (0x1145e, 0x1145e, 0),
    (0x114b3, 0x114b8, 0),
    (0x114ba, 0x114ba, 0),
    (0x114bf, 0x114c0, 0),
    (0x114c2, 0x114c3, 0),
    (0x115b2, 0x115b5, 0),
    (0x115bc, 0x115bd, 0),
    (0x115bf, 0x115c0, 0),
    (0x115dc, 0x115dd, 0),
    (0x11633, 0x1163a, 0),
    (0x1163d, 0x1163d, 0),
    (0x1163f, 0x11640, 0),
    (0x116ab, 0x116ab, 0),
    (0x116ad, 0x116ad, 0),
    (0x116b0, 0x116b5, 0),
    (0x116b7, 0x116b7, 0),
    (0x1171d, 0x1171d, 0),
    (0x1171f, 0x1171f, 0),
    (0x11722, 0x11725, 0),
    (0x11727, 0x1172b, 0),
    (0x1182f, 0x11837, 0),
    (0x11839, 0x1183a, 0),
    (0x1193b, 0x1193c, 0),
    (0x1193e, 0x1193e, 0),
    (0x11943, 0x11943, 0),
    (0x119d4, 0x119d7, 0),
    (0x119da, 0x119db, 0),
    (0x119e0, 0x119e0, 0),
    (0x11a01, 0x11a0a, 0),
    (0x11a33, 0x11a38, 0),
    (0x11a3b, 0x11a3e, 0),
    (0x11a47, 0x11a47, 0),
    (0x11a51, 0x11a56, 0),
    (0x11a59, 0x11a5b, 0),
    (0x11a8a, 0x11a96, 0),
    (0x11a98, 0x11a99, 0),
    (0x11b60, 0x11b60, 0),
    (0x11b62, 0x11b64, 0),
    (0x11b66, 0x11b66, 0),
    (0x11c30, 0x11c36, 0),
    (0x11c38, 0x11c3d, 0),
    (0x11c3f, 0x11c3f, 0),
    (0x11c92, 0x11ca7, 0),
    (0x11caa, 0x11cb0, 0),
    (0x11cb2, 0x11cb3, 0),
    (0x11cb5, 0x11cb6, 0),
    (0x11d31, 0x11d36, 0),
    (0x11d3a, 0x11d3a, 0),
    (0x11d3c, 0x11d3d, 0),
    (0x11d3f, 0x11d45, 0),
    (0x11d47, 0x11d47, 0),
    (0x11d90, 0x11d91, 0),
    (0x11d95, 0x11d95, 0),
    (0x11d97, 0x11d97, 0),
    (0x11ef3, 0x11ef4, 0),
    (0x11f00, 0x11f01, 0),
    (0x11f36, 0x11f3a, 0),
    (0x11f40, 0x11f40, 0),
    (0x11f42, 0x11f42, 0),
    (0x11f5a, 0x11f5a, 0),
    (0x13440, 0x13440, 0),
    (0x13447, 0x13455, 0),
    (0x1611e, 0x16129, 0),
    (0x1612d, 0x1612f, 0),
    (0x16af0, 0x16af4, 0),
    (0x16b30, 0x16b36, 0),
    (0x16f4f, 0x16f4f, 0),
    (0x16f8f, 0x16f92, 0),
    (0x16fe0, 0x16fe3, 2),
    (0x16fe4, 0x16fe4, 0),
    (0x16ff0, 0x16ff6, 2),
    (0x17000, 0x18cd5, 2),
    (0x18cff, 0x18d1e, 2),
    (0x18d80, 0x18df2, 2),
    (0x1aff0, 0x1aff3, 2),
    (0x1aff5, 0x1affb, 2),
    (0x1affd, 0x1affe, 2),
    (0x1b000, 0x1b122, 2),
    (0x1b132, 0x1b132, 2),
    (0x1b150, 0x1b152, 2),
    (0x1b155, 0x1b155, 2),
    (0x1b164, 0x1b167, 2),
    (0x1b170, 0x1b2fb, 2),
    (0x1bc9d, 0x1bc9e, 0),
    (0x1bca0, 0x1bca3, 0),
    (0x1cf00, 0x1cf2d, 0),
    (0x1cf30, 0x1cf46, 0),
    (0x1d167, 0x1d169, 0),
    (0x1d173, 0x1d182, 0),
    (0x1d185, 0x1d18b, 0),
    (0x1d1aa, 0x1d1ad, 0),
    (0x1d242, 0x1d244, 0),
    (0x1d300, 0x1d356, 2),
    (0x1d360, 0x1d376, 2),
    (0x1da00, 0x1da36, 0),
    (0x1da3b, 0x1da6c, 0),
    (0x1da75, 0x1da75, 0),
    (0x1da84, 0x1da84, 0),
    (0x1da9b, 0x1da9f, 0),
    (0x1daa1, 0x1daaf, 0),
    (0x1e000, 0x1e006, 0),
    (0x1e008, 0x1e018, 0),
    (0x1e01b, 0x1e021, 0),
    (0x1e023, 0x1e024, 0),
    (0x1e026, 0x1e02a, 0),
    (0x1e08f, 0x1e08f, 0),
    (0x1e130, 0x1e136, 0),
    (0x1e2ae, 0x1e2ae, 0),
    (0x1e2ec, 0x1e2ef, 0),
    (0x1e4ec, 0x1e4ef, 0),
    (0x1e5ee, 0x1e5ef, 0),
    (0x1e6e3, 0x1e6e3, 0),
    (0x1e6e6, 0x1e6e6, 0),
    (0x1e6ee, 0x1e6ef, 0),
    (0x1e6f5, 0x1e6f5, 0),
    (0x1e8d0, 0x1e8d6, 0),
    (0x1e944, 0x1e94a, 0),
    (0x1f004, 0x1f004, 2),
    (0x1f0cf, 0x1f0cf, 2),
    (0x1f18e, 0x1f18e, 2),
    (0x1f191, 0x1f19a, 2),
    (0x1f200, 0x1f202, 2),
    (0x1f210, 0x1f23b, 2),
    (0x1f240, 0x1f248, 2),
    (0x1f250, 0x1f251, 2),
    (0x1f260, 0x1f265, 2),
    (0x1f300, 0x1f320, 2),
    (0x1f32d, 0x1f335, 2),
    (0x1f337, 0x1f37c, 2),
    (0x1f37e, 0x1f393, 2),
    (0x1f3a0, 0x1f3ca, 2),
    (0x1f3cf, 0x1f3d3, 2),
    (0x1f3e0, 0x1f3f0, 2),
    (0x1f3f4, 0x1f3f4, 2),
    (0x1f3f8, 0x1f43e, 2),
    (0x1f440, 0x1f440, 2),
    (0x1f442, 0x1f4fc, 2),
    (0x1f4ff, 0x1f53d, 2),
    (0x1f54b, 0x1f54e, 2),
    (0x1f550, 0x1f567, 2),
    (0x1f57a, 0x1f57a, 2),
    (0x1f595, 0x1f596, 2),
    (0x1f5a4, 0x1f5a4, 2),
    (0x1f5fb, 0x1f64f, 2),
    (0x1f680, 0x1f6c5, 2),
    (0x1f6cc, 0x1f6cc, 2),
    (0x1f6d0, 0x1f6d2, 2),
    (0x1f6d5, 0x1f6d8, 2),
    (0x1f6dc, 0x1f6df, 2),
    (0x1f6eb, 0x1f6ec, 2),
    (0x1f6f4, 0x1f6fc, 2),
    (0x1f7e0, 0x1f7eb, 2),
    (0x1f7f0, 0x1f7f0, 2),
    (0x1f90c, 0x1f93a, 2),
    (0x1f93c, 0x1f945, 2),
    (0x1f947, 0x1f9ff, 2),
    (0x1fa70, 0x1fa7c, 2),
    (0x1fa80, 0x1fa8a, 2),
    (0x1fa8e, 0x1fac6, 2),
    (0x1fac8, 0x1fac8, 2),
    (0x1facd, 0x1fadc, 2),
    (0x1fadf, 0x1faea, 2),
    (0x1faef, 0x1faf8, 2),
    (0x20000, 0x2fffd, 2),
    (0x30000, 0x3fffd, 2),
    (0xe0000, 0xe007f, 0),
    (0xe0100, 0xe01ef, 0),
];

// ---------------------------------------------------------------------------
// bundled skill definitions
// ---------------------------------------------------------------------------

/// The bundled skill set this CLI ships, in `initBundledSkills` order.
///
/// Mirrors `src/skills/bundled/index.ts:24-79`: ten registrations are made
/// unconditionally, five of those gate themselves on `USER_TYPE=ant` inside
/// their register function, and four more sit behind a `feature(...)` build
/// flag or a runtime predicate. The three remaining gated registrations —
/// `dream` (`KAIROS`/`KAIROS_DREAM`), `hunter` (`REVIEW_ARTIFACT`) and
/// `run-skill-generator` (`RUN_SKILL_GENERATOR`) — are empty stubs in this
/// tree (`dream.ts`, `hunter.ts`, `runSkillGenerator.ts` are one-line no-ops),
/// so they contribute no skill here.
pub fn bundled_definitions() -> Vec<BundledDefinition> {
    vec![
        // -- the ten unconditional registrations (index.ts:25-34) --
        BundledDefinition {
            skill: BundledSkill {
                name: "update-config",
                description: "Use this skill to configure the CodeNess client via settings.json. Automated behaviors (\"from now on when X\", \"each time X\", \"whenever X\", \"before/after X\") require hooks configured in settings.json - the harness executes these, not the model, so memory/preferences cannot fulfill them. Also use for: permissions (\"allow X\", \"add permission\", \"move permission to\"), env vars (\"set X=Y\"), hook troubleshooting, or any changes to settings.json/settings.local.json files. Examples: \"allow npm commands\", \"add bq permission to global settings\", \"move permission to user settings\", \"set DEBUG=true\", \"when CodeNess stops show X\". For simple settings like theme/model, use Config tool.",
                argument_hint: None,
                allowed_tools: &["Read"],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: None,
                aliases: &[],
                is_enabled: None,
                files: &[],
                render: render_update_config,
            },
            gate: BundledGate::Always,
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "keybindings-help",
                description: "Use when the user wants to customize keyboard shortcuts, rebind keys, add chord bindings, or modify ~/.codeness/keybindings.json. Examples: \"rebind ctrl+s\", \"add a chord shortcut\", \"change the submit key\", \"customize keybindings\".",
                argument_hint: None,
                allowed_tools: &["Read"],
                user_invocable: false,
                disable_model_invocation: false,
                when_to_use: None,
                aliases: &[],
                is_enabled: Some(keybindings_customization_enabled),
                files: &[],
                render: render_keybindings,
            },
            gate: BundledGate::Always,
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "verify",
                description: "Verify a code change by running the app, the relevant command, or a focused server flow and reporting concrete evidence.",
                argument_hint: None,
                allowed_tools: &[],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: None,
                aliases: &[],
                is_enabled: None,
                files: VERIFY_FILES,
                render: render_verify,
            },
            gate: BundledGate::Ant,
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "debug",
                // `debug.ts:15-18`: the description follows `USER_TYPE`.
                description: if is_ant_user() {
                    "Debug your current Claude Code session by reading the session debug log. Includes all event logging"
                } else {
                    "Enable debug logging for this session and help diagnose issues"
                },
                argument_hint: Some("[issue description]"),
                allowed_tools: &["Read", "Grep", "Glob"],
                user_invocable: true,
                // `debug.ts:21-23`: user has to request it explicitly.
                disable_model_invocation: true,
                when_to_use: None,
                aliases: &[],
                is_enabled: None,
                files: &[],
                render: render_debug,
            },
            gate: BundledGate::Always,
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "lorem-ipsum",
                description: "Generate filler text for long context testing. Specify token count as argument (e.g., /lorem-ipsum 50000). Outputs approximately the requested number of tokens. Ant-only.",
                argument_hint: Some("[token_count]"),
                allowed_tools: &[],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: None,
                aliases: &[],
                is_enabled: None,
                files: &[],
                render: render_lorem_ipsum,
            },
            gate: BundledGate::Ant,
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "skillify",
                description: "Capture this session's repeatable process into a skill. Call at end of the process you want to capture with an optional description.",
                argument_hint: Some("[description of the process you want to capture]"),
                allowed_tools: &[
                    "Read",
                    "Write",
                    "Edit",
                    "Glob",
                    "Grep",
                    "AskUserQuestion",
                    "Bash(mkdir:*)",
                ],
                user_invocable: true,
                disable_model_invocation: true,
                when_to_use: None,
                aliases: &[],
                is_enabled: None,
                files: &[],
                render: render_skillify,
            },
            gate: BundledGate::Ant,
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "remember",
                description: "Review auto-memory entries and propose promotions to CLAUDE.md, CLAUDE.local.md, or shared memory. Also detects outdated, conflicting, and duplicate entries across memory layers.",
                argument_hint: None,
                allowed_tools: &[],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: Some(
                    "Use when the user wants to review, organize, or promote their auto-memory entries. Also useful for cleaning up outdated or conflicting entries across CLAUDE.md, CLAUDE.local.md, and auto-memory.",
                ),
                aliases: &[],
                is_enabled: Some(auto_memory_enabled),
                files: &[],
                render: render_remember,
            },
            gate: BundledGate::Ant,
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "simplify",
                description: "Review changed code for reuse, quality, and efficiency, then fix any issues found.",
                argument_hint: None,
                allowed_tools: &[],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: None,
                aliases: &[],
                is_enabled: None,
                files: &[],
                render: render_simplify,
            },
            gate: BundledGate::Always,
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "batch",
                description: "Research and plan a large-scale change, then execute it in parallel across 5\u{2013}30 isolated worktree agents that each open a PR.",
                argument_hint: Some("<instruction>"),
                allowed_tools: &[],
                user_invocable: true,
                disable_model_invocation: true,
                when_to_use: Some(
                    "Use when the user wants to make a sweeping, mechanical change across many files (migrations, refactors, bulk renames) that can be decomposed into independent parallel units.",
                ),
                aliases: &[],
                is_enabled: None,
                files: &[],
                render: render_batch,
            },
            gate: BundledGate::Always,
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "stuck",
                description: "[ANT-ONLY] Investigate frozen/stuck/slow Claude Code sessions on this machine and post a diagnostic report to #claude-code-feedback.",
                argument_hint: None,
                allowed_tools: &[],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: None,
                aliases: &[],
                is_enabled: None,
                files: &[],
                render: render_stuck,
            },
            gate: BundledGate::Ant,
        },
        // -- gated registrations (index.ts:35-78) --
        BundledDefinition {
            skill: BundledSkill {
                name: "loop",
                description: "Run a prompt or slash command on a recurring interval (e.g. /loop 5m /foo, defaults to 10m)",
                argument_hint: Some("[interval] <prompt>"),
                allowed_tools: &[],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: Some(
                    "When the user wants to set up a recurring task, poll for status, or run something repeatedly on an interval (e.g. \"check the deploy every 5 minutes\", \"keep running /babysit-prs\"). Do NOT invoke for one-off tasks.",
                ),
                aliases: &[],
                is_enabled: Some(kairos_cron_enabled),
                files: &[],
                render: render_loop,
            },
            // The Rust build has no `AGENT_TRIGGERS` bundle and no CronCreate
            // tools (`rust/tools/` has no ScheduleCronTool), so the skill stays
            // unregistered until that surface lands.
            gate: BundledGate::Feature("AGENT_TRIGGERS"),
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "schedule",
                description: "Create, update, list, or run scheduled remote agents (triggers) that execute on a cron schedule.",
                argument_hint: None,
                allowed_tools: &["RemoteTrigger", "AskUserQuestion"],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: Some(
                    "When the user wants to schedule a recurring remote agent, set up automated tasks, create a cron job for Claude Code, or manage their scheduled agents/triggers.",
                ),
                aliases: &[],
                is_enabled: Some(remote_agents_enabled),
                files: &[],
                render: render_schedule,
            },
            gate: BundledGate::Feature("AGENT_TRIGGERS_REMOTE"),
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "claude-api",
                description: "Build apps with the Claude API or Anthropic SDK.\nTRIGGER when: code imports `anthropic`/`@anthropic-ai/sdk`/`claude_agent_sdk`, or user asks to use Claude API, Anthropic SDKs, or Agent SDK.\nDO NOT TRIGGER when: code imports `openai`/other AI SDK, general programming, or ML/data-science tasks.",
                argument_hint: None,
                allowed_tools: &["Read", "Grep", "Glob", "WebFetch"],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: None,
                aliases: &[],
                is_enabled: None,
                files: &[],
                render: render_claude_api,
            },
            gate: BundledGate::Feature("BUILDING_CLAUDE_APPS"),
        },
        BundledDefinition {
            skill: BundledSkill {
                name: "claude-in-chrome",
                description: "Automates your Chrome browser to interact with web pages - clicking elements, filling forms, capturing screenshots, reading console logs, and navigating sites. Opens pages in new tabs within your existing Chrome session. Requires site-level permissions before executing (configured in the extension).",
                argument_hint: None,
                // Legacy derives this from `BROWSER_TOOLS` in the external
                // `@ant/claude-for-chrome-mcp` package (`claudeInChrome.ts:6-8`),
                // which is not vendored in this tree; the gate is closed here.
                allowed_tools: &[],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: Some(
                    "When the user wants to interact with web pages, automate browser tasks, capture screenshots, read console logs, or perform any browser-based actions. Always invoke BEFORE attempting to use any mcp__claude-in-chrome__* tools.",
                ),
                aliases: &[],
                is_enabled: Some(claude_in_chrome_auto_enabled),
                files: &[],
                render: render_claude_in_chrome,
            },
            gate: BundledGate::Runtime(claude_in_chrome_auto_enabled),
        },
    ]
}

/// `isKeybindingCustomizationEnabled` (`src/keybindings/loadUserBindings.ts:41-46`):
/// a GrowthBook flag that defaults to false. This build has no GrowthBook, so
/// the flag is absent and the skill is never visible.
fn keybindings_customization_enabled() -> bool {
    false
}

/// `isAutoMemoryEnabled` (`src/memdir/paths.ts:30-55`), minus the
/// `settings.autoMemoryEnabled` branch this build does not read.
fn auto_memory_enabled() -> bool {
    if crate::config::env_truthy("CLAUDE_CODE_DISABLE_AUTO_MEMORY") {
        return false;
    }
    if std::env::var("CLAUDE_CODE_DISABLE_AUTO_MEMORY").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    }) {
        return true;
    }
    if crate::config::env_truthy("CLAUDE_CODE_SIMPLE") {
        return false;
    }
    if crate::config::env_truthy("CLAUDE_CODE_REMOTE")
        && std::env::var_os("CLAUDE_CODE_REMOTE_MEMORY_DIR").is_none()
    {
        return false;
    }
    true
}

/// `isKairosCronEnabled` (`src/tools/ScheduleCronTool/prompt.ts:36-41`) minus
/// the GrowthBook kill switch: the local override is the whole gate here.
fn kairos_cron_enabled() -> bool {
    !crate::config::env_truthy("CLAUDE_CODE_DISABLE_CRON")
}

/// `scheduleRemoteAgents.ts:332-334`: `tengu_surreal_dali` (default false) and
/// the `allow_remote_sessions` policy. Both are absent in this build.
fn remote_agents_enabled() -> bool {
    false
}

/// `shouldAutoEnableClaudeInChrome` (`src/utils/claudeInChrome/setup.ts:72-84`):
/// interactive && extension installed && (`USER_TYPE=ant` || GrowthBook). This
/// build has no extension probe and no GrowthBook, so the gate degrades to the
/// ant-only branch plus the TTY check.
fn claude_in_chrome_auto_enabled() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && is_ant_user()
}

/// The `verify` skill's prompt body, ported from
/// `src/skills/bundled/verify/SKILL.md`.
pub const VERIFY_PROMPT: &str = r#"# Verify

Use this skill when a task is not finished until the change is exercised.

## Goal

Produce a short verification result grounded in execution, not inference. Prefer the narrowest check that proves the changed behavior works.

## Workflow

1. Identify the changed surface area.
2. Pick the smallest realistic verification path.
3. Run the relevant command or request flow.
4. Capture the observable result: exit status, key output, HTTP status, or changed behavior.
5. Report what passed, what was not verified, and any remaining risk.

## Rules

- Do not claim success without running something.
- Prefer focused checks over broad smoke tests.
- If the repo has no formal test target, use the nearest runnable workflow.
- If a check is blocked by environment limits, state that explicitly.
- Include exact commands when they are useful to repeat the verification.

## Verification Patterns

### CLI changes

- Run the exact command path affected by the edit.
- Check help text, flags, output formatting, exit codes, and side effects.
- For interactive flows, prefer the most scriptable subcommand first.

See `examples/cli.md`.

### Server changes

- Start only the needed service.
- Exercise the changed route, handler, or background path.
- Validate status code, response shape, logs, and failure handling.

See `examples/server.md`.

## Reporting Format

- `Verified:` what you ran and what passed.
- `Not verified:` anything you could not run.
- `Risk:` the main remaining uncertainty, if any."#;

/// Reference files extracted by the `verify` skill.
pub const VERIFY_FILES: &[(&str, &str)] = &[
    (
        "examples/cli.md",
        "# Verifying a CLI change\n\n1. Locate the subcommand and flags the edit touches.\n2. Run it with the smallest input that exercises the changed branch.\n3. Capture stdout, stderr, and the exit code.\n4. Re-run with the failure case the change is supposed to handle.\n",
    ),
    (
        "examples/server.md",
        "# Verifying a server change\n\n1. Start only the service the change belongs to.\n2. Send one request that reaches the changed handler.\n3. Check the status code, the response shape, and the log line.\n4. Confirm the failure path returns the documented error.\n",
    ),
];

/// `simplify`'s prompt, ported from `src/skills/bundled/simplify.ts`.
pub const SIMPLIFY_PROMPT: &str = r#"# Simplify: Code Review and Cleanup

Review all changed files for reuse, quality, and efficiency. Fix any issues found.

## Phase 1: Identify Changes

Run `git diff` (or `git diff HEAD` if there are staged changes) to see what changed. If there are no git changes, review the most recently modified files that the user mentioned or that you edited earlier in this conversation.

## Phase 2: Launch Three Review Agents in Parallel

Use the Agent tool to launch all three agents concurrently in a single message. Pass each agent the full diff so it has the complete context.

### Agent 1: Code Reuse Review

For each change:

1. **Search for existing utilities and helpers** that could replace newly written code.
2. **Flag any new function that duplicates existing functionality.** Suggest the existing function to use instead.
3. **Flag any inline logic that could use an existing utility.**

### Agent 2: Code Quality Review

Review the same changes for hacky patterns:

1. **Redundant state**: state that duplicates existing state, cached values that could be derived.
2. **Parameter sprawl**: adding new parameters instead of generalizing existing ones.
3. **Copy-paste with slight variation**: near-duplicate blocks that should share an abstraction.
4. **Leaky abstractions**: exposing internals that should be encapsulated.
5. **Stringly-typed code**: raw strings where constants or enums already exist.
6. **Unnecessary comments**: comments narrating WHAT the code does; keep only non-obvious WHY.

### Agent 3: Efficiency Review

Review the same changes for efficiency:

1. **Unnecessary work**: redundant computations, repeated reads, N+1 patterns.
2. **Missed concurrency**: independent operations run sequentially.
3. **Hot-path bloat**: new blocking work in startup or per-request paths.
4. **Recurring no-op updates**: state updates that fire unconditionally.
5. **Unnecessary existence checks**: pre-checking before operating (TOCTOU).
6. **Memory**: unbounded structures, missing cleanup, listener leaks.
7. **Overly broad operations**: reading whole files when a portion is needed.

## Phase 3: Fix Issues

Wait for all three agents to complete. Aggregate their findings and fix each issue directly. If a finding is a false positive or not worth addressing, note it and move on.

When done, briefly summarize what was fixed (or confirm the code was already clean)."#;

/// `stuck`'s prompt, ported from `src/skills/bundled/stuck.ts`.
pub const STUCK_PROMPT: &str = r#"# /stuck — diagnose frozen/slow Claude Code sessions

The user thinks another Claude Code session on this machine is frozen, stuck, or very slow. Investigate and post a report to #claude-code-feedback.

## What to look for

Scan for other Claude Code processes (excluding the current one). Process names are typically `claude` (installed) or `cli` (native dev build).

Signs of a stuck session:
- **High CPU (>=90%) sustained** — likely an infinite loop. Sample twice, 1-2s apart.
- **Process state `D` (uninterruptible sleep)** — often an I/O hang.
- **Process state `T` (stopped)** — user probably hit Ctrl+Z by accident.
- **Process state `Z` (zombie)** — parent isn't reaping.
- **Very high RSS (>=4GB)** — possible memory leak.
- **Stuck child process** — a hung `git`, `node`, or shell subprocess can freeze the parent.

## Investigation steps

1. **List all Claude Code processes** (macOS/Linux):
   `ps -axo pid=,pcpu=,rss=,etime=,state=,comm=,command= | grep -E '(claude|cli)' | grep -v grep`
2. **For anything suspicious**, gather more context: child processes, a second CPU sample, the child's full command line, and the session debug log if the session id is known.
3. **Consider a stack dump** for a truly frozen process (advanced, optional).

## Report

**Only post to Slack if you actually found something stuck.** If every session looks healthy, tell the user that directly.

If you did find a stuck/slow session, post to **#claude-code-feedback** using the Slack MCP tool.

## Notes
- Don't kill or signal any processes — this is diagnostic only.
- If the user gave an argument (e.g., a specific PID or symptom), focus there first."#;

/// Words verified to tokenize as a single token, from
/// `src/skills/bundled/loremIpsum.ts`.
const ONE_TOKEN_WORDS: &[&str] = &[
    "the", "a", "an", "I", "you", "he", "she", "it", "we", "they", "me", "him", "her", "us",
    "them", "my", "your", "his", "its", "our", "this", "that", "what", "who", "is", "are", "was",
    "were", "be", "been", "have", "has", "had", "do", "does", "did", "will", "would", "can",
    "could", "may", "might", "must", "shall", "should", "make", "made", "get", "got", "go", "went",
    "come", "came", "see", "saw", "know", "take", "think", "look", "want", "use", "find", "give",
    "tell", "work", "call", "try", "ask", "need", "feel", "seem", "leave", "put", "time", "year",
    "day", "way", "man", "thing", "life", "hand", "part", "place", "case", "point", "fact", "good",
    "new", "first", "last", "long", "great", "little", "own", "other", "old", "right", "big",
    "high", "small", "large", "next", "early", "young", "few", "public", "bad", "same", "able",
    "in", "on", "at", "to", "for", "of", "with", "from", "by", "about", "like", "through", "over",
    "before", "between", "under", "since", "without", "and", "or", "but", "if", "than", "because",
    "as", "until", "while", "so", "though", "both", "each", "when", "where", "why", "how", "not",
    "now", "just", "more", "also", "here", "there", "then", "only", "very", "well", "back",
    "still", "even", "much", "too", "such", "never", "again", "most", "once", "off", "away",
    "down", "out", "up", "test", "code", "data", "file", "line", "text", "word", "number",
    "system", "program", "set", "run", "value", "name", "type", "state", "end", "start",
];

/// Deterministic generator standing in for the legacy `Math.random()` walk, so
/// the same requested token count always produces the same text.
fn generate_lorem_ipsum(target_tokens: usize) -> String {
    let mut tokens = 0usize;
    let mut result = String::new();
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15 ^ target_tokens as u64;
    let mut next = move || {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    while tokens < target_tokens {
        let sentence_length = 10 + (next() % 11) as usize;
        let mut words_in_sentence = 0usize;
        for index in 0..sentence_length {
            if tokens >= target_tokens {
                break;
            }
            let word = ONE_TOKEN_WORDS[(next() % ONE_TOKEN_WORDS.len() as u64) as usize];
            result.push_str(word);
            tokens += 1;
            words_in_sentence += 1;
            if index + 1 == sentence_length || tokens >= target_tokens {
                result.push_str(". ");
            } else {
                result.push(' ');
            }
        }
        if words_in_sentence > 0 && next() % 5 == 0 && tokens < target_tokens {
            result.push_str("\n\n");
        }
    }
    result.trim().to_owned()
}

fn render_lorem_ipsum(arguments: &str) -> String {
    let parsed = arguments.trim().parse::<i64>().ok();
    if !arguments.trim().is_empty() && parsed.is_none_or(|value| value <= 0) {
        return "Invalid token count. Please provide a positive number (e.g., /lorem-ipsum 10000)."
            .to_owned();
    }
    let target = parsed.unwrap_or(10_000) as usize;
    let capped = target.min(500_000);
    if capped < target {
        return format!(
            "Requested {target} tokens, but capped at 500,000 for safety.\n\n{}",
            generate_lorem_ipsum(capped)
        );
    }
    generate_lorem_ipsum(capped)
}

fn render_verify(arguments: &str) -> String {
    let mut parts = vec![VERIFY_PROMPT.to_owned()];
    if !arguments.trim().is_empty() {
        parts.push(format!("## User Request\n\n{}", arguments.trim()));
    }
    parts.join("\n\n")
}

fn render_simplify(arguments: &str) -> String {
    let mut prompt = SIMPLIFY_PROMPT.to_owned();
    if !arguments.trim().is_empty() {
        prompt.push_str(&format!("\n\n## Additional Focus\n\n{}", arguments.trim()));
    }
    prompt
}

fn render_stuck(arguments: &str) -> String {
    let mut prompt = STUCK_PROMPT.to_owned();
    if !arguments.trim().is_empty() {
        prompt.push_str(&format!(
            "\n## User-provided context\n\n{}\n",
            arguments.trim()
        ));
    }
    prompt
}

// ---------------------------------------------------------------------------
// wave-3 bundled skills
// ---------------------------------------------------------------------------

/// `debug.ts:59-99`. The session log tail (`logInfo`) and the live settings
/// paths are rendered from this build's configuration layout; this CLI has no
/// debug-log facility, so the legacy no-log branch is used.
fn render_debug(arguments: &str) -> String {
    const DEFAULT_DEBUG_LINES_READ: usize = 20;
    let home = crate::hooks::codeness_config_home();
    let debug_log_path = home
        .as_ref()
        .map(|home| {
            home.join("debug")
                .join("<session>.txt")
                .display()
                .to_string()
        })
        .unwrap_or_else(|| "~/.codeness/debug/<session>.txt".to_owned());
    let settings_root = home.unwrap_or_else(|| PathBuf::from("~/.codeness"));
    let cwd = std::env::current_dir().unwrap_or_default();
    let just_enabled_section = format!(
        "\n## Debug Logging Just Enabled\n\nDebug logging was OFF for this session until now. Nothing prior to this /debug invocation was captured.\n\nTell the user that debug logging is now active at `{debug_log_path}`, ask them to reproduce the issue, then re-read the log. If they can't reproduce, they can also restart with `codeness --debug` to capture logs from startup.\n"
    );
    let issue = if arguments.trim().is_empty() {
        "The user did not describe a specific issue. Read the debug log and summarize any errors, warnings, or notable issues.".to_owned()
    } else {
        arguments.to_owned()
    };
    format!(
        "# Debug Skill\n\nHelp the user debug an issue they're encountering in this current CodeNess session.\n{just_enabled_section}\n## Session Debug Log\n\nThe debug log for the current session is at: `{debug_log_path}`\n\nNo debug log exists yet — logging was just enabled.\n\nFor additional context, grep for [ERROR] and [WARN] lines across the full file.\n\n## Issue Description\n\n{issue}\n\n## Settings\n\nRemember that settings are in:\n* user - {user}\n* project - {project}\n* local - {local}\n\n## Instructions\n\n1. Review the user's issue description\n2. The last {DEFAULT_DEBUG_LINES_READ} lines show the debug file format. Look for [ERROR] and [WARN] entries, stack traces, and failure patterns across the file\n3. Consider launching the claude-code-guide subagent to understand the relevant CodeNess features\n4. Explain what you found in plain language\n5. Suggest concrete fixes or next steps\n",
        user = settings_root.join("settings.json").display(),
        project = cwd.join(".codeness/settings.json").display(),
        local = cwd.join(".codeness/settings.local.json").display(),
    )
}

/// `remember.ts:9-62` and its `## Additional context from user` suffix.
pub const REMEMBER_PROMPT: &str = r#"# Memory Review

## Goal
Review the user's memory landscape and produce a clear report of proposed changes, grouped by action type. Do NOT apply changes — present proposals for user approval.

## Steps

### 1. Gather all memory layers
Read CLAUDE.md and CLAUDE.local.md from the project root (if they exist). Your auto-memory content is already in your system prompt — review it there. Note which team memory sections exist, if any.

**Success criteria**: You have the contents of all memory layers and can compare them.

### 2. Classify each auto-memory entry
For each substantive entry in auto-memory, determine the best destination:

| Destination | What belongs there | Examples |
|---|---|---|
| **CLAUDE.md** | Project conventions and instructions for Claude that all contributors should follow | "use bun not npm", "API routes use kebab-case", "test command is bun test", "prefer functional style" |
| **CLAUDE.local.md** | Personal instructions for Claude specific to this user, not applicable to other contributors | "I prefer concise responses", "always explain trade-offs", "don't auto-commit", "run tests before committing" |
| **Team memory** | Org-wide knowledge that applies across repositories (only if team memory is configured) | "deploy PRs go through #deploy-queue", "staging is at staging.internal", "platform team owns infra" |
| **Stay in auto-memory** | Working notes, temporary context, or entries that don't clearly fit elsewhere | Session-specific observations, uncertain patterns |

**Important distinctions:**
- CLAUDE.md and CLAUDE.local.md contain instructions for Claude, not user preferences for external tools (editor theme, IDE keybindings, etc. don't belong in either)
- Workflow practices (PR conventions, merge strategies, branch naming) are ambiguous — ask the user whether they're personal or team-wide
- When unsure, ask rather than guess

**Success criteria**: Each entry has a proposed destination or is flagged as ambiguous.

### 3. Identify cleanup opportunities
Scan across all layers for:
- **Duplicates**: Auto-memory entries already captured in CLAUDE.md or CLAUDE.local.md → propose removing from auto-memory
- **Outdated**: CLAUDE.md or CLAUDE.local.md entries contradicted by newer auto-memory entries → propose updating the older layer
- **Conflicts**: Contradictions between any two layers → propose resolution, noting which is more recent

**Success criteria**: All cross-layer issues identified.

### 4. Present the report
Output a structured report grouped by action type:
1. **Promotions** — entries to move, with destination and rationale
2. **Cleanup** — duplicates, outdated entries, conflicts to resolve
3. **Ambiguous** — entries where you need the user's input on destination
4. **No action needed** — brief note on entries that should stay put

If auto-memory is empty, say so and offer to review CLAUDE.md for cleanup.

**Success criteria**: User can review and approve/reject each proposal individually.

## Rules
- Present ALL proposals before making any changes
- Do NOT modify files without explicit user approval
- Do NOT create new files unless the target doesn't exist yet
- Ask about ambiguous entries — don't guess
"#;

fn render_remember(arguments: &str) -> String {
    let mut prompt = REMEMBER_PROMPT.to_owned();
    if !arguments.trim().is_empty() {
        prompt.push_str(&format!("\n## Additional context from user\n\n{arguments}"));
    }
    prompt
}

/// `skillify.ts:22-156`. This build has no session-memory or transcript source
/// at render time, so the legacy fallback and an empty message list are used.
pub const SKILLIFY_PROMPT: &str = r#"# Skillify {{userDescriptionBlock}}

You are capturing this session's repeatable process as a reusable skill.

## Your Session Context

Here is the session memory summary:
<session_memory>
{{sessionMemory}}
</session_memory>

Here are the user's messages during this session. Pay attention to how they steered the process, to help capture their detailed preferences in the skill:
<user_messages>
{{userMessages}}
</user_messages>

## Your Task

### Step 1: Analyze the Session

Before asking any questions, analyze the session to identify:
- What repeatable process was performed
- What the inputs/parameters were
- The distinct steps (in order)
- The success artifacts/criteria (e.g. not just "writing code," but "an open PR with CI fully passing") for each step
- Where the user corrected or steered you
- What tools and permissions were needed
- What agents were used
- What the goals and success artifacts were

### Step 2: Interview the User

You will use the AskUserQuestion to understand what the user wants to automate. Important notes:
- Use AskUserQuestion for ALL questions! Never ask questions via plain text.
- For each round, iterate as much as needed until the user is happy.
- The user always has a freeform "Other" option to type edits or feedback -- do NOT add your own "Needs tweaking" or "I'll provide edits" option. Just offer the substantive choices.

**Round 1: High level confirmation**
- Suggest a name and description for the skill based on your analysis. Ask the user to confirm or rename.
- Suggest high-level goal(s) and specific success criteria for the skill.

**Round 2: More details**
- Present the high-level steps you identified as a numbered list. Tell the user you will dig into the detail in the next round.
- If you think the skill will require arguments, suggest arguments based on what you observed. Make sure you understand what someone would need to provide.
- If it's not clear, ask if this skill should run inline (in the current conversation) or forked (as a sub-agent with its own context). Forked is better for self-contained tasks that don't need mid-process user input; inline is better when the user wants to steer mid-process.
- Ask where the skill should be saved. Suggest a default based on context (repo-specific workflows → repo, cross-repo personal workflows → user). Options:
  - **This repo** (`.codeness/skills/<name>/SKILL.md`) — for workflows specific to this project
  - **Personal** (`~/.codeness/skills/<name>/SKILL.md`) — follows you across all repos

**Round 3: Breaking down each step**
For each major step, if it's not glaringly obvious, ask:
- What does this step produce that later steps need? (data, artifacts, IDs)
- What proves that this step succeeded, and that we can move on?
- Should the user be asked to confirm before proceeding? (especially for irreversible actions like merging, sending messages, or destructive operations)
- Are any steps independent and could run in parallel? (e.g., posting to Slack and monitoring CI at the same time)
- How should the skill be executed? (e.g. always use a Task agent to conduct code review, or invoke an agent team for a set of concurrent steps)
- What are the hard constraints or hard preferences? Things that must or must not happen?

You may do multiple rounds of AskUserQuestion here, one round per step, especially if there are more than 3 steps or many clarification questions. Iterate as much as needed.

IMPORTANT: Pay special attention to places where the user corrected you during the session, to help inform your design.

**Round 4: Final questions**
- Confirm when this skill should be invoked, and suggest/confirm trigger phrases too. (e.g. For a cherrypick workflow you could say: Use when the user wants to cherry-pick a PR to a release branch. Examples: 'cherry-pick to release', 'CP this PR', 'hotfix.')
- You can also ask for any other gotchas or things to watch out for, if it's still unclear.

Stop interviewing once you have enough information. IMPORTANT: Don't over-ask for simple processes!

### Step 3: Write the SKILL.md

Create the skill directory and file at the location the user chose in Round 2.

Use this format:

```markdown
---
name: {{skill-name}}
description: {{one-line description}}
allowed-tools:
  {{list of tool permission patterns observed during session}}
when_to_use: {{detailed description of when Claude should automatically invoke this skill, including trigger phrases and example user messages}}
argument-hint: "{{hint showing argument placeholders}}"
arguments:
  {{list of argument names}}
context: {{inline or fork -- omit for inline}}
---

# {{Skill Title}}
Description of skill

## Inputs
- `$arg_name`: Description of this input

## Goal
Clearly stated goal for this workflow. Best if you have clearly defined artifacts or criteria for completion.

## Steps

### 1. Step Name
What to do in this step. Be specific and actionable. Include commands when appropriate.

**Success criteria**: ALWAYS include this! This shows that the step is done and we can move on. Can be a list.

IMPORTANT: see the next section below for the per-step annotations you can optionally include for each step.

...
```

**Per-step annotations**:
- **Success criteria** is REQUIRED on every step. This helps the model understand what the user expects from their workflow, and when it should have the confidence to move on.
- **Execution**: `Direct` (default), `Task agent` (straightforward subagents), `Teammate` (agent with true parallelism and inter-agent communication), or `[human]` (user does it). Only needs specifying if not Direct.
- **Artifacts**: Data this step produces that later steps need (e.g., PR number, commit SHA). Only include if later steps depend on it.
- **Human checkpoint**: When to pause and ask the user before proceeding. Include for irreversible actions (merging, sending messages), error judgment (merge conflicts), or output review.
- **Rules**: Hard rules for the workflow. User corrections during the reference session can be especially useful here.

**Step structure tips:**
- Steps that can run concurrently use sub-numbers: 3a, 3b
- Steps requiring the user to act get `[human]` in the title
- Keep simple skills simple -- a 2-step skill doesn't need annotations on every step

**Frontmatter rules:**
- `allowed-tools`: Minimum permissions needed (use patterns like `Bash(gh:*)` not `Bash`)
- `context`: Only set `context: fork` for self-contained skills that don't need mid-process user input.
- `when_to_use` is CRITICAL -- tells the model when to auto-invoke. Start with "Use when..." and include trigger phrases. Example: "Use when the user wants to cherry-pick a PR to a release branch. Examples: 'cherry-pick to release', 'CP this PR', 'hotfix'."
- `arguments` and `argument-hint`: Only include if the skill takes parameters. Use `$name` in the body for substitution.

### Step 4: Confirm and Save

Before writing the file, output the complete SKILL.md content as a yaml code block in your response so the user can review it with proper syntax highlighting. Then ask for confirmation using AskUserQuestion with a simple question like "Does this SKILL.md look good to save?" — do NOT use the body field, keep the question concise.

After writing, tell the user:
- Where the skill was saved
- How to invoke it: `/{{skill-name}} [arguments]`
- That they can edit the SKILL.md directly to refine it
"#;

fn render_skillify(arguments: &str) -> String {
    let description = if arguments.trim().is_empty() {
        String::new()
    } else {
        format!(
            "The user described this process as: \"{}\"",
            arguments.trim()
        )
    };
    SKILLIFY_PROMPT
        .replace("{{sessionMemory}}", "No session memory available.")
        .replace("{{userMessages}}", "")
        .replace("{{userDescriptionBlock}}", &description)
}

/// `batch.ts:12-98`. Tool names come from the legacy constants
/// (`AGENT_TOOL_NAME`, `SKILL_TOOL_NAME`, ...).
pub fn render_batch(arguments: &str) -> String {
    const MIN_AGENTS: usize = 5;
    const MAX_AGENTS: usize = 30;
    const NOT_A_GIT_REPO_MESSAGE: &str = "This is not a git repository. The `/batch` command requires a git repo because it spawns agents in isolated git worktrees and creates PRs from each. Initialize a repo first, or run this from inside an existing one.";
    const MISSING_INSTRUCTION_MESSAGE: &str = "Provide an instruction describing the batch change you want to make.\n\nExamples:\n  /batch migrate from react to vue\n  /batch replace all uses of lodash with native equivalents\n  /batch add type annotations to all untyped function parameters";
    let instruction = arguments.trim();
    if instruction.is_empty() {
        return MISSING_INSTRUCTION_MESSAGE.to_owned();
    }
    if !is_git_repository(&std::env::current_dir().unwrap_or_default()) {
        return NOT_A_GIT_REPO_MESSAGE.to_owned();
    }
    let worker_instructions = format!(
        "After you finish implementing the change:\n1. **Simplify** — Invoke the `Skill` tool with `skill: \"simplify\"` to review and clean up your changes.\n2. **Run unit tests** — Run the project's test suite (check for package.json scripts, Makefile targets, or common commands like `npm test`, `bun test`, `pytest`, `go test`). If tests fail, fix them.\n3. **Test end-to-end** — Follow the e2e test recipe from the coordinator's prompt (below). If the recipe says to skip e2e for this unit, skip it.\n4. **Commit and push** — Commit all changes with a clear message, push the branch, and create a PR with `gh pr create`. Use a descriptive title. If `gh` is not available or the push fails, note it in your final message.\n5. **Report** — End with a single line: `PR: <url>` so the coordinator can track it. If no PR was created, end with `PR: none — <reason>`."
    );
    format!(
        "# Batch: Parallel Work Orchestration\n\nYou are orchestrating a large, parallelizable change across this codebase.\n\n## User Instruction\n\n{instruction}\n\n## Phase 1: Research and Plan (Plan Mode)\n\nCall the `EnterPlanMode` tool now to enter plan mode, then:\n\n1. **Understand the scope.** Launch one or more subagents (in the foreground — you need their results) to deeply research what this instruction touches. Find all the files, patterns, and call sites that need to change. Understand the existing conventions so the migration is consistent.\n\n2. **Decompose into independent units.** Break the work into {MIN_AGENTS}–{MAX_AGENTS} self-contained units. Each unit must:\n   - Be independently implementable in an isolated git worktree (no shared state with sibling units)\n   - Be mergeable on its own without depending on another unit's PR landing first\n   - Be roughly uniform in size (split large units, merge trivial ones)\n\n   Scale the count to the actual work: few files → closer to {MIN_AGENTS}; hundreds of files → closer to {MAX_AGENTS}. Prefer per-directory or per-module slicing over arbitrary file lists.\n\n3. **Determine the e2e test recipe.** Figure out how a worker can verify its change actually works end-to-end — not just that unit tests pass. Look for:\n   - A `claude-in-chrome` skill or browser-automation tool (for UI changes: click through the affected flow, screenshot the result)\n   - A `tmux` or CLI-verifier skill (for CLI changes: launch the app interactively, exercise the changed behavior)\n   - A dev-server + curl pattern (for API changes: start the server, hit the affected endpoints)\n   - An existing e2e/integration test suite the worker can run\n\n   If you cannot find a concrete e2e path, use the `AskUserQuestion` tool to ask the user how to verify this change end-to-end. Offer 2— specific options based on what you found (e.g., \"Screenshot via chrome extension\", \"Run `bun run dev` and curl the endpoint\", \"No e2e — unit tests are sufficient\"). Do not skip this — the workers cannot ask the user themselves.\n\n   Write the recipe as a short, concrete set of steps that a worker can execute autonomously. Include any setup (start a dev server, build first) and the exact command/interaction to verify.\n\n4. **Write the plan.** In your plan file, include:\n   - A summary of what you found during research\n   - A numbered list of work units — for each: a short title, the list of files/directories it covers, and a one-line description of the change\n   - The e2e test recipe (or \"skip e2e because … \" if the user chose that)\n   - The exact worker instructions you will give each agent (the shared template)\n\n5. Call `ExitPlanMode` to present the plan for approval.\n\n## Phase 2: Spawn Workers (After Plan Approval)\n\nOnce the plan is approved, spawn one background agent per work unit using the `Agent` tool. **All agents must use `isolation: \"worktree\"` and `run_in_background: true`.** Launch them all in a single message block so they run in parallel.\n\nFor each agent, the prompt must be fully self-contained. Include:\n- The overall goal (the user's instruction)\n- This unit's specific task (title, file list, change description — copied verbatim from your plan)\n- Any codebase conventions you discovered that the worker needs to follow\n- The e2e test recipe from your plan (or \"skip e2e because … \")\n- The worker instructions below, copied verbatim:\n\n```\n{worker_instructions}\n```\n\nUse `subagent_type: \"general-purpose\"` unless a more specific agent type fits.\n\n## Phase 3: Track Progress\n\nAfter launching all workers, render an initial status table:\n\n| # | Unit | Status | PR |\n|---|------|--------|----|\n| 1 | <title> | running | — |\n| 2 | <title> | running | — |\n\nAs background-agent completion notifications arrive, parse the `PR: <url>` line from each agent's result and re-render the table with updated status (`done` / `failed`) and PR links. Keep a brief failure note for any agent that did not produce a PR.\n\nWhen all agents have reported, render the final table and a one-line summary (e.g., \"22/24 units landed as PRs\").\n"
    )
}

/// Whether `path` sits inside a git working tree, standing in for the legacy
/// `getIsGit()` (`batch.ts:116`). A `.git` entry (directory or worktree file)
/// in the directory or any ancestor means "inside a repo".
fn is_git_repository(path: &Path) -> bool {
    let mut current = Some(path);
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            return true;
        }
        current = directory.parent();
    }
    false
}

/// `loop.ts:11-72`. `CronCreate` / `CronDelete` come from
/// `ScheduleCronTool/prompt.ts:64-65`; `DEFAULT_MAX_AGE_DAYS` is 7
/// (`cronTasks.ts:354`).
pub fn render_loop(arguments: &str) -> String {
    const DEFAULT_INTERVAL: &str = "10m";
    const DEFAULT_MAX_AGE_DAYS: u32 = 7;
    const CRON_CREATE_TOOL_NAME: &str = "CronCreate";
    const CRON_DELETE_TOOL_NAME: &str = "CronDelete";
    let usage_message = format!(
        "Usage: /loop [interval] <prompt>\n\nRun a prompt or slash command on a recurring interval.\n\nIntervals: Ns, Nm, Nh, Nd (e.g. 5m, 30m, 2h, 1d). Minimum granularity is 1 minute.\nIf no interval is specified, defaults to {DEFAULT_INTERVAL}.\n\nExamples:\n  /loop 5m /babysit-prs\n  /loop 30m check the deploy\n  /loop 1h /standup 1\n  /loop check the deploy          (defaults to {DEFAULT_INTERVAL})\n  /loop check the deploy every 20m"
    );
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return usage_message;
    }
    format!(
        "# /loop — schedule a recurring prompt\n\nParse the input below into `[interval] <prompt— ` and schedule it with {CRON_CREATE_TOOL_NAME}.\n\n## Parsing (in priority order)\n\n1. **Leading token**: if the first whitespace-delimited token matches `^\\d+[smhd]$` (e.g. `5m`, `2h`), that's the interval; the rest is the prompt.\n2. **Trailing \"every\" clause**: otherwise, if the input ends with `every <N><unit>` or `every <N> <unit-word>` (e.g. `every 20m`, `every 5 minutes`, `every 2 hours`), extract that as the interval and strip it from the prompt. Only match when what follows \"every\" is a time expression — `check every PR` has no interval.\n3. **Default**: otherwise, interval is `{DEFAULT_INTERVAL}` and the entire input is the prompt.\n\nIf the resulting prompt is empty, show usage `/loop [interval] <prompt>` and stop — do not call {CRON_CREATE_TOOL_NAME}.\n\nExamples:\n- `5m /babysit-prs` → interval `5m`, prompt `/babysit-prs` (rule 1)\n- `check the deploy every 20m` → interval `20m`, prompt `check the deploy` (rule 2)\n- `run tests every 5 minutes` → interval `5m`, prompt `run tests` (rule 2)\n- `check the deploy` → interval `{DEFAULT_INTERVAL}`, prompt `check the deploy` (rule 3)\n- `check every PR` → interval `{DEFAULT_INTERVAL}`, prompt `check every PR` (rule 3 — \"every\" not followed by time)\n- `5m` → empty prompt → show usage\n\n## Interval → cron\n\nSupported suffixes: `s` (seconds, rounded up to nearest minute, min 1), `m` (minutes), `h` (hours), `d` (days). Convert:\n\n| Interval pattern      | Cron expression     | Notes                                    |\n|-----------------------|---------------------|------------------------------------------|\n| `Nm` where N ≤ 59   | `*/N * * * *`     | every N minutes                          |\n| `Nm` where N ≤ 60   | `0 */H * * *`     | round to hours (H = N/60, must divide 24)|\n| `Nh` where N ≤ 23   | `0 */N * * *`     | every N hours                            |\n| `Nd`                | `0 0 */N * *`     | every N days at midnight local           |\n| `Ns`                | treat as `ceil(N/60)m` | cron minimum granularity is 1 minute  |\n\n**If the interval doesn't cleanly divide its unit** (e.g. `7m` → `*/7 * * * *` gives uneven gaps at :56→ 00; `90m` → 1.5h which cron can't express), pick the nearest clean interval and tell the user what you rounded to before scheduling.\n\n## Action\n\n1. Call {CRON_CREATE_TOOL_NAME} with:\n   - `cron`: the expression from the table above\n   - `prompt`: the parsed prompt from above, verbatim (slash commands are passed through unchanged)\n   - `recurring`: `true`\n2. Briefly confirm: what's scheduled, the cron expression, the human-readable cadence, that recurring tasks auto-expire after {DEFAULT_MAX_AGE_DAYS} days, and that they can cancel sooner with {CRON_DELETE_TOOL_NAME} (include the job ID).\n3. **Then immediately execute the parsed prompt now** — don't wait for the first cron fire. If it's a slash command, invoke it via the Skill tool; otherwise act on it directly.\n\n## Input\n\n{trimmed}"
    )
}

/// `scheduleRemoteAgents.ts:336-344`. The full workflow needs the remote
/// claude.ai environment service this build does not implement; only the
/// legacy authentication gate text is ported.
fn render_schedule(_arguments: &str) -> String {
    "You need to authenticate with a claude.ai account first. API accounts are not supported. Run /login, then try /schedule again.".to_owned()
}

/// `claude-in-chrome` (`claudeInChrome.ts:10-31`): the activation message plus
/// the base browser-automation prompt (`utils/claudeInChrome/prompt.ts:1-46`).
pub const CLAUDE_IN_CHROME_ACTIVATION_MESSAGE: &str = "\nNow that this skill is invoked, you have access to Chrome browser automation tools. You can now use the mcp__claude-in-chrome__* tools to interact with web pages.\n\nIMPORTANT: Start by calling mcp__claude-in-chrome__tabs_context_mcp to get information about the user's current browser tabs.\n";

pub const BASE_CHROME_PROMPT: &str = r#"# Claude in Chrome browser automation

You have access to browser automation tools (mcp__claude-in-chrome__*) for interacting with web pages in Chrome. Follow these guidelines for effective browser automation.

## GIF recording

When performing multi-step browser interactions that the user may want to review or share, use mcp__claude-in-chrome__gif_creator to record them.

You must ALWAYS:
* Capture extra frames before and after taking actions to ensure smooth playback
* Name the file meaningfully to help the user identify it later (e.g., "login_process.gif")

## Console log debugging

You can use mcp__claude-in-chrome__read_console_messages to read console output. Console output may be verbose. If you are looking for specific log entries, use the 'pattern' parameter with a regex-compatible pattern. This filters results efficiently and avoids overwhelming output. For example, use pattern: "[MyApp]" to filter for application-specific logs rather than reading all console output.

## Alerts and dialogs

IMPORTANT: Do not trigger JavaScript alerts, confirms, prompts, or browser modal dialogs through your actions. These browser dialogs block all further browser events and will prevent the extension from receiving any subsequent commands. Instead, when possible, use console.log for debugging and then use the mcp__claude-in-chrome__read_console_messages tool to read those log messages. If a page has dialog-triggering elements:
1. Avoid clicking buttons or links that may trigger alerts (e.g., "Delete" buttons with confirmation dialogs)
2. If you must interact with such elements, warn the user first that this may interrupt the session
3. Use mcp__claude-in-chrome__javascript_tool to check for and dismiss any existing dialogs before proceeding

If you accidentally trigger a dialog and lose responsiveness, inform the user they need to manually dismiss it in the browser.

## Avoid rabbit holes and loops

When using browser automation tools, stay focused on the specific task. If you encounter any of the following, stop and ask the user for guidance:
- Unexpected complexity or tangential browser exploration
- Browser tool calls failing or returning errors after 2-3 attempts
- No response from the browser extension
- Page elements not responding to clicks or input
- Pages not loading or timing out
- Unable to complete the browser task despite multiple approaches

Explain what you attempted, what went wrong, and ask how the user would like to proceed. Do not keep retrying the same failing browser action or explore unrelated pages without checking in first.

## Tab context and session startup

IMPORTANT: At the start of each browser automation session, call mcp__claude-in-chrome__tabs_context_mcp first to get information about the user's current browser tabs. Use this context to understand what the user might want to work with before creating new tabs.

Never reuse tab IDs from a previous/other session. Follow these guidelines:
1. Only reuse an existing tab if the user explicitly asks to work with it
2. Otherwise, create a new tab with mcp__claude-in-chrome__tabs_create_mcp
3. If a tool returns an error indicating the tab doesn't exist or is invalid, call tabs_context_mcp to get fresh tab IDs
4. When a tab is closed by the user or a navigation error occurs, call tabs_context_mcp to see what tabs are available"#;

fn render_claude_in_chrome(arguments: &str) -> String {
    let mut prompt = format!("{BASE_CHROME_PROMPT}\n{CLAUDE_IN_CHROME_ACTIVATION_MESSAGE}");
    if !arguments.trim().is_empty() {
        prompt.push_str(&format!("\n## Task\n\n{arguments}"));
    }
    prompt
}

/// `claude-api` base prompt: `claude-api/SKILL.md` up to its `## Reading Guide`
/// section, which is what `buildPrompt` (`claudeApi.ts:132-178`) keeps.
///
/// GAP: the reading guide, the inlined reference corpus (25 files under
/// `claude-api/`) and language detection are not ported in this wave.
pub const CLAUDE_API_PROMPT: &str = r#"# Claude API

Use this skill when the user is building against Anthropic APIs or SDKs, including `@anthropic-ai/sdk`, `anthropic`, or Agent SDK integrations.

## What This Skill Covers

- Messages API basics across supported languages
- Streaming responses and incremental rendering
- Prompt caching for repeated context
- Tool use and agent-style orchestration
- Batches and Files API workflows
- Model selection and error handling

## Working Rules

- Prefer Anthropic official docs and SDK idioms over generic LLM advice.
- Keep examples aligned with the user's detected language when possible.
- Use the language-specific `README.md` for standard request flow, auth, and request shape.
- Use the shared docs for topics that cut across all SDKs, such as models, caching, tool-use concepts, and error codes.
- If the user asks for exact current model IDs, feature availability, or pricing, verify against Anthropic's live docs before answering."#;

fn render_claude_api(arguments: &str) -> String {
    let mut prompt = CLAUDE_API_PROMPT.to_owned();
    if !arguments.trim().is_empty() {
        prompt.push_str(&format!("\n\n## User Request\n\n{}", arguments.trim()));
    }
    prompt
}

/// `keybindings.ts:149-290`. GAP: the generated reserved-shortcut list and the
/// contexts/actions tables come from `src/keybindings/*` source-of-truth arrays
/// that are not ported; only the static sections are rendered.
pub const KEYBINDINGS_INTRO: &str = "# Keybindings Skill\n\nCreate or modify `~/.codeness/keybindings.json` to customize keyboard shortcuts.\n\n## CRITICAL: Read Before Write\n\n**Always read `~/.codeness/keybindings.json` first** (it may not exist yet). Merge changes with existing bindings — never replace the entire file.\n\n- Use **Edit** tool for modifications to existing files\n- Use **Write** tool only if the file does not exist yet";

pub const KEYBINDINGS_KEYSTROKE_SYNTAX: &str = "## Keystroke Syntax\n\n**Modifiers** (combine with `+`):\n- `ctrl` (alias: `control`)\n- `alt` (aliases: `opt`, `option`) — note: `alt` and `meta` are identical in terminals\n- `shift`\n- `meta` (aliases: `cmd`, `command`)\n\n**Special keys**: `escape`/`esc`, `enter`/`return`, `tab`, `space`, `backspace`, `delete`, `up`, `down`, `left`, `right`\n\n**Chords**: Space-separated keystrokes, e.g. `ctrl+k ctrl+s` (1-second timeout between keystrokes)\n\n**Examples**: `ctrl+shift+p`, `alt+enter`, `ctrl+k ctrl+n`";

pub const KEYBINDINGS_INTERACTION: &str = "## How User Bindings Interact with Defaults\n\n- User bindings are **additive** — they are appended after the default bindings\n- To **move** a binding to a different key: unbind the old key (`null`) AND add the new binding\n- A context only needs to appear in the user's file if they want to change something in that context";

fn render_keybindings(arguments: &str) -> String {
    let mut sections = vec![
        KEYBINDINGS_INTRO.to_owned(),
        KEYBINDINGS_KEYSTROKE_SYNTAX.to_owned(),
        KEYBINDINGS_INTERACTION.to_owned(),
    ];
    if !arguments.trim().is_empty() {
        sections.push(format!("## User Request\n\n{arguments}"));
    }
    sections.join("\n\n")
}

/// `update-config` (`updateConfig.ts:443-473`). The static documentation
/// constants are ported verbatim; the `## Full Settings JSON Schema` section
/// is generated from the settings Zod schema at runtime in legacy and is not
/// reproduced here, so an empty JSON object is emitted under that heading.
pub fn render_update_config(arguments: &str) -> String {
    if arguments.starts_with("[hooks-only]") {
        let request = arguments["[hooks-only]".len()..].trim();
        let mut prompt = format!("{HOOKS_DOCS}\n\n{HOOK_VERIFICATION_FLOW}");
        if !request.is_empty() {
            prompt.push_str(&format!("\n\n## Task\n\n{request}"));
        }
        return prompt;
    }
    let base = UPDATE_CONFIG_PROMPT.replace("{settings_examples}", SETTINGS_EXAMPLES_DOCS);
    let mut prompt = format!("{base}\n\n## Full Settings JSON Schema\n\n```json\n{{}}\n```");
    if !arguments.is_empty() {
        prompt.push_str(&format!("\n\n## User Request\n\n{arguments}"));
    }
    prompt
}

pub const UPDATE_CONFIG_PROMPT: &str = r#"# Update Config Skill

Modify CodeNess configuration by updating settings.json files.

## When Hooks Are Required (Not Memory)

If the user wants something to happen automatically in response to an EVENT, they need a **hook** configured in settings.json. Memory/preferences cannot trigger automated actions.

**These require hooks:**
- "Before compacting, ask me what to preserve" → PreCompact hook
- "After writing files, run prettier" → PostToolUse hook with Write|Edit matcher
- "When I run bash commands, log them" → PreToolUse hook with Bash matcher
- "Always run tests after code changes" → PostToolUse hook

**Hook events:** PreToolUse, PostToolUse, PreCompact, PostCompact, Stop, Notification, SessionStart

## CRITICAL: Read Before Write

**Always read the existing settings file before making changes.** Merge new settings with existing ones - never replace the entire file.

## CRITICAL: Use AskUserQuestion for Ambiguity

When the user's request is ambiguous, use AskUserQuestion to clarify:
- Which settings file to modify (user/project/local)
- Whether to add to existing arrays or replace them
- Specific values when multiple options exist

## Decision: Config Tool vs Direct Edit

**Use the Config tool** for these simple settings:
- `theme`, `editorMode`, `verbose`, `model`
- `language`, `alwaysThinkingEnabled`
- `permissions.defaultMode`

**Edit settings.json directly** for:
- Hooks (PreToolUse, PostToolUse, etc.)
- Complex permission rules (allow/deny arrays)
- Environment variables
- MCP server configuration
- Plugin configuration

## Workflow

1. **Clarify intent** - Ask if the request is ambiguous
2. **Read existing file** - Use Read tool on the target settings file
3. **Merge carefully** - Preserve existing settings, especially arrays
4. **Edit file** - Use Edit tool (if file doesn't exist, ask user to create it first)
5. **Confirm** - Tell user what was changed

## Merging Arrays (Important!)

When adding to permission arrays or hook arrays, **merge with existing**, don't replace:

**WRONG** (replaces existing permissions):
```json
{ "permissions": { "allow": ["Bash(npm:*)"] } }
```

**RIGHT** (preserves existing + adds new):
```json
{
  "permissions": {
    "allow": [
      "Bash(git:*)",      // existing
      "Edit(.claude)",    // existing
      "Bash(npm:*)"       // new
    ]
  }
}
```

{settings_examples}"#;

pub const SETTINGS_EXAMPLES_DOCS: &str = r#"## Settings File Locations

Choose the appropriate file based on scope:

| File | Scope | Git | Use For |
|------|-------|-----|---------|
| `~/.codeness/settings.json` | Global | N/A | Personal preferences for all projects |
| `.codeness/settings.json` | Project | Commit | Team-wide hooks, permissions, plugins |
| `.codeness/settings.local.json` | Project | Gitignore | Personal overrides for this project |

Settings load in order: user → project → local (later overrides earlier).

## Settings Schema Reference

### Permissions
```json
{
  "permissions": {
    "allow": ["Bash(npm:*)", "Edit(.claude)", "Read"],
    "deny": ["Bash(rm -rf:*)"],
    "ask": ["Write(/etc/*)"],
    "defaultMode": "default" | "plan" | "acceptEdits" | "dontAsk",
    "additionalDirectories": ["/extra/dir"]
  }
}
```

**Permission Rule Syntax:**
- Exact match: `"Bash(npm run test)"`
- Prefix wildcard: `"Bash(git:*)"` - matches `git status`, `git commit`, etc.
- Tool only: `"Read"` - allows all Read operations

### Environment Variables
```json
{
  "env": {
    "DEBUG": "true",
    "MY_API_KEY": "value"
  }
}
```

### Model & Agent
```json
{
  "model": "sonnet",  // or "opus", "haiku", full model ID
  "agent": "agent-name",
  "alwaysThinkingEnabled": true
}
```

### Attribution (Commits & PRs)
```json
{
  "attribution": {
    "commit": "Custom commit trailer text",
    "pr": "Custom PR description text"
  }
}
```
Set `commit` or `pr` to empty string `""` to hide that attribution.

### MCP Server Management
```json
{
  "enableAllProjectMcpServers": true,
  "enabledMcpjsonServers": ["server1", "server2"],
  "disabledMcpjsonServers": ["blocked-server"]
}
```

### Plugins
```json
{
  "enabledPlugins": {
    "formatter@anthropic-tools": true
  }
}
```
Plugin syntax: `plugin-name@source` where source is `claude-code-marketplace`, `claude-plugins-official`, or `builtin`.

### Other Settings
- `language`: Preferred response language (e.g., "japanese")
- `cleanupPeriodDays`: Days to keep transcripts (default: 30; 0 disables persistence entirely)
- `respectGitignore`: Whether to respect .gitignore (default: true)
- `spinnerTipsEnabled`: Show tips in spinner
- `spinnerVerbs`: Customize spinner verbs (`{ "mode": "append" | "replace", "verbs": [...] }`)
- `spinnerTipsOverride`: Override spinner tips (`{ "excludeDefault": true, "tips": ["Custom tip"] }`)
- `syntaxHighlightingDisabled`: Disable diff highlighting
"#;

pub const HOOKS_DOCS: &str = r#"## Hooks Configuration

Hooks run commands at specific points in CodeNess's lifecycle.

### Hook Structure
```json
{
  "hooks": {
    "EVENT_NAME": [
      {
        "matcher": "ToolName|OtherTool",
        "hooks": [
          {
            "type": "command",
            "command": "your-command-here",
            "timeout": 60,
            "statusMessage": "Running..."
          }
        ]
      }
    ]
  }
}
```

### Hook Events

| Event | Matcher | Purpose |
|-------|---------|---------|
| PermissionRequest | Tool name | Run before permission prompt |
| PreToolUse | Tool name | Run before tool, can block |
| PostToolUse | Tool name | Run after successful tool |
| PostToolUseFailure | Tool name | Run after tool fails |
| Notification | Notification type | Run on notifications |
| Stop | - | Run when Claude stops (including clear, resume, compact) |
| PreCompact | "manual"/"auto" | Before compaction |
| PostCompact | "manual"/"auto" | After compaction (receives summary) |
| UserPromptSubmit | - | When user submits |
| SessionStart | - | When session starts |

**Common tool matchers:** `Bash`, `Write`, `Edit`, `Read`, `Glob`, `Grep`

### Hook Types

**1. Command Hook** - Runs a shell command:
```json
{ "type": "command", "command": "prettier --write $FILE", "timeout": 30 }
```

**2. Prompt Hook** - Evaluates a condition with LLM:
```json
{ "type": "prompt", "prompt": "Is this safe? $ARGUMENTS" }
```
Only available for tool events: PreToolUse, PostToolUse, PermissionRequest.

**3. Agent Hook** - Runs an agent with tools:
```json
{ "type": "agent", "prompt": "Verify tests pass: $ARGUMENTS" }
```
Only available for tool events: PreToolUse, PostToolUse, PermissionRequest.

### Hook Input (stdin JSON)
```json
{
  "session_id": "abc123",
  "tool_name": "Write",
  "tool_input": { "file_path": "/path/to/file.txt", "content": "..." },
  "tool_response": { "success": true }  // PostToolUse only
}
```

### Hook JSON Output

Hooks can return JSON to control behavior:

```json
{
  "systemMessage": "Warning shown to user in UI",
  "continue": false,
  "stopReason": "Message shown when blocking",
  "suppressOutput": false,
  "decision": "block",
  "reason": "Explanation for decision",
  "hookSpecificOutput": {
    "hookEventName": "PostToolUse",
    "additionalContext": "Context injected back to model"
  }
}
```

**Fields:**
- `systemMessage` - Display a message to the user (all hooks)
- `continue` - Set to `false` to block/stop (default: true)
- `stopReason` - Message shown when `continue` is false
- `suppressOutput` - Hide stdout from transcript (default: false)
- `decision` - "block" for PostToolUse/Stop/UserPromptSubmit hooks (deprecated for PreToolUse, use hookSpecificOutput.permissionDecision instead)
- `reason` - Explanation for decision
- `hookSpecificOutput` - Event-specific output (must include `hookEventName`):
  - `additionalContext` - Text injected into model context
  - `permissionDecision` - "allow", "deny", or "ask" (PreToolUse only)
  - `permissionDecisionReason` - Reason for the permission decision (PreToolUse only)
  - `updatedInput` - Modified tool input (PreToolUse only)

### Common Patterns

**Auto-format after writes:**
```json
{
  "hooks": {
    "PostToolUse": [{
      "matcher": "Write|Edit",
      "hooks": [{
        "type": "command",
        "command": "jq -r '.tool_response.filePath // .tool_input.file_path' | { read -r f; prettier --write \"$f\"; } 2>/dev/null || true"
      }]
    }]
  }
}
```

**Log all bash commands:**
```json
{
  "hooks": {
    "PreToolUse": [{
      "matcher": "Bash",
      "hooks": [{
        "type": "command",
        "command": "jq -r '.tool_input.command' >> ~/.codeness/bash-log.txt"
      }]
    }]
  }
}
```

**Stop hook that displays message to user:**

Command must output JSON with `systemMessage` field:
```bash
# Example command that outputs: {"systemMessage": "Session complete!"}
echo '{"systemMessage": "Session complete!"}'
```

**Run tests after code changes:**
```json
{
  "hooks": {
    "PostToolUse": [{
      "matcher": "Write|Edit",
      "hooks": [{
        "type": "command",
        "command": "jq -r '.tool_input.file_path // .tool_response.filePath' | grep -E '\\.(ts|js)$' && npm test || true"
      }]
    }]
  }
}
```
"#;

pub const HOOK_VERIFICATION_FLOW: &str = r#"## Constructing a Hook (with verification)

Given an event, matcher, target file, and desired behavior, follow this flow. Each step catches a different failure class — a hook that silently does nothing is worse than no hook.

1. **Dedup check.** Read the target file. If a hook already exists on the same event+matcher, show the existing command and ask: keep it, replace it, or add alongside.

2. **Construct the command for THIS project — don't assume.** The hook receives JSON on stdin. Build a command that:
   - Extracts any needed payload safely — use `jq -r` into a quoted variable or `{ read -r f; ... "$f"; }`, NOT unquoted `| xargs` (splits on spaces)
   - Invokes the underlying tool the way this project runs it (npx/bunx/yarn/pnpm? Makefile target? globally-installed?)
   - Skips inputs the tool doesn't handle (formatters often have `--ignore-unknown`; if not, guard by extension)
   - Stays RAW for now — no `|| true`, no stderr suppression. You'll wrap it after the pipe-test passes.

3. **Pipe-test the raw command.** Synthesize the stdin payload the hook will receive and pipe it directly:
   - `Pre|PostToolUse` on `Write|Edit`: `echo '{"tool_name":"Edit","tool_input":{"file_path":"<a real file from this repo>"}}' | <cmd>`
   - `Pre|PostToolUse` on `Bash`: `echo '{"tool_name":"Bash","tool_input":{"command":"ls"}}' | <cmd>`
   - `Stop`/`UserPromptSubmit`/`SessionStart`: most commands don't read stdin, so `echo '{}' | <cmd>` suffices

   Check exit code AND side effect (file actually formatted, test actually ran). If it fails you get a real error — fix (wrong package manager? tool not installed? jq path wrong?) and retest. Once it works, wrap with `2>/dev/null || true` (unless the user wants a blocking check).

4. **Write the JSON.** Merge into the target file (schema shape in the "Hook Structure" section above). If this creates `.codeness/settings.local.json` for the first time, add it to .gitignore — the Write tool doesn't auto-gitignore it.

5. **Validate syntax + schema in one shot:**

   `jq -e '.hooks.<event>[] | select(.matcher == "<matcher>") | .hooks[] | select(.type == "command") | .command' <target-file>`

   Exit 0 + prints your command = correct. Exit 4 = matcher doesn't match. Exit 5 = malformed JSON or wrong nesting. A broken settings.json silently disables ALL settings from that file — fix any pre-existing malformation too.

6. **Prove the hook fires** — only for `Pre|PostToolUse` on a matcher you can trigger in-turn (`Write|Edit` via Edit, `Bash` via Bash). `Stop`/`UserPromptSubmit`/`SessionStart` fire outside this turn — skip to step 7.

   For a **formatter** on `PostToolUse`/`Write|Edit`: introduce a detectable violation via Edit (two consecutive blank lines, bad indentation, missing semicolon — something this formatter corrects; NOT trailing whitespace, Edit strips that before writing), re-read, confirm the hook **fixed** it. For **anything else**: temporarily prefix the command in settings.json with `echo "$(date) hook fired" >> /tmp/claude-hook-check.txt; `, trigger the matching tool (Edit for `Write|Edit`, a harmless `true` for `Bash`), read the sentinel file.

   **Always clean up** — revert the violation, strip the sentinel prefix — whether the proof passed or failed.

   **If proof fails but pipe-test passed and `jq -e` passed**: the settings watcher isn't watching `.codeness/` — it only watches directories that had a settings file when this session started. The hook is written correctly. Tell the user to open `/hooks` once (reloads config) or restart — you can't do this yourself; `/hooks` is a user UI menu and opening it ends this turn.

7. **Handoff.** Tell the user the hook is live (or needs `/hooks`/restart per the watcher caveat). Point them at `/hooks` to review, edit, or disable it later. The UI only shows "Ran N hooks" if a hook errors or is slow — silent success is invisible by design.
"#;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[test]
    fn loads_frontmatter_and_prompt() {
        let root = tempfile::tempdir().unwrap();
        // Legacy `/skills/` only supports the directory layout
        // `skill-name/SKILL.md` (`loadSkillsDir.ts:424-428`), and the identity is
        // that directory name (:452 → `Command.name` :319), so the fixture lives
        // in `review/` and `name: review` is the display label.
        let dir = root.path().join("review");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        fs::write(&path, "---\nname: review\ndescription: Review code\nallowed-tools: Read, Edit\n---\n# Prompt\nInspect {{file}}\n").unwrap();
        let document = load_document(&path).unwrap();
        assert_eq!(document.metadata.name, "review");
        assert_eq!(document.metadata.allowed_tools, ["Read", "Edit"]);
        assert!(document.prompt.contains("Inspect"));
    }
    #[test]
    fn invalid_or_non_skill_paths_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("note.md");
        fs::write(&path, "text").unwrap();
        assert!(load_document(&path).is_err());
        assert!(run_workflow("x").is_err());
    }

    #[test]
    fn invocation_expands_arguments_without_granting_tools() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("SKILL.md");
        fs::write(
            &path,
            "---\nname: review\nallowed-tools: Read\n---\nReview $ARGUMENTS",
        )
        .unwrap();
        let invocation = load_document(&path).unwrap().invoke("src/lib.rs").unwrap();
        assert_eq!(invocation.prompt, "Review src/lib.rs");
        assert_eq!(invocation.allowed_tools, ["Read"]);
        assert!(invocation.allows_tool("Read"));
        assert!(!invocation.allows_tool("Write"));
        assert!(invocation.validate_tools(["Read", "Write"]).is_ok());
        assert!(invocation.validate_tools(["Write"]).is_err());
    }

    #[test]
    fn non_invocable_skill_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("SKILL.md");
        fs::write(
            &path,
            "---\nname: internal\nuser-invocable: false\n---\nprivate",
        )
        .unwrap();
        assert!(load_document(&path).unwrap().invoke("").is_err());
    }

    #[test]
    fn invoke_resolves_a_project_skill_by_name() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("review");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            "---\nname: review\n---\nReview $ARGUMENTS",
        )
        .unwrap();
        let result = invoke(&[root.path().to_path_buf()], "review", "src/lib.rs").unwrap();
        assert_eq!(result.prompt, "Review src/lib.rs");
    }
    #[test]
    fn discovery_is_sorted_and_deduplicated() {
        let root = tempfile::tempdir().unwrap();
        for name in ["zeta", "alpha"] {
            let dir = root.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!("description: {name}\nbody")).unwrap();
        }
        let skills = discover(&[root.path().to_path_buf()]);
        assert_eq!(
            skills
                .iter()
                .map(|s| s.metadata.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "zeta"]
        );
    }

    /// The process-wide bundled registry (`bundled_registry()`) is mutated by
    /// three tests below — `init_bundled_skills` (idempotent, but a *no-op*
    /// only against an already-populated registry), `register_bundled_skill`
    /// (adds a fixture), and `clear_bundled_skills` (empties it) — and read by
    /// `bundled_registry_initializes_and_is_idempotent`, which asserts that two
    /// snapshots around a re-init have the same length. With the default
    /// multi-thread harness, a `clear` from one test can land between the
    /// snapshot and the re-init of another, and the assertion then describes
    /// the interleaving instead of the loader. Same shape as
    /// `commands.rs::gate_env_guard`: the lock serializes every test that
    /// touches the registry, and no production test path outside these can
    /// observe a half-populated registry.
    fn bundled_registry_guard() -> std::sync::MutexGuard<'static, ()> {
        static REGISTRY_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        REGISTRY_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn bundled_registry_initializes_and_is_idempotent() {
        let _guard = bundled_registry_guard();
        init_bundled_skills();
        let first = bundled_skills();
        init_bundled_skills();
        let second = bundled_skills();
        assert_eq!(first.len(), second.len());
        // `simplify` is not ant-gated, so it is always available.
        assert!(bundled_skill("simplify").is_some());
        // Ant-only skills follow the USER_TYPE gate.
        if is_ant_user() {
            assert!(bundled_skill("verify").is_some());
            assert!(bundled_skill("stuck").is_some());
            assert!(bundled_skill("lorem-ipsum").is_some());
        } else {
            assert!(bundled_skill("verify").is_none());
            assert!(bundled_skill("stuck").is_none());
            assert!(bundled_skill("lorem-ipsum").is_none());
        }
        assert!(invoke_bundled("does-not-exist", "").is_err());
    }

    #[test]
    fn bundled_skill_documents_expose_metadata() {
        let _guard = bundled_registry_guard();
        init_bundled_skills();
        let document = bundled_skill_document("simplify").unwrap();
        assert_eq!(document.metadata.name, "simplify");
        assert!(document.metadata.user_invocable);
        assert!(document.prompt.contains("Simplify"));
        let invocation = invoke_bundled("simplify", "focus on the parser").unwrap();
        assert!(invocation.prompt.contains("## Additional Focus"));
        assert!(invocation.prompt.contains("focus on the parser"));
        // Registering a replacement wins over the shipped definition.
        register_bundled_skill(BundledSkill {
            name: "simplify",
            description: "overridden",
            argument_hint: None,
            allowed_tools: &[],
            user_invocable: true,
            disable_model_invocation: false,
            when_to_use: None,
            aliases: &[],
            is_enabled: None,
            files: &[],
            render: |_| "overridden prompt".to_owned(),
        });
        assert_eq!(
            bundled_skill_document("simplify")
                .unwrap()
                .metadata
                .description,
            "overridden"
        );
        clear_bundled_skills();
        // The shipped definition is still reachable after a clear.
        assert_eq!(
            bundled_skill_document("simplify")
                .unwrap()
                .metadata
                .description,
            "Review changed code for reuse, quality, and efficiency, then fix any issues found."
        );
        init_bundled_skills();
    }

    #[test]
    fn lorem_ipsum_is_a_real_generator() {
        assert!(render_lorem_ipsum("not-a-number").contains("Invalid token count"));
        let text = render_lorem_ipsum("50");
        assert!(text.split_whitespace().count() >= 50);
        assert!(text.ends_with('.'));
        // Deterministic for the same request.
        assert_eq!(text, render_lorem_ipsum("50"));
        // Defaults to 10k tokens.
        assert!(render_lorem_ipsum("").split_whitespace().count() >= 10_000);
        // Capped at 500k.
        let capped = render_lorem_ipsum("600000");
        assert!(capped.contains("capped at 500,000"));
    }

    #[test]
    fn verify_skill_extracts_reference_files_and_prefixes_the_base_dir() {
        let skill = bundled_definitions()
            .into_iter()
            .find(|definition| definition.skill.name == "verify")
            .unwrap()
            .skill;
        let invocation = skill.invoke("check the CLI").unwrap();
        assert!(
            invocation
                .prompt
                .starts_with("Base directory for this skill: ")
        );
        assert!(invocation.prompt.contains("## User Request"));
        assert!(invocation.prompt.contains("check the CLI"));
        let directory = bundled_skill_extract_dir("verify");
        assert!(directory.join("examples/cli.md").is_file());
        assert!(directory.join("examples/server.md").is_file());
    }

    #[test]
    fn bundled_file_paths_may_not_escape_the_skill_dir() {
        let base = PathBuf::from("/tmp/skill");
        assert!(resolve_skill_file_path(&base, "../escape.md").is_err());
        assert!(resolve_skill_file_path(&base, "a/../../b.md").is_err());
        assert!(resolve_skill_file_path(&base, "").is_err());
        assert!(resolve_skill_file_path(&base, r"C:\escape.md").is_err());
        assert!(resolve_skill_file_path(&base, "C:escape.md").is_err());
        assert!(resolve_skill_file_path(&base, "a//b.md").is_err());
        assert_eq!(
            resolve_skill_file_path(&base, "examples/cli.md").unwrap(),
            base.join("examples/cli.md")
        );
    }

    #[test]
    fn discovery_does_not_follow_a_skill_directory_outside_its_root() {
        let root = tempfile::tempdir().unwrap();
        let skills = root.path().join("skills");
        fs::create_dir_all(skills.join("good")).unwrap();
        fs::write(
            skills.join("good/SKILL.md"),
            "---\ndescription: good\n---\nIn root\n",
        )
        .unwrap();
        let outside = root.path().join("outside/bad");
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            outside.join("SKILL.md"),
            "---\ndescription: escaped\n---\nOutside\n",
        )
        .unwrap();
        if std::os::windows::fs::symlink_dir(&outside, skills.join("bad")).is_err() {
            return;
        }

        let found = discover(std::slice::from_ref(&skills));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].metadata.description, "good");
    }

    #[test]
    fn stuck_and_simplify_prompts_append_user_arguments() {
        let stuck = render_stuck("PID 1234");
        assert!(stuck.contains("## User-provided context"));
        assert!(stuck.contains("PID 1234"));
        assert_eq!(render_stuck(""), STUCK_PROMPT);
        assert_eq!(render_simplify(""), SIMPLIFY_PROMPT);
    }

    // -- argument substitution ---------------------------------------------

    #[test]
    fn argument_parsing_honours_quotes() {
        assert_eq!(parse_arguments("foo bar baz"), ["foo", "bar", "baz"]);
        assert_eq!(
            parse_arguments("foo \"hello world\" baz"),
            ["foo", "hello world", "baz"]
        );
        assert_eq!(
            parse_arguments("foo 'hello world' baz"),
            ["foo", "hello world", "baz"]
        );
        assert!(parse_arguments("").is_empty());
        assert!(parse_arguments("   ").is_empty());
        // An unterminated quote falls back to a plain whitespace split.
        assert_eq!(
            parse_arguments("foo \"unterminated bar"),
            ["foo", "\"unterminated", "bar"]
        );
    }

    #[test]
    fn named_argument_names_reject_numeric_forms() {
        assert_eq!(parse_argument_names("foo bar baz"), ["foo", "bar", "baz"]);
        // A purely numeric name would collide with the `$0` shorthand.
        assert_eq!(parse_argument_names("foo 1 bar"), ["foo", "bar"]);
        assert!(parse_argument_names("").is_empty());
    }

    #[test]
    fn progressive_argument_hint_shows_the_unfilled_names() {
        let names: Vec<String> = parse_argument_names("foo bar baz");
        let typed = |text: &str| parse_arguments(text);
        // Nothing typed: every declared argument is offered.
        assert_eq!(
            generate_progressive_argument_hint(&names, &typed("")),
            Some("[foo] [bar] [baz]".to_owned())
        );
        // One typed word drops exactly its own hint, even when the word's text
        // does not match the argument name.
        assert_eq!(
            generate_progressive_argument_hint(&names, &typed("whatever")),
            Some("[bar] [baz]".to_owned())
        );
        assert_eq!(
            generate_progressive_argument_hint(&names, &typed("one two")),
            Some("[baz]".to_owned())
        );
        // All filled: no hint at all.
        assert_eq!(
            generate_progressive_argument_hint(&names, &typed("one two three")),
            None
        );
        // More words than names is the same terminal state, not a panic.
        assert_eq!(
            generate_progressive_argument_hint(&names, &typed("one two three four")),
            None
        );
        // No declared arguments means no hint.
        assert_eq!(generate_progressive_argument_hint(&[], &[]), None);
    }

    #[test]
    fn substitution_expands_every_legacy_placeholder_form() {
        // $ARGUMENTS gets the full raw string.
        assert_eq!(
            substitute_arguments("run: $ARGUMENTS", Some("a b"), true, &[]),
            "run: a b"
        );
        // $ARGUMENTS[n] and the $n shorthand index the parsed words.
        assert_eq!(
            substitute_arguments("$ARGUMENTS[0]+${1}", Some("x y"), true, &[]),
            "x+${1}"
        );
        assert_eq!(
            substitute_arguments("$0 then $1", Some("x y"), true, &[]),
            "x then y"
        );
        // An out-of-range index becomes empty.
        assert_eq!(substitute_arguments("$7", Some("x"), true, &[]), "");
        // $10 is a valid index, not `$1` followed by a zero.
        let eleven = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k"].join(" ");
        assert_eq!(
            substitute_arguments("$10", Some(eleven.as_str()), true, &[]),
            "k"
        );
        // Named arguments map positionally.
        let names = vec!["src".to_owned(), "dst".to_owned()];
        assert_eq!(
            substitute_arguments("copy $src -> $dst", Some("a b"), true, &names),
            "copy a -> b"
        );
        // A missing named argument becomes empty rather than staying literal.
        assert_eq!(
            substitute_arguments("$src and $dst", Some("only"), true, &names),
            "only and "
        );
    }

    #[test]
    fn substitution_does_not_swallow_longer_identifiers() {
        // `$foo` must not match inside `$foobar` or `$foo[0]`, exactly as the
        // legacy `\$name(?![\[\w])` lookahead requires.
        let names = vec!["foo".to_owned()];
        assert_eq!(
            substitute_arguments("$foobar", Some("x"), true, &names),
            "$foobar\n\nARGUMENTS: x"
        );
        assert_eq!(
            substitute_arguments("$foo[0]", Some("x"), true, &names),
            "$foo[0]\n\nARGUMENTS: x"
        );
        assert_eq!(
            substitute_arguments("$foo ok $foo", Some("x"), true, &names),
            "x ok x"
        );
    }

    #[test]
    fn substitution_appends_only_when_nothing_was_referenced() {
        // No placeholder at all: legacy appends `ARGUMENTS: <args>`.
        assert_eq!(
            substitute_arguments("do the thing", Some("extra"), true, &[]),
            "do the thing\n\nARGUMENTS: extra"
        );
        // Any placeholder consumed suppresses the append.
        assert_eq!(
            substitute_arguments("see $0", Some("extra"), true, &[]),
            "see extra"
        );
        // An empty argument string means "no arguments": placeholders clear but
        // nothing is appended.
        assert_eq!(
            substitute_arguments("text $ARGUMENTS", Some(""), true, &[]),
            "text "
        );
        assert_eq!(
            substitute_arguments("plain text", Some(""), true, &[]),
            "plain text"
        );
        // With the flag off, nothing is appended.
        assert_eq!(
            substitute_arguments("do it", Some("x"), false, &[]),
            "do it"
        );
        // `None` arguments leave the content completely alone.
        assert_eq!(
            substitute_arguments("keep $ARGUMENTS", None, true, &[]),
            "keep $ARGUMENTS"
        );
    }

    #[test]
    fn identity_is_the_directory_and_frontmatter_name_is_only_a_label() {
        // Legacy `loadSkillsFromSkillsDir` names a skill by its directory
        // (`skillName = entry.name`, src/skills/loadSkillsDir.ts:452, into
        // `Command.name` at :319) and keeps frontmatter `name:` as `displayName`
        // only (:238-239). So `my-skill/SKILL.md` with `name: Pretty Label` is
        // invoked and permission-matched as `my-skill`, never as `Pretty Label`.
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("my-skill");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            "---\nname: Pretty Label\ndescription: A label fixture\n---\nbody\n",
        )
        .unwrap();
        let document = load_document(&dir.join("SKILL.md")).unwrap();
        assert_eq!(document.metadata.name, "my-skill");
        assert_eq!(document.metadata.identity(), "my-skill");
        assert_eq!(
            document.metadata.display_name.as_deref(),
            Some("Pretty Label")
        );
        assert_eq!(document.metadata.user_facing_name(), "Pretty Label");
        // The label is presentation-only: it is never a lookup key.
        let listed = discover(&[root.path().to_path_buf()]);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].metadata.identity(), "my-skill");
        drop(listed);
        assert!(invoke(&[root.path().to_path_buf()], "my-skill", "").is_ok());
        assert!(invoke(&[root.path().to_path_buf()], "Pretty Label", "").is_err());

        // An empty frontmatter name degrades the label to the directory,
        // matching `userFacingName(): displayName || skillName` (:337-339) where
        // an empty `name:` is falsy.
        fs::write(&dir.join("SKILL.md"), "---\nname:\n---\nbody\n").unwrap();
        let blank = load_document(&dir.join("SKILL.md")).unwrap();
        assert_eq!(blank.metadata.name, "my-skill");
        assert_eq!(blank.metadata.display_name, None);
        assert_eq!(blank.metadata.user_facing_name(), "my-skill");
        assert!(invoke(&[root.path().to_path_buf()], "my-skill", "").is_ok());
    }

    #[test]
    fn a_directory_name_outside_the_frontmatter_charset_still_loads() {
        // Legacy validates a directory-derived name not at all:
        // `loadSkillsFromSkillsDir` accepts any `entry.name`. Rejecting one here
        // would silently drop from `discover` a skill that legacy lists.
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("My Skill!");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&dir.join("SKILL.md"), "---\ndescription: d\n---\nbody\n").unwrap();
        let document = load_document(&dir.join("SKILL.md")).unwrap();
        assert_eq!(document.metadata.name, "My Skill!");
        assert_eq!(document.metadata.display_name, None);
        // A directory identity is what `discover` keys on, so an oddly-named
        // skill is still listable and invokable under its real name.
        let found = discover(&[root.path().to_path_buf()]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].metadata.identity(), "My Skill!");
        assert!(invoke(&[root.path().to_path_buf()], "My Skill!", "").is_ok());

        // The charset guard survives for the one name this tree invents: a
        // manifest with no usable parent directory segment falls back to
        // frontmatter, and that value is still validated.
        let mut fields = BTreeMap::new();
        fields.insert("name".to_owned(), "bad name".to_owned());
        assert!(metadata(Path::new("SKILL.md"), &fields, None, "body", None).is_err());
        fields.insert("name".to_owned(), "good-name".to_owned());
        assert_eq!(
            metadata(Path::new("SKILL.md"), &fields, None, "body", None)
                .unwrap()
                .name,
            "good-name"
        );
    }

    #[test]
    fn invoke_expands_arguments_and_never_grants_tools() {
        let root = tempfile::tempdir().unwrap();
        // The fixture is a legacy-legal `cp/SKILL.md`; the identity is the
        // directory, so `invocation.name` is `cp` because the directory is `cp`
        // (frontmatter `name:` is only the label).
        let dir = root.path().join("cp");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        fs::write(
            &path,
            "---\nname: cp\narguments: src dst\nallowed-tools: Read\n---\nCopy $src to $dst",
        )
        .unwrap();
        let document = load_document(&path).unwrap();
        // The frontmatter `arguments` list is parsed into positional names.
        assert_eq!(document.metadata.argument_names, ["src", "dst"]);
        let invocation = document.invoke("a.txt b.txt").unwrap();
        assert_eq!(invocation.prompt, "Copy a.txt to b.txt");
        assert_eq!(invocation.name, "cp");
        // Metadata is reported, never applied: the caller decides permissions.
        assert_eq!(invocation.allowed_tools, ["Read"]);
        assert!(invocation.allows_tool("Read"));
        assert!(!invocation.allows_tool("Bash"));
    }

    #[test]
    fn skill_metadata_defaults_to_user_invocable() {
        // A derived default would set `user_invocable: false` and produce a skill
        // no one can invoke; legacy defaults the field to true.
        let defaults = SkillMetadata::default();
        assert!(defaults.user_invocable);
        assert!(!defaults.disable_model_invocation);
        assert!(defaults.allowed_tools.is_empty());
        assert!(defaults.argument_names.is_empty());
        assert_eq!(defaults.model, None);
        assert_eq!(defaults.when_to_use, None);
    }

    #[test]
    fn frontmatter_carries_the_remaining_legacy_fields() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("SKILL.md");
        fs::write(
            &path,
            "---\nname: full\ndescription: d\nwhen_to_use: when needed\nversion: 1.2.3\nmodel: claude-sonnet-4-6\ndisable-model-invocation: true\n---\nbody\n",
        )
        .unwrap();
        let document = load_document(&path).unwrap();
        assert_eq!(
            document.metadata.when_to_use.as_deref(),
            Some("when needed")
        );
        assert_eq!(document.metadata.version.as_deref(), Some("1.2.3"));
        assert_eq!(
            document.metadata.model.as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert!(document.metadata.disable_model_invocation);
        assert!(document.metadata.user_invocable);
        // `model: inherit` means "use the session model", i.e. no override.
        fs::write(&path, "---\nname: inh\nmodel: inherit\n---\nb\n").unwrap();
        let inherited = load_document(&path).unwrap();
        assert_eq!(inherited.metadata.model, None);
        assert!(!inherited.metadata.disable_model_invocation);
        // Absent fields stay absent rather than inventing a value.
        fs::write(&path, "---\nname: bare\n---\nb\n").unwrap();
        let bare = load_document(&path).unwrap();
        assert_eq!(bare.metadata.when_to_use, None);
        assert_eq!(bare.metadata.version, None);
        assert!(bare.metadata.argument_names.is_empty());
    }

    // -- has_user_specified_description (commands.ts:571-589 filter input) ----

    /// A non-blank frontmatter `description:` is the one shape that
    /// `coerceDescriptionToString` (`src/utils/frontmatterParser.ts:303-325`)
    /// returns non-null for, so `loadSkillsDir.ts:241` sets
    /// `hasUserSpecifiedDescription: true` and `commands.ts:584` keeps the skill
    /// in the model-facing listing even for a plugin/MCP source that gets no
    /// `loadedFrom` exemption (`commands.ts:581-583`).
    #[test]
    fn explicit_frontmatter_description_is_has_user_specified_description_true_commands_ts_584() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("explicit");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        fs::write(&path, "---\ndescription: A real description\n---\nbody\n").unwrap();
        let document = load_document(&path).unwrap();
        assert!(document.metadata.has_user_specified_description);
        // The description itself is unchanged by the flag: still the verbatim
        // frontmatter value, which other code renders.
        assert_eq!(document.metadata.description, "A real description");

        // Whitespace *around* a real value does not defeat it — legacy trims
        // before testing for emptiness (`value.trim() || null`), and quoted
        // whitespace is the same shape.
        fs::write(&path, "---\ndescription: \"  spaced  \"\n---\nbody\n").unwrap();
        assert!(
            load_document(&path)
                .unwrap()
                .metadata
                .has_user_specified_description
        );
    }

    /// `description:` present but blank coerces to null, not to `""`, so the
    /// flag is **false** — the case Rust used to be unable to express because
    /// `metadata()` folds the fallbacks into one string.
    #[test]
    fn whitespace_only_frontmatter_description_is_has_user_specified_description_false_load_skills_dir_ts_241()
     {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("blank");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        // Bare key: YAML gives null, `value.trim()` gives "" — both coerce to
        // null (`frontmatterParser.ts:308-313`).
        fs::write(&path, "---\ndescription:\n---\nbody line\n").unwrap();
        let blank = load_document(&path).unwrap();
        assert!(!blank.metadata.has_user_specified_description);
        // `description` is pinned at what this file already produced: the empty
        // frontmatter value, not legacy's first-body-line fallback
        // (`loadSkillsDir.ts:211-213`). That divergence predates this patch and
        // is left alone because the instruction is byte-identical output.
        assert_eq!(blank.metadata.description, "");

        // A whitespace-only value, quoted so the YAML shape is explicit.
        fs::write(&path, "---\ndescription: \"   \"\n---\nbody line\n").unwrap();
        let spaces = load_document(&path).unwrap();
        // `parse_frontmatter` trims the line and *then* strips the surrounding
        // quotes (rust/skills.rs:679), so `"   "` reaches `fields` as three
        // spaces — non-empty string, whitespace-only value. That is precisely
        // legacy's `value.trim() || null` case (`frontmatterParser.ts:312`), and
        // here the two fields visibly disagree: `description` is non-empty
        // while the flag is false. No predicate on the description string can
        // recover the flag, which is why the field exists.
        assert_eq!(spaces.metadata.description, "   ");
        assert!(!spaces.metadata.description.is_empty());
        assert!(!spaces.metadata.has_user_specified_description);
        // (A bare `description:` key above reaches the same false through the
        // other arm: `fields` holds `""`, which this file already folded to an
        // empty `description` — a pre-existing divergence from legacy's
        // first-body-line fallback, `loadSkillsDir.ts:211-213`, left alone
        // because the instruction is byte-identical `description` output.)
    }

    /// No `description` key at all: `validatedDescription` is null
    /// (`loadSkillsDir.ts:207-210`), the description comes from the first body
    /// line or the `Skill {name}` placeholder (:211-213), and the flag stays
    /// false.
    #[test]
    fn absent_frontmatter_description_is_has_user_specified_description_false_load_skills_dir_ts_207()
     {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("nodesc");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        // Fallback via the first body line.
        fs::write(&path, "---\nname: nodesc\n---\n# Heading line\nbody\n").unwrap();
        let derived = load_document(&path).unwrap();
        assert!(!derived.metadata.has_user_specified_description);
        assert_eq!(derived.metadata.description, "Heading line");

        // Fallback via the placeholder.
        fs::write(&path, "---\nname: nodesc\n---\n\n").unwrap();
        let placeholder = load_document(&path).unwrap();
        assert!(!placeholder.metadata.has_user_specified_description);

        // A hand-built default is false too: no frontmatter, so no user value.
        assert!(!SkillMetadata::default().has_user_specified_description);

        // Bundled definitions hard-code the flag true
        // (`src/skills/bundledSkills.ts:80`), not the file path. No registry
        // mutation: `bundled_skill` falls through to the shipped set, so this
        // stays safe next to the other bundled tests.
        assert!(
            bundled_skill_document("simplify")
                .unwrap()
                .metadata
                .has_user_specified_description
        );
    }

    // -- paths / effort / shell / boolean frontmatter -----------------------

    #[test]
    fn frontmatter_paths_are_normalized_like_the_legacy_parser() {
        // Brace groups expand; the comma inside them does not split.
        assert_eq!(
            split_path_in_frontmatter("src/*.{ts,tsx}, docs").as_slice(),
            ["src/*.ts", "src/*.tsx", "docs"]
        );
        assert_eq!(split_path_in_frontmatter("{a,b}/{c,d}").len(), 4);
        // An empty brace group is not a group at all (legacy regex needs [^}]+).
        assert_eq!(split_path_in_frontmatter("a{}b").as_slice(), ["a{}b"]);
        // Trailing /** is dropped; an all-** list means "no paths".
        assert_eq!(
            parse_skill_paths(Some(&"src/**, docs".to_owned())).unwrap(),
            ["src", "docs"]
        );
        assert_eq!(parse_skill_paths(Some(&"**".to_owned())), None);
        assert_eq!(parse_skill_paths(Some(&"** , /**".to_owned())), None);
        assert_eq!(parse_skill_paths(None), None);
    }

    #[test]
    fn effort_shell_and_booleans_follow_the_legacy_parsers() {
        assert_eq!(
            parse_effort_value("HIGH"),
            Some(SkillEffort::Level(EffortLevel::High))
        );
        // `from_name` is the shared seam the Agent tool's `effort:` input reads
        // without pre-lowercasing; legacy's `parseEffortValue` lowercases too.
        assert_eq!(EffortLevel::from_name("HIGH"), Some(EffortLevel::High));
        assert_eq!(EffortLevel::from_name(" Max "), Some(EffortLevel::Max));
        assert_eq!(EffortLevel::from_name(" XHIGH "), Some(EffortLevel::Xhigh));
        assert_eq!(
            parse_effort_value(" XHIGH "),
            Some(SkillEffort::Level(EffortLevel::Xhigh))
        );
        assert_eq!(
            get_initial_effort_setting(Some("xhigh"), false),
            Some(EffortLevel::Xhigh)
        );
        assert_eq!(EffortLevel::from_name("none"), Some(EffortLevel::None));
        assert_eq!(EffortLevel::from_name("turbo"), None);
        assert_eq!(EffortLevel::from_name(""), None);
        assert_eq!(parse_effort_value(" 3 "), Some(SkillEffort::Numeric(3)));
        // parseInt semantics: the leading digits win.
        assert_eq!(parse_effort_value("12abc"), Some(SkillEffort::Numeric(12)));
        assert_eq!(parse_effort_value("bogus"), None);
        assert_eq!(parse_effort_value(""), None);
        assert_eq!(
            parse_shell_frontmatter("PowerShell"),
            Some(HookShell::PowerShell)
        );
        assert_eq!(parse_shell_frontmatter("bash"), Some(HookShell::Bash));
        assert_eq!(parse_shell_frontmatter("zsh"), None);
        assert_eq!(parse_shell_frontmatter(""), None);
        // Only the literal "true" is true (parseBooleanFrontmatter).
        assert!(parse_boolean_frontmatter("true"));
        assert!(!parse_boolean_frontmatter("yes"));
        assert!(!parse_boolean_frontmatter("1"));
        assert!(!parse_boolean_frontmatter("false"));
    }

    #[test]
    fn effort_persistence_keeps_named_max_and_filters_numeric() {
        assert_eq!(
            to_persistable_effort(Some(SkillEffort::Level(EffortLevel::Max)), false),
            Some(EffortLevel::Max)
        );
        assert_eq!(
            to_persistable_effort(Some(SkillEffort::Level(EffortLevel::Max)), true),
            Some(EffortLevel::Max)
        );
        assert_eq!(
            to_persistable_effort(Some(SkillEffort::Numeric(42)), true),
            None
        );
        assert_eq!(
            to_persistable_effort(Some(SkillEffort::Level(EffortLevel::High)), false),
            Some(EffortLevel::High)
        );
        assert_eq!(to_persistable_effort(None, true), None);
        assert_eq!(
            get_initial_effort_setting(Some("max"), false),
            Some(EffortLevel::Max)
        );
        assert_eq!(
            get_initial_effort_setting(Some("max"), true),
            Some(EffortLevel::Max)
        );
        assert_eq!(
            get_initial_effort_setting(Some("MEDIUM"), false),
            Some(EffortLevel::Medium)
        );
        assert_eq!(get_initial_effort_setting(Some("12"), true), None);
        assert_eq!(get_initial_effort_setting(None, false), None);
    }

    #[test]
    fn picker_persistence_keeps_only_explicit_or_changed_effort() {
        assert_eq!(
            resolve_picker_effort_persistence(
                Some(EffortLevel::Medium),
                EffortLevel::Medium,
                None,
                false
            ),
            None
        );
        assert_eq!(
            resolve_picker_effort_persistence(
                Some(EffortLevel::Medium),
                EffortLevel::Medium,
                Some(EffortLevel::Medium),
                false
            ),
            Some(EffortLevel::Medium)
        );
        assert_eq!(
            resolve_picker_effort_persistence(
                Some(EffortLevel::Medium),
                EffortLevel::Medium,
                None,
                true
            ),
            Some(EffortLevel::Medium)
        );
        assert_eq!(
            resolve_picker_effort_persistence(
                Some(EffortLevel::High),
                EffortLevel::Medium,
                None,
                false
            ),
            Some(EffortLevel::High)
        );
        assert_eq!(
            resolve_picker_effort_persistence(None, EffortLevel::Medium, None, false),
            None
        );
        assert_eq!(
            resolve_picker_effort_persistence(None, EffortLevel::Medium, None, true),
            None
        );
    }

    #[test]
    fn effort_env_and_no_thinking_follow_the_provider_exports() {
        assert!(is_openai_compat_provider(Some("openai")));
        assert!(!is_openai_compat_provider(Some("OpenAI")));
        assert!(!is_openai_compat_provider(Some("gemini")));
        assert!(!is_openai_compat_provider(None));
        assert!(is_gemini_compat_provider(Some("gemini")));
        assert!(model_supports_no_thinking(true, Some("openai")));
        assert!(model_supports_no_thinking(true, Some("gemini")));
        assert!(!model_supports_no_thinking(false, Some("openai")));
        assert!(!model_supports_no_thinking(true, Some("anthropic")));
        assert_eq!(effort_env_override(None), EffortEnvOverride::Unset);
        assert_eq!(
            effort_env_override(Some("unset")),
            EffortEnvOverride::Disabled
        );
        assert_eq!(
            effort_env_override(Some("AUTO")),
            EffortEnvOverride::Disabled
        );
        assert_eq!(
            effort_env_override(Some(" HIGH ")),
            EffortEnvOverride::Value(SkillEffort::Level(EffortLevel::High))
        );
        assert_eq!(
            effort_env_override(Some(" 3 ")),
            EffortEnvOverride::Value(SkillEffort::Numeric(3))
        );
        assert_eq!(effort_env_override(Some("bogus")), EffortEnvOverride::Unset);
        assert_eq!(effort_env_override(Some("")), EffortEnvOverride::Unset);
    }

    #[test]
    fn frontmatter_carries_effort_shell_context_and_agent() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("SKILL.md");
        fs::write(
            &path,
            "---\nname: forky\neffort: high\nshell: powershell\ncontext: fork\nagent: Explore\nuser-invocable: nope\n---\nbody\n",
        )
        .unwrap();
        let document = load_document(&path).unwrap();
        assert_eq!(
            document.metadata.effort,
            Some(SkillEffort::Level(EffortLevel::High))
        );
        assert_eq!(document.metadata.shell, Some(HookShell::PowerShell));
        assert_eq!(document.metadata.execution_context.as_deref(), Some("fork"));
        assert_eq!(document.metadata.agent.as_deref(), Some("Explore"));
        // `user-invocable: nope` is false, exactly like parseBooleanFrontmatter:
        // anything that is not the literal "true" is false.
        assert!(!document.metadata.user_invocable);
        // A non-fork context is not an execution context, and absent fields
        // stay absent rather than inventing a value.
        fs::write(&path, "---\nname: plain\ncontext: inline\n---\nb\n").unwrap();
        let plain = load_document(&path).unwrap();
        assert_eq!(plain.metadata.execution_context, None);
        assert_eq!(plain.metadata.shell, None);
        assert_eq!(plain.metadata.effort, None);
        assert_eq!(plain.metadata.agent, None);
    }

    // -- wave-3: skill `hooks:` frontmatter --------------------------------

    #[test]
    fn skill_hooks_frontmatter_parses_nested_yaml_and_loads() {
        let root = tempfile::tempdir().unwrap();
        // Same reason as above: `hooked/SKILL.md` is the only layout legacy reads
        // from a `/skills/` root, and it supplies the identity.
        let dir = root.path().join("hooked");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        fs::write(
            &path,
            "---\nname: hooked\ndescription: d\nhooks:\n  SessionStart:\n    - matcher: startup\n      hooks:\n        - type: command\n          command: echo ready\n          timeout: 5\n          once: true\n  PreToolUse:\n    - hooks:\n        - type: command\n          command: echo pre\n          statusMessage: Checking\n---\nbody\n",
        )
        .unwrap();
        let document = load_document(&path).unwrap();
        assert_eq!(document.metadata.name, "hooked");
        assert_eq!(document.metadata.description, "d");
        let hooks = document.metadata.hooks.as_ref().unwrap();
        assert_eq!(hooks["SessionStart"][0]["matcher"], "startup");
        assert_eq!(
            hooks["SessionStart"][0]["hooks"][0]["command"],
            "echo ready"
        );
        assert_eq!(hooks["SessionStart"][0]["hooks"][0]["timeout"], 5);
        assert_eq!(hooks["SessionStart"][0]["hooks"][0]["once"], true);
        // The document is a real hook configuration, loadable by hooks.rs.
        let loaded = document.metadata.hooks_settings().unwrap().unwrap();
        let session_start = loaded.commands_for(crate::hooks::HookEvent::SessionStart);
        assert_eq!(session_start.len(), 1);
        assert!(session_start[0].command_text().contains("echo ready"));
        assert_eq!(session_start[0].timeout, std::time::Duration::from_secs(5));
        assert!(session_start[0].once);
        let pre_tool = loaded.commands_for(crate::hooks::HookEvent::PreToolUse);
        assert_eq!(pre_tool.len(), 1);
        assert!(pre_tool[0].command_text().contains("echo pre"));
        assert_eq!(pre_tool[0].status_message.as_deref(), Some("Checking"));
        // The activation site receives both the hooks document and the root.
        let invocation = document.invoke("").unwrap();
        assert!(invocation.hooks.is_some());
        // The root is the loaded document's parent (canonicalized on Windows).
        assert_eq!(invocation.skill_root.as_deref(), document.path.parent());
        assert!(document.invoke("args").unwrap().skill_root.is_some());
    }

    #[test]
    fn invalid_hooks_frontmatter_never_fails_the_skill_load() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("SKILL.md");
        // A syntactically fine YAML block with the wrong shape: `load_document`
        // keeps it (legacy parses frontmatter first), and `hooks_settings`
        // reports it so the activation site can log-and-ignore.
        fs::write(
            &path,
            "---\nname: broken\ndescription: d\nhooks:\n  SessionStart: not-a-list\n---\nbody\n",
        )
        .unwrap();
        let document = load_document(&path).unwrap();
        assert!(document.metadata.hooks.is_some());
        assert!(document.metadata.hooks_settings().is_err());
        // Tab-indented YAML is unparsable; the block degrades to no hooks.
        fs::write(
            &path,
            "---\nname: tabbed\ndescription: d\nhooks:\n\tSessionStart: []\n---\nbody\n",
        )
        .unwrap();
        let tabbed = load_document(&path).unwrap();
        assert_eq!(tabbed.metadata.hooks, None);
        assert!(tabbed.metadata.hooks_settings().unwrap().is_none());
        // A skill without hooks reports none.
        fs::write(&path, "---\nname: plain\ndescription: d\n---\nbody\n").unwrap();
        let plain = load_document(&path).unwrap();
        assert_eq!(plain.metadata.hooks, None);
    }

    #[test]
    fn model_facing_bundled_descriptions_use_the_codeness_identity() {
        let update = bundled_definitions()
            .into_iter()
            .find(|definition| definition.skill.name == "update-config")
            .unwrap();
        // This description is rendered into every skill listing, so a
        // `Claude Code` identity there reaches the model on the first request.
        assert!(
            update.skill.description.contains("CodeNess"),
            "{}",
            update.skill.description
        );
        assert!(!update.skill.description.contains("Claude Code"));
        assert!(!update.skill.description.contains("not Claude"));
        assert!(
            UPDATE_CONFIG_PROMPT.starts_with(
                "# Update Config Skill\n\nModify CodeNess configuration by updating settings.json files."
            )
        );
        assert!(HOOKS_DOCS.contains("CodeNess's lifecycle"));
        let debug = render_debug("");
        assert!(debug.contains("current CodeNess session"), "{debug}");
        assert!(debug.contains("codeness --debug"), "{debug}");
        assert!(!debug.contains("Claude Code"), "{debug}");
    }

    // -- wave-3: the bundled set -------------------------------------------

    #[test]
    fn bundled_set_matches_the_legacy_registration_list() {
        let definitions = bundled_definitions();
        let names: Vec<&str> = definitions
            .iter()
            .map(|definition| definition.skill.name)
            .collect();
        assert_eq!(
            names,
            [
                "update-config",
                "keybindings-help",
                "verify",
                "debug",
                "lorem-ipsum",
                "skillify",
                "remember",
                "simplify",
                "batch",
                "stuck",
                "loop",
                "schedule",
                "claude-api",
                "claude-in-chrome",
            ]
        );
        // The first ten mirror `initBundledSkills` (index.ts:25-34), in order.
        let unconditional = &definitions[..10];
        assert!(
            unconditional
                .iter()
                .all(|definition| !matches!(definition.gate, BundledGate::Feature(_)))
        );
        // Five of them gate themselves on USER_TYPE inside their register
        // function: verify, lorem-ipsum, skillify, remember, stuck.
        let ant_gated: Vec<&str> = unconditional
            .iter()
            .filter(|definition| definition.gate == BundledGate::Ant)
            .map(|definition| definition.skill.name)
            .collect();
        assert_eq!(
            ant_gated,
            ["verify", "lorem-ipsum", "skillify", "remember", "stuck"]
        );
        // The gated registrations (index.ts:35-78) keep their feature names.
        for definition in &definitions[10..] {
            match definition.gate {
                BundledGate::Feature(_) => assert!(!definition.gate.is_open()),
                BundledGate::Runtime(_) => {
                    if definition.gate.is_open() {
                        // Only the ant-only TTY branch of
                        // `shouldAutoEnableClaudeInChrome` can open here.
                        assert_eq!(definition.skill.name, "claude-in-chrome");
                        assert!(is_ant_user());
                    }
                }
                other => panic!("unexpected gate {other:?} for {}", definition.skill.name),
            }
        }
        // The build-feature lookup is closed in this build (no bun bundle).
        assert!(!build_feature_enabled("AGENT_TRIGGERS"));
        assert!(!build_feature_enabled("BUILDING_CLAUDE_APPS"));
        // The three empty stubs (dream.ts / hunter.ts / runSkillGenerator.ts
        // are one-line no-ops) contribute no definition.
        assert!(!names.contains(&"dream"));
        assert!(!names.contains(&"hunter"));
        assert!(!names.contains(&"run-skill-generator"));
    }

    #[test]
    fn bundled_metadata_exposes_when_to_use_flags_and_aliases() {
        // Registers a fixture into the process-wide registry; see
        // `bundled_registry_guard`.
        let _guard = bundled_registry_guard();
        let definitions = bundled_definitions();
        let find = |name: &str| {
            definitions
                .iter()
                .find(|definition| definition.skill.name == name)
                .unwrap()
                .skill
        };
        let remember = find("remember");
        assert!(
            remember
                .when_to_use
                .unwrap()
                .starts_with("Use when the user wants to review")
        );
        assert_eq!(remember.is_enabled_now(), auto_memory_enabled());
        assert!(!remember.disable_model_invocation);
        let batch = find("batch");
        assert!(batch.disable_model_invocation);
        assert_eq!(batch.argument_hint, Some("<instruction>"));
        assert!(
            batch
                .when_to_use
                .unwrap()
                .starts_with("Use when the user wants to make a sweeping")
        );
        let document = batch.document();
        assert_eq!(
            document.metadata.when_to_use,
            batch.when_to_use.map(str::to_owned)
        );
        assert!(document.metadata.disable_model_invocation);
        assert!(document.metadata.aliases.is_empty());
        // `debug` and `skillify` are hidden from model invocation too.
        assert!(find("debug").disable_model_invocation);
        assert!(find("skillify").disable_model_invocation);
        assert!(find("claude-api").description.contains("TRIGGER when:"));
        // `keybindings-help` is user-invocable=false and its GrowthBook gate
        // defaults to false in this build.
        let keybindings = find("keybindings-help");
        assert!(!keybindings.user_invocable);
        assert!(!keybindings.is_enabled_now());
        // `loop` / `schedule` keep their when_to_use hints for the day their
        // gates open.
        assert!(find("loop").when_to_use.is_some());
        assert!(find("schedule").when_to_use.is_some());
        // A registered alias resolves through `bundled_skill`.
        register_bundled_skill(BundledSkill {
            name: "aliased-skill",
            description: "alias fixture",
            argument_hint: None,
            allowed_tools: &[],
            user_invocable: true,
            disable_model_invocation: false,
            when_to_use: Some("when the fixture runs"),
            aliases: &["alias-one", "alias-two"],
            is_enabled: None,
            files: &[],
            render: |_| "alias prompt".to_owned(),
        });
        assert!(bundled_skill("alias-one").is_some());
        assert!(bundled_skill("alias-two").is_some());
        assert!(bundled_skill("aliased-skill").is_some());
        assert!(bundled_skill("alias-three").is_none());
    }

    #[test]
    fn bundled_prompts_cover_the_ported_set() {
        assert_eq!(render_remember(""), REMEMBER_PROMPT);
        assert_eq!(
            render_remember("ctx"),
            format!("{REMEMBER_PROMPT}\n## Additional context from user\n\nctx")
        );
        let usage = render_loop("");
        assert!(usage.starts_with("Usage: /loop [interval] <prompt>\n"));
        assert!(usage.contains("defaults to 10m"));
        let scheduled = render_loop("5m /babysit-prs");
        assert!(scheduled.starts_with("# /loop — schedule a recurring prompt"));
        assert!(scheduled.contains("schedule it with CronCreate."));
        assert!(scheduled.contains("auto-expire after 7 days"));
        assert!(scheduled.ends_with("## Input\n\n5m /babysit-prs"));
        assert_eq!(
            render_update_config("[hooks-only]"),
            format!("{HOOKS_DOCS}\n\n{HOOK_VERIFICATION_FLOW}")
        );
        assert!(render_update_config("[hooks-only] add a hook").ends_with("## Task\n\nadd a hook"));
        assert!(render_update_config("set DEBUG").contains("## Full Settings JSON Schema"));
        assert!(render_update_config("set DEBUG").ends_with("## User Request\n\nset DEBUG"));
        let skillify = render_skillify("a process");
        assert!(!skillify.contains("{{sessionMemory}}"));
        assert!(skillify.contains("No session memory available."));
        assert!(
            skillify.starts_with("# Skillify The user described this process as: \"a process\"")
        );
        assert!(render_claude_in_chrome("").starts_with(BASE_CHROME_PROMPT));
        assert!(
            render_claude_in_chrome("go to example.com").ends_with("## Task\n\ngo to example.com")
        );
        assert!(render_claude_api("").starts_with("# Claude API"));
        assert!(render_keybindings("").contains("## Keystroke Syntax"));
        assert!(render_schedule("").contains("authenticate with a claude.ai account"));
        // The batch prompt runs against the real repo, and its git probe is
        // exercised directly for the not-a-repo branch.
        let batch = render_batch("migrate from react to vue");
        assert!(batch.starts_with("# Batch: Parallel Work Orchestration"));
        assert!(batch.contains("## User Instruction\n\nmigrate from react to vue"));
        assert!(batch.contains("Call the `EnterPlanMode` tool"));
        assert!(batch.contains("use the `AskUserQuestion` tool"));
        assert!(batch.contains("`PR: none — <reason>`"));
        assert!(render_batch("").starts_with("Provide an instruction"));
        // `tempfile::tempdir()` resolves under `%TEMP%`, which on a host whose
        // temp root is inside the checkout (or whose ancestors hold a `.git`)
        // makes `is_git_repository` walk into a real repository and invert this
        // assertion. `test_support::tempdir()` is guaranteed outside every repo.
        assert!(!is_git_repository(crate::test_support::tempdir().path()));
        assert!(is_git_repository(Path::new(env!("CARGO_MANIFEST_DIR"))));
    }

    // -- discovery roots (single source of truth) ---------------------------

    /// Lay down `skill-name/SKILL.md` — the only layout legacy's `/skills/`
    /// loader accepts (`loadSkillsDir.ts:424-431`) — with the identity taken
    /// from the directory, not the frontmatter. `marker` goes into both the
    /// description and the body so a caller can tell which root a discovered
    /// skill actually came from.
    pub(crate) fn write_fixture_skill(root: &Path, name: &str, marker: &str) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\ndescription: {marker}\n---\nMarker: {marker}\n"),
        )
        .unwrap();
    }

    fn root_ctx<'a>(
        project: &'a Path,
        codeness: &'a Path,
        config: &'a Path,
        home: &'a Path,
        managed: &'a Path,
    ) -> SkillRootContext<'a> {
        SkillRootContext {
            project: Some(project),
            codeness_home: Some(codeness),
            config_home: Some(config),
            home: Some(home),
            managed_dir: Some(managed),
            policy_disabled: false,
            git_root: None,
            walk_ancestors: false,
        }
    }

    #[test]
    fn skill_roots_are_managed_then_user_then_project() {
        // A project with no ancestors walked and no config home colliding with
        // it, so the list is exactly legacy's source order:
        // `[managed, user, ...project, ...additional]` (loadSkillsDir.ts:717-723).
        let project = tempfile::tempdir().unwrap();
        let codeness = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let ctx = root_ctx(
            project.path(),
            codeness.path(),
            config.path(),
            home.path(),
            managed.path(),
        );
        assert_eq!(
            skill_roots_for(&ctx),
            vec![
                managed.path().join(".claude").join("skills"),
                codeness.path().join("skills"),
                config.path().join("skills"),
                home.path().join(".claude").join("skills"),
                project.path().join(".codeness").join("skills"),
                project.path().join(".claude").join("skills"),
            ]
        );
    }

    #[test]
    fn no_project_root_uses_the_doge_generation() {
        // `getSkillsPath('projectSettings')` returns the literal
        // `.doge/skills` (`loadSkillsDir.ts:88`) but no loader reads it — only
        // the `/skills` menu label and the file watcher. It must not become a
        // discovery root, at project level or anywhere in the walk.
        let project = tempfile::tempdir().unwrap();
        let nested = project.path().join("packages").join("app");
        fs::create_dir_all(nested.join(".doge/skills/ghost")).unwrap();
        fs::write(
            nested.join(".doge/skills/ghost/SKILL.md"),
            "---\ndescription: ghost\n---\nGhost\n",
        )
        .unwrap();
        let codeness = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let mut ctx = root_ctx(
            &nested,
            codeness.path(),
            config.path(),
            home.path(),
            managed.path(),
        );
        ctx.walk_ancestors = true;
        ctx.git_root = Some(project.path());
        for root in skill_roots_for(&ctx) {
            assert!(
                !root.to_string_lossy().contains(".doge"),
                "project walk leaked a `.doge` root: {}",
                root.display()
            );
        }
        // And the ghost really is invisible: `discover` sees nothing from it.
        assert!(discover(&skill_roots_for(&ctx)).is_empty());
    }

    // -- skill change detection (`skillChangeDetector.ts`) ------------------

    #[test]
    fn the_watched_paths_cover_user_project_and_add_dir_roots() {
        // `getWatchablePaths` (`skillChangeDetector.ts:171-235`) watches the
        // user `skills`/`commands`, the project `skills`/`commands` and each
        // `<add-dir>/.claude/skills`. This port adds its own loader generations
        // (`~/.codeness`, `.codeness`) and the session `skills` shape; it must
        // not add project `.doge/`, which no loader reads.
        let project = tempfile::tempdir().unwrap();
        let codeness = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let add_dir = tempfile::tempdir().unwrap();
        let ctx = root_ctx(
            project.path(),
            codeness.path(),
            config.path(),
            home.path(),
            managed.path(),
        );
        let paths = skill_watch_paths_for(&ctx, &[add_dir.path().to_path_buf()]);
        assert_eq!(
            paths,
            vec![
                codeness.path().join("skills"),
                codeness.path().join("commands"),
                config.path().join("skills"),
                config.path().join("commands"),
                home.path().join(".claude").join("skills"),
                home.path().join(".claude").join("commands"),
                project.path().join(".codeness").join("skills"),
                project.path().join(".codeness").join("commands"),
                project.path().join(".claude").join("skills"),
                project.path().join(".claude").join("commands"),
                add_dir.path().join(".claude").join("skills"),
                add_dir.path().join("skills"),
            ]
        );
        assert!(
            paths
                .iter()
                .all(|path| !path.to_string_lossy().contains(".doge")),
            "the watcher must not watch a root no loader reads"
        );
    }

    #[test]
    fn an_aliased_add_dir_does_not_duplicate_the_project_watch_slot() {
        let project = tempfile::tempdir().unwrap();
        let codeness = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let ctx = root_ctx(
            project.path(),
            codeness.path(),
            config.path(),
            home.path(),
            managed.path(),
        );
        let alias = project
            .path()
            .join("..")
            .join(project.path().file_name().unwrap());
        let base = skill_watch_paths_for(&ctx, &[]);
        let aliased = skill_watch_paths_for(&ctx, &[alias]);
        assert_eq!(
            aliased.len(),
            base.len() + 1,
            "only <project>/skills is new: {aliased:?}"
        );
    }

    /// `ignoreInitial: true` is the baseline: the tree at startup is not news.
    /// An add, a same-length rewrite and a removal are.
    #[test]
    fn the_detector_ignores_the_startup_tree_then_reports_add_modify_and_remove() {
        let root = tempfile::tempdir().unwrap();
        write_fixture_skill(root.path(), "alpha", "first");
        let mut detector = SkillChangeDetector::new(vec![root.path().to_path_buf()]);
        assert_eq!(detector.initialize(), 1, "one SKILL.md is watched");
        let start = Instant::now();
        assert!(detector.scan(start).is_empty(), "startup is the baseline");

        // Added.
        write_fixture_skill(root.path(), "beta", "second");
        let added = detector.scan(start + Duration::from_secs(2));
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].kind, SkillChangeKind::Added);
        assert_eq!(added[0].path, root.path().join("beta/SKILL.md"));

        // Modified: same length, different bytes, and an explicit mtime bump so
        // the signature is guaranteed to move (the FS may coalesce same-tick
        // writes).
        let path = root.path().join("alpha/SKILL.md");
        fs::write(&path, "---\ndescription: first\n---\nMarker: first\n").unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1_700_000_000, 0))
            .unwrap();
        let modified = detector.scan(start + Duration::from_secs(4));
        assert_eq!(modified.len(), 1);
        assert_eq!(modified[0].kind, SkillChangeKind::Modified);
        assert_eq!(modified[0].path, path);

        // Removed.
        fs::remove_dir_all(root.path().join("beta")).unwrap();
        let removed = detector.scan(start + Duration::from_secs(6));
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].kind, SkillChangeKind::Removed);
        assert_eq!(removed[0].path, root.path().join("beta/SKILL.md"));
    }

    #[test]
    fn a_reload_waits_out_the_debounce_and_drains_its_batch_once() {
        let root = tempfile::tempdir().unwrap();
        let mut detector = SkillChangeDetector::new(vec![root.path().to_path_buf()]);
        detector.initialize();
        let start = Instant::now();
        write_fixture_skill(root.path(), "alpha", "first");
        detector.scan(start);
        assert_eq!(detector.pending_len(), 1);

        // Inside the 300 ms window nothing is released.
        assert_eq!(
            detector.take_reload(start + Duration::from_millis(299), |_| false),
            None
        );
        let batch = detector
            .take_reload(start + RELOAD_DEBOUNCE, |_| false)
            .expect("the batch must be released at the debounce boundary");
        assert!(!batch.blocked);
        assert_eq!(batch.generation, 1);
        assert_eq!(batch.changes.len(), 1);
        assert_eq!(batch.changes[0].kind, SkillChangeKind::Added);
        assert_eq!(
            batch.hook_source.as_deref(),
            Some(root.path().join("alpha/SKILL.md").as_path()),
            "the hook gets paths[0]"
        );
        // Drained: the same batch is not delivered twice.
        assert_eq!(
            detector.take_reload(start + Duration::from_secs(10), |_| false),
            None
        );
    }

    #[test]
    fn rapid_changes_are_coalesced_into_one_batch() {
        let root = tempfile::tempdir().unwrap();
        let mut detector = SkillChangeDetector::new(vec![root.path().to_path_buf()]);
        detector.initialize();
        let start = Instant::now();
        write_fixture_skill(root.path(), "alpha", "first");
        write_fixture_skill(root.path(), "beta", "second");
        detector.scan(start);
        // A second scan inside the window sees another edit and must not open a
        // second batch or reset the window to a later start.
        write_fixture_skill(root.path(), "gamma", "third");
        detector.scan(start + Duration::from_millis(100));
        let batch = detector
            .take_reload(start + RELOAD_DEBOUNCE, |_| false)
            .unwrap();
        assert_eq!(batch.changes.len(), 3, "{batch:?}");
        assert_eq!(detector.generation(), 1);
    }

    #[test]
    fn a_blocking_config_change_hook_keeps_the_generation_and_skips_subscribers() {
        let root = tempfile::tempdir().unwrap();
        let mut detector = SkillChangeDetector::new(vec![root.path().to_path_buf()]);
        detector.initialize();
        let receiver = detector.subscribe();
        let start = Instant::now();
        write_fixture_skill(root.path(), "alpha", "first");
        detector.scan(start);

        let blocked = detector
            .take_reload(start + RELOAD_DEBOUNCE, |paths| {
                assert_eq!(paths.len(), 1);
                true
            })
            .unwrap();
        assert!(blocked.blocked);
        assert_eq!(blocked.generation, 0, "a veto is not a reload");
        assert!(receiver.try_recv().is_err(), "subscribers hear nothing");

        // The next batch is free to reload, and the generation moves.
        write_fixture_skill(root.path(), "beta", "second");
        let next = start + Duration::from_secs(2);
        detector.scan(next);
        let applied = detector
            .take_reload(next + RELOAD_DEBOUNCE, |_| false)
            .unwrap();
        assert!(!applied.blocked);
        assert_eq!(applied.generation, 1);
        assert_eq!(receiver.try_recv().unwrap().generation, 1);
    }

    #[test]
    fn poll_once_is_throttled_to_the_polling_interval() {
        let root = tempfile::tempdir().unwrap();
        let mut detector = SkillChangeDetector::new(vec![root.path().to_path_buf()]);
        detector.initialize();
        let start = Instant::now();
        write_fixture_skill(root.path(), "alpha", "first");
        assert!(detector.poll_once(start), "the first scan sees the add");
        assert!(
            !detector.poll_once(start + Duration::from_millis(1999)),
            "the scan is throttled to the polling interval"
        );
        // A change inside the throttle window is picked up by the next allowed
        // scan, not lost.
        write_fixture_skill(root.path(), "beta", "second");
        assert!(!detector.poll_once(start + Duration::from_millis(1999)));
        assert!(detector.poll_once(start + SKILL_POLLING_INTERVAL));
    }

    #[test]
    fn dispose_stops_scanning_and_disconnects_subscribers() {
        let root = tempfile::tempdir().unwrap();
        let mut detector = SkillChangeDetector::new(vec![root.path().to_path_buf()]);
        detector.initialize();
        let receiver = detector.subscribe();
        detector.dispose();
        assert!(detector.is_disposed());
        write_fixture_skill(root.path(), "alpha", "first");
        assert!(detector.scan(Instant::now()).is_empty());
        assert!(!detector.poll_once(Instant::now() + SKILL_POLLING_INTERVAL));
        assert!(receiver.try_recv().is_err());
        // `initialize` after `dispose` is a no-op, legacy's `disposed` guard.
        // `dispose` does not clear legacy's `initialized` latch (`:146-164`),
        // and neither does this port.
        assert_eq!(detector.initialize(), 0);
        assert!(detector.is_initialized());
    }

    #[test]
    fn reset_for_testing_rearms_the_baseline_and_applies_timings() {
        let root = tempfile::tempdir().unwrap();
        let mut detector = SkillChangeDetector::new(vec![root.path().to_path_buf()]);
        detector.initialize();
        let start = Instant::now();
        write_fixture_skill(root.path(), "alpha", "first");
        detector.scan(start);
        assert_eq!(detector.pending_len(), 1);

        let timings = SkillWatchTimings {
            poll_interval: Duration::from_millis(10),
            reload_debounce: Duration::from_millis(20),
        };
        detector.reset_for_testing(Some(timings));
        assert!(!detector.is_initialized());
        assert_eq!(detector.pending_len(), 0);
        assert_eq!(
            detector.initialize(),
            1,
            "the existing skill is the baseline"
        );
        // The overridden debounce is in force: 20 ms releases the batch.
        write_fixture_skill(root.path(), "beta", "second");
        detector.scan(start + Duration::from_secs(1));
        assert!(
            detector
                .take_reload(start + Duration::from_millis(1020), |_| false)
                .is_some()
        );
    }

    #[test]
    fn a_new_root_is_absorbed_without_a_spurious_reload() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        write_fixture_skill(second.path(), "later", "second");
        let mut detector = SkillChangeDetector::new(vec![first.path().to_path_buf()]);
        detector.initialize();
        detector.add_root(second.path().to_path_buf());
        assert_eq!(
            detector.scan(Instant::now()).len(),
            0,
            "a new root is not an edit"
        );
    }

    #[test]
    fn an_aliased_root_is_watched_once() {
        let root = tempfile::tempdir().unwrap();
        write_fixture_skill(root.path(), "alpha", "first");
        let alias = root
            .path()
            .join("..")
            .join(root.path().file_name().unwrap());
        let mut detector = SkillChangeDetector::new(vec![root.path().to_path_buf(), alias.clone()]);
        assert_eq!(detector.roots().len(), 1, "{:?}", detector.roots());
        assert_eq!(detector.initialize(), 1, "one SKILL.md, watched once");
        let start = Instant::now();
        assert!(detector.scan(start).is_empty(), "startup is the baseline");
        write_fixture_skill(root.path(), "beta", "second");
        let changes = detector.scan(start + Duration::from_secs(2));
        assert_eq!(changes.len(), 1, "{changes:?}");
        detector.add_root(alias);
        assert_eq!(detector.roots().len(), 1);
    }

    #[test]
    fn the_project_walk_is_bounded_by_git_root_and_home() {
        // `getProjectDirsUpToHome` returns "most specific (cwd) to least
        // specific" (markdownConfigLoader.ts:232), probes **every** level from
        // cwd up, stops *after* the git root (:269-275) and *before* home
        // (:244-251).
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("work").join("repo");
        let pkg = repo.join("crates").join("app");
        fs::create_dir_all(&pkg).unwrap();
        let crates = repo.join("crates");
        let codeness = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let mut ctx = root_ctx(
            &pkg,
            codeness.path(),
            config.path(),
            home.path(),
            managed.path(),
        );
        ctx.walk_ancestors = true;
        ctx.git_root = Some(&repo);
        let directories = project_skill_dirs(&ctx);
        assert_eq!(directories, vec![pkg.clone(), crates.clone(), repo.clone()]);
        // Nothing above the repo root leaks in — that is what keeps a parent
        // directory's skills out of the repository.
        assert!(!directories.contains(&home.path().join("work")));

        // Without a git root the walk keeps climbing, and still stops before
        // home — home's own `.claude/skills` is the *user* root, not a project one.
        ctx.git_root = None;
        let climbed = project_skill_dirs(&ctx);
        assert_eq!(
            climbed,
            vec![
                pkg.clone(),
                crates.clone(),
                repo.clone(),
                home.path().join("work").to_path_buf(),
            ]
        );
        assert!(!climbed.contains(&home.path().to_path_buf()));
    }

    #[test]
    fn an_older_generation_never_supersedes_the_resolved_config_home() {
        // `getClaudeConfigHomeDir()` is `CLAUDE_CONFIG_DIR ?? ~/.doge`
        // (envUtils.ts:10), so pointing it elsewhere must move the user root,
        // not add a second one that keeps reading `~/.doge/skills`.
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        let codeness = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".doge/skills/stale")).unwrap();
        fs::write(
            home.path().join(".doge/skills/stale/SKILL.md"),
            "---\ndescription: stale\n---\nStale\n",
        )
        .unwrap();
        let ctx = root_ctx(
            &project,
            codeness.path(),
            config.path(),
            home.path(),
            managed.path(),
        );
        let roots = skill_roots_for(&ctx);
        assert!(
            !roots.contains(&home.path().join(".doge").join("skills")),
            "stale ~/.doge/skills still in the root list: {roots:?}"
        );
        assert!(roots.contains(&config.path().join("skills")));
    }

    #[test]
    fn the_policy_root_is_droppable_by_the_policy_skills_env_switch() {
        // `CLAUDE_CODE_DISABLE_POLICY_SKILLS` replaces the managed load with `[]`
        // (`loadSkillsDir.ts:686-688`).
        let project = tempfile::tempdir().unwrap();
        let codeness = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let mut ctx = root_ctx(
            project.path(),
            codeness.path(),
            config.path(),
            home.path(),
            managed.path(),
        );
        assert!(skill_roots_for(&ctx).contains(&managed.path().join(".claude").join("skills")));
        ctx.policy_disabled = true;
        assert!(!skill_roots_for(&ctx).contains(&managed.path().join(".claude").join("skills")));
    }

    #[test]
    fn duplicate_home_shapes_occupy_one_precedence_slot() {
        // With no `CLAUDE_CONFIG_DIR` the config home is `~/.doge`; with
        // `CLAUDE_CONFIG_DIR=~/.claude` the compatibility rule and the config
        // rule name the same directory. It must appear once, at the higher
        // (config) position, or precedence silently shifts.
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        let codeness = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let collide = home.path().join(".claude");
        let ctx = root_ctx(
            &project,
            codeness.path(),
            &collide,
            home.path(),
            managed.path(),
        );
        let roots = skill_roots_for(&ctx);
        let dupes = roots
            .iter()
            .filter(|root| **root == collide.join("skills"))
            .count();
        assert_eq!(dupes, 1, "{roots:?}");
        assert_eq!(roots, dedupe_in_order(&roots));
        assert_eq!(is_env_truthy(Some("YES")), true);
        assert_eq!(is_env_truthy(Some("0")), false);
        assert_eq!(is_env_truthy(None), false);
    }

    #[test]
    fn an_aliased_root_keeps_its_first_precedence_slot() {
        let project = tempfile::tempdir().unwrap();
        let codeness = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let managed = home
            .path()
            .join("..")
            .join(home.path().file_name().unwrap());
        let ctx = root_ctx(
            project.path(),
            codeness.path(),
            config.path(),
            home.path(),
            &managed,
        );
        let roots = skill_roots_tagged_for(&ctx);
        let compat = home.path().join(".claude").join("skills");
        assert_eq!(roots.len(), 5, "{roots:?}");
        assert_eq!(
            roots[0].provenance.map(|provenance| provenance.source),
            Some(SkillSource::PolicySettings)
        );
        assert_eq!(
            roots
                .iter()
                .filter(|root| same_root(&root.path, &compat))
                .count(),
            1,
            "{roots:?}"
        );
    }

    fn dedupe_in_order(paths: &[PathBuf]) -> Vec<PathBuf> {
        let mut seen: Vec<PathBuf> = Vec::new();
        for path in paths {
            if !seen.contains(path) {
                seen.push(path.clone());
            }
        }
        seen
    }

    #[test]
    fn every_root_the_resolver_names_is_a_root_the_loader_reads() {
        // Structural proof that one list feeds the loader: a skill dropped into
        // each root of an injected context is discovered, and the first root
        // wins a name collision — legacy's `Array.prototype.find` over
        // `[managed, user, ...project]` (`commands.ts:700`). The description
        // carries the root's index, so the winner is identified without
        // comparing paths (which `discover` canonicalizes to `\\?\` form).
        let project = tempfile::tempdir().unwrap();
        let codeness = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let ctx = root_ctx(
            project.path(),
            codeness.path(),
            config.path(),
            home.path(),
            managed.path(),
        );
        let roots = skill_roots_for(&ctx);
        assert_eq!(roots.len(), 6);
        for (index, root) in roots.iter().enumerate() {
            write_fixture_skill(root, "same", &format!("root {index}"));
        }
        let found = discover(&roots);
        assert_eq!(found.len(), 1, "a collision must collapse to one skill");
        assert_eq!(found[0].metadata.description, "root 0");
        // Remove the winner and the next root takes over — precedence is the
        // list order, not alphabetical luck (`found` is a BTreeMap keyed by
        // name, so it cannot have sorted its way to this answer).
        for index in 0..roots.len() - 1 {
            fs::remove_dir_all(roots[index].join("same")).unwrap();
            let after = discover(&roots);
            assert_eq!(after.len(), 1, "root {index} removed");
            assert_eq!(after[0].metadata.description, format!("root {}", index + 1));
        }
    }

    #[test]
    fn the_process_environment_produces_the_project_roots() {
        // `skill_roots` is what all three surfaces actually call. The project
        // half of its output is the part that must be deterministic on any
        // machine, so only the roots under the workspace are asserted here.
        let project = tempfile::tempdir().unwrap();
        let roots = skill_roots(project.path());
        let under_project: Vec<PathBuf> = roots
            .iter()
            .filter(|root| root.starts_with(project.path()))
            .cloned()
            .collect();
        assert_eq!(
            under_project,
            vec![
                project.path().join(".codeness").join("skills"),
                project.path().join(".claude").join("skills"),
            ],
            "exactly the two project generations, `.codeness` first"
        );
        // A `.doge` entry may only ever be the resolved user config home, never
        // a project-level generation.
        for root in &roots {
            if root.to_string_lossy().contains(".doge") {
                assert!(
                    !root.starts_with(project.path()),
                    "project-level `.doge` root {}",
                    root.display()
                );
            }
        }
    }

    // --- provenance: legacy `source` vs `loadedFrom` (two axes) --------------
    //
    // Each test names the legacy line it pins. The pair is what
    // `src/commands.ts:571-589` evaluates, so an arm that no loader can produce
    // is as much a parity gap as a missing field.

    /// `src/skills/loadSkillsDir.ts:467` — `loadSkillsFromSkillsDir` hands
    /// `createSkillCommand` `loadedFrom: 'skills'` together with the `source`
    /// its caller passed at `:695` (`'projectSettings'` for a project root).
    #[test]
    fn provenance_skills_dir_project_root_is_skills_over_project_settings() {
        let root = tempfile::tempdir().unwrap();
        write_fixture_skill(root.path(), "proj", "proj skill");
        let documents = discover_tagged(&[SkillRoot {
            path: root.path().to_path_buf(),
            provenance: Some(SkillProvenance {
                loaded_from: SkillLoadedFrom::Skills,
                source: SkillSource::ProjectSettings,
            }),
        }]);
        assert_eq!(documents.len(), 1);
        let metadata = &documents[0].metadata;
        assert_eq!(metadata.loaded_from, Some(SkillLoadedFrom::Skills));
        assert_eq!(metadata.source, Some(SkillSource::ProjectSettings));
    }

    /// `src/skills/loadSkillsDir.ts:690` — the user root is the *same* loader arm
    /// (`'skills'`) but a different `source` (`'userSettings'`). This is the case
    /// where `loadedFrom` alone cannot answer "which settings layer owns this",
    /// which is why legacy keeps both.
    #[test]
    fn provenance_user_root_shares_the_skills_arm_but_not_the_source() {
        let root = tempfile::tempdir().unwrap();
        write_fixture_skill(root.path(), "usersonly", "user skill");
        let tagged = discover_tagged(&[SkillRoot {
            path: root.path().to_path_buf(),
            provenance: Some(SkillProvenance {
                loaded_from: SkillLoadedFrom::Skills,
                source: SkillSource::UserSettings,
            }),
        }]);
        let untagged = discover(std::slice::from_ref(&root.path().to_path_buf()));
        assert_eq!(
            tagged[0].metadata.loaded_from,
            Some(SkillLoadedFrom::Skills)
        );
        assert_eq!(tagged[0].metadata.source, Some(SkillSource::UserSettings));
        // Same skill, same loader, different owner: distinguishable only because
        // `source` exists as its own field.
        assert_ne!(
            tagged[0].metadata.source,
            Some(SkillSource::ProjectSettings)
        );
        // And the untagged entry point asserts nothing rather than guessing.
        assert_eq!(untagged[0].metadata.loaded_from, None);
        assert_eq!(untagged[0].metadata.source, None);
    }

    /// `src/skills/loadSkillsDir.ts:688` — the managed/policy directory is loaded
    /// by `loadSkillsFromSkillsDir`, so `loadedFrom` is `'skills'` and only
    /// `source` says `'policySettings'`. Note legacy's union lists
    /// `loadedFrom: 'managed'` (`:72`) but **nothing assigns it**; a Rust caller
    /// that set it would not match any `src/` behaviour.
    #[test]
    fn provenance_policy_root_is_skills_over_policy_settings_not_managed() {
        let root = tempfile::tempdir().unwrap();
        write_fixture_skill(root.path(), "policy", "policy skill");
        let documents = discover_tagged(&[SkillRoot {
            path: root.path().to_path_buf(),
            provenance: Some(SkillProvenance {
                loaded_from: SkillLoadedFrom::Skills,
                source: SkillSource::PolicySettings,
            }),
        }]);
        assert_eq!(
            documents[0].metadata.loaded_from,
            Some(SkillLoadedFrom::Skills)
        );
        assert_eq!(
            documents[0].metadata.source,
            Some(SkillSource::PolicySettings)
        );
        assert_ne!(
            documents[0].metadata.loaded_from,
            Some(SkillLoadedFrom::Managed)
        );
    }

    /// `src/utils/plugins/loadPluginCommands.ts:315-316` — a plugin skill sets
    /// **both** axes to `'plugin'`, which is the one place the two coincide by
    /// construction rather than by accident.
    #[test]
    fn provenance_plugin_root_is_plugin_on_both_axes() {
        let root = tempfile::tempdir().unwrap();
        write_fixture_skill(root.path(), "plugged", "plugin skill");
        let documents = discover_tagged(&[SkillRoot {
            path: root.path().to_path_buf(),
            provenance: Some(SkillProvenance {
                loaded_from: SkillLoadedFrom::Plugin,
                source: SkillSource::Plugin,
            }),
        }]);
        assert_eq!(
            documents[0].metadata.loaded_from,
            Some(SkillLoadedFrom::Plugin)
        );
        assert_eq!(documents[0].metadata.source, Some(SkillSource::Plugin));
    }

    /// `src/skills/bundledSkills.ts:88-89` — `source: 'bundled'` and
    /// `loadedFrom: 'bundled'`, set together by `registerBundledSkill`. This is
    /// stamped inside `BundledSkill::document`, so no caller argument is involved.
    #[test]
    fn provenance_bundled_definition_is_bundled_on_both_axes() {
        let document = bundled_skill_document("simplify").unwrap();
        assert_eq!(
            document.metadata.loaded_from,
            Some(SkillLoadedFrom::Bundled)
        );
        assert_eq!(document.metadata.source, Some(SkillSource::Bundled));
    }

    /// The point of the whole field: `src/commands.ts:582-584` admits
    /// `loadedFrom === 'bundled'` and `loadedFrom === 'skills'` while rejecting
    /// everything else absent an explicit description. If a bundled skill and a
    /// filesystem skill ever reported the same provenance, the filter could not
    /// tell the two arms apart.
    #[test]
    fn provenance_bundled_differs_from_filesystem_skill() {
        let root = tempfile::tempdir().unwrap();
        write_fixture_skill(root.path(), "simplify", "collision course");
        let filesystem = discover_tagged(&[SkillRoot {
            path: root.path().to_path_buf(),
            provenance: Some(SkillProvenance {
                loaded_from: SkillLoadedFrom::Skills,
                source: SkillSource::ProjectSettings,
            }),
        }]);
        let bundled = bundled_skill_document("simplify").unwrap();
        // Same invocable name on purpose — the two loaders can disagree about
        // everything except this, and provenance is what separates them.
        assert_eq!(filesystem[0].metadata.name, bundled.metadata.name);
        assert_ne!(
            filesystem[0].metadata.loaded_from,
            bundled.metadata.loaded_from
        );
        assert_ne!(filesystem[0].metadata.source, bundled.metadata.source);
        assert_eq!(
            filesystem[0].metadata.loaded_from,
            Some(SkillLoadedFrom::Skills)
        );
        assert_eq!(bundled.metadata.loaded_from, Some(SkillLoadedFrom::Bundled));
    }

    /// `src/skills/loadSkillsDir.ts:608` — a legacy `/commands/` entry is
    /// `loadedFrom: 'commands_DEPRECATED'`. This module has no such loader (the
    /// arm is produced by `rust/command_registry.rs`), so the invariant this
    /// pins is that no code path *here* can emit it: a false `'skills'` label on
    /// a `/commands/` skill would change which filter arm applies.
    #[test]
    fn provenance_no_path_in_this_module_emits_commands_deprecated() {
        let root = tempfile::tempdir().unwrap();
        // A `SKILL.md` and a bare `<name>.md` side by side: only the directory
        // format is loaded, so nothing here can be a deprecated command.
        write_fixture_skill(root.path(), "dirshape", "from a directory");
        fs::write(
            root.path().join("loose.md"),
            "---\ndescription: d\n---\nb\n",
        )
        .unwrap();
        let documents = discover(std::slice::from_ref(&root.path().to_path_buf()));
        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].metadata.name, "dirshape");
        for document in documents {
            assert_ne!(
                document.metadata.loaded_from,
                Some(SkillLoadedFrom::CommandsDeprecated)
            );
        }
        for skill in bundled_definitions() {
            assert_ne!(
                skill.skill.document().metadata.loaded_from,
                Some(SkillLoadedFrom::CommandsDeprecated)
            );
        }
    }

    /// Adding a field must not change what anything prints or parses. The two
    /// provenance fields are `Option` with `skip_serializing_if`, so a payload
    /// written before they existed still round-trips, and a metadata value with
    /// no provenance serializes exactly as it did before.
    #[test]
    fn provenance_fields_are_absent_from_serialization_and_backwards_compatible() {
        let bare = SkillMetadata {
            name: "legacy-payload".to_owned(),
            description: "unchanged".to_owned(),
            ..SkillMetadata::default()
        };
        let json = serde_json::to_value(&bare).unwrap();
        assert!(json.get("loaded_from").is_none());
        assert!(json.get("source").is_none());
        // An old payload (no provenance keys) deserializes to `None` on both.
        let round: SkillMetadata = serde_json::from_value(json).unwrap();
        assert_eq!(round, bare);
        assert_eq!(round.loaded_from, None);
        assert_eq!(round.source, None);
        // And the spelling of a populated value is legacy's, not Rust's:
        // `commands_DEPRECATED` / `userSettings` (`loadSkillsDir.ts:67-73`,
        // `constants.ts:7-24`).
        let tagged = SkillMetadata {
            loaded_from: Some(SkillLoadedFrom::CommandsDeprecated),
            source: Some(SkillSource::UserSettings),
            ..bare.clone()
        };
        let json = serde_json::to_value(&tagged).unwrap();
        assert_eq!(json["loaded_from"], "commands_DEPRECATED");
        assert_eq!(json["source"], "userSettings");
        assert_eq!(
            serde_json::from_value::<SkillMetadata>(json).unwrap(),
            tagged
        );
    }

    /// The provenance a caller supplies must not disturb anything else about the
    /// load: identical path, description, prompt and every other metadata field.
    #[test]
    fn provenance_does_not_change_the_loaded_document() {
        let root = tempfile::tempdir().unwrap();
        write_fixture_skill(root.path(), "stable", "stay the same");
        let path = root.path().join("stable").join("SKILL.md");
        let plain = load_document(&path).unwrap();
        let stamped = load_document_with_provenance(
            &path,
            Some(SkillProvenance {
                loaded_from: SkillLoadedFrom::Skills,
                source: SkillSource::ProjectSettings,
            }),
        )
        .unwrap();
        assert_eq!(plain.path, stamped.path);
        assert_eq!(plain.prompt, stamped.prompt);
        assert_eq!(plain.metadata.description, stamped.metadata.description);
        assert_eq!(plain.metadata.name, stamped.metadata.name);
        assert_eq!(
            plain.metadata.has_user_specified_description,
            stamped.metadata.has_user_specified_description
        );
        // The only difference is the pair the caller asserted.
        assert_eq!(Some(stamped.metadata.clone()), {
            let mut moved = plain.metadata.clone();
            moved.loaded_from = stamped.metadata.loaded_from;
            moved.source = stamped.metadata.source;
            Some(moved)
        });
    }

    // -- the /skills panel: the provenance fields' production consumer -------
    //
    // `SkillLoadedFrom::listed_in_skills_menu` reproduces the menu's filter
    // (`src/components/skills/SkillsMenu.tsx:235`) row by row, so an arm that
    // disagrees with legacy is visible here rather than at the render call.
    #[test]
    fn panel_filter_admits_exactly_the_menu_arms() {
        for arm in [
            SkillLoadedFrom::Skills,
            SkillLoadedFrom::CommandsDeprecated,
            SkillLoadedFrom::Plugin,
            SkillLoadedFrom::Mcp,
        ] {
            assert!(arm.listed_in_skills_menu(), "{arm:?} must be listed");
        }
        for arm in [SkillLoadedFrom::Bundled, SkillLoadedFrom::Managed] {
            assert!(!arm.listed_in_skills_menu(), "{arm:?} must not be listed");
        }
    }

    /// `src/skills/loadSkillsDir.ts:688`/`:690`/`:695` — the default root walk
    /// hands every root `loadedFrom: 'skills'` (`:467`) and a `source` chosen
    /// by which generation the directory belongs to. The panel reads those
    /// claims back as its group headings.
    #[test]
    fn tagged_roots_carry_the_per_generation_source() {
        let project = tempfile::tempdir().unwrap();
        let codeness = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let ctx = root_ctx(
            project.path(),
            codeness.path(),
            config.path(),
            home.path(),
            managed.path(),
        );
        let roots = skill_roots_tagged_for(&ctx);
        // Same list as `skill_roots_for`, in the same order, plus a claim.
        assert_eq!(
            roots
                .iter()
                .map(|root| root.path.clone())
                .collect::<Vec<_>>(),
            skill_roots_for(&ctx)
        );
        let source_of = |path: &Path| {
            roots
                .iter()
                .find(|root| root.path == path)
                .and_then(|root| root.provenance)
        };
        // Order: managed, codeness-home, config-home, home/.claude, then the
        // project generations.
        assert_eq!(roots[0].path, managed.path().join(".claude").join("skills"));
        assert_eq!(
            source_of(&roots[0].path).map(|value| value.source),
            Some(SkillSource::PolicySettings)
        );
        for path in [
            codeness.path().join("skills"),
            config.path().join("skills"),
            home.path().join(".claude").join("skills"),
        ] {
            assert_eq!(
                source_of(&path).map(|value| value.source),
                Some(SkillSource::UserSettings),
                "user root {path:?}"
            );
        }
        for path in [
            project.path().join(".codeness").join("skills"),
            project.path().join(".claude").join("skills"),
        ] {
            assert_eq!(
                source_of(&path).map(|value| value.source),
                Some(SkillSource::ProjectSettings),
                "project root {path:?}"
            );
        }
        // And the loader arm is the same everywhere: `loadSkillsFromSkillsDir`
        // stamps `'skills'` per skill, not per root.
        for root in &roots {
            assert_eq!(
                root.provenance.map(|value| value.loaded_from),
                Some(SkillLoadedFrom::Skills),
                "root {}",
                root.path.display()
            );
        }
    }

    /// With `CLAUDE_CODE_DISABLE_POLICY_SKILLS`, legacy's managed branch is
    /// skipped (`loadSkillsDir.ts:686`) and nothing claims `policySettings`.
    #[test]
    fn tagged_roots_drop_the_policy_claim_when_policy_is_disabled() {
        let project = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let ctx = SkillRootContext {
            project: Some(project.path()),
            codeness_home: None,
            config_home: None,
            home: None,
            managed_dir: Some(managed.path()),
            policy_disabled: true,
            git_root: None,
            walk_ancestors: false,
        };
        assert!(
            skill_roots_tagged_for(&ctx)
                .iter()
                .all(|root| root.provenance.map(|value| value.source)
                    != Some(SkillSource::PolicySettings)),
            "a disabled policy root must not keep a policySettings claim"
        );
    }

    fn panel_root(path: &Path, provenance: SkillProvenance) -> SkillRoot {
        SkillRoot {
            path: path.to_path_buf(),
            provenance: Some(provenance),
        }
    }

    fn project_provenance() -> SkillProvenance {
        SkillProvenance {
            loaded_from: SkillLoadedFrom::Skills,
            source: SkillSource::ProjectSettings,
        }
    }

    /// The project group renders the frontmatter description, the group
    /// subtitle names the root that produced the row, and the row's token
    /// figure is `estimateSkillFrontmatterTokens` over `(name, description)`.
    #[test]
    fn panel_renders_description_and_root_from_the_tagged_roots() {
        let project = tempfile::tempdir().unwrap();
        let skills = project.path().join("skills");
        write_fixture_skill(&skills, "audit", "Review files");
        let groups = collect_skill_panel_rows_with_roots(
            project.path(),
            &[],
            &[panel_root(&skills, project_provenance())],
        );
        assert_eq!(groups.len(), 1, "{groups:?}");
        let group = &groups[0];
        assert_eq!(group.source, SkillSource::ProjectSettings);
        assert_eq!(group.title, "Project skills");
        assert_eq!(group.subtitle_roots, vec![skills.clone()]);
        assert_eq!(group.skills.len(), 1);
        let row = &group.skills[0];
        assert_eq!(row.name, "audit");
        assert_eq!(row.loaded_from, SkillLoadedFrom::Skills);
        assert_eq!(row.plugin_name, None);
        assert_eq!(row.description_tokens, 5); // "audit Review files" = 18 chars
        let panel = render_skill_panel(&groups);
        assert!(panel.starts_with("Skills (1 skill)\n"), "{panel}");
        assert!(
            panel.contains(&format!("Project skills ({})", skills.display())),
            "{panel}"
        );
        assert!(
            panel.contains("/audit · ~5 description tokens · skills"),
            "{panel}"
        );
    }

    /// `SkillsMenu.tsx:73-87,152-156` — rows bucket by `source` (not by
    /// `loadedFrom`) and render projectSettings first, then userSettings,
    /// then policySettings, then plugin, regardless of the discovery order.
    #[test]
    fn panel_groups_by_source_and_renders_legacy_group_order() {
        let scratch = tempfile::tempdir().unwrap();
        let mut roots = Vec::new();
        let mut expected: Vec<(String, SkillSource)> = Vec::new();
        for (index, source) in [
            SkillSource::Plugin,
            SkillSource::PolicySettings,
            SkillSource::UserSettings,
            SkillSource::ProjectSettings,
        ]
        .into_iter()
        .enumerate()
        {
            let dir = scratch.path().join(format!("root{index}"));
            let loaded_from = if source == SkillSource::Plugin {
                SkillLoadedFrom::Plugin
            } else {
                SkillLoadedFrom::Skills
            };
            write_fixture_skill(&dir, &format!("s{index}"), "d");
            roots.push(panel_root(
                &dir,
                SkillProvenance {
                    loaded_from,
                    source,
                },
            ));
            expected.push((format!("s{index}"), source));
        }
        let groups = collect_skill_panel_rows_with_roots(scratch.path(), &[], &roots);
        assert_eq!(
            groups.iter().map(|group| group.source).collect::<Vec<_>>(),
            vec![
                SkillSource::ProjectSettings,
                SkillSource::UserSettings,
                SkillSource::PolicySettings,
                SkillSource::Plugin,
            ],
            "render order, not bucket-insertion order"
        );
        for (row_name, source) in expected {
            let group = groups
                .iter()
                .find(|group| group.source == source)
                .unwrap_or_else(|| panic!("no group for {source:?}"));
            assert!(
                group.skills.iter().any(|row| row.name == row_name),
                "{row_name} missing from {source:?}: {:?}",
                group.skills.iter().map(|r| &r.name).collect::<Vec<_>>()
            );
        }
    }

    /// The two arms a document can arrive with that the menu filter drops:
    /// bundled (stamped by `BundledSkill::document`) and unprovenanced (what
    /// the plain `discover` path produces). Neither may appear, and a group
    /// left with no rows is dropped entirely rather than rendered empty.
    #[test]
    fn panel_drops_bundled_and_unprovenanced_documents() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().join("mixed");
        write_fixture_skill(&dir, "visible", "kept");
        // An untagged root (what `discover` uses) produces nothing: the panel
        // cannot group a claim no loader asserted.
        let groups = collect_skill_panel_rows_with_roots(
            scratch.path(),
            &[],
            &[SkillRoot {
                path: dir.clone(),
                provenance: None,
            }],
        );
        assert!(
            groups.is_empty(),
            "unprovenanced roots must yield no rows: {groups:?}"
        );

        // Bundled documents are rejected by the filter itself: stamp one into
        // a root's documents and no group appears.
        let bundled = bundled_skill_document("simplify").unwrap();
        let row = panel_row(&bundled, None, scratch.path())
            .expect("the bundled document IS provenanced…");
        assert_eq!(row.loaded_from, SkillLoadedFrom::Bundled);
        let groups = group_panel_rows(vec![row]);
        assert!(
            groups.is_empty(),
            "…but the menu filter drops it: {groups:?}"
        );
        let panel = render_skill_panel(&groups);
        assert!(panel.starts_with("Skills (0 skills)\n"), "{panel}");
        assert!(panel.contains("Create skills"), "{panel}");
    }

    /// A document with no provenance claim asserts nothing, and the panel
    /// refuses to invent one — the same rule [`discover`] documents.
    #[test]
    fn panel_never_guesses_missing_provenance() {
        let root = tempfile::tempdir().unwrap();
        write_fixture_skill(root.path(), "bare", "no claims");
        let document = load_document(&root.path().join("bare").join("SKILL.md")).unwrap();
        assert_eq!(document.metadata.loaded_from, None);
        assert_eq!(document.metadata.source, None);
        assert!(panel_row(&document, None, root.path()).is_none());
    }

    /// `/commands/` markdown is the other arm the menu admits: the same
    /// identity as the catalog uses, `commands_DEPRECATED` on the loader axis,
    /// and legacy's per-skill token estimate runs over the qualified identity.
    #[test]
    fn panel_lists_project_commands_with_the_deprecated_arm() {
        let project = tempfile::tempdir().unwrap();
        let commands = project.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("check.md"), "Check files").unwrap();
        let groups = collect_skill_panel_rows_with_roots(project.path(), &[], &[]);
        let rows: Vec<&SkillPanelRow> = groups.iter().flat_map(|g| &g.skills).collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = rows[0];
        assert_eq!(row.name, "check");
        assert_eq!(row.loaded_from, SkillLoadedFrom::CommandsDeprecated);
        assert_eq!(row.source, SkillSource::ProjectSettings);
        assert_eq!(row.root, commands);
        // A command with no `description:` frontmatter is described by its first
        // body line (`markdownConfigLoader.ts:52-69`, `loadSkillsDir.ts:208-214`),
        // so the estimate runs over "check Check files" = 17 UTF-16 units.
        assert_eq!(row.description_tokens, 4);
    }

    /// `SkillsMenu.tsx:44-45` — in legacy a `commands_DEPRECATED` row is the
    /// only thing that appends the commands path to a group's subtitle. Rust's
    /// subtitle is the set of roots that produced the group's rows, so the two
    /// generations appear side by side and a `commands`-only group names only
    /// the commands root.
    #[test]
    fn panel_subtitle_lists_every_root_that_produced_a_group() {
        let project = tempfile::tempdir().unwrap();
        let skills = project.path().join("skills");
        let commands = project.path().join(".claude").join("commands");
        write_fixture_skill(&skills, "projskill", "d");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("cmdcheck.md"), "Cmd check body").unwrap();
        let groups = collect_skill_panel_rows_with_roots(
            project.path(),
            &[],
            &[panel_root(&skills, project_provenance())],
        );
        let group = &groups[0];
        assert_eq!(group.source, SkillSource::ProjectSettings);
        // The subtitle is collected over the sorted rows, so the commands
        // root (first row alphabetically) is named first.
        assert_eq!(group.subtitle_roots, vec![commands.clone(), skills.clone()]);
        let names: Vec<&str> = group.skills.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, vec!["cmdcheck", "projskill"], "sorted within group");
        // Legacy shows `path, path` when a commands skill is present; Rust
        // names both roots unconditionally, which is the same information.
        let panel = render_skill_panel(&groups);
        assert!(
            panel.contains(&format!(
                "Project skills ({}, {})",
                commands.display(),
                skills.display()
            )),
            "{panel}"
        );
    }

    /// A plugin skill lands in the Plugin group with both axes set to
    /// `'plugin'`, keeps the manifest name beside it (legacy `pluginName`,
    /// `SkillsMenu.tsx:228`), and is addressed by the same qualified identity
    /// the invocation path uses.
    #[test]
    fn panel_enrolls_plugin_skills_on_the_plugin_pair() {
        let scratch = tempfile::tempdir().unwrap();
        let project = scratch.path().join("project");
        let plugin_parent = scratch.path().join("session-plugins");
        let plugin = plugin_parent.join("demo");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(plugin.join("skills").join("review")).unwrap();
        std::fs::write(
            plugin.join(".claude-plugin/plugin.json"),
            r#"{"name":"demo","skills":"./skills/"}"#,
        )
        .unwrap();
        std::fs::write(
            plugin.join("skills").join("review").join("SKILL.md"),
            "---\nname: review\ndescription: Plugin review\n---\nReview it\n",
        )
        .unwrap();

        let groups = collect_skill_panel_rows_with_roots(
            &project,
            std::slice::from_ref(&plugin_parent),
            &[],
        );
        let plugin_group = groups
            .iter()
            .find(|group| group.source == SkillSource::Plugin)
            .expect("plugin group present");
        assert_eq!(plugin_group.title, "Plugin skills");
        assert_eq!(plugin_group.skills.len(), 1);
        let row = &plugin_group.skills[0];
        assert_eq!(row.name, "demo:review", "the invocation identity");
        assert_eq!(row.loaded_from, SkillLoadedFrom::Plugin);
        assert_eq!(row.source, SkillSource::Plugin);
        assert_eq!(row.plugin_name.as_deref(), Some("demo"));
        let panel = render_skill_panel(&groups);
        assert!(
            panel.contains("/demo:review · demo · ~"),
            "plugin label renders: {panel}"
        );
        // The token figure is the legacy identity, not the display label.
        assert_eq!(
            row.description_tokens,
            crate::context_breakdown::estimate_skill_frontmatter_tokens(
                "demo:review",
                "Plugin review",
                ""
            )
        );
    }

    /// Write plugin `<parent>/<name>/` with a manifest and one `skills/<skill>/`
    /// directory per `(skill, frontmatter)` pair, in the layout
    /// [`crate::plugins::discover`] reads.
    fn write_fixture_plugin(parent: &Path, name: &str, skills: &[(&str, &str)]) {
        let root = parent.join(name);
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::write(
            root.join(".claude-plugin/plugin.json"),
            format!(r#"{{"name":"{name}","skills":"./skills/"}}"#),
        )
        .unwrap();
        for (skill, body) in skills {
            let dir = root.join("skills").join(skill);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), body).unwrap();
        }
    }

    fn user_provenance() -> SkillProvenance {
        SkillProvenance {
            loaded_from: SkillLoadedFrom::Skills,
            source: SkillSource::UserSettings,
        }
    }

    /// Split a listing into its bundled prefix and the disk-scanned tail.
    ///
    /// The bundled registry is process-wide, so a sibling test that ran earlier
    /// in the same binary may have left `init_bundled_skills`' set registered.
    /// The three tests below are about *disk* precedence (root order, plugin
    /// dedupe, the plugin-dir argument), so they assert over the tail and let
    /// `bundled_skills_lead_the_listing_in_registration_order` own the prefix.
    /// Splitting is not a weakening: the prefix rule has its own test, and
    /// asserting an exact whole-listing vector here would make these three
    /// depend on which test ran first.
    fn split_bundled(
        entries: &[SkillListingEntry],
    ) -> (Vec<&SkillListingEntry>, Vec<&SkillListingEntry>) {
        let first_disk = entries
            .iter()
            .position(|entry| !entry.bundled)
            .unwrap_or(entries.len());
        (
            entries[..first_disk].iter().collect(),
            entries[first_disk..].iter().collect(),
        )
    }

    /// The per-turn listing's plugin arm, driven the way the orchestrator will
    /// drive it: a session plugin directory handed in beside the project/user
    /// roots.
    ///
    /// Legacy needs no such argument — `getSkillToolCommands(cwd)` →
    /// `getCommands(cwd)` already merges `loadPluginCommands()` — so what is
    /// measured here is that the plugin's skills join the SAME listing as one
    /// entry each, after every root the panel discovers, addressed by the
    /// qualified `<plugin>:<skill>` identity, and filtered by legacy's listing
    /// rule rather than included wholesale.
    #[test]
    fn listing_includes_a_plugin_skill_once_after_the_project_and_user_roots() {
        let scratch = tempfile::tempdir().unwrap();
        let project = scratch.path().join("project");
        let user_root = scratch.path().join("user-skills");
        let project_root = project.join(".codeness").join("skills");
        let plugin_parent = scratch.path().join("session-plugins");
        std::fs::create_dir_all(&project_root).unwrap();
        write_fixture_skill(&user_root, "user-audit", "User audit");
        write_fixture_skill(&project_root, "project-audit", "Project audit");
        write_fixture_plugin(
            &plugin_parent,
            "demo",
            &[
                (
                    "review",
                    "---\nname: review\ndescription: Plugin review\n---\nReview it\n",
                ),
                // No `description` and no `whenToUse`: legacy keeps a plugin
                // command in the listing only when one of the two is truthy
                // (`src/commands.ts:584`), so an invocable skill still stays out.
                ("silent", "---\nname: silent\n---\nSilent\n"),
            ],
        );

        let roots = [
            panel_root(&user_root, user_provenance()),
            panel_root(&project_root, project_provenance()),
        ];
        let entries = skill_tool_commands_with_roots_and_bare(
            &project,
            std::slice::from_ref(&plugin_parent),
            &roots,
            false,
        );

        let (bundled, disk) = split_bundled(&entries);
        // The bundled prefix is whatever a sibling test left registered, which
        // is schedule-dependent; assert only that it is a prefix, then make the
        // precedence claims over the disk tail. Zero bundled entries is a legal
        // state here (the dedicated order test owns that axis).
        assert_eq!(
            bundled.len() + disk.len(),
            entries.len(),
            "the split must partition the listing"
        );
        let names: Vec<&str> = disk.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["user-audit", "project-audit", "demo:review"],
            "user root, project root, then the plugin's qualified identity: {entries:?}"
        );
        // The plugin's own skills are not roots, so its entries are the truthful
        // `bundled: false` ones and its description is carried verbatim.
        let plugin_entry = disk
            .iter()
            .find(|entry| entry.name == "demo:review")
            .expect("the plugin skill is in the disk tail");
        assert!(!plugin_entry.bundled);
        assert_eq!(plugin_entry.description, "Plugin review");
        assert_eq!(plugin_entry.when_to_use, None);
        assert!(
            !names.contains(&"silent") && !names.contains(&"demo:silent"),
            "the description-less plugin skill must be filtered out: {entries:?}"
        );
    }

    /// The two entry points a call site can pick: the plugin-dir-aware one
    /// carries the session plugin's skill, and the historical no-plugin-dirs
    /// walk does not — the gap the per-turn call site is being fixed for, pinned
    /// so a future edit cannot quietly drop the argument again.
    #[test]
    fn the_plugin_dir_entry_point_carries_what_the_empty_one_cannot() {
        let scratch = tempfile::tempdir().unwrap();
        let project = scratch.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let plugin_parent = scratch.path().join("session-plugins");
        write_fixture_plugin(
            &plugin_parent,
            "demo",
            &[(
                "review",
                "---\nname: review\ndescription: Plugin review\n---\nReview it\n",
            )],
        );
        let roots = [panel_root(
            &project.join(".codeness").join("skills"),
            project_provenance(),
        )];

        let with_plugins = skill_tool_commands_with_roots_and_bare(
            &project,
            std::slice::from_ref(&plugin_parent),
            &roots,
            false,
        );
        assert_eq!(
            with_plugins
                .iter()
                .filter(|entry| entry.name == "demo:review")
                .count(),
            1,
            "exactly one entry, no duplicate: {with_plugins:?}"
        );
        let without = skill_tool_commands_with_roots_and_bare(&project, &[], &roots, false);
        assert!(
            without.iter().all(|entry| entry.name != "demo:review"),
            "an empty plugin-dir list cannot see a session plugin: {without:?}"
        );
    }

    /// The same plugin reachable through two directories — the project's own
    /// `.codeness/plugins` and a session `--plugin-dir` — contributes its skill
    /// once. The project copy wins because [`plugin_panel_directories`] lists
    /// the project scopes first, which is the panel's precedence.
    #[test]
    fn listing_dedupes_a_plugin_skill_reachable_through_two_directories() {
        let scratch = tempfile::tempdir().unwrap();
        let project = scratch.path().join("project");
        std::fs::create_dir_all(project.join(".codeness").join("plugins")).unwrap();
        let session_parent = scratch.path().join("session-plugins");
        write_fixture_plugin(
            &project.join(".codeness").join("plugins"),
            "demo",
            &[(
                "review",
                "---\nname: review\ndescription: Project copy review\n---\nProject\n",
            )],
        );
        write_fixture_plugin(
            &session_parent,
            "demo",
            &[(
                "review",
                "---\nname: review\ndescription: Session copy review\n---\nSession\n",
            )],
        );

        let entries = skill_tool_commands_with_roots_and_bare(
            &project,
            std::slice::from_ref(&session_parent),
            &[],
            false,
        );
        let plugin_entries: Vec<&SkillListingEntry> = entries
            .iter()
            .filter(|entry| entry.name == "demo:review")
            .collect();
        assert_eq!(
            plugin_entries.len(),
            1,
            "one identity, one entry: {entries:?}"
        );
        assert_eq!(
            plugin_entries[0].description, "Project copy review",
            "the project scope precedes a session plugin directory"
        );
    }

    /// The listing filter is legacy's four-clause conjunction
    /// (`src/commands.ts:574-587`), and every clause is reachable in this build.
    ///
    /// The clauses, in the source's order:
    ///
    /// * `cmd.type === 'prompt'` and `cmd.source !== 'builtin'` — inert here:
    ///   every document this arm yields is a prompt, and [`SkillSource`] has no
    ///   `builtin` arm at all (a built-in *command* is not a skill). Pinned by
    ///   `panel_excludes_builtin_registry_commands` below, on the panel side.
    /// * `!cmd.disableModelInvocation`.
    /// * `loadedFrom` in `bundled | skills | commands_DEPRECATED` **OR**
    ///   `hasUserSpecifiedDescription` **OR** `whenToUse`, the last two tested
    ///   for JS truthiness — so an *empty* `whenToUse` is the same as absent
    ///   (`SkillListingEntry::when_to_use`'s doc).
    ///
    /// A plugin skill is exactly the case where only the trailing pair can save
    /// it: `loadedFrom: 'plugin'` is not in the keep-list, which is the whole
    /// reason `hasUserSpecifiedDescription` exists as a predicate rather than a
    /// truthy `description` (`loadPluginCommands.ts:304` sets the flag from
    /// `coerceDescriptionToString`, which returns null for a blank string).
    /// A YAML block scalar in a hook command must be read as its lines, not as
    /// the header text.
    ///
    /// `w4-l8-hooks` hit the real failure: an agent frontmatter written with
    /// `command: >-` reached the hook executor as the two characters `>-`, so
    /// PowerShell exited 1 and the fixture's sentinel was never written. Legacy
    /// parses frontmatter with a real YAML parser (`src/utils/yaml.ts:9-15`), so
    /// a multi-line hook command is legal there and was broken here.
    #[test]
    fn a_block_scalar_hook_command_is_folded_not_taken_literally() {
        // `>` folds to spaces, `-` strips the trailing newline.
        let hooks = frontmatter_hooks_value(
            "---\nname: reviewer\ndescription: d\nhooks:\n  PreToolUse:\n    - matcher: Read\n      hooks:\n        - type: command\n          command: >-\n            pwsh -NoProfile\n            -Command test.ps1 <sentinel>\n---\nbody",
        )
        .expect("hooks must parse");
        assert_eq!(
            first_hook_command(&hooks),
            "pwsh -NoProfile -Command test.ps1 <sentinel>"
        );

        // `|` keeps newlines, default chomping keeps exactly one.
        let hooks = frontmatter_hooks_value(
            "---\nname: reviewer\ndescription: d\nhooks:\n  PreToolUse:\n    - matcher: Read\n      hooks:\n        - type: command\n          command: |\n            line one\n            line two\n---\nbody",
        )
        .expect("hooks must parse");
        assert_eq!(first_hook_command(&hooks), "line one\nline two\n");

        // `|-` keeps newlines, strips the final one.
        let hooks = frontmatter_hooks_value(
            "---\nname: reviewer\ndescription: d\nhooks:\n  PreToolUse:\n    - matcher: Read\n      hooks:\n        - type: command\n          command: |-\n            line one\n            line two\n---\nbody",
        )
        .expect("hooks must parse");
        assert_eq!(first_hook_command(&hooks), "line one\nline two");

        // A plain scalar is untouched.
        let hooks = frontmatter_hooks_value(
            "---\nname: reviewer\ndescription: d\nhooks:\n  PreToolUse:\n    - matcher: Read\n      hooks:\n        - type: command\n          command: echo hi\n---\nbody",
        )
        .expect("hooks must parse");
        assert_eq!(first_hook_command(&hooks), "echo hi");
    }

    fn first_hook_command(hooks: &serde_json::Value) -> String {
        hooks["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn a_block_scalar_header_is_only_the_six_documented_spellings() {
        for (text, folded, chomping) in [
            ("|", false, 0),
            ("|", false, 0),
            ("|-", false, -1),
            ("|+", false, 1),
            (">", true, 0),
            (">-", true, -1),
            (">+", true, 1),
        ] {
            let header = block_scalar_header(text).expect(text);
            assert_eq!(header.folded, folded, "{text}");
            assert_eq!(header.chomping, chomping, "{text}");
        }
        // Explicit indentation indicators are not guessed at.
        assert!(block_scalar_header("|2").is_none());
        assert!(block_scalar_header(">2-").is_none());
        // A lone `-` is a sequence dash, not a header.
        assert!(block_scalar_header("-").is_none());
    }

    /// The parser itself, without the frontmatter extraction in front of it:
    /// block scalars work in a mapping value and in a sequence-item map, and a
    /// later sibling key after the block still parses.
    #[test]
    fn parse_hooks_block_reads_block_scalars_in_mappings_and_sequence_items() {
        let lines = [
            "PreToolUse:",
            "  - matcher: Read",
            "    hooks:",
            "      - type: command",
            "        command: |",
            "          echo one",
            "          echo two",
            "        timeout: 3",
            "  - hooks:",
            "      - type: command",
            "        command: >-",
            "          echo",
            "          folded",
        ];
        let value = parse_hooks_block(&lines).expect("the block must parse");
        let first = &value["PreToolUse"][0]["hooks"][0];
        assert_eq!(first["command"], "echo one\necho two\n");
        assert_eq!(
            first["timeout"], 3,
            "the sibling key after the block parses"
        );
        let second = &value["PreToolUse"][1]["hooks"][0];
        assert_eq!(second["command"], "echo folded");
    }

    /// One hook command written as `command: <block>`, at the same nesting the
    /// real fixtures use (`PreToolUse` → matcher → `hooks` → hook).
    fn hook_command_with_block(block: &str) -> String {
        let text = format!(
            "---\nname: reviewer\ndescription: d\nhooks:\n  PreToolUse:\n    - matcher: Read\n      hooks:\n        - type: command\n          command: {block}---\nbody"
        );
        let hooks = frontmatter_hooks_value(&text).expect("hooks must parse");
        first_hook_command(&hooks)
    }

    /// YAML chomping, all six spellings. `|`/`>` clip to one final newline,
    /// `-` strips every trailing newline, and `+` keeps them — including the
    /// trailing blank line, which the normalizer used to discard before the
    /// scalar reader could count it.
    #[test]
    fn block_scalars_honor_clip_strip_and_keep_chomping() {
        assert_eq!(
            hook_command_with_block("|\n            line one\n            line two\n"),
            "line one\nline two\n",
            "`|` is literal with clip chomping"
        );
        assert_eq!(
            hook_command_with_block("|-\n            line one\n            line two\n"),
            "line one\nline two",
            "`|-` is literal with strip chomping"
        );
        assert_eq!(
            hook_command_with_block("|+\n            line one\n            line two\n\n"),
            "line one\nline two\n\n",
            "`|+` keeps the trailing blank line's break"
        );
        assert_eq!(
            hook_command_with_block(">\n            line one\n            line two\n"),
            "line one line two\n",
            "`>` folds a single break to a space and clips"
        );
        assert_eq!(
            hook_command_with_block(">-\n            line one\n            line two\n"),
            "line one line two",
            "`>-` folds and strips"
        );
        assert_eq!(
            hook_command_with_block(">+\n            line one\n            line two\n\n"),
            "line one line two\n\n",
            "`>+` folds and keeps the trailing break"
        );
        // A blank line inside a folded scalar is a paragraph break, not a
        // space: one blank line contributes exactly one newline.
        assert_eq!(
            hook_command_with_block(">\n            para one\n\n            para two\n"),
            "para one\npara two\n"
        );
        assert_eq!(
            hook_command_with_block(">\n            para one\n\n\n            para two\n"),
            "para one\n\npara two\n",
            "two blank lines are two newlines"
        );
        // No body at all is the empty string, under every chomping style.
        for block in ["|\n", "|-\n", ">-\n", "|+\n"] {
            assert_eq!(hook_command_with_block(block), "", "{block:?}");
        }
        // A header followed only by blank lines: `+` keeps those breaks, the
        // other styles do not (YAML reads them as the scalar's content).
        assert_eq!(hook_command_with_block("|+\n\n"), "\n");
        assert_eq!(hook_command_with_block(">+\n\n\n"), "\n\n");
        for block in ["|\n\n", "|-\n\n", ">\n\n", ">-\n\n"] {
            assert_eq!(hook_command_with_block(block), "", "{block:?}");
        }
    }

    /// YAML's indentation rule: the block's indentation is the first non-empty
    /// line's, and deeper lines keep their extra columns. Before this, the
    /// normalizer `trim_start()`ed every line, so the body was flattened.
    #[test]
    fn block_scalars_keep_relative_indentation_and_blank_lines() {
        assert_eq!(
            hook_command_with_block(
                "|\n            first\n              indented\n            last\n"
            ),
            "first\n  indented\nlast\n"
        );
        // The first non-empty line sets the margin even when leading blank
        // lines are present; the blanks stay as leading newlines.
        assert_eq!(
            hook_command_with_block("|\n\n            first\n            second\n"),
            "\nfirst\nsecond\n"
        );
        // In a folded scalar a leading blank is a break, not a space between
        // nothing and the first line.
        assert_eq!(
            hook_command_with_block(">-\n\n            one\n            two\n"),
            "\none two"
        );
        // A blank run next to a more-indented line keeps that literal break
        // and the blank line's own newline.
        assert_eq!(
            hook_command_with_block(">-\n            a\n              more\n\n            b\n"),
            "a\n  more\n\nb"
        );
        // A literal scalar keeps blank lines between commands verbatim.
        assert_eq!(
            hook_command_with_block("|-\n            one\n\n            two\n"),
            "one\n\ntwo"
        );
    }

    /// Inside a block scalar every line is text: `#` is not a comment and
    /// `- x` / `key: value` do not become structure. Outside one they still
    /// are, so the same block's structural comment must be ignored.
    #[test]
    fn block_scalar_bodies_are_text_but_structural_comments_still_skip() {
        assert_eq!(
            hook_command_with_block(
                "|-\n            # not a comment\n            - not an item\n            key: not a mapping\n"
            ),
            "# not a comment\n- not an item\nkey: not a mapping"
        );
        let hooks = frontmatter_hooks_value(
            "---\nname: reviewer\ndescription: d\nhooks:\n  # a structural comment\n  PreToolUse:\n    - matcher: Read\n      hooks:\n        - type: command\n          command: echo hi\n---\nbody",
        )
        .expect("hooks must parse");
        assert_eq!(first_hook_command(&hooks), "echo hi");
    }

    /// The shape from the `w4-l8-hooks` failure: a folded `>-` command in a
    /// sequence-item map under `- hooks:`. Continuation lines are aligned at
    /// the block's column, which is the idiom that folds into one command.
    #[test]
    fn a_folded_block_scalar_inside_a_sequence_item_map_is_read_in_place() {
        let hooks = frontmatter_hooks_value(
            "---\nname: runner\ndescription: d\nhooks:\n  SessionStart:\n    - hooks:\n        - type: command\n          command: >-\n            pwsh -NoProfile\n            -Command test.ps1\n          timeout: 7\n---\nbody",
        )
        .expect("hooks must parse");
        let entry = &hooks["SessionStart"][0]["hooks"][0];
        assert_eq!(entry["type"], "command");
        assert_eq!(entry["command"], "pwsh -NoProfile -Command test.ps1");
        assert_eq!(entry["timeout"], 7);
        // A deeper continuation is more-indented, so YAML does NOT fold it:
        // the break survives and the extra columns are kept.
        let deeper = frontmatter_hooks_value(
            "---\nname: runner\ndescription: d\nhooks:\n  SessionStart:\n    - hooks:\n        - type: command\n          command: >-\n            pwsh -NoProfile\n              -Command test.ps1\n---\nbody",
        )
        .expect("hooks must parse");
        assert_eq!(
            deeper["SessionStart"][0]["hooks"][0]["command"],
            "pwsh -NoProfile\n  -Command test.ps1"
        );

        let literal = frontmatter_hooks_value(
            "---\nname: runner\ndescription: d\nhooks:\n  PostToolUse:\n    - hooks:\n        - type: command\n          command: |-\n            first\n            second\n---\nbody",
        )
        .expect("hooks must parse");
        assert_eq!(
            literal["PostToolUse"][0]["hooks"][0]["command"],
            "first\nsecond"
        );
    }

    /// The loader half of the contract: a block-scalar command must arrive at
    /// [`crate::hooks::ProcessHooks`] as a runnable command line, and actually
    /// run. PowerShell is used because this CLI only ships on Windows; the
    /// folded form is chosen so a literal `>-` cannot pass.
    #[test]
    fn a_block_scalar_hook_command_executes_through_the_hook_loader() {
        let root = tempfile::tempdir().unwrap();
        let sentinel = root.path().join("sentinel.txt");
        let target = sentinel.to_string_lossy().replace('\\', "/");
        let text = format!(
            "---\nname: runner\ndescription: d\nhooks:\n  PreToolUse:\n    - hooks:\n        - type: command\n          shell: powershell\n          command: >-\n            Set-Content -LiteralPath '{target}' -Value 'folded scalar' -NoNewline\n---\nbody\n"
        );
        let hooks = frontmatter_hooks_value(&text).expect("hooks must parse");
        let metadata = SkillMetadata {
            hooks: Some(hooks),
            ..SkillMetadata::default()
        };
        let loaded = metadata.hooks_settings().unwrap().expect("hooks must load");
        let commands = loaded.commands_for(crate::hooks::HookEvent::PreToolUse);
        assert_eq!(commands.len(), 1);
        assert_eq!(
            commands[0].command_text(),
            format!("Set-Content -LiteralPath '{target}' -Value 'folded scalar' -NoNewline"),
            "the executor sees the folded command, not the header"
        );
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let context = crate::hooks::HookContext {
            cancelled: &cancelled,
            timeout: Duration::from_secs(60),
        };
        let result = loaded
            .run_result(
                crate::hooks::HookEvent::PreToolUse,
                &serde_json::json!({"tool_name": "Bash", "tool_input": {}}),
                &context,
            )
            .expect("the hook must run");
        assert_eq!(result.executed, 1, "the hook ran: {result:?}");
        assert_eq!(
            fs::read_to_string(&sentinel).unwrap(),
            "folded scalar",
            "both folded lines executed as one command"
        );
    }

    #[test]
    fn the_listing_filter_is_legacy_four_clause_conjunction() {
        let mut tied_to_the_model = SkillMetadata {
            loaded_from: Some(SkillLoadedFrom::Plugin),
            source: Some(SkillSource::Plugin),
            ..SkillMetadata::default()
        };
        // A plugin skill with nothing else is NOT listed.
        assert!(
            !listed_in_skill_tool(&tied_to_the_model),
            "loadedFrom 'plugin' is absent from the keep-list (src/commands.ts:582-584)"
        );
        // ... but an explicit description flips it (src/commands.ts:585).
        tied_to_the_model.has_user_specified_description = true;
        assert!(listed_in_skill_tool(&tied_to_the_model));
        tied_to_the_model.has_user_specified_description = false;
        // ... and so does a whenToUse (src/commands.ts:586).
        tied_to_the_model.when_to_use = Some("Use when reviewing".to_owned());
        assert!(listed_in_skill_tool(&tied_to_the_model));
        // `whenToUse` is tested for JS truthiness, so `''` is falsy — NOT a
        // listing reason (and the formatter's `- {whenToUse}` suffix agrees).
        tied_to_the_model.when_to_use = Some(String::new());
        assert!(
            !listed_in_skill_tool(&tied_to_the_model),
            "an empty whenToUse is falsy in legacy and must not admit an entry"
        );

        // The keep-list itself, one arm at a time, with neither fallback.
        for loaded_from in [
            SkillLoadedFrom::Bundled,
            SkillLoadedFrom::Skills,
            SkillLoadedFrom::CommandsDeprecated,
        ] {
            let metadata = SkillMetadata {
                loaded_from: Some(loaded_from),
                ..SkillMetadata::default()
            };
            assert!(
                listed_in_skill_tool(&metadata),
                "loadedFrom {loaded_from:?} is in the keep-list (src/commands.ts:582-584)"
            );
        }
        // The three that are not, and cannot borrow a fallback here.
        for loaded_from in [
            SkillLoadedFrom::Plugin,
            SkillLoadedFrom::Managed,
            SkillLoadedFrom::Mcp,
        ] {
            let metadata = SkillMetadata {
                loaded_from: Some(loaded_from),
                ..SkillMetadata::default()
            };
            assert!(
                !listed_in_skill_tool(&metadata),
                "loadedFrom {loaded_from:?} is not in the keep-list (src/commands.ts:582-584)"
            );
        }
        // No `loadedFrom` at all — legacy's `undefined` — is the same as
        // absent from the keep-list.
        assert!(!listed_in_skill_tool(&SkillMetadata::default()));

        // `!disableModelInvocation` vetoes even a keep-listed provenance:
        // legacy's `&&` chain has no escape hatch for it (`:577`).
        for loaded_from in [
            Some(SkillLoadedFrom::Bundled),
            Some(SkillLoadedFrom::Skills),
            Some(SkillLoadedFrom::CommandsDeprecated),
            None,
        ] {
            let metadata = SkillMetadata {
                loaded_from,
                disable_model_invocation: true,
                has_user_specified_description: true,
                when_to_use: Some("Use when reviewing".to_owned()),
                ..SkillMetadata::default()
            };
            assert!(
                !listed_in_skill_tool(&metadata),
                "disableModelInvocation vetoes every other clause (src/commands.ts:577)"
            );
        }
    }

    /// `--bare` suppresses the plugin arm unless an explicit `--plugin-dir`
    /// named something — legacy's `isBareMode() && getInlinePlugins().length === 0`
    /// (`src/utils/plugins/loadPluginCommands.ts:843`, the skills twin of the
    /// plugin-*commands* gate at `:419`).
    ///
    /// Both halves matter and both are asserted: a bare run with no
    /// `--plugin-dir` must drop a project-local plugin's skills (legacy loads no
    /// project plugin directory to begin with), while a bare run WITH
    /// `--plugin-dir` must keep them, because `--bare` isolates the *user*
    /// config rather than the directories the user explicitly asked for.
    #[test]
    fn bare_mode_drops_the_plugin_arm_only_without_an_explicit_plugin_dir() {
        // The predicate itself, all four rows.
        assert!(plugin_arm_suppressed(true, &[]));
        assert!(!plugin_arm_suppressed(true, &[PathBuf::from("somewhere")]));
        assert!(!plugin_arm_suppressed(false, &[]));
        assert!(!plugin_arm_suppressed(false, &[PathBuf::from("somewhere")]));

        let scratch = tempfile::tempdir().unwrap();
        let project = scratch.path().join("project");
        std::fs::create_dir_all(project.join(".codeness").join("plugins")).unwrap();
        write_fixture_plugin(
            &project.join(".codeness").join("plugins"),
            "demo",
            &[(
                "review",
                "---\nname: review\ndescription: Plugin review\n---\nReview it\n",
            )],
        );
        let session_parent = scratch.path().join("session-plugins");
        write_fixture_plugin(
            &session_parent,
            "session-demo",
            &[(
                "audit",
                "---\nname: audit\ndescription: Session audit\n---\nAudit it\n",
            )],
        );

        // Bundled and project-skill entries are unaffected by the gate, so the
        // assertions below are about the plugin arm only: filter them out so a
        // build with compiled-in skills cannot mask the plugin result.
        let plugin_names = |entries: &[SkillListingEntry]| -> Vec<String> {
            entries
                .iter()
                .filter(|entry| entry.name.contains(':'))
                .map(|entry| entry.name.clone())
                .collect()
        };

        // Bare, no `--plugin-dir`: no plugin directory is searched at all.
        let bare = skill_tool_commands_with_roots_and_bare(&project, &[], &[], true);
        assert!(
            plugin_names(&bare).is_empty(),
            "a bare run names no plugin at all: {:?}",
            plugin_names(&bare)
        );
        // Bare WITH `--plugin-dir`: that directory is honoured.
        let bare_with_dir = skill_tool_commands_with_roots_and_bare(
            &project,
            std::slice::from_ref(&session_parent),
            &[],
            true,
        );
        let names = plugin_names(&bare_with_dir);
        assert!(
            names.iter().any(|name| name == "session-demo:audit"),
            "--plugin-dir survives --bare: {names:?}"
        );
        // Non-bare, no `--plugin-dir`: the project-local root is searched, which
        // is the arm `--bare` is the only suppressor of.
        let non_bare = skill_tool_commands_with_roots_and_bare(&project, &[], &[], false);
        let names = plugin_names(&non_bare);
        assert!(
            names.iter().any(|name| name == "demo:review"),
            "a normal run searches the project plugin roots: {names:?}"
        );
    }

    /// Bundled skills LEAD the listing, in registration order — legacy's
    /// `loadAllCommands` own position (`src/commands.ts:468-476`) and
    /// `getBundledSkills`' push order (`bundledSkills.ts:98,105-107`).
    ///
    /// This is a precedence test, not a cosmetic one: the listing keeps one
    /// entry per name, so bundled-first means a user skill cannot shadow a
    /// compiled-in one. Under the previous append-at-the-end order the user
    /// skill won, silently inverting `findCommand`'s first-wins lookup
    /// (`src/commands.ts:700`).
    ///
    /// The bundled side is FIXTURES, not the shipped set, because only two of
    /// this build's shipped skills survive the listing filter: `debug`, `batch`
    /// and `skillify` carry `disableModelInvocation: true`, `keybindings-help`
    /// has `isEnabled: false` here, and five more are `USER_TYPE=ant` or
    /// `feature(...)` gated. A test over the shipped set would therefore pin
    /// whatever `USER_TYPE` the harness happens to run with. Fixtures with a
    /// deliberately non-alphabetical push order pin the *rule* instead. The
    /// registry is process-wide, so the guard serializes this test against the
    /// others that mutate it, and the registry is restored on the way out.
    #[test]
    fn bundled_skills_lead_the_listing_in_registration_order() {
        let _guard = bundled_registry_guard();
        let before = bundled_skills();
        clear_bundled_skills();
        // Push order: zeta, alpha, mid — not alphabetical, and `mid-bundled`
        // deliberately sorts between the other two.
        for name in ["zeta-bundled", "alpha-bundled", "mid-bundled"] {
            register_bundled_skill(BundledSkill {
                name,
                description: "bundled fixture",
                argument_hint: None,
                allowed_tools: &[],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: None,
                aliases: &[],
                is_enabled: None,
                files: &[],
                render: |_| "bundled fixture prompt".to_owned(),
            });
        }

        let scratch = tempfile::tempdir().unwrap();
        let project = scratch.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        // A project skill that collides with `mid-bundled`. It carries an
        // explicit description, so it is not the *filter* that keeps it out —
        // only the bundled-first dedupe can.
        let project_root = project.join(".codeness").join("skills");
        let collision = project_root.join("mid-bundled");
        std::fs::create_dir_all(&collision).unwrap();
        std::fs::write(
            collision.join("SKILL.md"),
            "---\nname: mid-bundled\ndescription: Project copy (should lose)\n---\nbody\n",
        )
        .unwrap();
        write_fixture_skill(&project_root, "project-only", "Project only");

        let entries = skill_tool_commands_with_roots_and_bare(
            &project,
            &[],
            &[panel_root(&project_root, project_provenance())],
            false,
        );
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();

        // 1. The bundled entries come first, in PUSH order.
        let bundled_names: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.bundled)
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(
            bundled_names,
            ["zeta-bundled", "alpha-bundled", "mid-bundled"],
            "registration order, unsorted: {names:?}"
        );
        assert_eq!(
            &names[..bundled_names.len()],
            bundled_names.as_slice(),
            "bundled entries must be the listing PREFIX (src/commands.ts:468-476)"
        );

        // 2. No bundled entry appears after a disk-scanned one.
        let first_non_bundled = entries
            .iter()
            .position(|entry| !entry.bundled)
            .expect("the disk skill follows the bundled prefix");
        assert!(
            entries[first_non_bundled..]
                .iter()
                .all(|entry| !entry.bundled),
            "no bundled entry may appear after a disk-scanned one: {names:?}"
        );

        // 3. The name collision resolves to the BUNDLED definition.
        let collided: Vec<&SkillListingEntry> = entries
            .iter()
            .filter(|entry| entry.name == "mid-bundled")
            .collect();
        assert_eq!(collided.len(), 1, "one identity, one entry: {names:?}");
        assert!(
            collided[0].bundled,
            "the bundled definition must win the shared name, not the project copy"
        );
        assert_eq!(
            collided[0].description, "bundled fixture",
            "the project copy leaked into the bundled entry: {collided:?}"
        );

        // 4. The non-colliding project skill still lists, after the bundled set.
        let project_only = entries
            .iter()
            .position(|entry| entry.name == "project-only")
            .expect("a project skill with no collision still lists");
        assert!(
            project_only >= first_non_bundled && !entries[project_only].bundled,
            "the project skill follows the bundled prefix: {names:?}"
        );

        // Put the registry back the way this test found it.
        clear_bundled_skills();
        for skill in before {
            register_bundled_skill(skill);
        }
    }

    /// `bundled_skills()` is the registry in push order, which is what
    /// `getBundledSkills` returns (`bundledSkills.ts:105-107`). Asserted
    /// separately from the listing test above so a future "tidy" that sorts the
    /// registry fails here with the reason attached, not as a mysterious
    /// listing-order diff.
    #[test]
    fn the_bundled_registry_keeps_registration_order() {
        let _guard = bundled_registry_guard();
        let before = bundled_skills();
        clear_bundled_skills();
        // Registration order deliberately unlike both alphabetical order and
        // `bundled_definitions()`' order, so only push order can pass.
        for name in ["zeta", "alpha", "mid"] {
            register_bundled_skill(BundledSkill {
                name,
                description: "order fixture",
                argument_hint: None,
                allowed_tools: &[],
                user_invocable: true,
                disable_model_invocation: false,
                when_to_use: None,
                aliases: &[],
                is_enabled: None,
                files: &[],
                render: |_| "order fixture prompt".to_owned(),
            });
        }
        let registered = bundled_skills();
        let names: Vec<&str> = registered.iter().map(|skill| skill.name).collect();
        assert_eq!(
            names,
            ["zeta", "alpha", "mid"],
            "registration order, unsorted"
        );
        // Put the registry back the way this test found it.
        clear_bundled_skills();
        for skill in before {
            register_bundled_skill(skill);
        }
    }

    /// The resolver-carrying entry point fetches the plugin directories ONCE per
    /// call, from a closure the host supplies, so a later call sees plugins a
    /// mid-session install or `/plugin enable` added — the staleness
    /// `.loop/24h-100/RESIDUALS.md` §D records.
    ///
    /// What is asserted is the seam's contract, which is the half this module
    /// owns: (a) the resolver runs exactly once per listing call; (b) the SECOND
    /// call observes a plugin directory that did not exist for the first, which
    /// is the exact state a startup snapshot cannot express; (c) the
    /// byte-identical `..._with_plugin_dirs` entry point is unchanged, so no
    /// existing caller's output moves.
    #[test]
    fn the_plugin_dir_resolver_is_consulted_once_per_call_and_sees_new_dirs() {
        let scratch = tempfile::tempdir().unwrap();
        let project = scratch.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let publishable = scratch.path().join("session-plugins");

        // The host's resolver: whatever is on disk *now*. A startup snapshot
        // would capture the empty list and never recover.
        let resolve = || {
            if publishable.is_dir() {
                vec![publishable.clone()]
            } else {
                Vec::new()
            }
        };

        let calls = std::cell::Cell::new(0usize);
        let before = skill_tool_commands_with_plugin_dir_resolver(&project, || {
            calls.set(calls.get() + 1);
            resolve()
        });
        assert_eq!(calls.get(), 1, "one resolution per listing call");
        assert!(
            before.iter().all(|entry| !entry.name.starts_with("demo:")),
            "nothing is installed yet: {before:?}"
        );

        // Mid-session install: the plugin appears on disk after the first turn.
        write_fixture_plugin(
            &publishable,
            "demo",
            &[(
                "review",
                "---\nname: review\ndescription: Plugin review\n---\nReview it\n",
            )],
        );
        let calls = std::cell::Cell::new(0usize);
        let after = skill_tool_commands_with_plugin_dir_resolver(&project, || {
            calls.set(calls.get() + 1);
            resolve()
        });
        assert_eq!(calls.get(), 1);
        let names: Vec<&str> = after.iter().map(|entry| entry.name.as_str()).collect();
        assert!(
            names.contains(&"demo:review"),
            "the second call must see the newly installed plugin: {after:?}"
        );

        // The snapshot-shaped entry point is byte-identical for the same input,
        // which is what keeps every existing caller's output stable.
        let snapshot =
            skill_tool_commands_with_plugin_dirs(&project, std::slice::from_ref(&publishable));
        assert_eq!(
            snapshot, after,
            "the resolver form must not change the bytes of the explicit form"
        );
    }

    /// The menu is a *skills* surface: built-in slash commands (the registry's
    /// `source: "builtin"` entries) never had a `loadedFrom` at all and must
    /// not appear, even though the same names exist as commands.
    #[test]
    fn panel_excludes_builtin_registry_commands() {
        let groups = group_panel_rows(Vec::new());
        let panel = render_skill_panel(&groups);
        assert!(panel.starts_with("Skills (0 skills)\n"), "{panel}");
        assert!(panel.contains("Create skills"), "{panel}");
        // And with rows present, no group is ever titled after a built-in:
        // `SkillSource` has no BuiltIn arm to make that possible.
        for source in [
            SkillSource::UserSettings,
            SkillSource::ProjectSettings,
            SkillSource::PolicySettings,
            SkillSource::Plugin,
            SkillSource::Bundled,
        ] {
            assert_ne!(source.display_name(), "Built-in");
        }
    }

    /// `src/skills/loadSkillsDir.ts:337-339` — the menu prints the *display*
    /// label while the invocation identity stays the directory name. A skill
    /// in `brand/` with `name: Brand` shows `Brand` as its label but keeps the
    /// identity-derived token figure.
    #[test]
    fn panel_row_label_is_the_user_facing_name() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("brand");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: Brand\ndescription: Display label case\n---\nbody\n",
        )
        .unwrap();
        let groups = collect_skill_panel_rows_with_roots(
            root.path(),
            &[],
            &[panel_root(root.path(), project_provenance())],
        );
        let row = &groups[0].skills[0];
        assert_eq!(row.name, "Brand", "display label in the row");
        assert_eq!(
            row.description_tokens,
            crate::context_breakdown::estimate_skill_frontmatter_tokens(
                "brand", // identity, not "Brand" label… same length here
                "Display label case",
                ""
            )
        );
    }

    /// Two distinct directories sharing a frontmatter `name:` both get rows —
    /// legacy dedupes by `Command.name` (the directory), not by label.
    #[test]
    fn panel_collisions_key_on_identity_not_label() {
        let scratch = tempfile::tempdir().unwrap();
        let left = scratch.path().join("left");
        let right = scratch.path().join("right");
        // Each root holds one skill DIRECTORY — `one` and `two` are the
        // identities, and both carry the same display label.
        for (dir, skill_dir) in [(&left, "one"), (&right, "two")] {
            let skill = dir.join(skill_dir);
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(
                skill.join("SKILL.md"),
                "---\nname: same\ndescription: d\n---\nb\n",
            )
            .unwrap();
        }
        let groups = collect_skill_panel_rows_with_roots(
            scratch.path(),
            &[],
            &[
                panel_root(&left, project_provenance()),
                panel_root(&right, project_provenance()),
            ],
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].skills.len(), 2, "both directories survive");
        assert!(groups[0].skills.iter().all(|row| row.name == "same"));
        // And the same IDENTITY twice (one root shadowing the other, as
        // `findCommand` resolves) keeps exactly the first row.
        let shadow = collect_skill_panel_rows_with_roots(
            scratch.path(),
            &[],
            &[
                panel_root(&left, project_provenance()),
                panel_root(
                    &right,
                    SkillProvenance {
                        loaded_from: SkillLoadedFrom::Skills,
                        source: SkillSource::UserSettings,
                    },
                ),
            ],
        );
        let rows: Vec<&SkillPanelRow> = shadow.iter().flat_map(|g| &g.skills).collect();
        // Distinct identities (`one`, `two`) both survive, now landing in two
        // different groups because the second root claimed a different scope —
        // which is exactly the `loadedFrom`-shared/`source`-split case the
        // field docs describe.
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(shadow.len(), 2, "{shadow:?}");
    }

    /// The whole-panel path through the real resolver still renders: an empty
    /// scratch project shows the create-skill hint, and a project-local skill
    /// appears without the panel having to consult `CLAUDE_CONFIG_DIR` state.
    #[test]
    fn panel_for_project_end_to_end_renders() {
        let project = tempfile::tempdir().unwrap();
        write_fixture_skill(
            &project.path().join(".claude").join("skills"),
            "lane40-e2e-probe",
            "end to end",
        );
        let panel = skill_panel_for(project.path(), &[]);
        assert!(panel.starts_with("Skills ("), "{panel}");
        assert!(panel.contains("/lane40-e2e-probe"), "{panel}");
        assert!(panel.contains("Project skills"), "{panel}");
        assert!(panel.contains("· skills"), "{panel}");
    }

    // -----------------------------------------------------------------------
    // The model-facing skill listing — SkillTool/prompt.ts:20-171
    // -----------------------------------------------------------------------

    /// One row of `tests/fixtures/skill_listing_budget_oracle.json`, captured by
    /// driving the real `formatCommandsWithinBudget` under bun.
    #[derive(serde::Deserialize)]
    struct BudgetOracle {
        rows: Vec<BudgetRow>,
        #[serde(rename = "envRows")]
        env_rows: Vec<EnvRow>,
    }

    #[derive(serde::Deserialize)]
    struct BudgetRow {
        name: String,
        note: String,
        window: Option<u64>,
        budget: f64,
        entries: Vec<OracleEntry>,
        output: String,
    }

    #[derive(serde::Deserialize)]
    struct OracleEntry {
        name: String,
        description: String,
        #[serde(rename = "whenToUse")]
        when_to_use: Option<String>,
        bundled: bool,
    }

    #[derive(serde::Deserialize)]
    struct EnvRow {
        value: String,
        budget: f64,
        output: String,
    }

    fn budget_oracle() -> BudgetOracle {
        serde_json::from_str(include_str!(
            "../tests/fixtures/skill_listing_budget_oracle.json"
        ))
        .expect("the skill listing oracle must deserialize")
    }

    fn listing_entries(entries: &[OracleEntry]) -> Vec<SkillListingEntry> {
        entries
            .iter()
            .map(|entry| SkillListingEntry {
                name: entry.name.clone(),
                description: entry.description.clone(),
                when_to_use: entry.when_to_use.clone(),
                bundled: entry.bundled,
            })
            .collect()
    }

    /// Differential against the captured fixture: every row's bytes must match.
    ///
    /// This is the whole formatter, including the two facts a reread of the
    /// source does not make obvious — the 250-char description cap runs BEFORE
    /// the budget test (so a 400-char description is charged 250), and the
    /// budget resolves env → window → default. `format_commands_within_budget`
    /// reads the process environment, which a test must not do, so this drives
    /// the `_with_env` form with the env cleared — the fixture's own env rows are
    /// replayed separately below.
    #[test]
    fn format_commands_within_budget_matches_the_legacy_oracle() {
        let oracle = budget_oracle();
        assert!(
            oracle.rows.len() >= 20,
            "the fixture must keep the captured rows: {}",
            oracle.rows.len()
        );
        for row in &oracle.rows {
            let entries = listing_entries(&row.entries);
            let rendered = format_commands_within_budget_with_env(&entries, row.window, None);
            assert_eq!(
                rendered, row.output,
                "row `{}` ({}): rendered bytes differ from legacy",
                row.name, row.note
            );
            // The budget itself is part of the contract, not just the output.
            assert_eq!(
                get_char_budget_with_env(row.window, None),
                row.budget,
                "row `{}` ({}): budget resolution differs from legacy",
                row.name,
                row.note
            );
        }
    }

    /// `Number(process.env.SLASH_COMMAND_TOOL_CHAR_BUDGET)` is tested for JS
    /// **truthiness**, so `"0"`, `""` and `"abc"` all fall through to the window
    /// arm. Replayed through the `_with_env` seam so the environment is untouched.
    #[test]
    fn the_char_budget_env_override_follows_js_truthiness() {
        let oracle = budget_oracle();
        assert!(
            oracle.env_rows.len() >= 5,
            "the fixture must keep the captured env rows"
        );
        for row in &oracle.env_rows {
            assert_eq!(
                get_char_budget_with_env(Some(200000), Some(&row.value)),
                row.budget,
                "SLASH_COMMAND_TOOL_CHAR_BUDGET={:?} resolved to the wrong budget",
                row.value
            );
            let entries = listing_entries(&[
                OracleEntry {
                    name: "alpha".into(),
                    description: "a".repeat(200),
                    when_to_use: None,
                    bundled: false,
                },
                OracleEntry {
                    name: "beta".into(),
                    description: "b".repeat(200),
                    when_to_use: None,
                    bundled: false,
                },
            ]);
            assert_eq!(
                format_commands_within_budget_with_env(&entries, Some(200000), Some(&row.value)),
                row.output,
                "SLASH_COMMAND_TOOL_CHAR_BUDGET={:?} rendered the wrong listing",
                row.value
            );
        }
    }

    /// The 250-char cap is `slice(0, 249) + '…'` in UTF-16 units and runs BEFORE
    /// the budget test. Pinned separately from the differential so a future
    /// source edit that reorders the two goes red here with the reason attached.
    #[test]
    fn the_description_cap_is_utf16_units_and_runs_before_the_budget() {
        assert_eq!(MAX_LISTING_DESC_CHARS, 250);

        let long = SkillListingEntry {
            name: "a".into(),
            description: "x".repeat(400),
            when_to_use: None,
            bundled: false,
        };
        let rendered = format_commands_within_budget_with_env(&[long], Some(200000), None);
        let description = rendered.strip_prefix("- a: ").expect("the prefix");
        assert_eq!(
            description.chars().count(),
            MAX_LISTING_DESC_CHARS,
            "249 kept characters plus the ellipsis"
        );
        assert!(description.ends_with('\u{2026}'), "{description}");
        assert_eq!(&description[..249], &"x".repeat(249));

        // Exactly 250 is not truncated: the source test is `length > MAX`.
        let exact = SkillListingEntry {
            name: "a".into(),
            description: "y".repeat(250),
            when_to_use: None,
            bundled: false,
        };
        let rendered = format_commands_within_budget_with_env(&[exact], Some(200000), None);
        assert!(!rendered.ends_with('\u{2026}'), "{rendered}");

        // UTF-16, not chars: an astral codepoint is two units, so 125 emoji is
        // 250 units and survives, while 126 emoji is 252 and is cut.
        let at_cap = SkillListingEntry {
            name: "a".into(),
            description: "\u{1f600}".repeat(125),
            when_to_use: None,
            bundled: false,
        };
        let rendered = format_commands_within_budget_with_env(&[at_cap], Some(200000), None);
        assert!(!rendered.ends_with('\u{2026}'), "{rendered}");

        let over_cap = SkillListingEntry {
            name: "a".into(),
            description: "\u{1f600}".repeat(126),
            when_to_use: None,
            bundled: false,
        };
        let rendered = format_commands_within_budget_with_env(&[over_cap], Some(200000), None);
        assert!(rendered.ends_with('\u{2026}'), "{rendered}");
    }

    /// The three modes, each asserted on its own because the oracle row that
    /// covers it could pass for the wrong reason if two modes produced the same
    /// bytes for that input.
    #[test]
    fn the_three_budget_modes_are_distinguishable() {
        let short = |name: &str, description: &str, bundled: bool| SkillListingEntry {
            name: name.into(),
            description: description.into(),
            when_to_use: None,
            bundled,
        };

        // Full: everything fits.
        let full = format_commands_within_budget_with_env(
            &[short("a", "one", false), short("b", "two", false)],
            Some(200000),
            None,
        );
        assert_eq!(full, "- a: one\n- b: two");

        // Trimmed: budget 200 with one bundled entry leaves maxDescLen above 20.
        let trimmed = format_commands_within_budget_with_env(
            &[
                short("bund", "bundled short", true),
                short("alpha", &"a".repeat(200), false),
            ],
            Some(5000),
            None,
        );
        assert!(trimmed.starts_with("- bund: bundled short\n"), "{trimmed}");
        assert!(trimmed.contains("- alpha: aaa"), "{trimmed}");
        assert!(
            trimmed.ends_with('\u{2026}'),
            "trimmed descriptions end in an ellipsis: {trimmed}"
        );

        // Names only: budget 4 pushes maxDescLen under MIN_DESC_LENGTH.
        let names = format_commands_within_budget_with_env(
            &[
                short("bund", "bundled survives", true),
                short("alpha", "description alpha long enough to matter", false),
            ],
            Some(100),
            None,
        );
        assert_eq!(names, "- bund: bundled survives\n- alpha");
    }

    /// `bundled` is `type === 'prompt' && source === 'bundled'` (`:98`) — the
    /// TYPE half is load-bearing, so a `local` command whose source is
    /// `'bundled'` is still trimmable. The oracle row
    /// `non_prompt_type_bundled_is_not_bundled_index` pins it end-to-end; this
    /// asserts the two halves directly so a refactor of the entry shape cannot
    /// silently drop one.
    #[test]
    fn bundled_needs_both_the_prompt_type_and_the_bundled_source() {
        // As captured: a non-prompt command carrying source 'bundled' collapsed
        // to `bundled: false`, so the budget trims it.
        let non_prompt = SkillListingEntry {
            name: "loc".into(),
            description: "a local command description padded".into(),
            when_to_use: None,
            bundled: false,
        };
        let rendered = format_commands_within_budget_with_env(&[non_prompt], Some(100), None);
        assert_eq!(
            rendered, "- loc",
            "a non-prompt bundled-source entry is trimmable"
        );
    }

    /// `string_width` is the measured `Bun.stringWidth`. These cases are the ones
    /// the two approximate widths already in the tree get wrong, which is why the
    /// table is measured rather than derived.
    #[test]
    fn string_width_matches_the_measured_bun_values() {
        let cases: &[(&str, usize)] = &[
            ("", 0),
            ("abc", 3),
            ("a b", 3),
            // C0/C1 controls are 0 in Bun; `tty::diff::char_width` says 1.
            ("\u{0}", 0),
            ("\u{1b}", 0),
            ("\u{7f}", 0),
            ("\u{9f}", 0),
            // Tabs and newlines are 0, and Bun SUMS: "a\nb" is 2, not the 1 a
            // max-line-width measure returns.
            ("\t", 0),
            ("a\nb", 2),
            ("a\nb\nc", 3),
            // East Asian Wide.
            ("日本語", 6),
            ("한국", 4),
            ("Ａ", 2),
            // East Asian Ambiguous is NARROW (`ambiguousIsNarrow: true`), which
            // `tty::diff::char_width` gets wrong.
            ("±", 1),
            ("Ω", 1),
            ("─", 1),
            ("…", 1),
            // Zero width.
            ("\u{ad}", 0),
            ("\u{200b}", 0),
            ("\u{feff}", 0),
            ("e\u{301}", 1),
            // Emoji clusters measure whole (segmentation path).
            ("\u{1f600}", 2),
            ("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", 2),
            ("\u{1f1ef}\u{1f1f5}", 2),
        ];
        for (text, expected) in cases {
            assert_eq!(
                string_width(text),
                *expected,
                "string_width({text:?}) differs from Bun.stringWidth"
            );
        }
    }

    /// `truncate` includes the ellipsis in the cap (`truncate.ts:63-77`), and
    /// returns the input unchanged when it already fits.
    #[test]
    fn truncate_counts_the_ellipsis_in_the_cap() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello", 5), "hello");
        // 5 > 4, so it is cut to 3 characters plus the ellipsis = width 4.
        assert_eq!(truncate("hello", 4), "hel\u{2026}");
        assert_eq!(string_width(&truncate("hello", 4)), 4);
        // maxWidth <= 1 collapses to the bare ellipsis.
        assert_eq!(truncate("hello", 1), "\u{2026}");
        assert_eq!(truncate("hello", 0), "\u{2026}");
    }
}
