//! `Config`: read and write the two persisted configuration files.
//!
//! Ported from `src/tools/ConfigTool/ConfigTool.ts` plus
//! `src/tools/ConfigTool/supportedSettings.ts`.
//!
//! Legacy has two sources and they are different files:
//!
//! * `source: 'global'` → `~/.codeness/.claude.json`, written by `saveGlobalConfig`
//!   (one top-level key per setting)
//! * `source: 'settings'` → the merged settings stack, written back to
//!   `<user settings root>/settings.json` by `updateSettingsForSource('userSettings', …)`
//!
//! CodeNess's global file is `config.json` and it is a *provider* profile, not a
//! flat bag of UI keys, so it is not a safe target for `theme` or `verbose`.
//! Both sources therefore live in a dedicated, human-editable
//! `<codeness home>/config-tool.json` (override with `CODENESS_CONFIG_TOOL_FILE`).
//! A global key is written at the top level; a settings key is written under
//! `settings`, mirroring the nesting legacy uses (`permissions.defaultMode` →
//! `{"permissions":{"defaultMode":…}}`), so the file stays mergeable into real
//! settings storage later without a data migration.
//!
//! Validation is legacy's order: unknown setting → boolean coercion → options
//! membership → injected async validator → write. Error strings match verbatim.
use super::workspace::Workspace;
use super::{ToolDefinition, ToolResult};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

pub const CONFIG_TOOL_NAME: &str = "Config";

/// Legacy `DESCRIPTION` (`ConfigTool/prompt.ts:9`). This is the tool's
/// `description()` getter, **not** what legacy advertises: `toolToAPISchema`
/// sends `await tool.prompt()` (`src/utils/api.ts:169-178`), which for Config is
/// `generatePrompt()` — [`prompt`]. Kept because tests and other modules name
/// it, and because the definition is pinned against the wire capture rather
/// than against this constant.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CONFIG_DESCRIPTION: &str = "Get or set Claude Code configuration settings.";

/// The opening line of `generatePrompt()` (`ConfigTool/prompt.ts:50`).
pub const CONFIG_PROMPT: &str = "Get or set Claude Code configuration settings.";

/// The Rust port of `SUPPORTED_SETTINGS` for an external build: the
/// `process.env.USER_TYPE === 'ant'` extras, `voiceEnabled` (VOICE_MODE),
/// `remoteControlAtStartup` (BRIDGE_MODE) and the three KAIROS notification keys
/// are all behind features this build does not have, and `classifierPermissionsEnabled`
/// is ant-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingConfig {
    pub key: &'static str,
    /// `'global'` or `'settings'`.
    pub source: &'static str,
    /// `'boolean'` or `'string'`.
    pub kind: &'static str,
    pub description: &'static str,
    /// Static option list, or `None` for free-form / dynamic options.
    pub options: Option<&'static [&'static str]>,
}

const THEME_NAMES: [&str; 6] = [
    "dark",
    "light",
    "light-daltonized",
    "dark-daltonized",
    "light-ansi",
    "dark-ansi",
];
/// `feature('AUTO_THEME')` is off in external builds, so `theme` accepts the six
/// concrete themes and not `'auto'`.
const THEME_OPTIONS: &[&str] = &THEME_NAMES;
const EDITOR_MODES: &[&str] = &["normal", "vim"];
const NOTIFICATION_CHANNELS: &[&str] = &[
    "auto",
    "iterm2",
    "iterm2_with_bell",
    "terminal_bell",
    "kitty",
    "ghostty",
    "notifications_disabled",
];
const TEAMMATE_MODES: &[&str] = &["auto", "tmux", "in-process"];
/// `TRANSCRIPT_CLASSIFIER` is off, so `'auto'` is not offered.
const PERMISSION_MODES: &[&str] = &["default", "plan", "acceptEdits", "dontAsk"];
/// `getModelOptions()`'s documented fallback when it throws.
const MODEL_OPTIONS: &[&str] = &["sonnet", "opus", "haiku"];

pub const SUPPORTED_SETTINGS: &[SettingConfig] = &[
    SettingConfig {
        key: "theme",
        source: "global",
        kind: "string",
        description: "Color theme for the UI",
        options: Some(THEME_OPTIONS),
    },
    SettingConfig {
        key: "editorMode",
        source: "global",
        kind: "string",
        description: "Key binding mode",
        options: Some(EDITOR_MODES),
    },
    SettingConfig {
        key: "verbose",
        source: "global",
        kind: "boolean",
        description: "Show detailed debug output",
        options: None,
    },
    SettingConfig {
        key: "preferredNotifChannel",
        source: "global",
        kind: "string",
        description: "Preferred notification channel",
        options: Some(NOTIFICATION_CHANNELS),
    },
    SettingConfig {
        key: "autoCompactEnabled",
        source: "global",
        kind: "boolean",
        description: "Auto-compact when context is full",
        options: None,
    },
    SettingConfig {
        key: "fileCheckpointingEnabled",
        source: "global",
        kind: "boolean",
        description: "Enable file checkpointing for code rewind",
        options: None,
    },
    SettingConfig {
        key: "showTurnDuration",
        source: "global",
        kind: "boolean",
        description: "Show turn duration message after responses (e.g., \"Cooked for 1m 6s\")",
        options: None,
    },
    SettingConfig {
        key: "terminalProgressBarEnabled",
        source: "global",
        kind: "boolean",
        description: "Show OSC 9;4 progress indicator in supported terminals",
        options: None,
    },
    SettingConfig {
        key: "todoFeatureEnabled",
        source: "global",
        kind: "boolean",
        description: "Enable todo/task tracking",
        options: None,
    },
    SettingConfig {
        key: "teammateMode",
        source: "global",
        kind: "string",
        description: "How to spawn teammates: \"tmux\" for traditional tmux, \"in-process\" for same process, \"auto\" to choose automatically",
        options: Some(TEAMMATE_MODES),
    },
    SettingConfig {
        key: "autoMemoryEnabled",
        source: "settings",
        kind: "boolean",
        description: "Enable auto-memory",
        options: None,
    },
    SettingConfig {
        key: "autoDreamEnabled",
        source: "settings",
        kind: "boolean",
        description: "Enable background memory consolidation",
        options: None,
    },
    SettingConfig {
        key: "model",
        source: "settings",
        kind: "string",
        description: "Override the default model",
        options: Some(MODEL_OPTIONS),
    },
    SettingConfig {
        key: "alwaysThinkingEnabled",
        source: "settings",
        kind: "boolean",
        description: "Enable extended thinking (false to disable)",
        options: None,
    },
    SettingConfig {
        key: "permissions.defaultMode",
        source: "settings",
        kind: "string",
        description: "Default permission mode for tool usage",
        options: Some(PERMISSION_MODES),
    },
    SettingConfig {
        key: "language",
        source: "settings",
        kind: "string",
        description: "Preferred language for Claude responses and voice dictation (e.g., \"japanese\", \"spanish\")",
        options: None,
    },
];

/// `isSupported` / `getConfig`.
pub fn setting_config(key: &str) -> Option<&'static SettingConfig> {
    SUPPORTED_SETTINGS.iter().find(|config| config.key == key)
}

/// `getPath`: the dotted key, unless a config overrides it (none do here).
pub fn setting_path(key: &str) -> Vec<&str> {
    key.split('.').collect()
}

/// `getOptionsForSetting`. `model`'s dynamic option list is not portable yet, so
/// the fallback `getModelOptions()` uses when it throws is the list here.
pub fn setting_options(key: &str) -> Option<&'static [&'static str]> {
    setting_config(key).and_then(|config| config.options)
}

/// Hook for legacy's `validateOnWrite` (`model`'s API check). The integration
/// layer can supply a provider-backed validator; with none, membership of the
/// option list is the only check, which is what legacy does when the API probe
/// is unavailable.
pub trait ConfigValidator: Send + Sync {
    /// `Ok(())` accepts the value; `Err(message)` is reported verbatim.
    fn validate(&self, setting: &str, value: &Value) -> std::result::Result<(), String>;
}

/// On-disk store for the two sources.
#[derive(Clone, Debug)]
pub struct ConfigStore {
    path: PathBuf,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ConfigStore {
    /// `~/.codeness/config-tool.json` unless `CODENESS_CONFIG_TOOL_FILE` says
    /// otherwise. A missing home directory is an error at the call site, matching
    /// the rest of the config resolution.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn resolve() -> Result<Self> {
        if let Some(explicit) = std::env::var_os("CODENESS_CONFIG_TOOL_FILE") {
            let path = PathBuf::from(explicit);
            if path.as_os_str().is_empty() {
                bail!("CODENESS_CONFIG_TOOL_FILE must be a path");
            }
            return Ok(Self { path });
        }
        let home = crate::config::home_dir().context("cannot locate the home directory")?;
        Ok(Self {
            path: home.join(".codeness").join("config-tool.json"),
        })
    }

    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The whole file, as an object. A missing file is an empty object; an
    /// unparsable or non-object file is an error rather than a silent reset, so
    /// a corrupt config is never overwritten by the next `set`.
    pub fn read(&self) -> Result<Map<String, Value>> {
        match fs::read_to_string(&self.path) {
            Ok(content) if content.trim().is_empty() => Ok(Map::new()),
            Ok(content) => {
                let value: Value = serde_json::from_str(&content).with_context(|| {
                    format!("could not parse the config file {}", self.path.display())
                })?;
                value.as_object().cloned().with_context(|| {
                    format!("config file must hold an object: {}", self.path.display())
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(error) => {
                Err(error).with_context(|| format!("could not read {}", self.path.display()))
            }
        }
    }

    fn write(&self, config: &Map<String, Value>) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(&Value::Object(config.clone()))
            .context("could not encode the config")?;
        // Write-then-rename so a crash cannot leave a half-written config.
        let temp = self.path.with_extension("json.tmp");
        fs::write(&temp, &body).with_context(|| format!("could not write {}", temp.display()))?;
        if self.path.exists() {
            fs::remove_file(&self.path)
                .with_context(|| format!("could not replace {}", self.path.display()))?;
        }
        fs::rename(&temp, &self.path)
            .with_context(|| format!("could not commit {}", self.path.display()))
    }

    /// `getValue(config.source, path)`.
    pub fn get_value(&self, config: &SettingConfig, key: &str) -> Result<Value> {
        let root = self.read()?;
        let path = setting_path(key);
        let mut current = if config.source == "global" {
            Value::Object(root)
        } else {
            match root.get("settings") {
                Some(value) => value.clone(),
                None => return Ok(Value::Null),
            }
        };
        for segment in path {
            match current.get(segment) {
                Some(next) => current = next.clone(),
                None => return Ok(Value::Null),
            }
        }
        Ok(current)
    }

    /// `saveGlobalConfig` for one key, or `updateSettingsForSource` for a nested
    /// settings path. Only writes when the value actually changes (legacy's
    /// `if (prev[key] === finalValue) return prev`).
    fn set_value(&self, config: &SettingConfig, key: &str, value: &Value) -> Result<bool> {
        let mut root = self.read()?;
        let path = setting_path(key);
        if path.is_empty() {
            bail!("Invalid setting path");
        }
        let changed = if config.source == "global" {
            let key = path[0];
            if root.get(key) == Some(value) {
                false
            } else {
                root.insert(key.to_owned(), value.clone());
                true
            }
        } else {
            let settings = root
                .entry("settings".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            let mut cursor = settings
                .as_object_mut()
                .context("settings must be an object")?;
            let mut changed = false;
            for (index, segment) in path.iter().enumerate() {
                if index + 1 == path.len() {
                    if cursor.get(*segment) != Some(value) {
                        cursor.insert((*segment).to_owned(), value.clone());
                        changed = true;
                    }
                } else {
                    let entry = cursor
                        .entry((*segment).to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                    cursor = entry
                        .as_object_mut()
                        .with_context(|| format!("{segment} must be an object"))?;
                }
            }
            changed
        };
        if changed {
            self.write(&root)?;
        }
        Ok(changed)
    }
}

/// The result of a `Config` call, shaped like legacy's output schema.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigOutcome {
    pub success: bool,
    pub operation: Option<String>,
    pub setting: Option<String>,
    pub value: Option<Value>,
    pub previous_value: Option<Value>,
    pub new_value: Option<Value>,
    pub error: Option<String>,
}

impl ConfigOutcome {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("success".into(), json!(self.success));
        if let Some(operation) = &self.operation {
            map.insert("operation".into(), json!(operation));
        }
        if let Some(setting) = &self.setting {
            map.insert("setting".into(), json!(setting));
        }
        if let Some(value) = &self.value {
            map.insert("value".into(), value.clone());
        }
        if let Some(previous) = &self.previous_value {
            map.insert("previousValue".into(), previous.clone());
        }
        if let Some(next) = &self.new_value {
            map.insert("newValue".into(), next.clone());
        }
        if let Some(error) = &self.error {
            map.insert("error".into(), json!(error));
        }
        Value::Object(map)
    }

    /// `mapToolResultToToolResultBlockParam`, including its `is_error` flag.
    pub fn tool_result(&self, id: &str) -> ToolResult {
        let content = if !self.success {
            format!("Error: {}", self.error.clone().unwrap_or_default())
        } else if self.operation.as_deref() == Some("get") {
            format!(
                "{} = {}",
                self.setting.clone().unwrap_or_default(),
                encode(self.value.as_ref())
            )
        } else {
            format!(
                "Set {} to {}",
                self.setting.clone().unwrap_or_default(),
                encode(self.new_value.as_ref())
            )
        };
        if self.success {
            ToolResult::success(id, content)
        } else {
            ToolResult {
                id: id.to_owned(),
                content,
                // `ConfigTool.ts:411-424` returns a string content on every arm.
                content_blocks: None,
                data: None,
                is_error: true,
                // Legacy's failed Config result writes the flag:
                // `ConfigTool.ts:426-431` (`is_error: true`); the success
                // branches return the block without the key.
                error_flag: Some(true),
            }
        }
    }
}

/// `jsonStringify(value)` — `undefined` has no JSON text, so legacy's
/// `${jsonStringify(undefined)}` renders as the literal `undefined`.
fn encode(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "undefined".to_owned(),
        Some(value) => value.to_string(),
    }
}

/// `${value}` inside a legacy template literal: a string interpolates as itself,
/// anything else as its JSON text. Distinct from [`encode`], which is used where
/// legacy calls `jsonStringify` and would print `"dark"` with its quotes.
fn display_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// `ConfigTool.call`. `value` absent means GET, otherwise SET.
pub fn execute(
    store: &ConfigStore,
    validator: Option<&dyn ConfigValidator>,
    input: &Value,
) -> Result<ConfigOutcome> {
    let map = Workspace::validate_input(input, &["setting"], &["value"])?;
    let setting = map
        .get("setting")
        .and_then(Value::as_str)
        .context("tool requires string setting")?;
    let Some(config) = setting_config(setting) else {
        // Note: this branch reports `error` with `operation` absent, so the
        // renderer's `setting`/`value` fields are missing too.
        return Ok(ConfigOutcome {
            success: false,
            operation: None,
            setting: None,
            value: None,
            previous_value: None,
            new_value: None,
            error: Some(format!("Unknown setting: \"{setting}\"")),
        });
    };
    let Some(raw) = map.get("value") else {
        let current = store.get_value(config, setting)?;
        return Ok(ConfigOutcome {
            success: true,
            operation: Some("get".to_owned()),
            setting: Some(setting.to_owned()),
            value: Some(current),
            previous_value: None,
            new_value: None,
            error: None,
        });
    };

    // SET. `value` is `union([string, boolean, number])`, so null/array/object
    // fail before anything else.
    if !(raw.is_string() || raw.is_boolean() || raw.is_number()) {
        bail!("value must be a string, boolean or number");
    }
    let mut final_value = raw.clone();
    if config.kind == "boolean" {
        if let Some(text) = raw.as_str() {
            let normalized = text.to_lowercase();
            match normalized.trim() {
                "true" => final_value = json!(true),
                "false" => final_value = json!(false),
                _ => {}
            }
        }
        if !final_value.is_boolean() {
            return Ok(ConfigOutcome {
                success: false,
                operation: Some("set".to_owned()),
                setting: Some(setting.to_owned()),
                value: None,
                previous_value: None,
                new_value: None,
                error: Some(format!("{setting} requires true or false.")),
            });
        }
    }
    if let Some(options) = setting_options(setting) {
        let rendered = match final_value {
            Value::String(ref text) => text.clone(),
            ref other => other.to_string(),
        };
        // legacy compares `String(finalValue)`, so `true`/`false` are text too.
        if !options.contains(&rendered.as_str()) {
            return Ok(ConfigOutcome {
                success: false,
                operation: Some("set".to_owned()),
                setting: Some(setting.to_owned()),
                value: None,
                previous_value: None,
                new_value: None,
                error: Some(format!(
                    "Invalid value \"{}\". Options: {}",
                    display_value(raw),
                    options.join(", ")
                )),
            });
        }
    }
    if let Some(validator) = validator {
        if let Err(message) = validator.validate(setting, &final_value) {
            return Ok(ConfigOutcome {
                success: false,
                operation: Some("set".to_owned()),
                setting: Some(setting.to_owned()),
                value: None,
                previous_value: None,
                new_value: None,
                error: Some(message),
            });
        }
    }
    let previous_value = store.get_value(config, setting)?;
    store.set_value(config, setting, &final_value)?;
    Ok(ConfigOutcome {
        success: true,
        operation: Some("set".to_owned()),
        setting: Some(setting.to_owned()),
        value: None,
        previous_value: Some(previous_value),
        new_value: Some(final_value),
        error: None,
    })
}

/// Legacy exposes one more `Config` behaviour through `checkPermissions`: a GET
/// is auto-allowed and a SET asks. `isReadOnly(input)` reports that split, which
/// is what the permission layer keys off.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_read_only(input: &Value) -> bool {
    !input
        .as_object()
        .is_some_and(|map| map.contains_key("value"))
}

/// `generatePrompt()` (`src/tools/ConfigTool/prompt.ts:14-75`), the text legacy
/// advertises as this tool's description.
///
/// Layout reproduced exactly, including the two-space-indented second line and
/// the blank lines: each row is `- <key>` plus `: "a", "b"` for a
/// static-option setting, `: true/false` for a boolean, or nothing for a
/// free-form string, then ` - <description>`. Rows are partitioned by
/// `config.source`; `model` is skipped in those sections and gets its own
/// `## Model` paragraph.
///
/// Two things a `static` table cannot see, both pinned to this build's measured
/// values: the GrowthBook voice kill-switch (`feature('VOICE_MODE')` is off, so
/// `voiceEnabled` is absent from the external registry entirely), and
/// `getModelOptions()` — its success branch lists per-model descriptions this
/// crate has no source for, so `## Model` is legacy's documented fallback
/// sentence, which is what the capture carries.
pub fn prompt() -> String {
    let mut global_settings: Vec<String> = Vec::new();
    let mut project_settings: Vec<String> = Vec::new();
    for config in SUPPORTED_SETTINGS {
        if config.key == "model" {
            continue;
        }
        let mut line = format!("- {}", config.key);
        match config.options {
            Some(options) => {
                let joined = options
                    .iter()
                    .map(|option| format!("\"{option}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                line.push_str(": ");
                line.push_str(&joined);
            }
            None if config.kind == "boolean" => line.push_str(": true/false"),
            None => {}
        }
        line.push_str(" - ");
        line.push_str(config.description);
        match config.source {
            "global" => global_settings.push(line),
            _ => project_settings.push(line),
        }
    }
    format!(
        "{CONFIG_PROMPT}

  View or change Claude Code settings. Use when the user requests configuration changes, asks about current settings, or when adjusting a setting would benefit them.


## Usage
- **Get current value:** Omit the \"value\" parameter
- **Set new value:** Include the \"value\" parameter

## Configurable settings list
The following settings are available for you to change:

### Global Settings (stored in ~/.claude.json)
{}

### Project Settings (stored in settings.json)
{}

## Model
- model - Override the default model (sonnet, opus, haiku, best, or full model ID)
## Examples
- Get theme: {{ \"setting\": \"theme\" }}
- Set dark theme: {{ \"setting\": \"theme\", \"value\": \"dark\" }}
- Enable vim mode: {{ \"setting\": \"editorMode\", \"value\": \"vim\" }}
- Enable verbose: {{ \"setting\": \"verbose\", \"value\": true }}
- Change model: {{ \"setting\": \"model\", \"value\": \"opus\" }}
- Change permission mode: {{ \"setting\": \"permissions.defaultMode\", \"value\": \"plan\" }}
",
        global_settings.join("
"),
        project_settings.join("
"),
    )
}

pub fn definition() -> ToolDefinition {
    // `shouldDefer: true` (`ConfigTool.ts:86`) — carried as `defer_loading`
    // so `LocalTools::execute_tool_search` puts it in the deferred pool
    // (r113 team.rs pattern).
    let mut definition = ToolDefinition::new(
        CONFIG_TOOL_NAME,
        // Legacy advertises `prompt()`, not the `description()` getter
        // (`src/utils/api.ts:169-178`).
        prompt(),
        json!({
            "type": "object",
            "properties": {
                "setting": {"type": "string", "description": "The setting key (e.g., \"theme\", \"model\", \"permissions.defaultMode\")"},
                // `z.string().or(z.boolean()).or(z.number())` → `anyOf`, the
                // shape `zodToJsonSchema` emits for a union of primitives.
                "value": {
                    "description": "The new value. Omit to get current value.",
                    "anyOf": [{"type": "string"}, {"type": "boolean"}, {"type": "number"}]
                }
            },
            "required": ["setting"],
            "additionalProperties": false
        }),
    );
    definition.defer_loading = true;
    definition
}

/// Every key, for callers that enumerate settings (`/config` and the prompt).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn supported_keys() -> BTreeSet<String> {
    SUPPORTED_SETTINGS
        .iter()
        .map(|config| config.key.to_owned())
        .collect()
}









































































































































































































































































































































































































































































 
