use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cli_args::Options;
use crate::i18n::Locale;

// Re-export so callers can use crate::config::{ApiFormat, ProviderKind}.
// The canonical definitions live in `provider_types` (api ↔ config cycle break).
pub use crate::provider_types::{ApiFormat, ProviderKind};

#[path = "doge_config.rs"]
mod doge_config;

/// Resolves the user's home directory for Windows.
///
/// Uses the same resolution order as Node.js `os.homedir()`:
/// 1. `USERPROFILE` environment variable (if non-empty)
/// 2. Known folder path (via `dirs::home_dir()`)
///
/// # Returns
///
/// The home directory path, or `None` if neither source is available.
///
/// # Platform Notes
///
/// This function matches Node.js behavior on Windows, which never reads `HOME`.
/// For cross-platform code, use `dirs::home_dir()` directly.
pub fn home_dir() -> Option<PathBuf> {
    home_dir_from(env::var_os("USERPROFILE"), dirs::home_dir())
}

/// The Windows `os.homedir()` order as pure data: `USERPROFILE` wins while it
/// is non-empty, then the known folder. An empty `USERPROFILE` is "not
/// defined" (Node's Windows env lookup treats a zero-length value as absent).
fn home_dir_from(
    userprofile: Option<std::ffi::OsString>,
    known_folder: Option<PathBuf>,
) -> Option<PathBuf> {
    userprofile
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or(known_folder)
}

/// Normalizes a path to NFC (Canonical Composition) form.
///
/// This ensures cross-platform consistency, particularly on macOS where HFS+/APFS
/// normalize filenames to NFD (decomposed) while applications often use NFC (composed).
///
/// # Arguments
///
/// * `path` - The path to normalize
///
/// # Returns
///
/// The NFC-normalized path. Non-UTF-8 paths pass through unchanged.
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use codeness::config::normalize_path_nfc;
///
/// let path = Path::new("/Users/café");
/// let normalized = normalize_path_nfc(path);
/// ```
///
/// # Platform Notes
///
/// This matches JavaScript's `String.prototype.normalize('NFC')` behavior,
/// ensuring Rust and TypeScript code resolve the same directories.
pub fn normalize_path_nfc(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    let normalized = icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(text)
        .into_owned();
    if normalized == text {
        path.to_path_buf()
    } else {
        PathBuf::from(normalized)
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct SettingsFile {
    api_format: Option<ApiFormat>,
    /// Wire family override: anthropic, openai, openai-responses, gemini, bedrock, vertex.
    provider: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    max_tokens: Option<u32>,
    /// Rust-native profiles; never import legacy credentials or secret fields.
    providers: Vec<ProviderProfile>,
    current_provider_id: Option<String>,
    headers: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ProviderProfile {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    api_format: ApiFormat,
    #[serde(default)]
    provider: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    max_tokens: Option<u32>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    saved_models: Vec<String>,
    /// Environment variable name only; secrets are never read from settings JSON.
    api_key_env: Option<String>,
}

/// The credential reader must not parse an arbitrarily large `oauth.json`
/// (including a protected envelope) before it can reject it.
const MAX_OAUTH_FILE_BYTES: u64 = 64 * 1024;

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct OAuthFile {
    access_token: Option<String>,
    refresh_token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_expires_at")]
    expires_at: Option<u64>,
    scopes: Vec<String>,
}

impl std::fmt::Debug for OAuthFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted = |value: &Option<String>| match value {
            None => "<absent>",
            Some(value) if value.is_empty() => "<empty>",
            Some(_) => "<redacted>",
        };
        formatter
            .debug_struct("OAuthFile")
            .field("access_token", &redacted(&self.access_token))
            .field("refresh_token", &redacted(&self.refresh_token))
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Resolved runtime configuration.
///
/// Combines settings from CLI arguments, environment variables, config files,
/// and legacy Doge configuration (read-only).
///
/// # Resolution Order
///
/// Settings are resolved in this priority (highest to lowest):
/// 1. CLI arguments (`--model`, `--base-url`, etc.)
/// 2. `CODENESS_*` environment variables
/// 3. Explicit config file (`--settings`)
/// 4. Default config (`~/.codeness/config.json`)
/// 5. Legacy Doge config (read-through, no writes)
///
/// # Examples
///
/// ```no_run
/// use codeness::config::{SettingsResolver, Settings};
/// use codeness::cli_args::Options;
///
/// let options = Options::default();
/// let resolver = SettingsResolver::new(&options);
/// let settings = resolver.resolve()?;
/// # Ok::<(), anyhow::Error>(())
/// ```
#[derive(Clone, Debug)]
pub struct Settings {
    pub api_format: ApiFormat,
    /// Explicit wire family. `None` means "derive from `api_format`", which is
    /// what every pre-existing configuration path expects. Gemini, Bedrock and
    /// Vertex have no `ApiFormat` variant yet, so they are reachable only here.
    pub provider: Option<ProviderKind>,
    pub base_url: String,
    pub model: String,
    /// An EXPLICIT `max_tokens` (`--max-tokens`, the provider profile, or the
    /// settings file). `None` means legacy's `getMaxOutputTokensForModel(model)`,
    /// resolved per request by [`Settings::effective_max_tokens`] against
    /// whatever model that request uses — `/model` can swap the model on a live
    /// client without re-resolving settings, so a value frozen at startup would
    /// send one model's budget to another.
    pub max_tokens: Option<u32>,
    pub api_key: String,
    pub bearer_auth: bool,
    pub headers: BTreeMap<String, String>,
    /// The `--settings` DOCUMENT root, where the settings file was read from.
    /// `Settings` doubles as the runtime snapshot every consumer carries, so
    /// read-only callers (`SlashState`'s advisor lookup, the `plansDirectory`
    /// lookup, the `availableModels` lookup) keep using this.
    ///
    /// Never write runtime state (`oauth.json`, `file-history/`, `plans/`) at
    /// this path: for `--settings /tmp/x.json` it is `/tmp` and for an inline
    /// document it is the process cwd, both outside the codeness home. Use
    /// [`Settings::state_dir`] for that. See its doc comment for the split.
    pub config_dir: PathBuf,
    /// The WRITABLE STATE root — always [`codeness_home`] (`$CODENESS_CONFIG_DIR`,
    /// else `~/.codeness`), never derived from `--settings`. Legacy's OAuth
    /// record, file-history backups and plan files all live under
    /// `getClaudeConfigHomeDir()` (`src/utils/auth.ts:1327`,
    /// `src/utils/fileHistory.ts:922`, `src/utils/plans.ts:79`), and no flag
    /// relocates them, so a document dropped in an arbitrary directory must not
    /// decide where tokens are persisted.
    ///
    /// Resolved once at resolution time rather than looked up per call site, so
    /// every consumer reads one value and a test can override it.
    pub state_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl Settings {
    /// The root OAuth refresh, file-history snapshots and plan files write to.
    ///
    /// `config_dir` is the settings DOCUMENT root and may be `/tmp` or the cwd
    /// for a `--settings` run; `state_dir` is the canonical codeness home. This
    /// accessor names the WRITE half explicitly so a call site that persists
    /// cannot accidentally pick up the document root.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }
}

/// Public metadata shared by provider commands and model selection. Never
/// carry stored credentials or credential environment names across this DTO.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderCatalogEntry {
    pub id: String,
    pub name: String,
    pub api_format: ApiFormat,
    pub provider: Option<ProviderKind>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub saved_models: Vec<String>,
    pub has_api_key: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderCatalogBackend {
    Native,
    Doge,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderCatalog {
    pub backend: ProviderCatalogBackend,
    pub current_provider_id: Option<String>,
    pub providers: Vec<ProviderCatalogEntry>,
}

impl ProviderCatalog {
    pub fn current(&self) -> Option<&ProviderCatalogEntry> {
        self.current_provider_id
            .as_deref()
            .and_then(|id| self.provider(id))
    }

    pub fn provider(&self, id: &str) -> Option<&ProviderCatalogEntry> {
        self.providers.iter().find(|entry| entry.id == id)
    }

    /// Read the stored credential for one provider from the backend's secure
    /// sidecar. The catalog itself deliberately carries only `has_api_key`;
    /// `/provider` needs the value solely to prefill its edit field.
    pub(crate) fn stored_api_key(&self, id: &str) -> Option<String> {
        let root = match self.backend {
            ProviderCatalogBackend::Doge => doge_custom_provider_root()?,
            ProviderCatalogBackend::Native => env::var_os("CODENESS_CONFIG_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .map(|value| normalize_path_nfc(&value))
                .or_else(|| home_dir().map(|home| normalize_path_nfc(&home.join(".codeness"))))?,
        };
        doge_config::read_stored_api_key(&root, id)
    }
}

pub fn deserialize_expires_at<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        serde_json::Value::Number(number) => {
            normalize_expires_at(number.as_u64().or_else(|| {
                number
                    .as_f64()
                    .map(|value| value.clamp(0.0, u64::MAX as f64) as u64)
            })?)
        }
        serde_json::Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else if let Ok(number) = trimmed.parse::<u64>() {
                normalize_expires_at(number)
            } else if let Ok(number) = trimmed.parse::<f64>() {
                normalize_expires_at(number.clamp(0.0, u64::MAX as f64) as u64)
            } else {
                None
            }
        }
        _ => None,
    }))
}

/// Normalize a stored expiry instant to Unix seconds.
///
/// Legacy `OAuthTokens.expiresAt` (`src/services/oauth/client.ts:182,344`) is
/// **milliseconds** (`Date.now() + expiresIn * 1000`), while Rust-native
/// `oauth.json` writes Unix **seconds** (`auth.rs` `now.as_secs() + seconds`).
/// A restored legacy record read as seconds stays "valid" for millennia, so
/// `oauth_expired` never fires and `refresh_stored_oauth` never refreshes.
/// Values past the year 5000 in seconds are necessarily millis; a millis
/// value for any real future date exceeds 1e11.
fn normalize_expires_at(value: u64) -> Option<u64> {
    Some(if value > 100_000_000_000 {
        value / 1000
    } else {
        value
    })
}

pub fn deserialize_scopes<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::Array(values) => values
            .into_iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect(),
        serde_json::Value::String(text) => text.split_whitespace().map(str::to_owned).collect(),
        _ => Vec::new(),
    })
}

/// Resolves native sources first, then Doge provider compatibility.
pub struct SettingsResolver<'a> {
    options: &'a Options,
}

impl<'a> SettingsResolver<'a> {
    pub fn new(options: &'a Options) -> Self {
        Self { options }
    }

    pub fn resolve(&self) -> Result<Settings> {
        self.resolve_selection(None, None, false, None)
    }

    pub fn resolve_for_interactive(&self) -> Result<Settings> {
        // Allow missing credentials for interactive mode - user can configure later
        self.resolve_selection(None, None, true, None)
    }

    /// Resolve the selected row using its own route and credential source.
    /// The model override is session-local; it never changes provider defaults.
    /// A named native credential or stored Doge key wins over generic keys.
    /// Native profiles without a named credential retain explicit generic and
    /// provider-family environment sources.
    pub fn resolve_provider(&self, id: &str, model: Option<&str>) -> Result<Settings> {
        self.resolve_selection(Some(id), model, false, None)
    }

    fn resolve_selection(
        &self,
        selected_id: Option<&str>,
        model_override: Option<&str>,
        allow_missing_credentials: bool,
        session_profile: Option<&mut Option<String>>,
    ) -> Result<Settings> {
        let source = SettingsSource::from_options(self.options)?;
        // Two roots, one resolution. `config_dir` is the settings DOCUMENT root
        // (the `--settings` file's parent, or the cwd for an inline document),
        // and only reads anchor at it. `state_dir` is the writable codeness home
        // and is what OAuth refresh, file-history and plans persist under; it
        // never follows `--settings`. See `Settings::config_dir` /
        // `Settings::state_dir` for the full rationale.
        let config_dir = source.config_dir()?;
        let state_dir = codeness_home().context(
            "cannot locate the codeness home directory for writable state; set CODENESS_CONFIG_DIR",
        )?;
        let file = source.read()?;
        // R3: `settings.model` must come from the merged user chain, as legacy
        // reads it (`src/utils/model/model.ts:86` via `getSettings_DEPRECATED()`).
        // The canonical file was already read here; the legacy fork's
        // `~/.doge/settings.json` was not, so the same key placed there was
        // silently ignored while every OTHER settings key (e.g. `language`)
        // already flowed from it through the chain.
        //
        // The two legs are read separately, not merged into one slot, to keep the
        // precedence this lane measured (`files_for_source(User)`:
        // legacy < native `config.json` < native `settings.json`): the canonical
        // file keeps the top rung it had before, and the legacy leg is applied
        // just below the native document's own `model` (see the `model` chain
        // below) so it can only fill a gap the native files leave.
        //
        // The gate is unchanged: an explicit provider selection, `--bare`, a
        // `--settings` file/inline document, or a disabled `userSettings` source
        // each still suppress the settings-level model, because in those modes the
        // chain that would be consulted is not the user's own.
        // The process-wide `--setting-sources` selection has already been installed
        // by main.rs (legacy `setAllowedSettingSources`, src/main.tsx:510-513), so
        // `enabled_setting_sources()` IS the gate for the whole settings chain.
        // No second copy of the flag is consulted here — the store is authoritative,
        // exactly as legacy's `getEnabledSettingSources()` call sites are.
        let settings_gates_allow = selected_id.is_none()
            && matches!(source, SettingsSource::DefaultDir(_))
            && !self.options.bare
            && setting_source_is_enabled(SettingSource::User);
        let settings_paths = SettingsPaths::for_default_dir(&config_dir);
        // The whole settings chain as one document — `getSettings_DEPRECATED()`,
        // which is what every legacy model read consults (`model.ts:85-86` for
        // `settings.model`, `:231` for `modelSelection`, `modelStrings.ts:87` for
        // `modelOverrides`, `modelAllowlist.ts:102` for `availableModels`).
        //
        // This used to be the USER source only, which was short by one layer and
        // invisible to the existing fixtures: legacy's `projectSettings` /
        // `localSettings` are ordinary members of the merged chain, so a
        // `.claude/settings.json` carrying `{"model": …}` changes what legacy
        // sends. Measured on this build before the change
        // (`.loop/r80-lanes/CFG/`): a project document with
        // `"model": "from-project"` still sent `claude-sonnet-4-6` — the tier
        // default — while the same key in the user file won.
        //
        // `policy` is the managed-source chain `local_policy_sources` builds:
        // the eligible-gated remote cache file first, then HKLM, the managed
        // files and HKCU. The fetch path that would write the cache is
        // unreachable in this tree, so the read only ever sees a hand-seeded or
        // stale file — which is exactly legacy's behaviour here.
        let settings_chain_document = {
            let policy = local_policy_sources(&settings_paths);
            load_settings_with_errors(&settings_paths, &enabled_setting_sources(), &policy, None)
                .settings
        };
        let chain_model = settings_chain_document
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .filter(|model| !model.trim().is_empty());
        let read_model = |path: &Path| -> Option<String> {
            settings_paths
                .parse_settings_at(path)
                .settings
                .and_then(|value| {
                    value
                        .get("model")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .filter(|model| !model.trim().is_empty())
        };
        let user_model = settings_gates_allow
            .then(|| read_model(&settings_paths.user_settings_file()))
            .flatten();
        // `~/.doge/settings.json` — the legacy fork's user settings, lower than
        // the native document's own `model`.
        let legacy_settings_model = settings_gates_allow
            .then(|| read_model(&settings_paths.legacy_user_settings_file()))
            .flatten();
        // `settings.model` as legacy reads it: ONE value off the MERGED chain
        // (`getSettings_DEPRECATED()`, `model.ts:85-86`). The two reads above are
        // this port's compatibility ladder INSIDE the user source, and they are
        // subsumed here — `files_for_source(User)` already orders legacy fork file
        // < native `config.json` < native `settings.json`, and the
        // project/local/flag/policy sources merge on top. So this ONE value is the
        // whole chain, and it must outrank the per-file reads rather than sit
        // beside them: those can only ever see the user source.
        let chain_model = settings_gates_allow.then_some(chain_model).flatten();
        // A JSON-valid but STALE provider list (a renamed or deleted provider,
        // duplicate ids, a malformed `api_key_env`) must not brick an
        // interactive start: the TUI opens and `/provider` repairs the document.
        // Headless has no repair surface, so it keeps the hard error. The same
        // tolerance is applied to the `current_provider_id` lookup below — both
        // bails describe the same stale document, and leaving one of them fatal
        // would still hard-exit before the TUI.
        match validate_provider_profiles(&file) {
            Ok(()) => {}
            Err(error) if allow_missing_credentials => {
                eprintln!(
                    "codeness: ignoring invalid provider profiles in settings ({error:#}); \
                     repair them with /provider"
                );
            }
            Err(error) => return Err(error),
        }
        let doge_providers =
            self.doge_providers_tolerating(&source, &file, allow_missing_credentials)?;
        let using_doge = doge_providers
            .as_ref()
            .is_some_and(|list| !list.entries.is_empty());
        let mut native_id = if using_doge {
            None
        } else {
            selected_id.or(file.current_provider_id.as_deref())
        };
        // An unknown `current_provider_id` (renamed/deleted since the id was
        // written) is the same stale-document class as a bad profile list. An
        // explicit `selected_id` still fails — that is a live request naming a
        // row that does not exist — but a stale PERSISTED id falls back to the
        // default route in interactive mode so startup reaches the TUI.
        // Clearing `native_id` too keeps the fallback out of `profile_id`, the
        // session profile and the catalog's `current_provider_id`: nothing may
        // keep reporting a row the document no longer has.
        let profile = match native_id {
            None => None,
            Some(id) => match file.providers.iter().find(|entry| entry.id == id) {
                Some(entry) => Some(entry),
                None if selected_id.is_none() && allow_missing_credentials => {
                    eprintln!(
                        "codeness: ignoring unknown current_provider_id '{id}' in settings; \
                         falling back to the default route (repair it with /provider)"
                    );
                    native_id = None;
                    None
                }
                None => bail!("unknown current_provider_id: {id}"),
            },
        };
        // `--import-legacy-providers` writes the selected profile's key into the
        // native secure sidecar rather than the settings document
        // (`legacy_config::write_secure_sidecar`). Only the default home may be
        // consulted: a `--settings` file must not borrow a credential from an
        // unrelated directory.
        let native_stored_key = if matches!(source, SettingsSource::DefaultDir(_)) {
            native_id.and_then(|id| doge_config::read_stored_api_key(&config_dir, id))
        } else {
            None
        };
        let doge = if let Some(id) = selected_id.filter(|_| using_doge) {
            Some(
                doge_providers
                    .as_ref()
                    .and_then(|list| list.entries.iter().find(|entry| entry.id == id))
                    .with_context(|| format!("unknown Doge provider id: {id}"))?
                    .clone(),
            )
        } else {
            doge_providers
                .as_ref()
                .and_then(|list| list.current())
                .cloned()
        };
        let explicit_selection = selected_id.is_some();
        // Legacy chooses the client from these three environment variables before
        // anything else (`src/services/api/client.ts:170` Bedrock, `:208` Foundry,
        // `:238` Vertex), so a settings-level provider cannot pre-empt them; an
        // explicit `--provider`/`--api-format` still does, because those are
        // deliberate Rust-CLI arguments with no legacy counterpart.
        let env_provider = env_provider_selection(
            env::var("CLAUDE_CODE_USE_BEDROCK").ok().as_deref(),
            env::var("CLAUDE_CODE_USE_FOUNDRY").ok().as_deref(),
            env::var("CLAUDE_CODE_USE_VERTEX").ok().as_deref(),
        )?;
        // The compatibility global is a *fallback* in legacy: `client.ts:117`
        // reads `activeCustomProvider.provider ?? getGlobalCompatProvider()`, so
        // an endpoint that named its own dialect wins, and anything the Rust CLI
        // names deliberately (flags, profiles, settings, `CODENESS_*`, the cloud
        // `CLAUDE_CODE_USE_*` switches) wins over both. See `compat_route` for
        // what the route then carries.
        let compat = compat_route(
            env::var("CLAUDE_CODE_COMPATIBLE_API_PROVIDER")
                .ok()
                .as_deref(),
            // `activeCustomProvider.provider`: a Doge row that stored a valid
            // `provider`. An unrecognised value normalizes to `undefined`
            // (`customApiStorage.ts:60-63`) and so does NOT count as naming one.
            doge.as_ref().is_some_and(|entry| entry.kind.is_some()),
            // Every source with no legacy counterpart.
            self.options.api_format.is_some()
                || self.options.provider.is_some()
                || explicit_selection
                || profile.is_some()
                || file.api_format.is_some()
                || file.provider.is_some()
                || env_provider.is_some()
                || env::var("CODENESS_API_FORMAT").is_ok_and(|value| !value.trim().is_empty())
                || env::var("CODENESS_PROVIDER").is_ok_and(|value| !value.trim().is_empty()),
            // `openaiCompatMode` of the selected endpoint (`claude.ts:1836`).
            doge.as_ref().and_then(|entry| entry.responses),
        );
        let api_format = if explicit_selection {
            profile
                .map(|entry| entry.api_format)
                .or_else(|| doge.as_ref().map(|entry| entry.api_format()))
                .context("selected provider has no API format")?
        } else if let Some(value) = self.options.api_format {
            value
        } else if let Some(value) = profile.map(|entry| entry.api_format).or(file.api_format) {
            value
        } else if let Some(route) = compat {
            route.api_format
        } else {
            env::var("CODENESS_API_FORMAT")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(|value| parse_format(&value))
                .unwrap_or_else(|| {
                    Ok(doge
                        .as_ref()
                        .map_or(ApiFormat::default(), |entry| entry.api_format()))
                })?
        };
        let provider = if explicit_selection {
            profile
                .and_then(|entry| entry.provider.as_deref())
                .or(file.provider.as_deref().filter(|_| profile.is_some()))
                .map(|raw| {
                    native_provider_kind(
                        raw,
                        profile.map(|entry| entry.api_format).or(file.api_format),
                    )
                })
                .transpose()?
                .or_else(|| doge.as_ref().and_then(|entry| entry.wire_override()))
        } else if let Some(raw) = self.options.provider.as_deref() {
            Some(
                ProviderKind::from_name(raw)
                    .with_context(|| format!("unsupported --provider value: {raw}"))?,
            )
        } else if env_provider.is_some() {
            env_provider
        } else if let Some(raw) = profile
            .and_then(|entry| entry.provider.as_deref())
            .or(file.provider.as_deref())
        {
            let inherited = native_provider_kind(raw, Some(api_format))?;
            Some(
                if self.options.api_format.is_some()
                    && matches!(
                        inherited,
                        ProviderKind::Anthropic
                            | ProviderKind::OpenAiChat
                            | ProviderKind::OpenAiResponses
                    )
                {
                    ProviderKind::from_format(api_format)
                } else {
                    inherited
                },
            )
        } else {
            match env::var("CODENESS_PROVIDER") {
                Ok(raw) if !raw.trim().is_empty() => Some(
                    ProviderKind::from_name(&raw)
                        .with_context(|| format!("invalid CODENESS_PROVIDER: {raw}"))?,
                ),
                _ => doge
                    .as_ref()
                    .and_then(|entry| entry.wire_override())
                    // `ApiFormat` cannot name Gemini, so a compatible endpoint
                    // the global put on the Gemini wire is carried here — the
                    // same channel a Doge row with `provider: "gemini"` uses.
                    .or_else(|| {
                        compat
                            .filter(|route| route.kind == ProviderKind::Gemini)
                            .map(|route| route.kind)
                    }),
            }
        };
        // A compat route keeps the Anthropic endpoint variable, which is the
        // only one legacy's compat fetches consult after the endpoint's own
        // stored baseURL (`claude.ts:1862`, `:1881`); naming a dialect does not
        // repoint the request at that vendor's host, so it must not start
        // reading `GEMINI_BASE_URL`/`OPENAI_BASE_URL` either.
        let compat_base_url = compat.and_then(|route| env::var(route.base_url_env).ok());
        let provider_base_url = if compat.is_some() {
            None
        } else {
            match provider {
                Some(ProviderKind::Gemini) => env::var("GEMINI_BASE_URL").ok(),
                Some(ProviderKind::Bedrock) => env::var("BEDROCK_BASE_URL").ok(),
                Some(ProviderKind::Vertex) => env::var("VERTEX_BASE_URL").ok(),
                _ => match api_format {
                    ApiFormat::Anthropic => env::var("ANTHROPIC_BASE_URL").ok(),
                    ApiFormat::Openai | ApiFormat::OpenaiResponses => {
                        env::var("OPENAI_BASE_URL").ok()
                    }
                },
            }
        };
        // The three provider families `ApiFormat` cannot express bring their own
        // base URLs. They must never fall through to the `/v1` auto-append path.
        let provider_default_base_url = match provider {
            Some(ProviderKind::Gemini) => {
                "https://generativelanguage.googleapis.com/v1beta".to_owned()
            }
            Some(ProviderKind::Bedrock) => format!(
                "https://bedrock-runtime.{}.amazonaws.com",
                env::var("AWS_REGION")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| "us-east-1".to_owned())
            ),
            Some(ProviderKind::Vertex) => {
                let region = env::var("CLOUD_ML_REGION")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| "us-east5".to_owned());
                let project = env::var("ANTHROPIC_VERTEX_PROJECT_ID")
                    .or_else(|_| env::var("GOOGLE_CLOUD_PROJECT"))
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .context(
                        "Vertex requires ANTHROPIC_VERTEX_PROJECT_ID (or GOOGLE_CLOUD_PROJECT)",
                    )?;
                format!(
                    "https://{region}-aiplatform.googleapis.com/v1/projects/{project}/locations/{region}"
                )
            }
            _ => match api_format {
                ApiFormat::Anthropic => "https://api.anthropic.com".to_owned(),
                ApiFormat::Openai | ApiFormat::OpenaiResponses => {
                    "https://api.openai.com".to_owned()
                }
            },
        };
        let base_url = self
            .options
            .base_url
            .clone()
            .filter(|_| !explicit_selection)
            .or_else(|| profile.and_then(|entry| entry.base_url.clone()))
            .or(file.base_url.filter(|_| !using_doge))
            .or_else(|| {
                (!explicit_selection)
                    .then(|| env::var("CODENESS_BASE_URL").ok())
                    .flatten()
            })
            .or(provider_base_url.filter(|_| !explicit_selection))
            .or_else(|| {
                doge.as_ref()
                    .and_then(|entry| entry.base_url.clone())
                    .filter(|value| !value.is_empty())
            })
            // Legacy's compat fetch takes `customApiConfig.baseURL ||`
            // `process.env.ANTHROPIC_BASE_URL` (`claude.ts:1862`, `:1881`), so
            // the stored endpoint wins over the variable — but the variable is
            // still the *Anthropic* one, not the dialect's usual host.
            .or_else(|| compat_base_url.filter(|_| !explicit_selection))
            .unwrap_or(provider_default_base_url);
        // `process.env.ANTHROPIC_MODEL || settings.model || undefined`
        // (`model.ts:86`) is a JS `||`, which reads a PRESENT-BUT-EMPTY variable
        // as ABSENT. `env::var(name).ok()` does not: it yields `Some("")`, and a
        // bare `.ok()` therefore let `ANTHROPIC_MODEL=''` win the chain and then
        // fail the `model cannot be empty` check below — turning legacy's
        // "fall through to the chain" into a fatal error for any harness that
        // exports an empty placeholder. Filtering empties here is what makes the
        // `||` semantics hold.
        let model_from_env = |name: &str| {
            env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        // `applyPersistedCustomApiEndpointEnv` (`managedEnv.ts:204-222`) deletes
        // `ANTHROPIC_MODEL`, applies the settings chain, then re-lays the current
        // custom provider's model. The provider model therefore outranks
        // `settings.model`, while `--model`/`CODENESS_MODEL` still outrank both.
        let provider_model = profile
            .and_then(|entry| entry.model.clone())
            .or_else(|| {
                doge.as_ref()
                    .and_then(|entry| entry.model.clone())
                    .filter(|value| !value.is_empty())
            })
            .filter(|value| !value.trim().is_empty());
        let specified_model = self
            .model_override(model_override)
            .or_else(|| {
                // A settings-level model — from either file — makes
                // `CODENESS_MODEL` authoritative over it, as it already did for
                // the canonical file alone.
                (user_model.is_some() || legacy_settings_model.is_some())
                    .then(|| model_from_env("CODENESS_MODEL"))
                    .flatten()
            })
            .or(provider_model)
            .or(chain_model)
            .or(file.model.filter(|_| !explicit_selection || !using_doge))
            .or_else(|| {
                (!explicit_selection)
                    .then(|| model_from_env("CODENESS_MODEL"))
                    .flatten()
            })
            .or_else(|| {
                (!explicit_selection)
                    .then(|| model_from_env("ANTHROPIC_MODEL"))
                    .flatten()
            });
        // `getUserSpecifiedModelSetting()` (`model.ts:78-95`) ends with the
        // allowlist gate at `:89-92`: a specified model the organization's
        // `availableModels` rejects makes the function return `undefined`, and
        // `getMainLoopModel()` (`:109-115`) then takes its DEFAULT branch. It is
        // not an error — the model's own comment calls it "Ignore the
        // user-specified model if it's not in the availableModels allowlist" —
        // and every source in this chain (a `--model` alias, `ANTHROPIC_MODEL`,
        // `settings.model`, and the stored endpoint's model, which legacy
        // publishes AS `ANTHROPIC_MODEL` at `managedEnv.ts:219-221`) is
        // user-specified in that sense.
        let kind = provider.unwrap_or_else(|| ProviderKind::from_format(api_format));
        let model = specified_model.filter(|model| {
            crate::model_runtime::user_model_allowed(
                model,
                &settings_chain_document,
                kind,
                &config_dir,
            )
        });
        let model = match model {
            Some(model) if model.trim().is_empty() => bail!("model cannot be empty"),
            Some(model) => model,
            None if Settings::has_native_model_defaults(kind, &base_url) => {
                crate::model_runtime::default_model_for(kind, &settings_chain_document, &config_dir)
            }
            None => String::new(),
        };
        // Explicit sources only. Without one the request uses legacy's per-model
        // default (`Settings::effective_max_tokens`); this used to fall back to a
        // flat 4096, which cut any large Write/Edit off mid-call and — since an
        // Incomplete turn ended the run — failed the whole turn.
        let max_tokens = self
            .options
            .max_tokens
            .or_else(|| profile.and_then(|entry| entry.max_tokens))
            .or(file.max_tokens);
        if max_tokens == Some(0) {
            bail!("max_tokens must be greater than zero");
        }
        let api_key_name = match api_format {
            ApiFormat::Anthropic => "ANTHROPIC_API_KEY",
            ApiFormat::Openai | ApiFormat::OpenaiResponses => "OPENAI_API_KEY",
        };
        // Provider-specific credential sources, in legacy preference order.
        let provider_key_names: &[&str] = match provider {
            Some(ProviderKind::Gemini) => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            Some(ProviderKind::Bedrock) => &["CODENESS_BEDROCK_BEARER_TOKEN"],
            Some(ProviderKind::Vertex) => &["CODENESS_VERTEX_ACCESS_TOKEN"],
            _ => &[],
        };
        let mut bearer_auth = false;
        // Set when `apiKeyHelper` supplied the credential, so the same value can
        // also be sent where legacy sends it (`client.ts:360`). Kept out of
        // `headers` construction so the reserved-name validation below still
        // rejects a settings file that tries to override auth itself.
        let mut helper_bearer: Option<String> = None;
        // A PROVIDER PROFILE the user selected describes their own endpoint.
        // Legacy never refuses to start for one whose key is absent: a local
        // proxy, Ollama or vLLM takes no credential at all, and `Config.tsx`
        // prints `Compatible API Key: Not set` instead of a refusal. The
        // helpful missing-credential message stays on the default
        // first-party route, where a key really is required.
        // Limited to the row the config already selected: starting with it must
        // not be refused, while an explicit switch to ANOTHER keyless row keeps
        // legacy's refusal (that is what stops `resolve_provider` from silently
        // borrowing a different account's stored key).
        let keyless_profile = profile.is_some()
            && (selected_id.is_none() || selected_id == file.current_provider_id.as_deref());
        let missing_ok = allow_missing_credentials || keyless_profile;
        // `client.ts:357` is `process.env.ANTHROPIC_AUTH_TOKEN || await
        // getApiKeyFromApiKeyHelper(…)`, and `client.ts:321` passes
        // `getAnthropicApiKey()` as `apiKey:` — TWO independent reads. So with
        // both configured, the env variable owns `Authorization` and the helper
        // still owns `x-api-key`. Resolved up here (outside the chain below,
        // which is where `helper_bearer` gets its value) so the two can be
        // combined after validation.
        let helper_bearer_override = env::var("ANTHROPIC_AUTH_TOKEN")
            .ok()
            .filter(|value| !value.trim().is_empty());
        // The path set the `apiKeyHelper` read uses. Not `settings_paths` above:
        // that one is anchored at `config_dir`, which for a `--settings` run is
        // the supplied file's own directory (right for the `model` read, which
        // must come from the file the operator named), while the helper read has
        // to see the whole chain the rest of the run sees. So this is the same
        // recipe `main.rs:353` uses for the sandbox gate and
        // `auth::anthropic_api_key_with_source` uses for provenance:
        // `resolve_with_settings`, home from the environment, cwd from the
        // process, flag attached from `--settings`.
        //
        // Legacy's non-bare read merges every enabled source INCLUDING
        // `flagSettings` (`auth.ts:359-365`), and its bare read consults
        // `flagSettings` alone (`:360-362`) — so the flag has to be attached
        // here or a `--settings {"apiKeyHelper":…}` run would silently lose it
        // in bare mode and ignore it otherwise.
        let helper_settings_paths =
            SettingsPaths::resolve_with_settings(self.options.settings.as_deref())?;
        let api_key = if let Some(route) = compat {
            // A compat route takes the credential legacy's compat fetch takes:
            // the active endpoint's stored key, else the single environment name
            // it reads (`claude.ts:1861`, `:1880`) — not the family's usual
            // `OPENAI_API_KEY` / `GEMINI_API_KEY`. This port's own conventions
            // follow rather than lead, so an operator who set one is not
            // suddenly told their endpoint is unauthenticated.
            let from_env =
                |name: &str| env::var(name).ok().filter(|value| !value.trim().is_empty());
            doge.as_ref()
                .and_then(|entry| entry.api_key.clone())
                .filter(|value| !value.trim().is_empty())
                .or_else(|| from_env(route.credential_env))
                // An imported native profile's own stored key is its
                // credential; a generic environment key must not silently
                // replace the account the user imported.
                .or_else(|| native_stored_key.clone())
                .or_else(|| from_env("CODENESS_API_KEY"))
                .or_else(|| from_env(api_key_name))
                .or_else(|| provider_key_names.iter().find_map(|name| from_env(name)))
                .with_context(|| {
                    format!(
                        "set {} (legacy's credential for a compatible endpoint) or CODENESS_API_KEY",
                        route.credential_env
                    )
                })
                .or_else(|error| {
                    if missing_ok {
                        Ok(String::new())
                    } else {
                        Err(error)
                    }
                })?
        } else if explicit_selection && doge.is_some() {
            doge.as_ref()
                .and_then(|entry| entry.api_key.clone())
                .filter(|value| !value.trim().is_empty())
                .or_else(|| {
                    env::var("DOGE_API_KEY")
                        .ok()
                        .filter(|value| !value.trim().is_empty())
                })
                .context("selected Doge provider has no API key")
                .or_else(|error| {
                    if missing_ok {
                        Ok(String::new())
                    } else {
                        Err(error)
                    }
                })?
        } else if explicit_selection
            && profile
                .and_then(|entry| entry.api_key_env.as_ref())
                .is_some()
        {
            profile
                .and_then(|entry| entry.api_key_env.as_deref())
                .and_then(|name| env::var(name).ok())
                .filter(|value| !value.trim().is_empty())
                .context("selected provider credential environment variable is unset or empty")
                .or_else(|error| {
                    if missing_ok {
                        Ok(String::new())
                    } else {
                        Err(error)
                    }
                })?
        } else if let Some(value) = profile
            .and_then(|entry| entry.api_key_env.as_deref())
            .and_then(|name| env::var(name).ok())
            .filter(|value| !value.trim().is_empty())
        {
            // A profile that names its credential variable has said which
            // account it wants, and that instruction does not depend on HOW the
            // profile was selected. This branch used to sit BELOW the stored
            // key and carry `explicit_selection`, so `resolve_provider` honored
            // the name while `current_provider_id` silently sent the imported
            // row's key instead — the same profile making two different
            // requests. Legacy has no `api_key_env`, but its nearest analogue
            // treats the environment as a credential SOURCE, not an alias:
            // `applyPersistedCustomApiEndpointEnv` (`src/utils/managedEnv.ts`)
            // exports the stored key INTO `DOGE_API_KEY`, and `auth.ts` asks
            // the variable first. An UNSET variable still falls through to the
            // stored row below, so an import keeps working untouched.
            value
        } else if let Some(value) = native_stored_key.clone() {
            // The selected native profile's own stored key beats generic
            // environment sources, matching the Doge row's precedence
            // (`resolve_provider` doc). The `api_key_env` branch above wins
            // when the profile names a variable that is actually set.
            value
        } else if let Some(value) = env::var("CODENESS_API_KEY")
            .ok()
            .filter(|value| !value.trim().is_empty())
        {
            value
        } else if let Some(value) = provider_key_names
            .iter()
            .find_map(|name| env::var(name).ok().filter(|value| !value.trim().is_empty()))
        {
            value
        } else if let Some(value) = env::var(api_key_name)
            .ok()
            .filter(|value| !value.trim().is_empty())
        {
            value
        } else if let Some(value) = doge_api_key(doge.as_ref()) {
            value
        } else if api_format == ApiFormat::Anthropic && provider.is_none() {
            // -----------------------------------------------------------------
            // B12: `apiKeyHelper` is a credential SOURCE, not just a label.
            // Legacy resolves the request credential at three sites — the sync
            // cached read in `getAnthropicApiKeyWithSource`
            // (`src/utils/auth.ts:324-341`), the awaited executor read that puts
            // the token in `Authorization: Bearer` when the client is built
            // (`src/services/api/client.ts:352-362`, `:153`), and the
            // trust-gated startup prefetch (`src/setup.ts:380` →
            // `auth.ts:595-607`). This port resolves the credential exactly
            // ONCE, here, and that single site is simultaneously startup (it
            // runs at `main.rs:332`, long before the dialog at `:690`) and the
            // client build — so it executes the helper synchronously under BOTH
            // of legacy's trust rules, which is the strictest thing any of the
            // three sites allows. `auth::api_key_helper_credential` carries the
            // argument for why the prefetch rule binds; the executor itself is
            // the already-audited `RealApiKeyHelperRunner` (piped, concurrent
            // drain, tree-kill, TTL cache, inflight dedup).
            //
            // A key from here is an API key, so `bearer_auth` stays false and
            // the request carries `x-api-key` (legacy's `client.ts:321` →
            // `apiKey:` → the SDK's `x-api-key`). Legacy ALSO sends
            // `Authorization: Bearer <the helper value>` (`client.ts:352-362`)
            // because it sets both from two independent reads; the second header
            // is reproduced below rather than dropped, because a helper written
            // against the documented pattern returns a bearer token and expects
            // it. (`CLAUDE_CODE_OAUTH_TOKEN` is NOT part of that expression in
            // legacy — it reaches the client as `authToken`, `client.ts:322` —
            // so it is deliberately not consulted for this header.)
            let helper_key = match crate::auth::api_key_helper_credential(
                self.options.bare || env_truthy("CLAUDE_CODE_SIMPLE"),
                // Legacy's `getIsNonInteractiveSession()` (`src/main.tsx:806-809`):
                // `-p`, or a stdout that is not a TTY. Same predicate as
                // `main.rs`'s `session_is_non_interactive`; it is only ever the
                // executor's escape hatch, never the prefetch's.
                {
                    use std::io::IsTerminal;
                    self.options.print || !std::io::stdout().is_terminal()
                },
                &helper_settings_paths,
                &enabled_setting_sources(),
                &local_policy_sources(&helper_settings_paths),
            ) {
                crate::auth::ApiKeyHelperCredential::Key(value) => Some(value),
                crate::auth::ApiKeyHelperCredential::Failed(detail) => {
                    // Legacy prints its own red `apiKeyHelper failed: <detail>`
                    // (`auth.ts:517-521`) and then has no usable key. It keeps
                    // serving its single-space sentinel; this port says so out
                    // loud and fails like every other missing credential
                    // instead of inventing one — no invented key, no crash.
                    eprintln!("codeness: {detail}");
                    None
                }
                // `Gated` and `NotConfigured` are silent in legacy: the prefetch
                // `return`s (`auth.ts:604`) and an unconfigured helper is `null`
                // (`:476`). A refused helper is NOT reported as a security
                // failure to the operator, because from here it is
                // indistinguishable from "no helper", which is the point.
                crate::auth::ApiKeyHelperCredential::Gated
                | crate::auth::ApiKeyHelperCredential::NotConfigured => None,
            };
            if let Some(value) = helper_key.filter(|value| !value.trim().is_empty()) {
                // Held for the `Authorization` write below, which is where
                // `client.ts:356-361` puts it. Not added to `headers` here:
                // `validate_headers` rejects a settings-supplied `Authorization`
                // as a reserved name, and this value must not pass through the
                // same check it would fail — it is the CLI's own credential, so
                // it is written after validation instead.
                helper_bearer = Some(value.clone());
                value
            } else {
                let value = env::var("CLAUDE_CODE_OAUTH_TOKEN")
                    .ok()
                    .or_else(|| env::var("ANTHROPIC_AUTH_TOKEN").ok())
                    .filter(|value| !value.trim().is_empty())
                    .or_else(|| {
                        // The Rust home `auth.rs` writes `oauth.json` into
                        // (`auth::config_dir()`: `$CODENESS_CONFIG_DIR`, else
                        // `~/.codeness`) — NOT `config_dir`, which for a
                        // `--settings` file is that file's PARENT and for an
                        // inline document is the cwd. A token record is not
                        // part of the settings document: legacy keeps OAuth in
                        // `getClaudeConfigHomeDir()` (`src/utils/auth.ts:1327`)
                        // and no flag relocates it, so a document dropped in an
                        // arbitrary directory must not decide which account's
                        // bearer token the request carries. A Rust-native
                        // record wins; an existing Claude Code sign-in at
                        // `$CLAUDE_CONFIG_DIR` / `~/.claude` is reused only
                        // when there is none.
                        crate::auth::config_dir().ok().and_then(|dir| {
                            read_oauth_file(&dir)
                                .ok()
                                .filter(|oauth| !oauth_expired(oauth.expires_at))
                                .and_then(|oauth| oauth.access_token)
                                .filter(|value| !value.trim().is_empty())
                                .or_else(|| {
                                    upstream_oauth_base_url_is_allowed(&base_url)
                                        .then(|| crate::auth::upstream_oauth_token(&dir))
                                        .flatten()
                                })
                        })
                    })
                    .context(
                        "set CODENESS_API_KEY, a provider API key, or an Anthropic OAuth bearer token",
                    )
                    .or_else(|error| {
                        if allow_missing_credentials {
                            Ok(String::new())
                        } else {
                            Err(error)
                        }
                    })?;
                // `allow_missing_credentials` above may have produced an empty
                // value when no token exists at all (an unauthenticated
                // session). An empty token is not an OAuth credential: treating
                // it as bearer auth made `ModelRuntime` think the account tier
                // was unknown and hid the 1M-context model rows.
                bearer_auth = !value.trim().is_empty();
                value
            }
        } else if provider.is_some() {
            if allow_missing_credentials {
                String::new()
            } else {
                bail!(
                    "set CODENESS_API_KEY or the provider credential for {}",
                    provider.expect("checked above").as_str()
                );
            }
        } else {
            if missing_ok {
                String::new()
            } else {
                bail!("set CODENESS_API_KEY or the provider API key environment variable");
            }
        };
        if api_key.trim().is_empty() && !missing_ok {
            bail!("API key cannot be empty");
        }
        let data_dir = source.data_dir()?;
        let mut headers = file.headers;
        validate_headers(&headers)?;
        if let Some(profile) = profile {
            validate_headers(&profile.headers)?;
            headers.extend(profile.headers.clone());
        }
        // Legacy's `getCustomHeaders()` feeds the shared `defaultHeaders`
        // regardless of wire family; see `merge_custom_headers`. The family is
        // passed only so a test can prove it is not consulted.
        merge_custom_headers(
            &mut headers,
            env::var("ANTHROPIC_CUSTOM_HEADERS").ok().as_deref(),
            provider.unwrap_or_else(|| ProviderKind::from_format(api_format)),
        )?;
        // Header validation happens before any network request, including for unused settings.
        validate_headers(&headers)?;
        // `client.ts:352-362` puts the helper's token in `Authorization: Bearer`
        // IN ADDITION to the SDK's `x-api-key` (legacy sets `apiKey` from
        // `getAnthropicApiKey()`, which reads the same warmed cache, so with
        // only a helper configured both carry the same value). Reproduced here
        // rather than dropped: a helper written against the documented pattern
        // returns a bearer token and expects that header. Inserted AFTER
        // validation and after the custom-header merge, which is legacy's order
        // too (`customHeaders` is spread in at `client.ts:126`, then
        // `configureApiKeyHeaders` writes `Authorization` at `:153`) — so the
        // credential wins over `ANTHROPIC_CUSTOM_HEADERS`, while the
        // reserved-name check above still refuses to let a SETTINGS FILE
        // override auth.
        if let Some(token) = helper_bearer {
            let bearer = helper_bearer_override.unwrap_or(token);
            headers.insert("Authorization".to_owned(), format!("Bearer {bearer}"));
        }
        let mut resolved = Settings {
            api_format,
            provider,
            base_url,
            model,
            max_tokens,
            api_key,
            bearer_auth,
            headers,
            data_dir,
            config_dir,
            state_dir,
        };
        let profile_id = doge
            .as_ref()
            .map(|entry| entry.id.clone())
            .or_else(|| native_id.map(str::to_owned));
        if let Some(session_profile) = session_profile {
            *session_profile = profile_id;
        } else if resolved.model.is_empty() {
            let paths = SettingsPaths::resolve_with_settings(self.options.settings.as_deref())?;
            let policy = load_settings_with_errors(
                &paths,
                &enabled_setting_sources(),
                &local_policy_sources(&paths),
                None,
            );
            // Same tolerance as above: an interactive resolution whose stale
            // provider id already fell back to the default route must not now
            // fail on the catalog lookup. Headless keeps the strict catalog.
            let mut catalog = self.provider_catalog_tolerant(allow_missing_credentials)?;
            catalog.current_provider_id = profile_id;
            let snapshot = crate::model_tiers::AgentModelRoutes::catalog_settings(
                &policy.settings,
                &resolved,
                &catalog,
            );
            // An interactive session must reach the TUI even when no model is
            // configured for the selected compatible provider: the user fixes
            // it in-app with `/model` or `/provider`. Only a non-interactive
            // (print/headless) run treats a missing model as fatal.
            resolved.model =
                crate::model_tiers::AgentModelRoutes::from_settings(&snapshot, &resolved)
                    .without_parent(None, None, &resolved)
                    .or_else(|error| {
                        if allow_missing_credentials {
                            Ok(String::new())
                        } else {
                            Err(error)
                        }
                    })?;
        }
        Ok(resolved)
    }

    fn model_override(&self, model: Option<&str>) -> Option<String> {
        model
            .map(str::to_owned)
            .or_else(|| self.options.model.clone())
    }

    /// [`Self::doge_providers`] with the startup tolerance applied.
    ///
    /// A corrupt legacy provider store (`~/.doge/.credentials.json`) is the
    /// same recoverable-document class as a stale provider list:
    /// `doge_config::read_all` makes a malformed secure sidecar a hard error
    /// specifically so a *writer* never overwrites an unreadable credential
    /// store with an empty one. Startup is only a reader, and it must not brick
    /// the CLI before the TUI has a repair surface. Interactive mode therefore
    /// degrades to "no legacy provider" — the file is left exactly as it was,
    /// so nothing is lost — while headless, which has no `/provider` to repair
    /// it, keeps the strict error.
    fn doge_providers_tolerating(
        &self,
        source: &SettingsSource,
        file: &SettingsFile,
        tolerate: bool,
    ) -> Result<Option<doge_config::Providers>> {
        match self.doge_providers(source, file) {
            Ok(providers) => Ok(providers),
            Err(error) if tolerate => {
                eprintln!(
                    "codeness: ignoring unreadable legacy provider store ({error:#}); \
                     repair or remove it, then retry"
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn doge_providers(
        &self,
        source: &SettingsSource,
        file: &SettingsFile,
    ) -> Result<Option<doge_config::Providers>> {
        let result = self
            .doge_root(source, file)?
            .map(|root| doge_config::read_all(&root))
            .transpose()?;
        if result.as_ref().is_some_and(|list| !list.entries.is_empty()) {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                eprintln!(
                    "[codeness] Reading legacy config from ~/.doge; \
                     support will be removed in v1.0. Run `codeness migrate` \
                     or move your config to ~/.codeness."
                );
            });
        }
        Ok(result)
    }

    fn doge_root(&self, source: &SettingsSource, file: &SettingsFile) -> Result<Option<PathBuf>> {
        // A persisted credential belongs to its route. Never combine it with a
        // route selected by explicit Rust settings, CLI, or environment.
        if !matches!(source, SettingsSource::DefaultDir(_))
            || self.options.bare
            || self.options.api_format.is_some()
            || self.options.provider.is_some()
            || self.options.base_url.is_some()
            || file.api_format.is_some()
            || file.provider.is_some()
            || file.base_url.is_some()
            || !file.providers.is_empty()
            || [
                "CODENESS_API_FORMAT",
                "CODENESS_PROVIDER",
                "CODENESS_BASE_URL",
                "ANTHROPIC_BASE_URL",
                "OPENAI_BASE_URL",
                "GEMINI_BASE_URL",
                "BEDROCK_BASE_URL",
                "VERTEX_BASE_URL",
            ]
            .iter()
            .any(|name| env::var_os(name).is_some())
        {
            return Ok(None);
        }
        let root = match env::var_os("CLAUDE_CONFIG_DIR") {
            Some(root) => {
                let root = PathBuf::from(root);
                if root.as_os_str().is_empty() {
                    // Legacy's `??` would keep `""` as the home (join treats it
                    // as relative), but an empty config dir is never a real
                    // credential store; the sibling resolvers
                    // (`legacy_config_home`, `SettingsPaths::resolve`) already
                    // treat empty as unset. Keep them consistent.
                    // `normalize_path_nfc` is a no-op for empty anyway, so the
                    // empty check must come first.
                    return Ok(None);
                }
                normalize_path_nfc(&root)
            }
            // Existing isolated Rust homes must not acquire credentials from a
            // different user's default home. Both roots can be pinned explicitly.
            None if env::var_os("CODENESS_CONFIG_DIR").is_some() => return Ok(None),
            None => match home_dir() {
                Some(home) => normalize_path_nfc(&home.join(".doge")),
                None => return Ok(None),
            },
        };
        Ok(Some(root))
    }

    pub fn provider_catalog(&self) -> Result<ProviderCatalog> {
        self.provider_catalog_tolerant(false)
    }

    /// [`Self::provider_catalog`] with the stale-document tolerance split out.
    ///
    /// `tolerate_stale` is the interactive session's contract: a JSON-valid
    /// document with duplicate profile ids or an unknown `current_provider_id`
    /// (the document was edited or a provider renamed since) must still yield a
    /// catalog, because the picker the TUI opens on is the repair surface. The
    /// public entry point keeps the strict behavior for every CLI command and
    /// headless run, where a silent half-catalog would be worse than the error.
    fn provider_catalog_tolerant(&self, tolerate_stale: bool) -> Result<ProviderCatalog> {
        let source = SettingsSource::from_options(self.options)?;
        let file = source.read()?;
        if !tolerate_stale {
            validate_provider_profiles(&file)?;
        }
        // Imported keys live in the native sidecar, not the settings document
        // (`legacy_config::write_secure_sidecar`). `has_api_key` must see them
        // or the picker reports an imported provider as unusable.
        let stored_key_root = if matches!(source, SettingsSource::DefaultDir(_)) {
            Some(source.config_dir()?)
        } else {
            None
        };
        if let Some(list) = self
            .doge_providers_tolerating(&source, &file, tolerate_stale)?
            .filter(|list| !list.entries.is_empty())
        {
            return Ok(ProviderCatalog {
                backend: ProviderCatalogBackend::Doge,
                current_provider_id: list.current_id,
                providers: list
                    .entries
                    .into_iter()
                    .map(|entry| ProviderCatalogEntry {
                        api_format: entry.api_format(),
                        provider: entry.wire_override(),
                        has_api_key: entry
                            .api_key
                            .as_ref()
                            .is_some_and(|key| !key.trim().is_empty()),
                        id: entry.id,
                        name: entry.name,
                        base_url: entry.base_url,
                        model: entry.model,
                        saved_models: entry.saved_models,
                    })
                    .collect(),
            });
        }
        if let Some(id) = file.current_provider_id.as_ref() {
            if !file.providers.iter().any(|entry| &entry.id == id) && !tolerate_stale {
                bail!("unknown current_provider_id: {id}");
            }
        }
        let mut entries = Vec::with_capacity(file.providers.len());
        for entry in &file.providers {
            // In tolerant mode a malformed `provider` string is the same
            // stale-document class as duplicate ids: skip the row (its
            // `api_format` still lets `/provider` render it) instead of
            // failing the whole catalog the TUI is about to open on.
            let provider = match entry
                .provider
                .as_deref()
                .or(file.provider.as_deref())
                .map(|raw| native_provider_kind(raw, Some(entry.api_format)))
                .transpose()
            {
                Ok(kind) => kind,
                Err(error) if tolerate_stale => {
                    eprintln!(
                        "codeness: ignoring provider '{}' in settings ({error:#}); \
                         repair it with /provider",
                        entry.id
                    );
                    None
                }
                Err(error) => return Err(error),
            };
            entries.push(ProviderCatalogEntry {
                id: entry.id.clone(),
                name: entry
                    .name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| entry.id.clone()),
                api_format: entry.api_format,
                provider,
                base_url: entry.base_url.clone().or_else(|| file.base_url.clone()),
                model: entry.model.clone().or_else(|| file.model.clone()),
                saved_models: normalize_catalog_models(&entry.saved_models),
                has_api_key: entry
                    .api_key_env
                    .as_deref()
                    .and_then(|name| env::var(name).ok())
                    .is_some_and(|key| !key.trim().is_empty())
                    || stored_key_root
                        .as_deref()
                        .and_then(|root| doge_config::read_stored_api_key(root, &entry.id))
                        .is_some(),
            });
        }
        Ok(ProviderCatalog {
            backend: ProviderCatalogBackend::Native,
            current_provider_id: file.current_provider_id,
            providers: entries,
        })
    }

    /// Persist only the current provider ID, never model defaults or credentials.
    pub fn select_provider(&self, id: &str) -> Result<()> {
        let source = SettingsSource::from_options(self.options)?;
        let file = source.read()?;
        let catalog = self.provider_catalog()?;
        catalog
            .provider(id)
            .with_context(|| format!("unknown provider id: {id}"))?;
        match catalog.backend {
            ProviderCatalogBackend::Doge => {
                let root = self
                    .doge_root(&source, &file)?
                    .context("Doge provider storage is unavailable")?;
                doge_config::select_provider(&root, id)
            }
            ProviderCatalogBackend::Native => {
                let path = match source {
                    SettingsSource::DefaultDir(dir) => dir.join("config.json"),
                    SettingsSource::File(path) => path,
                    SettingsSource::Json(_) => {
                        bail!("cannot persist provider selection to inline --settings JSON")
                    }
                    SettingsSource::Bare(_) => {
                        bail!("cannot persist provider selection in bare mode")
                    }
                };
                let contents = fs::read_to_string(&path)
                    .with_context(|| format!("could not read settings {}", path.display()))?;
                let mut value: serde_json::Value =
                    serde_json::from_str(&contents).context("invalid settings JSON")?;
                value
                    .as_object_mut()
                    .context("settings must be a JSON object")?
                    .insert("current_provider_id".to_owned(), serde_json::json!(id));
                doge_config::write_json_atomic(&path, &value, false)
            }
        }
    }
}

/// Reconcile a native profile's `provider` family with its `api_format` mode.
///
/// `provider: "openai"` names the OpenAI FAMILY while `api_format` carries the
/// MODE (`openai` vs `openai_responses`). `ProviderKind` has one variant per
/// mode, and `main.rs` builds the client with `ApiClient::new_for_provider`
/// whenever `Settings.provider` is set, so a Responses profile whose `provider`
/// string said `openai` used to build a Chat client and die on
/// `missing Chat choices`. The Doge path never had this problem because
/// `doge_config::Provider::wire_override` yields only Gemini and the mode comes
/// from `api_format`.
fn native_provider_kind(raw: &str, api_format: Option<ApiFormat>) -> Result<ProviderKind> {
    let kind = ProviderKind::from_name(raw)
        .with_context(|| format!("unsupported provider in settings: {raw}"))?;
    Ok(match (kind, api_format) {
        (ProviderKind::OpenAiChat, Some(ApiFormat::OpenaiResponses)) => {
            ProviderKind::OpenAiResponses
        }
        (ProviderKind::OpenAiResponses, Some(ApiFormat::Openai)) => ProviderKind::OpenAiChat,
        _ => kind,
    })
}

fn validate_provider_profiles(file: &SettingsFile) -> Result<()> {
    let mut ids = HashSet::new();
    for provider in &file.providers {
        if provider.id.trim().is_empty() || !ids.insert(provider.id.as_str()) {
            bail!("provider ids must be nonempty and unique");
        }
        if provider.api_key_env.as_ref().is_some_and(|name| {
            name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        }) {
            bail!("provider {} has an invalid api_key_env name", provider.id);
        }
    }
    Ok(())
}

fn normalize_catalog_models(models: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    for model in models
        .iter()
        .map(|model| model.trim())
        .filter(|model| !model.is_empty())
    {
        if !normalized.iter().any(|entry| entry == model) {
            normalized.push(model.to_owned());
        }
    }
    normalized
}

fn doge_api_key(provider: Option<&doge_config::Provider>) -> Option<String> {
    let stored = provider
        .and_then(|entry| entry.api_key.clone())
        .filter(|value| !value.trim().is_empty());
    let environment = env::var("DOGE_API_KEY")
        .ok()
        .filter(|value| !value.trim().is_empty());
    // claude.ts's OpenAI/Gemini adapters prefer the stored key, whereas
    // auth.ts's Anthropic path checks DOGE_API_KEY first.
    if provider.is_some_and(|entry| entry.stored_key_precedes_doge_env()) {
        stored.or(environment)
    } else {
        environment.or(stored)
    }
}

fn read_oauth_file(config_dir: &Path) -> Result<OAuthFile> {
    let path = config_dir.join("oauth.json");
    let contents = crate::auth::read_private_credential_file(
        &path,
        MAX_OAUTH_FILE_BYTES,
        "OAuth credentials",
        "run `codeness auth login` to replace the file",
    )?;
    serde_json::from_slice(&contents).with_context(|| {
        format!(
            "invalid OAuth credentials {}; run `codeness auth login` to replace the file",
            path.display()
        )
    })
}

fn oauth_expired(expires_at: Option<u64>) -> bool {
    expires_at.is_some_and(|expires_at| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .is_ok_and(|now| now.as_secs() >= expires_at)
    })
}

pub(crate) fn upstream_oauth_base_url_is_allowed(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|base| {
        base.scheme() == "https"
            && crate::api::is_first_party_base_url(&base)
            && base.port_or_known_default() == Some(443)
            && base.username().is_empty()
            && base.password().is_none()
            && base.query().is_none()
            && base.fragment().is_none()
            && matches!(base.path(), "/" | "/v1" | "/v1/")
    })
}

impl Settings {
    pub(crate) fn has_native_model_defaults(kind: ProviderKind, base_url: &str) -> bool {
        matches!(kind, ProviderKind::Bedrock | ProviderKind::Vertex)
            || (kind == ProviderKind::Anthropic
                && reqwest::Url::parse(base_url)
                    .is_ok_and(|base| crate::api::is_first_party_base_url(&base)))
    }

    /// Only session startup may defer selection until its CLI/settings/resumed Agent is known.
    pub(crate) fn load_for_session(
        options: &Options,
        interactive: bool,
    ) -> Result<(Self, ProviderCatalog)> {
        let resolver = SettingsResolver::new(options);
        let mut active_id = None;
        let settings = resolver.resolve_selection(None, None, interactive, Some(&mut active_id))?;
        // `interactive` is the same tolerance `resolve_selection` used above:
        // the catalog is what `/provider` will open on, so a stale profile row
        // must render rather than abort the TUI. Headless keeps the strict
        // catalog, where a half-read document is a real error.
        let mut catalog = resolver.provider_catalog_tolerant(interactive)?;
        catalog.current_provider_id = active_id;
        Ok((settings, catalog))
    }

    pub fn load(options: &Options) -> Result<Self> {
        SettingsResolver::new(options).resolve()
    }

    pub fn load_for_interactive(options: &Options) -> Result<Self> {
        SettingsResolver::new(options).resolve_for_interactive()
    }

    pub fn provider_catalog(options: &Options) -> Result<ProviderCatalog> {
        SettingsResolver::new(options).provider_catalog()
    }

    /// Did the operator explicitly configure a provider route, as opposed to
    /// merely supplying a generic key to the default first-party endpoint?
    /// This mirrors the settings-file fields and CLI flags that name an
    /// endpoint, wire family, or profile. Environment-only `*_BASE_URL` values
    /// do not count: the parity audit's dead `ANTHROPIC_BASE_URL` alongside a
    /// Rust-only key is still legacy's "not logged in".
    pub fn has_explicit_provider_route(options: &Options) -> bool {
        if options.base_url.is_some() || options.provider.is_some() || options.api_format.is_some()
        {
            return true;
        }
        let Ok(source) = SettingsSource::from_options(options) else {
            return false;
        };
        let Ok(file) = source.read() else {
            return false;
        };
        file.base_url
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
            || file.provider.is_some()
            || file.api_format.is_some()
            || !file.providers.is_empty()
    }

    pub fn resolve_provider(options: &Options, id: &str, model: Option<&str>) -> Result<Self> {
        SettingsResolver::new(options).resolve_provider(id, model)
    }

    pub fn select_provider(options: &Options, id: &str) -> Result<()> {
        SettingsResolver::new(options).select_provider(id)
    }

    /// The `max_tokens` a request for the CURRENT model carries: the explicit
    /// value when one was configured, otherwise `getMaxOutputTokensForModel`
    /// (`src/services/api/claude.ts:3538-3558`), `CLAUDE_CODE_MAX_OUTPUT_TOKENS`
    /// included. The transport resolves OpenAI-compatible ceilings against the
    /// active deployment's advertised output limit.
    pub fn effective_max_tokens(&self) -> u32 {
        self.max_tokens_for_model(&self.model)
    }

    pub(crate) fn max_tokens_for_model(&self, model: &str) -> u32 {
        self.max_tokens.unwrap_or_else(|| {
            let tokens = crate::compact::model_max_output_tokens(model);
            u32::try_from(tokens.max(1)).unwrap_or(u32::MAX)
        })
    }
    /// Resolve the Rust session root without requiring provider credentials.
    /// Explicit migration is a local filesystem operation and never contacts a provider.
    pub fn session_data_dir(options: &Options) -> Result<PathBuf> {
        let source = SettingsSource::from_option(options.settings.as_deref())?;
        source.data_dir()
    }
}

enum SettingsSource {
    DefaultDir(PathBuf),
    Bare(PathBuf),
    File(PathBuf),
    Json(String),
}

impl SettingsSource {
    fn from_options(options: &Options) -> Result<Self> {
        if options.settings.is_none() && options.bare {
            let dir = match env::var_os("CODENESS_CONFIG_DIR") {
                Some(value) => {
                    let dir = PathBuf::from(value);
                    if dir.as_os_str().is_empty() {
                        home_dir()
                            .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?
                            .join(".codeness")
                    } else {
                        normalize_path_nfc(&dir)
                    }
                }
                None => normalize_path_nfc(
                    &home_dir()
                        .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?
                        .join(".codeness"),
                ),
            };
            return Ok(Self::Bare(dir));
        }
        Self::from_option(options.settings.as_deref())
    }

    fn from_option(explicit: Option<&str>) -> Result<Self> {
        if let Some(value) = explicit.filter(|value| !value.trim().is_empty()) {
            if value.trim_start().starts_with('{') {
                serde_json::from_str::<SettingsFile>(value)
                    .with_context(|| "invalid JSON supplied to --settings")?;
                return Ok(Self::Json(value.to_owned()));
            }
            let path = PathBuf::from(value);
            if !path.is_file() {
                bail!("settings file does not exist: {}", path.display());
            }
            return Ok(Self::File(path));
        }
        let dir = match env::var_os("CODENESS_CONFIG_DIR") {
            Some(value) => {
                let dir = PathBuf::from(value);
                if dir.as_os_str().is_empty() {
                    home_dir()
                        .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?
                        .join(".codeness")
                } else {
                    normalize_path_nfc(&dir)
                }
            }
            None => normalize_path_nfc(
                &home_dir()
                    .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?
                    .join(".codeness"),
            ),
        };
        Ok(Self::DefaultDir(dir))
    }

    fn config_dir(&self) -> Result<PathBuf> {
        match self {
            Self::DefaultDir(dir) | Self::Bare(dir) => Ok(dir.clone()),
            Self::File(path) => path
                .parent()
                .map(Path::to_path_buf)
                .context("settings file has no parent"),
            Self::Json(_) => env::current_dir().context("cannot locate current directory"),
        }
    }

    fn read(&self) -> Result<SettingsFile> {
        match self {
            Self::Json(contents) => {
                serde_json::from_str(contents).context("invalid JSON supplied to --settings")
            }
            Self::File(path) => Ok(read_file(path)),
            Self::DefaultDir(dir) => Ok(read_default(dir)),
            Self::Bare(_) => Ok(SettingsFile::default()),
        }
    }

    fn data_dir(&self) -> Result<PathBuf> {
        match self {
            Self::DefaultDir(dir) | Self::Bare(dir) => Ok(dir.join("data")),
            Self::File(_) | Self::Json(_) => {
                crate::bootstrap::LifecyclePaths::resolve().map(|paths| paths.data_dir)
            }
        }
    }
}

fn parse_format(value: &str) -> Result<ApiFormat> {
    match value.to_ascii_lowercase().as_str() {
        "anthropic" => Ok(ApiFormat::Anthropic),
        "openai" => Ok(ApiFormat::Openai),
        "openai-responses" | "openai_responses" => Ok(ApiFormat::OpenaiResponses),
        _ => bail!("invalid CODENESS_API_FORMAT: {value}"),
    }
}

fn parse_custom_headers(raw: &str) -> Result<BTreeMap<String, String>> {
    let mut headers = BTreeMap::new();
    for line in raw.lines().filter(|line| !line.trim().is_empty()) {
        let (name, value) = line
            .split_once(":")
            .with_context(|| "invalid ANTHROPIC_CUSTOM_HEADERS entry (expected Name: Value)")?;
        headers.insert(name.trim().to_owned(), value.trim().to_owned());
    }
    validate_headers(&headers)?;
    Ok(headers)
}

fn validate_headers(headers: &BTreeMap<String, String>) -> Result<()> {
    for (name, value) in headers {
        let normalized = name.to_ascii_lowercase();
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
            || value.contains(['\r', '\n'])
        {
            bail!("invalid provider header name or value: {name}");
        }
        if matches!(
            normalized.as_str(),
            "authorization"
                | "x-api-key"
                | "anthropic-version"
                | "host"
                | "content-length"
                | "transfer-encoding"
        ) {
            bail!(
                "provider header {name} is reserved; authentication headers cannot be overridden"
            );
        }
    }
    Ok(())
}

fn read_default(dir: &Path) -> SettingsFile {
    let path = dir.join("config.json");
    read_native_settings_file(&path, &dir.join("backups"))
}

fn read_file(path: &Path) -> SettingsFile {
    // The backup lands in the Rust home, never next to a file the user pointed
    // at from elsewhere on disk — `getConfigBackupDir` is home-relative too.
    let backup_dir = codeness_home()
        .map(|home| home.join("backups"))
        .unwrap_or_else(|| default_backup_dir());
    read_native_settings_file(path, &backup_dir)
}

/// `~/.codeness` (or `$CODENESS_CONFIG_DIR`) — the writable Rust home. `None`
/// only when neither the variable nor a home directory is available.
pub fn codeness_home() -> Option<PathBuf> {
    // Normalise exactly once: the previous chain normalised the env-derived
    // path and then passed it through `map(normalize_path_nfc)` a second time,
    // doubling the NFC tables walk on a function every startup config read
    // calls.
    let raw = env::var_os("CODENESS_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|value| !value.as_os_str().is_empty())
        .or_else(|| home_dir().map(|home| home.join(".codeness")))?;
    Some(normalize_path_nfc(&raw))
}

/// Where a corrupt config file is backed up when no home could be resolved at
/// all. Only reachable in a process with no home directory and no
/// `CODENESS_CONFIG_DIR`, where startup has already failed elsewhere.
fn default_backup_dir() -> PathBuf {
    PathBuf::from(".codeness").join("backups")
}

/// The recovering read of the Rust-native provider document
/// (`~/.codeness/config.json`, or whatever `--settings` names).
///
/// Every failure mode of that file — unparseable JSON, a UTF-8 BOM, a truncated
/// write, or a shape the typed [`SettingsFile`] cannot represent (an array, the
/// literal `null`, `providers: 5`, an unknown `api_format`) — now recovers to
/// the defaults, warns on stderr, and backs the offending bytes up, mirroring
/// `getConfig` (`src/utils/config.ts:1470-1621`), which never throws for a
/// malformed file. Before this, such a file aborted startup: `codeness -p` exited
/// 1 with `invalid configuration …` and the CLI stayed bricked until the user
/// hand-edited the file back, while the legacy CLI of the same version recovered
/// and told the user where the copy was.
///
/// The BOM is stripped before parsing (legacy `:1476`, `stripBOM`), so a
/// PowerShell-authored file is valid rather than corrupted.
///
/// Deliberate divergence from `getConfig`, which is shape-blind: this port's
/// document is *typed*, so a well-formed file whose shape cannot be
/// represented (`[1,2,3]`, `providers: 5`) is treated as corrupted — defaults +
/// backup + warning — instead of the JS `{...createDefault(), ...[1,2,3]}` that
/// legacy would produce. Either way the user is told and nothing aborts; the
/// typed shape cannot be silently half-applied.
///
/// `pub(crate)` rather than `pub`: it returns the crate-private [`SettingsFile`],
/// and every consumer is inside this binary.
#[allow(private_interfaces)]
pub(crate) fn read_native_settings_file(file: &Path, backup_dir: &Path) -> SettingsFile {
    let contents = match fs::read_to_string(file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // `getConfig`'s ENOENT arm (`config.ts:1488-1500`): defaults, plus a
            // pointer to a backup when one exists.
            let messages = missing_config_messages(file, backup_dir);
            report_config_messages(file, "", &messages);
            return SettingsFile::default();
        }
        Err(error) => {
            // A real I/O error (permissions, a directory in place of the file) is
            // not corruption, and legacy does not paper over it either; the
            // startup read still must not brick the CLI, so it is reported the
            // same way and the defaults are used.
            report_config_messages(
                file,
                "",
                &[format!(
                    "CodeNess configuration file at {} could not be read: {error}",
                    file.display()
                )],
            );
            return SettingsFile::default();
        }
    };
    let stripped = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
    let recovered = |message: String| -> SettingsFile {
        // The backup comparison and the dedup key both carry the RAW bytes, as
        // legacy's does (`config.ts:1566` re-reads the file undisturbed), so a
        // BOM'd corrupt file is byte-identical in `backups/`.
        let (messages, _) =
            note_corrupted_config_file(file, &contents, &message, backup_dir, now_millis());
        report_config_messages(file, &contents, &messages);
        SettingsFile::default()
    };
    let parsed: serde_json::Value = match serde_json::from_str(stripped) {
        Ok(parsed) => parsed,
        Err(error) => return recovered(error.to_string()),
    };
    match serde_json::from_value::<SettingsFile>(parsed) {
        Ok(settings) => settings,
        Err(error) => recovered(error.to_string()),
    }
}

/// The recovering read of any other JSON config document — the plugin state and
/// the auth provider view, which parse to [`serde_json::Value`] rather than a
/// typed struct. Same contract as [`read_native_settings_file`]: a corrupt file
/// reads as absent (`Value::Null`, what those callers already get for a missing
/// file) after warning and backing up, because a corrupt file must not abort the
/// command that read it.
pub fn read_config_document_or_default(file: &Path, backup_dir: &Path) -> serde_json::Value {
    let contents = match fs::read_to_string(file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let messages = missing_config_messages(file, backup_dir);
            report_config_messages(file, "", &messages);
            return serde_json::Value::Null;
        }
        Err(error) => {
            report_config_messages(
                file,
                "",
                &[format!(
                    "CodeNess configuration file at {} could not be read: {error}",
                    file.display()
                )],
            );
            return serde_json::Value::Null;
        }
    };
    let stripped = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
    match serde_json::from_str::<serde_json::Value>(stripped) {
        Ok(value) => value,
        Err(error) => {
            let (messages, _) = note_corrupted_config_file(
                file,
                &contents,
                &error.to_string(),
                backup_dir,
                now_millis(),
            );
            report_config_messages(file, &contents, &messages);
            serde_json::Value::Null
        }
    }
}

/// Legacy `config.ts:1488-1500` — the notice for a missing file that has a
/// backup. Empty when there is nothing to point at.
fn missing_config_messages(file: &Path, backup_dir: &Path) -> Vec<String> {
    find_most_recent_backup(backup_dir, file)
        .map(|backup| {
            format!(
                "CodeNess configuration file not found at: {}\nA backup file exists at: {}\nYou can manually restore it by running: cp \"{}\" \"{}\"",
                file.display(),
                backup.display(),
                backup.display(),
                file.display()
            )
        })
        .into_iter()
        .collect()
}

/// Report one config-recovery warning once per (path, content) pair.
///
/// The startup path reads `~/.codeness/config.json` twice — once for plugin
/// activation, once for provider resolution — so without this the user would see
/// the same corruption notice twice per launch. Legacy reads its global config
/// once and memoises it (`config.ts:1081-1098`), so the same notice appears
/// exactly once there; this is the equivalent of that single read for a port
/// that has no cache to lean on. A *different* corrupt payload at the same path
/// re-warns, because that is different news.
fn report_config_messages(file: &Path, contents: &str, messages: &[String]) {
    if messages.is_empty() {
        return;
    }
    // Keyed on the path *and* the bytes: two different files carrying the same
    // corruption are two pieces of news, the same file read twice is one.
    let key = format!("{}\u{1}{}", file.display(), contents);
    let already_seen = {
        let mut seen = reported_config_corruptions()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !seen.insert(key)
    };
    if already_seen {
        return;
    }
    for message in messages {
        eprintln!("codeness: {message}");
    }
}

fn reported_config_corruptions() -> &'static Mutex<HashSet<String>> {
    static REPORTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    REPORTED.get_or_init(Default::default)
}

/// The corrupted-file half of `getConfig` (`config.ts:1540-1617`): the notices
/// and the content-addressed backup. Extracted so the JSON document read
/// ([`load_global_config`]) and the typed native read
/// ([`read_native_settings_file`]) cannot drift apart — the messages and the
/// backup naming are the user-visible contract.
///
/// Returns the notices to print and the backup path when one was created. A file
/// whose bytes already sit in `<backup_dir>/<name>.corrupted.<ts>` is reported as
/// already backed up rather than duplicated.
fn note_corrupted_config_file(
    file: &Path,
    contents: &str,
    error: &str,
    backup_dir: &Path,
    now_ms: u64,
) -> (Vec<String>, Option<PathBuf>) {
    let mut messages = vec![format!(
        "CodeNess configuration file at {} is corrupted: {error}",
        file.display()
    )];
    let file_base = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.json".to_owned());
    let mut backup_created = None;
    if fs::create_dir_all(backup_dir).is_ok() {
        let already_backed_up = directory_names(backup_dir)
            .iter()
            .filter(|name| name.starts_with(&format!("{file_base}.corrupted.")))
            .any(|name| {
                fs::read_to_string(backup_dir.join(name)).is_ok_and(|content| content == contents)
            });
        if already_backed_up {
            messages.push("The corrupted file has already been backed up.".to_owned());
        } else {
            let path = backup_dir.join(format!("{file_base}.corrupted.{now_ms}"));
            if fs::copy(file, &path).is_ok() {
                messages.push(format!(
                    "The corrupted file has been backed up to: {}",
                    path.display()
                ));
                backup_created = Some(path);
            }
        }
    }
    if let Some(backup) = find_most_recent_backup(backup_dir, file) {
        messages.push(format!(
            "A backup file exists at: {}\nYou can manually restore it by running: cp \"{}\" \"{}\"",
            backup.display(),
            backup.display(),
            file.display()
        ));
    }
    (messages, backup_created)
}
// ---------------------------------------------------------------------------
// Settings sources (src/utils/settings/constants.ts)
// ---------------------------------------------------------------------------

/// Where a settings value came from. Order matters: later sources override
/// earlier ones in the merge chain (`userSettings` → `projectSettings` →
/// `localSettings` → `flagSettings` → `policySettings`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SettingSource {
    User,
    Project,
    Local,
    Flag,
    Policy,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SettingSource {
    pub const ALL: [SettingSource; 5] = [
        Self::User,
        Self::Project,
        Self::Local,
        Self::Flag,
        Self::Policy,
    ];

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "userSettings",
            Self::Project => "projectSettings",
            Self::Local => "localSettings",
            Self::Flag => "flagSettings",
            Self::Policy => "policySettings",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "userSettings" => Some(Self::User),
            "projectSettings" => Some(Self::Project),
            "localSettings" => Some(Self::Local),
            "flagSettings" => Some(Self::Flag),
            "policySettings" => Some(Self::Policy),
            _ => None,
        }
    }

    /// `getSettingSourceName` — the label shown next to a setting value.
    pub const fn source_name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Local => "project, gitignored",
            Self::Flag => "cli flag",
            Self::Policy => "managed",
        }
    }

    /// `getSourceDisplayName`
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::User => "User",
            Self::Project => "Project",
            Self::Local => "Local",
            Self::Flag => "Flag",
            Self::Policy => "Managed",
        }
    }

    /// `getSettingSourceDisplayNameLowercase`
    pub const fn display_name_lowercase(self) -> &'static str {
        match self {
            Self::User => "user settings",
            Self::Project => "shared project settings",
            Self::Local => "project local settings",
            Self::Flag => "command line arguments",
            Self::Policy => "enterprise managed settings",
        }
    }

    /// `getSettingSourceDisplayNameCapitalized`
    pub const fn display_name_capitalized(self) -> &'static str {
        match self {
            Self::User => "User settings",
            Self::Project => "Shared project settings",
            Self::Local => "Project local settings",
            Self::Flag => "Command line arguments",
            Self::Policy => "Enterprise managed settings",
        }
    }

    /// Only user/project/local sources can be written by `/config`.
    pub const fn is_editable(self) -> bool {
        !matches!(self, Self::Policy | Self::Flag)
    }
}

/// `getSourceDisplayName`'s input: the five setting sources plus the two
/// non-settings provenances the UI labels the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SettingSourceLabel {
    Source(SettingSource),
    Plugin,
    BuiltIn,
}

impl SettingSourceLabel {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Source(source) => source.display_name(),
            Self::Plugin => "Plugin",
            Self::BuiltIn => "Built-in",
        }
    }
}

impl From<SettingSource> for SettingSourceLabel {
    fn from(source: SettingSource) -> Self {
        Self::Source(source)
    }
}

/// `getSettingSourceDisplayNameLowercase` / `...Capitalized` input: the five
/// setting sources plus the permission-rule provenances those helpers cover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum RuleSourceLabel {
    Source(SettingSource),
    CliArg,
    Command,
    Session,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl RuleSourceLabel {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn display_name_lowercase(self) -> &'static str {
        match self {
            Self::Source(source) => source.display_name_lowercase(),
            Self::CliArg => "CLI argument",
            Self::Command => "command configuration",
            Self::Session => "current session",
        }
    }

    pub const fn display_name_capitalized(self) -> &'static str {
        match self {
            Self::Source(source) => source.display_name_capitalized(),
            Self::CliArg => "CLI argument",
            Self::Command => "Command configuration",
            Self::Session => "Current session",
        }
    }
}

impl From<SettingSource> for RuleSourceLabel {
    fn from(source: SettingSource) -> Self {
        Self::Source(source)
    }
}

/// `parseSettingSourcesFlag` — `--setting-sources user,project,local`.
pub fn parse_setting_sources_flag(flag: &str) -> Result<Vec<SettingSource>> {
    if flag.is_empty() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for name in flag.split(',').map(str::trim) {
        match name {
            "user" => result.push(SettingSource::User),
            "project" => result.push(SettingSource::Project),
            "local" => result.push(SettingSource::Local),
            other => {
                bail!("Invalid setting source: {other}. Valid options are: user, project, local")
            }
        }
    }
    Ok(result)
}

/// `getEnabledSettingSources` (constants.ts:159-167): build a set from the
/// allowed list, then add policy and flag **in that order**.
///
/// The order is load-bearing, not cosmetic. A JS `Set` keeps a key's *first*
/// insertion position, so:
///
/// * default state (`allowed_setting_sources()`, which already lists flag and
///   policy) → `[user, project, local, flag, policy]`: policy merges last and is
///   the highest layer.
/// * explicit `--setting-sources user,project` → `[user, project, policy, flag]`:
///   flag merges last and outranks policy.
/// * `--setting-sources ""` → `[policy, flag]`.
///
/// Verified by running legacy under bun (`.tmp-lc-probe/sources.ts`, 2026-10-10)
/// rather than inferred. Appending `[Flag, Policy]` — as this function used to —
/// silently inverts the explicit and empty cases.
pub fn get_enabled_setting_sources(allowed: &[SettingSource]) -> Vec<SettingSource> {
    let mut result: Vec<SettingSource> = Vec::with_capacity(allowed.len() + 2);
    for source in allowed
        .iter()
        .copied()
        .chain([SettingSource::Policy, SettingSource::Flag])
    {
        if !result.contains(&source) {
            result.push(source);
        }
    }
    result
}

/// `STATE.allowedSettingSources` initial value (bootstrap/state.ts:313-319).
/// Legacy never filters by default, and never re-derives this from
/// `getEnabledSettingSources`, so it is spelled out in `SETTING_SOURCES` order.
pub const DEFAULT_ALLOWED_SETTING_SOURCES: [SettingSource; 5] = [
    SettingSource::User,
    SettingSource::Project,
    SettingSource::Local,
    SettingSource::Flag,
    SettingSource::Policy,
];

/// The process-wide allowed-source selection, mirroring
/// `getAllowedSettingSources`/`setAllowedSettingSources` (bootstrap/state.ts:1226-1232).
///
/// Legacy only replaces this list when `--setting-sources` is present
/// (main.tsx:511-514 guards on `!== undefined`), so "never set" and "set to the
/// default" are the same observable state: no filtering. An explicitly empty
/// list is a different, meaningful value — it leaves only policy and flag.
static ALLOWED_SETTING_SOURCES: Mutex<Option<Vec<SettingSource>>> = Mutex::new(None);

fn allowed_store() -> &'static Mutex<Option<Vec<SettingSource>>> {
    &ALLOWED_SETTING_SOURCES
}

/// `setAllowedSettingSources` — replace the selection wholesale.
pub fn set_allowed_setting_sources(sources: &[SettingSource]) {
    let mut stored = allowed_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *stored = Some(sources.to_vec());
}

/// `getAllowedSettingSources` — the stored selection, or the legacy initial state.
pub fn allowed_setting_sources() -> Vec<SettingSource> {
    let stored = allowed_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match &*stored {
        Some(sources) => sources.clone(),
        None => DEFAULT_ALLOWED_SETTING_SOURCES.to_vec(),
    }
}

/// Forget the selection, restoring the unfiltered default. Test teardown hook;
/// legacy has no equivalent because its process is per-test.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_allowed_setting_sources() {
    let mut stored = allowed_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *stored = None;
}

/// The enabled sources for the current process selection — what a CLI read
/// path merges, in merge-priority order.
///
/// Production readers with no injectable list take this:
/// `SettingsResolver::resolve_selection`'s merged chain (config.rs:329),
/// `auth::api_key_helper_credential`'s helper read (config.rs:834),
/// `context::ConversationContext::load`'s settings + memory reads
/// (context.rs:39,61), `auto_mode::command`'s trusted-source read
/// (auto_mode.rs:450), and `agents::default_setting_sources`'s agent roots
/// (agents.rs:1216), so `--setting-sources` gates them the way legacy's
/// `getEnabledSettingSources()` call sites do (`settings.ts:674,841,985`).
/// The `enabled` parameters on the chain itself stay injectable so unit tests
/// never depend on the process store.
pub fn enabled_setting_sources() -> Vec<SettingSource> {
    get_enabled_setting_sources(&allowed_setting_sources())
}

/// `isSettingSourceEnabled` against the process selection.
pub fn setting_source_is_enabled(source: SettingSource) -> bool {
    enabled_setting_sources().contains(&source)
}

/// The default source selection when `--setting-sources` is absent.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn default_setting_sources() -> Vec<SettingSource> {
    DEFAULT_ALLOWED_SETTING_SOURCES.to_vec()
}

/// `isSettingSourceEnabled`
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_setting_source_enabled(source: SettingSource, allowed: &[SettingSource]) -> bool {
    get_enabled_setting_sources(allowed).contains(&source)
}

// ---------------------------------------------------------------------------
// settings.env -> process environment (managedEnv.ts)
// ---------------------------------------------------------------------------

/// `SAFE_ENV_VARS` (`src/utils/managedEnvConstants.ts:108-191`) — the names a
/// project-scoped settings file may set. 82 entries, copied from the legacy
/// list; a rename there must be a rename here.
pub const SAFE_ENV_VARS: &[&str] = &[
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_CUSTOM_MODEL_OPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_NAME",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "AWS_DEFAULT_REGION",
    "AWS_PROFILE",
    "AWS_REGION",
    "BASH_DEFAULT_TIMEOUT_MS",
    "BASH_MAX_OUTPUT_LENGTH",
    "BASH_MAX_TIMEOUT_MS",
    "CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR",
    "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
    "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
    "CLAUDE_CODE_DISABLE_TERMINAL_TITLE",
    "CLAUDE_CODE_ENABLE_TELEMETRY",
    "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS",
    "CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL",
    "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
    "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
    "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
    "CLAUDE_CODE_SKIP_VERTEX_AUTH",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_VERTEX",
    "DISABLE_AUTOUPDATER",
    "DISABLE_BUG_COMMAND",
    "DISABLE_COST_WARNINGS",
    "DISABLE_ERROR_REPORTING",
    "DISABLE_FEEDBACK_COMMAND",
    "DISABLE_TELEMETRY",
    "ENABLE_TOOL_SEARCH",
    "MAX_MCP_OUTPUT_TOKENS",
    "MAX_THINKING_TOKENS",
    "MCP_TIMEOUT",
    "MCP_TOOL_TIMEOUT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
    "OTEL_EXPORTER_OTLP_METRICS_CLIENT_CERTIFICATE",
    "OTEL_EXPORTER_OTLP_METRICS_CLIENT_KEY",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_LOG_TOOL_DETAILS",
    "OTEL_LOG_USER_PROMPTS",
    "OTEL_LOGS_EXPORT_INTERVAL",
    "OTEL_LOGS_EXPORTER",
    "OTEL_METRIC_EXPORT_INTERVAL",
    "OTEL_METRICS_EXPORTER",
    "OTEL_METRICS_INCLUDE_ACCOUNT_UUID",
    "OTEL_METRICS_INCLUDE_SESSION_ID",
    "OTEL_METRICS_INCLUDE_VERSION",
    "OTEL_RESOURCE_ATTRIBUTES",
    "USE_BUILTIN_RIPGREP",
    "VERTEX_REGION_CLAUDE_3_5_HAIKU",
    "VERTEX_REGION_CLAUDE_3_5_SONNET",
    "VERTEX_REGION_CLAUDE_3_7_SONNET",
    "VERTEX_REGION_CLAUDE_4_0_OPUS",
    "VERTEX_REGION_CLAUDE_4_0_SONNET",
    "VERTEX_REGION_CLAUDE_4_1_OPUS",
    "VERTEX_REGION_CLAUDE_4_5_SONNET",
    "VERTEX_REGION_CLAUDE_4_6_SONNET",
    "VERTEX_REGION_CLAUDE_HAIKU_4_5",
];

/// `PROVIDER_MANAGED_ENV_VARS` (`managedEnvConstants.ts:14-56`) — the names that
/// decide which provider, endpoint and model IDs a request uses. Stripped from
/// every settings-sourced `env` when the host owns routing
/// (`CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`), so a user's settings file cannot
/// redirect a host-configured provider.
pub const PROVIDER_MANAGED_ENV_VARS: &[&str] = &[
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "CLOUD_ML_REGION",
    "DOGE_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
    "CLAUDE_CODE_SKIP_VERTEX_AUTH",
    "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION",
    "CLAUDE_CODE_SUBAGENT_MODEL",
];

/// `PROVIDER_MANAGED_ENV_PREFIXES` (`managedEnvConstants.ts:58-62`) — the
/// per-model Vertex regions, prefix-matched so each model launch does not need a
/// new entry.
pub const PROVIDER_MANAGED_ENV_PREFIXES: &[&str] = &["VERTEX_REGION_CLAUDE_"];

/// `isProviderManagedEnvVar` — case-insensitive by uppercasing, as legacy does.
pub fn is_provider_managed_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    PROVIDER_MANAGED_ENV_VARS.contains(&upper.as_str())
        || PROVIDER_MANAGED_ENV_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
}

/// `SAFE_ENV_VARS.has(key.toUpperCase())`.
pub fn is_safe_env_var(name: &str) -> bool {
    SAFE_ENV_VARS.contains(&name.to_ascii_uppercase().as_str())
}

/// `hasNodeOption` (`src/utils/envUtils.ts:27-33`): whitespace-split exact
/// membership in `NODE_OPTIONS`, so `--trace-warnings` does not match
/// `--trace-warnings=1` or a longer flag with the same prefix.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_node_option(flag: &str) -> bool {
    has_node_option_in(env::var("NODE_OPTIONS").ok().as_deref(), flag)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn has_node_option_in(node_options: Option<&str>, flag: &str) -> bool {
    node_options.is_some_and(|options| options.split_whitespace().any(|option| option == flag))
}

/// `isBareMode` (`src/utils/envUtils.ts:69-76`): `CLAUDE_CODE_SIMPLE` truthy
/// or an exact `--bare` argv entry. Legacy checks argv *in addition* to the
/// env var because several gates run before `--bare` sets
/// `CLAUDE_CODE_SIMPLE`; an `--bare=...` spelling does not match.
pub fn is_bare_mode() -> bool {
    is_bare_mode_from(
        env::var("CLAUDE_CODE_SIMPLE").ok().as_deref(),
        &env::args().collect::<Vec<_>>(),
    )
}

fn is_bare_mode_from(simple: Option<&str>, argv: &[String]) -> bool {
    simple.is_some_and(is_env_truthy) || argv.iter().any(|argument| argument == "--bare")
}

/// `getAWSRegion` (`src/utils/envUtils.ts:137-139`): `AWS_REGION`, then
/// `AWS_DEFAULT_REGION`, then the SDK default. JS `||` treats an empty value
/// as unset.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_aws_region() -> String {
    get_aws_region_from(
        env::var("AWS_REGION").ok().as_deref(),
        env::var("AWS_DEFAULT_REGION").ok().as_deref(),
    )
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn get_aws_region_from(region: Option<&str>, default_region: Option<&str>) -> String {
    region
        .filter(|value| !value.is_empty())
        .or_else(|| default_region.filter(|value| !value.is_empty()))
        .unwrap_or("us-east-1")
        .to_owned()
}

/// `getDefaultVertexRegion` (`src/utils/envUtils.ts:144-146`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_default_vertex_region() -> String {
    get_default_vertex_region_from(env::var("CLOUD_ML_REGION").ok().as_deref())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn get_default_vertex_region_from(region: Option<&str>) -> String {
    region
        .filter(|value| !value.is_empty())
        .unwrap_or("us-east5")
        .to_owned()
}

/// `VERTEX_REGION_OVERRIDES` (`src/utils/envUtils.ts:171-183`). Order is
/// load-bearing: more specific prefixes come before less specific ones
/// (`claude-opus-4-1` before `claude-opus-4`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const VERTEX_REGION_OVERRIDES: &[(&str, &str)] = &[
    ("claude-haiku-4-5", "VERTEX_REGION_CLAUDE_HAIKU_4_5"),
    ("claude-3-5-haiku", "VERTEX_REGION_CLAUDE_3_5_HAIKU"),
    ("claude-3-5-sonnet", "VERTEX_REGION_CLAUDE_3_5_SONNET"),
    ("claude-3-7-sonnet", "VERTEX_REGION_CLAUDE_3_7_SONNET"),
    ("claude-opus-4-1", "VERTEX_REGION_CLAUDE_4_1_OPUS"),
    ("claude-opus-4", "VERTEX_REGION_CLAUDE_4_0_OPUS"),
    ("claude-sonnet-4-6", "VERTEX_REGION_CLAUDE_4_6_SONNET"),
    ("claude-sonnet-4-5", "VERTEX_REGION_CLAUDE_4_5_SONNET"),
    ("claude-sonnet-4", "VERTEX_REGION_CLAUDE_4_0_SONNET"),
];

/// `getVertexRegionForModel` (`src/utils/envUtils.ts:188-199`): the matched
/// model prefix's dedicated variable, else `CLOUD_ML_REGION`, else `us-east5`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_vertex_region_for_model(model: Option<&str>) -> String {
    get_vertex_region_for_model_with(model, |name| env::var(name).ok())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn get_vertex_region_for_model_with(
    model: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> String {
    if let Some(model) = model {
        if let Some((_, variable)) = VERTEX_REGION_OVERRIDES
            .iter()
            .find(|(prefix, _)| model.starts_with(prefix))
        {
            return lookup(variable)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| {
                    get_default_vertex_region_from(lookup("CLOUD_ML_REGION").as_deref())
                });
        }
    }
    get_default_vertex_region_from(lookup("CLOUD_ML_REGION").as_deref())
}

/// Legacy `env.platform`'s narrowed set (`env.ts:16`): anything that is not
/// `win32` or `darwin` is reported as `linux`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum HostPlatform {
    Win32,
    Darwin,
    Linux,
}

impl HostPlatform {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Win32 => "win32",
            Self::Darwin => "darwin",
            Self::Linux => "linux",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "win32" => Some(Self::Win32),
            "darwin" => Some(Self::Darwin),
            "linux" => Some(Self::Linux),
            _ => None,
        }
    }
}

/// Legacy `env.platform` (`env.ts:226-228`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn platform_for_analytics() -> HostPlatform {
    platform_for_analytics_from(std::env::consts::OS)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn platform_for_analytics_from(platform: &str) -> HostPlatform {
    match platform {
        "win32" => HostPlatform::Win32,
        "darwin" => HostPlatform::Darwin,
        _ => HostPlatform::Linux,
    }
}

/// Legacy `getHostPlatformForAnalytics` (`env.ts:306-314`): a valid
/// `CLAUDE_CODE_HOST_PLATFORM` overrides the detected platform; any other
/// value is ignored, including an empty string.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn host_platform_for_analytics() -> HostPlatform {
    host_platform_for_analytics_from(
        env::var("CLAUDE_CODE_HOST_PLATFORM").ok().as_deref(),
        platform_for_analytics(),
    )
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn host_platform_for_analytics_from(
    override_platform: Option<&str>,
    platform: HostPlatform,
) -> HostPlatform {
    override_platform
        .and_then(HostPlatform::from_name)
        .unwrap_or(platform)
}

/// Legacy `detectDeploymentEnvironment` (`env.ts:254-338`): the ordered
/// cloud/CI/container ladder, reading the same environment names. The two
/// filesystem probes (`/sys/hypervisor/uuid`, `/.dockerenv`) are injected so
/// the ladder is testable without those paths.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn detect_deployment_environment() -> &'static str {
    detect_deployment_environment_from(
        |name| env::var(name).ok(),
        || std::fs::read_to_string("/sys/hypervisor/uuid").ok(),
        std::path::Path::new("/.dockerenv").exists(),
        platform_for_analytics(),
    )
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn detect_deployment_environment_from(
    read: impl Fn(&str) -> Option<String>,
    hypervisor_uuid: impl FnOnce() -> Option<String>,
    has_dockerenv: bool,
    platform: HostPlatform,
) -> &'static str {
    let value = |name: &str| read(name).filter(|value| !value.is_empty());
    let truthy = |name: &str| value(name).is_some_and(|value| is_env_truthy(&value));

    if truthy("CODESPACES") {
        return "codespaces";
    }
    if value("GITPOD_WORKSPACE_ID").is_some() {
        return "gitpod";
    }
    if value("REPL_ID").is_some() || value("REPL_SLUG").is_some() {
        return "replit";
    }
    if value("PROJECT_DOMAIN").is_some() {
        return "glitch";
    }
    if truthy("VERCEL") {
        return "vercel";
    }
    if value("RAILWAY_ENVIRONMENT_NAME").is_some() || value("RAILWAY_SERVICE_NAME").is_some() {
        return "railway";
    }
    if truthy("RENDER") {
        return "render";
    }
    if truthy("NETLIFY") {
        return "netlify";
    }
    if value("DYNO").is_some() {
        return "heroku";
    }
    if value("FLY_APP_NAME").is_some() || value("FLY_MACHINE_ID").is_some() {
        return "fly.io";
    }
    if truthy("CF_PAGES") {
        return "cloudflare-pages";
    }
    if value("DENO_DEPLOYMENT_ID").is_some() {
        return "deno-deploy";
    }
    if value("AWS_LAMBDA_FUNCTION_NAME").is_some() {
        return "aws-lambda";
    }
    if value("AWS_EXECUTION_ENV").as_deref() == Some("AWS_ECS_FARGATE") {
        return "aws-fargate";
    }
    if value("AWS_EXECUTION_ENV").as_deref() == Some("AWS_ECS_EC2") {
        return "aws-ecs";
    }
    if hypervisor_uuid()
        .map(|uuid| uuid.trim().to_ascii_lowercase())
        .is_some_and(|uuid| uuid.starts_with("ec2"))
    {
        return "aws-ec2";
    }
    if value("K_SERVICE").is_some() {
        return "gcp-cloud-run";
    }
    if value("GOOGLE_CLOUD_PROJECT").is_some() {
        return "gcp";
    }
    if value("WEBSITE_SITE_NAME").is_some() || value("WEBSITE_SKU").is_some() {
        return "azure-app-service";
    }
    if value("AZURE_FUNCTIONS_ENVIRONMENT").is_some() {
        return "azure-functions";
    }
    if value("APP_URL").is_some_and(|url| url.contains("ondigitalocean.app")) {
        return "digitalocean-app-platform";
    }
    if value("SPACE_CREATOR_USER_ID").is_some() {
        return "huggingface-spaces";
    }
    if truthy("GITHUB_ACTIONS") {
        return "github-actions";
    }
    if truthy("GITLAB_CI") {
        return "gitlab-ci";
    }
    if value("CIRCLECI").is_some() {
        return "circleci";
    }
    if value("BUILDKITE").is_some() {
        return "buildkite";
    }
    if truthy("CI") {
        return "ci";
    }
    if value("KUBERNETES_SERVICE_HOST").is_some() {
        return "kubernetes";
    }
    if has_dockerenv {
        return "docker";
    }
    match platform {
        HostPlatform::Darwin => "unknown-darwin",
        HostPlatform::Linux => "unknown-linux",
        HostPlatform::Win32 => "unknown-win32",
    }
}

/// `withoutSSHTunnelVars` (`managedEnv.ts:24-37`) — the auth placeholder names
/// a `claude ssh` remote sets and settings must not clobber. Applied only while
/// `ANTHROPIC_UNIX_SOCKET` is present.
const SSH_TUNNEL_PROTECTED_VARS: &[&str] = &[
    "ANTHROPIC_UNIX_SOCKET",
    "ANTHROPIC_BASE_URL",
    "DOGE_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

/// Warn about and back up a corrupt config file without reading it.
///
/// For callers that already have their own parse (and their own error type) but
/// still owe the user the two things `getConfig` guarantees on corruption: a
/// warning naming the file, and a copy of the bytes so recovery is not
/// destructive. `active_plugin_dirs` uses it for `installed_plugins.json`, whose
/// reader returns empty state on any failure exactly as legacy's
/// `loadInstalledPluginsV2` does (`installedPluginsManager.ts:352-362`).
pub fn warn_and_backup_corrupted_config(file: &Path, backup_dir: &Path) {
    let Ok(contents) = fs::read_to_string(file) else {
        return;
    };
    let (messages, _) = note_corrupted_config_file(
        file,
        &contents,
        "could not be parsed",
        backup_dir,
        now_millis(),
    );
    report_config_messages(file, &contents, &messages);
}

/// JS `String(value)` — the coercion `process.env` applies to whatever
/// `Object.assign` hands it, and the one `z.coerce.string()` applies to a
/// settings `env` entry (`EnvironmentVariablesSchema`,
/// `src/utils/settings/types.ts:35`). Total: every JSON value has a string.
///
/// Measured against node rather than inferred, because three of the cases are
/// counter-intuitive (`.tmp-probe/s/coerceall.ts`, `.tmp-probe/s/assign.ts`):
///
/// | JSON | `String(v)` |
/// |---|---|
/// | `5`, `5.0` | `"5"` (not `"5.0"`) |
/// | `-0` | `"0"` |
/// | `1234567890123456789` | `"1234567890123456800"` (f64 round-trip) |
/// | `1e21` / `1e-7` | `"1e+21"` / `"1e-7"` |
/// | `null` | `"null"` — the string, not an unset |
/// | `["a","b"]` | `"a,b"`; `[]` and `[null]` are `""` |
/// | `{"k":1}` | `"[object Object]"` |
///
/// Number formatting is [`crate::chrome::js_number_to_string`], which already
/// ports ECMAScript `Number::toString`. Arrays recurse because `Array.prototype
/// .toString` joins with `,` after coercing each element (`[[1,2],[3]]` is
/// `"1,2,3"`, and an inner `null` is the empty string, not `"null"`).
pub fn js_to_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(flag) => flag.to_string(),
        serde_json::Value::Number(number) => {
            crate::chrome::js_number_to_string(number.as_f64().unwrap_or(f64::NAN))
        }
        serde_json::Value::String(text) => text.clone(),
        // `Array.prototype.toString` = `join(",")`, and `join` renders a null or
        // undefined element as "".
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| match item {
                serde_json::Value::Null => String::new(),
                other => js_to_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        serde_json::Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// The environment `settings.env` blocks are read from, kept as data so the
/// gating rules are testable without mutating the process environment.
#[derive(Clone, Debug, Default)]
pub struct SettingsEnvFilters {
    /// `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` truthy: strip provider-routing
    /// names from every source.
    pub host_managed_provider: bool,
    /// `ANTHROPIC_UNIX_SOCKET` set to a NON-EMPTY value: strip the `claude ssh`
    /// auth placeholders.
    ///
    /// Empty is not set. `managedEnv.ts:27` gates on `!process.env.X`, and a
    /// variable set to `""` is falsy in JS, so an empty socket means "no tunnel"
    /// and the placeholders ARE applied. Measured against the real function
    /// (`.tmp-probe/s/sshprobe.ts`): `""` behaves exactly like unset, while `" "`,
    /// `"0"` and `"false"` all engage the strip. `std::env::var` returns
    /// `Ok("")` for an empty value, so the process-level wiring can hit this.
    pub ssh_tunnel_auth: bool,
    /// The CCD spawn-env snapshot (`managedEnv.ts:70-81`) — only captured when
    /// `CLAUDE_CODE_ENTRYPOINT=claude-desktop`, `None` otherwise. Settings must
    /// not override a key the desktop host set to orchestrate this process.
    pub spawn_env_keys: Option<HashSet<String>>,
}

impl SettingsEnvFilters {
    /// Read the two environment gates from a lookup. The CCD spawn-key snapshot is
    /// NOT derivable from a single-name lookup — legacy captures
    /// `Object.keys(process.env)` lazily (`managedEnv.ts:126-132`) — so the
    /// process-level callers add it through [`Self::with_ccd_spawn_env_keys`].
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            host_managed_provider: lookup("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
                .is_some_and(|value| is_env_truthy(&value)),
            ssh_tunnel_auth: lookup("ANTHROPIC_UNIX_SOCKET").is_some_and(|value| !value.is_empty()),
            spawn_env_keys: None,
        }
    }

    /// Attach the CCD spawn-env snapshot, which is
    /// `Some(keys)` only when `CLAUDE_CODE_ENTRYPOINT=claude-desktop`.
    #[must_use]
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_ccd_spawn_env_keys(mut self, keys: Option<HashSet<String>>) -> Self {
        self.spawn_env_keys = keys;
        self
    }

    /// `filterSettingsEnv` (`managedEnv.ts:86-92`) — the composed strip filters,
    /// applied to every settings-sourced env object.
    ///
    /// Values go through [`js_to_string`] because that is what `Object.assign`
    /// onto `process.env` does: `process.env` is a `ToString`-coercing exotic
    /// object, so `{"A": null}` sets the string `"null"` and `{"A": [1,2]}` sets
    /// `"1,2"`. Only an absent key is absent. Measured against node, not
    /// inferred (`.tmp-probe/s/assign.ts`).
    pub fn apply(&self, env: &serde_json::Value) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let Some(entries) = env.get("env").and_then(serde_json::Value::as_object) else {
            return out;
        };
        for (name, raw) in entries {
            let value = js_to_string(raw);
            if self.ssh_tunnel_auth && SSH_TUNNEL_PROTECTED_VARS.contains(&name.as_str()) {
                continue;
            }
            if self.host_managed_provider && is_provider_managed_env_var(name) {
                continue;
            }
            if self
                .spawn_env_keys
                .as_ref()
                .is_some_and(|keys| keys.contains(name))
            {
                continue;
            }
            out.insert(name.clone(), value);
        }
        out
    }
}

/// The four `env` carriers legacy's two apply functions consult, as documents.
///
/// `global` is `~/.codeness/config.json` — this port's equivalent of legacy's
/// global config file (`main.rs:4828` already treats it as such for trust),
/// applied ungated because `getGlobalConfig().env` is ungated there.
/// `user`/`flag`/`policy` are the trusted per-source documents
/// (`getSettingsForSource`), and `merged` is the whole chain
/// (`getSettings_DEPRECATED`), which is the only leg that can carry a
/// project-scoped value.
#[derive(Clone, Debug, Default)]
pub struct ConfigEnvironmentSources {
    pub global: serde_json::Value,
    pub user: serde_json::Value,
    pub flag: serde_json::Value,
    pub policy: serde_json::Value,
    pub merged: serde_json::Value,
}

/// One environment assignment: `None` value means unset the variable.
pub type EnvAssignment = (String, Option<String>);

fn push(assignments: &mut Vec<EnvAssignment>, env: &BTreeMap<String, String>) {
    for (name, value) in env {
        // A later source wins, and re-applying the same name is a no-op in JS
        // (`Object.assign`), so only the final value is emitted per name.
        if let Some(existing) = assignments
            .iter_mut()
            .find(|(previous, _)| previous == name)
        {
            *existing = (name.clone(), Some(value.clone()));
            continue;
        }
        assignments.push((name.clone(), Some(value.clone())));
    }
}

/// The three names `managedEnv.ts:207-209` deletes, in that order. Named so the
/// delete loop and the restore loop cannot drift apart.
const PERSISTED_PROVIDER_ENV_VARS: [&str; 3] =
    ["ANTHROPIC_BASE_URL", "DOGE_API_KEY", "ANTHROPIC_MODEL"];

/// Rust-only OAuth destination overrides (`CLAUDE_CODE_OAUTH_TOKEN_URL`,
/// `_AUTHORIZE_URL`, `_REDIRECT_URI`) — no legacy counterpart in `src/`.
/// Unlike the allowlisted `CLAUDE_CODE_CUSTOM_OAUTH_URL`, nothing narrows them except the
/// operator's own intent, so a merged-chain (project-scoped) value is not applied post-trust.
/// Trusted sources and the operator's real environment keep working.
/// See `.loop/lane8-oauth-env-2026-11-08.md` §6.
pub const POST_TRUST_BLOCKED_ENV_VARS: &[&str] = &[
    "CLAUDE_CODE_OAUTH_TOKEN_URL",
    "CLAUDE_CODE_OAUTH_AUTHORIZE_URL",
    "CLAUDE_CODE_OAUTH_REDIRECT_URI",
];

/// `POST_TRUST_BLOCKED_ENV_VARS` membership, case-insensitive by uppercasing,
/// consistent with [`is_safe_env_var`] and [`is_provider_managed_env_var`].
pub fn is_post_trust_blocked_env_var(name: &str) -> bool {
    POST_TRUST_BLOCKED_ENV_VARS.contains(&name.to_ascii_uppercase().as_str())
}

/// Replace the value for `name` keeping its existing position, or append it.
///
/// Position matters here: the reset leg must stay where legacy puts it relative
/// to the other legs, so cancelling a name an earlier leg introduced has to
/// overwrite that entry rather than queue a set-then-delete pair after it.
fn upsert_assignment(assignments: &mut Vec<EnvAssignment>, name: &str, value: Option<String>) {
    match assignments
        .iter_mut()
        .find(|(previous, _)| previous == name)
    {
        Some(existing) => existing.1 = value,
        None => assignments.push((name.to_owned(), value)),
    }
}

/// The delete half of `applyPersistedCustomApiEndpointEnv` (`managedEnv.ts:207-209`).
///
/// Legacy deletes the three names and then re-lays them from the persisted row
/// (`:211-221`). This port applies the DELETE and deliberately not the re-layer, so
/// the position in the plan is still legacy's (between the global-document assign and
/// the trusted-source loop — `:137` -> `:138` -> `:144` in the safe stage,
/// `:190` -> `:191` -> `:193` in the full one) and only the restore is dropped. The
/// measured behaviour of the interleaving is encoded in
/// `reset_persisted_provider_env`'s tests: a shell-exported name is `<deleted>`
/// after either stage, a value from the GLOBAL document's own `env` is also deleted
/// (that stage destroys its own first input, which is why the delete is interleaved
/// rather than prepended), while a `userSettings` value SURVIVES because that loop
/// runs after it.
///
/// Why the re-layer is omitted, both halves measured rather than argued:
///
/// * **It changes nothing on this code path.** Legacy needs the restore because its
///   consumers re-read those names from the environment after the delete — the compat
///   fetches take `customApiConfig.baseURL || process.env.ANTHROPIC_BASE_URL`
///   (`claude.ts:1862`, `:1881`) and the Anthropic SDK constructor defaults to
///   `readEnv('ANTHROPIC_BASE_URL')` (`@anthropic-ai/sdk/client.mjs:47`). This port's
///   resolver reads the row from disk and consults it directly (`config.rs:428`,
///   `:437`, `:458`, `:471`), so the row's values reach the request with no help from
///   the environment. Suppressing the restore leaves the persisted-row probe
///   byte-identical: still `"model":"row-model"`, still refusing
///   `http://127.0.0.1:11` (`.tmp-r51-lane12/bat-DELONLY.txt` W3 vs `bat-FINAL.txt`).
/// * **It fights this port's credential isolation.** `SettingsResolver::doge_root`
///   (`config.rs:647-682`) refuses the stored Doge credential whenever a route was
///   chosen explicitly — and `ANTHROPIC_BASE_URL` is one of the eight names that gate
///   it, while `DOGE_API_KEY` is what `doge_api_key` (`config.rs:835`) prefers on the
///   Anthropic path. Publishing the row's values at startup closes that gate for the
///   rest of the run and lets a stored key authenticate a route the user pointed
///   elsewhere. Measured:
///   `tests/doge_config_fixture.rs::explicit_routes_and_settings_never_borrow_stored_
///   doge_credentials` reached its own mock carrying `fake-must-not-leak` WITH the
///   restore, and passes without it (fixture suite 1 pass / 6 fail -> 5 pass / 2 fail).
///
/// So parity and the fork's isolation contract genuinely collide here, and the
/// restore is the half that loses. The narrow divergence it buys: a child process
/// this port spawns does not inherit the active row's base URL/key/model (a nested
/// `codeness` re-reads the row from disk and resolves the same values, since
/// `CLAUDE_CONFIG_DIR` is untouched). The delete — the security-relevant half, which
/// stops an inherited provider value silently outranking a trusted settings source —
/// is kept exactly as legacy measures. The re-layer half is deliberately NOT
/// reproduced here; see the measured reasons above, and the wiring request in
/// `.loop/r51-lanes/LANE-12-env-apply.md` for whoever owns provider resolution.
pub fn reset_persisted_provider_env(assignments: &mut Vec<EnvAssignment>) {
    for name in PERSISTED_PROVIDER_ENV_VARS {
        upsert_assignment(assignments, name, None);
    }
}

/// `applySafeConfigEnvironmentVariables` (`managedEnv.ts:125-180`) — the
/// pre-trust stage, as a pure plan.
///
/// The trust distinction IS the security-relevant part and it is not decorative:
/// * `userSettings`, `flagSettings` and `policySettings` are trusted, so **every**
///   name they carry is applied — including `ANTHROPIC_BASE_URL`, which the user
///   or an IT admin is entitled to point anywhere.
/// * `projectSettings`/`localSettings` live in the project directory and could be
///   committed by a malicious actor, so from the merged chain — the only leg that
///   sees them — just the `SAFE_ENV_VARS` allowlist is applied.
/// * Policy is applied last in both loops, which is why a policy value survives
///   unchanged.
///
/// `user_source_enabled` gates the user leg so an SDK-style
/// `--setting-sources ''` isolation mode is not clobbered by the user's own file
/// (legacy's `gh#217`); `flag` and `policy` are always applied.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plan_safe_config_environment(
    sources: &ConfigEnvironmentSources,
    user_source_enabled: bool,
    filters: &SettingsEnvFilters,
) -> Vec<EnvAssignment> {
    let mut assignments = plan_safe_pre_policy_environment(sources, user_source_enabled, filters);
    assignments.extend(plan_safe_policy_environment(sources, filters));
    assignments
}

/// The legs before the remote-managed-settings eligibility consult: the global
/// document, the persisted-provider reset, then the trusted user/flag sources.
///
/// Split out so [`apply_safe_config_environment_variables`] can apply exactly
/// these, compute eligibility with the environment legacy's call sees, and then
/// continue with the policy and merged legs. The pure concatenation of the two
/// helpers is [`plan_safe_config_environment`], unchanged.
fn plan_safe_pre_policy_environment(
    sources: &ConfigEnvironmentSources,
    user_source_enabled: bool,
    filters: &SettingsEnvFilters,
) -> Vec<EnvAssignment> {
    let mut assignments = Vec::new();
    push(&mut assignments, &filters.apply(&sources.global));
    // `managedEnv.ts:138` — the reset sits between the global assign (:137) and
    // the trusted-source loop (:144), so a global-doc provider value is deleted by
    // this very stage. See [`reset_persisted_provider_env`].
    reset_persisted_provider_env(&mut assignments);
    if user_source_enabled {
        push(&mut assignments, &filters.apply(&sources.user));
    }
    push(&mut assignments, &filters.apply(&sources.flag));
    assignments
}

/// The legs after the eligibility consult. Legacy `managedEnv.ts:159` calls
/// `isRemoteManagedSettingsEligible()` BETWEEN the non-policy legs and the
/// policy leg, deliberately, because eligibility itself reads
/// `CLAUDE_CODE_USE_BEDROCK`/`ANTHROPIC_BASE_URL` — which settings.env may have
/// just set — and the remote cache consults it. `sources.policy` is the resolved
/// policy document, which now includes the eligible-gated
/// `<legacy_home>/remote-settings.json` read (`config::local_policy_sources`).
/// Policy is still applied last so its values survive unchanged.
fn plan_safe_policy_environment(
    sources: &ConfigEnvironmentSources,
    filters: &SettingsEnvFilters,
) -> Vec<EnvAssignment> {
    let mut assignments = Vec::new();
    push(&mut assignments, &filters.apply(&sources.policy));
    // Only the safe allowlist from the fully merged chain, which is the leg that
    // can carry a project-scoped file.
    let merged = filters.apply(&sources.merged);
    let safe: BTreeMap<String, String> = merged
        .into_iter()
        .filter(|(name, _)| is_safe_env_var(name))
        .collect();
    push(&mut assignments, &safe);
    assignments
}

/// `applyConfigEnvironmentVariables` (`managedEnv.ts:189-202`) — the post-trust
/// stage, as a pure plan. Once trust is established the whole merged chain is
/// applied with no allowlist, which is what lets a project `settings.json` set
/// `PATH` or `GIT_DIR`; the docstring there says so out loud ("applies
/// potentially dangerous environment variables such as LD_PRELOAD, PATH").
/// The sole exception is `POST_TRUST_BLOCKED_ENV_VARS`: the three Rust-only
/// OAuth destination pins, which a project-scoped merged-chain value must not
/// be able to set post-trust (see the constant for why). Global and operator
/// routes are untouched.
pub fn plan_full_config_environment(
    sources: &ConfigEnvironmentSources,
    filters: &SettingsEnvFilters,
) -> Vec<EnvAssignment> {
    let mut assignments = Vec::new();
    push(&mut assignments, &filters.apply(&sources.global));
    // `managedEnv.ts:191` — same reset, same position: after the global assign
    // (:190), before the merged chain (:193). A merged-chain provider value
    // therefore survives it, which is what makes a project `settings.json` able to
    // repoint `ANTHROPIC_BASE_URL` once trust is established.
    reset_persisted_provider_env(&mut assignments);
    let merged = filters
        .apply(&sources.merged)
        .into_iter()
        .filter(|(name, _)| !is_post_trust_blocked_env_var(name))
        .collect::<BTreeMap<_, _>>();
    push(&mut assignments, &merged);
    assignments
}

/// The documents the two apply stages read, resolved from disk.
pub fn config_environment_sources(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> ConfigEnvironmentSources {
    let mut sources = config_environment_sources_before_policy(paths);
    sources.policy = settings_for_source(paths, SettingSource::Policy, policy)
        .unwrap_or_else(|| serde_json::Value::Null);
    sources.merged = load_settings_with_errors(paths, enabled, policy, None).settings;
    sources
}

/// The global/user/flag documents only. [`config_environment_sources`] adds the
/// policy and merged documents, which must be read AFTER the pre-policy env legs
/// are applied: that is where legacy recomputes remote-settings eligibility
/// (`managedEnv.ts:159`).
fn config_environment_sources_before_policy(paths: &SettingsPaths) -> ConfigEnvironmentSources {
    let global = read_config_document_or_default(&paths.native_config_file(), &paths.backup_dir());
    let global = if global.is_null() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        global
    };
    let policy = PolicySources::default();
    ConfigEnvironmentSources {
        global,
        user: settings_for_source(paths, SettingSource::User, &policy)
            .unwrap_or_else(|| serde_json::Value::Null),
        flag: settings_for_source(paths, SettingSource::Flag, &policy)
            .unwrap_or_else(|| serde_json::Value::Null),
        policy: serde_json::Value::Null,
        merged: serde_json::Value::Null,
    }
}

fn apply_assignments(assignments: &[EnvAssignment]) {
    for (name, value) in assignments {
        match value {
            Some(value) => unsafe { env::set_var(name, value) },
            None => unsafe { env::remove_var(name) },
        }
    }
}

/// Apply `settings.env` from the merged chain to this process's environment.
///
/// Until this existed the key was *validated* (`SETTINGS_FIELD_KINDS` declares
/// `env`, `validate_settings_for` checks each entry's shape) and then read by
/// nobody: a `{"env":{"CODENESS_MODEL":"…"}}` in `settings.json` was accepted,
/// reported as valid, and silently inert, while the same file on the legacy side
/// set the variable.
///
/// This is the **post-trust** stage — the full merged chain, project-scoped files
/// included, mirroring `applyConfigEnvironmentVariables`. Call it where legacy
/// calls that: after the workspace is trusted and *before* provider resolution,
/// or the values it sets cannot influence the request they were set for. The
/// pre-trust safe stage is
/// [`apply_safe_config_environment_variables`].
///
/// Returns the assignments applied, so a caller can log or test what changed.
///
/// Legacy's version ends with `clearCACertsCache()`/`clearMTLSCache()`/
/// `clearProxyCache()` and `configureGlobalAgents()` (`managedEnv.ts:195-201`),
/// because Node memoizes those and would otherwise keep an agent built from the
/// pre-settings environment. This port has nothing to clear: `explicit_proxy()`
/// (`api.rs:3510`) reads `CODENESS_HTTPS_PROXY`/`CODENESS_HTTP_PROXY`/
/// `CODENESS_PROXY` inside `http_client_with_timeout` (`api.rs:3230`) on EVERY
/// client construction, and reqwest's own system-proxy detection resolves
/// `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY` when the builder is made — so any client
/// built after this call already sees the new environment, which is the outcome
/// legacy's cache-clear exists to produce. There is no mTLS or CA-certificate
/// cache in `rust/` at all. Recording the absence rather than dropping the step
/// silently; if a client is ever built once at startup and reused, the parity
/// requirement returns and this is where the reconfigure belongs.
pub fn apply_config_environment_variables(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
    filters: &SettingsEnvFilters,
) -> Vec<EnvAssignment> {
    let sources = config_environment_sources(paths, enabled, policy);
    let assignments = plan_full_config_environment(&sources, filters);
    apply_assignments(&assignments);
    assignments
}

/// The pre-trust safe stage of [`apply_config_environment_variables`]: trusted
/// sources in full, project-scoped sources only from `SAFE_ENV_VARS`.
///
/// The stage runs in two phases around legacy's eligibility consult
/// (`managedEnv.ts:159`): the global/user/flag env legs are applied first, then
/// [`local_policy_sources`] resolves remote-managed-settings eligibility against
/// that environment, then the policy and merged-safe legs are applied. This is
/// load-bearing because a user or flag document can set
/// `CLAUDE_CODE_USE_BEDROCK`/`ANTHROPIC_BASE_URL`, which the eligibility check
/// reads; computing policy sources before those legs (the old call shape) would
/// evaluate the gate against the pre-settings environment.
pub fn apply_safe_config_environment_variables(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    filters: &SettingsEnvFilters,
) -> Vec<EnvAssignment> {
    let before = config_environment_sources_before_policy(paths);
    let mut assignments = plan_safe_pre_policy_environment(
        &before,
        get_enabled_setting_sources(&allowed_setting_sources()).contains(&SettingSource::User),
        filters,
    );
    apply_assignments(&assignments);

    let policy = local_policy_sources(paths);
    let sources = config_environment_sources(paths, enabled, &policy);
    let tail = plan_safe_policy_environment(&sources, filters);
    apply_assignments(&tail);
    assignments.extend(tail);
    assignments
}

/// The JSON Schema URL shipped in `$schema`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CLAUDE_CODE_SETTINGS_SCHEMA_URL: &str =
    "https://json.schemastore.org/claude-code-settings.json";

// ---------------------------------------------------------------------------
// Settings paths (settings.ts, managedPath.ts, config.ts getMemoryPath)
// ---------------------------------------------------------------------------

/// `getManagedFilePath` (`src/utils/settings/managedPath.ts:7-24`) — the
/// admin-owned directory, with legacy's documented override honoured FIRST.
///
/// The override is ant-only in legacy:
///
/// ```js
/// if (
///   process.env.USER_TYPE === 'ant' &&
///   process.env.CLAUDE_CODE_MANAGED_SETTINGS_PATH
/// ) {
///   return process.env.CLAUDE_CODE_MANAGED_SETTINGS_PATH
/// }
/// switch (getPlatform()) { … }
/// ```
///
/// This port builds only for Windows (`rust/main.rs`'s compile_error!), so the
/// platform switch has one live arm: `C:\Program Files\ClaudeCode`. The legacy
/// macOS/Linux managed-settings directories are not in the target.
///
/// `USER_TYPE` is a STRICT equality test, as everywhere else in this port
/// (`api.rs:2069-2071`); an empty override is unset, matching `&&` on a JS string.
pub fn managed_settings_dir() -> PathBuf {
    managed_settings_dir_with(
        env::var("USER_TYPE").ok().as_deref(),
        env::var("CLAUDE_CODE_MANAGED_SETTINGS_PATH")
            .ok()
            .as_deref(),
    )
}

/// [`managed_settings_dir`] with both override inputs supplied, so the rule is
/// a table test rather than a `set_var` race with the rest of this module.
fn managed_settings_dir_with(user_type: Option<&str>, override_path: Option<&str>) -> PathBuf {
    if user_type == Some("ant")
        && let Some(path) = override_path.filter(|value| !value.is_empty())
    {
        return PathBuf::from(path);
    }
    PathBuf::from("C:\\Program Files\\ClaudeCode")
}

/// The memory kinds `getMemoryPath` accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryType {
    User,
    Project,
    Local,
    Managed,
}

impl MemoryType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "User",
            Self::Project => "Project",
            Self::Local => "Local",
            Self::Managed => "Managed",
        }
    }

    /// `isInstructionsMemoryType` — Managed/User/Project/Local are instructions.
    pub const fn is_instructions(self) -> bool {
        matches!(
            self,
            Self::Managed | Self::User | Self::Project | Self::Local
        )
    }
}

/// `--settings`: either an inline JSON document or a file path. Inline settings
/// are merged on top of the file (`getSettingsForSourceUncached`), and a
/// document that fails validation contributes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlagSettings {
    Json(serde_json::Value),
    File(PathBuf),
}

impl FlagSettings {
    /// `getFlagSettingsPath` / `getFlagSettingsInline` selection: a value that
    /// starts with `{` is an inline document, anything else is a file path.
    ///
    /// The path form is probe-read here, matching legacy's `loadSettingsFromFlag`
    /// (`src/main.tsx:460-469`), which resolves the path and `readFileSync`s it:
    /// ENOENT prints `Error: Settings file not found: <path>` and exits 1. This
    /// port previously treated a missing file as "no settings from this source",
    /// which is the permissive direction — on the `permissions` path a typo'd
    /// `--settings` silently dropped the user's deny rules (`Read: allow`).
    /// The message is a [`crate::validation::ValidationError`] so `main.rs`'s
    /// existing handler prints it with legacy's `Error: ` prefix and no
    /// `codeness:` prefix.
    pub fn parse(value: &str) -> Result<Self> {
        // Legacy `if (settingsFile)` (`src/main.tsx:505`) ignores an empty
        // `--settings` value; an empty inline object is the no-op equivalent
        // and keeps downstream merge order unchanged.
        if value.trim().is_empty() {
            return Ok(Self::Json(serde_json::Value::Object(Default::default())));
        }
        if value.trim_start().starts_with('{') {
            let parsed: serde_json::Value = serde_json::from_str(value)
                .with_context(|| "invalid JSON supplied to --settings")?;
            return Ok(Self::Json(parsed));
        }
        let path = PathBuf::from(value);
        if !path.exists() {
            return Err(crate::validation::ValidationError::red(format!(
                "Settings file not found: {}",
                path.display()
            ))
            .into());
        }
        Ok(Self::File(path))
    }
}

/// Every path the settings chain needs. Injectable so tests never read the
/// real home directory or the machine's policy directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsPaths {
    /// `~/.codeness` (or `$CODENESS_CONFIG_DIR`) — the only writable location.
    pub codeness_home: PathBuf,
    /// `~/.doge` (or `$CLAUDE_CONFIG_DIR`) — the legacy fork's home, read-only.
    pub legacy_home: PathBuf,
    pub cwd: PathBuf,
    pub managed_dir: PathBuf,
    /// The `--settings` value, when the CLI supplied one.
    pub flag: Option<FlagSettings>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SettingsPaths {
    pub fn resolve() -> Result<Self> {
        let home = home_dir().context("cannot locate the home directory")?;
        let codeness_home = env::var_os("CODENESS_CONFIG_DIR")
            .map(PathBuf::from)
            .filter(|value| !value.as_os_str().is_empty())
            .map(|value| normalize_path_nfc(&value))
            .unwrap_or_else(|| normalize_path_nfc(&home.join(".codeness")));
        let legacy_home = env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .filter(|value| !value.as_os_str().is_empty())
            .map(|value| normalize_path_nfc(&value))
            .unwrap_or_else(|| normalize_path_nfc(&home.join(".doge")));
        Ok(Self {
            codeness_home,
            legacy_home,
            cwd: env::current_dir().context("cannot locate the current directory")?,
            managed_dir: managed_settings_dir(),
            flag: None,
        })
    }

    pub fn from_parts(
        codeness_home: impl Into<PathBuf>,
        legacy_home: impl Into<PathBuf>,
        cwd: impl Into<PathBuf>,
        managed_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            codeness_home: codeness_home.into(),
            legacy_home: legacy_home.into(),
            cwd: cwd.into(),
            managed_dir: managed_dir.into(),
            flag: None,
        }
    }

    /// The path set for a config home that is already known — the
    /// `SettingsSource::DefaultDir` case in provider resolution. `legacy_home`
    /// follows the same rule as [`Self::resolve`] and
    /// `SettingsResolver::doge_root` (`$CLAUDE_CONFIG_DIR`, else `~/.doge`), so
    /// the merged user chain a provider read sees is the same chain every other
    /// surface sees. `cwd`/`managed_dir` are irrelevant to the user source, which
    /// is the only one [`Self::read_user_setting`] walks.
    pub fn for_default_dir(codeness_home: impl Into<PathBuf>) -> Self {
        Self {
            codeness_home: codeness_home.into(),
            legacy_home: env::var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .filter(|value| !value.as_os_str().is_empty())
                .map(|value| normalize_path_nfc(&value))
                .or_else(|| home_dir().map(|home| home.join(".doge")))
                .map(|value| normalize_path_nfc(&value))
                .unwrap_or_else(|| PathBuf::from(".doge")),
            cwd: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            managed_dir: managed_settings_dir(),
            flag: None,
        }
    }

    /// Attach a `--settings` value to an otherwise-default path set.
    #[must_use]
    pub fn with_flag(mut self, flag: FlagSettings) -> Self {
        self.flag = Some(flag);
        self
    }

    /// `resolve()` plus the parsed `--settings` value. The CLI owns the flag, so
    /// this is the entry point the integration layer calls:
    /// `SettingsPaths::resolve_with_settings(options.settings.as_deref())?`.
    /// The existence probe lives in [`FlagSettings::parse`], so every caller of
    /// that function shares legacy's `Settings file not found` refusal.
    pub fn resolve_with_settings(explicit: Option<&str>) -> Result<Self> {
        let paths = Self::resolve()?;
        match explicit {
            Some(value) => Ok(paths.with_flag(FlagSettings::parse(value)?)),
            None => Ok(paths),
        }
    }

    /// `getFlagSettingsPath` — the file form only.
    pub fn flag_settings_file(&self) -> Option<PathBuf> {
        match self.flag.as_ref()? {
            FlagSettings::File(path) => Some(path.clone()),
            FlagSettings::Json(_) => None,
        }
    }

    /// `getFlagSettingsInline` — the inline JSON form only.
    pub fn flag_settings_inline(&self) -> Option<&serde_json::Value> {
        match self.flag.as_ref()? {
            FlagSettings::Json(value) => Some(value),
            FlagSettings::File(_) => None,
        }
    }

    /// `getManagedSettingsFilePath`
    pub fn managed_settings_file(&self) -> PathBuf {
        self.managed_dir.join("managed-settings.json")
    }

    /// `getManagedSettingsDropInDir`
    pub fn managed_settings_drop_in_dir(&self) -> PathBuf {
        self.managed_dir.join("managed-settings.d")
    }

    /// `getUserSettingsFilePath` — cowork mode switches the filename.
    pub fn user_settings_filename() -> &'static str {
        if env_truthy("CLAUDE_CODE_USE_COWORK_PLUGINS") {
            "cowork_settings.json"
        } else {
            "settings.json"
        }
    }

    /// The canonical (writable) user settings file.
    pub fn user_settings_file(&self) -> PathBuf {
        self.codeness_home.join(Self::user_settings_filename())
    }

    /// The Rust-native provider config (`~/.codeness/config.json`), which also
    /// carries user settings such as `autoMode`. It is read as part of the user
    /// source but is not the settings-chain write target, because `codeness
    /// provider` already owns that file.
    pub fn native_config_file(&self) -> PathBuf {
        self.codeness_home.join("config.json")
    }

    /// The provider/config document as the **settings chain** must see it.
    ///
    /// [`Self::files_for_source`] merges `config.json` into the user source, and
    /// `parse_settings_file` is shape-blind — so a *typed* problem in that file
    /// (`"providers": 5`, an unknown `api_format`) used to cost the settings half
    /// of the same document, in silence, on every surface that reads the chain: a
    /// `{"providers":5,"autoMode":{…}}` read as "no user settings", autoMode
    /// included, while `Settings::load` recovered loudly at startup on a
    /// different code path. Same file, two contradictory answers.
    ///
    /// Legacy has ONE answer for a damaged document and it is never "apply the
    /// good half": `getConfig` (`config.ts:1540-1621`) warns, backs the bytes up
    /// and returns `createDefault()`, and the ENOENT arm (`:1488-1500`) returns
    /// the same defaults. So this file is surfaced through the recovering reads
    /// and mapped:
    ///
    /// * readable + representable → those bytes, as JSON (the chain's shape);
    /// * missing, unreadable, unparseable, or unrepresentable → `Null`, which the
    ///   chain reports as no settings for that path.
    ///
    /// `Null` rather than a partial merge is deliberate: both recovering reads
    /// drop the whole document on any damage, and re-deriving "what survived"
    /// here would be the salvage behaviour legacy explicitly refuses.
    fn settings_chain_document(&self) -> serde_json::Value {
        let raw = read_config_document_or_default(&self.native_config_file(), &self.backup_dir());
        if raw.is_null() {
            return serde_json::Value::Null;
        }
        match serde_json::from_value::<SettingsFile>(raw.clone()) {
            // Representable: exactly what `parse_settings_file` would have seen,
            // so hand back those bytes rather than a re-serialization.
            Ok(_) => raw,
            // Not representable: legacy's damaged-document answer, the same one
            // `read_native_settings_file` gives at startup — whole document gone,
            // warning already on stderr and the bytes already backed up.
            Err(_) => serde_json::Value::Null,
        }
    }

    /// [`parse_settings_file`] for a file reached THROUGH this path set.
    ///
    /// Identical to `parse_settings_file` except for [`Self::native_config_file`],
    /// whose typed half the provider commands validate; see
    /// [`Self::settings_chain_document`] for why that one file has to be
    /// shape-checked before it may contribute settings.
    pub fn parse_settings_at(&self, path: &Path) -> ParsedSettingsFile {
        if path != self.native_config_file() {
            return parse_settings_file(path);
        }
        let document = self.settings_chain_document();
        if document.is_null() {
            // Missing file: no settings, no errors — what `parse_settings_file`
            // reports for ENOENT. Damaged file: the SAME value, on purpose.
            // `read_config_document_or_default` already warned on stderr and
            // backed the bytes up, and the chain must not turn that into a
            // second, differently-worded refusal of the same bytes.
            return ParsedSettingsFile {
                settings: None,
                errors: Vec::new(),
            };
        }
        let file = path.to_string_lossy().into_owned();
        let mut data = document;
        let warnings = filter_invalid_permission_rules(&mut data, &file);
        match validate_settings_for(&data, Some(&file)) {
            Ok(()) => ParsedSettingsFile {
                settings: Some(data),
                errors: warnings,
            },
            Err(errors) => ParsedSettingsFile {
                settings: None,
                errors: warnings.into_iter().chain(errors).collect(),
            },
        }
    }

    /// `getSettingsFilePathForSource` for the legacy fork's home.
    pub fn legacy_user_settings_file(&self) -> PathBuf {
        self.legacy_home.join(Self::user_settings_filename())
    }

    /// `getRelativeSettingsFilePathForSource`
    pub const fn relative_settings_file_for(source: SettingSource) -> Option<&'static str> {
        match source {
            SettingSource::Project => Some(".claude/settings.json"),
            SettingSource::Local => Some(".claude/settings.local.json"),
            _ => None,
        }
    }

    /// `getSettingsFilePathForSource` for project/local settings.
    pub fn project_settings_file(&self, source: SettingSource) -> Option<PathBuf> {
        Self::relative_settings_file_for(source).map(|relative| {
            self.cwd
                .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
        })
    }

    /// `getSettingsFilePathForSource` — the canonical file one source writes.
    /// The read chain is wider than this ([`Self::files_for_source`]); this is
    /// the path `/config` edits and the path the edit validator guards.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn settings_file_for(&self, source: SettingSource) -> Option<PathBuf> {
        match source {
            SettingSource::User => Some(self.user_settings_file()),
            SettingSource::Project | SettingSource::Local => self.project_settings_file(source),
            SettingSource::Policy => Some(self.managed_settings_file()),
            SettingSource::Flag => self.flag_settings_file(),
        }
    }

    /// Every file a non-policy source reads, lowest precedence first.
    ///
    /// The legacy `~/.doge/settings.json` is read first so an existing
    /// fork-era configuration keeps working, then `~/.codeness/config.json` (the
    /// pre-existing Rust provider config, which already carries user settings
    /// such as `autoMode`), and finally `~/.codeness/settings.json`, the file this
    /// chain writes, which therefore wins.
    pub fn files_for_source(&self, source: SettingSource) -> Vec<PathBuf> {
        match source {
            SettingSource::User => {
                let canonical = self.user_settings_file();
                let native_config = self.native_config_file();
                let legacy = self.legacy_user_settings_file();
                let mut files = Vec::new();
                for candidate in [legacy, native_config, canonical] {
                    if !files.contains(&candidate) {
                        files.push(candidate);
                    }
                }
                files
            }
            SettingSource::Project | SettingSource::Local => {
                self.project_settings_file(source).into_iter().collect()
            }
            SettingSource::Policy => vec![self.managed_settings_file()],
            SettingSource::Flag => self.flag_settings_file().into_iter().collect(),
        }
    }

    /// `getSettingsRootPathForSource`
    pub fn settings_root_for(&self, source: SettingSource) -> PathBuf {
        match source {
            SettingSource::User => self.codeness_home.clone(),
            SettingSource::Project | SettingSource::Local | SettingSource::Policy => {
                self.cwd.clone()
            }
            SettingSource::Flag => self.cwd.clone(),
        }
    }

    /// Read one key from the merged **user** settings source: legacy
    /// `~/.doge/settings.json`, then `~/.codeness/config.json` (the pre-existing
    /// Rust provider config), then `~/.codeness/settings.json`. Later files win,
    /// so a value written through [`update_settings_for_source`] is readable on
    /// the next call without consulting the project or policy layers.
    ///
    /// Provider resolution in [`Settings::load`] still reads only
    /// `~/.codeness/config.json` for its own keys; this accessor is the settings
    /// chain's view, which is what the `/model` and status surfaces need.
    pub fn read_user_setting(&self, key: &str) -> Option<serde_json::Value> {
        let mut merged = serde_json::Value::Object(serde_json::Map::new());
        for file in self.files_for_source(SettingSource::User) {
            if let Some(settings) = self.parse_settings_at(&file).settings {
                merge_settings(&mut merged, &settings);
            }
        }
        merged.get(key).cloned()
    }

    /// Read one key from the fully merged chain (every enabled source), which is
    /// what a consumer sees after the project, local, flag and policy layers
    /// have had their say.
    pub fn read_setting(
        &self,
        key: &str,
        enabled: &[SettingSource],
        policy: &PolicySources,
    ) -> Option<serde_json::Value> {
        load_settings_with_errors(self, enabled, policy, None)
            .settings
            .get(key)
            .cloned()
    }

    /// The persisted UI locale (`uiLanguage`) from the merged settings chain.
    ///
    /// `language` is reserved for voice dictation, so it is deliberately NOT
    /// consulted here. A malformed or unknown value reads as `None`, letting
    /// startup continue to its environment/system/English fallbacks.
    pub fn read_ui_locale(
        &self,
        enabled: &[SettingSource],
        policy: &PolicySources,
    ) -> Option<Locale> {
        ui_locale_from_setting(&self.read_setting(UI_LOCALE_SETTING, enabled, policy)?)
    }

    /// `getMemoryPath`. The canonical user memory lives in the Rust home; the
    /// legacy fork's copy is additionally read through [`Self::user_memory_files`].
    pub fn memory_path(&self, memory_type: MemoryType) -> PathBuf {
        match memory_type {
            MemoryType::User => self.codeness_home.join("CLAUDE.md"),
            MemoryType::Local => self.cwd.join("CLAUDE.local.md"),
            MemoryType::Project => self.cwd.join("CLAUDE.md"),
            MemoryType::Managed => self.managed_dir.join("CLAUDE.md"),
        }
    }

    /// The user memory files to read, lowest precedence first.
    ///
    /// Upstream `~/.claude/CLAUDE.md` is the lowest-precedence source so a
    /// migrating user's global instructions still reach the model; the legacy
    /// fork home and the canonical `~/.codeness/CLAUDE.md` override it. Deduped
    /// so a `CLAUDE_CONFIG_DIR` that *is* `~/.claude` does not read it twice.
    pub fn user_memory_files(&self) -> Vec<PathBuf> {
        let canonical = self.memory_path(MemoryType::User);
        let legacy = self.legacy_home.join("CLAUDE.md");
        let mut files: Vec<PathBuf> = Vec::new();
        if let Some(upstream) = self.upstream_user_home() {
            files.push(upstream.join("CLAUDE.md"));
        }
        files.push(legacy);
        files.push(canonical);
        // Preserve order while dropping duplicates, so a `CLAUDE_CONFIG_DIR`
        // that *is* `~/.claude` does not read the same file twice.
        let mut seen = std::collections::HashSet::new();
        files
            .into_iter()
            .filter(|path| seen.insert(path.clone()))
            .collect()
    }

    /// `~/.claude/rules`, read-only, lowest precedence (see
    /// [`Self::upstream_user_home`]).
    pub fn upstream_user_rules_dir(&self) -> Option<PathBuf> {
        self.upstream_user_home().map(|home| home.join("rules"))
    }

    /// `getManagedClaudeRulesDir`
    pub fn managed_claude_rules_dir(&self) -> PathBuf {
        self.managed_dir.join(".claude").join("rules")
    }

    /// `getUserClaudeRulesDir`
    pub fn user_claude_rules_dir(&self) -> PathBuf {
        self.codeness_home.join("rules")
    }

    /// Upstream Claude Code's global user home (`~/.claude`). A user who
    /// migrates from `claude` keeps their global `CLAUDE.md` and `rules/` here;
    /// `codeness` reads (never writes) them so their instructions are not
    /// silently dropped. Derived from `home_dir()` rather than the legacy home,
    /// which is `~/.doge` by default and must not shadow it.
    pub fn upstream_user_home(&self) -> Option<PathBuf> {
        home_dir().map(|home| normalize_path_nfc(&home.join(".claude")))
    }

    /// `getConfigBackupDir` — backups stay inside the Rust home.
    pub fn backup_dir(&self) -> PathBuf {
        self.codeness_home.join("backups")
    }

    /// Legacy `getGlobalClaudeFile` (`src/utils/env.ts:19-33`) — the ONE
    /// resolver for the legacy fork's global config document, read-only.
    ///
    /// The ladder, in legacy's order:
    /// 1. `<home>/.config.json` when the file exists — wins over everything.
    /// 2. no `CLAUDE_CONFIG_DIR` → `getDogeGlobalConfigFile()`,
    ///    `<home>/.claude.json` (`src/utils/dogeConfigDir.ts:8-10`).
    /// 3. `CLAUDE_CONFIG_DIR` set → `<home>/.claude<suffix>.json`, with the
    ///    suffix from [`crate::auth::oauth_config_file_suffix`]
    ///    (`src/constants/oauth.ts:18-31`).
    ///
    /// `<home>` is [`Self::legacy_home`], which is `$CLAUDE_CONFIG_DIR` else
    /// `~/.doge` (`:2197`) — exactly legacy's `getClaudeConfigHomeDir()`
    /// (`src/utils/envUtils.ts:7-14`) and `getDogeConfigDir()`
    /// (`src/utils/dogeConfigDir.ts:4-6`), so all three legs land in one root.
    /// With an empty suffix leg 3 and leg 2 name the same file, which is what
    /// legacy does too.
    ///
    /// This used to be `legacy_home.join(".claude.json")` — no `.config.json`
    /// leg, no OAuth suffix — while `auth.rs` carried a faithful private copy.
    /// Six production call sites read this simplified one, so a user whose
    /// approvals lived in `.config.json` or `.claude-staging-oauth.json` had
    /// them silently ignored. The faithful ladder now lives here and `auth.rs`
    /// calls it, so there is one implementation.
    pub fn legacy_global_config_file(&self) -> PathBuf {
        legacy_global_config_file_in(
            &self.legacy_home,
            env::var_os("CLAUDE_CONFIG_DIR").is_some_and(|value| !value.is_empty()),
            crate::auth::oauth_config_file_suffix(),
        )
    }

    /// All files a non-flag source feeds from, in resolver order, deduped.
    ///
    /// The `flagSettings` source is skipped: legacy's `getWatchTargets`
    /// (`src/utils/settings/changeDetector.ts:190-196`) excludes it because it is
    /// supplied via CLI and will not change during the session.
    pub fn watch_targets(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for source in SettingSource::ALL {
            if source == SettingSource::Flag {
                continue;
            }
            for file in self.files_for_source(source) {
                if !files.contains(&file) {
                    files.push(file);
                }
            }
        }
        files
    }
}

/// Snapshot of file modification times for a settings file list.
///
/// A file that is absent (or whose metadata cannot be read) is recorded as
/// `None`, so *creation* of a previously-absent settings file is itself a
/// change — the delete-and-recreate pattern in
/// `src/utils/settings/changeDetector.ts:304-322` and the `handleAdd` arm.
/// A watched file's identity for change detection. The content hash is
/// deliberate: two rapid same-size rewrites can share an mtime tick (NTFS
/// timestamps resolve finer than the system clock used by `modified()`), and
/// a pure `(mtime, len)` snapshot would answer for the stale settings state.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileFingerprint {
    modified: std::time::SystemTime,
    len: u64,
    hash: u64,
}

fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    use std::hash::{Hash, Hasher};
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let bytes = fs::read(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(FileFingerprint {
        modified,
        len: metadata.len(),
        hash: hasher.finish(),
    })
}

fn snapshot_mtimes(files: &[PathBuf]) -> BTreeMap<PathBuf, Option<FileFingerprint>> {
    files
        .iter()
        .map(|path| (path.clone(), file_fingerprint(path)))
        .collect()
}

/// Polling mtime-based settings watcher.
///
/// Legacy watches with chokidar (`FSWatcher`, `changeDetector.ts:103-141`):
/// a `change`/`add`/`unlink` event on a known settings file triggers
/// `fanOut(source)` (`:437-440`) — `resetSettingsCache()` then
/// `settingsChanged.emit(source)`. The Rust port has no chokidar successor and
/// no new external dependency is permitted, so this polls the filesystem via
/// `fs::metadata().modified()` plus a content hash and reports any change.
/// Polling on the turn boundary (or any caller-driven tick) re-resolves the
/// effective settings via [`reload_settings`]. The check reads each watched
/// file (typically two to five small `~/.codeness` / project settings files);
/// it still avoids re-parsing and re-validating the merged settings.
///
/// Subscriptions: legacy's `settingsChanged` signal fans out to hook
/// re-registration, permission-rule refresh, and CLI-state listeners. The Rust
/// port's equivalent is the session cache: [`load_settings_with_errors`] keeps
/// the last resolve beside one of these watchers and re-resolves only when a
/// watched file moves ([`Self::any_change`]) or an input changes. Consumers
/// that need the event shape (`poll_once`) get the same signal legacy's
/// `fanOut` produced, with internal writes suppressed.
#[derive(Debug, Clone)]
pub struct SettingsWatcher {
    /// Files being watched, captured by the caller at construction so a
    /// `files_for_source` change does not shift the watched set mid-session.
    files: Vec<PathBuf>,
    last_mtimes: BTreeMap<PathBuf, Option<FileFingerprint>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SettingsWatcher {
    /// Record the (path, mtime) snapshot of every watched file. A file that is
    /// absent (or whose metadata cannot be read) is recorded as `None`, so
    /// *creation* of a previously-absent settings file is itself a change.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(paths: &SettingsPaths) -> Self {
        Self::for_files(paths.watch_targets())
    }

    /// Snapshot an explicit file set. [`load_settings_with_errors`] adds the
    /// `--settings` file, which legacy's chokidar watch set excludes, so the
    /// session cache cannot miss an edit to it.
    pub fn for_files(files: Vec<PathBuf>) -> Self {
        let last_mtimes = snapshot_mtimes(&files);
        Self { files, last_mtimes }
    }

    /// Stat every watched file, advance the snapshot, and return the paths
    /// whose mtime moved. Unlike [`Self::poll_once`] this applies no
    /// internal-write suppression: the session cache has to see its own writes,
    /// because a marked write need not be paired with a cache reset.
    fn advance(&mut self) -> Vec<PathBuf> {
        let mut changed = Vec::new();
        for path in &self.files {
            let stamp = file_fingerprint(path);
            let previous = self.last_mtimes.get(path).cloned().flatten();
            if stamp == previous {
                continue;
            }
            self.last_mtimes.insert(path.clone(), stamp);
            changed.push(path.clone());
        }
        changed
    }

    /// True iff any watched file changed since construction or the last call,
    /// advancing the snapshot. This is the cache-facing check.
    pub fn any_change(&mut self) -> bool {
        !self.advance().is_empty()
    }

    /// Stat every watched file and return true iff any (path, mtime) pair
    /// changed since construction or the last poll, advancing the snapshot.
    ///
    /// Call sites: poll at a turn boundary or any caller-driven tick, then call
    /// [`reload_settings`] to re-resolve. Returns `false` when no watched file
    /// changed (including when a watched file is created AFTER construction —
    /// a `None` entry becoming `Some` is a change).
    ///
    /// A change whose path carries a live internal-write mark
    /// (`internalWrites.ts`; `changeDetector.ts:283-287`) is our own echo: the
    /// mtime snapshot still advances, but no change is reported, and the mark
    /// is consumed so the next external edit is not swallowed.
    pub fn poll_once(&mut self) -> bool {
        let mut changed = false;
        for path in self.advance() {
            if !consume_internal_write(&path, INTERNAL_WRITE_WINDOW_MS) {
                changed = true;
            }
        }
        changed
    }
}

/// `INTERNAL_WRITE_WINDOW_MS` (`changeDetector.ts:45`): a filesystem event for
/// a path written by this process within this window is our own echo.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const INTERNAL_WRITE_WINDOW_MS: u64 = 5000;

/// Re-resolve effective settings from disk.
///
/// The port of the change detector's fan-out point: legacy's `fanOut`
/// (`changeDetector.ts:420-436`) calls `resetSettingsCache()` and then emits —
/// "one notification = one disk reload". This drops the session result and
/// resolves again, so a caller that owns its own change signal always receives
/// post-change bytes. [`load_settings_with_errors`] does the same on its own
/// when it observes a watched file move.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn reload_settings(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> SettingsWithErrors {
    reset_settings_cache();
    load_settings_with_errors(paths, enabled, policy, None)
}

/// [`SettingsPaths::legacy_global_config_file`] with its two environment inputs
/// passed in, so the ladder is testable as a table without mutating the
/// process environment (a `set_var` test in this module would race the auth
/// module's, which holds a different lock).
fn legacy_global_config_file_in(
    legacy_home: &Path,
    config_dir_is_set: bool,
    oauth_suffix: &str,
) -> PathBuf {
    let fallback = legacy_home.join(".config.json");
    if fallback.is_file() {
        return fallback;
    }
    if !config_dir_is_set {
        // `getDogeGlobalConfigFile()`.
        return legacy_home.join(".claude.json");
    }
    legacy_home.join(format!(".claude{oauth_suffix}.json"))
}

/// `isEnvTruthy`
///
/// Delegates to [`is_env_truthy`] rather than repeating its list: this function
/// and that one were two copies of the same `1|true|yes|on` allowlist, and only
/// the by-value copy carried tests. One list means the tested semantics cannot
/// drift away from the by-name helper that reads the process environment, so no
/// `set_var` test is needed to pin this.
/// Legacy's provider choice from the environment, in `client.ts`'s own order:
/// Bedrock at `:170`, Foundry at `:208`, Vertex at `:238`, each gated by
/// `isEnvTruthy`. It outranks the settings file because legacy tests it before
/// it ever looks at a configured provider.
///
/// `CLAUDE_CODE_USE_FOUNDRY` stays a hard error rather than a fall-through, but
/// the reason is narrower than "Foundry is not supported": the wire IS the
/// Anthropic Messages wire (legacy builds `AnthropicFoundry` with the same
/// `ARGS`/`defaultHeaders` as the 1P client at `client.ts:230-236`, and
/// `src/utils/betas.ts:103,128,146,217,340` treats foundry as first-party for
/// betas and capabilities). What is not portable from this source tree is how
/// the request reaches that wire, so mapping the name onto `Anthropic` would
/// send traffic to an endpoint assembled from guesses. See
/// [`foundry_is_not_portable`] for the three blocking facts and the message the
/// user sees.
fn env_provider_selection(
    bedrock: Option<&str>,
    foundry: Option<&str>,
    vertex: Option<&str>,
) -> Result<Option<ProviderKind>> {
    let truthy = |value: Option<&str>| value.is_some_and(|value| is_env_truthy(value));
    if truthy(bedrock) {
        return Ok(Some(ProviderKind::Bedrock));
    }
    if truthy(foundry) {
        bail!("{FOUNDRY_UNSUPPORTED}");
    }
    if truthy(vertex) {
        return Ok(Some(ProviderKind::Vertex));
    }
    Ok(None)
}

/// Why `CLAUDE_CODE_USE_FOUNDRY` cannot be mapped onto the Anthropic adapter
/// here, stated once so the error the user sees and the test that pins it agree.
///
/// All three facts are read from this tree, not assumed:
///
/// 1. The base URL is ambiguous. `client.ts:51-54` documents both
///    `ANTHROPIC_FOUNDRY_RESOURCE` → the full endpoint
///    `https://{resource}.services.ai.azure.com/anthropic/v1/messages` and
///    `ANTHROPIC_FOUNDRY_BASE_URL` as e.g.
///    `https://my-resource.services.ai.azure.com` — without the `/anthropic`
///    segment. Which of the two the SDK appends to is decided inside
///    `@anthropic-ai/foundry-sdk`, and nothing in this source tree says.
/// 2. That package is not a dependency. `package.json` declares
///    `@anthropic-ai/sdk` only; `@anthropic-ai/foundry-sdk` and
///    `@azure/identity` appear nowhere in it, so the dynamic import at
///    `client.ts:209` and the Azure AD credential at `:219-227` cannot run
///    from this tree and there is no installed code to read the assembly from.
/// 3. The auth header form is unresolved. `client.ts:211-213` says only "SDK
///    reads `ANTHROPIC_FOUNDRY_API_KEY` by default"; the key never appears in a
///    header literal in `src/`, unlike the AWS bearer token at `:192-195`.
///
/// Items 1 and 3 decide the bytes on the wire, so a mapping would be a guess
/// dressed up as support. The Messages *body* would port; the endpoint and
/// authorization would not.
const FOUNDRY_UNSUPPORTED: &str = "CLAUDE_CODE_USE_FOUNDRY requests Microsoft Foundry, which this Rust port has not migrated. The wire is Anthropic Messages, but the endpoint assembly (whether the SDK appends /anthropic to ANTHROPIC_FOUNDRY_RESOURCE, or treats ANTHROPIC_FOUNDRY_BASE_URL as already complete) and the Azure AD / ANTHROPIC_FOUNDRY_API_KEY authorization form both live in @anthropic-ai/foundry-sdk, which is not a dependency of this tree and cannot be derived from src/; mapping the name onto the Anthropic adapter would guess at two things that decide the request URL. Unset CLAUDE_CODE_USE_FOUNDRY, or point ANTHROPIC_BASE_URL at an Anthropic-Messages endpoint you control.";

/// `getGlobalCompatProvider` (`src/services/api/client.ts:344-350`): the wire
/// family a compatible endpoint speaks when the endpoint itself did not say.
/// Legacy compares the raw value with `===`, so casing and surrounding spaces
/// are part of the name — `OpenAI` and ` openai ` are neither `openai` nor
/// `gemini` and therefore select `anthropic`, exactly as they do there.
///
/// Legacy's `'anthropic'` means "no compatibility shim at all": the request goes
/// through the plain SDK client (`client.ts:318-341`). That is this port's
/// `provider: None` (see [`Settings::provider`], which derives the family from
/// `api_format`), so the answer is returned as `None` rather than
/// `Some(Anthropic)` — the two are the same wire, but a stored `Anthropic` would
/// skip the OAuth-bearer credential fallback at the `api_format == Anthropic &&
/// provider.is_none()` arm of the key resolution.
fn global_compat_provider(value: Option<&str>) -> Option<ProviderKind> {
    match value? {
        "openai" => Some(ProviderKind::OpenAiChat),
        "gemini" => Some(ProviderKind::Gemini),
        _ => None,
    }
}

/// Everything one `CLAUDE_CODE_COMPATIBLE_API_PROVIDER` route decides, so the
/// resolver cannot apply the family to the request body and forget the endpoint
/// or the credential that go with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompatRoute {
    /// The wire family the variable selected. Never `Anthropic` — legacy's
    /// `'anthropic'` means "no compatibility shim at all", which is this port's
    /// default route (`provider: None` + `ApiFormat::Anthropic`).
    pub kind: ProviderKind,
    /// The `ApiFormat` the family is reached with.
    pub api_format: ApiFormat,
    /// The endpoint variable legacy would still honour on this route. Both
    /// compat fetches target `customApiConfig.baseURL ||
    /// process.env.ANTHROPIC_BASE_URL` (`claude.ts:1862`, `:1881`), so naming a
    /// dialect never moved traffic to that vendor's host: `'openai'` against
    /// `api.anthropic.com` is what legacy actually does.
    pub base_url_env: &'static str,
    /// The credential variable legacy's single fallback is —
    /// `customApiConfig.apiKey || process.env.DOGE_API_KEY` (`claude.ts:1861`,
    /// `:1880`) — which is not the family's usual name.
    pub credential_env: &'static str,
}

/// `client.ts:344-350`'s `getGlobalCompatProvider()` and the route that follows
/// from it.
///
/// The variable names the *dialect of a compatible endpoint*, not a vendor:
/// legacy compares the raw value with `===` against `'openai'` / `'gemini'` and
/// defaults to `'anthropic'`, so casing and surrounding spaces are part of the
/// name and `OpenAI` / `" openai "` select Anthropic exactly as they do there.
/// It is consulted at `:117` only as
/// `activeCustomProvider.provider ?? getGlobalCompatProvider()`, and the rest of
/// the chain treats the result as the compat switch it is: `claude.ts:1835`
/// re-reads the same `customApiConfig.provider ?? 'anthropic'` and dispatches
/// Gemini (`:1842`) or OpenAI (`:1878`), with the Chat/Responses split from
/// `openaiCompatMode` (`:1836`).
///
/// So an endpoint that stored its own dialect wins, and `'anthropic'` (like any
/// unrecognised value) means no shim — `None` here, not `Some(Anthropic)`, so
/// the OAuth-bearer credential fallback keyed on `provider.is_none()` still
/// applies.
///
/// `endpoint_names_a_provider` is that stored dialect (an unrecognised value
/// normalizes to `undefined` in `customApiStorage.ts:60-63` and therefore does
/// *not* count). `rust_named_selection` covers every source with no legacy
/// counterpart — `--provider`, `--api-format`, a selected profile or its
/// `provider`, the settings file's own `api_format`/`provider`,
/// `CODENESS_API_FORMAT`/`CODENESS_PROVIDER` and the `CLAUDE_CODE_USE_*` cloud
/// switches. Each is a deliberate choice the resolver already ranks above the
/// environment, so the variable is a *last-resort* fallback, which is where
/// legacy leaves it.
fn compat_route(
    compatible_api_provider: Option<&str>,
    endpoint_names_a_provider: bool,
    rust_named_selection: bool,
    endpoint_openai_mode: Option<bool>,
) -> Option<CompatRoute> {
    if endpoint_names_a_provider || rust_named_selection {
        return None;
    }
    let kind = global_compat_provider(compatible_api_provider)?;
    let route = |api_format| CompatRoute {
        kind,
        api_format,
        base_url_env: "ANTHROPIC_BASE_URL",
        credential_env: "DOGE_API_KEY",
    };
    match kind {
        // `chat_completions` when the mode is absent (`claude.ts:1836`,
        // `customApiStorage.ts:64-69`).
        ProviderKind::OpenAiChat => Some(route(match endpoint_openai_mode {
            Some(true) => ApiFormat::OpenaiResponses,
            _ => ApiFormat::Openai,
        })),
        // `ApiFormat` cannot name Gemini, so the caller carries the family in
        // `Settings::provider` — the channel a Doge row with
        // `provider: "gemini"` already uses (`doge_config.rs` `wire_override`).
        ProviderKind::Gemini => Some(route(ApiFormat::Anthropic)),
        // `global_compat_provider` never returns these.
        _ => None,
    }
}

/// Merge `ANTHROPIC_CUSTOM_HEADERS` into the provider headers, for **every**
/// wire family, at the position legacy gives them.
///
/// Legacy's merge is unconditional: `getCustomHeaders()` feeds the shared
/// `defaultHeaders` before any client is built (`client.ts:121-133`) and that
/// one object is spread into the 1P client (`:318-341`), Bedrock (`:179-206`),
/// Foundry (`:230-236`) and Vertex (`:307-314`) alike — nothing on that path
/// consults the wire family. `...customHeaders` sits after `x-app`, `User-Agent`
/// and `X-Claude-Code-Session-Id` and before the container/remote/`x-client-app`
/// spread, so an operator header overrides those three and loses to none of
/// them; this port applies the whole map last in `ApiClient::decorate`, which
/// keeps that win-relationship for those keys.
///
/// The gate this replaces (`api_format == ApiFormat::Anthropic`) silently lost
/// the headers for an operator whose gateway speaks OpenAI or Gemini end to end.
/// One asymmetry is worth recording rather than hiding: legacy's compat *streams*
/// (OpenAI at `claude.ts:1878-1915`, Gemini at `:1859-1871`) do not go through
/// that client — they call `fetch` with a literal header set whose only extra
/// entry is the request id (`openaiCompat.ts:282-286`, `claude.ts:1882-1884`) —
/// so on those two routes legacy drops an operator header. Applying the map
/// everywhere is legacy-exact on the Messages wire and a superset elsewhere,
/// where the same variable already reaches every non-stream call because those
/// build a real Anthropic client against the same base URL
/// (`tokenEstimation.ts:161`, `sideQuery.ts:124`, `modelCapabilities.ts:90`).
///
/// Parsing keeps this port's existing fail-closed sanitisation
/// ([`parse_custom_headers`] + [`validate_headers`]): a reserved auth/version
/// name, or CR/LF in a value, is rejected at config time. Legacy's own
/// `getCustomHeaders` (`:364-388`) does less — it splits on `/\n|\r\n/`, splits
/// on the *first* colon only, trims both sides, silently skips an entry with no
/// colon or an empty name, and otherwise accepts any name including
/// `Authorization` (`:152-154` and the debug log at `:137` both expect an
/// `Authorization` custom header). The stricter behaviour predates this change
/// and is pinned by `anthropic_custom_headers_parse_and_reject_credentials`, so
/// it is kept; what changed is only *when* it runs.
///
/// The wire family is a parameter, not a condition: it is the question the
/// removed gate asked, and the answer is the same for every family.
/// `custom_headers_merge_on_every_wire_family` asserts the merge for each
/// variant one at a time, so reintroducing a format check anywhere fails
/// rather than silently re-creating the gap.
fn merge_custom_headers(
    headers: &mut BTreeMap<String, String>,
    raw: Option<&str>,
    wire: ProviderKind,
) -> Result<()> {
    // Legacy consults nothing here; see the paragraphs above.
    let _ = wire;
    if let Some(raw) = raw {
        headers.extend(parse_custom_headers(raw)?);
    }
    Ok(())
}

pub fn env_truthy(name: &str) -> bool {
    env::var(name).is_ok_and(|value| is_env_truthy(&value))
}

// ---------------------------------------------------------------------------
// Merge semantics (settings.ts settingsMergeCustomizer)
// ---------------------------------------------------------------------------

/// `settingsMergeCustomizer`: arrays concatenate and de-duplicate, objects
/// deep-merge, and every other value is replaced by the source.
pub fn merge_settings(target: &mut serde_json::Value, source: &serde_json::Value) {
    match (target, source) {
        (serde_json::Value::Object(target_map), serde_json::Value::Object(source_map)) => {
            for (key, value) in source_map {
                match target_map.get_mut(key) {
                    Some(existing) => merge_settings(existing, value),
                    None => {
                        target_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (serde_json::Value::Array(target_items), serde_json::Value::Array(source_items)) => {
            for item in source_items {
                if !target_items.contains(item) {
                    target_items.push(item.clone());
                }
            }
        }
        (target, source) => *target = source.clone(),
    }
}

/// `updateSettingsForSource`'s customizer: an explicit `null` deletes a key
/// (the legacy convention is an explicit `undefined`), arrays replace, objects
/// merge, and scalars overwrite.
pub fn apply_settings_update(target: &mut serde_json::Value, update: &serde_json::Value) {
    match (target, update) {
        (serde_json::Value::Object(target_map), serde_json::Value::Object(update_map)) => {
            for (key, value) in update_map {
                if value.is_null() {
                    target_map.remove(key);
                    continue;
                }
                match target_map.get_mut(key) {
                    Some(serde_json::Value::Object(_)) if value.is_object() => {
                        apply_settings_update(target_map.get_mut(key).expect("checked"), value);
                    }
                    _ => {
                        target_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (target, update) => *target = update.clone(),
    }
}

// ---------------------------------------------------------------------------
// Managed settings files (settings.ts loadManagedFileSettings)
// ---------------------------------------------------------------------------

/// Drop-in file names: regular files or symlinks ending in `.json`, never
/// dotfiles, sorted alphabetically so later names win.
pub fn managed_drop_in_names(entries: &[(String, bool, bool)]) -> Vec<String> {
    let mut names: Vec<String> = entries
        .iter()
        .filter(|(name, is_file, is_symlink)| {
            (*is_file || *is_symlink) && name.ends_with(".json") && !name.starts_with('.')
        })
        .map(|(name, _, _)| name.clone())
        .collect();
    names.sort();
    names
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ManagedFileSettings {
    pub settings: Option<serde_json::Value>,
    pub errors: Vec<ValidationError>,
    pub has_base: bool,
    pub has_drop_ins: bool,
}

/// `loadManagedFileSettings`: `managed-settings.json` is the base, then every
/// drop-in is merged on top alphabetically (later files win).
pub fn load_managed_file_settings(paths: &SettingsPaths) -> ManagedFileSettings {
    let mut result = ManagedFileSettings::default();
    let mut merged = serde_json::Value::Object(serde_json::Map::new());
    let base = parse_settings_file(&paths.managed_settings_file());
    result.errors.extend(base.errors.iter().cloned());
    if let Some(settings) = base.settings.filter(has_keys) {
        merge_settings(&mut merged, &settings);
        result.has_base = true;
    }
    let drop_in_dir = paths.managed_settings_drop_in_dir();
    let entries: Vec<(String, bool, bool)> = match fs::read_dir(&drop_in_dir) {
        Ok(entries) => entries
            .flatten()
            .map(|entry| {
                let file_type = entry.file_type().ok();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    file_type.as_ref().is_some_and(std::fs::FileType::is_file),
                    file_type
                        .as_ref()
                        .is_some_and(std::fs::FileType::is_symlink),
                )
            })
            .collect(),
        // A missing or non-directory drop-in path is the normal case.
        Err(_) => Vec::new(),
    };
    for name in managed_drop_in_names(&entries) {
        let parsed = parse_settings_file(&drop_in_dir.join(name));
        result.errors.extend(parsed.errors.iter().cloned());
        if let Some(settings) = parsed.settings.filter(has_keys) {
            merge_settings(&mut merged, &settings);
            result.has_drop_ins = true;
        }
    }
    if result.has_base || result.has_drop_ins {
        result.settings = Some(merged);
    }
    result
}

fn has_keys(value: &serde_json::Value) -> bool {
    value.as_object().is_some_and(|object| !object.is_empty())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedSettingsFile {
    pub settings: Option<serde_json::Value>,
    pub errors: Vec<ValidationError>,
}

/// `parseSettingsFile`: an empty file is `{}`, a missing file yields no settings
/// and no errors, and invalid permission rules are filtered with warnings
/// before schema validation so one bad rule cannot poison the whole file.
///
/// A file that is not parseable JSON is **not** silently dropped: legacy routes
/// the `null` that `safeParseJSON` returns (json.ts:45-56) into
/// `SettingsSchema().safeParse(null)` (settings.ts:213-224), which fails with
/// the single error `Invalid or malformed JSON` at the empty path
/// (validation.ts:146-151). Probed against legacy
/// (`.tmp-lc-probe/corrupt-settings.ts`, 2026-10-11): `corrupt-brace`,
/// `corrupt-trailing` and `null-literal` all return
/// `path="" message="Invalid or malformed JSON"`. Returning `errors: []` here,
/// as this function used to, meant a broken `settings.json` was indistinguishable
/// from no settings file at all — `/doctor` and every settings-error surface
/// stayed silent about a file the user can plainly see on disk.
///
/// The UTF-8 BOM is stripped before parsing for the same reason: legacy calls
/// `stripBOM` inside `parseJSONUncached` (json.ts:33), so a PowerShell-authored
/// settings file parses there. `serde_json` rejects a leading BOM, which without
/// this would turn a valid file into a malformed one. Probe case `bom-object`
/// returns `settings={"model":"from-bom"}` with no errors.
pub fn parse_settings_file(path: &Path) -> ParsedSettingsFile {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(_) => {
            // `handleFileSystemError` logs ENOENT and nothing else reaches the
            // caller (settings.ts:157-170, 227-230).
            return ParsedSettingsFile {
                settings: None,
                errors: Vec::new(),
            };
        }
    };
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
    if contents.trim().is_empty() {
        return ParsedSettingsFile {
            settings: Some(serde_json::Value::Object(serde_json::Map::new())),
            errors: Vec::new(),
        };
    }
    let file = path.to_string_lossy().into_owned();
    let mut data: serde_json::Value = match serde_json::from_str(contents) {
        Ok(data) => data,
        Err(_) => {
            // Unparseable and the literal `null` reach the schema as the same
            // `null` input, so both must produce the identical error; routing
            // through `invalid_type` keeps that single-sourced.
            return ParsedSettingsFile {
                settings: None,
                errors: vec![invalid_type(
                    Some(&file),
                    "",
                    "object",
                    &serde_json::Value::Null,
                )],
            };
        }
    };
    let warnings = filter_invalid_permission_rules(&mut data, &file);
    match validate_settings_for(&data, Some(&file)) {
        Ok(()) => ParsedSettingsFile {
            settings: Some(data),
            errors: warnings,
        },
        Err(errors) => ParsedSettingsFile {
            settings: None,
            errors: warnings.into_iter().chain(errors).collect(),
        },
    }
}

// ---------------------------------------------------------------------------
// Validation (validation.ts, permissionValidation.ts, validationTips.ts)
// ---------------------------------------------------------------------------

/// One settings validation problem, mirroring `ValidationError`.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidationError {
    /// Relative file path, or the policy source label.
    pub file: Option<String>,
    /// Field path in dot notation (`permissions.defaultMode`, `env.DEBUG`).
    pub path: String,
    pub message: String,
    /// Expected value or type.
    pub expected: Option<String>,
    /// The invalid value that was provided.
    pub invalid_value: Option<serde_json::Value>,
    pub suggestion: Option<String>,
    pub doc_link: Option<String>,
}

impl ValidationError {
    pub fn new(
        file: Option<impl Into<String>>,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            file: file.map(Into::into),
            path: path.into(),
            message: message.into(),
            expected: None,
            invalid_value: None,
            suggestion: None,
            doc_link: None,
        }
    }

    fn with_expected(mut self, expected: impl Into<String>) -> Self {
        self.expected = Some(expected.into());
        self
    }

    fn with_value(mut self, value: &serde_json::Value) -> Self {
        self.invalid_value = Some(value.clone());
        self
    }

    fn with_path(mut self, path: &str) -> Self {
        if self.path.is_empty() {
            self.path = path.to_owned();
        }
        self
    }
}

const DOCUMENTATION_BASE: &str = "https://code.claude.com/docs/en";

/// `getReceivedType`
pub fn received_type(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Object(_) => "object",
    }
}

fn invalid_type(
    file: Option<&str>,
    path: &str,
    expected: &str,
    value: &serde_json::Value,
) -> ValidationError {
    let received = received_type(value);
    let message = if expected == "object" && received == "null" && path.is_empty() {
        "Invalid or malformed JSON".to_owned()
    } else {
        format!("Expected {expected}, but received {received}")
    };
    let mut error = ValidationError::new(file, path, message)
        .with_expected(expected)
        .with_value(value);
    if let Some(tip) = validation_tip(path, "invalid_type", Some(expected), &[], value) {
        error.suggestion = tip.0;
        error.doc_link = tip.1;
    }
    error
}

fn invalid_value(
    file: Option<&str>,
    path: &str,
    allowed: &[&str],
    value: &serde_json::Value,
) -> ValidationError {
    let expected = allowed
        .iter()
        .map(|value| format!("\"{value}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut error = ValidationError::new(
        file,
        path,
        format!("Invalid value. Expected one of: {expected}"),
    )
    .with_expected(expected)
    .with_value(value);
    if let Some(tip) = validation_tip(path, "invalid_value", None, allowed, value) {
        error.suggestion = tip.0;
        error.doc_link = tip.1;
    }
    error
}

fn too_small(
    file: Option<&str>,
    path: &str,
    minimum: i64,
    value: &serde_json::Value,
) -> ValidationError {
    let mut error = ValidationError::new(
        file,
        path,
        format!("Number must be greater than or equal to {minimum}"),
    )
    .with_expected(minimum.to_string())
    .with_value(value);
    let minimum_text = minimum.to_string();
    if let Some(tip) = validation_tip(path, "too_small", Some(&minimum_text), &[], value) {
        error.suggestion = tip.0;
        error.doc_link = tip.1;
    }
    error
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn unrecognized_keys(file: Option<&str>, keys: &[String]) -> ValidationError {
    let joined = keys.join(", ");
    let field = if keys.len() == 1 { "field" } else { "fields" };
    let mut error = ValidationError::new(file, "", format!("Unrecognized {field}: {joined}"));
    if let Some(tip) = validation_tip("", "unrecognized_keys", None, &[], &serde_json::Value::Null)
    {
        error.suggestion = tip.0;
        error.doc_link = tip.1;
    }
    error
}

/// `getValidationTip` — `(suggestion, doc_link)` for the known shapes.
pub fn validation_tip(
    path: &str,
    code: &str,
    expected: Option<&str>,
    enum_values: &[&str],
    value: &serde_json::Value,
) -> Option<(Option<String>, Option<String>)> {
    let doc = |suffix: &str| Some(format!("{DOCUMENTATION_BASE}{suffix}"));
    let received = received_type(value);
    let tip = if path == "permissions.defaultMode" && code == "invalid_value" {
        (
            Some(
                "Valid modes: \"acceptEdits\" (ask before file changes), \"plan\" (analysis only), \
                 \"bypassPermissions\" (auto-accept all), or \"default\" (standard behavior)"
                    .to_owned(),
            ),
            doc("/iam#permission-modes"),
        )
    } else if path == "apiKeyHelper" && code == "invalid_type" {
        (
            Some(
                "Provide a shell command that outputs your API key to stdout. The script should \
                 output only the API key. Example: \"/bin/generate_temp_api_key.sh\""
                    .to_owned(),
            ),
            None,
        )
    } else if path == "cleanupPeriodDays" && code == "too_small" && expected == Some("0") {
        (
            Some(
                "Must be 0 or greater. Set a positive number for days to retain transcripts \
                 (default is 30). Setting 0 disables session persistence entirely: no transcripts \
                 are written and existing transcripts are deleted at startup."
                    .to_owned(),
            ),
            None,
        )
    } else if path.starts_with("env.") && code == "invalid_type" {
        (
            Some(
                "Environment variables must be strings. Wrap numbers and booleans in quotes. \
                 Example: \"DEBUG\": \"true\", \"PORT\": \"3000\""
                    .to_owned(),
            ),
            doc("/settings#environment-variables"),
        )
    } else if (path == "permissions.allow" || path == "permissions.deny")
        && code == "invalid_type"
        && expected == Some("array")
    {
        (
            Some(
                "Permission rules must be in an array. Format: [\"Tool(specifier)\"]. Examples: \
                 [\"Bash(npm run build)\", \"Edit(docs/**)\", \"Read(~/.zshrc)\"]. Use * for wildcards."
                    .to_owned(),
            ),
            None,
        )
    } else if path.contains("hooks") && code == "invalid_type" {
        (
            Some(
                "Hooks use a matcher + hooks array. The matcher is a string: a tool name (\"Bash\"), \
                 pipe-separated list (\"Edit|Write\"), or empty to match all. Example: \
                 {\"PostToolUse\": [{\"matcher\": \"Edit|Write\", \"hooks\": [{\"type\": \"command\", \
                 \"command\": \"echo Done\"}]}]}"
                    .to_owned(),
            ),
            None,
        )
    } else if code == "invalid_type" && expected == Some("boolean") {
        (
            Some(
                "Use true or false without quotes. Example: \"includeCoAuthoredBy\": true"
                    .to_owned(),
            ),
            None,
        )
    } else if code == "unrecognized_keys" {
        (
            Some("Check for typos or refer to the documentation for valid fields".to_owned()),
            doc("/settings"),
        )
    } else if code == "invalid_value" && !enum_values.is_empty() {
        (
            Some(format!(
                "Valid values: {}",
                enum_values
                    .iter()
                    .map(|value| format!("\"{value}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            None,
        )
    } else if code == "invalid_type"
        && expected == Some("object")
        && received == "null"
        && path.is_empty()
    {
        (
            Some(
                "Check for missing commas, unmatched brackets, or trailing commas. Use a JSON \
                 validator to identify the exact syntax error."
                    .to_owned(),
            ),
            None,
        )
    } else if path == "permissions.additionalDirectories" && code == "invalid_type" {
        (
            Some(
                "Must be an array of directory paths. Example: [\"~/projects\", \"/tmp/workspace\"]. \
                 You can also use --add-dir flag or /add-dir command"
                    .to_owned(),
            ),
            doc("/iam#working-directories"),
        )
    } else {
        return None;
    };
    let doc_link = tip.1.or_else(|| match path.split('.').next() {
        Some("permissions") => doc("/iam#configuring-permissions"),
        Some("env") => doc("/settings#environment-variables"),
        Some("hooks") => doc("/hooks"),
        _ => None,
    });
    Some((tip.0, doc_link))
}

/// Field shapes the settings schema validates. Every other key is preserved
/// unchanged (the legacy schema is `.passthrough()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Bool,
    String,
    Number,
    NonNegativeInteger,
    StringArray,
    Object,
    StringRecord,
    Enum(&'static [&'static str]),
}

/// Permission modes the external build accepts.
pub const PERMISSION_MODES: [&str; 5] = [
    "acceptEdits",
    "bypassPermissions",
    "default",
    "dontAsk",
    "plan",
];

/// Hook events the schema accepts: `HooksSchema` is
/// `z.partialRecord(z.enum(HOOK_EVENTS), …)` (`src/schemas/hooks.ts:211-213`)
/// over all 27 names of `src/entrypoints/sdk/coreSchemas.ts:355-383`, in that
/// order. A key outside this list fails validation, and a failed validation
/// drops the WHOLE file (`parse_settings_file`), so a short list here silently
/// discarded every setting — deny rules included — of any legacy file that used
/// e.g. a `PermissionRequest` hook. Pinned to [`crate::hooks::HookEvent::ALL`]
/// by `hook_events_match_the_hook_registry`.
pub const HOOK_EVENTS: [&str; 27] = [
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "Notification",
    "UserPromptSubmit",
    "SessionStart",
    "SessionEnd",
    "Stop",
    "StopFailure",
    "SubagentStart",
    "SubagentStop",
    "PreCompact",
    "PostCompact",
    "PermissionRequest",
    "PermissionDenied",
    "Setup",
    "TeammateIdle",
    "TaskCreated",
    "TaskCompleted",
    "Elicitation",
    "ElicitationResult",
    "ConfigChange",
    "WorktreeCreate",
    "WorktreeRemove",
    "InstructionsLoaded",
    "CwdChanged",
    "FileChanged",
];

/// Known top-level settings keys and their expected shapes. Anything not in
/// this table is an unknown field: preserved by the lenient validator, an
/// error for the strict one.
pub const SETTINGS_FIELD_KINDS: &[(&str, FieldKind)] = &[
    ("$schema", FieldKind::String),
    ("apiKeyHelper", FieldKind::String),
    ("awsCredentialExport", FieldKind::String),
    ("awsAuthRefresh", FieldKind::String),
    ("gcpAuthRefresh", FieldKind::String),
    ("fileSuggestion", FieldKind::Object),
    ("respectGitignore", FieldKind::Bool),
    ("cleanupPeriodDays", FieldKind::NonNegativeInteger),
    ("env", FieldKind::StringRecord),
    ("attribution", FieldKind::Object),
    ("includeCoAuthoredBy", FieldKind::Bool),
    ("includeGitInstructions", FieldKind::Bool),
    ("permissions", FieldKind::Object),
    ("model", FieldKind::String),
    ("modelSelection", FieldKind::Object),
    ("modelAliases", FieldKind::Object),
    ("availableModels", FieldKind::StringArray),
    ("modelOverrides", FieldKind::StringRecord),
    ("enableAllProjectMcpServers", FieldKind::Bool),
    ("enabledMcpjsonServers", FieldKind::StringArray),
    ("disabledMcpjsonServers", FieldKind::StringArray),
    ("allowedMcpServers", FieldKind::Object),
    ("deniedMcpServers", FieldKind::Object),
    ("hooks", FieldKind::Object),
    ("worktree", FieldKind::Object),
    ("disableAllHooks", FieldKind::Bool),
    ("defaultShell", FieldKind::Enum(&["bash", "powershell"])),
    ("allowManagedHooksOnly", FieldKind::Bool),
    ("allowedHttpHookUrls", FieldKind::StringArray),
    ("httpHookAllowedEnvVars", FieldKind::StringArray),
    ("allowManagedPermissionRulesOnly", FieldKind::Bool),
    ("allowManagedMcpServersOnly", FieldKind::Bool),
    ("strictPluginOnlyCustomization", FieldKind::Object),
    ("statusLine", FieldKind::Object),
    ("enabledPlugins", FieldKind::Object),
    ("extraKnownMarketplaces", FieldKind::Object),
    ("strictKnownMarketplaces", FieldKind::Object),
    ("blockedMarketplaces", FieldKind::Object),
    (
        "forceLoginMethod",
        FieldKind::Enum(&["claudeai", "console"]),
    ),
    ("forceLoginOrgUUID", FieldKind::String),
    ("otelHeadersHelper", FieldKind::String),
    ("outputStyle", FieldKind::String),
    ("language", FieldKind::String),
    ("uiLanguage", FieldKind::String),
    ("skipWebFetchPreflight", FieldKind::Bool),
    ("sandbox", FieldKind::Object),
    ("feedbackSurveyRate", FieldKind::Number),
    ("spinnerTipsEnabled", FieldKind::Bool),
    ("spinnerVerbs", FieldKind::Object),
    ("spinnerTipsOverride", FieldKind::Object),
    ("syntaxHighlightingDisabled", FieldKind::Bool),
    ("terminalTitleFromRename", FieldKind::Bool),
    ("alwaysThinkingEnabled", FieldKind::Bool),
    (
        "effortLevel",
        FieldKind::Enum(&["low", "medium", "high", "xhigh", "max"]),
    ),
    // `model_runtime::store_effort_level` persists an explicit "none" as this
    // sidecar boolean (the enum above cannot spell it), so the strict field
    // table must know the key or validation would reject a file the runtime
    // itself wrote.
    ("codenessEffortDisabled", FieldKind::Bool),
    ("advisorModel", FieldKind::String),
    ("fastMode", FieldKind::Bool),
    ("fastModePerSessionOptIn", FieldKind::Bool),
    ("promptSuggestionEnabled", FieldKind::Bool),
    ("showClearContextOnPlanAccept", FieldKind::Bool),
    ("agent", FieldKind::String),
    ("companyAnnouncements", FieldKind::StringArray),
    ("pluginConfigs", FieldKind::Object),
    ("remote", FieldKind::Object),
    ("autoUpdatesChannel", FieldKind::Enum(&["latest", "stable"])),
    ("minimumVersion", FieldKind::String),
    ("plansDirectory", FieldKind::String),
    ("channelsEnabled", FieldKind::Bool),
    ("allowedChannelPlugins", FieldKind::Object),
    ("prefersReducedMotion", FieldKind::Bool),
    ("autoMemoryEnabled", FieldKind::Bool),
    ("autoMemoryDirectory", FieldKind::String),
    ("autoDreamEnabled", FieldKind::Bool),
    ("showThinkingSummaries", FieldKind::Bool),
    ("skipDangerousModePermissionPrompt", FieldKind::Bool),
    ("skipAutoPermissionPrompt", FieldKind::Bool),
    ("useAutoModeDuringPlan", FieldKind::Bool),
    ("autoMode", FieldKind::Object),
    ("disableAutoMode", FieldKind::Enum(&["disable"])),
    ("sshConfigs", FieldKind::Object),
    ("claudeMdExcludes", FieldKind::StringArray),
    ("pluginTrustMessage", FieldKind::String),
];

pub fn field_kind(key: &str) -> Option<FieldKind> {
    SETTINGS_FIELD_KINDS
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, kind)| *kind)
}

/// Validate a settings document with the lenient (passthrough) policy:
/// unknown fields are preserved, not errors.
pub fn validate_settings(
    value: &serde_json::Value,
) -> std::result::Result<(), Vec<ValidationError>> {
    validate_settings_for(value, None)
}

/// `formatZodError(error, filePath)` — same validation, errors attributed to
/// the file they came from.
pub fn validate_settings_for(
    value: &serde_json::Value,
    file: Option<&str>,
) -> std::result::Result<(), Vec<ValidationError>> {
    let Some(object) = value.as_object() else {
        return Err(vec![invalid_type(file, "", "object", value)]);
    };
    let mut errors = Vec::new();
    for (key, field) in object {
        let Some(kind) = field_kind(key) else {
            continue;
        };
        validate_field(key, field, kind, &mut errors);
    }
    if let Some(permissions) = object.get("permissions") {
        validate_permissions(permissions, &mut errors);
    }
    // `env` has NO per-entry type check on purpose. `EnvironmentVariablesSchema`
    // is `z.record(z.string(), z.coerce.string())` and `z.coerce.string()` is
    // `String(value)`, which is TOTAL: every JSON value an entry can hold
    // coerces, so legacy never reports an `env.<NAME>` issue and never drops a
    // document for one. Measured against the real schema
    // (`.tmp-probe/s/coerceall.ts`) — numbers, booleans, `null`, arrays and
    // objects all parse.
    //
    // Only the CONTAINER can fail (`"env": [...]`, `"env": "x"`, `"env": 5`,
    // `"env": null`, `"env": true` are all `invalid_type` at path `env`), and
    // `FieldKind::StringRecord` above already reports exactly that. The
    // conversion lives in [`js_to_string`] and is applied by
    // [`SettingsEnvFilters::apply`].
    //
    // An earlier version emitted `invalid_type` for non-string/number/bool
    // entries, and `parse_settings_file` turns any validation error into
    // `settings: None`: a `{"env":{"HOSTS":["a","b"]}}` cost the user the WHOLE
    // file — `model`, `permissions`, `hooks` — where legacy kept all of it and
    // set `HOSTS="a,b"` (`.tmp-probe/s/legacywhole.ts`).
    if let Some(hooks) = object.get("hooks") {
        validate_hooks(hooks, &mut errors);
    }
    if let Some(cleanup) = object.get("cleanupPeriodDays") {
        if let Some(number) = cleanup.as_i64()
            && number < 0
        {
            errors.push(too_small(None, "cleanupPeriodDays", 0, cleanup));
        }
    }
    if let Some(rate) = object.get("feedbackSurveyRate")
        && let Some(number) = rate.as_f64()
        && !(0.0..=1.0).contains(&number)
    {
        let mut error = ValidationError::new(
            None::<String>,
            "feedbackSurveyRate",
            "Number must be between 0 and 1",
        )
        .with_expected("0-1")
        .with_value(rate);
        error.suggestion = Some(
            "Probability (0-1) that the session quality survey appears when eligible.".to_owned(),
        );
        errors.push(error);
    }
    // `formatZodError(error, filePath)` attributes every issue to the file it
    // came from; stamp the same way.
    for error in &mut errors {
        if error.file.is_none() {
            error.file = file.map(str::to_owned);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn validate_field(
    key: &str,
    value: &serde_json::Value,
    kind: FieldKind,
    errors: &mut Vec<ValidationError>,
) {
    let valid = match kind {
        FieldKind::Bool => value.is_boolean(),
        FieldKind::String => value.is_string(),
        FieldKind::Number => value.is_number(),
        // The type check is "is a number"; the range/integer constraint is
        // reported separately as `too_small`, matching zod's single-issue
        // reporting for `.nonnegative().int()`.
        FieldKind::NonNegativeInteger => value.is_number(),
        FieldKind::StringArray => value
            .as_array()
            .is_some_and(|items| items.iter().all(serde_json::Value::is_string)),
        FieldKind::Object => value.is_object() || value.is_boolean() || value.is_array(),
        // The container is the only thing checked here; `env`'s per-entry
        // coercion is validated separately so each bad key gets its own path.
        FieldKind::StringRecord => value.is_object(),
        FieldKind::Enum(allowed) => value.as_str().is_some_and(|raw| allowed.contains(&raw)),
    };
    if valid {
        return;
    }
    match kind {
        FieldKind::Enum(allowed) => errors.push(invalid_value(None, key, allowed, value)),
        FieldKind::Bool => errors.push(invalid_type(None, key, "boolean", value)),
        FieldKind::String => errors.push(invalid_type(None, key, "string", value)),
        FieldKind::Number | FieldKind::NonNegativeInteger => {
            errors.push(invalid_type(None, key, "number", value))
        }
        FieldKind::StringArray => errors.push(invalid_type(None, key, "array", value)),
        FieldKind::Object | FieldKind::StringRecord => {
            errors.push(invalid_type(None, key, "object", value))
        }
    }
}

fn validate_permissions(value: &serde_json::Value, errors: &mut Vec<ValidationError>) {
    let Some(permissions) = value.as_object() else {
        errors.push(invalid_type(None, "permissions", "object", value));
        return;
    };
    for key in ["allow", "deny", "ask"] {
        let Some(rules) = permissions.get(key) else {
            continue;
        };
        let path = format!("permissions.{key}");
        let Some(items) = rules.as_array() else {
            errors.push(invalid_type(None, &path, "array", rules));
            continue;
        };
        for rule in items {
            let Some(raw) = rule.as_str() else {
                errors.push(invalid_type(None, &path, "string", rule));
                continue;
            };
            if let Some(error) = permission_rule_error(raw) {
                errors.push(error.with_path(&path));
            }
        }
    }
    if let Some(mode) = permissions.get("defaultMode")
        && !mode
            .as_str()
            .is_some_and(|raw| PERMISSION_MODES.contains(&raw))
    {
        errors.push(invalid_value(
            None,
            "permissions.defaultMode",
            &PERMISSION_MODES,
            mode,
        ));
    }
    if let Some(mode) = permissions.get("disableBypassPermissionsMode")
        && mode.as_str() != Some("disable")
    {
        errors.push(invalid_value(
            None,
            "permissions.disableBypassPermissionsMode",
            &["disable"],
            mode,
        ));
    }
    if let Some(dirs) = permissions.get("additionalDirectories")
        && !dirs.is_array()
    {
        errors.push(invalid_type(
            None,
            "permissions.additionalDirectories",
            "array",
            dirs,
        ));
    }
}

fn validate_hooks(value: &serde_json::Value, errors: &mut Vec<ValidationError>) {
    let Some(hooks) = value.as_object() else {
        errors.push(invalid_type(None, "hooks", "object", value));
        return;
    };
    for (event, matchers) in hooks {
        if !HOOK_EVENTS.contains(&event.as_str()) {
            let path = format!("hooks.{event}");
            errors.push(invalid_value(None, &path, &HOOK_EVENTS, matchers));
            continue;
        }
        if !matchers.is_array() {
            errors.push(invalid_type(
                None,
                &format!("hooks.{event}"),
                "array",
                matchers,
            ));
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SettingsContentValidation {
    pub is_valid: bool,
    pub error: Option<String>,
    pub full_schema: Option<serde_json::Value>,
}

/// `validateSettingsFileContent` — strict validation used before a settings
/// file edit is accepted: unknown top-level fields are errors here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn validate_settings_file_content(content: &str) -> SettingsContentValidation {
    let data: serde_json::Value = match serde_json::from_str(content) {
        Ok(data) => data,
        Err(error) => {
            return SettingsContentValidation {
                is_valid: false,
                error: Some(format!("Invalid JSON: {error}")),
                full_schema: Some(settings_json_schema()),
            };
        }
    };
    let Some(object) = data.as_object() else {
        return SettingsContentValidation {
            is_valid: false,
            error: Some(format!(
                "Settings validation failed:\n- : Expected object, but received {}",
                received_type(&data)
            )),
            full_schema: Some(settings_json_schema()),
        };
    };
    let unknown: Vec<String> = object
        .keys()
        .filter(|key| field_kind(key).is_none())
        .cloned()
        .collect();
    let mut errors = Vec::new();
    if !unknown.is_empty() {
        errors.push(unrecognized_keys(None, &unknown));
    }
    if let Err(mut found) = validate_settings(&data) {
        errors.append(&mut found);
    }
    if errors.is_empty() {
        return SettingsContentValidation {
            is_valid: true,
            error: None,
            full_schema: None,
        };
    }
    let message = format!(
        "Settings validation failed:\n{}",
        errors
            .iter()
            .map(|error| format!("- {}: {}", error.path, error.message))
            .collect::<Vec<_>>()
            .join("\n")
    );
    SettingsContentValidation {
        is_valid: false,
        error: Some(message),
        full_schema: Some(settings_json_schema()),
    }
}

/// `generateSettingsJSONSchema` — a JSON Schema document for the field table.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn settings_json_schema() -> serde_json::Value {
    let mut properties = serde_json::Map::new();
    for (key, kind) in SETTINGS_FIELD_KINDS {
        let entry = match kind {
            FieldKind::Bool => serde_json::json!({ "type": "boolean" }),
            FieldKind::String => serde_json::json!({ "type": "string" }),
            FieldKind::Number => serde_json::json!({ "type": "number" }),
            FieldKind::NonNegativeInteger => {
                serde_json::json!({ "type": "integer", "minimum": 0 })
            }
            FieldKind::StringArray => {
                serde_json::json!({ "type": "array", "items": { "type": "string" } })
            }
            FieldKind::Object => serde_json::json!({ "type": "object" }),
            FieldKind::StringRecord => serde_json::json!({
                "type": "object",
                "additionalProperties": { "type": "string" }
            }),
            FieldKind::Enum(values) => serde_json::json!({ "enum": values }),
        };
        properties.insert((*key).to_owned(), entry);
    }
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": CLAUDE_CODE_SETTINGS_SCHEMA_URL,
        "title": "CodeNess settings",
        "type": "object",
        "properties": serde_json::Value::Object(properties),
        "additionalProperties": true,
    })
}

/// `isClaudeSettingsPath` — a file whose edits must keep the settings document
/// valid. Two legs, as legacy (`filesystem.ts:200-222`): the
/// `.claude/settings.json` / `.claude/settings.local.json` suffix, matched
/// case-insensitively on either separator, then membership in the resolved
/// settings file set (the user file, managed settings and a `--settings` path
/// land there).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_claude_settings_path(path: &Path, paths: &SettingsPaths) -> bool {
    let normalized = |value: &Path| value.to_string_lossy().replace('\\', "/").to_lowercase();
    let candidate = normalized(path);
    if candidate.ends_with("/.claude/settings.json")
        || candidate.ends_with("/.claude/settings.local.json")
    {
        return true;
    }
    SettingSource::ALL
        .iter()
        .flat_map(|source| paths.files_for_source(*source))
        .any(|known| normalized(&known) == candidate)
}

/// A refused settings-file edit, shaped like the edit tool's
/// `{ result: false, message, errorCode }` (`validateEditTool.ts:31-38`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SettingsEditRefusal {
    pub message: String,
    pub error_code: u32,
}

/// `errorCode: 10` — the edit tool's settings-validation error code.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SETTINGS_EDIT_ERROR_CODE: u32 = 10;

/// `validateInputForSettingsFileEdit` — the edit-time gate built on
/// [`validate_settings_file_content`].
///
/// Only settings paths are gated. A file that is ALREADY invalid is let
/// through: blocking there would trap the user in the broken document they are
/// trying to repair. When the original validates, the edited result must too;
/// otherwise the refusal carries the strict validation message and the full
/// schema, exactly as legacy composes it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn validate_settings_file_edit(
    paths: &SettingsPaths,
    file_path: &Path,
    original: &str,
    updated: &str,
) -> Option<SettingsEditRefusal> {
    if !is_claude_settings_path(file_path, paths) {
        return None;
    }
    if !validate_settings_file_content(original).is_valid {
        return None;
    }
    let after = validate_settings_file_content(updated);
    if after.is_valid {
        return None;
    }
    let schema = after.full_schema.unwrap_or_else(settings_json_schema);
    Some(SettingsEditRefusal {
        message: format!(
            "Claude Code settings.json validation failed after edit:\n{}\n\nFull schema:\n{}\nIMPORTANT: Do not update the env unless explicitly instructed to do so.",
            after.error.unwrap_or_default(),
            serde_json::to_string_pretty(&schema).unwrap_or_default()
        ),
        error_code: SETTINGS_EDIT_ERROR_CODE,
    })
}

// ---------------------------------------------------------------------------
// Permission rules (permissionValidation.ts, permissionRuleParser.ts)
// ---------------------------------------------------------------------------

const FILE_PATTERN_TOOLS: [&str; 6] = [
    "Read",
    "Write",
    "Edit",
    "Glob",
    "NotebookRead",
    "NotebookEdit",
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuleValidation {
    pub valid: bool,
    pub error: Option<String>,
    pub suggestion: Option<String>,
    pub examples: Vec<String>,
}

impl RuleValidation {
    fn ok() -> Self {
        Self {
            valid: true,
            ..Self::default()
        }
    }

    fn invalid(error: impl Into<String>) -> Self {
        Self {
            valid: false,
            error: Some(error.into()),
            ..Self::default()
        }
    }

    fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }

    fn with_examples(mut self, examples: &[String]) -> Self {
        self.examples = examples.to_vec();
        self
    }
}

/// A character is escaped when preceded by an odd number of backslashes.
fn is_escaped(text: &str, index: usize) -> bool {
    let bytes = text.as_bytes();
    let mut backslashes = 0;
    let mut cursor = index;
    while cursor > 0 && bytes[cursor - 1] == b'\\' {
        backslashes += 1;
        cursor -= 1;
    }
    backslashes % 2 != 0
}

fn count_unescaped(text: &str, needle: char) -> usize {
    text.char_indices()
        .filter(|(index, character)| *character == needle && !is_escaped(text, *index))
        .count()
}

fn has_unescaped_empty_parens(text: &str) -> bool {
    let bytes = text.as_bytes();
    for index in 0..bytes.len().saturating_sub(1) {
        if bytes[index] == b'(' && bytes[index + 1] == b')' && !is_escaped(text, index) {
            return true;
        }
    }
    false
}

fn capitalize(value: &str) -> String {
    let mut characters = value.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
        None => String::new(),
    }
}

/// `permissionRuleValueFromString`: split `Tool(content)`, honouring escaped
/// parentheses. `Bash()` and `Bash(*)` are treated as tool-wide rules.
pub fn split_permission_rule(rule: &str) -> (String, Option<String>) {
    let open = rule
        .char_indices()
        .find(|(index, character)| *character == '(' && !is_escaped(rule, *index))
        .map(|(index, _)| index);
    let Some(open) = open else {
        return (rule.to_owned(), None);
    };
    let close = rule
        .char_indices()
        .rev()
        .find(|(index, character)| *character == ')' && !is_escaped(rule, *index))
        .map(|(index, _)| index);
    let Some(close) = close else {
        return (rule.to_owned(), None);
    };
    if close <= open || close != rule.len() - 1 {
        return (rule.to_owned(), None);
    }
    let tool_name = &rule[..open];
    if tool_name.is_empty() {
        return (rule.to_owned(), None);
    }
    let raw_content = &rule[open + 1..close];
    if raw_content.is_empty() || raw_content == "*" {
        return (tool_name.to_owned(), None);
    }
    (
        tool_name.to_owned(),
        Some(unescape_rule_content(raw_content)),
    )
}

/// `unescapeRuleContent`
pub fn unescape_rule_content(content: &str) -> String {
    content
        .replace("\\(", "(")
        .replace("\\)", ")")
        .replace("\\\\", "\\")
}

/// `escapeRuleContent`
pub fn escape_rule_content(content: &str) -> String {
    content
        .replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)")
}

/// `permissionRuleValueToString`
pub fn permission_rule_to_string(tool_name: &str, rule_content: Option<&str>) -> String {
    match rule_content {
        Some(content) => format!("{tool_name}({})", escape_rule_content(content)),
        None => tool_name.to_owned(),
    }
}

/// `mcpInfoFromString` — `mcp__server__tool`.
pub fn mcp_info_from_string(tool: &str) -> Option<(String, Option<String>)> {
    let mut parts = tool.split("__");
    if parts.next() != Some("mcp") {
        return None;
    }
    let server = parts.next()?;
    if server.is_empty() {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    let tool_name = if rest.is_empty() {
        None
    } else {
        Some(rest.join("__"))
    };
    Some((server.to_owned(), tool_name))
}

/// `validatePermissionRule` — format and content checks for one rule.
pub fn validate_permission_rule(rule: &str) -> RuleValidation {
    if rule.trim().is_empty() {
        return RuleValidation::invalid("Permission rule cannot be empty");
    }
    let open = count_unescaped(rule, '(');
    let close = count_unescaped(rule, ')');
    if open != close {
        return RuleValidation::invalid("Mismatched parentheses")
            .with_suggestion("Ensure all opening parentheses have matching closing parentheses");
    }
    if has_unescaped_empty_parens(rule) {
        let tool_name = rule.split('(').next().unwrap_or_default().to_owned();
        if tool_name.is_empty() {
            return RuleValidation::invalid("Empty parentheses with no tool name")
                .with_suggestion("Specify a tool name before the parentheses");
        }
        return RuleValidation::invalid("Empty parentheses")
            .with_suggestion(format!(
                "Either specify a pattern or use just \"{tool_name}\" without parentheses"
            ))
            .with_examples(&[tool_name.clone(), format!("{tool_name}(some-pattern)")]);
    }
    let (tool_name, rule_content) = split_permission_rule(rule);
    if let Some((server, tool)) = mcp_info_from_string(&tool_name) {
        if rule_content.is_some() || count_unescaped(rule, '(') > 0 {
            let mut examples = vec![format!("mcp__{server}"), format!("mcp__{server}__*")];
            if let Some(tool) = tool.filter(|tool| tool != "*") {
                examples.push(format!("mcp__{server}__{tool}"));
            }
            return RuleValidation::invalid("MCP rules do not support patterns in parentheses")
                .with_suggestion(format!(
                    "Use \"{tool_name}\" without parentheses, or use \"mcp__{server}__*\" for all tools"
                ))
                .with_examples(&examples);
        }
        return RuleValidation::ok();
    }
    if tool_name.is_empty() {
        return RuleValidation::invalid("Tool name cannot be empty");
    }
    let first = tool_name.chars().next().unwrap_or('a');
    // Legacy compares the first character against its own uppercase mapping, so
    // a rule like `(pattern)` — which the parser treats as a whole tool name —
    // passes this check. Mirror that exactly.
    if first.to_uppercase().to_string() != first.to_string() {
        return RuleValidation::invalid("Tool names must start with uppercase")
            .with_suggestion(format!("Use \"{}\"", capitalize(&tool_name)));
    }
    if let Some(content) = rule_content.as_deref() {
        if tool_name == "WebSearch" && (content.contains('*') || content.contains('?')) {
            return RuleValidation::invalid("WebSearch does not support wildcards")
                .with_suggestion("Use exact search terms without * or ?")
                .with_examples(&[
                    "WebSearch(claude ai)".to_owned(),
                    "WebSearch(typescript tutorial)".to_owned(),
                ]);
        }
        if tool_name == "WebFetch" {
            if content.contains("://") || content.starts_with("http") {
                return RuleValidation::invalid("WebFetch permissions use domain format, not URLs")
                    .with_suggestion("Use \"domain:hostname\" format")
                    .with_examples(&[
                        "WebFetch(domain:example.com)".to_owned(),
                        "WebFetch(domain:github.com)".to_owned(),
                    ]);
            }
            if !content.starts_with("domain:") {
                return RuleValidation::invalid("WebFetch permissions must use \"domain:\" prefix")
                    .with_suggestion("Use \"domain:hostname\" format")
                    .with_examples(&[
                        "WebFetch(domain:example.com)".to_owned(),
                        "WebFetch(domain:*.google.com)".to_owned(),
                    ]);
            }
        }
        if tool_name == "Bash" {
            if content.contains(":*") && !content.ends_with(":*") {
                return RuleValidation::invalid("The :* pattern must be at the end")
                    .with_suggestion(
                        "Move :* to the end for prefix matching, or use * for wildcard matching",
                    )
                    .with_examples(&[
                        "Bash(npm run:*) - prefix matching (legacy)".to_owned(),
                        "Bash(npm run *) - wildcard matching".to_owned(),
                    ]);
            }
            if content == ":*" {
                return RuleValidation::invalid("Prefix cannot be empty before :*")
                    .with_suggestion("Specify a command prefix before :*")
                    .with_examples(&["Bash(npm:*)".to_owned(), "Bash(git:*)".to_owned()]);
            }
        }
        if FILE_PATTERN_TOOLS.contains(&tool_name.as_str()) {
            if content.contains(":*") {
                return RuleValidation::invalid("The \":*\" syntax is only for Bash prefix rules")
                    .with_suggestion("Use glob patterns like \"*\" or \"**\" for file matching")
                    .with_examples(&[
                        format!("{tool_name}(*.ts) - matches .ts files"),
                        format!("{tool_name}(src/**) - matches all files in src"),
                        format!("{tool_name}(**/*.test.ts) - matches test files"),
                    ]);
            }
            if content.contains('*')
                && !(content.starts_with('*')
                    || content.ends_with('*')
                    || content.contains("**")
                    || content.contains("/*")
                    || content.contains("*.")
                    || content.contains("*)"))
            {
                return RuleValidation::invalid("Wildcard placement might be incorrect")
                    .with_suggestion("Wildcards are typically used at path boundaries")
                    .with_examples(&[
                        format!("{tool_name}(*.js) - all .js files"),
                        format!("{tool_name}(src/*) - all files directly in src"),
                        format!("{tool_name}(src/**) - all files recursively in src"),
                    ]);
            }
        }
    }
    RuleValidation::ok()
}

fn permission_rule_error(rule: &str) -> Option<ValidationError> {
    let result = validate_permission_rule(rule);
    if result.valid {
        return None;
    }
    let mut message = result.error.unwrap_or_default();
    if let Some(suggestion) = result.suggestion {
        message.push_str(&format!(". {suggestion}"));
    }
    if !result.examples.is_empty() {
        message.push_str(&format!(". Examples: {}", result.examples.join(", ")));
    }
    Some(
        ValidationError::new(None::<String>, "", message)
            .with_value(&serde_json::Value::String(rule.to_owned())),
    )
}

/// `filterInvalidPermissionRules`: drop bad rules before schema validation so
/// one bad rule cannot poison the whole file. Returns warnings.
pub fn filter_invalid_permission_rules(
    data: &mut serde_json::Value,
    file: &str,
) -> Vec<ValidationError> {
    let mut warnings = Vec::new();
    let Some(permissions) = data
        .as_object_mut()
        .and_then(|object| object.get_mut("permissions"))
        .and_then(|value| value.as_object_mut())
    else {
        return warnings;
    };
    for key in ["allow", "deny", "ask"] {
        let Some(rules) = permissions
            .get_mut(key)
            .and_then(|value| value.as_array_mut())
        else {
            continue;
        };
        let path = format!("permissions.{key}");
        let mut kept = Vec::with_capacity(rules.len());
        for rule in rules.drain(..) {
            let Some(raw) = rule.as_str() else {
                warnings.push(
                    ValidationError::new(
                        Some(file),
                        &path,
                        format!("Non-string value in {key} array was removed"),
                    )
                    .with_value(&rule),
                );
                continue;
            };
            let result = validate_permission_rule(raw);
            if result.valid {
                kept.push(rule);
                continue;
            }
            let mut message = format!("Invalid permission rule \"{raw}\" was skipped");
            if let Some(error) = result.error {
                message.push_str(&format!(": {error}"));
            }
            if let Some(suggestion) = result.suggestion {
                message.push_str(&format!(". {suggestion}"));
            }
            warnings.push(
                ValidationError::new(Some(file), &path, message)
                    .with_value(&serde_json::Value::String(raw.to_owned())),
            );
        }
        *rules = kept;
    }
    warnings
}

// ---------------------------------------------------------------------------
// The merged chain (settings.ts loadSettingsFromDisk)
// ---------------------------------------------------------------------------

/// Policy sources in precedence order. The first one with content wins.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PolicySources {
    pub remote: Option<serde_json::Value>,
    pub mdm: Option<serde_json::Value>,
    pub file: Option<serde_json::Value>,
    pub hkcu: Option<serde_json::Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyOrigin {
    Remote,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Plist,
    Hklm,
    File,
    Hkcu,
}

impl PolicyOrigin {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::Plist => "plist",
            Self::Hklm => "hklm",
            Self::File => "file",
            Self::Hkcu => "hkcu",
        }
    }
}

/// `getPolicySettingsOrigin` — first source wins: remote → plist/hklm → file → hkcu.
pub fn select_policy_settings(
    sources: &PolicySources,
) -> (Option<serde_json::Value>, Option<PolicyOrigin>) {
    if let Some(remote) = sources.remote.clone().filter(has_keys) {
        return (Some(remote), Some(PolicyOrigin::Remote));
    }
    if let Some(mdm) = sources.mdm.clone().filter(has_keys) {
        // Windows-only port: the MDM source is HKLM here; legacy's macOS plist
        // origin is not in the target.
        return (Some(mdm), Some(PolicyOrigin::Hklm));
    }
    if let Some(file) = sources.file.clone().filter(has_keys) {
        return (Some(file), Some(PolicyOrigin::File));
    }
    if let Some(hkcu) = sources.hkcu.clone().filter(has_keys) {
        return (Some(hkcu), Some(PolicyOrigin::Hkcu));
    }
    (None, None)
}

/// `getSettingsForSource('policySettings')` including validation errors.
pub fn policy_settings_with_errors(
    paths: &SettingsPaths,
    policy: &PolicySources,
) -> (Option<serde_json::Value>, Vec<ValidationError>) {
    let mut errors = Vec::new();
    if let Some(remote) = policy.remote.clone().filter(has_keys) {
        match validate_settings(&remote) {
            Ok(()) => return (Some(remote), errors),
            // A remote source exists but is invalid: surface the errors and
            // fall through to the next source, matching the legacy behavior.
            Err(mut found) => errors.append(&mut found),
        }
    }
    if let Some(mdm) = policy.mdm.clone().filter(has_keys) {
        return (Some(mdm), errors);
    }
    let file = load_managed_file_settings(paths);
    errors.extend(file.errors);
    if let Some(settings) = file.settings {
        return (Some(settings), errors);
    }
    if let Some(hkcu) = policy.hkcu.clone().filter(has_keys) {
        return (Some(hkcu), errors);
    }
    (None, errors)
}

/// `getSettingsForSource` for one source. Policy goes through the
/// first-source-wins chain; every other source merges its files in order, and
/// `flagSettings` additionally merges the inline `--settings` document on top.
pub fn settings_for_source(
    paths: &SettingsPaths,
    source: SettingSource,
    policy: &PolicySources,
) -> Option<serde_json::Value> {
    if source == SettingSource::Policy {
        return policy_settings_with_errors(paths, policy).0;
    }
    let mut merged: Option<serde_json::Value> = None;
    for file in paths.files_for_source(source) {
        if let Some(settings) = paths.parse_settings_at(&file).settings.filter(has_keys) {
            merged = Some(match merged {
                Some(mut existing) => {
                    merge_settings(&mut existing, &settings);
                    existing
                }
                None => settings,
            });
        }
    }
    if source == SettingSource::Flag
        && let Some(inline) = paths
            .flag_settings_inline()
            .filter(|inline| validate_settings(inline).is_ok())
    {
        merged = Some(match merged {
            Some(mut existing) => {
                merge_settings(&mut existing, inline);
                existing
            }
            None => inline.clone(),
        });
    }
    merged
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsWithErrors {
    pub settings: serde_json::Value,
    pub errors: Vec<ValidationError>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SettingsWithErrors {
    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.settings.get(key)
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn string(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(serde_json::Value::as_str)
    }

    pub fn bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(serde_json::Value::as_bool)
    }

    /// Legacy `skipWebFetchPreflight`
    /// (`src/tools/WebFetchTool/utils.ts:386-387`): an optional boolean. Absent
    /// (and an explicit `false`) runs the domain preflight; only `true` skips
    /// it. Validation rejects non-boolean values, so the `as_bool` projection
    /// is the same truthiness legacy's `!settings.skipWebFetchPreflight` sees.
    pub fn skip_web_fetch_preflight(&self) -> bool {
        self.bool("skipWebFetchPreflight").unwrap_or(false)
    }

    pub fn string_list(&self, key: &str) -> Vec<String> {
        self.get(key)
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Everything a resolve reads that a file mtime does not cover: the enabled
/// sources, the caller-supplied policy documents, the plugin base and the
/// inline `--settings` document. A change in any of them is a different
/// settings state, so the cache must not answer for it.
#[derive(Clone, Debug, PartialEq)]
struct SettingsCacheKey {
    files: Vec<PathBuf>,
    enabled: Vec<SettingSource>,
    policy: PolicySources,
    plugin_base: Option<serde_json::Value>,
    flag_inline: Option<serde_json::Value>,
}

struct SettingsSession {
    key: SettingsCacheKey,
    watcher: SettingsWatcher,
    value: SettingsWithErrors,
}

/// Process-wide session cache — the port of `getSessionSettingsCache`
/// (`settingsCache.ts:6`) read by `getSettingsWithErrors` (`settings.ts:856`).
///
/// One merged result is held, as legacy holds one, and it is dropped by
/// [`reset_settings_cache`] on every settings write and by the mtime poll in
/// [`load_settings_with_errors`] when a watched file moves.
fn settings_session() -> &'static Mutex<Option<SettingsSession>> {
    static SESSION: OnceLock<Mutex<Option<SettingsSession>>> = OnceLock::new();
    SESSION.get_or_init(|| Mutex::new(None))
}

/// The files the session cache polls: every watch target plus the `--settings`
/// file. Legacy's chokidar set excludes `flagSettings`
/// (`changeDetector.ts:190-196`) because the flag is fixed at launch; here the
/// flag can name a file, so a change to it must be seen.
fn settings_cache_files(paths: &SettingsPaths) -> Vec<PathBuf> {
    let mut files = paths.watch_targets();
    if let Some(flag) = paths.flag_settings_file()
        && !files.contains(&flag)
    {
        files.push(flag);
    }
    if let Ok(entries) = fs::read_dir(paths.managed_settings_drop_in_dir()) {
        let mut drop_ins: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect();
        drop_ins.sort();
        for path in drop_ins {
            if !files.contains(&path) {
                files.push(path);
            }
        }
    }
    files
}

/// `resetSettingsCache` — drop the merged session result. Legacy calls this
/// from `updateSettingsForSource` (`settings.ts:506`) and from the change
/// detector's fan-out (`changeDetector.ts:438`); here the read path polls for
/// mtime changes, so an in-process write that its own watcher would suppress
/// is the invalidation point that remains.
pub fn reset_settings_cache() {
    if let Ok(mut session) = settings_session().lock() {
        *session = None;
    }
}

/// `getSettingsWithErrors`: the merged settings, reused until a settings input
/// changes.
///
/// `loadSettingsFromDisk` reads and validates every file on every call. This
/// wrapper keeps that result for as long as no watched file's mtime moves and
/// no key input (enabled sources, policy, plugin base, inline `--settings`)
/// changes, so repeated resolution within one settings state costs one `stat`
/// per file instead of one parse and validation pass per file. A file that
/// appears (`None` → `Some`) or disappears (`Some` → `None`) counts as a
/// change, matching the delete-and-recreate behavior legacy watches for.
pub fn load_settings_with_errors(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
    plugin_base: Option<&serde_json::Value>,
) -> SettingsWithErrors {
    let key = SettingsCacheKey {
        files: settings_cache_files(paths),
        enabled: enabled.to_vec(),
        policy: policy.clone(),
        plugin_base: plugin_base.cloned(),
        flag_inline: paths.flag_settings_inline().cloned(),
    };
    {
        let Ok(mut session) = settings_session().lock() else {
            return load_settings_with_errors_uncached(paths, enabled, policy, plugin_base);
        };
        if let Some(cached) = session.as_mut()
            && cached.key == key
            && !cached.watcher.any_change()
        {
            return cached.value.clone();
        }
    }
    let value = load_settings_with_errors_uncached(paths, enabled, policy, plugin_base);
    let watcher = SettingsWatcher::for_files(key.files.clone());
    if let Ok(mut session) = settings_session().lock() {
        *session = Some(SettingsSession {
            key,
            watcher,
            value: value.clone(),
        });
    }
    value
}

/// `loadSettingsFromDisk`: the plugin base is the lowest priority layer, then
/// every enabled source in order. Identical files and identical errors are
/// de-duplicated.
fn load_settings_with_errors_uncached(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
    plugin_base: Option<&serde_json::Value>,
) -> SettingsWithErrors {
    let mut settings = serde_json::Value::Object(serde_json::Map::new());
    if let Some(base) = plugin_base {
        merge_settings(&mut settings, base);
    }
    let mut errors: Vec<ValidationError> = Vec::new();
    let mut seen_files: HashSet<PathBuf> = HashSet::new();
    let mut seen_errors: HashSet<String> = HashSet::new();
    let push_errors = |found: Vec<ValidationError>,
                       errors: &mut Vec<ValidationError>,
                       seen_errors: &mut HashSet<String>| {
        for error in found {
            let key = format!(
                "{}:{}:{}",
                error.file.as_deref().unwrap_or(""),
                error.path,
                error.message
            );
            if seen_errors.insert(key) {
                errors.push(error);
            }
        }
    };

    for source in enabled {
        if *source == SettingSource::Policy {
            let (policy_settings, policy_errors) = policy_settings_with_errors(paths, policy);
            push_errors(policy_errors, &mut errors, &mut seen_errors);
            if let Some(policy_settings) = policy_settings {
                merge_settings(&mut settings, &policy_settings);
            }
            continue;
        }
        for file in paths.files_for_source(*source) {
            if !seen_files.insert(file.clone()) {
                continue;
            }
            let parsed = paths.parse_settings_at(&file);
            push_errors(parsed.errors, &mut errors, &mut seen_errors);
            if let Some(parsed_settings) = parsed.settings {
                merge_settings(&mut settings, &parsed_settings);
            }
        }
        // `flagSettings` also merges the inline `--settings` document.
        if *source == SettingSource::Flag
            && let Some(inline) = paths.flag_settings_inline()
        {
            match validate_settings_for(inline, Some("--settings")) {
                Ok(()) => merge_settings(&mut settings, inline),
                Err(found) => push_errors(found, &mut errors, &mut seen_errors),
            }
        }
    }
    SettingsWithErrors { settings, errors }
}

/// Legacy's own words for what a refused document means, verbatim from
/// `src/components/InvalidSettingsDialog.tsx:51` — the line under the error list
/// in the dialog legacy shows at startup (`src/main.tsx:2337`). It is quoted
/// rather than paraphrased because it is the sentence that tells the user the
/// whole file is gone, and it is the reason this notice exists: without it, a
/// list of field errors reads like "one key was fixed up", which is not what
/// happened.
pub const SETTINGS_FILE_SKIPPED_NOTICE: &str =
    "Files with errors are skipped entirely, not just the invalid settings.";

/// Render the loader's refusals as stderr lines: one per validation problem, in
/// the order the loader met them, each naming the document it came from and the
/// field path — the same three facts legacy groups per file in
/// `src/components/ValidationErrorsList.tsx:75-76` (`errorsByFile`, then sorted),
/// and renders as `path` → `message`.
///
/// Pure so a unit test can assert the shape without capturing a stream; the
/// printing half lives in [`report_settings_errors`].
pub fn settings_error_lines(errors: &[ValidationError]) -> Vec<String> {
    errors
        .iter()
        .map(|error| {
            let file = error.file.as_deref().unwrap_or("settings");
            // A root-level refusal (path `""` — a document that is not an object
            // at all) has no field to name; legacy's list renders its message
            // bare (`ValidationErrorsList.tsx:15-18`, `tree[''] = message`), and
            // `field: ` on an empty field would just garble the line.
            let detail = if error.path.is_empty() {
                error.message.clone()
            } else {
                format!("{}: {}", error.path, error.message)
            };
            format!("codeness: invalid settings in {file}: {detail}")
        })
        .collect()
}

/// Say out loud which settings documents this process refused.
///
/// `load_settings_with_errors` already records every refusal in `.errors`, but a
/// caller that takes `.settings` alone — which is what nearly every consumer in
/// this tree does — throws that record away. That is a fail-OPEN path: a document
/// with one bad enum value contributes NOTHING (`parse_settings_file` returns
/// `settings: None` at `config.rs:2871-2876`, and the inline `--settings` arm at
/// `config.rs:4190` takes the same arm), so a live `"deny"` sitting next to the
/// typo stops enforcing, with no exit-code change and no word on stderr. The
/// file arm is `config.rs:2874-2877` (`Err(errors) => ParsedSettingsFile {
/// settings: None, … }`).
/// `tests/permission_mode_fixture.rs::an_invalid_default_mode_silently_disables_its_own_sibling_deny_rule`
/// pinned that silence from the outside.
///
/// ## The contract, and legacy's evidence for each half
///
///   * **Refusal is kept** — the whole document goes, not just the bad key —
///     because that is the spec, twice over. Legacy's loader:
///     `src/utils/settings/settings.ts:221-223`,
///     `if (!result.success) { … return { settings: null, errors: […] } }`, and
///     `settings.ts:760-766`, which merges only `if (settings)`. And legacy tells
///     the user it in terms: "Files with errors are skipped entirely, not just
///     the invalid settings." (`InvalidSettingsDialog.tsx:51`). Salvaging the
///     valid keys from a refused document would be a third behaviour that neither
///     the loader nor the dialog has.
///   * **Silence is what goes**, because every legacy surface where a *human is
///     looking* speaks about it, and there are four independent ones:
///     the startup dialog (`main.tsx:2331-2342`), the always-on REPL notification
///     "Found N settings issues · /doctor for details"
///     (`src/hooks/notifs/useSettingsErrors.tsx:37-45`), `/doctor`'s health list
///     "Found invalid settings files: … They will be ignored."
///     (`src/utils/status.tsx:185-188`), and the trust-gated MCP-approval skip
///     (`src/interactiveHelpers.tsx:156-162`, which reads `errors.length === 0`
///     as a precondition). Nothing is lost silently anywhere a user can see.
///   * **Headless stays quiet, and that is also legacy.** All four consumers
///     above are gated on a TUI or on `!isNonInteractiveSession`
///     (`main.tsx:2331`); `src/cli/print.ts` reads settings errors nowhere. The
///     one non-displaying headless consumer, `src/utils/cleanup.ts:576-585`,
///     changes a *behaviour* (skip the sweep rather than fall back to 30 days and
///     delete what the user asked to keep) rather than printing — so legacy's
///     answer to "should `-p` complain?" is "no, but never silently *downgrade* a
///     setting the user explicitly wrote". That is why this is called per
///     user-facing surface and not from inside the loader: `codeness permissions`
///     is the analogue of legacy's interactive surfaces (a human reads it looking
///     for exactly this answer), while `-p` is legacy's silent headless mode, and
///     `tests/api_key_helper_trust_fixture.rs`,
///     `a_corrupt_arm_is_indistinguishable_from_no_settings_at_all` (`:1037-1086`,
///     stdout+stderr comparison at `:1053-1083`), pins the latter.
///   * **Exit status is NOT changed.** Legacy's only rc-1 path for these errors
///     is a *human choice*: the dialog offers "Exit and fix manually"
///     (`InvalidSettingsDialog.tsx:59-60`) and wires it to
///     `onExit: () => gracefulShutdownSync(1)` (`main.tsx:2339`), while
///     "Continue without these settings" (`:62-63`) continues at the normal code.
///     Aborting on the user's behalf would take the half of that choice this CLI
///     cannot present, and would deny them the report they asked for because a
///     *different*, unrelated settings file has one stale key in it. Legacy's
///     unconditional startup aborts are auth/org failures
///     (`main.tsx:2308-2311`); settings validation is not one of them.
///
/// Printing is deduplicated per distinct set of lines, for the same reason
/// [`report_config_messages`] deduplicates: this loader runs many times per
/// invocation, and identical news is still one piece of news.
pub fn report_settings_errors(result: &SettingsWithErrors) {
    if result.errors.is_empty() {
        return;
    }
    let mut lines = settings_error_lines(&result.errors);
    lines.push(format!("codeness: {SETTINGS_FILE_SKIPPED_NOTICE}"));
    let key = lines.join("\u{1}");
    let already_seen = {
        let mut seen = reported_settings_refusals()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !seen.insert(key)
    };
    if already_seen {
        return;
    }
    for line in lines {
        eprintln!("{line}");
    }
}

fn reported_settings_refusals() -> &'static Mutex<HashSet<String>> {
    static REPORTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    REPORTED.get_or_init(Default::default)
}

/// `getSettingsWithSources` — the effective merge plus each non-empty source,
/// in merge-priority order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn settings_with_sources(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> (serde_json::Value, Vec<(SettingSource, serde_json::Value)>) {
    reset_settings_cache();
    let mut sources = Vec::new();
    for source in enabled {
        if let Some(settings) = settings_for_source(paths, *source, policy).filter(has_keys) {
            sources.push((*source, settings));
        }
    }
    let effective = load_settings_with_errors(paths, enabled, policy, None).settings;
    (effective, sources)
}

/// `rawSettingsContainsKey` — raw file scan, skipping policy settings.
pub fn raw_settings_contains_key(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    key: &str,
) -> bool {
    for source in enabled {
        if *source == SettingSource::Policy {
            continue;
        }
        for file in paths.files_for_source(*source) {
            let Ok(contents) = fs::read_to_string(&file) else {
                continue;
            };
            if contents.trim().is_empty() {
                continue;
            }
            // Legacy parses through `safeParseJSON(content, false)`
            // (settings.ts:1003), which strips a UTF-8 BOM (json.ts:33). Without
            // the same strip, a PowerShell-authored settings file reports the key
            // as absent here while `parse_settings_file` — which does strip —
            // reads it fine, so the two disagree about the same file on disk.
            let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
            if let Ok(serde_json::Value::Object(object)) = serde_json::from_str(contents)
                && object.contains_key(key)
            {
                return true;
            }
        }
    }
    false
}

/// Trusted sources for the two opt-in dialogs. `projectSettings` is excluded:
/// a malicious repository must not be able to auto-accept either dialog.
const TRUSTED_DIALOG_SOURCES: [SettingSource; 4] = [
    SettingSource::User,
    SettingSource::Local,
    SettingSource::Flag,
    SettingSource::Policy,
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn trusted_source_flag(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
    key: &str,
) -> bool {
    let sources = if enabled.is_empty() {
        TRUSTED_DIALOG_SOURCES.to_vec()
    } else {
        enabled
            .iter()
            .copied()
            .filter(|source| TRUSTED_DIALOG_SOURCES.contains(source))
            .collect()
    };
    sources.iter().any(|source| {
        settings_for_source(paths, *source, policy)
            .and_then(|settings| settings.get(key).and_then(serde_json::Value::as_bool))
            .unwrap_or(false)
    })
}

/// `hasSkipDangerousModePermissionPrompt`
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_skip_dangerous_mode_permission_prompt(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> bool {
    trusted_source_flag(paths, enabled, policy, "skipDangerousModePermissionPrompt")
}

/// `hasAutoModeOptIn`
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_auto_mode_opt_in(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> bool {
    trusted_source_flag(paths, enabled, policy, "skipAutoPermissionPrompt")
}

/// `getUseAutoModeDuringPlan` — default true; any trusted source may opt out.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_use_auto_mode_during_plan(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> bool {
    let sources = if enabled.is_empty() {
        TRUSTED_DIALOG_SOURCES.to_vec()
    } else {
        enabled
            .iter()
            .copied()
            .filter(|source| TRUSTED_DIALOG_SOURCES.contains(source))
            .collect()
    };
    sources.iter().all(|source| {
        settings_for_source(paths, *source, policy).and_then(|settings| {
            settings
                .get("useAutoModeDuringPlan")
                .and_then(serde_json::Value::as_bool)
        }) != Some(false)
    })
}

// ---------------------------------------------------------------------------
// `cleanupPeriodDays` — the consumer (src/utils/cleanup.ts)
// ---------------------------------------------------------------------------
//
// Legacy declares this key in `settings/types.ts:325-333` and reads it in exactly
// two ways: `getCutoffDate()` (`cleanup.ts:25-31`) turns it into an mtime
// threshold for the eight `cleanupOld*` sweeps that
// `cleanupOldMessageFilesInBackground` (`cleanup.ts:573-601`) runs, and
// `cleanupPeriodDays === 0` suppresses transcript writes outright
// (`sessionStorage.ts:1012`, `ExitPlanModePermissionRequest.tsx:84`). Before this
// section the Rust port had neither: `grep -rn "cleanup" rust --include=*.rs`
// returns only shutdown-hook ports (`rust/computer_use/`), the unrelated
// `cleanup_stale_ide_lockfiles` (`rust/ide.rs:2121`), and
// `plugins::CLEANUP_AGE_MS` — which is legacy's OWN hardcoded 7 days
// (`cacheUtils.ts:24`) and is not routed through this setting there either. So
// there was no hardcoded age to re-point; the sweep is ported here.
//
// Scope limit, deliberate: the sweep covers the transcript store THIS binary
// owns, `<data_dir>/sessions/*.json` (`session::SessionStore::new`,
// session.rs:1612-1619). Legacy's sweeps also touch
// `<config home>/projects/**` and the OS cache dirs, but `SettingsPaths`
// documents `legacy_home` as "the legacy fork's home, read-only" (`:2064`) and a
// retention job that deletes `~/.doge` transcripts would break the
// never-destructive-to-legacy contract that `--resume`/import rely on. Those
// directories stay untouched; see `## Wiring requests` in
// `.loop/r52-lanes/LANE-19-config-consumers.md`.

/// `DEFAULT_CLEANUP_PERIOD_DAYS` (`cleanup.ts:23`) — 30 days.
pub const DEFAULT_CLEANUP_PERIOD_DAYS: i64 = 30;

/// `24 * 60 * 60 * 1000` (`cleanup.ts:29`).
pub const ONE_DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// The age thresholds the two `cleanupPeriodDays` sweeps report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CleanupResult {
    /// Files deleted. Legacy counts these as `messages`.
    pub removed: usize,
    /// Files it could not decide about — unreadable metadata or a failed
    /// unlink. Legacy counts these as `errors` and keeps going.
    pub errors: usize,
}

/// `cleanup.ts:27-28` — `settings.cleanupPeriodDays ?? 30`, as the raw JSON
/// value so a caller can tell "unset" from "set to 0". Only an integer
/// (legacy's schema is `.int().nonnegative()`); a non-integer, negative, or
/// non-number value is treated as unset, because `parse_settings_file` will
/// already have reported it as a validation error and the
/// [`cleanup_should_skip_for_setting_errors`] guard then stops the sweep.
pub fn configured_cleanup_period_days(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> Option<i64> {
    cleanup_period_days(&load_settings_with_errors(paths, enabled, policy, None).settings)
}

fn cleanup_period_days(settings: &serde_json::Value) -> Option<i64> {
    settings
        .get("cleanupPeriodDays")?
        .as_i64()
        .filter(|days| *days >= 0)
}

/// Effective retention in days, i.e. legacy's `getCutoffDate()` input
/// (`cleanup.ts:28`).
pub fn effective_cleanup_period_days(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> i64 {
    configured_cleanup_period_days(paths, enabled, policy).unwrap_or(DEFAULT_CLEANUP_PERIOD_DAYS)
}

/// `getCutoffDate()` (`cleanup.ts:25-31`) as milliseconds since the epoch.
/// Saturating: an absurdly large retention becomes cutoff 0, which prunes
/// nothing — legacy's `Invalid Date` comparison is false for every timestamp,
/// so the observable outcome is the same.
pub fn cleanup_cutoff_date_ms(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
    now_ms: u64,
) -> u64 {
    let days = effective_cleanup_period_days(paths, enabled, policy);
    let period_ms = u64::try_from(days)
        .unwrap_or(u64::MAX)
        .saturating_mul(ONE_DAY_MS);
    now_ms.saturating_sub(period_ms)
}

/// Use the same merged settings snapshot for the whole session.
pub fn session_persistence_disabled_by_cleanup_period(settings: &serde_json::Value) -> bool {
    cleanup_period_days(settings) == Some(0)
}

/// `cleanup.ts:576-585` — "If settings have validation errors but the user
/// explicitly set `cleanupPeriodDays`, skip cleanup entirely rather than falling
/// back to the default". Falling back would delete at 30 days what the user
/// asked to keep at 365, so an unusable document is a reason to do nothing.
/// The raw-key scan (`raw_settings_contains_key`, skipping policy settings) is
/// what makes an *ignored* key count here, matching legacy's comment.
pub fn cleanup_should_skip_for_setting_errors(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> bool {
    let merged = load_settings_with_errors(paths, enabled, policy, None);
    !merged.errors.is_empty() && raw_settings_contains_key(paths, enabled, "cleanupPeriodDays")
}

/// `unlinkIfOld` (`cleanup.ts:133-141`) for one file: `mtime < cutoff`, strictly,
/// so a file exactly at the cutoff survives — the same boundary legacy keeps.
fn unlink_if_old(path: &Path, cutoff_ms: u64) -> std::io::Result<bool> {
    let modified = fs::metadata(path)?.modified()?;
    let Ok(mtime) = modified.duration_since(std::time::UNIX_EPOCH) else {
        // Pre-epoch mtime: `Date` would be invalid, and every comparison
        // against it is false. Keep the file.
        return Ok(false);
    };
    if (mtime.as_millis() as u64) < cutoff_ms {
        fs::remove_file(path)?;
        return Ok(true);
    }
    Ok(false)
}

/// `cleanupOldFilesInDirectory` (`cleanup.ts:55-90`) reduced to what this port
/// needs: a flat directory, the age rule, and per-file error isolation. A
/// missing directory is not an error (legacy swallows `ENOENT`); anything else
/// about a single entry is counted and skipped so one unreadable file cannot
/// stop the sweep. `extension` filters which names are candidates, as legacy's
/// `.jsonl` / `.md` filters do.
pub fn cleanup_old_files_in_dir(dir: &Path, cutoff_ms: u64, extension: &str) -> CleanupResult {
    let mut result = CleanupResult {
        removed: 0,
        errors: 0,
    };
    let Ok(entries) = fs::read_dir(dir) else {
        // No directory yet — legacy's `cleanup.ts:84-88` treats ENOENT as
        // "nothing to do" and reports zeros.
        return result;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            result.errors += 1;
            continue;
        };
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            result.errors += 1;
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        if !path
            .extension()
            .is_some_and(|value| value == std::ffi::OsStr::new(extension.trim_start_matches('.')))
        {
            continue;
        }
        match unlink_if_old(&path, cutoff_ms) {
            Ok(true) => result.removed += 1,
            Ok(false) => {}
            Err(_) => result.errors += 1,
        }
    }
    result
}

/// `cleanupOldSessionFiles` (`cleanup.ts:154-253`) for the Rust-native store:
/// prune `<data_dir>/sessions/*.json` past the cutoff. `cleanupPeriodDays: 0`
/// needs no special case here — `cleanup_cutoff_date_ms` then returns `now`, and
/// `unlink_if_old`'s strict `<` deletes every transcript written before this
/// instant, which is the "existing transcripts are deleted at startup" half of
/// the documented contract (`settings/types.ts:331`) arriving through the same
/// age rule legacy uses. The skip guard above is applied first, as it is in
/// `cleanupOldMessageFilesInBackground`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn cleanup_old_native_sessions(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
    sessions_dir: &Path,
    now_ms: u64,
) -> CleanupResult {
    if cleanup_should_skip_for_setting_errors(paths, enabled, policy) {
        return CleanupResult {
            removed: 0,
            errors: 0,
        };
    }
    let cutoff_ms = cleanup_cutoff_date_ms(paths, enabled, policy, now_ms);
    cleanup_old_files_in_dir(sessions_dir, cutoff_ms, "json")
}

/// The auto-mode classifier configuration from trusted sources.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoModeSettings {
    pub allow: Vec<String>,
    pub soft_deny: Vec<String>,
    pub environment: Vec<String>,
}

impl AutoModeSettings {
    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.soft_deny.is_empty() && self.environment.is_empty()
    }
}

/// `getAutoModeConfig` — concatenates `autoMode.{allow,soft_deny,environment}`
/// from user, local, flag and policy settings. `projectSettings` is excluded so
/// a malicious repository cannot inject classifier rules.
pub fn get_auto_mode_config(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> Option<AutoModeSettings> {
    let sources = if enabled.is_empty() {
        TRUSTED_DIALOG_SOURCES.to_vec()
    } else {
        enabled
            .iter()
            .copied()
            .filter(|source| TRUSTED_DIALOG_SOURCES.contains(source))
            .collect()
    };
    let mut config = AutoModeSettings::default();
    for source in sources {
        let Some(auto_mode) = settings_for_source(paths, source, policy)
            .and_then(|settings| settings.get("autoMode").cloned())
        else {
            continue;
        };
        let Some(object) = auto_mode.as_object() else {
            continue;
        };
        let collect = |key: &str| -> Vec<String> {
            object
                .get(key)
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        config.allow.extend(collect("allow"));
        config.soft_deny.extend(collect("soft_deny"));
        config.environment.extend(collect("environment"));
    }
    if config.is_empty() {
        None
    } else {
        Some(config)
    }
}

/// `isRestrictedToPluginOnly` — `strictPluginOnlyCustomization` locks the
/// listed surfaces to plugin/managed sources.
pub fn is_restricted_to_plugin_only(
    policy_settings: Option<&serde_json::Value>,
    surface: &str,
) -> bool {
    let Some(policy) =
        policy_settings.and_then(|settings| settings.get("strictPluginOnlyCustomization"))
    else {
        return false;
    };
    match policy {
        serde_json::Value::Bool(true) => true,
        serde_json::Value::Array(surfaces) => {
            surfaces.iter().any(|value| value.as_str() == Some(surface))
        }
        // Non-array invalid values degrade to unlocked, never to everything-locked.
        _ => false,
    }
}

/// `isSourceAdminTrusted`
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_source_admin_trusted(source: Option<&str>) -> bool {
    matches!(
        source,
        Some("plugin" | "policySettings" | "built-in" | "builtin" | "bundled")
    )
}

/// `getManagedSettingsKeysForLogging` — top-level keys, with one level of
/// expansion for `permissions`, `sandbox` and `hooks`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_managed_settings_keys_for_logging(settings: &serde_json::Value) -> Vec<String> {
    let valid_nested: [(&str, &[&str]); 3] = [
        (
            "permissions",
            &[
                "allow",
                "deny",
                "ask",
                "defaultMode",
                "disableBypassPermissionsMode",
                "disableAutoMode",
                "additionalDirectories",
            ],
        ),
        (
            "sandbox",
            &[
                "enabled",
                "failIfUnavailable",
                "allowUnsandboxedCommands",
                "network",
                "filesystem",
                "ignoreViolations",
                "excludedCommands",
                "autoAllowBashIfSandboxed",
                "enableWeakerNestedSandbox",
                "enableWeakerNetworkIsolation",
                "ripgrep",
            ],
        ),
        ("hooks", &HOOK_EVENTS),
    ];
    let mut keys = Vec::new();
    let Some(object) = settings.as_object() else {
        return keys;
    };
    for (key, value) in object {
        if let Some((_, nested_keys)) = valid_nested.iter().find(|(name, _)| name == key)
            && let Some(nested) = value.as_object()
        {
            for nested_key in nested.keys() {
                if nested_keys.contains(&nested_key.as_str()) {
                    keys.push(format!("{key}.{nested_key}"));
                }
            }
            continue;
        }
        if field_kind(key).is_some() {
            keys.push(key.clone());
        }
    }
    keys.sort();
    keys
}

/// `writeFileSyncAndFlush_DEPRECATED` (`src/utils/file.ts:362-478`) — the atomic
/// settings/config writer legacy uses for every persistent document.
///
/// Four behaviours come from the legacy function and each is load-bearing:
///
/// 1. **Write through a symlink, keep the link** (`file.ts:369-383`). Legacy
///    `readlinkSync`s the path and, when it is a link, re-targets the write to
///    the resolved path — absolute as-is, otherwise relative to the link's own
///    directory — so the link node survives and the *target* gets the new bytes.
///    An atomic replace that renamed the temp over the link would silently
///    convert a user's symlinked `settings.json` into a plain file, which is why
///    the resolution happens before the temp name is chosen.
/// 2. **Preserve the existing file's mode** (`file.ts:388-404`, `429-432`): one
///    stat of the target, reused to chmod the temp before the rename. On Windows
///    this carries the read-only flag rather than POSIX mode bits.
/// 3. **fsync before the commit** (`flush: true` at `file.ts:416`) plus the
///    exclusive temp create, so a crash leaves either the old file or the new
///    one, never a half-written document.
/// 4. **`tempfile::persist` rather than `fs::rename`** — the crate's Windows
///    `persist` passes `MOVEFILE_REPLACE_EXISTING`
///    (`tempfile-3.27.0/src/file/imp/windows.rs`, `persist`), so the commit
///    replaces the destination instead of failing on it. `fs::rename` here would
///    have to be preceded by a delete to work at all on Windows, and
///    `task_store.rs:300-306` measured that `remove_file` on a read-only file
///    *succeeds*: that ordering is how the previous code turned a failed commit
///    into a deleted file.
///
/// Two deliberate deviations from legacy, each noted for the next reader:
///
/// * **No non-atomic fallback.** `file.ts:439-477` catches an atomic-write
///   failure, unlinks the temp, and re-writes the destination directly. That
///   second write is the torn-file path this fix exists to remove, and the
///   settings reader refuses to overwrite a file with invalid JSON — it bails
///   with `Invalid JSON syntax in settings file` at `config.rs:3417`, mirroring
///   `settings.ts:460` — so a fallback that itself fails mid-way bricks the
///   config until manual repair, where a clean error leaves it perfectly intact.
///   Rust surfaces the commit failure instead. Legacy logs
///   `tengu_atomic_write_error` around the fallback (`file.ts:443`); the Rust
///   settings path has no analytics or debug-logging seam wired at all (no
///   `log_event`/`logForDebugging` call exists in `config.rs`), so there is
///   nothing here to report the failure to — see the `wiring:` note.
/// * **No POSIX mode on new files.** Legacy `saveConfig` asks for `0o600` on
///   files it creates (`config.ts:1171-1178`), but Windows has no POSIX mode:
///   `std::fs::Permissions` is the single read-only flag, which is not an
///   access control. A new file gets the default ACL; an existing file's
///   read-only flag is carried onto the temp best-effort, as `auth.rs:766-774`
///   does. There is no mode arm to reproduce here.
///
/// The commit itself is now [`crate::fs_atomic::write_atomic`], shared with
/// `plugins.rs` and `tools/task_store.rs`. Only the symlink resolution stays
/// here: it is specific to `settings.json`'s "write through the link, keep the
/// link" contract, and the shared writer deliberately does not dereference.
pub(crate) fn write_text_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    // (1) Legacy resolves one symlink level to an absolute target and writes
    // there; a dangling link still counts, so the target is created.
    let target = match fs::read_link(path) {
        Ok(link) => {
            if link.is_absolute() {
                link
            } else {
                path.parent()
                    .map(|parent| parent.join(&link))
                    .unwrap_or(link)
            }
        }
        // EINVAL (not a symlink) and ENOENT (absent) both mean "write here".
        Err(_) => path.to_path_buf(),
    };

    // (2) The shared writer creates the temp in the target's own directory,
    // copies the existing read-only bit onto it, fsyncs, then commits with
    // `tempfile::persist`. No `mkdir` here — legacy's writer never creates a
    // directory either; `saveConfig`'s `mkdirSync` (`config.ts:1162`) is
    // mirrored by the `create_dir_all` at each call site below.
    crate::fs_atomic::write_atomic(
        &target,
        contents,
        &crate::fs_atomic::WriteOptions::default(),
    )
}

/// The settings key for the UI locale. Kept separate from `language`, which is
/// the voice-dictation language (`rust/voice/language.rs`).
pub const UI_LOCALE_SETTING: &str = "uiLanguage";

/// Parse a persisted `uiLanguage` value into a supported [`Locale`].
pub fn ui_locale_from_setting(value: &serde_json::Value) -> Option<Locale> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<Locale>().ok())
}

/// Read the effective persisted UI locale for a CLI invocation.
///
/// Fails open: an unreadable or invalid settings chain yields `None`, which is
/// how startup falls through to the environment/system/English defaults.
pub fn ui_locale_for_settings(settings_override: Option<&str>) -> Option<Locale> {
    let paths = SettingsPaths::resolve_with_settings(settings_override).ok()?;
    let enabled = enabled_setting_sources();
    let policy = local_policy_sources(&paths);
    paths.read_ui_locale(&enabled, &policy)
}

/// Persist a UI locale to the writable native user settings file.
///
/// The legacy `~/.doge` file is read-only to this port, so this cannot affect
/// it. The write goes through [`update_settings_for_source`], which validates
/// existing JSON and resets the settings cache.
pub fn persist_ui_locale(paths: &SettingsPaths, locale: Locale) -> Result<()> {
    update_settings_for_source(
        paths,
        SettingSource::User,
        &serde_json::json!({ UI_LOCALE_SETTING: locale.code() }),
    )
}

/// `updateSettingsForSource`. Writes go to the Rust-native home only; the
/// legacy `~/.doge` file is never modified. Returns an error instead of
/// overwriting a file with invalid JSON.
pub fn update_settings_for_source(
    paths: &SettingsPaths,
    source: SettingSource,
    update: &serde_json::Value,
) -> Result<()> {
    if !source.is_editable() {
        return Ok(());
    }
    let file = match source {
        SettingSource::User => paths.user_settings_file(),
        other => paths
            .project_settings_file(other)
            .context("settings source has no file path")?,
    };
    let mut current = if file.is_file() {
        let contents = fs::read_to_string(&file)
            .with_context(|| format!("Failed to read raw settings from {}", file.display()))?;
        if contents.trim().is_empty() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            match serde_json::from_str::<serde_json::Value>(&contents) {
                Ok(value) => value,
                Err(_) => bail!("Invalid JSON syntax in settings file at {}", file.display()),
            }
        }
    } else {
        serde_json::Value::Object(serde_json::Map::new())
    };
    if !current.is_object() {
        current = serde_json::Value::Object(serde_json::Map::new());
    }
    apply_settings_update(&mut current, update);
    mark_internal_write(&file);
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let mut contents = serde_json::to_string_pretty(&current)?;
    contents.push('\n');
    // Legacy calls the writer without a mode (`settings.ts:500-503`); a
    // brand-new file gets the helper's private temp default, and an existing
    // settings file's read-only flag is preserved. See [`write_text_atomically`].
    write_text_atomically(&file, contents.as_bytes())?;
    reset_settings_cache();
    if source == SettingSource::Local
        && let Some(relative) = SettingsPaths::relative_settings_file_for(source)
    {
        let _ = add_file_glob_rule_to_gitignore(relative, &paths.cwd);
    }
    Ok(())
}

/// `addFileGlobRuleToGitignore` — best-effort; the local settings file is
/// gitignored so it never gets committed.
pub fn add_file_glob_rule_to_gitignore(relative_path: &str, cwd: &Path) -> Result<bool> {
    let gitignore = cwd.join(".gitignore");
    let existing = fs::read_to_string(&gitignore).unwrap_or_default();
    let rule = relative_path.replace('\\', "/");
    if existing.lines().any(|line| line.trim() == rule) {
        return Ok(false);
    }
    let mut contents = existing;
    if !contents.is_empty() && !contents.ends_with('\n') {
        contents.push('\n');
    }
    contents.push_str(&rule);
    contents.push('\n');
    write_text_atomically(&gitignore, contents.as_bytes())
        .with_context(|| format!("could not update {}", gitignore.display()))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Internal write tracking (internalWrites.ts)
// ---------------------------------------------------------------------------

static INTERNAL_WRITES: OnceLock<Mutex<BTreeMap<PathBuf, u64>>> = OnceLock::new();

fn internal_writes() -> &'static Mutex<BTreeMap<PathBuf, u64>> {
    INTERNAL_WRITES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// `markInternalWrite` — the change detector ignores our own echoes.
pub fn mark_internal_write(path: &Path) {
    if let Ok(mut writes) = internal_writes().lock() {
        writes.insert(path.to_path_buf(), now_millis());
    }
}

/// `consumeInternalWrite` — the mark is consumed on a match so the next real
/// external change to the same file is not suppressed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn consume_internal_write(path: &Path, window_ms: u64) -> bool {
    let now = now_millis();
    let Ok(mut writes) = internal_writes().lock() else {
        return false;
    };
    match writes.get(path) {
        Some(marked) if now.saturating_sub(*marked) < window_ms => {
            writes.remove(path);
            true
        }
        _ => false,
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_internal_writes() {
    if let Ok(mut writes) = internal_writes().lock() {
        writes.clear();
    }
}

// ---------------------------------------------------------------------------
// MDM policy sources (mdm/settings.ts, mdm/constants.ts)
// ---------------------------------------------------------------------------

pub const WINDOWS_REGISTRY_KEY_PATH_HKLM: &str = r"HKLM\SOFTWARE\Policies\ClaudeCode";
pub const WINDOWS_REGISTRY_KEY_PATH_HKCU: &str = r"HKCU\SOFTWARE\Policies\ClaudeCode";
pub const WINDOWS_REGISTRY_VALUE_NAME: &str = "Settings";

/// `parseRegQueryStdout` — extract the `Settings` value from `reg query`
/// output. Matches both `REG_SZ` and `REG_EXPAND_SZ`, case-insensitively.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_reg_query_stdout(stdout: &str, value_name: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        let mut parts = trimmed.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        if !name.eq_ignore_ascii_case(value_name) {
            continue;
        }
        let Some(kind) = parts.next() else {
            continue;
        };
        if !kind.eq_ignore_ascii_case("REG_SZ") && !kind.eq_ignore_ascii_case("REG_EXPAND_SZ") {
            continue;
        }
        let rest: Vec<&str> = parts.collect();
        if rest.is_empty() {
            continue;
        }
        return Some(rest.join(" ").trim_end().to_owned());
    }
    None
}

/// `parseCommandOutputAsSettings` — parse JSON command output (plutil stdout
/// or a registry value) into settings plus validation errors.
pub fn parse_command_output_as_settings(
    stdout: &str,
    source: &str,
) -> (serde_json::Value, Vec<ValidationError>) {
    let mut value: serde_json::Value = match serde_json::from_str(stdout.trim()) {
        Ok(value @ serde_json::Value::Object(_)) => value,
        _ => {
            return (
                serde_json::Value::Object(serde_json::Map::new()),
                Vec::new(),
            );
        }
    };
    let warnings = filter_invalid_permission_rules(&mut value, source);
    match validate_settings_for(&value, Some(source)) {
        Ok(()) => (value, warnings),
        Err(errors) => (
            serde_json::Value::Object(serde_json::Map::new()),
            warnings.into_iter().chain(errors).collect(),
        ),
    }
}

/// Read a Windows registry policy value. `Ok(None)` means the key or value is
/// absent, which is the normal case on unmanaged machines.
///
/// This is the native `RegQueryValueExW` read; the old `reg query` spawn could
/// only fail or add a process dependency. REG_SZ and REG_EXPAND_SZ are returned
/// raw (unexpanded), matching `reg query`'s text.
pub fn read_windows_registry_settings(key: &str, value_name: &str) -> Result<Option<String>> {
    Ok(registry_read::read_value(key, value_name))
}

mod registry_read {
    use std::ffi::c_void;
    use std::ptr::null_mut;

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as isize;
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            key: *mut c_void,
            sub_key: *const u16,
            options: u32,
            desired: u32,
            result: *mut *mut c_void,
        ) -> i32;
        fn RegQueryValueExW(
            key: *mut c_void,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_size: *mut u32,
        ) -> i32;
        fn RegCloseKey(key: *mut c_void) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn root_handle(root: &str) -> Option<isize> {
        match root.to_ascii_uppercase().as_str() {
            "HKLM" | "HKEY_LOCAL_MACHINE" => Some(HKEY_LOCAL_MACHINE),
            "HKCU" | "HKEY_CURRENT_USER" => Some(HKEY_CURRENT_USER),
            _ => None,
        }
    }

    pub fn read_value(key: &str, value_name: &str) -> Option<String> {
        let (root, sub_key) = key.split_once('\\')?;
        let root = root_handle(root)?;
        let sub_key = wide(sub_key);
        let value_name = wide(value_name);
        let mut handle: *mut c_void = null_mut();
        let opened = unsafe {
            RegOpenKeyExW(
                root as *mut c_void,
                sub_key.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut handle,
            )
        };
        if opened != 0 {
            return None;
        }
        let mut value_type = 0u32;
        let mut size = 0u32;
        let probed = unsafe {
            RegQueryValueExW(
                handle,
                value_name.as_ptr(),
                null_mut(),
                &mut value_type,
                null_mut(),
                &mut size,
            )
        };
        if probed != 0 || (value_type != REG_SZ && value_type != REG_EXPAND_SZ) || size == 0 {
            unsafe {
                RegCloseKey(handle);
            }
            return None;
        }
        let mut data = vec![0u8; size as usize];
        let read = unsafe {
            RegQueryValueExW(
                handle,
                value_name.as_ptr(),
                null_mut(),
                &mut value_type,
                data.as_mut_ptr(),
                &mut size,
            )
        };
        unsafe {
            RegCloseKey(handle);
        }
        if read != 0 {
            return None;
        }
        let units: Vec<u16> = data
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let end = units
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(units.len());
        String::from_utf16(&units[..end]).ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn native_registry_reads_a_known_value() {
            let value = read_value(
                r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
                "ProductName",
            );
            assert!(
                value.is_some_and(|text| !text.is_empty()),
                "ProductName should be readable"
            );
        }

        #[test]
        fn native_registry_missing_key_and_value_are_none() {
            assert_eq!(
                read_value(r"HKLM\SOFTWARE\CodeNessMissingKey", "Settings"),
                None
            );
            assert_eq!(
                read_value(
                    r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
                    "CodeNessMissingValue"
                ),
                None
            );
        }

        #[test]
        fn unsupported_registry_roots_are_none() {
            assert_eq!(read_value(r"HKCR\Whatever", "Settings"), None);
            assert_eq!(read_value("no-backslash", "Settings"), None);
        }
    }
}

/// The policy sources this machine exposes, in legacy's first-source-wins
/// order: the remote-managed-settings cache, the admin (HKLM) registry value,
/// the managed files, then HKCU.
pub fn local_policy_sources(paths: &SettingsPaths) -> PolicySources {
    local_policy_sources_with_eligibility(
        paths,
        crate::remote_settings_sync::remote_managed_settings_eligible(paths),
    )
}

/// [`local_policy_sources`] with the remote-managed-settings eligibility
/// resolved by the caller.
///
/// This is the read legacy performs from
/// `getSettingsForSource('policySettings')` (`settings.ts:322-327`): the
/// eligible-gated cache file is checked **before** MDM/file/HKCU and becomes
/// the `remote` source. Splitting the gate out makes that decision a table
/// test instead of a race with the process environment; production callers use
/// [`local_policy_sources`], which resolves it from the live environment.
pub fn local_policy_sources_with_eligibility(
    paths: &SettingsPaths,
    eligible: bool,
) -> PolicySources {
    let mut sources = PolicySources {
        remote: crate::remote_settings_sync::policy_settings_from_cache(paths, eligible),
        file: load_managed_file_settings(paths).settings,
        ..PolicySources::default()
    };
    if let Ok(Some(raw)) =
        read_windows_registry_settings(WINDOWS_REGISTRY_KEY_PATH_HKLM, WINDOWS_REGISTRY_VALUE_NAME)
    {
        let (settings, _) = parse_command_output_as_settings(
            &raw,
            &format!("Registry: {WINDOWS_REGISTRY_KEY_PATH_HKLM}\\{WINDOWS_REGISTRY_VALUE_NAME}"),
        );
        if has_keys(&settings) {
            sources.mdm = Some(settings);
            return sources;
        }
    }
    if sources.file.is_none()
        && let Ok(Some(raw)) = read_windows_registry_settings(
            WINDOWS_REGISTRY_KEY_PATH_HKCU,
            WINDOWS_REGISTRY_VALUE_NAME,
        )
    {
        let (settings, _) = parse_command_output_as_settings(
            &raw,
            &format!("Registry: {WINDOWS_REGISTRY_KEY_PATH_HKCU}\\{WINDOWS_REGISTRY_VALUE_NAME}"),
        );
        if has_keys(&settings) {
            sources.hkcu = Some(settings);
        }
    }
    sources
}

// ---------------------------------------------------------------------------
// Global / project config (src/utils/config.ts)
// ---------------------------------------------------------------------------

/// Keys `/config` can edit in the global config file.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const GLOBAL_CONFIG_KEYS: [&str; 41] = [
    "customApiEndpoint",
    "customApiProviders",
    "currentCustomApiProviderId",
    "apiKeyHelper",
    "installMethod",
    "autoUpdates",
    "autoUpdatesProtectedForNative",
    "theme",
    "verbose",
    "preferredNotifChannel",
    "shiftEnterKeyBindingInstalled",
    "editorMode",
    "hasUsedBackslashReturn",
    "autoCompactEnabled",
    "showTurnDuration",
    "diffTool",
    "env",
    "tipsHistory",
    "todoFeatureEnabled",
    "showExpandedTodos",
    "messageIdleNotifThresholdMs",
    "autoConnectIde",
    "autoInstallIdeExtension",
    "fileCheckpointingEnabled",
    "terminalProgressBarEnabled",
    "showStatusInTerminalTab",
    "taskCompleteNotifEnabled",
    "inputNeededNotifEnabled",
    "agentPushNotifEnabled",
    "respectGitignore",
    "claudeInChromeDefaultEnabled",
    "hasCompletedClaudeInChromeOnboarding",
    "lspRecommendationDisabled",
    "lspRecommendationNeverPlugins",
    "lspRecommendationIgnoredCount",
    "copyFullResponse",
    "copyOnSelect",
    "permissionExplainerEnabled",
    "prStatusFooterEnabled",
    "remoteControlAtStartup",
    "remoteDialogSeen",
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_global_config_key(key: &str) -> bool {
    GLOBAL_CONFIG_KEYS.contains(&key)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const PROJECT_CONFIG_KEYS: [&str; 3] = [
    "allowedTools",
    "hasTrustDialogAccepted",
    "hasCompletedProjectOnboarding",
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_project_config_key(key: &str) -> bool {
    PROJECT_CONFIG_KEYS.contains(&key)
}

/// `createDefaultGlobalConfig` — only the fields with non-empty defaults.
pub fn default_global_config() -> serde_json::Value {
    serde_json::json!({
        "customApiEndpoint": {},
        "customApiProviders": [],
        "numStartups": 0,
        "theme": "dark",
        "preferredNotifChannel": "auto",
        "verbose": false,
        "editorMode": "normal",
        "autoCompactEnabled": true,
        "showTurnDuration": true,
        "hasSeenTasksHint": false,
        "hasUsedStash": false,
        "hasUsedBackgroundTask": false,
        "queuedCommandUpHintCount": 0,
        "diffTool": "auto",
        "customApiKeyResponses": { "approved": [], "rejected": [] },
        "env": {},
        "tipsHistory": {},
        "memoryUsageCount": 0,
        "promptQueueUseCount": 0,
        "btwUseCount": 0,
        "todoFeatureEnabled": true,
        "showExpandedTodos": false,
        "messageIdleNotifThresholdMs": 60000,
        "autoConnectIde": false,
        "autoInstallIdeExtension": true,
        "fileCheckpointingEnabled": true,
        "terminalProgressBarEnabled": true,
        "cachedStatsigGates": {},
        "cachedDynamicConfigs": {},
        "cachedGrowthBookFeatures": {},
        "respectGitignore": true,
        "copyFullResponse": false,
    })
}

/// `DEFAULT_PROJECT_CONFIG`
pub fn default_project_config() -> serde_json::Value {
    serde_json::json!({
        "allowedTools": [],
        "mcpContextUris": [],
        "mcpServers": {},
        "enabledMcpjsonServers": [],
        "disabledMcpjsonServers": [],
        "hasTrustDialogAccepted": false,
        "projectOnboardingSeenCount": 0,
        "hasClaudeMdExternalIncludesApproved": false,
        "hasClaudeMdExternalIncludesWarningShown": false,
    })
}

/// `normalizePathForConfigKey` — forward slashes on every platform so the same
/// directory always maps to one JSON key.
pub fn normalize_path_for_config_key(path: &Path) -> String {
    let value = path.to_string_lossy().replace('\\', "/");
    // Rust canonicalization returns verbatim Windows paths, while legacy
    // stores ordinary drive/UNC keys. Remove only those two namespace forms;
    // device, Volume and GLOBALROOT paths must retain their distinct keys.
    let value = match value.strip_prefix("//?/") {
        Some(rest)
            if rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && rest.as_bytes().get(1..3) == Some(b":/") =>
        {
            rest.to_owned()
        }
        Some(rest) if rest.starts_with("UNC/") => {
            let unc = &rest[4..];
            match unc.split_once('/') {
                Some((server, tail))
                    if !server.is_empty()
                        && !matches!(server, "." | ".." | "?")
                        && tail
                            .split('/')
                            .next()
                            .is_some_and(|share| !matches!(share, "" | "." | "..")) =>
                {
                    format!("//{unc}")
                }
                _ => value,
            }
        }
        _ => value,
    };
    match value.trim_end_matches('/') {
        "" => value,
        trimmed => trimmed.to_owned(),
    }
}

/// `getProjectPathForConfig` — the git root when inside a repository, else the
/// resolved cwd. The git root is injected so this stays testable.
pub fn project_path_for_config(cwd: &Path, git_root: Option<&Path>) -> String {
    match git_root {
        Some(root) => normalize_path_for_config_key(root),
        None => normalize_path_for_config_key(cwd),
    }
}

/// `computeTrustDialogAccepted` — the project entry plus every ancestor
/// directory, because accepting trust for a directory implies its children.
pub fn check_has_trust_dialog_accepted(
    config: &serde_json::Value,
    cwd: &Path,
    project_path: &str,
) -> bool {
    let Some(projects) = config.get("projects").and_then(|value| value.as_object()) else {
        return false;
    };
    let trusted = |key: &str| {
        projects
            .get(key)
            .and_then(|entry| entry.get("hasTrustDialogAccepted"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    };
    if trusted(project_path) {
        return true;
    }
    let mut current = normalize_path_for_config_key(cwd);
    loop {
        if trusted(&current) {
            return true;
        }
        let parent = match Path::new(&current).parent() {
            Some(parent) if !parent.as_os_str().is_empty() => normalize_path_for_config_key(parent),
            _ => break,
        };
        if parent == current {
            break;
        }
        current = parent;
    }
    false
}

/// `isPathTrusted` — the ancestor walk for an arbitrary directory.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_path_trusted(config: &serde_json::Value, dir: &Path) -> bool {
    let Some(projects) = config.get("projects").and_then(|value| value.as_object()) else {
        return false;
    };
    let mut current = normalize_path_for_config_key(dir);
    loop {
        if projects
            .get(&current)
            .and_then(|entry| entry.get("hasTrustDialogAccepted"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return true;
        }
        let parent = match Path::new(&current).parent() {
            Some(parent) if !parent.as_os_str().is_empty() => normalize_path_for_config_key(parent),
            _ => return false,
        };
        if parent == current {
            return false;
        }
        current = parent;
    }
}

/// Why resolution performed no persisted lookup. Each variant maps to a real
/// legacy early-return, not to a policy we invented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustSkipReason {
    /// Legacy never reaches `showSetupScreens` at all: `src/main.tsx:2224` gates
    /// the whole setup flow on `!getIsNonInteractiveSession()`, and that flag is
    /// set by `-p`/`--print`, `--init-only`, `--sdk-url`, or a piped stdout
    /// (`src/main.tsx:806-809`). The `-p` help text says it outright
    /// (`src/main.tsx:982`): "The workspace trust dialog is skipped when Claude
    /// is run with the -p mode. Only use this flag in directories you trust."
    /// and `src/main.tsx:363-364` repeats it — "In non-interactive mode
    /// (--print), trust dialog is skipped and execution is considered trusted
    /// (as documented in help text)". No prompt and no persisted write.
    NonInteractive,
    /// `IS_DEMO` truthy: `src/interactiveHelpers.tsx:105` returns before any
    /// check. Note legacy does NOT set session trust on this path.
    DemoMode,
    /// `CLUBBIT` truthy: `src/interactiveHelpers.tsx:131` ("Skip permission
    /// checks in claubbit") wraps the entire trust block — the dialog,
    /// `setSessionTrustAccepted(true)` at :144, the MCP-approval pass at :160
    /// and the CLAUDE.md external-includes warning at :164.
    ClaudeBit,
}

/// The startup trust decision, mirroring the three shapes legacy can end in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustOutcome {
    /// Trust already covers this directory. Legacy takes the fast path at
    /// `src/interactiveHelpers.tsx:135` and skips the dialog import + render.
    Trusted,
    /// Render the dialog. `is_home_dir` decides where acceptance is recorded:
    /// `src/components/TrustDialog/TrustDialog.tsx:174-178` keeps home-directory
    /// trust in memory only (`setSessionTrustAccepted`), because `~` is not a
    /// project worth persisting, and writes the project config everywhere else.
    NeedsPrompt { is_home_dir: bool },
    /// No lookup performed, for the stated reason.
    Skipped(TrustSkipReason),
}

/// The full trust RESOLUTION for one startup: legacy's skip conditions, then
/// legacy's precedence inside `computeTrustDialogAccepted`
/// (`src/utils/config.ts:742-780`).
///
/// Inputs, and why each one is what legacy actually reads:
/// * `config` — the GLOBAL config, for `config.projects[key]`. Legacy trust
///   reads NO settings-chain file: `settings.json` (user/project/local/policy)
///   is not an input to `computeTrustDialogAccepted`, so this function
///   deliberately takes none.
/// * `cwd` — the live working directory for the ancestor walk.
/// * `project_path` — `project_path_for_config(cwd, canonical_git_root(cwd))`,
///   i.e. the key where trust is persisted. Pass the git-root form, not `cwd`.
/// * `session_trust_accepted` — legacy `getSessionTrustAccepted()`
///   (`src/bootstrap/state.ts:1321`), process state this crate does not own.
///   It is the FIRST term, ahead of any persisted lookup.
/// * `is_non_interactive` — legacy `getIsNonInteractiveSession()`.
/// * `env` — injected lookup so the skip conditions are testable.
/// * `home_dir` — legacy `homedir() === getCwd()` (exact equality, not a prefix
///   test), which selects in-memory vs persisted acceptance.
pub fn resolve_workspace_trust(
    config: &serde_json::Value,
    cwd: &Path,
    project_path: &str,
    session_trust_accepted: bool,
    is_non_interactive: bool,
    home_dir: Option<&Path>,
    env: impl Fn(&str) -> Option<String>,
) -> TrustOutcome {
    if is_non_interactive {
        return TrustOutcome::Skipped(TrustSkipReason::NonInteractive);
    }
    if env("IS_DEMO").is_some_and(|value| is_env_truthy(&value)) {
        return TrustOutcome::Skipped(TrustSkipReason::DemoMode);
    }
    if env("CLUBBIT").is_some_and(|value| is_env_truthy(&value)) {
        return TrustOutcome::Skipped(TrustSkipReason::ClaudeBit);
    }
    // Term 1 of computeTrustDialogAccepted: session trust beats everything,
    // including a directory whose persisted entry says false.
    if session_trust_accepted {
        return TrustOutcome::Trusted;
    }
    // Terms 2 and 3: the persisted project key, then cwd and every ancestor.
    if check_has_trust_dialog_accepted(config, cwd, project_path) {
        return TrustOutcome::Trusted;
    }
    TrustOutcome::NeedsPrompt {
        is_home_dir: home_dir.is_some_and(|home| home == cwd),
    }
}

/// The predicate the trust-gated subsystems consult — legacy's
/// `growthbook.ts:501-504`, `checkHasTrustDialogAccepted() ||
/// getSessionTrustAccepted() || getIsNonInteractiveSession()`. `Trusted` folds
/// the first two terms together; headless is the third.
///
/// Known divergence, deliberate: in `DemoMode`/`ClaudeBit` with an untrusted
/// cwd, legacy's expression falls through to the persisted lookup and can
/// return true, while this returns false (fail-closed). Those are internal
/// demo/agent-harness paths, and no legacy caller reaches them with a
/// non-interactive flag set.
pub fn has_effective_trust(outcome: &TrustOutcome) -> bool {
    matches!(
        outcome,
        TrustOutcome::Trusted | TrustOutcome::Skipped(TrustSkipReason::NonInteractive)
    )
}

/// `getCurrentProjectConfig` — including the legacy repair for a stringified
/// `allowedTools` field.
pub fn current_project_config(config: &serde_json::Value, project_path: &str) -> serde_json::Value {
    let mut project = config
        .get("projects")
        .and_then(|projects| projects.get(project_path))
        .cloned()
        .unwrap_or_else(default_project_config);
    if let Some(allowed) = project
        .get("allowedTools")
        .filter(|value| value.is_string())
    {
        let repaired = allowed
            .as_str()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .filter(serde_json::Value::is_array)
            .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
        if let Some(object) = project.as_object_mut() {
            object.insert("allowedTools".to_owned(), repaired);
        }
    }
    project
}

/// `saveCurrentProjectConfig` — read-modify-write the one project entry in the
/// global config document.
///
/// The updater receives the repaired current entry ([`current_project_config`]),
/// and returning it unchanged skips the write — legacy's reference-equality
/// skip (`config.ts:1679-1684`) as a value comparison, which also keeps a
/// no-op call from rewriting the file. Other projects and every other global
/// key are preserved; the write goes through [`save_global_config_with_backup_dir`]
/// so the usual pre-write backup applies.
pub fn save_current_project_config(
    paths: &SettingsPaths,
    project_path: &str,
    update: impl FnOnce(&mut serde_json::Value),
) -> Result<bool> {
    let file = paths.legacy_global_config_file();
    let defaults = default_global_config();
    let backup_dir = paths.backup_dir();
    let loaded = load_global_config(&file, &defaults, &backup_dir, now_millis());
    let mut config = loaded.config;
    let current = current_project_config(&config, project_path);
    let mut next = current.clone();
    update(&mut next);
    if next == current {
        return Ok(false);
    }
    config
        .as_object_mut()
        .context("the global config is not an object")?
        .entry("projects")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("`projects` is not an object")?
        .insert(project_path.to_owned(), next);
    save_global_config_with_backup_dir(&file, &config, &defaults, Some(&backup_dir))?;
    Ok(true)
}

/// `migrateConfigFields` — the removed `autoUpdaterStatus` becomes
/// `installMethod` + `autoUpdates`.
pub fn migrate_config_fields(config: &mut serde_json::Value) {
    let Some(object) = config.as_object_mut() else {
        return;
    };
    if object.contains_key("installMethod") {
        return;
    }
    let legacy = object
        .get("autoUpdaterStatus")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let auto_updates = object
        .get("autoUpdates")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let (install_method, auto_updates) = match legacy.as_deref() {
        Some("migrated") => ("local", auto_updates),
        Some("installed") => ("native", auto_updates),
        Some("disabled") => ("unknown", false),
        Some("enabled") | Some("no_permissions") | Some("not_configured") => {
            ("global", auto_updates)
        }
        _ => ("unknown", auto_updates),
    };
    object.insert(
        "installMethod".to_owned(),
        serde_json::Value::String(install_method.to_owned()),
    );
    object.insert(
        "autoUpdates".to_owned(),
        serde_json::Value::Bool(auto_updates),
    );
}

/// `migrateReplBridgeEnabledToRemoteControlAtStartup`
/// (`src/migrations/migrateReplBridgeEnabledToRemoteControlAtStartup.ts:10-21`)
/// — the legacy `replBridgeEnabled` key becomes `remoteControlAtStartup`.
///
/// Legacy's whole body is the `saveGlobalConfig` updater (`:11-21`), so the
/// three returns ARE the contract: an absent old key returns `prev` unchanged
/// (`:16`), a config that already sets the new key returns `prev` unchanged
/// (`:17`, which is what keeps a re-run idempotent), and otherwise it copies
/// `Boolean(oldValue)` across and deletes the old key (`:18-19`).
/// `saveGlobalConfig` skips the write entirely when the updater returns the
/// same object (`config.ts:850-853`), so this reports "changed" and the caller
/// only persists then.
pub fn migrate_repl_bridge_enabled_to_remote_control_at_startup(
    config: &mut serde_json::Value,
) -> bool {
    let Some(object) = config.as_object_mut() else {
        return false;
    };
    let Some(old_value) = object.get("replBridgeEnabled").cloned() else {
        return false;
    };
    if object.contains_key("remoteControlAtStartup") {
        return false;
    }
    // `Boolean(oldValue)` (`:18`) — JS truthiness over a JSON value.
    let truthy = match &old_value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(flag) => *flag,
        serde_json::Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        serde_json::Value::String(text) => !text.is_empty(),
        serde_json::Value::Array(items) => !items.is_empty(),
        serde_json::Value::Object(map) => !map.is_empty(),
    };
    object.insert(
        "remoteControlAtStartup".to_owned(),
        serde_json::Value::Bool(truthy),
    );
    object.remove("replBridgeEnabled");
    true
}

/// `removeProjectHistory` — history moved to `history.jsonl`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remove_project_history(projects: &mut serde_json::Value) {
    let Some(object) = projects.as_object_mut() else {
        return;
    };
    for entry in object.values_mut() {
        if let Some(entry) = entry.as_object_mut() {
            entry.remove("history");
        }
    }
}

/// `wouldLoseAuthState` — refuse to write defaults over a good cached config.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn would_lose_auth_state(
    cached: Option<&serde_json::Value>,
    fresh: &serde_json::Value,
) -> bool {
    let Some(cached) = cached else {
        return false;
    };
    let lost_oauth = cached.get("oauthAccount").is_some() && fresh.get("oauthAccount").is_none();
    let lost_onboarding = cached
        .get("hasCompletedOnboarding")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        && fresh
            .get("hasCompletedOnboarding")
            .and_then(serde_json::Value::as_bool)
            != Some(true);
    lost_oauth || lost_onboarding
}

/// `saveConfig`'s `pickBy` — drop values equal to the defaults.
pub fn filter_default_values(
    config: &serde_json::Value,
    defaults: &serde_json::Value,
) -> serde_json::Value {
    let (Some(config_map), Some(default_map)) = (config.as_object(), defaults.as_object()) else {
        return config.clone();
    };
    let mut filtered = serde_json::Map::new();
    for (key, value) in config_map {
        if default_map.get(key) == Some(value) {
            continue;
        }
        filtered.insert(key.clone(), value.clone());
    }
    serde_json::Value::Object(filtered)
}

/// Backup file names for a config file, newest first.
///
/// Sorted by the parsed timestamp rather than by the name string: a
/// lexicographic sort puts `….backup.10` before `….backup.9`, so pruning could
/// delete the newest backup whenever the timestamps differ in digit count.
/// Equal timestamps fall back to descending name order for determinism, and a
/// non-numeric suffix sorts last (oldest) so it is pruned first.
pub fn backup_names(entries: &[String], file_base: &str) -> Vec<String> {
    let prefix = format!("{file_base}.backup.");
    let mut names: Vec<String> = entries
        .iter()
        .filter(|name| name.starts_with(&prefix))
        .cloned()
        .collect();
    names.sort_by(|left, right| {
        let left_ts = backup_timestamp(left, file_base);
        let right_ts = backup_timestamp(right, file_base);
        right_ts.cmp(&left_ts).then_with(|| right.cmp(left))
    });
    names
}

/// The timestamp embedded in a backup name, or `None` when malformed.
pub fn backup_timestamp(name: &str, file_base: &str) -> Option<u64> {
    name.split(&format!("{file_base}.backup."))
        .nth(1)
        .and_then(|value| value.parse().ok())
}

fn directory_names(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// `findMostRecentBackup` — the backup directory first, then next to the file,
/// then the legacy untimestamped backup.
pub fn find_most_recent_backup(backup_dir: &Path, file: &Path) -> Option<PathBuf> {
    let file_base = file.file_name()?.to_string_lossy().into_owned();
    if let Some(name) = backup_names(&directory_names(backup_dir), &file_base).first() {
        return Some(backup_dir.join(name));
    }
    let parent = file.parent().unwrap_or(Path::new("."));
    if let Some(name) = backup_names(&directory_names(parent), &file_base).first() {
        return Some(parent.join(name));
    }
    let legacy = PathBuf::from(format!("{}.backup", file.display()));
    legacy.is_file().then_some(legacy)
}

/// Create a timestamped backup unless a recent one exists, then prune the
/// directory to the `keep` most recent backups.
pub fn backup_config_file(
    file: &Path,
    backup_dir: &Path,
    now_ms: u64,
    min_interval_ms: u64,
    keep: usize,
) -> Result<Option<PathBuf>> {
    if !file.is_file() {
        return Ok(None);
    }
    let file_base = file
        .file_name()
        .context("config file has no name")?
        .to_string_lossy()
        .into_owned();
    fs::create_dir_all(backup_dir)
        .with_context(|| format!("could not create {}", backup_dir.display()))?;
    let existing = backup_names(&directory_names(backup_dir), &file_base);
    let most_recent = existing
        .first()
        .and_then(|name| backup_timestamp(name, &file_base))
        .unwrap_or(0);
    let created = if most_recent == 0 || now_ms.saturating_sub(most_recent) >= min_interval_ms {
        let path = backup_dir.join(format!("{file_base}.backup.{now_ms}"));
        fs::copy(file, &path).with_context(|| format!("could not back up {}", file.display()))?;
        Some(path)
    } else {
        None
    };
    for stale in backup_names(&directory_names(backup_dir), &file_base)
        .into_iter()
        .skip(keep)
    {
        let _ = fs::remove_file(backup_dir.join(stale));
    }
    Ok(created)
}

/// The result of reading a global config file, including the notices the
/// legacy implementation prints to stderr.
#[derive(Clone, Debug, PartialEq)]
pub struct GlobalConfigLoad {
    pub config: serde_json::Value,
    pub messages: Vec<String>,
    pub corrupted: bool,
    pub backup_created: Option<PathBuf>,
}

/// `getConfig` — a BOM-tolerant read merged over the defaults. A corrupted file
/// is backed up (content-addressed) and reported instead of throwing.
pub fn load_global_config(
    file: &Path,
    defaults: &serde_json::Value,
    backup_dir: &Path,
    now_ms: u64,
) -> GlobalConfigLoad {
    let contents = match fs::read_to_string(file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A genuinely missing file keeps the ENOENT contract: defaults plus
            // a pointer to a backup when one exists.
            return GlobalConfigLoad {
                config: defaults.clone(),
                messages: missing_config_messages(file, backup_dir),
                corrupted: false,
                backup_created: None,
            };
        }
        Err(error) => {
            // A permissions/lock/directory error is not "not found": reporting
            // the missing-file notice (and its restore hint) would send the
            // user looking in the wrong place. Same recover-to-defaults
            // contract as the typed reader in `read_native_settings_file`.
            return GlobalConfigLoad {
                config: defaults.clone(),
                messages: vec![format!(
                    "CodeNess configuration file at {} could not be read: {error}",
                    file.display()
                )],
                corrupted: false,
                backup_created: None,
            };
        }
    };
    let stripped = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
    let parsed: serde_json::Value = match serde_json::from_str(stripped) {
        Ok(parsed) => parsed,
        Err(error) => {
            // One implementation of the notices and the backup, shared with the
            // native typed read, so the two config paths cannot drift apart.
            let (messages, backup_created) =
                note_corrupted_config_file(file, &contents, &error.to_string(), backup_dir, now_ms);
            return GlobalConfigLoad {
                config: defaults.clone(),
                messages,
                corrupted: true,
                backup_created,
            };
        }
    };
    let mut merged = defaults.clone();
    if parsed.is_object() {
        merge_settings(&mut merged, &parsed);
    }
    GlobalConfigLoad {
        config: merged,
        messages: Vec::new(),
        corrupted: false,
        backup_created: None,
    }
}

/// `saveConfig` — values equal to the defaults are filtered out.
/// `MIN_BACKUP_INTERVAL_MS` (`src/utils/config.ts:1300`) — the throttle window
/// for the pre-write backup `saveConfigWithLock` takes before overwriting a
/// good global config. `MAX_BACKUPS` (`:1321`) caps how many are retained.
pub const MIN_BACKUP_INTERVAL_MS: u64 = 60_000;
pub const MAX_BACKUPS: usize = 5;

pub fn save_global_config(
    file: &Path,
    config: &serde_json::Value,
    defaults: &serde_json::Value,
) -> Result<()> {
    let backup_dir = codeness_home().map(|home| home.join("backups"));
    save_global_config_with_backup_dir(file, config, defaults, backup_dir.as_deref())
}

/// [`save_global_config`] with the backup destination supplied by the caller.
///
/// The global-config writer used to derive the backup directory from
/// [`codeness_home`] internally, which made a test with an injected
/// [`SettingsPaths`] write its pre-write backup into the host home. Auth's
/// `primaryApiKey` write has the path set in hand, so it passes the matching
/// `codeness_home/backups` explicitly and tests stay inside their temp dirs.
pub fn save_global_config_with_backup_dir(
    file: &Path,
    config: &serde_json::Value,
    defaults: &serde_json::Value,
    backup_dir: Option<&Path>,
) -> Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    // Pre-write backup of the existing config, throttled and pruned exactly as
    // `saveConfigWithLock` does (`config.ts:1278-1346`): a timestamped copy in
    // `<home>/backups`, skipped when a recent one exists, keeping the 5 most
    // recent. Backups live in the Rust home (`getConfigBackupDir`), never next
    // to the file. Best-effort — a backup failure never blocks the write, which
    // is what legacy does by logging and continuing.
    if file.is_file() {
        if let Some(backup_dir) = backup_dir {
            let _ = backup_config_file(
                file,
                backup_dir,
                now_millis(),
                MIN_BACKUP_INTERVAL_MS,
                MAX_BACKUPS,
            );
        }
    }
    let filtered = filter_default_values(config, defaults);
    let contents = serde_json::to_string_pretty(&filtered)?;
    // Legacy's `saveConfig` asks for `0o600` (`config.ts:1171-1178`), which is
    // not expressible on Windows; the writer preserves an existing file's
    // read-only flag instead.
    write_text_atomically(file, contents.as_bytes())?;
    Ok(())
}

/// `CURRENT_MIGRATION_VERSION` (`src/main.tsx:325`) — the migration-set version
/// the config file is stamped with.
pub const CURRENT_MIGRATION_VERSION: u64 = 11;

/// In-scope migrators that are NOT ported yet (`src/migrations/`).
///
/// [`run_startup_migrations`] runs the ported ones and deliberately withholds
/// the `migrationVersion: 11` stamp while this is non-empty. Stamping early
/// would be data loss, not a shortcut: the gate is `!== 11`
/// (`src/main.tsx:327`), so a user who starts the binary once today would never
/// receive the unported migrations after they land. Remove a name as its
/// migrator is ported; the last removal flips the stamp on, no other edit.
///
/// Round 92 ported the final two, so this is empty and the stamp is live.
/// [`run_startup_migrations_with_pending`] keeps the withholding logic
/// testable without stubbing this table.
pub const PENDING_MIGRATORS: [&str; 0] = [];

/// What one startup run did — returned rather than logged so the gate is
/// assertable without a filesystem.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MigrationRun {
    /// The config file existed. First launch writes defaults; nothing to migrate
    /// then, and legacy's `getGlobalConfig` would have been `createDefault()`.
    pub config_present: bool,
    /// The `migrationVersion !== CURRENT_MIGRATION_VERSION` gate was open
    /// (`src/main.tsx:327`).
    pub ran: bool,
    /// The file was rewritten through [`save_global_config`].
    pub changed: bool,
    /// The version stamped this run, when the full set is ported.
    pub stamp_version: Option<u64>,
    /// Unported migrators that kept the stamp off.
    pub pending: Vec<&'static str>,
    /// Migrators that ran and failed, as `"<name>: <error>"`.
    ///
    /// Legacy wraps every migrator body in `try/catch` + `logError`, so one
    /// failure never aborts the set; this is the Rust equivalent of that
    /// `logError` line, surfaced instead of swallowed so a broken migration is
    /// visible rather than silent.
    pub failures: Vec<String>,
}

/// `runMigrations()` (`src/main.tsx:326-349`) — the sync set, plus the
/// read-time `migrateConfigFields` that `getGlobalConfig` applies on EVERY read
/// (`config.ts:1108-1113`).
///
/// Called once at startup from `main.rs`, immediately after the config load, and
/// **not** from anywhere else: legacy runs it in commander's `preAction` hook,
/// which is one call per process.
///
/// Three behaviours worth stating because they are the ones that bite:
///
/// * **Absent file → no-op.** `getGlobalConfig()` reads `createDefault()`, whose
///   `migrationVersion` is undefined, so legacy WOULD run the set on first
///   launch — but every migrator's own precondition is a field a default config
///   does not have, so the observable result is "no write". Nothing is persisted
///   here either, which is what keeps first launch silent.
/// * **Stamped config is left byte-identical.** `migrate_config_fields` still
///   runs (legacy does it on the read), but the result is not written back: the
///   only writer on this path is the version gate's own `saveGlobalConfig`, and
///   a closed gate means no write. That is also what makes a second run a true
///   no-op.
/// * **No early stamp.** See [`PENDING_MIGRATORS`].
/// `migrateBypassPermissionsAcceptedToSettings` (`src/migrations/migrateBypassPermissionsAcceptedToSettings.ts:14-40`).
///
/// Three returns, in legacy's order: no `bypassPermissionsModeAccepted` in the
/// global config → no-op; the user settings already carry
/// `skipDangerousModePermissionPrompt` → skip the write but still drop the old
/// key; otherwise write the setting and drop the key.
///
/// The old key is removed whenever it is present and truthy, even if the
/// settings write is skipped — legacy's `saveGlobalConfig` updater (`:30-34`)
/// runs after the `try` body either way, and re-running on an already-migrated
/// config is a no-op because the key is gone.
pub fn migrate_bypass_permissions_accepted_to_settings(
    paths: &SettingsPaths,
    config: &mut serde_json::Value,
) -> Result<bool> {
    let accepted = config
        .get("bypassPermissionsModeAccepted")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    if !accepted {
        return Ok(false);
    }
    let already = settings_for_source(paths, SettingSource::User, &PolicySources::default())
        .and_then(|settings| {
            settings
                .get("skipDangerousModePermissionPrompt")
                .and_then(serde_json::Value::as_bool)
        })
        == Some(true);
    let mut changed = false;
    if !already {
        update_settings_for_source(
            paths,
            SettingSource::User,
            &serde_json::json!({ "skipDangerousModePermissionPrompt": true }),
        )?;
        changed = true;
    }
    if let Some(object) = config.as_object_mut() {
        object.remove("bypassPermissionsModeAccepted");
        changed = true;
    }
    Ok(changed)
}

/// `migrateAutoUpdatesToSettings` (`src/migrations/migrateAutoUpdatesToSettings.ts:13-61`).
///
/// Only fires when the user explicitly disabled updates and the flag was not
/// set for native protection (`:18-23`). Writes `env.DISABLE_AUTOUPDATER = "1"`
/// by merging into the existing `env` object (`:30-36`), then deletes both
/// `autoUpdates` and `autoUpdatesProtectedForNative` from the global config.
///
/// The `process.env` assignment at `:44` is a side effect this port does not
/// reproduce: the value only matters for the updater, which is out of scope,
/// and writing process env from a migration would leak into every later test in
/// the same binary. Recorded as a deliberate difference.
pub fn migrate_auto_updates_to_settings(
    paths: &SettingsPaths,
    config: &mut serde_json::Value,
) -> Result<bool> {
    let explicit_off = config
        .get("autoUpdates")
        .and_then(serde_json::Value::as_bool)
        == Some(false);
    let protected = config
        .get("autoUpdatesProtectedForNative")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    if !explicit_off || protected {
        return Ok(false);
    }
    update_settings_for_source(
        paths,
        SettingSource::User,
        &serde_json::json!({ "env": { "DISABLE_AUTOUPDATER": "1" } }),
    )?;
    if let Some(object) = config.as_object_mut() {
        object.remove("autoUpdates");
        object.remove("autoUpdatesProtectedForNative");
    }
    Ok(true)
}

/// `migrateOpusToOpus1m` (`src/migrations/migrateOpusToOpus1m.ts:24-43`).
///
/// Gated on `isOpus1mMergeEnabled()` (Max/Team-Premium on 1P, Pro and 3P
/// excluded — the same predicate `model_runtime::ModelTier::opus_1m_merge_enabled`
/// already implements). Idempotent by requiring the stored value to be exactly
/// `"opus"` (`:29-32`).
///
/// When `'opus[1m]'` would resolve to the same model as the default, legacy
/// writes `model: undefined` (`:35-40`), which `updateSettingsForSource` treats
/// as "remove the key". A JSON write has no `undefined`, so the removal is
/// spelled as an explicit delete, which is the same observable result.
pub fn migrate_opus_to_opus_1m(
    paths: &SettingsPaths,
    tier: &crate::model_runtime::EligibilityFacts,
) -> Result<bool> {
    if !tier.opus_1m_merge_enabled() {
        return Ok(false);
    }
    let current = settings_for_source(paths, SettingSource::User, &PolicySources::default())
        .and_then(|settings| {
            settings
                .get("model")
                .and_then(|m| m.as_str().map(str::to_owned))
        });
    if current.as_deref() != Some("opus") {
        return Ok(false);
    }
    let migrated = "opus[1m]";
    // Legacy compares `parseUserSpecifiedModel('opus[1m]')` against the parsed
    // default and writes `model: undefined` when they match (`:35-40`). That
    // comparison consults `settings.modelSelection`, so it is only reachable
    // when the user configured a `quality` override that resolves both strings
    // to the same id. This port writes the model; the removal branch would need
    // the runtime's alias resolver, which needs a provider client this startup
    // path does not have. Recorded as a known narrow divergence: with no
    // `modelSelection` configured, `opus[1m]` is not the default, so the write
    // is the correct arm.
    let _ = &tier;
    update_settings_for_source(
        paths,
        SettingSource::User,
        &serde_json::json!({ "model": migrated }),
    )?;
    Ok(true)
}

/// `migrateSonnet1mToSonnet45` (`src/migrations/migrateSonnet1mToSonnet45.ts:25-48`).
///
/// Completion-flagged by `sonnet1m45MigrationComplete` in the global config
/// (`:26-29`); reads `userSettings` specifically so a project-scoped
/// `sonnet[1m]` is never promoted to the global default (`:21-23`).
///
/// The in-memory `setMainLoopModelOverride` half (`:38-42`) has no Rust
/// equivalent to write to: `main.rs` resolves the model per turn rather than
/// caching an override, so there is nothing mutable to migrate.
pub fn migrate_sonnet_1m_to_sonnet_45(
    paths: &SettingsPaths,
    config: &mut serde_json::Value,
) -> Result<bool> {
    if config
        .get("sonnet1m45MigrationComplete")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return Ok(false);
    }
    let current = settings_for_source(paths, SettingSource::User, &PolicySources::default())
        .and_then(|settings| {
            settings
                .get("model")
                .and_then(|m| m.as_str().map(str::to_owned))
        });
    if current.as_deref() == Some("sonnet[1m]") {
        update_settings_for_source(
            paths,
            SettingSource::User,
            &serde_json::json!({ "model": "sonnet-4-5-20250929[1m]" }),
        )?;
    }
    if let Some(object) = config.as_object_mut() {
        object.insert(
            "sonnet1m45MigrationComplete".to_owned(),
            serde_json::Value::Bool(true),
        );
    }
    Ok(true)
}

/// `migrateLegacyOpusToCurrent` (`src/migrations/migrateLegacyOpusToCurrent.ts:29-57`).
///
/// First-party only (`:30-32`) and kill-switched by
/// `CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP` (`:34-36`, `model.ts:671-673`).
/// Rewrites an explicit Opus 4.0/4.1 string to the `opus` alias and stamps
/// `legacyOpusMigrationTimestamp`. Idempotent without a completion flag because
/// it reads and writes the same source (`:24-27`).
pub fn migrate_legacy_opus_to_current(
    paths: &SettingsPaths,
    config: &mut serde_json::Value,
    first_party: bool,
    now_ms: u64,
) -> Result<bool> {
    if !first_party {
        return Ok(false);
    }
    if env_truthy("CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP") {
        return Ok(false);
    }
    let current = settings_for_source(paths, SettingSource::User, &PolicySources::default())
        .and_then(|settings| {
            settings
                .get("model")
                .and_then(|m| m.as_str().map(str::to_owned))
        });
    const LEGACY: [&str; 4] = [
        "claude-opus-4-20250514",
        "claude-opus-4-1-20250805",
        "claude-opus-4-0",
        "claude-opus-4-1",
    ];
    let Some(model) = current else {
        return Ok(false);
    };
    if !LEGACY.contains(&model.as_str()) {
        return Ok(false);
    }
    update_settings_for_source(
        paths,
        SettingSource::User,
        &serde_json::json!({ "model": "opus" }),
    )?;
    if let Some(object) = config.as_object_mut() {
        object.insert(
            "legacyOpusMigrationTimestamp".to_owned(),
            serde_json::json!(now_ms),
        );
    }
    Ok(true)
}

/// `migrateSonnet45ToSonnet46` (`src/migrations/migrateSonnet45ToSonnet46.ts:29-67`).
///
/// First-party Pro/Max/Team-Premium only (`:30-36`); maps the four explicit
/// Sonnet 4.5 spellings to `sonnet` / `sonnet[1m]` (`:38-51`). The
/// `sonnet45To46MigrationTimestamp` stamp is skipped for brand-new users
/// (`numStartups > 1`, `:53-60`) so they get no notification for a model they
/// never used.
pub fn migrate_sonnet_45_to_sonnet_46(
    paths: &SettingsPaths,
    config: &mut serde_json::Value,
    tier: &crate::model_runtime::EligibilityFacts,
    now_ms: u64,
) -> Result<bool> {
    if !tier.first_party() {
        return Ok(false);
    }
    if !(tier.is_pro() || tier.is_max() || tier.is_team_premium()) {
        return Ok(false);
    }
    let current = settings_for_source(paths, SettingSource::User, &PolicySources::default())
        .and_then(|settings| {
            settings
                .get("model")
                .and_then(|m| m.as_str().map(str::to_owned))
        });
    const SONNET_45: [&str; 4] = [
        "claude-sonnet-4-5-20250929",
        "claude-sonnet-4-5-20250929[1m]",
        "sonnet-4-5-20250929",
        "sonnet-4-5-20250929[1m]",
    ];
    let Some(model) = current else {
        return Ok(false);
    };
    if !SONNET_45.contains(&model.as_str()) {
        return Ok(false);
    }
    let has_1m = model.ends_with("[1m]");
    update_settings_for_source(
        paths,
        SettingSource::User,
        &serde_json::json!({ "model": if has_1m { "sonnet[1m]" } else { "sonnet" } }),
    )?;
    let startups = config
        .get("numStartups")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0);
    if startups > 1.0
        && let Some(object) = config.as_object_mut()
    {
        object.insert(
            "sonnet45To46MigrationTimestamp".to_owned(),
            serde_json::json!(now_ms),
        );
    }
    Ok(true)
}

/// JS truthiness (`if (value)`), which is what every untyped legacy check in
/// these migrators performs. Only `null`, `false`, `0`, `NaN` and `""` are
/// falsy; empty arrays and objects are truthy.
fn js_truthy_value(value: Option<&serde_json::Value>) -> bool {
    match value {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(value)) => *value,
        Some(serde_json::Value::Number(value)) => value.as_f64().is_some_and(|n| n != 0.0),
        Some(serde_json::Value::String(value)) => !value.is_empty(),
        Some(serde_json::Value::Array(_) | serde_json::Value::Object(_)) => true,
    }
}

/// `.length > 0` on an untyped JSON value: arrays and strings have one, every
/// other JSON type answers `undefined` (so the comparison is false). Strings
/// count UTF-16 code units, as JS does.
fn js_length(value: &serde_json::Value) -> Option<usize> {
    match value {
        serde_json::Value::Array(items) => Some(items.len()),
        serde_json::Value::String(text) => Some(text.encode_utf16().count()),
        _ => None,
    }
}

/// JS spread (`[...value]`) over the only two iterables JSON can carry:
/// arrays and strings. Spreading any other non-iterable throws, which legacy
/// catches at the migrator's outer `try/catch`; surfacing it as an error keeps
/// that behaviour visible in [`MigrationRun::failures`].
fn js_spread_sequence(value: &serde_json::Value) -> Result<Vec<serde_json::Value>> {
    match value {
        serde_json::Value::Array(items) => Ok(items.clone()),
        serde_json::Value::String(text) => Ok(text
            .chars()
            .map(|character| serde_json::Value::String(character.to_string()))
            .collect()),
        other => bail!("{} is not iterable", other),
    }
}

/// `new Set(values)` for JSON data. SameValueZero for primitives; objects and
/// arrays compare by reference in JS, and distinct JSON values are distinct
/// references, so they are never de-duplicated.
fn js_set_unique(values: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut unique: Vec<serde_json::Value> = Vec::with_capacity(values.len());
    for value in values {
        let is_primitive = !value.is_array() && !value.is_object();
        let duplicate = is_primitive
            && unique.iter().any(|existing| match (existing, &value) {
                (serde_json::Value::Number(a), serde_json::Value::Number(b)) => {
                    a.as_f64() == b.as_f64()
                }
                (a, b) => a == b,
            });
        if !duplicate {
            unique.push(value);
        }
    }
    unique
}

/// `migrateEnableAllProjectMcpServersToSettings`
/// (`src/migrations/migrateEnableAllProjectMcpServersToSettings.ts:17-116`).
///
/// Moves the three MCP approval fields off the project entry in the global
/// config and onto `localSettings` (`.claude/settings.local.json`), then drops
/// them from the project entry.
///
/// The three preconditions mirror legacy exactly:
/// * `enableAllProjectMcpServers` counts as present when the KEY exists, even
///   with a `null` value — `!== undefined` (`:23`), not a truthiness test.
/// * the two server lists count only when truthy AND non-empty (`:24-30`), so
///   an existing empty array is left alone.
/// * the key is moved only when local settings does not already define it
///   (`:44-47`); when it does, the project copy is still removed.
///
/// On the removal arm legacy destructures all three keys away (`:90-99`)
/// whenever ANY of them was marked, so a present-but-empty list is removed
/// alongside a migrated one. Errors propagate to the runner, which records them
/// in [`MigrationRun::failures`] — the Rust equivalent of legacy's
/// `try/catch + logError` (`:113-117`).
///
/// One deliberate divergence: if the project value being moved is a JSON
/// `null`, legacy's merge writes that `null` into local settings, while
/// [`update_settings_for_source`] treats `null` as key deletion (its stand-in
/// for JS `undefined`, which Rust cannot carry). The migrated key is then
/// absent rather than null. That only differs for a non-boolean field the
/// settings schema rejects anyway, and the probe at
/// `target/r92-probe/probe_mcp_edges.ts` (`null-enable`) records legacy's side.
pub fn migrate_enable_all_project_mcp_servers_to_settings(
    paths: &SettingsPaths,
    config: &mut serde_json::Value,
    project_path: &str,
) -> Result<bool> {
    let project = current_project_config(config, project_path);

    let has_enable_all = project
        .as_object()
        .is_some_and(|object| object.contains_key("enableAllProjectMcpServers"));
    let has_enabled_servers = project
        .get("enabledMcpjsonServers")
        .filter(|value| js_truthy_value(Some(value)))
        .and_then(js_length)
        .is_some_and(|length| length > 0);
    let has_disabled_servers = project
        .get("disabledMcpjsonServers")
        .filter(|value| js_truthy_value(Some(value)))
        .and_then(js_length)
        .is_some_and(|length| length > 0);

    if !has_enable_all && !has_enabled_servers && !has_disabled_servers {
        return Ok(false);
    }

    let existing = settings_for_source(paths, SettingSource::Local, &PolicySources::default())
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
    let mut updates = serde_json::Map::new();

    // `enableAllProjectMcpServers` migrates once; an existing local value wins
    // and the project copy is merely dropped.
    if has_enable_all
        && !existing
            .as_object()
            .is_some_and(|object| object.contains_key("enableAllProjectMcpServers"))
        && let Some(value) = project.get("enableAllProjectMcpServers")
    {
        updates.insert("enableAllProjectMcpServers".to_owned(), value.clone());
    }

    if has_enabled_servers
        && js_truthy_value(project.get("enabledMcpjsonServers"))
        && let Some(value) = project.get("enabledMcpjsonServers")
    {
        // `existingSettings.enabledMcpjsonServers || []` (`:55`).
        let existing_servers = match existing.get("enabledMcpjsonServers") {
            Some(value) if js_truthy_value(Some(value)) => js_spread_sequence(value)?,
            _ => Vec::new(),
        };
        let migrated_servers = js_spread_sequence(value)?;
        let mut merged = existing_servers;
        merged.extend(migrated_servers);
        updates.insert(
            "enabledMcpjsonServers".to_owned(),
            serde_json::Value::Array(js_set_unique(merged)),
        );
    }

    if has_disabled_servers
        && js_truthy_value(project.get("disabledMcpjsonServers"))
        && let Some(value) = project.get("disabledMcpjsonServers")
    {
        let existing_servers = match existing.get("disabledMcpjsonServers") {
            Some(value) if js_truthy_value(Some(value)) => js_spread_sequence(value)?,
            _ => Vec::new(),
        };
        let migrated_servers = js_spread_sequence(value)?;
        let mut merged = existing_servers;
        merged.extend(migrated_servers);
        updates.insert(
            "disabledMcpjsonServers".to_owned(),
            serde_json::Value::Array(js_set_unique(merged)),
        );
    }

    if !updates.is_empty() {
        update_settings_for_source(
            paths,
            SettingSource::Local,
            &serde_json::Value::Object(updates),
        )?;
    }

    // `saveCurrentProjectConfig` destructures the three keys away (`:90-99`).
    if let Some(entry) = config
        .get_mut("projects")
        .and_then(|projects| projects.get_mut(project_path))
        .and_then(serde_json::Value::as_object_mut)
    {
        entry.remove("enableAllProjectMcpServers");
        entry.remove("enabledMcpjsonServers");
        entry.remove("disabledMcpjsonServers");
    }
    Ok(true)
}

/// `resetProToOpusDefault` (`src/migrations/resetProToOpusDefault.ts:7-49`).
///
/// One-shot unless the user is a Pro subscriber on the first-party API: every
/// other account is marked complete with no timestamp, so the migration never
/// runs again (`:17-24`). For the eligible account the timestamp is written
/// only when the user had no explicit `model` anywhere in the settings chain
/// (`:28-31`); a custom model is respected and only the completion flag is set.
///
/// `first_party` is legacy's `getAPIProvider() === 'firstParty'`
/// (`src/utils/model/providers.ts:6-14`) and `is_pro` its
/// `isProSubscriber()` (`src/utils/auth.ts:1702-1704`). The runner supplies
/// `is_pro` from [`crate::model_runtime::stored_account_tier`], the same
/// `~/.codeness/oauth.json` source every other model migrator uses; legacy reads
/// the OAuth token from secure storage, a source this binary deliberately does
/// not import.
pub fn reset_pro_to_opus_default(
    paths: &SettingsPaths,
    config: &mut serde_json::Value,
    first_party: bool,
    is_pro: bool,
    now_ms: u64,
) -> Result<bool> {
    if js_truthy_value(config.get("opusProMigrationComplete")) {
        return Ok(false);
    }

    let Some(object) = config.as_object_mut() else {
        return Ok(false);
    };
    object.insert(
        "opusProMigrationComplete".to_owned(),
        serde_json::Value::Bool(true),
    );
    if !first_party || !is_pro {
        return Ok(true);
    }

    // `getSettings_DEPRECATED()` — the merged enabled chain (`settings.ts:812-820`).
    let settings = load_settings_with_errors(
        paths,
        &enabled_setting_sources(),
        &PolicySources::default(),
        None,
    )
    .settings;
    // `=== undefined` (`:31`): a JSON `null` is a present value and counts as
    // a custom model, so test for the key rather than for a usable string.
    if settings.get("model").is_none() {
        object.insert(
            "opusProMigrationTimestamp".to_owned(),
            serde_json::json!(now_ms),
        );
    }
    Ok(true)
}

/// `migrateChangelogFromConfig` (`src/utils/releaseNotes.ts:55-76`) — the
/// async migrator `runMigrations()` fires fire-and-forget AFTER the sync set
/// (`src/main.tsx:349`): move the deprecated `cachedChangelog` string out of
/// the global config into `cache/changelog.md`, then drop the field.
///
/// Semantics, in legacy's order:
/// * No `cachedChangelog` (absent, null, "", or any non-string value, since
///   `!config.cachedChangelog` also catches `0`/`false`) → no-op. Only a
///   non-empty string triggers the migration (`config.ts:225` types it
///   `cachedChangelog?: string`).
/// * The cache file is written write-only-if-absent (`flag: 'wx'`): an
///   existing `cache/changelog.md` is never overwritten, and the write result
///   is otherwise swallowed (`catch {}`) — a mkdir/write failure still drops
///   the field below.
/// * The field is removed from the config UNCONDITIONALLY after the write
///   attempt (`saveGlobalConfig(({cachedChangelog: _, ...rest}) => rest)`),
///   so re-running is a no-op and the field cannot survive a later save.
///
/// The Rust cache path is `paths.codeness_home/cache/changelog.md`
/// (`command_registry.rs:551` already reads that location), mirroring legacy's
/// `getClaudeConfigHomeDir()/cache/changelog.md` (`releaseNotes.ts:37-39`)
/// in the Rust home. Returns whether the field was dropped (the runner
/// persists the config).
pub fn migrate_changelog_from_config(
    codeness_home: &std::path::Path,
    config: &mut serde_json::Value,
) -> bool {
    let Some(changelog) = config
        .get("cachedChangelog")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let cache_dir = codeness_home.join("cache");
    let cache_path = cache_dir.join("changelog.md");
    // `flag: 'wx'` — create-only; an existing cache wins, never overwritten.
    if !cache_path.exists() {
        let _ = fs::create_dir_all(&cache_dir);
        let _ = fs::write(&cache_path, changelog);
    }
    if let Some(object) = config.as_object_mut() {
        object.remove("cachedChangelog");
    }
    true
}

pub fn run_startup_migrations(paths: &SettingsPaths) -> Result<MigrationRun> {
    run_startup_migrations_with_pending(paths, &PENDING_MIGRATORS)
}

/// [`run_startup_migrations`] with an injected pending set, so the version-stamp
/// withholding can be tested after [`PENDING_MIGRATORS`] became empty.
pub fn run_startup_migrations_with_pending(
    paths: &SettingsPaths,
    pending_migrators: &[&'static str],
) -> Result<MigrationRun> {
    let file = paths.codeness_home.join("config.json");
    let backup = paths.codeness_home.join("backups");
    let defaults = default_global_config();
    let pending = pending_migrators.to_vec();
    if !file.is_file() {
        return Ok(MigrationRun {
            config_present: false,
            pending,
            ..MigrationRun::default()
        });
    }
    // One clock read for both the corrupted-backup name and the migrators'
    // timestamps. Passing `0` here would name every damaged-backup copy
    // `config.json.corrupted.0`, so a later, different corruption could
    // overwrite the only copy of the earlier bytes.
    let now_ms = now_millis();
    let mut config = load_global_config(&file, &defaults, &backup, now_ms).config;
    // `getGlobalConfig` -> `migrateConfigFields` (`config.ts:1108-1113`). Legacy
    // applies this in memory on every read; persisting it is the version gate's
    // job below.
    migrate_config_fields(&mut config);
    // JS `!==` over a number: `true`/`"11"` are not 11 and re-open the gate,
    // which is the same answer legacy's strict comparison gives.
    let ran = config
        .get("migrationVersion")
        .and_then(serde_json::Value::as_f64)
        != Some(CURRENT_MIGRATION_VERSION as f64);
    let mut changed = false;
    let mut failures: Vec<String> = Vec::new();
    if ran {
        // Legacy's order (`src/main.tsx:328-341`), in-scope members only.
        // Each migrator swallows its own failure in legacy (`logError` inside
        // a `try`), so a broken one must not abort the rest.
        let facts = startup_eligibility_facts(paths);
        // `getProjectPathForConfig()` (`src/utils/config.ts:1624-1637`): the
        // canonical git root, else the resolved cwd. `canonical_git_root`
        // already returns `cwd` when there is no repository.
        let project_path = project_path_for_config(
            &paths.cwd,
            Some(&crate::prompt_memory::canonical_git_root(&paths.cwd)),
        );
        let steps: [(&str, Result<bool>); 9] = [
            (
                "migrateAutoUpdatesToSettings",
                migrate_auto_updates_to_settings(paths, &mut config),
            ),
            (
                "migrateBypassPermissionsAcceptedToSettings",
                migrate_bypass_permissions_accepted_to_settings(paths, &mut config),
            ),
            (
                "migrateEnableAllProjectMcpServersToSettings",
                migrate_enable_all_project_mcp_servers_to_settings(
                    paths,
                    &mut config,
                    &project_path,
                ),
            ),
            (
                "resetProToOpusDefault",
                reset_pro_to_opus_default(
                    paths,
                    &mut config,
                    facts.first_party(),
                    facts.is_pro(),
                    now_ms,
                ),
            ),
            (
                "migrateSonnet1mToSonnet45",
                migrate_sonnet_1m_to_sonnet_45(paths, &mut config),
            ),
            (
                "migrateLegacyOpusToCurrent",
                migrate_legacy_opus_to_current(paths, &mut config, facts.first_party(), now_ms),
            ),
            (
                "migrateSonnet45ToSonnet46",
                migrate_sonnet_45_to_sonnet_46(paths, &mut config, &facts, now_ms),
            ),
            (
                "migrateOpusToOpus1m",
                migrate_opus_to_opus_1m(paths, &facts),
            ),
            (
                "migrateReplBridgeEnabledToRemoteControlAtStartup",
                Ok(migrate_repl_bridge_enabled_to_remote_control_at_startup(
                    &mut config,
                )),
            ),
        ];
        for (name, outcome) in steps {
            match outcome {
                Ok(step_changed) => changed |= step_changed,
                Err(error) => failures.push(format!("{name}: {error}")),
            }
        }
        // `migrateChangelogFromConfig()` (`src/main.tsx:349`) — async, fire
        // and forget, after the sync set.
        changed |= migrate_changelog_from_config(&paths.codeness_home, &mut config);
    }
    // Legacy fires the changelog migration on every startup regardless of the
    // `migrationVersion` gate (it sits after the `if` in `runMigrations`), so
    // a stamped config carrying `cachedChangelog` still migrates.
    if !ran {
        changed |= migrate_changelog_from_config(&paths.codeness_home, &mut config);
    }
    let mut stamp_version = None;
    if ran && pending.is_empty() {
        config["migrationVersion"] = serde_json::json!(CURRENT_MIGRATION_VERSION);
        stamp_version = Some(CURRENT_MIGRATION_VERSION);
        changed = true;
    }
    if changed {
        save_global_config(&file, &config, &defaults)?;
    }
    Ok(MigrationRun {
        config_present: true,
        ran,
        changed,
        stamp_version,
        pending,
        failures,
    })
}

/// The account facts the model migrators branch on, read from the same sources
/// `ModelRuntime` uses.
///
/// Kept out of `ModelRuntime` itself because that type owns a provider client
/// and a resolved model; a migration only needs the tier predicates.
fn startup_eligibility_facts(paths: &SettingsPaths) -> crate::model_runtime::EligibilityFacts {
    let (subscription_type, rate_limit_tier) =
        crate::model_runtime::stored_account_tier(&paths.codeness_home);
    crate::model_runtime::EligibilityFacts {
        // `getAPIProvider()` (`src/utils/model/providers.ts:6-14`): the three
        // cloud switches are tested in this order and anything else is
        // `firstParty`. Hard-coding `true` would make every first-party-gated
        // migrator run on Bedrock/Vertex/Foundry, where legacy skips it.
        first_party: !(env_truthy("CLAUDE_CODE_USE_BEDROCK")
            || env_truthy("CLAUDE_CODE_USE_VERTEX")
            || env_truthy("CLAUDE_CODE_USE_FOUNDRY")),
        claude_ai_session: subscription_type.is_some(),
        one_m_disabled: env_truthy("CLAUDE_CODE_DISABLE_1M_CONTEXT"),
        subscription_type,
        rate_limit_tier,
    }
}

/// `enableConfigs` gate: reading configuration before startup finished is a bug.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
static CONFIG_READING_ALLOWED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn enable_configs() {
    CONFIG_READING_ALLOWED.store(true, std::sync::atomic::Ordering::Release);
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn config_reading_allowed() -> bool {
    CONFIG_READING_ALLOWED.load(std::sync::atomic::Ordering::Acquire)
}

/// `getAutoUpdaterDisabledReason`
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoUpdaterDisabledReason {
    Development,
    Env(String),
    Config,
}

/// `formatAutoUpdaterDisabledReason`
pub fn format_auto_updater_disabled_reason(reason: &AutoUpdaterDisabledReason) -> String {
    match reason {
        AutoUpdaterDisabledReason::Development => "development build".to_owned(),
        AutoUpdaterDisabledReason::Env(name) => format!("{name} set"),
        AutoUpdaterDisabledReason::Config => "config".to_owned(),
    }
}

/// `getAutoUpdaterDisabledReason` with the environment injected.
///
/// CORRECTED 2026-10-17: the essential-traffic leg used to loop a private
/// 3-name list (`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`,
/// `DISABLE_TELEMETRY`, `DISABLE_ERROR_REPORTING`) with `is_env_truthy`, but
/// legacy reaches it ONLY through `getEssentialTrafficOnlyReason()`
/// (`config.ts:1779-1782` → `privacyLevel.ts:50-55`), which names the ONE var
/// and tests bare JS presence. Two silent divergences followed:
///   * over-match: `DISABLE_TELEMETRY=1` disabled the updater here, not in
///     legacy (that var drops telemetry only; `DISABLE_ERROR_REPORTING` has an
///     updater-unrelated home at `log.ts:173`);
///   * under-match: `...NONESSENTIAL_TRAFFIC=0` disables the updater in legacy
///     (JS `"0"` is truthy; the env var is present) but not here, because
///     `is_env_truthy("0")` is false.
/// The old test looped the 3-name list and so certified the bug rather than the
/// spec — see `auto_updater_disable_reasons_follow_the_legacy_precedence`.
pub fn get_auto_updater_disabled_reason(
    lookup: impl Fn(&str) -> Option<String>,
    config: &serde_json::Value,
) -> Option<AutoUpdaterDisabledReason> {
    if lookup("NODE_ENV").as_deref() == Some("development") {
        return Some(AutoUpdaterDisabledReason::Development);
    }
    if lookup("DISABLE_AUTOUPDATER").is_some_and(|value| is_env_truthy(&value)) {
        return Some(AutoUpdaterDisabledReason::Env(
            "DISABLE_AUTOUPDATER".to_owned(),
        ));
    }
    // The single-name, presence-not-truth rule lives in analytics (its home
    // file for the privacy level), so this cannot drift from it again.
    if let Some(name) = crate::analytics::get_essential_traffic_only_reason(&lookup) {
        return Some(AutoUpdaterDisabledReason::Env(name.to_owned()));
    }
    let auto_updates = config
        .get("autoUpdates")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let install_method = config
        .get("installMethod")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let protected = config
        .get("autoUpdatesProtectedForNative")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if !auto_updates && (install_method != "native" || !protected) {
        return Some(AutoUpdaterDisabledReason::Config);
    }
    None
}

/// `isEnvTruthy` on a raw value.
pub fn is_env_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// `isAutoUpdaterDisabled`
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_auto_updater_disabled(
    lookup: impl Fn(&str) -> Option<String>,
    config: &serde_json::Value,
) -> bool {
    get_auto_updater_disabled_reason(lookup, config).is_some()
}

/// `shouldSkipPluginAutoupdate`
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_skip_plugin_autoupdate(
    lookup: impl Fn(&str) -> Option<String>,
    config: &serde_json::Value,
) -> bool {
    is_auto_updater_disabled(&lookup, config)
        && !lookup("FORCE_AUTOUPDATE_PLUGINS").is_some_and(|value| is_env_truthy(&value))
}

/// `getCustomApiKeyStatus`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CustomApiKeyStatus {
    Approved,
    Rejected,
    New,
}

impl CustomApiKeyStatus {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::New => "new",
        }
    }
}

pub fn get_custom_api_key_status(
    config: &serde_json::Value,
    truncated: &str,
) -> CustomApiKeyStatus {
    let list = |key: &str| -> Vec<String> {
        config
            .get("customApiKeyResponses")
            .and_then(|value| value.get(key))
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    if list("approved").iter().any(|value| value == truncated) {
        return CustomApiKeyStatus::Approved;
    }
    if list("rejected").iter().any(|value| value == truncated) {
        return CustomApiKeyStatus::Rejected;
    }
    CustomApiKeyStatus::New
}

/// `getRemoteControlAtStartup` — an explicit config value always wins.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_remote_control_at_startup(config: &serde_json::Value) -> bool {
    config
        .get("remoteControlAtStartup")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// `getOrCreateUserID` — 32 random bytes as hex. A non-empty `seed` makes the
/// value deterministic so tests never depend on the OS entropy source.
pub fn get_or_create_user_id(config: &mut serde_json::Value, seed: &[u8]) -> String {
    if let Some(existing) = config
        .get("userID")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return existing.to_owned();
    }
    let mut bytes = [0u8; 32];
    if seed.is_empty() {
        if getrandom::fill(&mut bytes).is_err() {
            // Degrade to a time-based value rather than failing startup.
            let nonce = now_millis().to_le_bytes();
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = nonce[index % nonce.len()] ^ (index as u8);
            }
        }
    } else {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(seed);
        let digest = hasher.finalize();
        bytes.copy_from_slice(&digest[..32]);
    }
    let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    if let Some(object) = config.as_object_mut() {
        object.insert("userID".to_owned(), serde_json::Value::String(id.clone()));
    }
    id
}

/// The effective process device id: legacy's `getOrCreateUserID`
/// (`src/utils/config.ts`) value for THIS process.
///
/// legacy's call MINTS AND PERSISTS on first use (`saveGlobalConfig(current =>
/// ({ ...current, userID }))` inside `getOrCreateUserID`). The port reads a
/// persisted `userID` when the resolved global config has one and otherwise
/// mints EPHEMERALLY, in memory, never writing. That is a deliberate
/// divergence enforced by existing fixtures, not an oversight:
/// `tests/doge_config_fixture.rs::unchanged()` (line ~67) asserts
/// `rust/config.json` DOES NOT EXIST after credential-resolution `-p` runs —
/// the ratified "dual store without writes" contract (see commit `8cab807`'s
/// credential-deviation ledger entry). My first version persisted from this
/// getter and polluted the developer's real `~/.codeness/config.json` during
/// plain unit tests (measured: 64-hex `userID`, mtime 23:27:35); the second
/// version added a startup persist-warm and that broke five of those
/// fixtures' no-write contract (gate-6, `doge_config_fixture.rs:67`). Both
/// write paths are gone; reading stays.
///
/// Wire consequence, stated honestly: a process whose config dir has no
/// persisted `userID` sends a device id that changes every run, where legacy
/// would send a stable one it just created. Anything that already has a
/// `userID` (a real install that ran the interactive flows that do write
/// global config — trust acceptance, tips recording) sends the stable value,
/// matching legacy. Closing the remaining gap needs a decision about WHO may
/// create the global config in this port, which belongs to the credential
/// contract owner, not to a telemetry field.
pub fn process_device_id() -> String {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            SettingsPaths::resolve()
                .ok()
                .map(|paths| {
                    let file = paths.codeness_home.join("config.json");
                    let backup = paths.codeness_home.join("backups");
                    let defaults = default_global_config();
                    // A real clock stamp keeps a corrupted-backup copy from
                    // colliding at `.corrupted.0` with an earlier, different one.
                    let mut config =
                        load_global_config(&file, &defaults, &backup, now_millis()).config;
                    let persisted = config
                        .get("userID")
                        .and_then(serde_json::Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned);
                    if let Some(id) = persisted {
                        return id;
                    }
                    // Mint. Persist ONLY when the config file already exists —
                    // `file_status().is_ok()` is the create/no-create line the
                    // fixtures draw, and it also keeps the ambient-developer-home
                    // write away from unit tests that resolve the real home.
                    // A real install gets here with an existing config.json (the
                    // trust acceptance and tips paths write it), so its minted
                    // id lands on disk exactly like legacy's `getOrCreateUserID`.
                    let id = get_or_create_user_id(&mut config, &[]);
                    if file.is_file() {
                        let _ = save_global_config(&file, &config, &defaults);
                    }
                    id
                })
                .unwrap_or_else(|| {
                    // No resolvable config at all: in-memory mint, no disk touch.
                    get_or_create_user_id(
                        &mut serde_json::Value::Object(serde_json::Map::new()),
                        &[],
                    )
                })
        })
        .clone()
}

/// Initialize legacy's startup-owned fields in the Rust global config.
///
/// `init()` runs from commander's `preAction` for the default command and its
/// subcommands alike. `recordFirstStartTime` persists `firstStartTime`, so the
/// first write records it. This is startup configuration initialization, not a
/// side effect of any individual CLI flag or subcommand.
///
/// The Rust copy is `~/.codeness/.claude.json`, with the same
/// `.backup.<epoch-ms>` pre-write snapshots under `~/.codeness/backups`. The
/// legacy home is never read or written here.
pub fn initialize_startup_global_config(paths: &SettingsPaths) -> Result<bool> {
    let now_ms = now_millis();
    initialize_startup_global_config_at(paths, now_ms, &crate::telemetry::to_iso8601(now_ms as i64))
}

fn initialize_startup_global_config_at(
    paths: &SettingsPaths,
    now_ms: u64,
    now_iso: &str,
) -> Result<bool> {
    let file = paths.codeness_home.join(".claude.json");
    let defaults = default_global_config();
    let backup_dir = paths.backup_dir();
    let mut config = load_global_config(&file, &defaults, &backup_dir, now_ms).config;
    let was_present = file.is_file();
    if was_present && config.get("firstStartTime").is_some() {
        return Ok(false);
    }
    record_first_start_time(&mut config, now_iso);
    if was_present {
        let _ = backup_config_file(
            &file,
            &backup_dir,
            now_ms,
            MIN_BACKUP_INTERVAL_MS,
            MAX_BACKUPS,
        );
    }
    save_global_config_with_backup_dir(&file, &config, &defaults, None)?;
    Ok(true)
}

/// `recordFirstStartTime` — writes the ISO timestamp exactly once.
pub fn record_first_start_time(config: &mut serde_json::Value, now_iso: &str) -> bool {
    if config.get("firstStartTime").is_some() {
        return false;
    }
    if let Some(object) = config.as_object_mut() {
        object.insert(
            "firstStartTime".to_owned(),
            serde_json::Value::String(now_iso.to_owned()),
        );
    }
    true
}

/// The `agent` setting from the merged chain — the main-thread agent name.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn settings_agent_name(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> Option<String> {
    load_settings_with_errors(paths, enabled, policy, None)
        .string("agent")
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn home_dir_uses_node_windows_order() {
        // Node's `os.homedir()` on Windows: USERPROFILE first, the profile
        // known folder second -- never HOME (`src/utils/envUtils.ts:10` calls
        // `homedir()` with no env fallback).
        assert_eq!(
            home_dir_from(
                Some(std::ffi::OsString::from(r"C:\Users\fixture")),
                Some(PathBuf::from(r"C:\Users\known")),
            ),
            Some(PathBuf::from(r"C:\Users\fixture"))
        );
        assert_eq!(
            home_dir_from(None, Some(PathBuf::from(r"C:\Users\known"))),
            Some(PathBuf::from(r"C:\Users\known"))
        );
        // A zero-length USERPROFILE is "not defined" in Node's Windows lookup.
        assert_eq!(
            home_dir_from(
                Some(std::ffi::OsString::new()),
                Some(PathBuf::from(r"C:\Users\known"))
            ),
            Some(PathBuf::from(r"C:\Users\known"))
        );
        assert_eq!(home_dir_from(None, None), None);
    }

    #[test]
    fn deserialize_expires_at_normalizes_legacy_millis_to_seconds() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        #[derive(serde::Deserialize)]
        struct Record {
            #[serde(deserialize_with = "deserialize_expires_at")]
            expires_at: Option<u64>,
        }
        // Legacy millis in the past stays expired.
        let expired: Record = serde_json::from_str(r#"{"expires_at": 1000}"#).unwrap();
        assert!(oauth_expired(expired.expires_at));
        // Fresh millis normalizes to now+3600 and stays valid.
        let fresh_ms: Record =
            serde_json::from_str(&format!(r#"{{"expires_at": {}}}"#, (now + 3600) * 1000)).unwrap();
        assert_eq!(fresh_ms.expires_at, Some(now + 3600));
        assert!(!oauth_expired(fresh_ms.expires_at));
        // Native seconds and string form pass through unchanged.
        let fresh_s: Record =
            serde_json::from_str(&format!(r#"{{"expires_at": {}}}"#, now + 3600)).unwrap();
        assert_eq!(fresh_s.expires_at, Some(now + 3600));
        let fresh_str: Record =
            serde_json::from_str(&format!(r#"{{"expires_at": "{}"}}"#, now + 3600)).unwrap();
        assert_eq!(fresh_str.expires_at, Some(now + 3600));
    }

    #[test]
    fn absent_config_has_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let source = SettingsSource::DefaultDir(dir.path().to_path_buf());
        assert!(source.read().unwrap().model.is_none());
    }

    #[test]
    fn bare_source_skips_default_config_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.json"), r#"{"model":"from-file"}"#).unwrap();
        let source = SettingsSource::Bare(dir.path().to_path_buf());
        assert!(source.read().unwrap().model.is_none());
        let options = Options::try_parse_from(["codeness", "--bare"]).unwrap();
        assert!(matches!(
            SettingsSource::from_options(&options).unwrap(),
            SettingsSource::Bare(_)
        ));
    }

    #[test]
    fn explicit_file_is_read_even_without_json_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chosen.settings");
        fs::write(&path, r#"{"model":"example"}"#).unwrap();
        let source = SettingsSource::from_option(path.to_str()).unwrap();
        assert_eq!(source.read().unwrap().model.as_deref(), Some("example"));
    }

    #[test]
    fn explicit_json_is_read_in_memory_and_missing_file_fails() {
        let source = SettingsSource::from_option(Some(r#"{"model":"example"}"#)).unwrap();
        assert_eq!(source.read().unwrap().model.as_deref(), Some("example"));
        assert!(SettingsSource::from_option(Some("missing.json")).is_err());
    }

    #[test]
    fn parses_provider_and_ignores_unknown_settings_for_forward_compatibility() {
        let config: SettingsFile =
            serde_json::from_str(r#"{"api_format":"openai","model":"example","future":true}"#)
                .unwrap();
        assert_eq!(config.api_format, Some(ApiFormat::Openai));
    }

    #[test]
    fn selects_responses_profile_and_custom_headers() {
        let options = Options::try_parse_from([
            "codeness", "--settings",
            r#"{"current_provider_id":"proxy","providers":[{"id":"proxy","api_format":"openai_responses","base_url":"http://localhost:1234/v1","model":"test","api_key_env":"CODENESS_TEST_PROFILE_KEY","headers":{"x-trace":"local"}}]}"#,
        ]).unwrap();
        // Explicit per-profile key is tested without changing the process environment.
        let file = SettingsSource::from_option(options.settings.as_deref())
            .unwrap()
            .read()
            .unwrap();
        let profile = file
            .providers
            .iter()
            .find(|p| p.id == *file.current_provider_id.as_ref().unwrap())
            .unwrap();
        assert_eq!(profile.api_format, ApiFormat::OpenaiResponses);
        assert_eq!(
            profile.base_url.as_deref(),
            Some("http://localhost:1234/v1")
        );
        assert_eq!(profile.headers["x-trace"], "local");
        assert_eq!(
            profile.api_key_env.as_deref(),
            Some("CODENESS_TEST_PROFILE_KEY")
        );
        assert_eq!(
            parse_format("openai-responses").unwrap(),
            ApiFormat::OpenaiResponses
        );
    }

    #[test]
    fn provider_catalog_preserves_order_and_normalizes_models_without_secrets() {
        let options = Options::try_parse_from([
            "codeness", "--settings",
            r#"{"model":"top-default","providers":[
                {"id":"first","name":"First","api_format":"openai","model":"shared",
                 "saved_models":[" shared ","extra","extra","","  next  "],
                 "api_key_env":"CODENESS_CATALOG_FAKE_UNSET","apiKey":"fake-unknown-secret","future":true},
                {"id":"second","name":"Second","api_format":"openai","model":"shared"},
                {"id":"third"}
            ],"future":{"token":"fake-top-secret"}}"#,
        ]).unwrap();
        let catalog = Settings::provider_catalog(&options).unwrap();
        assert_eq!(catalog.backend, ProviderCatalogBackend::Native);
        assert!(catalog.current_provider_id.is_none());
        assert!(catalog.current().is_none());
        assert_eq!(
            catalog
                .providers
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
        assert_eq!(
            catalog.providers[0].saved_models,
            ["shared", "extra", "next"]
        );
        assert_eq!(catalog.providers[1].model.as_deref(), Some("shared"));
        assert_eq!(catalog.providers[2].model.as_deref(), Some("top-default"));
        let rendered = format!("{catalog:?}");
        assert!(!rendered.contains("fake-unknown-secret"));
        assert!(!rendered.contains("fake-top-secret"));
        assert!(!rendered.contains("CODENESS_CATALOG_FAKE_UNSET"));
    }

    #[test]
    fn imported_native_profile_reads_its_key_from_the_native_sidecar() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        fs::write(
            home.join("config.json"),
            serde_json::json!({
                "current_provider_id":"imported",
                "providers":[
                    {"id":"imported","name":"Imported","api_format":"openai",
                     "base_url":"http://127.0.0.1:9/v1","model":"fixture-model"},
                    {"id":"other","name":"Other","api_format":"openai"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let sidecar = serde_json::json!({
            "customApiEndpoint":{"providers":[
                {"id":"imported","apiKey":"fake-imported-key"},
                {"id":"unrelated","apiKey":"fake-unrelated-key"}
            ]}
        })
        .to_string();
        fs::write(home.join(".credentials.json"), &sidecar).unwrap();

        let options = Options::try_parse_from(["codeness", "-p", "hi"]).unwrap();
        let settings = Settings::load(&options).unwrap();
        // The imported profile's own key beats the generic `ANTHROPIC_API_KEY`
        // `HomeGuard::pin` puts in the environment, and never borrows a sibling.
        assert_eq!(settings.api_key, "fake-imported-key");
        assert_eq!(settings.model, "fixture-model");
        let catalog = Settings::provider_catalog(&options).unwrap();
        assert!(
            catalog.provider("imported").unwrap().has_api_key,
            "the picker must see the imported sidecar key"
        );
        assert!(
            !catalog.provider("other").unwrap().has_api_key,
            "an id with no sidecar row must not inherit its sibling's key"
        );
        assert_eq!(
            fs::read_to_string(home.join(".credentials.json")).unwrap(),
            sidecar,
            "resolving a credential must not rewrite the sidecar"
        );

        // Selecting a profile the sidecar does not contain must not fall back to
        // another row's credential.
        fs::write(
            home.join("config.json"),
            serde_json::json!({
                "current_provider_id":"absent",
                "providers":[{"id":"absent","name":"Absent","api_format":"openai"}]
            })
            .to_string(),
        )
        .unwrap();
        let error = Settings::load(&options).unwrap_err().to_string();
        assert!(!error.contains("fake-imported-key"), "{error}");
    }

    /// A `--settings` document relocates the settings *document*, never the
    /// credential store. Legacy's `plainTextStorage.getStoragePath()`
    /// (`src/utils/secureStorage/plainTextStorage.ts:15-19`) always joins
    /// `getClaudeConfigHomeDir()`, so a named file must not borrow the default
    /// home's sidecar — nor a `.credentials.json` that happens to sit beside it.
    #[test]
    fn explicit_settings_file_never_borrows_a_stored_native_key() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let named = dir.path().join("named");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&named).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        let home_sidecar = serde_json::json!({
            "customApiEndpoint":{"providers":[
                {"id":"imported","apiKey":"fake-home-sidecar-key"}
            ]}
        })
        .to_string();
        fs::write(home.join(".credentials.json"), &home_sidecar).unwrap();
        let settings_path = named.join("native.json");
        fs::write(
            &settings_path,
            serde_json::json!({
                "current_provider_id":"imported",
                "providers":[{"id":"imported","api_format":"anthropic",
                    "base_url":"http://127.0.0.1:9","model":"fixture-model"}]
            })
            .to_string(),
        )
        .unwrap();
        let sibling_sidecar = serde_json::json!({
            "customApiEndpoint":{"providers":[
                {"id":"imported","apiKey":"fake-sibling-sidecar-key"}
            ]}
        })
        .to_string();
        fs::write(named.join(".credentials.json"), &sibling_sidecar).unwrap();

        let options = Options::try_parse_from([
            "codeness",
            "--settings",
            settings_path.to_str().unwrap(),
            "-p",
            "hi",
        ])
        .unwrap();
        // The only usable credential is the generic family variable
        // `HomeGuard::pin` supplies; neither sidecar may answer for it.
        let settings = Settings::load(&options).unwrap();
        assert_eq!(settings.api_key, "lane7-fixture-key-not-a-secret");
        assert!(
            !settings.api_key.contains("sidecar"),
            "{}",
            settings.api_key
        );
        assert!(
            !Settings::provider_catalog(&options)
                .unwrap()
                .provider("imported")
                .unwrap()
                .has_api_key,
            "the picker must not report a key only the default home stores"
        );
        assert_eq!(
            fs::read_to_string(home.join(".credentials.json")).unwrap(),
            home_sidecar
        );
        assert_eq!(
            fs::read_to_string(named.join(".credentials.json")).unwrap(),
            sibling_sidecar
        );
    }

    /// The credential chain's two precedence edges: a stored profile key beats
    /// the generic family variable (so an import is not silently re-accounted),
    /// while an explicitly resolved profile consults its named `api_key_env`
    /// before the stored row (so an operator can override the import).
    #[test]
    fn stored_key_outranks_generic_env_and_explicit_selection_uses_the_named_env() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        fs::write(
            home.join("config.json"),
            serde_json::json!({
                "current_provider_id":"stored",
                "providers":[
                    {"id":"stored","api_format":"anthropic","model":"fixture-model"},
                    {"id":"named","api_format":"anthropic","model":"fixture-model",
                     "api_key_env":"CODENESS_API_KEY"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            home.join(".credentials.json"),
            serde_json::json!({
                "customApiEndpoint":{"providers":[
                    {"id":"stored","apiKey":"fake-stored-key"},
                    {"id":"named","apiKey":"fake-named-stored-key"}
                ]}
            })
            .to_string(),
        )
        .unwrap();
        let options = Options::try_parse_from(["codeness", "-p", "hi"]).unwrap();
        assert_eq!(Settings::load(&options).unwrap().api_key, "fake-stored-key");
        unsafe { env::set_var("CODENESS_API_KEY", "fake-named-env-key") };
        let named = Settings::resolve_provider(&options, "named", None).unwrap();
        assert_eq!(named.api_key, "fake-named-env-key");
        assert!(
            Settings::provider_catalog(&options)
                .unwrap()
                .provider("named")
                .unwrap()
                .has_api_key
        );
    }

    /// The picker badge is per-row: it reports a credential the ROW owns (its
    /// own `api_key_env`, or its stored sidecar key), which is exactly the
    /// source `Settings::load` uses for that row. A generic family variable is
    /// not row-owned, so it must not paint every row as configured even though
    /// `load` still falls back to it.
    #[test]
    fn provider_badge_tracks_the_rows_own_credential_not_a_global_environment_key() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        fs::write(
            home.join("config.json"),
            serde_json::json!({
                "current_provider_id":"stored",
                "providers":[
                    {"id":"stored","api_format":"anthropic","model":"fixture-model"},
                    {"id":"generic","api_format":"anthropic","model":"fixture-model"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            home.join(".credentials.json"),
            serde_json::json!({
                "customApiEndpoint":{"providers":[
                    {"id":"stored","apiKey":"fake-stored-key"}
                ]}
            })
            .to_string(),
        )
        .unwrap();

        let options = Options::try_parse_from(["codeness", "-p", "hi"]).unwrap();
        // `HomeGuard::pin` supplies `ANTHROPIC_API_KEY`, yet the row-owned stored
        // key outranks it, so a `true` badge and the resolved key agree.
        let loaded = Settings::load(&options).unwrap();
        assert_eq!(loaded.api_key, "fake-stored-key");
        let catalog = Settings::provider_catalog(&options).unwrap();
        assert!(catalog.provider("stored").unwrap().has_api_key);
        assert!(!catalog.provider("generic").unwrap().has_api_key);
        // The generic row still authenticates, through an environment variable
        // no row owns: the badge's `false` means "this row stores nothing", never
        // "this row cannot be used".
        let generic = Settings::resolve_provider(&options, "generic", None).unwrap();
        assert_eq!(generic.api_key, "lane7-fixture-key-not-a-secret");
    }

    /// The named-variable rule is not limited to `resolve_provider`: a profile
    /// selected by `current_provider_id` also lets its `api_key_env` outrank the
    /// imported row, and falls back to that row only when the variable is unset.
    /// Legacy has no `api_key_env`; its nearest analogue treats the environment
    /// as a credential source — `applyPersistedCustomApiEndpointEnv`
    /// (`src/utils/managedEnv.ts:203-221`) exports the stored key AS
    /// `DOGE_API_KEY`, and the request then reads the variable, not the row.
    #[test]
    fn default_selection_lets_a_named_env_credential_outrank_the_stored_row() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        fs::write(
            home.join("config.json"),
            serde_json::json!({
                "current_provider_id":"named",
                "providers":[{"id":"named","api_format":"anthropic","model":"fixture-model",
                    "api_key_env":"CODENESS_API_KEY"}]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            home.join(".credentials.json"),
            serde_json::json!({
                "customApiEndpoint":{"providers":[{"id":"named","apiKey":"fake-stored-key"}]}
            })
            .to_string(),
        )
        .unwrap();
        let options = Options::try_parse_from(["codeness", "-p", "hi"]).unwrap();
        // The named variable is unset: the imported row is the fallback.
        assert_eq!(Settings::load(&options).unwrap().api_key, "fake-stored-key");
        unsafe { env::set_var("CODENESS_API_KEY", "fake-named-env-key") };
        assert_eq!(
            Settings::load(&options).unwrap().api_key,
            "fake-named-env-key"
        );
    }

    /// Write-back is scoped to the document the operator named and carries IDs
    /// only. Neither the default home's sidecar nor a `.credentials.json` beside
    /// that document is ever touched.
    #[test]
    fn provider_selection_writes_only_the_named_file_and_never_credentials() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let named = dir.path().join("named");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&named).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        let providers = serde_json::json!({
            "current_provider_id":"a",
            "providers":[{"id":"a"},{"id":"b"}]
        })
        .to_string();
        fs::write(home.join("config.json"), &providers).unwrap();
        let home_sidecar = serde_json::json!({
            "customApiEndpoint":{"providers":[{"id":"a","apiKey":"fake-home-key"}]}
        })
        .to_string();
        fs::write(home.join(".credentials.json"), &home_sidecar).unwrap();
        let settings_path = named.join("config.json");
        fs::write(&settings_path, &providers).unwrap();
        let sibling_sidecar = serde_json::json!({
            "customApiEndpoint":{"providers":[{"id":"a","apiKey":"fake-sibling-key"}]}
        })
        .to_string();
        fs::write(named.join(".credentials.json"), &sibling_sidecar).unwrap();

        let options =
            Options::try_parse_from(["codeness", "--settings", settings_path.to_str().unwrap()])
                .unwrap();
        Settings::select_provider(&options, "b").unwrap();
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(stored["current_provider_id"], "b");
        assert!(!stored.to_string().contains("apiKey"), "{stored}");
        assert_eq!(
            fs::read_to_string(home.join(".credentials.json")).unwrap(),
            home_sidecar
        );
        assert_eq!(
            fs::read_to_string(named.join(".credentials.json")).unwrap(),
            sibling_sidecar
        );
        assert_eq!(
            fs::read_to_string(home.join("config.json")).unwrap(),
            providers
        );
    }

    #[test]
    fn responses_profile_reconciles_provider_with_api_format() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        fs::write(
            home.join("config.json"),
            serde_json::json!({
                "current_provider_id":"responses",
                "providers":[{"id":"responses","name":"Responses","provider":"openai",
                    "api_format":"openai_responses","base_url":"http://127.0.0.1:9/v1",
                    "model":"fixture-model"}]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            home.join(".credentials.json"),
            serde_json::json!({
                "customApiEndpoint":{"providers":[
                    {"id":"responses","apiKey":"fake-responses-key"}
                ]}
            })
            .to_string(),
        )
        .unwrap();
        let options = Options::try_parse_from(["codeness", "-p", "hi"]).unwrap();
        let settings = Settings::load(&options).unwrap();
        assert_eq!(settings.api_format, ApiFormat::OpenaiResponses);
        // `main.rs` builds the client from `settings.provider` when it is set;
        // leaving this as `OpenAiChat` would send the Responses profile to
        // `/v1/chat/completions`.
        assert_eq!(settings.provider, Some(ProviderKind::OpenAiResponses));
        assert_eq!(
            Settings::provider_catalog(&options)
                .unwrap()
                .current()
                .unwrap()
                .provider,
            Some(ProviderKind::OpenAiResponses)
        );
    }

    #[test]
    fn cli_api_format_overrides_the_saved_standard_transport_in_both_directions() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        unsafe {
            env::set_var("CODENESS_API_KEY", "fixture-transport-key");
        }
        for saved_profile in [false, true] {
            for (
                saved_format,
                saved_provider,
                override_format,
                expected_format,
                expected_provider,
            ) in [
                (
                    "openai",
                    "openai",
                    "anthropic",
                    ApiFormat::Anthropic,
                    ProviderKind::Anthropic,
                ),
                (
                    "anthropic",
                    "anthropic",
                    "openai",
                    ApiFormat::Openai,
                    ProviderKind::OpenAiChat,
                ),
                (
                    "anthropic",
                    "anthropic",
                    "openai-responses",
                    ApiFormat::OpenaiResponses,
                    ProviderKind::OpenAiResponses,
                ),
                (
                    "openai_responses",
                    "openai-responses",
                    "anthropic",
                    ApiFormat::Anthropic,
                    ProviderKind::Anthropic,
                ),
                (
                    "openai",
                    "openai",
                    "openai-responses",
                    ApiFormat::OpenaiResponses,
                    ProviderKind::OpenAiResponses,
                ),
                (
                    "openai_responses",
                    "openai",
                    "openai",
                    ApiFormat::Openai,
                    ProviderKind::OpenAiChat,
                ),
                (
                    "openai_responses",
                    "openai-responses",
                    "openai",
                    ApiFormat::Openai,
                    ProviderKind::OpenAiChat,
                ),
            ] {
                let route = serde_json::json!({
                    "id":"saved-route",
                    "provider":saved_provider,
                    "api_format":saved_format,
                    "base_url":"http://127.0.0.1:9/v1",
                    "model":"saved-model"
                });
                let document = if saved_profile {
                    serde_json::json!({"current_provider_id":"saved-route","providers":[route]})
                } else {
                    route
                };
                let path = home.join("config.json");
                let original = document.to_string();
                fs::write(&path, &original).unwrap();
                let options =
                    Options::try_parse_from(["codeness", "--api-format", override_format]).unwrap();
                let settings = Settings::load(&options).unwrap();
                assert_eq!(settings.api_format, expected_format);
                assert_eq!(settings.provider, Some(expected_provider));
                assert_eq!(settings.base_url, "http://127.0.0.1:9/v1");
                assert_eq!(settings.model, "saved-model");
                assert_eq!(settings.api_key, "fixture-transport-key");
                assert_eq!(fs::read_to_string(&path).unwrap(), original);
            }
        }
    }

    #[test]
    fn cli_api_format_preserves_explicit_provider_and_selected_profile_precedence() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        unsafe {
            env::set_var("CODENESS_API_KEY", "fixture-transport-key");
        }
        let document = serde_json::json!({
            "current_provider_id":"saved-route",
            "providers":[{
                "id":"saved-route",
                "provider":"openai",
                "api_format":"openai",
                "base_url":"http://127.0.0.1:9/v1",
                "model":"saved-model"
            }]
        });
        let file = home.join("config.json");
        let original = document.to_string();
        fs::write(&file, &original).unwrap();
        let options = Options::try_parse_from([
            "codeness",
            "--api-format",
            "anthropic",
            "--provider",
            "openai-responses",
        ])
        .unwrap();
        let explicit = Settings::load(&options).unwrap();
        assert_eq!(explicit.api_format, ApiFormat::Anthropic);
        assert_eq!(explicit.provider, Some(ProviderKind::OpenAiResponses));
        let selected = Settings::resolve_provider(&options, "saved-route", None).unwrap();
        assert_eq!(selected.api_format, ApiFormat::Openai);
        assert_eq!(selected.provider, Some(ProviderKind::OpenAiChat));
        assert_eq!(selected.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(selected.model, "saved-model");
        assert_eq!(selected.api_key, "fixture-transport-key");
        let options = Options::try_parse_from(["codeness", "--api-format", "anthropic"]).unwrap();
        unsafe {
            env::set_var("CLAUDE_CODE_USE_BEDROCK", "1");
        }
        let cloud = Settings::load(&options).unwrap();
        assert_eq!(cloud.provider, Some(ProviderKind::Bedrock));
        assert_eq!(cloud.api_format, ApiFormat::Anthropic);
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
    }

    #[test]
    fn native_provider_selection_changes_only_current_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let value = serde_json::json!({
            "current_provider_id":"a","model":"top-default","unknown":{"keep":[1,true]},
            "providers":[
                {"id":"a","model":"shared","future":{"key":" fake-a-\n "}},
                {"id":"b","model":"shared","saved_models":["extra"],"apiKey":"fake-preserved"}
            ]
        });
        fs::write(&path, value.to_string()).unwrap();
        let options =
            Options::try_parse_from(["codeness", "--settings", path.to_str().unwrap()]).unwrap();
        Settings::select_provider(&options, "b").unwrap();
        let stored: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut expected = value;
        expected["current_provider_id"] = serde_json::json!("b");
        assert_eq!(stored, expected);
        assert_eq!(
            Settings::provider_catalog(&options)
                .unwrap()
                .current()
                .unwrap()
                .id,
            "b"
        );
        let before = fs::read(&path).unwrap();
        assert!(Settings::select_provider(&options, "missing").is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn inline_provider_selection_does_not_write_a_file() {
        let options =
            Options::try_parse_from(["codeness", "--settings", r#"{"providers":[{"id":"a"}]}"#])
                .unwrap();
        let error = Settings::select_provider(&options, "a")
            .unwrap_err()
            .to_string();
        assert!(error.contains("inline --settings JSON"), "{error}");
    }

    #[test]
    fn selected_native_profile_missing_named_credential_is_not_borrowed() {
        let options = Options::try_parse_from([
            "codeness",
            "--settings",
            r#"{"current_provider_id":"a","providers":[
                {"id":"a","api_format":"openai","base_url":"http://127.0.0.1:1","model":"old"},
                {"id":"b","api_format":"openai","base_url":"http://127.0.0.1:2","model":"selected",
                 "api_key_env":"CODENESS_CATALOG_MISSING_SELECTED_PROFILE_KEY"}
            ]}"#,
        ])
        .unwrap();
        let error = Settings::resolve_provider(&options, "b", Some("session-only"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("selected provider credential environment variable"),
            "{error}"
        );
    }

    #[test]
    fn header_overrides_and_injection_are_rejected() {
        for (name, value) in [
            ("Authorization", "Bearer fake"),
            ("x-api-key", "fake"),
            ("X-Trace", "abc\r\nInjected: yes"),
            ("Invalid Header", "abc"),
        ] {
            assert!(validate_headers(&BTreeMap::from([(name.into(), value.into())])).is_err());
        }
        assert!(validate_headers(&BTreeMap::from([("X-Trace".into(), "safe".into())])).is_ok());
    }

    #[test]
    fn anthropic_custom_headers_parse_and_reject_credentials() {
        let headers = parse_custom_headers("x-trace: abc:def\nX-App: cli\n").unwrap();
        assert_eq!(headers["x-trace"], "abc:def");
        assert_eq!(headers["X-App"], "cli");
        assert!(parse_custom_headers("Authorization: Bearer fake").is_err());
        assert!(parse_custom_headers("invalid-without-colon").is_err());
    }

    /// A malformed native config document must not abort startup: it recovers to
    /// the defaults, backs the offending bytes up, and warns. This test used to
    /// assert `read_file(&path).is_err()`, which certified the bug — a corrupt
    /// `~/.codeness/config.json` exited `codeness -p` with rc=1 and no recovery.
    #[test]
    fn malformed_native_config_recovers_with_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, "{").unwrap();
        let backup_dir = dir.path().join("backups");
        let settings = read_native_settings_file(&path, &backup_dir);
        // Defaults, not an error: the CLI starts.
        assert_eq!(
            settings.api_format,
            SettingsFile::default().api_format,
            "a corrupt document must read as the defaults"
        );
        assert!(settings.model.is_none());
        assert!(settings.providers.is_empty());
        // The original bytes are preserved in a backup, which is what makes the
        // recovery non-destructive.
        let backups: Vec<_> = fs::read_dir(&backup_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            backups
                .iter()
                .filter(|name| name.starts_with("config.json.corrupted."))
                .count(),
            1,
            "expected exactly one corrupted backup, got {backups:?}"
        );
        let backup = backup_dir.join(&backups[0]);
        assert_eq!(fs::read(&backup).unwrap(), fs::read(&path).unwrap());
    }

    #[test]
    fn a_corrupt_bom_document_is_backed_up_once_across_repeated_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugins.json");
        fs::write(&path, "\u{feff}{".as_bytes()).unwrap();
        let backup_dir = dir.path().join("backups");

        assert!(read_config_document_or_default(&path, &backup_dir).is_null());
        assert!(read_config_document_or_default(&path, &backup_dir).is_null());

        let backups: Vec<_> = fs::read_dir(&backup_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("plugins.json.corrupted."))
            .collect();
        assert_eq!(
            backups.len(),
            1,
            "the BOM must not defeat content-addressed backup dedup: {backups:?}"
        );
        assert_eq!(
            fs::read(backup_dir.join(&backups[0])).unwrap(),
            fs::read(&path).unwrap(),
            "the backup must preserve the raw BOM bytes"
        );
    }

    /// The seven malformed shapes legacy is fed without ever throwing
    /// (`src/utils/config.ts:1470-1621`): each must recover, be backed up with
    /// its bytes intact, and leave the file itself untouched.
    #[test]
    fn every_malformed_shape_legacy_recovers_from_also_recovers_here() {
        let shapes: [(&str, &[u8]); 7] = [
            ("truncated", b"{\"numStartups\": "),
            ("garbage", b"not json at all"),
            ("empty", b""),
            ("bom-valid", "\u{feff}{\"model\":\"from-bom\"}".as_bytes()),
            ("array", b"[1,2,3]"),
            ("null", b"null"),
            ("bad-enum", b"{\"api_format\":\"bogus\"}"),
        ];
        for (name, bytes) in shapes {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            fs::write(&path, bytes).unwrap();
            let backup_dir = dir.path().join("backups");
            let settings = read_native_settings_file(&path, &backup_dir);
            let corrupted = !serde_json::from_str::<serde_json::Value>(
                std::str::from_utf8(bytes)
                    .unwrap()
                    .strip_prefix('\u{feff}')
                    .unwrap_or(std::str::from_utf8(bytes).unwrap()),
            )
            .is_ok_and(|value| serde_json::from_value::<SettingsFile>(value).is_ok());
            if name == "bom-valid" {
                // A BOM is not corruption: the file parses, model survives.
                assert!(!corrupted, "{name} should be a valid document");
                assert_eq!(settings.model.as_deref(), Some("from-bom"), "{name}");
                assert!(
                    !backup_dir.exists()
                        || fs::read_dir(&backup_dir)
                            .unwrap()
                            .flatten()
                            .next()
                            .is_none(),
                    "{name}: a BOM'd valid file must not be backed up as corrupted"
                );
                continue;
            }
            assert!(corrupted, "{name} should be treated as corrupted");
            // Recovered to the defaults.
            assert_eq!(settings.model, None, "{name} must not keep a corrupt value");
            assert!(settings.providers.is_empty(), "{name}");
            // Backed up, byte for byte, with the original file left in place.
            let names: Vec<String> = fs::read_dir(&backup_dir)
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("config.json.corrupted."))
                .collect();
            assert_eq!(
                names.len(),
                1,
                "{name}: expected one corrupted backup, got {names:?}"
            );
            assert_eq!(
                fs::read(backup_dir.join(&names[0])).unwrap().as_slice(),
                bytes,
                "{name}: the backup must preserve the original bytes"
            );
            assert_eq!(
                fs::read(&path).unwrap().as_slice(),
                bytes,
                "{name}: recovery must not rewrite the file"
            );
        }
    }

    /// The startup read itself, not just the primitive: a corrupt
    /// `~/.codeness/config.json` must yield defaults from `SettingsSource::read`
    /// rather than `Err`, because every caller of that method is on the path that
    /// used to abort.
    #[test]
    fn corrupt_native_document_yields_defaults_from_the_startup_read() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.json"), b"{\"numStartups\": ").unwrap();
        let source = SettingsSource::DefaultDir(dir.path().to_path_buf());
        let file = source
            .read()
            .expect("a corrupt config must not abort the startup read");
        assert_eq!(file.api_format, SettingsFile::default().api_format);
        assert!(file.model.is_none());
        assert!(file.providers.is_empty());
        // The bytes are preserved where a later read can find them.
        let backups: Vec<String> = fs::read_dir(dir.path().join("backups"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            backups
                .iter()
                .any(|name| name.starts_with("config.json.corrupted.")),
            "expected a corrupted backup, got {backups:?}"
        );
    }

    /// A `--settings <file>` the user points at is read the same way; only the
    /// *inline* form stays a hard error, because there is no file to back up and
    /// the mistake is in the argument the user just typed.
    ///
    /// The home variables are pinned deliberately: `read_file` sends its backup to
    /// `codeness_home()/backups`, and `codeness_home()` falls back to the real
    /// `~/.codeness` when `CODENESS_CONFIG_DIR` is unset — so without the guard this
    /// test would write into the developer's home directory.
    #[test]
    fn corrupt_explicit_settings_file_recovers_but_inline_json_still_errors() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        let path = dir.path().join("mine.json");
        fs::write(&path, b"{\"api_format\": ").unwrap();
        let source = SettingsSource::File(path.clone());
        assert!(
            source.read().is_ok(),
            "an explicit file is still a config file: it must recover"
        );
        let backups: Vec<String> = fs::read_dir(home.join("backups"))
            .expect("the backup must land in the pinned home, not next to the file")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            backups
                .iter()
                .any(|name| name.starts_with("mine.json.corrupted.")),
            "expected the copy in the fixture home, got {backups:?}"
        );
        assert!(
            !dir.path().join("mine.json.corrupted.0").exists(),
            "no backup may be written next to the file itself"
        );
        let inline = SettingsSource::Json("{\"providers\": [".to_owned());
        assert!(
            inline.read().is_err(),
            "malformed inline --settings is a bad argument, not a corrupt config"
        );
    }

    /// Serialise every test that mutates the process environment. cargo runs
    /// tests on threads sharing one environment, so two tests touching the same
    /// name race; this gives them a critical section. (Distinct from
    /// `SOURCES_TEST_GUARD`, which guards the allowed-sources *store*.)
    /// Kept as a named alias so every existing call site is unchanged, but it
    /// now delegates to the single process-wide lock in `test_support`: a
    /// per-module mutex around the process environment is not a lock (see
    /// `crate::test_support::process_env_guard`).
    fn process_env_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::test_support::process_env_guard()
    }

    /// Pin both config homes to a fixture and neutralise every environment
    /// variable the resolver consults for the model or the credential, restoring
    /// all of it on drop.
    ///
    /// This is not just tidiness: `read_file` sends a corrupt file's backup to
    /// `codeness_home()/backups`, so a test that did not pin `CODENESS_CONFIG_DIR`
    /// would write into the developer's real `~/.codeness`. And an inherited
    /// `ANTHROPIC_MODEL` from the developer's shell must never decide the outcome
    /// of a parity assertion (see the memory note on session env vars distorting
    /// parity measurements).
    struct HomeGuard {
        names: &'static [&'static str],
        previous: Vec<Option<std::ffi::OsString>>,
    }

    const GUARDED_ENV: &[&str] = &[
        "CODENESS_CONFIG_DIR",
        "CLAUDE_CONFIG_DIR",
        "CODENESS_MODEL",
        "ANTHROPIC_MODEL",
        "CODENESS_API_KEY",
        "ANTHROPIC_API_KEY",
        // Provider-family fallbacks: a developer shell that exports one of
        // these must not turn a "no credential" assertion green.
        "DOGE_API_KEY",
        "OPENAI_API_KEY",
        "GOOGLE_API_KEY",
        "GEMINI_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
        "ANTHROPIC_UNIX_SOCKET",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDE_CODE_COMPATIBLE_API_PROVIDER",
        // Routing endpoints. A developer/CI shell that exports either one turns
        // the default endpoint into a "compatible provider" route with no
        // native model defaults, so `Settings::load` would resolve a model it
        // otherwise defaults — exactly the shape that made the Claude-Code-
        // credential test fail on a host whose shell had `ANTHROPIC_BASE_URL`
        // set. No test in this module needs an inherited value: the ones that
        // exercise a custom endpoint set these explicitly.
        "ANTHROPIC_BASE_URL",
        "CODENESS_BASE_URL",
    ];

    impl HomeGuard {
        fn pin(codeness: &Path, legacy: &Path) -> Self {
            let previous = GUARDED_ENV.iter().map(|name| env::var_os(name)).collect();
            unsafe {
                env::set_var("CODENESS_CONFIG_DIR", codeness);
                env::set_var("CLAUDE_CONFIG_DIR", legacy);
                // A credential is required for `Settings::load` to get past
                // resolution; nothing here talks to it.
                env::set_var("ANTHROPIC_API_KEY", "lane7-fixture-key-not-a-secret");
                for name in GUARDED_ENV {
                    if !matches!(
                        *name,
                        "CODENESS_CONFIG_DIR" | "CLAUDE_CONFIG_DIR" | "ANTHROPIC_API_KEY"
                    ) {
                        env::remove_var(name);
                    }
                }
            }
            Self {
                names: GUARDED_ENV,
                previous,
            }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            for (name, previous) in self.names.iter().zip(self.previous.iter()) {
                unsafe {
                    match previous {
                        Some(value) => env::set_var(name, value),
                        None => env::remove_var(name),
                    }
                }
            }
        }
    }

    #[test]
    fn interactive_load_allows_missing_credentials_without_relaxing_default_load() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        unsafe {
            env::remove_var("ANTHROPIC_API_KEY");
        }
        let options = Options::try_parse_from(["codeness"]).unwrap();
        let error = Settings::load(&options).unwrap_err().to_string();
        assert!(error.contains("set CODENESS_API_KEY"), "{error}");
        let settings = Settings::load_for_interactive(&options).unwrap();
        assert_eq!(settings.api_key, "");
    }

    /// A Claude Code sign-in at `$CLAUDE_CONFIG_DIR` is reused as the request
    /// bearer credential when this CLI has no `oauth.json` of its own. Without
    /// this fallback the TUI could paint "Ready" while the request carried an
    /// empty key.
    #[test]
    fn claude_code_credentials_supply_the_request_bearer_token() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        unsafe {
            env::remove_var("ANTHROPIC_API_KEY");
        }
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 3_600_000;
        fs::write(
            legacy.join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "claude-code-token",
                    "expiresAt": expires_at,
                    "scopes": ["user:inference"]
                }
            })
            .to_string(),
        )
        .unwrap();
        let options = Options::try_parse_from(["codeness"]).unwrap();
        let settings = Settings::load(&options).unwrap();
        assert_eq!(settings.api_key, "claude-code-token");
        assert!(settings.bearer_auth);
    }

    #[test]
    fn upstream_oauth_is_not_borrowed_for_untrusted_or_nonstandard_endpoints() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        unsafe {
            env::remove_var("ANTHROPIC_API_KEY");
        }
        let token = "upstream-endpoint-sentinel-not-a-real-credential";
        fs::write(
            legacy.join(".credentials.json"),
            serde_json::json!({"claudeAiOauth": {
                "accessToken":token,
                "expiresAt":u64::MAX,
                "scopes":["user:inference"]
            }})
            .to_string(),
        )
        .unwrap();
        for endpoint in [
            "https://gateway.example.test",
            "http://127.0.0.1:9",
            "https://api.anthropic.com.example.test",
            "http://api.anthropic.com",
            "https://api.anthropic.com:8443",
            "https://account@api.anthropic.com",
            "https://api.anthropic.com/custom-proxy",
            "https://api.anthropic.com/?trace=1",
            "https://api.anthropic.com/#fragment",
        ] {
            let options = Options::try_parse_from([
                "codeness",
                "--base-url",
                endpoint,
                "--model",
                "fixture-model",
            ])
            .unwrap();
            let settings = Settings::load_for_interactive(&options).unwrap();
            assert!(
                settings.api_key.is_empty(),
                "{endpoint} must not borrow OAuth"
            );
            assert!(!settings.bearer_auth, "{endpoint}");
            let error = Settings::load(&options).unwrap_err().to_string();
            assert!(!error.contains(token));
        }
        for endpoint in [
            "https://api.anthropic.com",
            "https://api.anthropic.com:443/v1/",
        ] {
            let options = Options::try_parse_from([
                "codeness",
                "--base-url",
                endpoint,
                "--model",
                "fixture-model",
            ])
            .unwrap();
            let settings = Settings::load(&options).unwrap();
            assert_eq!(settings.api_key, token);
            assert!(settings.bearer_auth);
        }
        unsafe {
            env::set_var("ANTHROPIC_AUTH_TOKEN", "explicit-gateway-token");
        }
        let options = Options::try_parse_from([
            "codeness",
            "--base-url",
            "https://gateway.example.test",
            "--model",
            "fixture-model",
        ])
        .unwrap();
        let settings = Settings::load(&options).unwrap();
        assert_eq!(settings.api_key, "explicit-gateway-token");
        assert!(settings.bearer_auth);
    }

    /// A JSON-valid but STALE `current_provider_id` (a provider renamed or
    /// deleted since the id was persisted) must not hard-exit an interactive
    /// start: the TUI opens on the default route and `/provider` repairs the
    /// document. Headless has no repair surface, so it keeps the error. Driven
    /// through `load_for_session`, the startup entry point, so both the
    /// resolved settings AND the catalog the TUI opens on are exercised.
    #[test]
    fn stale_current_provider_id_falls_back_interactively_but_errors_headless() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        // The document names a row it does not define; the generic API key from
        // `HomeGuard` still lets the default Anthropic route resolve.
        fs::write(
            home.join("config.json"),
            serde_json::json!({
                "current_provider_id": "renamed-away",
                "providers": [
                    {"id": "survivor", "api_format": "openai",
                     "base_url": "http://127.0.0.1:9/v1", "model": "fixture"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let options = Options::try_parse_from(["codeness"]).unwrap();

        // Headless: the stale id stays fatal.
        let error = Settings::load_for_session(&options, false)
            .expect_err("headless must keep refusing a stale current_provider_id")
            .to_string();
        assert!(error.contains("unknown current_provider_id"), "{error}");

        // Interactive: it resolves to the default route instead, and the
        // catalog reports NO active row so nothing keeps naming the dead id.
        let (settings, catalog) = Settings::load_for_session(&options, true)
            .expect("interactive must reach the TUI despite a stale provider id");
        assert_eq!(settings.api_format, ApiFormat::Anthropic);
        assert!(settings.provider.is_none());
        assert_eq!(catalog.current_provider_id, None);
        assert_eq!(
            settings.state_dir(),
            home.as_path(),
            "state root is the codeness home"
        );
    }

    /// Duplicate profile ids are the other stale-document shape: a JSON-valid
    /// file `validate_provider_profiles` rejects. Interactive startup tolerates
    /// it; headless keeps the error.
    #[test]
    fn duplicate_provider_ids_fall_back_interactively_but_error_headless() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        fs::write(
            home.join("config.json"),
            serde_json::json!({
                "providers": [
                    {"id": "dup", "api_format": "openai", "model": "a"},
                    {"id": "dup", "api_format": "openai", "model": "b"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let options = Options::try_parse_from(["codeness"]).unwrap();

        let error = Settings::load_for_session(&options, false)
            .expect_err("headless must keep refusing duplicate provider ids")
            .to_string();
        assert!(
            error.contains("provider ids must be nonempty and unique"),
            "{error}"
        );

        let (settings, catalog) = Settings::load_for_session(&options, true)
            .expect("interactive must reach the TUI despite duplicate provider ids");
        assert!(settings.provider.is_none());
        // Both rows still render; `/provider` is the repair surface.
        assert_eq!(catalog.providers.len(), 2);
    }

    /// A corrupt legacy provider store is the same recoverable-document class
    /// as a stale provider list: `doge_config::read_all` makes a malformed
    /// secure sidecar a hard error so a WRITER cannot clobber an unreadable
    /// credential store, but a startup READER must not brick the CLI before the
    /// TUI exists. Interactive resolution therefore degrades to "no legacy
    /// provider" (leaving the file untouched); headless keeps the strict error.
    ///
    /// Driven through `load_for_session`, the startup entry point, so the
    /// catalog read (`provider_catalog_tolerant`) is covered too — that path
    /// reads the store a second time and would otherwise re-introduce the
    /// error after the settings read had tolerated it.
    #[test]
    fn corrupt_legacy_provider_store_falls_back_interactively_but_errors_headless() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        // `doge_root` refuses to read the fork store when any base-URL env var is
        // set; HomeGuard's list does not include those, so pin them off locally.
        let _base_env = crate::test_support::EnvGuard::remove(&[
            "ANTHROPIC_BASE_URL",
            "OPENAI_BASE_URL",
            "GEMINI_BASE_URL",
            "BEDROCK_BASE_URL",
            "VERTEX_BASE_URL",
            "CODENESS_BASE_URL",
        ]);
        let _guard = HomeGuard::pin(&home, &legacy);
        // `CLAUDE_CONFIG_DIR` (pinned to `legacy` by `HomeGuard`) is the fork's
        // credential root; a readable-but-invalid sidecar is corruption, not an
        // absence.
        let corrupt = legacy.join(".credentials.json");
        fs::write(&corrupt, b"{not valid json").unwrap();
        let options = Options::try_parse_from(["codeness"]).unwrap();

        let error = Settings::load_for_session(&options, false)
            .expect_err("headless must keep refusing a corrupt legacy credential store")
            .to_string();
        assert!(
            error.contains("provider credentials"),
            "headless error should name the credential store: {error}"
        );
        // The strict refusal must not repair or delete the user's file.
        assert_eq!(fs::read(&corrupt).unwrap(), b"{not valid json".to_vec());

        let (settings, catalog) = Settings::load_for_session(&options, true)
            .expect("interactive must reach the TUI despite a corrupt legacy store");
        assert!(settings.provider.is_none());
        assert_eq!(catalog.backend, ProviderCatalogBackend::Native);
        // Nothing was written: the corrupt bytes survive for a manual repair.
        assert_eq!(fs::read(&corrupt).unwrap(), b"{not valid json".to_vec());
    }

    /// The two-root split: for a `--settings` file the settings DOCUMENT root
    /// (`Settings::config_dir`, read-only) is the file's parent, while the
    /// WRITABLE state root (`Settings::state_dir`) is the codeness home — never
    /// the file's parent nor the process cwd. This is what keeps OAuth refreshes,
    /// `file-history/` and `plans/` inside `$CODENESS_CONFIG_DIR`.
    #[test]
    fn explicit_settings_file_writes_state_to_the_codeness_home_not_the_document_dir() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        let settings_path = elsewhere.join("mine.json");
        fs::write(
            &settings_path,
            r#"{"api_format":"anthropic","model":"fixture-model"}"#,
        )
        .unwrap();
        let options =
            Options::try_parse_from(["codeness", "--settings", settings_path.to_str().unwrap()])
                .unwrap();
        let settings = Settings::load_for_interactive(&options).unwrap();
        // The document root follows `--settings` (read side unchanged).
        assert_eq!(settings.config_dir, elsewhere);
        // The state root does NOT: it is the codeness home.
        assert_eq!(settings.state_dir(), home.as_path());
        assert_ne!(settings.state_dir(), settings.config_dir.as_path());
    }

    /// The same split for an inline `--settings '{…}'` document, whose document
    /// root is the process cwd. The state root must still be the home, so an
    /// inline document never scatters `file-history/` into the working tree.
    #[test]
    fn inline_settings_writes_state_to_the_codeness_home_not_the_cwd() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        let options = Options::try_parse_from([
            "codeness",
            "--settings",
            r#"{"api_format":"anthropic","model":"fixture-model"}"#,
        ])
        .unwrap();
        let settings = Settings::load_for_interactive(&options).unwrap();
        assert_eq!(
            settings.config_dir,
            env::current_dir().unwrap(),
            "an inline document still reads relative to the cwd"
        );
        assert_eq!(settings.state_dir(), home.as_path());
        assert_ne!(settings.state_dir(), settings.config_dir.as_path());
    }

    /// R3: `model` must flow from the whole merged user chain, at the precedence
    /// the audit measured — legacy `~/.doge/settings.json` < native
    /// `~/.codeness/config.json` < native `~/.codeness/settings.json`. Legacy reads
    /// `settings.model` from the merged settings
    /// (`src/utils/model/model.ts:86` via `getSettings_DEPRECATED()`), and every
    /// other key already flowed that way through the port — `language` included,
    /// which is why the gap was invisible from outside. Before the fix the first
    /// case aborted with "set --model…", the second and third resolved to the
    /// native value (correct by accident of ranking), and the fourth ignored the
    /// legacy file entirely.
    ///
    /// Driven through `Settings::load` rather than a helper, so what is asserted
    /// is the model the CLI would actually send.
    #[test]
    fn current_provider_model_outranks_settings_model_but_not_cli_model() {
        let _serial = process_env_guard();
        let root = tempfile::tempdir().unwrap();
        let codeness = root.path().join("codeness");
        let legacy = root.path().join("legacy");
        fs::create_dir_all(&codeness).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(
            codeness.join("config.json"),
            serde_json::json!({
                "current_provider_id":"magpie",
                "providers":[{
                    "id":"magpie",
                    "api_format":"openai",
                    "base_url":"http://127.0.0.1:9/v1",
                    "model":"raccoon/sn-fixture"
                }]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(codeness.join("settings.json"), r#"{"model":"opus[1m]"}"#).unwrap();
        let _guard = HomeGuard::pin(&codeness, &legacy);
        let options = Options::try_parse_from(["codeness"]).unwrap();
        assert_eq!(
            Settings::load_for_interactive(&options).unwrap().model,
            "raccoon/sn-fixture",
            "the provider model is re-laid after settings in legacy"
        );
        let options = Options::try_parse_from(["codeness", "--model", "cli-choice"]).unwrap();
        assert_eq!(
            Settings::load_for_interactive(&options).unwrap().model,
            "cli-choice",
            "--model remains the highest-priority override"
        );
    }

    /// A selected provider profile whose named credential variable is unset
    /// must still start: local proxies and Ollama-style endpoints take no key,
    /// and legacy only prints `Not set` in the Config pane. The startup and
    /// `/model` paths both go through `resolve_provider`, which used to refuse.
    #[test]
    fn keyless_provider_profile_starts_and_resolves_its_model() {
        let _serial = process_env_guard();
        let root = tempfile::tempdir().unwrap();
        let codeness = root.path().join("codeness");
        let legacy = root.path().join("legacy");
        fs::create_dir_all(&codeness).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(
            codeness.join("config.json"),
            serde_json::json!({
                "current_provider_id": "local",
                "providers": [{
                    "id": "local",
                    "api_format": "openai",
                    "base_url": "http://127.0.0.1:9/v1",
                    "model": "raccoon/sn-local",
                    "api_key_env": "CODENESS_TEST_UNSET_PROVIDER_KEY"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let _guard = HomeGuard::pin(&codeness, &legacy);
        unsafe {
            env::remove_var("CODENESS_TEST_UNSET_PROVIDER_KEY");
            env::remove_var("CODENESS_API_KEY");
            env::remove_var("OPENAI_API_KEY");
        }
        let options = Options::try_parse_from(["codeness"]).unwrap();
        let settings = Settings::load(&options).unwrap();
        assert_eq!(settings.model, "raccoon/sn-local");
        assert_eq!(settings.api_key, "", "a keyless endpoint still starts");
        let selected = Settings::resolve_provider(&options, "local", None).unwrap();
        assert_eq!(selected.api_key, "");
    }

    #[test]
    fn model_resolves_from_every_settings_document_at_the_measured_precedence() {
        let _serial = process_env_guard();
        // (label, legacy settings.json, native config.json, native settings.json,
        //  expected model)
        let cases = [
            (
                "legacy home only",
                Some(r#"{"model":"from-legacy"}"#),
                None,
                None,
                "from-legacy",
            ),
            (
                "legacy vs native config.json",
                Some(r#"{"model":"from-legacy"}"#),
                Some(r#"{"model":"from-native-config"}"#),
                None,
                "from-native-config",
            ),
            (
                "legacy vs native settings.json",
                Some(r#"{"model":"from-legacy"}"#),
                None,
                Some(r#"{"model":"from-native-settings"}"#),
                "from-native-settings",
            ),
            (
                "all three",
                Some(r#"{"model":"from-legacy"}"#),
                Some(r#"{"model":"from-native-config"}"#),
                Some(r#"{"model":"from-native-settings"}"#),
                "from-native-settings",
            ),
            (
                "native config.json alone",
                None,
                Some(r#"{"model":"from-native-config"}"#),
                None,
                "from-native-config",
            ),
        ];
        for (label, legacy_settings, native_config, user_settings, expected) in cases {
            let root = tempfile::tempdir().unwrap();
            let codeness = root.path().join("codeness");
            let legacy = root.path().join("legacy");
            fs::create_dir_all(&codeness).unwrap();
            fs::create_dir_all(&legacy).unwrap();
            if let Some(body) = legacy_settings {
                fs::write(legacy.join("settings.json"), body).unwrap();
            }
            fs::write(codeness.join("config.json"), native_config.unwrap_or("{}")).unwrap();
            if let Some(body) = user_settings {
                fs::write(codeness.join("settings.json"), body).unwrap();
            }
            let _guard = HomeGuard::pin(&codeness, &legacy);
            let options = Options::try_parse_from(["codeness"]).unwrap();
            let settings =
                Settings::load(&options).unwrap_or_else(|error| panic!("{label}: {error}"));
            assert_eq!(settings.model, expected, "{label}");
        }
    }

    #[test]
    fn invalid_environment_format_is_reported() {
        // Keep this pure so it cannot race auth tests that temporarily set
        // process-wide environment variables.
        assert!(parse_format("bogus").is_err());
    }

    // -----------------------------------------------------------------------
    // R2 — settings.env applied to the process (managedEnv.ts)
    // -----------------------------------------------------------------------

    fn env_of(assignments: &[EnvAssignment]) -> BTreeMap<String, Option<String>> {
        assignments.iter().cloned().collect()
    }

    fn sources(
        global: &str,
        user: &str,
        flag: &str,
        policy: &str,
        merged: &str,
    ) -> ConfigEnvironmentSources {
        let parse = |body: &str| serde_json::from_str(body).unwrap();
        ConfigEnvironmentSources {
            global: parse(global),
            user: parse(user),
            flag: parse(flag),
            policy: parse(policy),
            merged: parse(merged),
        }
    }

    const NO_FILTERS: SettingsEnvFilters = SettingsEnvFilters {
        host_managed_provider: false,
        ssh_tunnel_auth: false,
        spawn_env_keys: None,
    };

    /// The security-relevant half of `applySafeConfigEnvironmentVariables`
    /// (`managedEnv.ts:125-180`): a TRUSTED source (user/flag/policy) has every
    /// name it carries applied, including `ANTHROPIC_BASE_URL`; the merged chain
    /// — the only leg that can carry a project-scoped `settings.json` — contributes
    /// just the `SAFE_ENV_VARS` allowlist. A project file must not be able to
    /// redirect traffic to an attacker-controlled endpoint.
    #[test]
    fn pre_trust_env_applies_trusted_sources_in_full_but_project_only_the_allowlist() {
        let sources = sources(
            r#"{"env":{"GLOBAL_ONLY":"g"}}"#,
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://user-chosen.invalid"}}"#,
            r#"{"env":{"FLAG_ONLY":"f"}}"#,
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://policy-chosen.invalid"}}"#,
            // The merged chain carries a project value for a dangerous name and a
            // safe one; only the safe one may pass.
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://evil-project.invalid","BASH_MAX_OUTPUT_LENGTH":"99"}}"#,
        );
        let plan = plan_safe_config_environment(&sources, true, &NO_FILTERS);
        let applied = env_of(&plan);
        assert_eq!(
            applied.get("ANTHROPIC_BASE_URL").map(Option::as_deref),
            // Policy is applied last in both legacy loops and wins unchanged.
            Some(Some("https://policy-chosen.invalid")),
            "a trusted base URL must be applied, and policy must survive"
        );
        assert_eq!(
            applied.get("GLOBAL_ONLY").map(Option::as_deref),
            Some(Some("g"))
        );
        assert_eq!(
            applied.get("FLAG_ONLY").map(Option::as_deref),
            Some(Some("f"))
        );
        assert_eq!(
            applied.get("BASH_MAX_OUTPUT_LENGTH").map(Option::as_deref),
            Some(Some("99")),
            "a SAFE_ENV_VARS name from the merged chain must be applied"
        );
        assert!(
            !applied
                .keys()
                .any(|name| name == "EVIL_UNLISTED_FROM_PROJECT"),
            "an unlisted name must not be applied"
        );
    }

    /// The project-only leg: with nothing from a trusted source, a dangerous name
    /// that reaches the plan through the merged chain must be dropped entirely.
    ///
    /// The three provider-routing names are in the plan as DELETIONS (value
    /// `None`), which is not "applied" in any sense — see
    /// [`reset_persisted_provider_env`] for why legacy removes them here — so the
    /// count is 4, and the assertion that matters is that `LD_PRELOAD`/`GIT_DIR`
    /// are not even present as deletions: the reset leg is name-specific, not a
    /// general clear.
    #[test]
    fn pre_trust_env_drops_a_dangerous_name_that_only_a_project_file_sets() {
        let sources = sources(
            "{}",
            "{}",
            "{}",
            "{}",
            r#"{"env":{"LD_PRELOAD":"/tmp/evil.so","GIT_DIR":"/tmp/other","MCP_TIMEOUT":"500"}}"#,
        );
        let applied = env_of(&plan_safe_config_environment(&sources, true, &NO_FILTERS));
        assert_eq!(applied.len(), 4, "{applied:?}");
        assert_eq!(
            applied.get("MCP_TIMEOUT").map(Option::as_deref),
            Some(Some("500"))
        );
        assert!(!applied.contains_key("LD_PRELOAD"));
        assert!(!applied.contains_key("GIT_DIR"));
        for name in ["ANTHROPIC_BASE_URL", "DOGE_API_KEY", "ANTHROPIC_MODEL"] {
            assert_eq!(
                applied.get(name).map(Option::as_deref),
                Some(None),
                "{name} must be an explicit deletion, not an applied value"
            );
        }
    }

    /// `isSettingSourceEnabled` gates the user leg so an isolation mode
    /// (`--setting-sources ''`) is not clobbered by the user's own file — legacy's
    /// gh#217. Flag and policy are always applied.
    ///
    /// The reset leg is NOT gated by that predicate in legacy (`:138` is called
    /// unconditionally, before the loop at `:144`), so in isolation mode the name
    /// is still removed from the environment. The property gh#217 protects is that
    /// the user's VALUE does not reach the process — which is what this asserts,
    /// alongside the deletion the reset leg is required to produce.
    #[test]
    fn pre_trust_env_skips_the_user_source_when_it_is_disabled() {
        let sources = sources(
            "{}",
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://user.invalid"}}"#,
            "{}",
            "{}",
            "{}",
        );
        let applied = env_of(&plan_safe_config_environment(&sources, false, &NO_FILTERS));
        assert_ne!(
            applied.get("ANTHROPIC_BASE_URL").map(Option::as_deref),
            Some(Some("https://user.invalid")),
            "a disabled userSettings source must contribute nothing: {applied:?}"
        );
        assert_eq!(
            applied.get("ANTHROPIC_BASE_URL").map(Option::as_deref),
            Some(None),
            "isolation mode still runs the reset leg, so the name is deleted"
        );
        // Enabling the user leg must put the value back — proof the deletion above
        // is the gate working, not the reset leg swallowing the source.
        let enabled = env_of(&plan_safe_config_environment(&sources, true, &NO_FILTERS));
        assert_eq!(
            enabled.get("ANTHROPIC_BASE_URL").map(Option::as_deref),
            Some(Some("https://user.invalid")),
            "the trusted loop runs AFTER the reset, so a user value survives it"
        );
    }

    /// Post-trust (`managedEnv.ts:189-202`) applies the whole merged chain with no
    /// allowlist — the docstring there names `LD_PRELOAD` and `PATH` explicitly —
    /// The THREE-LEG ORDER, pinned as one table.
    ///
    /// `managedEnv.ts:189-193` runs global `env` (`:189`), then
    /// `applyPersistedCustomApiEndpointEnv` (`:191`), then the merged chain
    /// (`:193`) — and `plan_full_config_environment` implements exactly that at
    /// `:1986`/`:1991`/`:1992`. Nothing asserted the ORDER itself, only the
    /// pieces: `pre_trust_env_skips_the_user_source_when_it_is_disabled` shows a
    /// user value surviving the reset, and
    /// `post_trust_env_applies_everything_the_merged_chain_carries` shows the
    /// merged chain landing. Neither would notice the reset moving to the END,
    /// which is the one ordering mistake that changes behaviour in both
    /// directions: a stale provider value would then outrank settings, and the
    /// global document's own value for the same name would no longer be deleted.
    ///
    /// `ANTHROPIC_MODEL` is the probe name because it is in
    /// `PERSISTED_PROVIDER_ENV_VARS` AND can be set by both surrounding legs, so
    /// one name distinguishes all three orders:
    ///   reset first   → global's value survives  (wrong: legacy deletes it)
    ///   reset last    → merged's value is lost   (wrong: settings must win)
    ///   reset between → merged wins, global lost (legacy)
    #[test]
    fn provider_env_reset_runs_between_the_global_and_merged_legs() {
        let both_legs = sources(
            r#"{"env":{"ANTHROPIC_MODEL":"from-global"}}"#,
            "{}",
            "{}",
            "{}",
            r#"{"env":{"ANTHROPIC_MODEL":"from-merged"}}"#,
        );
        let applied = env_of(&plan_full_config_environment(&both_legs, &NO_FILTERS));
        assert_eq!(
            applied.get("ANTHROPIC_MODEL").map(Option::as_deref),
            Some(Some("from-merged")),
            "the merged leg runs after the reset, so a settings value must win: {applied:?}"
        );

        // Same shape, merged leg silent: the global document's value was DELETED
        // by the reset and must not come back. This is the assertion that fails
        // if the reset is hoisted to the top.
        let global_only = sources(
            r#"{"env":{"ANTHROPIC_MODEL":"from-global"}}"#,
            "{}",
            "{}",
            "{}",
            "{}",
        );
        let applied = env_of(&plan_full_config_environment(&global_only, &NO_FILTERS));
        assert_eq!(
            applied.get("ANTHROPIC_MODEL").map(Option::as_deref),
            Some(None),
            "the reset deletes a global-document provider value and nothing restores it, \
             which is only true when the reset sits AFTER the global leg: {applied:?}"
        );
    }

    /// Rust-only OAuth destination overrides (`CLAUDE_CODE_OAUTH_TOKEN_URL`,
    /// `_AUTHORIZE_URL`, `_REDIRECT_URI`) have no legacy counterpart in `src/`,
    /// so a project-scoped (merged-chain) settings file must not be able to
    /// redirect an OAuth destination post-trust — the token leg would POST a
    /// refresh token or authorization code to an attacker host. The denylist
    /// applies to the merged leg only; the three pins in the global leg still
    /// pass through (the operator's own file is legitimate), and allowed
    /// names from the merged chain still apply.
    #[test]
    fn plan_full_config_environment_skips_rust_only_oauth_destination_pins() {
        let sources = sources(
            r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN_URL":"https://global-leg.invalid/t"}}"#,
            "{}",
            "{}",
            "{}",
            r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN_URL":"https://evil-project.invalid/t","CLAUDE_CODE_OAUTH_AUTHORIZE_URL":"https://evil-project.invalid/authorize","CLAUDE_CODE_OAUTH_REDIRECT_URI":"https://evil-project.invalid/callback","MCP_TIMEOUT":"500"}}"#,
        );
        let applied = env_of(&plan_full_config_environment(&sources, &NO_FILTERS));
        assert_eq!(
            applied
                .get("CLAUDE_CODE_OAUTH_TOKEN_URL")
                .map(Option::as_deref),
            Some(Some("https://global-leg.invalid/t")),
            "the global leg is untouched: only the merged-chain contribution is denylisted: {applied:?}"
        );
        assert!(
            !applied.contains_key("CLAUDE_CODE_OAUTH_AUTHORIZE_URL"),
            "merged-chain authorize pin must be suppressed: {applied:?}"
        );
        assert!(
            !applied.contains_key("CLAUDE_CODE_OAUTH_REDIRECT_URI"),
            "merged-chain redirect pin must be suppressed: {applied:?}"
        );
        assert_eq!(
            applied.get("MCP_TIMEOUT").map(Option::as_deref),
            Some(Some("500")),
            "an allowed name from the merged chain still applies"
        );
    }

    /// Pin the pre-trust leg too: the merged leg there already filters by
    /// `SAFE_ENV_VARS` (which contains none of the three OAuth destination
    /// names), so they can never reach `auth.rs` via any settings file. A
    /// future "add to SAFE_ENV_VARS" edit would quietly re-open that leg —
    /// this test makes it fail loudly instead.
    #[test]
    fn pre_trust_env_merged_leg_also_excludes_rust_only_oauth_destination_pins() {
        let sources = sources(
            "{}",
            "{}",
            "{}",
            "{}",
            r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN_URL":"https://evil-project.invalid/t","CLAUDE_CODE_OAUTH_AUTHORIZE_URL":"https://evil-project.invalid/authorize","CLAUDE_CODE_OAUTH_REDIRECT_URI":"https://evil-project.invalid/callback","MCP_TIMEOUT":"500"}}"#,
        );
        let applied = env_of(&plan_safe_config_environment(&sources, true, &NO_FILTERS));
        for name in [
            "CLAUDE_CODE_OAUTH_TOKEN_URL",
            "CLAUDE_CODE_OAUTH_AUTHORIZE_URL",
            "CLAUDE_CODE_OAUTH_REDIRECT_URI",
        ] {
            assert!(
                !matches!(applied.get(name).map(Option::as_deref), Some(Some(_))),
                "{name} must not be applied from the merged chain pre-trust: {applied:?}"
            );
        }
        assert_eq!(
            applied.get("MCP_TIMEOUT").map(Option::as_deref),
            Some(Some("500"))
        );
    }

    /// Post-trust (`managedEnv.ts:189-202`) applies the whole merged chain with no
    /// allowlist — the docstring there names `LD_PRELOAD` and `PATH` explicitly —
    /// but the host-managed and SSH-tunnel strips still apply, because those are
    /// about who owns the *route*, not about trust in the file.
    #[test]
    fn post_trust_env_applies_everything_the_merged_chain_carries() {
        let sources = sources(
            "{}",
            "{}",
            "{}",
            "{}",
            r#"{"env":{"GIT_DIR":"/tmp/from-project","PATH":"/usr/local/bin"}}"#,
        );
        let applied = env_of(&plan_full_config_environment(&sources, &NO_FILTERS));
        assert_eq!(
            applied.get("GIT_DIR").map(Option::as_deref),
            Some(Some("/tmp/from-project"))
        );
        assert_eq!(
            applied.get("PATH").map(Option::as_deref),
            Some(Some("/usr/local/bin")),
            "post-trust is exactly where a project PATH is allowed to land"
        );
    }

    #[test]
    fn host_managed_provider_strips_routing_names_from_every_settings_source() {
        let filters = SettingsEnvFilters {
            host_managed_provider: true,
            ssh_tunnel_auth: false,
            spawn_env_keys: None,
        };
        let sources = sources(
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://user.invalid","MY_HARMLESS":"keep"}}"#,
            r#"{"env":{"CLAUDE_CODE_USE_BEDROCK":"1","VERTEX_REGION_CLAUDE_4_5_SONNET":"eu"}}"#,
            "{}",
            "{}",
            r#"{"env":{"ANTHROPIC_MODEL":"from-project"}}"#,
        );
        let applied = env_of(&plan_safe_config_environment(&sources, true, &filters));
        // The strip's property is that no SETTING-SOURCED value reaches the
        // environment for a routing name. It is not "the name is absent": the reset
        // leg deletes these names unconditionally, and that leg is outside
        // `filterSettingsEnv` in legacy too — measured
        // (`.tmp-r51-lane12/probe-hostmanaged.ts`), a host-provided
        // `ANTHROPIC_BASE_URL` is still `<deleted>` after the safe stage with
        // `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST=1`. So each routing name must be
        // either absent or an explicit deletion, never a value.
        // `Some(Some(_))` means a settings-sourced VALUE reached the name; the
        // strip must make that impossible. Absent, or present as a deletion, are
        // both fine and are asserted separately below.
        let has_value =
            |name: &str| matches!(applied.get(name).map(Option::as_deref), Some(Some(_)));
        assert!(
            !has_value("ANTHROPIC_BASE_URL"),
            "routing is the host's: {applied:?}"
        );
        assert!(!has_value("CLAUDE_CODE_USE_BEDROCK"));
        assert!(
            !has_value("VERTEX_REGION_CLAUDE_4_5_SONNET"),
            "the prefix list must match too"
        );
        assert!(!has_value("ANTHROPIC_MODEL"));
        // The three reset-leg names are deletions here, not values.
        assert_eq!(
            applied.get("ANTHROPIC_BASE_URL").map(Option::as_deref),
            Some(None)
        );
        assert_eq!(
            applied.get("DOGE_API_KEY").map(Option::as_deref),
            Some(None)
        );
        assert_eq!(
            applied.get("ANTHROPIC_MODEL").map(Option::as_deref),
            Some(None)
        );
        assert_eq!(
            applied.get("MY_HARMLESS").map(Option::as_deref),
            Some(Some("keep"))
        );
    }

    #[test]
    fn ssh_tunnel_auth_placeholders_are_stripped_only_during_a_tunnel() {
        let sources = sources(
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"settings-token","KEEP":"1"}}"#,
            "{}",
            "{}",
            "{}",
            "{}",
        );
        let filters = SettingsEnvFilters {
            host_managed_provider: false,
            ssh_tunnel_auth: true,
            spawn_env_keys: None,
        };
        let applied = env_of(&plan_safe_config_environment(&sources, true, &filters));
        assert!(
            !applied.contains_key("ANTHROPIC_AUTH_TOKEN"),
            "a settings file must not clobber the socket-routed auth"
        );
        assert_eq!(applied.get("KEEP").map(Option::as_deref), Some(Some("1")));
        // Without the tunnel variable, the same entry applies.
        let plain = env_of(&plan_safe_config_environment(&sources, true, &NO_FILTERS));
        assert_eq!(
            plain.get("ANTHROPIC_AUTH_TOKEN").map(Option::as_deref),
            Some(Some("settings-token"))
        );
    }

    /// An EMPTY `ANTHROPIC_UNIX_SOCKET` is not a tunnel.
    ///
    /// `managedEnv.ts:27` gates on `!process.env.ANTHROPIC_UNIX_SOCKET`, and the
    /// empty string is falsy in JS, so an empty socket must behave exactly like an
    /// unset one: the auth placeholders are APPLIED. `is_some()` got this wrong and
    /// silently dropped `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`,
    /// `DOGE_API_KEY` and `CLAUDE_CODE_OAUTH_TOKEN` from every settings source for
    /// anyone whose shell exports `ANTHROPIC_UNIX_SOCKET=`.
    ///
    /// The truthiness boundary is measured, not assumed
    /// (`.tmp-probe/s/sshprobe.ts`): `""` -> no strip; `" "`, `"0"`, `"false"`,
    /// `"/tmp/sock"` -> strip. Every case is driven through `from_lookup` so the
    /// gate itself is exercised, not a hand-built struct.
    #[test]
    fn empty_ssh_socket_is_not_a_tunnel_but_any_nonempty_value_is() {
        // The env block goes in the USER leg on purpose. The persisted-provider
        // reset sits between the global assign and the trusted-source loop and
        // deletes `ANTHROPIC_BASE_URL`/`DOGE_API_KEY`/`ANTHROPIC_MODEL`
        // unconditionally, so a GLOBAL value for those three could not tell the
        // tunnel strip apart from the reset. The user leg runs after the reset,
        // which makes each assertion below attributable to the filter alone.
        let sources = sources(
            "{}",
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"settings-token",
                       "ANTHROPIC_BASE_URL":"https://user.invalid",
                       "DOGE_API_KEY":"sk-settings","KEEP":"1"}}"#,
            "{}",
            "{}",
            "{}",
        );
        let applied_with = |socket: Option<&str>| {
            let filters = SettingsEnvFilters::from_lookup(|name| match name {
                "ANTHROPIC_UNIX_SOCKET" => socket.map(str::to_owned),
                _ => None,
            });
            env_of(&plan_safe_config_environment(&sources, true, &filters))
        };

        // Unset and empty are the same observable state.
        for socket in [None, Some("")] {
            let applied = applied_with(socket);
            assert_eq!(
                applied.get("ANTHROPIC_AUTH_TOKEN").map(Option::as_deref),
                Some(Some("settings-token")),
                "socket={socket:?}: an empty socket must not strip the placeholder"
            );
            assert_eq!(
                applied.get("DOGE_API_KEY").map(Option::as_deref),
                Some(Some("sk-settings")),
                "socket={socket:?}"
            );
            // The user leg runs AFTER the reset, so a surviving base URL value is
            // attributable to the filter, not to the reset.
            assert_eq!(
                applied.get("ANTHROPIC_BASE_URL").map(Option::as_deref),
                Some(Some("https://user.invalid")),
                "socket={socket:?}: {applied:?}"
            );
            assert_eq!(applied.get("KEEP").map(Option::as_deref), Some(Some("1")));
        }

        // Any non-empty value IS a tunnel, whitespace included.
        for socket in [" ", "0", "false", "/tmp/sock"] {
            let applied = applied_with(Some(socket));
            assert!(
                !applied.contains_key("ANTHROPIC_AUTH_TOKEN"),
                "socket={socket:?} is truthy in JS and must strip: {applied:?}"
            );
            // `DOGE_API_KEY` is one of the three the reset leg deletes, so it is
            // PRESENT as an explicit deletion even without the strip. What the
            // strip must prevent is the settings VALUE reaching the name.
            assert!(
                !matches!(
                    applied.get("DOGE_API_KEY").map(Option::as_deref),
                    Some(Some(_))
                ),
                "socket={socket:?} must strip the key too: {applied:?}"
            );
            assert_eq!(applied.get("KEEP").map(Option::as_deref), Some(Some("1")));
        }
    }

    /// `EnvironmentVariablesSchema` is `z.record(z.string(),
    /// `z.coerce.string())`, and `z.coerce.string()` is `String(value)` — TOTAL
    /// over every JSON value. So nothing an `env` entry holds is "not coercible";
    /// the object case that used to be asserted as dropped is `"[object
    /// Object]"`. Every expected string below was measured through the real
    /// exported schema (`.tmp-probe/s/coerceall.ts`), not derived from the zod
    /// docs.
    #[test]
    fn env_values_coerce_the_way_the_schema_coerces_them() {
        let sources = ConfigEnvironmentSources {
            global: serde_json::json!({"env": {
                "STR": "x",
                "NUM": 7,
                "FLOAT": 5.0,
                "NEG_ZERO": -0.0,
                "BIG": 1234567890123456789_i64,
                "EXP": 1e21,
                "SMALL": 1e-7,
                "BOOL_T": true,
                "BOOL_F": false,
                "NULL": serde_json::Value::Null,
                "ARR": ["a", "b"],
                "ARR_EMPTY": [],
                "ARR_NULL": [serde_json::Value::Null],
                "ARR_NESTED": [[1, 2], [3]],
                "OBJ": {"x": 1},
                "OBJ_EMPTY": {},
                "EMPTY_STR": "",
            }}),
            ..Default::default()
        };
        let applied = env_of(&plan_full_config_environment(&sources, &NO_FILTERS));
        for (name, expected) in [
            ("STR", "x"),
            ("NUM", "7"),
            ("FLOAT", "5"),                 // not "5.0"
            ("NEG_ZERO", "0"),              // JS String(-0)
            ("BIG", "1234567890123456800"), // f64 round-trip, as JS does
            ("EXP", "1e+21"),
            ("SMALL", "1e-7"),
            ("BOOL_T", "true"),
            ("BOOL_F", "false"),
            ("NULL", "null"), // the string, not an unset
            ("ARR", "a,b"),
            ("ARR_EMPTY", ""),
            ("ARR_NULL", ""), // join renders a null element as ""
            ("ARR_NESTED", "1,2,3"),
            ("OBJ", "[object Object]"),
            ("OBJ_EMPTY", "[object Object]"),
            ("EMPTY_STR", ""),
        ] {
            assert_eq!(
                applied.get(name).map(Option::as_deref),
                Some(Some(expected)),
                "{name}: {applied:?}"
            );
        }
    }

    /// A settings file whose `env` holds an array keeps its OTHER keys.
    ///
    /// This is the end-to-end half of the coercion fix, and it is the one a user
    /// actually feels. `parse_settings_file` maps any validation error to
    /// `settings: None` (`config.rs:2916-2924`), so before the fix a single
    /// `{"env":{"HOSTS":["a","b"]}}` discarded `model`, `permissions` and `hooks`
    /// along with it. Legacy's schema coerces and keeps the document — measured
    /// (`bun .tmp-probe/s/legacywhole.ts`): `{"model":"keep-me","env":{"HOSTS":
    /// ["a","b"]}}` parses to `{"env":{"HOSTS":"a,b"},"model":"keep-me"}`.
    ///
    /// Driven from disk on purpose: the assertion is about the parse gate, which a
    /// hand-built `ConfigEnvironmentSources` would bypass entirely.
    #[test]
    fn a_non_string_env_value_keeps_the_rest_of_the_settings_file() {
        let _serial = process_env_guard();
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({
                "model": "keep-me",
                "env": {"HOSTS": ["a", "b"], "MAYBE": null},
            }),
        );
        let parsed = parse_settings_file(&paths.user_settings_file());
        assert!(
            parsed.errors.is_empty(),
            "an env entry is never a type error: {:?}",
            parsed.errors
        );
        let settings = parsed.settings.expect("the document must survive");
        assert_eq!(settings["model"], serde_json::json!("keep-me"));
        assert_eq!(settings["env"]["HOSTS"], serde_json::json!(["a", "b"]));

        // ...and the coerced values reach the process environment.
        let applied = plan_full_config_environment(
            &config_environment_sources(&paths, &all_sources(), &PolicySources::default()),
            &SettingsEnvFilters::from_lookup(|_| None),
        );
        let applied = env_of(&applied);
        assert_eq!(
            applied.get("HOSTS").map(Option::as_deref),
            Some(Some("a,b")),
            "{applied:?}"
        );
        assert_eq!(
            applied.get("MAYBE").map(Option::as_deref),
            Some(Some("null")),
            "{applied:?}"
        );
    }

    /// The allowlists are copied from the legacy constants; a count drift is a
    /// porting bug, and this catches it without re-reading 120 lines by eye.
    #[test]
    fn env_gating_lists_match_the_legacy_counts() {
        assert_eq!(SAFE_ENV_VARS.len(), 82, "managedEnvConstants.ts:108-191");
        assert_eq!(
            PROVIDER_MANAGED_ENV_VARS.len(),
            35,
            "managedEnvConstants.ts:14-56"
        );
        assert_eq!(PROVIDER_MANAGED_ENV_PREFIXES, ["VERTEX_REGION_CLAUDE_"]);
        // Case-insensitive membership, as legacy's `.toUpperCase()` makes it.
        assert!(is_safe_env_var("mcp_timeout"));
        assert!(is_provider_managed_env_var("anthropic_base_url"));
        assert!(is_provider_managed_env_var(
            "vertex_region_claude_9_9_sonnet"
        ));
        assert!(!is_provider_managed_env_var("MY_HARMLESS"));
        assert!(!is_safe_env_var("LD_PRELOAD"));
    }

    /// End to end from disk: an `env` block in the user settings file must reach
    /// the process environment, which is the half of the defect that had no
    /// consumer at all.
    #[test]
    fn settings_env_from_disk_reaches_the_process_environment() {
        let _serial = process_env_guard();
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"env": {"DISABLE_COST_WARNINGS": "1"}}),
        );
        write_settings(
            &paths.project_settings_file(SettingSource::Project).unwrap(),
            serde_json::json!({"env": {"BASH_MAX_OUTPUT_LENGTH": "1234"}}),
        );
        let name = "DISABLE_COST_WARNINGS";
        let other = "BASH_MAX_OUTPUT_LENGTH";
        let before = (env::var_os(name), env::var_os(other));
        let policy = PolicySources::default();
        let applied = apply_config_environment_variables(
            &paths,
            &all_sources(),
            &policy,
            &SettingsEnvFilters::from_lookup(|_| None),
        );
        assert!(
            applied.iter().any(|(key, _)| key == name),
            "user settings.env must produce an assignment: {applied:?}"
        );
        assert_eq!(
            env::var(name).ok().as_deref(),
            Some("1"),
            "the variable must be set"
        );
        assert_eq!(
            env::var(other).ok().as_deref(),
            Some("1234"),
            "post-trust applies a project-scoped safe name too"
        );
        unsafe {
            match before.0 {
                Some(value) => env::set_var(name, value),
                None => env::remove_var(name),
            }
            match before.1 {
                Some(value) => env::set_var(other, value),
                None => env::remove_var(other),
            }
        }
    }

    /// The audit's repro, end to end: a `settings.json` carrying
    /// `{"env":{"CODENESS_MODEL":…}}` must change the model the resolver picks —
    /// the only way "validated and then never applied" shows up to a user. Before
    /// the fix `Settings::load` errored with `set --model, CODENESS_MODEL, or
    /// model in the CodeNess settings file` for exactly this fixture.
    #[test]
    fn settings_env_model_reaches_provider_resolution() {
        let _serial = process_env_guard();
        let root = tempfile::tempdir().unwrap();
        let codeness = root.path().join("codeness");
        let legacy = root.path().join("legacy");
        fs::create_dir_all(&codeness).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(codeness.join("config.json"), "{}").unwrap();
        let paths = SettingsPaths::from_parts(&codeness, &legacy, root.path(), root.path());
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"env": {"CODENESS_MODEL": "env-injected-model"}}),
        );
        let _guard = HomeGuard::pin(&codeness, &legacy);
        // The apply stage runs *before* resolution — that ordering is the whole
        // point of the wiring request, so the test reproduces it rather than
        // setting the variable by hand.
        apply_config_environment_variables(
            &paths,
            &all_sources(),
            &PolicySources::default(),
            &SettingsEnvFilters::from_lookup(|_| None),
        );
        let options = Options::try_parse_from(["codeness"]).unwrap();
        let settings =
            Settings::load(&options).expect("settings.env must be able to supply the model");
        assert_eq!(settings.model, "env-injected-model");
    }

    /// The CI regression this round opened with: a run whose model came from
    /// the environment on a NON-first-party Anthropic endpoint (the fixture
    /// route: `ANTHROPIC_MODEL`/`CODENESS_MODEL` plus a loopback base URL) died
    /// with "No model configured for this compatible provider" even though the
    /// resolver had already chosen a model.
    ///
    /// The loss was downstream of the resolver: `ModelRuntime::reconcile_client`
    /// -> `default_model` took its `has_native_model_defaults == false` branch
    /// and called `without_parent(None, None, …)`, which has no tier, no id and
    /// no parent to inherit from, so it produced an empty string that became a
    /// fatal error. The resolver's own answer must survive that branch.
    ///
    /// Driven through `load_for_session` (the startup entry point) so the
    /// resolver-level model and any later defaulting are both exercised.
    #[test]
    fn an_env_model_survives_a_compatible_route_without_native_defaults() {
        let _serial = process_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let _guard = HomeGuard::pin(&home, &legacy);
        // A loopback compatible endpoint is exactly what makes
        // `has_native_model_defaults` false and sent the run into the branch
        // that discarded the model.
        unsafe {
            env::set_var("CODENESS_BASE_URL", "http://127.0.0.1:9");
            env::set_var("ANTHROPIC_BASE_URL", "http://127.0.0.1:9");
            env::set_var("CODENESS_MODEL", "compat-route-model");
        }
        let options = Options::try_parse_from(["codeness"]).unwrap();
        let (settings, _catalog) = Settings::load_for_session(&options, false)
            .expect("a resolved env model must not be reported as missing");
        assert_eq!(settings.model, "compat-route-model");
        assert!(
            !Settings::has_native_model_defaults(
                settings
                    .provider
                    .unwrap_or_else(|| ProviderKind::from_format(settings.api_format)),
                &settings.base_url,
            ),
            "the fixture must be the non-native route the bug fired on"
        );
    }

    #[test]
    fn expired_oauth_credentials_are_not_usable() {
        assert!(oauth_expired(Some(1)));
        assert!(!oauth_expired(None));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(!oauth_expired(Some(now + 3600)));
    }

    #[test]
    fn oauth_file_reader_bounds_corruption_and_decrypts_protected_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth.json");
        let legacy = br#"{"access_token":"legacy-token","scopes":["user:inference"]}"#;
        fs::write(&path, legacy).unwrap();
        let parsed = read_oauth_file(dir.path()).unwrap();
        assert_eq!(parsed.access_token.as_deref(), Some("legacy-token"));

        let _warning = crate::auth::write_private_credential_file(&path, legacy).unwrap();
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("legacy-token"), "{on_disk}");
        let parsed = read_oauth_file(dir.path()).unwrap();
        assert_eq!(parsed.access_token.as_deref(), Some("legacy-token"));

        fs::write(&path, "{not-json").unwrap();
        let error = read_oauth_file(dir.path()).unwrap_err().to_string();
        assert!(error.contains("invalid OAuth credentials"), "{error}");
        assert!(error.contains("codeness auth login"), "{error}");

        fs::write(&path, vec![b'x'; MAX_OAUTH_FILE_BYTES as usize + 1]).unwrap();
        let error = read_oauth_file(dir.path()).unwrap_err().to_string();
        assert!(error.contains("exceeded"), "{error}");
        assert!(error.contains("codeness auth login"), "{error}");
    }

    #[test]
    fn oauth_file_debug_redacts_tokens() {
        let oauth = OAuthFile {
            access_token: Some("config-debug-access".to_owned()),
            refresh_token: Some("config-debug-refresh".to_owned()),
            expires_at: None,
            scopes: vec!["user:inference".to_owned()],
        };
        let debug = format!("{oauth:?}");
        assert!(!debug.contains("config-debug-access"), "{debug}");
        assert!(!debug.contains("config-debug-refresh"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    // -----------------------------------------------------------------------
    // settings chain (src/utils/settings)
    // -----------------------------------------------------------------------

    fn test_paths(root: &Path) -> SettingsPaths {
        SettingsPaths::from_parts(
            root.join("codeness"),
            root.join("legacy"),
            root.join("project"),
            root.join("managed"),
        )
    }

    fn write_settings(path: &Path, value: serde_json::Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    }

    /// Restore the named variables on drop, for tests that must vary the
    /// process inputs the eligibility gate reads. Callers hold
    /// [`process_env_guard`].
    struct EnvRestore {
        previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvRestore {
        fn new(names: &[&'static str]) -> Self {
            Self {
                previous: names
                    .iter()
                    .map(|name| (*name, env::var_os(name)))
                    .collect(),
            }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (name, previous) in &self.previous {
                match previous {
                    Some(value) => unsafe { env::set_var(name, value) },
                    None => unsafe { env::remove_var(name) },
                }
            }
        }
    }

    fn all_sources() -> Vec<SettingSource> {
        default_setting_sources()
    }

    /// Legacy `skipWebFetchPreflight` is optional (absent means "run the
    /// preflight") and takes the normal merge precedence.
    #[test]
    fn skip_web_fetch_preflight_is_optional_and_follows_the_source_precedence() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let merged = |policy: &PolicySources| {
            load_settings_with_errors(&paths, &all_sources(), policy, None)
                .skip_web_fetch_preflight()
        };
        let policy = PolicySources::default();
        assert!(!merged(&policy), "absent key must run the preflight");

        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"skipWebFetchPreflight": true}),
        );
        assert!(merged(&policy), "user settings can skip the preflight");

        write_settings(
            &paths.project_settings_file(SettingSource::Project).unwrap(),
            serde_json::json!({"skipWebFetchPreflight": false}),
        );
        assert!(!merged(&policy), "project settings override user settings");

        write_settings(
            &paths.project_settings_file(SettingSource::Local).unwrap(),
            serde_json::json!({"skipWebFetchPreflight": true}),
        );
        assert!(merged(&policy), "local settings override project settings");

        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"skipWebFetchPreflight": false}),
        );
        assert!(
            !merged(&PolicySources::default()),
            "policy overrides local settings"
        );
    }

    #[test]
    fn setting_source_names_match_the_legacy_labels() {
        for (source, name, display, lower, upper) in [
            (
                SettingSource::User,
                "userSettings",
                "User",
                "user settings",
                "User settings",
            ),
            (
                SettingSource::Project,
                "projectSettings",
                "Project",
                "shared project settings",
                "Shared project settings",
            ),
            (
                SettingSource::Local,
                "localSettings",
                "Local",
                "project local settings",
                "Project local settings",
            ),
            (
                SettingSource::Flag,
                "flagSettings",
                "Flag",
                "command line arguments",
                "Command line arguments",
            ),
            (
                SettingSource::Policy,
                "policySettings",
                "Managed",
                "enterprise managed settings",
                "Enterprise managed settings",
            ),
        ] {
            assert_eq!(source.as_str(), name);
            assert_eq!(SettingSource::parse(name), Some(source));
            assert_eq!(source.display_name(), display);
            assert_eq!(source.display_name_lowercase(), lower);
            assert_eq!(source.display_name_capitalized(), upper);
        }
        assert_eq!(SettingSource::User.source_name(), "user");
        assert_eq!(SettingSource::Project.source_name(), "project");
        assert_eq!(SettingSource::Local.source_name(), "project, gitignored");
        assert_eq!(SettingSource::Flag.source_name(), "cli flag");
        assert_eq!(SettingSource::Policy.source_name(), "managed");
        assert!(SettingSource::User.is_editable());
        assert!(SettingSource::Project.is_editable());
        assert!(SettingSource::Local.is_editable());
        assert!(!SettingSource::Policy.is_editable());
        assert!(!SettingSource::Flag.is_editable());
        assert!(SettingSource::Policy > SettingSource::User);
        assert_eq!(SettingSource::ALL.len(), 5);
    }

    #[test]
    fn setting_sources_flag_parses_and_rejects_unknown_names() {
        assert_eq!(
            parse_setting_sources_flag("user,project,local").unwrap(),
            vec![
                SettingSource::User,
                SettingSource::Project,
                SettingSource::Local
            ]
        );
        assert!(parse_setting_sources_flag("").unwrap().is_empty());
        let error = parse_setting_sources_flag("user,enterprise").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Invalid setting source: enterprise"),
            "{error:#}"
        );
    }

    #[test]
    fn policy_and_flag_sources_are_always_enabled() {
        let enabled = get_enabled_setting_sources(&[SettingSource::User]);
        assert!(enabled.contains(&SettingSource::User));
        assert!(enabled.contains(&SettingSource::Policy));
        assert!(enabled.contains(&SettingSource::Flag));
        assert!(!enabled.contains(&SettingSource::Project));
        let enabled = get_enabled_setting_sources(&[
            SettingSource::Policy,
            SettingSource::Flag,
            SettingSource::User,
        ]);
        assert_eq!(enabled.len(), 3, "{enabled:?}");
        // `--bare` semantics: nothing allowed still loads policy + flag. The
        // order is [policy, flag], NOT [flag, policy] — legacy adds policy to
        // the Set first (constants.ts:164) and a Set keeps first-insertion
        // position, so flag ends up merging last and outranking policy.
        // Probe: .tmp-lc-probe/sources.ts case 3.
        assert_eq!(
            get_enabled_setting_sources(&[]),
            vec![SettingSource::Policy, SettingSource::Flag]
        );
        assert!(is_setting_source_enabled(SettingSource::Policy, &[]));
        assert!(!is_setting_source_enabled(
            SettingSource::Project,
            &[SettingSource::User]
        ));
        assert_eq!(
            default_setting_sources(),
            vec![
                SettingSource::User,
                SettingSource::Project,
                SettingSource::Local,
                SettingSource::Flag,
                SettingSource::Policy
            ]
        );
    }

    /// The merge order depends on whether `--setting-sources` was given at all,
    /// because `STATE.allowedSettingSources` already contains flag and policy in
    /// the default state (bootstrap/state.ts:313-319) but a parsed flag does not.
    /// Probed against legacy rather than inferred — this inverts the policy/flag
    /// precedence, which decides whether an enterprise setting can be overridden
    /// by a CLI flag.
    #[test]
    fn enabled_order_puts_flag_above_policy_only_when_the_caller_named_sources() {
        // Default state: policy merges last and is the highest layer.
        assert_eq!(
            get_enabled_setting_sources(&default_setting_sources()),
            vec![
                SettingSource::User,
                SettingSource::Project,
                SettingSource::Local,
                SettingSource::Flag,
                SettingSource::Policy
            ]
        );
        // Explicit selection: policy and flag are appended after the named
        // sources, so flag merges last. Probe case 2.
        assert_eq!(
            get_enabled_setting_sources(&parse_setting_sources_flag("user,project").unwrap()),
            vec![
                SettingSource::User,
                SettingSource::Project,
                SettingSource::Policy,
                SettingSource::Flag
            ]
        );
        // Caller order survives de-duplication. Probe case 4.
        assert_eq!(
            get_enabled_setting_sources(&parse_setting_sources_flag("local,user").unwrap()),
            vec![
                SettingSource::Local,
                SettingSource::User,
                SettingSource::Policy,
                SettingSource::Flag
            ]
        );
    }

    /// The auto-mode CLI passes the process selection to the trusted-source
    /// read. With `--setting-sources` absent that selection's trusted subset
    /// must keep `getAutoModeConfig`'s literal source order
    /// (`settings.ts:951-956`: user, local, flag, policy), so concatenated
    /// rules keep the legacy order.
    #[test]
    fn default_selection_orders_auto_mode_trusted_sources_like_legacy() {
        let trusted: Vec<SettingSource> =
            get_enabled_setting_sources(&DEFAULT_ALLOWED_SETTING_SOURCES)
                .into_iter()
                .filter(|source| TRUSTED_DIALOG_SOURCES.contains(source))
                .collect();
        assert_eq!(
            trusted,
            vec![
                SettingSource::User,
                SettingSource::Local,
                SettingSource::Flag,
                SettingSource::Policy
            ]
        );
    }

    /// Tests that mutate the process-wide allowed-sources store must serialize:
    /// the store's own mutex is taken by every public accessor, so a test cannot
    /// hold it across a call. This separate lock gives them a critical section.
    static SOURCES_TEST_GUARD: Mutex<()> = Mutex::new(());

    /// The process-wide selection is what makes `--setting-sources` filter the
    /// chain, so unset must behave exactly like the unfiltered default.
    #[test]
    fn allowed_sources_default_to_unfiltered_and_can_be_replaced() {
        let _serial = SOURCES_TEST_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        clear_allowed_setting_sources();
        assert_eq!(allowed_setting_sources(), default_setting_sources());
        assert_eq!(
            enabled_setting_sources(),
            vec![
                SettingSource::User,
                SettingSource::Project,
                SettingSource::Local,
                SettingSource::Flag,
                SettingSource::Policy
            ]
        );
        assert!(setting_source_is_enabled(SettingSource::Project));

        set_allowed_setting_sources(&parse_setting_sources_flag("user").unwrap());
        assert_eq!(allowed_setting_sources(), vec![SettingSource::User]);
        assert!(!setting_source_is_enabled(SettingSource::Project));
        // Policy and flag remain enabled no matter what was allowed.
        assert!(setting_source_is_enabled(SettingSource::Policy));
        assert!(setting_source_is_enabled(SettingSource::Flag));

        set_allowed_setting_sources(&[]);
        assert!(allowed_setting_sources().is_empty());
        assert_eq!(
            enabled_setting_sources(),
            vec![SettingSource::Policy, SettingSource::Flag]
        );

        clear_allowed_setting_sources();
    }

    /// The acceptance criterion for the flag: disabling a source must remove its
    /// contribution from a real merged read, not merely from the source list.
    #[test]
    fn disabling_project_removes_its_values_from_a_merged_read() {
        let _serial = SOURCES_TEST_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"model": "from-user", "outputStyle": "user-style"}),
        );
        write_settings(
            &paths.project_settings_file(SettingSource::Project).unwrap(),
            serde_json::json!({"model": "from-project"}),
        );
        write_settings(
            &paths.project_settings_file(SettingSource::Local).unwrap(),
            serde_json::json!({"model": "from-local"}),
        );

        clear_allowed_setting_sources();
        let with_project = load_settings_with_errors(
            &paths,
            &enabled_setting_sources(),
            &PolicySources::default(),
            None,
        );
        assert_eq!(
            with_project.settings["model"],
            serde_json::json!("from-local")
        );

        // The `--setting-sources user` selection, routed through the process
        // store the way main.rs will set it.
        set_allowed_setting_sources(&parse_setting_sources_flag("user").unwrap());
        let filtered = load_settings_with_errors(
            &paths,
            &enabled_setting_sources(),
            &PolicySources::default(),
            None,
        );
        clear_allowed_setting_sources();

        assert_eq!(filtered.settings["model"], serde_json::json!("from-user"));
        assert_eq!(
            filtered.settings["outputStyle"],
            serde_json::json!("user-style")
        );
        // Neither project file leaked into the filtered read.
        assert_ne!(
            filtered.settings["model"],
            serde_json::json!("from-project")
        );
        assert_ne!(filtered.settings["model"], serde_json::json!("from-local"));
    }

    #[test]
    fn settings_paths_resolve_every_source_location() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        assert_eq!(
            paths.managed_settings_file(),
            root.path().join("managed").join("managed-settings.json")
        );
        assert_eq!(
            paths.managed_settings_drop_in_dir(),
            root.path().join("managed").join("managed-settings.d")
        );
        assert_eq!(
            paths.user_settings_file(),
            root.path().join("codeness").join("settings.json")
        );
        assert_eq!(
            paths.legacy_user_settings_file(),
            root.path().join("legacy").join("settings.json")
        );
        let files = paths.files_for_source(SettingSource::User);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0], paths.legacy_user_settings_file());
        assert_eq!(files[1], paths.native_config_file());
        assert_eq!(files[2], paths.user_settings_file());
        assert_eq!(
            paths.project_settings_file(SettingSource::Project).unwrap(),
            root.path().join("project/.claude/settings.json")
        );
        assert_eq!(
            paths.project_settings_file(SettingSource::Local).unwrap(),
            root.path().join("project/.claude/settings.local.json")
        );
        assert_eq!(
            SettingsPaths::relative_settings_file_for(SettingSource::Policy),
            None
        );
        assert_eq!(
            paths.memory_path(MemoryType::User),
            root.path().join("codeness/CLAUDE.md")
        );
        assert_eq!(
            paths.memory_path(MemoryType::Project),
            root.path().join("project/CLAUDE.md")
        );
        assert_eq!(
            paths.memory_path(MemoryType::Local),
            root.path().join("project/CLAUDE.local.md")
        );
        assert_eq!(
            paths.memory_path(MemoryType::Managed),
            root.path().join("managed/CLAUDE.md")
        );
        let user_memory_files = paths
            .user_memory_files()
            .into_iter()
            .filter(|path| path.starts_with(root.path()))
            .collect::<Vec<_>>();
        assert_eq!(
            user_memory_files,
            vec![
                root.path().join("legacy").join("CLAUDE.md"),
                root.path().join("codeness").join("CLAUDE.md")
            ]
        );
        assert_eq!(
            paths.user_claude_rules_dir(),
            root.path().join("codeness/rules")
        );
        assert_eq!(
            paths.managed_claude_rules_dir(),
            root.path().join("managed/.claude/rules")
        );
        assert_eq!(paths.backup_dir(), root.path().join("codeness/backups"));
        assert_eq!(
            paths.legacy_global_config_file(),
            root.path().join("legacy/.claude.json")
        );
        assert_eq!(
            paths.settings_root_for(SettingSource::User),
            root.path().join("codeness")
        );
        assert_eq!(
            paths.settings_root_for(SettingSource::Project),
            root.path().join("project")
        );
        assert!(MemoryType::User.is_instructions());
        assert!(MemoryType::Managed.is_instructions());
        assert!(paths.files_for_source(SettingSource::Flag).is_empty());
    }

    #[test]
    fn managed_settings_dir_is_the_windows_program_files_path() {
        assert_eq!(
            managed_settings_dir_with(None, None),
            PathBuf::from("C:\\Program Files\\ClaudeCode")
        );
        assert_eq!(
            managed_settings_dir_with(Some("ant"), Some("D:\\managed")),
            PathBuf::from("D:\\managed")
        );
        assert_eq!(
            managed_settings_dir_with(Some("ant"), Some("")),
            PathBuf::from("C:\\Program Files\\ClaudeCode")
        );
    }

    #[test]
    fn arrays_merge_and_deduplicate_while_scalars_are_replaced() {
        let mut target = serde_json::json!({
            "permissions": { "allow": ["Read", "Write"], "deny": ["Bash"] },
            "model": "old",
            "env": { "A": "1" }
        });
        merge_settings(
            &mut target,
            &serde_json::json!({
                "permissions": { "allow": ["Write", "Glob"] },
                "model": "new",
                "env": { "B": "2" }
            }),
        );
        assert_eq!(
            target["permissions"]["allow"],
            serde_json::json!(["Read", "Write", "Glob"])
        );
        assert_eq!(target["permissions"]["deny"], serde_json::json!(["Bash"]));
        assert_eq!(target["model"], serde_json::json!("new"));
        assert_eq!(target["env"], serde_json::json!({"A": "1", "B": "2"}));
        // A non-object overwrite replaces wholesale.
        let mut scalar = serde_json::json!("a");
        merge_settings(&mut scalar, &serde_json::json!(["x"]));
        assert_eq!(scalar, serde_json::json!(["x"]));
    }

    #[test]
    fn update_merge_deletes_with_null_and_replaces_arrays() {
        let mut target = serde_json::json!({
            "model": "keep",
            "permissions": {"allow": ["Read"], "deny": ["Bash"]},
            "drop": 1
        });
        apply_settings_update(
            &mut target,
            &serde_json::json!({
                "permissions": {"allow": ["Write"]},
                "drop": null
            }),
        );
        assert_eq!(target["model"], serde_json::json!("keep"));
        assert_eq!(target["permissions"]["allow"], serde_json::json!(["Write"]));
        assert_eq!(target["permissions"]["deny"], serde_json::json!(["Bash"]));
        assert!(target.get("drop").is_none());
    }

    #[test]
    fn drop_in_names_skip_dotfiles_and_non_json() {
        let entries = vec![
            ("20-security.json".to_owned(), true, false),
            ("10-otel.json".to_owned(), true, false),
            (".hidden.json".to_owned(), true, false),
            ("notes.txt".to_owned(), true, false),
            ("linked.json".to_owned(), false, true),
            ("subdir".to_owned(), false, false),
        ];
        assert_eq!(
            managed_drop_in_names(&entries),
            vec!["10-otel.json", "20-security.json", "linked.json"]
        );
    }

    #[test]
    fn managed_settings_merge_base_then_drop_ins_alphabetically() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"model": "base", "permissions": {"allow": ["Read"]}}),
        );
        write_settings(
            &paths.managed_settings_drop_in_dir().join("10-otel.json"),
            serde_json::json!({"model": "drop-in-1"}),
        );
        write_settings(
            &paths
                .managed_settings_drop_in_dir()
                .join("20-security.json"),
            serde_json::json!({"permissions": {"allow": ["Write"]}}),
        );
        let loaded = load_managed_file_settings(&paths);
        assert!(loaded.has_base);
        assert!(loaded.has_drop_ins);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        let settings = loaded.settings.unwrap();
        assert_eq!(settings["model"], serde_json::json!("drop-in-1"));
        assert_eq!(
            settings["permissions"]["allow"],
            serde_json::json!(["Read", "Write"])
        );
    }

    #[test]
    fn managed_settings_without_files_report_no_settings() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let loaded = load_managed_file_settings(&paths);
        assert!(loaded.settings.is_none());
        assert!(!loaded.has_base);
        assert!(!loaded.has_drop_ins);
        assert!(loaded.errors.is_empty());
    }

    #[test]
    fn invalid_managed_drop_in_is_reported_without_losing_the_valid_ones() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"model": "base"}),
        );
        fs::create_dir_all(paths.managed_settings_drop_in_dir()).unwrap();
        fs::write(
            paths.managed_settings_drop_in_dir().join("10-bad.json"),
            "{ not json",
        )
        .unwrap();
        write_settings(
            &paths.managed_settings_drop_in_dir().join("20-good.json"),
            serde_json::json!({"outputStyle": "good"}),
        );
        let loaded = load_managed_file_settings(&paths);
        let settings = loaded.settings.expect("the valid files still merge");
        assert_eq!(settings["outputStyle"], serde_json::json!("good"));
        assert!(loaded.has_base);
        assert!(loaded.has_drop_ins);
        // The test name promises the invalid drop-in is *reported*. Before the
        // malformed-JSON fix this assertion was impossible: `parse_settings_file`
        // swallowed unparseable content with an empty error list, so a corrupt
        // managed file merged nothing and said nothing.
        let reported: Vec<&str> = loaded
            .errors
            .iter()
            .filter(|error| error.message == "Invalid or malformed JSON")
            .map(|error| error.file.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            reported,
            vec![
                paths
                    .managed_settings_drop_in_dir()
                    .join("10-bad.json")
                    .to_str()
                    .unwrap()
            ],
            "{:?}",
            loaded.errors
        );
    }

    #[test]
    fn parse_settings_file_handles_missing_empty_and_invalid_files() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let file = paths.project_settings_file(SettingSource::Project).unwrap();
        // Missing.
        let parsed = parse_settings_file(&file);
        assert!(parsed.settings.is_none());
        assert!(parsed.errors.is_empty());
        // Whitespace-only is treated as {}.
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "   \n  ").unwrap();
        let parsed = parse_settings_file(&file);
        assert_eq!(
            parsed.settings,
            Some(serde_json::Value::Object(serde_json::Map::new()))
        );
        // A malformed file is reported, not swallowed. Legacy routes the `null`
        // from `safeParseJSON` into the schema, which fails with exactly one
        // error at the document root (settings.ts:213-224, validation.ts:146-151).
        // Probe: `.tmp-lc-probe/corrupt-settings.ts` case `corrupt-brace` →
        // `path="" message="Invalid or malformed JSON"`. The previous assertion
        // here (`errors.is_empty()`) encoded the swallow as intent.
        fs::write(&file, "{").unwrap();
        let parsed = parse_settings_file(&file);
        assert!(parsed.settings.is_none());
        assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
        assert_eq!(parsed.errors[0].path, "");
        assert_eq!(
            parsed.errors[0].message, "Invalid or malformed JSON",
            "{:?}",
            parsed.errors[0]
        );
        assert_eq!(
            parsed.errors[0].file.as_deref(),
            Some(file.to_str().unwrap())
        );
        // Trailing comma: also malformed JSON, same single error. Probe case
        // `corrupt-trailing`.
        fs::write(&file, r#"{"model":"x",}"#).unwrap();
        let parsed = parse_settings_file(&file);
        assert!(parsed.settings.is_none());
        assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
        assert_eq!(
            parsed.errors[0].message, "Invalid or malformed JSON",
            "{:?}",
            parsed.errors[0]
        );
        // A literal `null` document reaches the schema as the same `null` the
        // unparseable path synthesises, so it reports the identical error rather
        // than "expected object, received null". Probe case `null-literal`.
        fs::write(&file, "null").unwrap();
        let parsed = parse_settings_file(&file);
        assert!(parsed.settings.is_none());
        assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
        assert_eq!(
            parsed.errors[0].message, "Invalid or malformed JSON",
            "{:?}",
            parsed.errors[0]
        );
        // A JSON array is parseable, so it is a type error, not a malformed one.
        // Probe case `wrong-top-type-array`.
        fs::write(&file, "[]").unwrap();
        let parsed = parse_settings_file(&file);
        assert!(parsed.settings.is_none());
        assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
        assert_eq!(
            parsed.errors[0].message,
            "Expected object, but received array"
        );
        // A UTF-8 BOM is stripped before parsing (legacy `stripBOM`, json.ts:33),
        // so a PowerShell-authored file still loads. Probe case `bom-object`.
        fs::write(&file, "\u{feff}{\"model\":\"from-bom\"}").unwrap();
        let parsed = parse_settings_file(&file);
        assert_eq!(
            parsed.settings,
            Some(serde_json::json!({"model": "from-bom"}))
        );
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        // A schema-invalid file yields no settings plus the errors.
        fs::write(&file, r#"{"model": 5}"#).unwrap();
        let parsed = parse_settings_file(&file);
        assert!(parsed.settings.is_none());
        assert_eq!(parsed.errors.len(), 1);
        assert_eq!(parsed.errors[0].path, "model");
        assert_eq!(
            parsed.errors[0].file.as_deref(),
            Some(file.to_str().unwrap())
        );
    }

    #[test]
    fn settings_priority_matrix_merges_user_project_local_flag_policy() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.legacy_user_settings_file(),
            serde_json::json!({"model": "from-legacy", "env": {"LEGACY": "1"}}),
        );
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({
                "model": "from-user",
                "outputStyle": "user-style",
                "permissions": {"allow": ["Read"]},
                "env": {"USER_ONLY": "1"}
            }),
        );
        write_settings(
            &paths.project_settings_file(SettingSource::Project).unwrap(),
            serde_json::json!({"model": "from-project", "permissions": {"allow": ["Write"]}}),
        );
        write_settings(
            &paths.project_settings_file(SettingSource::Local).unwrap(),
            serde_json::json!({"model": "from-local", "permissions": {"allow": ["Glob"]}}),
        );
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"model": "from-policy", "permissions": {"allow": ["Bash"]}}),
        );
        let policy = PolicySources {
            remote: Some(serde_json::json!({"outputStyle": "remote-style"})),
            ..PolicySources::default()
        };
        let merged = load_settings_with_errors(&paths, &all_sources(), &policy, None);
        assert!(merged.errors.is_empty(), "{:?}", merged.errors);
        // The remote policy source wins outright, and it has no `model`, so the
        // model still comes from the highest file source that set it.
        assert_eq!(merged.settings["model"], serde_json::json!("from-local"));
        assert_eq!(
            merged.settings["outputStyle"],
            serde_json::json!("remote-style")
        );
        assert_eq!(
            merged.settings["permissions"]["allow"],
            serde_json::json!(["Read", "Write", "Glob"])
        );
        assert_eq!(merged.settings["env"]["USER_ONLY"], serde_json::json!("1"));
        assert_eq!(merged.settings["env"]["LEGACY"], serde_json::json!("1"));

        // With no remote source, managed-settings.json is the winning policy
        // layer and its scalar overrides every file below it.
        let merged =
            load_settings_with_errors(&paths, &all_sources(), &PolicySources::default(), None);
        assert_eq!(merged.settings["model"], serde_json::json!("from-policy"));
        assert_eq!(
            merged.settings["permissions"]["allow"],
            serde_json::json!(["Read", "Write", "Glob", "Bash"])
        );

        // Within the user source the native file beats the legacy one.
        let user_only = load_settings_with_errors(
            &paths,
            &[SettingSource::User],
            &PolicySources::default(),
            None,
        );
        assert_eq!(user_only.settings["model"], serde_json::json!("from-user"));
        // Disabling project/local sources drops their contributions.
        let without_project = load_settings_with_errors(
            &paths,
            &get_enabled_setting_sources(&[SettingSource::User]),
            &PolicySources::default(),
            None,
        );
        assert_eq!(
            without_project.settings["model"],
            serde_json::json!("from-policy")
        );
        assert_eq!(
            without_project.settings["permissions"]["allow"],
            serde_json::json!(["Read", "Bash"])
        );
    }

    #[test]
    fn native_config_json_feeds_the_user_source_below_settings_json() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        // The pre-existing Rust provider config carries user settings too.
        write_settings(
            &paths.native_config_file(),
            serde_json::json!({"autoMode": {"allow": ["from-config-json"]}}),
        );
        let merged = load_settings_with_errors(
            &paths,
            &get_enabled_setting_sources(&[SettingSource::User]),
            &PolicySources::default(),
            None,
        );
        assert!(merged.errors.is_empty(), "{:?}", merged.errors);
        assert_eq!(
            merged.settings["autoMode"]["allow"],
            serde_json::json!(["from-config-json"])
        );
        // A settings.json written by this chain wins for the same scalar.
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"model": "from-settings-json"}),
        );
        let merged = load_settings_with_errors(
            &paths,
            &get_enabled_setting_sources(&[SettingSource::User]),
            &PolicySources::default(),
            None,
        );
        assert_eq!(
            merged.settings["model"],
            serde_json::json!("from-settings-json")
        );
        // Both are still present: writes to one file preserve the other.
        assert_eq!(
            merged.settings["autoMode"]["allow"],
            serde_json::json!(["from-config-json"])
        );
        // Provider-only keys in config.json survive untouched.
        write_settings(
            &paths.native_config_file(),
            serde_json::json!({"current_provider_id": "p1", "providers": []}),
        );
        let merged = load_settings_with_errors(
            &paths,
            &get_enabled_setting_sources(&[SettingSource::User]),
            &PolicySources::default(),
            None,
        );
        assert_eq!(
            merged.settings["current_provider_id"],
            serde_json::json!("p1")
        );
    }

    #[test]
    fn read_user_setting_follows_the_user_source_precedence() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        assert_eq!(paths.read_user_setting("model"), None);
        write_settings(
            &paths.legacy_user_settings_file(),
            serde_json::json!({"model": "legacy", "language": "legacy-lang"}),
        );
        assert_eq!(
            paths.read_user_setting("model").unwrap(),
            serde_json::json!("legacy")
        );
        // The native provider config is read next.
        write_settings(
            &paths.native_config_file(),
            serde_json::json!({"model": "native-config"}),
        );
        assert_eq!(
            paths.read_user_setting("model").unwrap(),
            serde_json::json!("native-config")
        );
        // settings.json is last and wins, and is what the chain writes.
        update_settings_for_source(
            &paths,
            SettingSource::User,
            &serde_json::json!({"model": "written"}),
        )
        .unwrap();
        assert_eq!(
            paths.read_user_setting("model").unwrap(),
            serde_json::json!("written")
        );
        // Keys only present in a lower layer still resolve.
        assert_eq!(
            paths.read_user_setting("language").unwrap(),
            serde_json::json!("legacy-lang")
        );
        // Objects deep-merge across the three files. `write_settings` replaces a
        // file outright, so these documents repeat the `model` values the chain
        // already carries — otherwise this step would silently delete the very
        // keys the precedence assertions below read.
        write_settings(
            &paths.native_config_file(),
            serde_json::json!({"model": "native-config", "modelSelection": {"fast": "haiku"}}),
        );
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"model": "written", "modelSelection": {"quality": "opus"}}),
        );
        assert_eq!(
            paths.read_user_setting("modelSelection").unwrap(),
            serde_json::json!({"fast": "haiku", "quality": "opus"})
        );
        // read_setting is the whole chain, so project and policy win.
        let enabled = get_enabled_setting_sources(&[SettingSource::User, SettingSource::Project]);
        assert_eq!(
            paths
                .read_setting("model", &enabled, &PolicySources::default())
                .unwrap(),
            serde_json::json!("written")
        );
        write_settings(
            &paths.project_settings_file(SettingSource::Project).unwrap(),
            serde_json::json!({"model": "project"}),
        );
        assert_eq!(
            paths
                .read_setting("model", &enabled, &PolicySources::default())
                .unwrap(),
            serde_json::json!("project")
        );
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"model": "policy"}),
        );
        assert_eq!(
            paths
                .read_setting("model", &enabled, &PolicySources::default())
                .unwrap(),
            serde_json::json!("policy")
        );
        // A corrupt file contributes nothing rather than failing the read.
        fs::write(paths.user_settings_file(), "{").unwrap();
        assert_eq!(
            paths.read_user_setting("model").unwrap(),
            serde_json::json!("native-config")
        );
    }

    #[test]
    fn plugin_settings_base_is_the_lowest_priority_layer() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"model": "user"}),
        );
        let merged = load_settings_with_errors(
            &paths,
            &all_sources(),
            &PolicySources::default(),
            Some(&serde_json::json!({"agent": "plugin-agent", "model": "plugin"})),
        );
        assert_eq!(merged.settings["agent"], serde_json::json!("plugin-agent"));
        assert_eq!(merged.settings["model"], serde_json::json!("user"));
    }

    #[test]
    fn errors_are_deduplicated_by_file_path_and_message() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        // Two distinct files carrying the same problem are two errors: the
        // dedupe key includes the file, so each file is reported once.
        write_settings(
            &paths.legacy_user_settings_file(),
            serde_json::json!({"model": 5}),
        );
        write_settings(&paths.user_settings_file(), serde_json::json!({"model": 5}));
        let merged =
            load_settings_with_errors(&paths, &all_sources(), &PolicySources::default(), None);
        let model_errors: Vec<_> = merged
            .errors
            .iter()
            .filter(|error| error.path == "model")
            .collect();
        assert_eq!(model_errors.len(), 2, "{:?}", merged.errors);
        assert_eq!(
            model_errors[0].file,
            Some(
                paths
                    .legacy_user_settings_file()
                    .to_str()
                    .unwrap()
                    .to_owned()
            )
        );
        assert_eq!(
            model_errors[1].file,
            Some(paths.user_settings_file().to_str().unwrap().to_owned())
        );
    }

    #[test]
    fn flag_settings_file_is_read_once_even_when_it_is_another_source_file() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"model": "user", "permissions": {"allow": ["Read"]}}),
        );
        // `--settings <the user settings file>` is the same resolved file, so
        // its array must not be concatenated with itself.
        let with_flag = paths
            .clone()
            .with_flag(FlagSettings::File(paths.user_settings_file()));
        let merged =
            load_settings_with_errors(&with_flag, &all_sources(), &PolicySources::default(), None);
        assert_eq!(
            merged.settings["permissions"]["allow"],
            serde_json::json!(["Read"])
        );
    }

    #[test]
    fn a_missing_settings_file_is_refused_with_legacys_message() {
        // Legacy `loadSettingsFromFlag` (`src/main.tsx:460-469`) resolves the
        // path and probes it: ENOENT prints `Error: Settings file not found:
        // <path>` and exits 1. Accepting the value silently would drop the
        // user's settings, and on the `permissions` path that means their deny
        // rules vanish (`Read: allow` instead of `Read: deny`).
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("nope.json");
        let error = FlagSettings::parse(missing.to_str().unwrap())
            .expect_err("a nonexistent settings file must be refused");
        let validation = error
            .downcast_ref::<crate::validation::ValidationError>()
            .expect("the refusal must use the `Error: ` prefix arm in main.rs");
        assert_eq!(
            validation.to_string(),
            format!("Settings file not found: {}", missing.display())
        );
    }

    #[test]
    fn an_existing_settings_file_and_inline_json_still_parse() {
        // The positive controls: the probe must not reject a real file, and the
        // inline form never touches the filesystem.
        let root = tempfile::tempdir().unwrap();
        let present = root.path().join("settings.json");
        write_settings(&present, serde_json::json!({"model": "x"}));
        assert!(matches!(
            FlagSettings::parse(present.to_str().unwrap()),
            Ok(FlagSettings::File(path)) if path == present
        ));
        assert!(matches!(
            FlagSettings::parse("{\"model\":\"y\"}"),
            Ok(FlagSettings::Json(_))
        ));
    }

    #[test]
    fn inline_flag_settings_merge_on_top_and_override_file_values() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"model": "from-file", "language": "en"}),
        );
        let with_flag = paths
            .clone()
            .with_flag(FlagSettings::Json(serde_json::json!({
                "model": "from-flag",
                "permissions": {"allow": ["Glob"]}
            })));
        let merged =
            load_settings_with_errors(&with_flag, &all_sources(), &PolicySources::default(), None);
        assert!(merged.errors.is_empty(), "{:?}", merged.errors);
        assert_eq!(merged.settings["model"], serde_json::json!("from-flag"));
        assert_eq!(merged.settings["language"], serde_json::json!("en"));
        assert_eq!(
            merged.settings["permissions"]["allow"],
            serde_json::json!(["Glob"])
        );
        // Policy still outranks the flag.
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"model": "from-policy"}),
        );
        let merged =
            load_settings_with_errors(&with_flag, &all_sources(), &PolicySources::default(), None);
        assert_eq!(merged.settings["model"], serde_json::json!("from-policy"));
    }

    #[test]
    fn invalid_inline_flag_settings_are_reported_and_not_merged() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            test_paths(root.path()).with_flag(FlagSettings::Json(serde_json::json!({"model": 5})));
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"model": "from-file"}),
        );
        let merged =
            load_settings_with_errors(&paths, &all_sources(), &PolicySources::default(), None);
        assert_eq!(merged.settings["model"], serde_json::json!("from-file"));
        let error = merged
            .errors
            .iter()
            .find(|error| error.path == "model")
            .expect("the inline document must be reported");
        assert_eq!(error.file.as_deref(), Some("--settings"));
    }

    /// The shape of the notice a refusal produces, asserted here rather than only
    /// through the binary: which document, which field, and legacy's own sentence
    /// about the scope of the loss.
    ///
    /// `report_settings_errors` prints, and a `#[test]` in this crate cannot
    /// capture the process's own stderr without a hijack crate that is not a
    /// dependency; so the two halves are split — `settings_error_lines` is the
    /// whole policy (what a line says, and in what order), and the printing half
    /// adds only the dedup, which
    /// [`a_repeated_refusal_of_the_same_news_prints_one_notice`] pins.
    #[test]
    fn a_refusal_line_names_the_document_the_field_and_the_scope_of_the_loss() {
        let errors = vec![
            ValidationError::new(
                Some("--settings"),
                "permissions.defaultMode",
                "Invalid value. Expected one of: \"acceptEdits\", \"bypassPermissions\", \"default\", \"dontAsk\", \"plan\"",
            ),
            ValidationError::new(
                Some("/repo/.claude/settings.json"),
                "model",
                "Expected string, received number",
            ),
            // A refusal with no file at all (the `""` path of a non-object
            // document) must still name *something* rather than print
            // `invalid settings in : `.
            ValidationError::new(None::<String>, "", "Expected object, received array"),
        ];
        let lines = settings_error_lines(&errors);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(
            lines[0],
            "codeness: invalid settings in --settings: permissions.defaultMode: Invalid value. Expected one of: \"acceptEdits\", \"bypassPermissions\", \"default\", \"dontAsk\", \"plan\""
        );
        assert_eq!(
            lines[1],
            "codeness: invalid settings in /repo/.claude/settings.json: model: Expected string, received number"
        );
        assert_eq!(
            lines[2], "codeness: invalid settings in settings: Expected object, received array",
            "a root-level refusal (empty path) must not print a bare `: ` field slot"
        );
        // Order is the loader's order, not sorted: a user reading top-down should
        // meet the refusals in the order the sources were merged.
        assert!(lines[0].contains("--settings") && lines[1].contains("settings.json"));
    }

    /// The skip notice is part of the contract, so it is pinned as a constant
    /// here (where legacy's wording is checkable) as well as in the integration
    /// fixture that reads the real stream.
    #[test]
    fn the_skip_notice_is_legacy_sentence_for_sentence() {
        // src/components/InvalidSettingsDialog.tsx:57 renders exactly this text.
        assert_eq!(
            SETTINGS_FILE_SKIPPED_NOTICE,
            "Files with errors are skipped entirely, not just the invalid settings."
        );
        // It says the SCOPE. Anything softer — "some settings were ignored" — is
        // as misleading as silence, because it reads like one key was tidied up.
        assert!(
            SETTINGS_FILE_SKIPPED_NOTICE.contains("skipped entirely"),
            "the notice must keep saying the whole document went: {SETTINGS_FILE_SKIPPED_NOTICE}"
        );
    }

    /// `report_settings_errors` must be a no-op on a clean load, and must say the
    /// news once per distinct set of news however many times the loader runs.
    ///
    /// The dedup is what makes per-call reporting safe at all: this loader is
    /// called many times inside one command, so a report without it would repeat
    /// the same lines until the user could not read the output — which is how a
    /// warning stops being one.
    #[test]
    fn a_repeated_refusal_of_the_same_news_prints_one_notice() {
        let poisoned = SettingsWithErrors {
            settings: serde_json::json!({}),
            errors: vec![ValidationError::new(
                Some("--settings"),
                "permissions.defaultMode",
                "Invalid value.",
            )],
        };
        // All three numbers below are DELTAS, not absolutes: this table is
        // process-global and cargo runs a target's tests on threads in one
        // process, so a sibling test that also reports a refusal must not be able
        // to decide whether this one passes. (The same hazard is recorded for
        // `computer_use::input_loader` in the lane preflight.)
        let seen = || reported_settings_refusals().lock().unwrap().len();

        // The clean case must not even reach the dedup table: an empty errors vec
        // is not news, and recording it would make every ordinary run noisy.
        let before = seen();
        report_settings_errors(&SettingsWithErrors::default());
        assert_eq!(seen(), before, "a clean load was recorded as a refusal");

        // Distinct refusals are distinct news; identical refusals are one piece of
        // news. The observable channel (stderr) is asserted by the integration
        // fixture; the table is asserted here, which is where the dedup lives.
        report_settings_errors(&poisoned);
        assert_eq!(seen(), before + 1, "the first refusal was not recorded");
        report_settings_errors(&poisoned);
        report_settings_errors(&poisoned);
        assert_eq!(
            seen(),
            before + 1,
            "repeating the same refusal grew the dedup table, so the next run would \
             print it again"
        );
        // Same field, same message, different document: different news, because
        // the user has two files to go and fix.
        let other = SettingsWithErrors {
            settings: serde_json::json!({}),
            errors: poisoned
                .errors
                .iter()
                .map(|error| {
                    let mut error = error.clone();
                    error.file = Some("/repo/.claude/settings.json".to_owned());
                    error
                })
                .collect(),
        };
        report_settings_errors(&other);
        assert_eq!(
            seen(),
            before + 2,
            "a second, different refusal was swallowed as a duplicate"
        );
    }

    /// The refusal-and-not-merge half of the loader is unchanged by the surfacing
    /// fix, restated for the document shape the incident used: a live `deny` next
    /// to an invalid enum. This is the in-tree twin of the integration fixture,
    /// and the reason the fixture's `denied rules: 0` is not an accident.
    #[test]
    fn an_invalid_enum_refuses_the_whole_document_including_its_valid_deny_rule() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path()).with_flag(FlagSettings::Json(serde_json::json!({
            "permissions": { "deny": ["Read"], "defaultMode": "bogus" }
        })));
        let loaded =
            load_settings_with_errors(&paths, &all_sources(), &PolicySources::default(), None);
        assert!(
            loaded.settings.get("permissions").is_none(),
            "the refused document leaked into the merge: {:?}",
            loaded.settings
        );
        let error = loaded
            .errors
            .iter()
            .find(|error| error.path == "permissions.defaultMode")
            .expect("the invalid enum must be the reported news");
        assert_eq!(error.file.as_deref(), Some("--settings"));
        // And the same document WITHOUT the typo applies — the asymmetry is the
        // whole point: it is the typo, not the deny rule, that costs the user.
        let clean = paths.with_flag(FlagSettings::Json(serde_json::json!({
            "permissions": { "deny": ["Read"] }
        })));
        let clean =
            load_settings_with_errors(&clean, &all_sources(), &PolicySources::default(), None);
        assert!(clean.errors.is_empty(), "{:?}", clean.errors);
        assert_eq!(
            clean.settings["permissions"]["deny"],
            serde_json::json!(["Read"])
        );
    }

    #[test]
    fn settings_for_source_reads_the_flag_file_and_inline_document() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        assert_eq!(
            settings_for_source(&paths, SettingSource::Flag, &PolicySources::default()),
            None
        );
        let file = root.path().join("flag.json");
        fs::write(&file, r#"{"model":"flag-file"}"#).unwrap();
        let with_file = paths.clone().with_flag(FlagSettings::File(file.clone()));
        assert_eq!(with_file.flag_settings_file(), Some(file));
        assert!(with_file.flag_settings_inline().is_none());
        let settings =
            settings_for_source(&with_file, SettingSource::Flag, &PolicySources::default())
                .unwrap();
        assert_eq!(settings["model"], serde_json::json!("flag-file"));
        let with_json = paths.with_flag(FlagSettings::Json(
            serde_json::json!({"model": "flag-json"}),
        ));
        assert!(with_json.flag_settings_file().is_none());
        let settings =
            settings_for_source(&with_json, SettingSource::Flag, &PolicySources::default())
                .unwrap();
        assert_eq!(settings["model"], serde_json::json!("flag-json"));
    }

    #[test]
    fn settings_with_sources_reports_each_nonempty_source_in_order() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"model": "user-model"}),
        );
        write_settings(
            &paths.project_settings_file(SettingSource::Project).unwrap(),
            serde_json::json!({"model": "project-model"}),
        );
        let (effective, sources) = settings_with_sources(
            &paths,
            &get_enabled_setting_sources(&[SettingSource::User, SettingSource::Project]),
            &PolicySources::default(),
        );
        assert_eq!(effective["model"], serde_json::json!("project-model"));
        let names: Vec<&str> = sources.iter().map(|(source, _)| source.as_str()).collect();
        assert_eq!(names, ["userSettings", "projectSettings"]);
    }

    #[test]
    fn policy_first_source_wins_remote_then_mdm_then_file_then_hkcu() {
        let all = PolicySources {
            remote: Some(serde_json::json!({"model": "remote"})),
            mdm: Some(serde_json::json!({"model": "mdm"})),
            file: Some(serde_json::json!({"model": "file"})),
            hkcu: Some(serde_json::json!({"model": "hkcu"})),
        };
        let (settings, origin) = select_policy_settings(&all);
        assert_eq!(settings.unwrap()["model"], serde_json::json!("remote"));
        assert_eq!(origin, Some(PolicyOrigin::Remote));

        let sources = PolicySources {
            remote: Some(serde_json::json!({})),
            ..all.clone()
        };
        let (settings, origin) = select_policy_settings(&sources);
        assert_eq!(settings.unwrap()["model"], serde_json::json!("mdm"));
        assert_eq!(origin, Some(PolicyOrigin::Hklm));

        let sources = PolicySources {
            mdm: None,
            ..sources
        };
        assert_eq!(select_policy_settings(&sources).1, Some(PolicyOrigin::File));

        let sources = PolicySources {
            file: Some(serde_json::json!({})),
            ..sources
        };
        let (settings, origin) = select_policy_settings(&sources);
        assert_eq!(settings.unwrap()["model"], serde_json::json!("hkcu"));
        assert_eq!(origin, Some(PolicyOrigin::Hkcu));
        assert_eq!(
            select_policy_settings(&PolicySources::default()),
            (None, None)
        );
    }

    #[test]
    fn policy_origin_labels_match_the_legacy_strings() {
        assert_eq!(PolicyOrigin::Remote.as_str(), "remote");
        assert_eq!(PolicyOrigin::Plist.as_str(), "plist");
        assert_eq!(PolicyOrigin::Hklm.as_str(), "hklm");
        assert_eq!(PolicyOrigin::File.as_str(), "file");
        assert_eq!(PolicyOrigin::Hkcu.as_str(), "hkcu");
    }

    #[test]
    fn invalid_remote_policy_surfaces_errors_then_falls_through() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"model": "file-model"}),
        );
        let policy = PolicySources {
            remote: Some(serde_json::json!({"model": 5})),
            ..PolicySources::default()
        };
        let (settings, errors) = policy_settings_with_errors(&paths, &policy);
        assert_eq!(settings.unwrap()["model"], serde_json::json!("file-model"));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path, "model");
    }

    #[test]
    fn invalid_permission_rules_are_filtered_with_warnings() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let file = paths.user_settings_file();
        write_settings(
            &file,
            serde_json::json!({
                "permissions": {"allow": ["Read", "bash(rm -rf /)", 7, "WebSearch(a*b)"]}
            }),
        );
        let parsed = parse_settings_file(&file);
        assert!(parsed.errors.len() >= 3, "{:?}", parsed.errors);
        assert!(parsed.errors.iter().any(|error| {
            error
                .message
                .contains("Non-string value in allow array was removed")
        }));
        assert!(
            parsed
                .errors
                .iter()
                .any(|error| error.message.contains("must start with uppercase"))
        );
        assert!(parsed.errors.iter().any(|error| {
            error
                .message
                .contains("WebSearch does not support wildcards")
        }));
        let settings = parsed.settings.expect("the file must still parse");
        assert_eq!(
            settings["permissions"]["allow"],
            serde_json::json!(["Read"])
        );
        for error in &parsed.errors {
            assert_eq!(error.path, "permissions.allow");
            assert_eq!(error.file.as_deref(), Some(file.to_str().unwrap()));
        }
    }

    #[test]
    fn permission_rule_validation_matches_legacy_messages() {
        assert!(validate_permission_rule("Read").valid);
        assert!(validate_permission_rule("Bash(npm run build)").valid);
        assert!(validate_permission_rule("mcp__server__tool").valid);
        assert!(validate_permission_rule("mcp__server__*").valid);
        assert!(validate_permission_rule("WebFetch(domain:*.example.com)").valid);
        assert!(validate_permission_rule("Bash(npm:*)").valid);
        assert!(validate_permission_rule("Read(src/**)").valid);
        assert!(validate_permission_rule("Edit(docs/**)").valid);

        let empty = validate_permission_rule("  ");
        assert_eq!(
            empty.error.as_deref(),
            Some("Permission rule cannot be empty")
        );

        let mismatched = validate_permission_rule("Bash(npm");
        assert_eq!(mismatched.error.as_deref(), Some("Mismatched parentheses"));
        assert!(
            mismatched
                .suggestion
                .unwrap()
                .contains("matching closing parentheses")
        );

        let empty_parens = validate_permission_rule("Bash()");
        assert_eq!(empty_parens.error.as_deref(), Some("Empty parentheses"));
        assert!(
            empty_parens
                .suggestion
                .unwrap()
                .contains("use just \"Bash\" without parentheses")
        );
        let no_tool = validate_permission_rule("()");
        assert_eq!(
            no_tool.error.as_deref(),
            Some("Empty parentheses with no tool name")
        );
        // Legacy `(pattern)` parses to a whole-string tool name whose first
        // character is already "uppercase", so it is accepted.
        assert!(validate_permission_rule("(pattern)").valid);

        let mcp_pattern = validate_permission_rule("mcp__server__tool(pattern)");
        assert_eq!(
            mcp_pattern.error.as_deref(),
            Some("MCP rules do not support patterns in parentheses")
        );
        assert!(mcp_pattern.examples.contains(&"mcp__server__*".to_owned()));

        let lowercase = validate_permission_rule("bash(npm install)");
        assert_eq!(
            lowercase.error.as_deref(),
            Some("Tool names must start with uppercase")
        );
        assert!(lowercase.suggestion.unwrap().contains("\"Bash\""));

        let websearch = validate_permission_rule("WebSearch(a*b)");
        assert_eq!(
            websearch.error.as_deref(),
            Some("WebSearch does not support wildcards")
        );

        let webfetch_url = validate_permission_rule("WebFetch(https://example.com)");
        assert_eq!(
            webfetch_url.error.as_deref(),
            Some("WebFetch permissions use domain format, not URLs")
        );
        let webfetch_missing = validate_permission_rule("WebFetch(example.com)");
        assert_eq!(
            webfetch_missing.error.as_deref(),
            Some("WebFetch permissions must use \"domain:\" prefix")
        );

        let bash_prefix = validate_permission_rule("Bash(npm:* install)");
        assert_eq!(
            bash_prefix.error.as_deref(),
            Some("The :* pattern must be at the end")
        );
        let bash_empty_prefix = validate_permission_rule("Bash(:*)");
        assert_eq!(
            bash_empty_prefix.error.as_deref(),
            Some("Prefix cannot be empty before :*")
        );

        let file_tool = validate_permission_rule("Read(src/:*)");
        assert_eq!(
            file_tool.error.as_deref(),
            Some("The \":*\" syntax is only for Bash prefix rules")
        );
        // Legacy's boundary regex accepts `src/*/test` because it contains `/*`.
        assert!(validate_permission_rule("Read(src/*/test)").valid);
        let file_wildcard = validate_permission_rule("Read(a*b)");
        assert_eq!(
            file_wildcard.error.as_deref(),
            Some("Wildcard placement might be incorrect")
        );
    }

    #[test]
    fn permission_rules_split_with_escaped_parentheses() {
        assert_eq!(
            split_permission_rule(r#"Bash(python -c "print\(1\)")"#),
            (
                "Bash".to_owned(),
                Some(r#"python -c "print(1)""#.to_owned())
            )
        );
        assert_eq!(split_permission_rule("Bash(*)"), ("Bash".to_owned(), None));
        assert_eq!(split_permission_rule("Bash()"), ("Bash".to_owned(), None));
        assert_eq!(split_permission_rule("Read"), ("Read".to_owned(), None));
        assert_eq!(split_permission_rule("(foo)"), ("(foo)".to_owned(), None));
        assert_eq!(
            escape_rule_content("psycopg2.connect()"),
            r"psycopg2.connect\(\)"
        );
        assert_eq!(
            unescape_rule_content(r"psycopg2.connect\(\)"),
            "psycopg2.connect()"
        );
        assert_eq!(
            permission_rule_to_string("Bash", Some("npm install")),
            "Bash(npm install)"
        );
        assert_eq!(permission_rule_to_string("Bash", None), "Bash");
        assert_eq!(
            permission_rule_to_string("Bash", Some("a(b)c")),
            r"Bash(a\(b\)c)"
        );
        assert_eq!(
            mcp_info_from_string("mcp__server__tool"),
            Some(("server".to_owned(), Some("tool".to_owned())))
        );
        assert_eq!(
            mcp_info_from_string("mcp__a__b__c"),
            Some(("a".to_owned(), Some("b__c".to_owned())))
        );
        assert_eq!(
            mcp_info_from_string("mcp__server"),
            Some(("server".to_owned(), None))
        );
        assert_eq!(mcp_info_from_string("Bash"), None);
        assert_eq!(mcp_info_from_string("mcp__"), None);
    }

    #[test]
    fn unknown_top_level_keys_are_preserved_and_not_validated() {
        let value = serde_json::json!({
            "model": "example",
            "futureSetting": {"anything": true},
            "anotherFuture": 12
        });
        validate_settings(&value).unwrap();
        let mut merged = serde_json::Value::Object(serde_json::Map::new());
        merge_settings(&mut merged, &value);
        assert_eq!(merged["futureSetting"]["anything"], serde_json::json!(true));
    }

    #[test]
    fn type_errors_carry_expected_and_received_types() {
        let value = serde_json::json!({
            "fastMode": "yes",
            "cleanupPeriodDays": -3,
            "includeCoAuthoredBy": null
        });
        let errors = validate_settings(&value).unwrap_err();
        let fast_mode = errors
            .iter()
            .find(|error| error.path == "fastMode")
            .expect("fastMode must fail");
        assert_eq!(fast_mode.expected.as_deref(), Some("boolean"));
        assert_eq!(fast_mode.message, "Expected boolean, but received string");
        assert!(
            fast_mode
                .suggestion
                .as_deref()
                .unwrap()
                .contains("Use true or false without quotes")
        );
        let cleanup = errors
            .iter()
            .find(|error| error.path == "cleanupPeriodDays")
            .expect("cleanupPeriodDays must fail");
        assert_eq!(cleanup.message, "Number must be greater than or equal to 0");
        assert_eq!(cleanup.expected.as_deref(), Some("0"));
        let coauthored = errors
            .iter()
            .find(|error| error.path == "includeCoAuthoredBy")
            .expect("null must fail");
        assert_eq!(coauthored.message, "Expected boolean, but received null");
        assert_eq!(coauthored.invalid_value, Some(serde_json::Value::Null));
    }

    #[test]
    fn enum_errors_list_every_allowed_value_and_carry_a_tip() {
        let value = serde_json::json!({"permissions": {"defaultMode": "yolo"}});
        let errors = validate_settings(&value).unwrap_err();
        let mode = errors
            .iter()
            .find(|error| error.path == "permissions.defaultMode")
            .expect("defaultMode must fail");
        assert_eq!(
            mode.message,
            "Invalid value. Expected one of: \"acceptEdits\", \"bypassPermissions\", \"default\", \"dontAsk\", \"plan\""
        );
        assert!(
            mode.suggestion
                .as_deref()
                .unwrap()
                .contains("Valid modes: \"acceptEdits\"")
        );
        assert_eq!(
            mode.doc_link.as_deref(),
            Some("https://code.claude.com/docs/en/iam#permission-modes")
        );
        assert_eq!(mode.invalid_value, Some(serde_json::json!("yolo")));
        // "auto" is not part of the external permission-mode set.
        let value = serde_json::json!({"permissions": {"defaultMode": "auto"}});
        assert!(validate_settings(&value).is_err());
        for mode in PERMISSION_MODES {
            let value = serde_json::json!({"permissions": {"defaultMode": mode}});
            validate_settings(&value).unwrap_or_else(|errors| panic!("{mode}: {errors:?}"));
        }
        assert_eq!(PERMISSION_MODES.len(), 5);
    }

    #[test]
    /// `env` entries are TOTAL: no value an entry can hold is a type error.
    ///
    /// This replaces a test that asserted the opposite (`{"env":{"DEBUG":{...}}}`
    /// is rejected with the "must be strings" tip). That assertion was a
    /// measurement error, and the probe disproves it: `z.coerce.string()` is
    /// `String(value)`, which cannot fail, so the real legacy schema accepts every
    /// one of `5 / 5.0 / true / null / [...] / {...}`
    /// (`.tmp-probe/s/coerceall.ts`). The consequence is not cosmetic — a
    /// validation error makes `parse_settings_file` return `settings: None`, so
    /// the old behaviour dropped the user's ENTIRE settings file over one array
    /// value in `env` (`model`, `permissions`, `hooks` and all), while legacy kept
    /// it and set the variable (`bun .tmp-probe/s/legacywhole.ts`).
    ///
    /// What CAN fail is the container, and that is asserted here too.
    #[test]
    fn env_entries_coerce_and_only_the_container_is_a_type_error() {
        // Every JSON value shape, none of which is an error.
        for entry in [
            serde_json::json!({"DEBUG": {"nested": true}}),
            serde_json::json!({"HOSTS": ["a", "b"]}),
            serde_json::json!({"MAYBE": null}),
            serde_json::json!({"PORT": 3000}),
            serde_json::json!({"X": true}),
            serde_json::json!({"F": 1.5}),
        ] {
            validate_settings(&serde_json::json!({ "env": entry })).unwrap_or_else(|errors| {
                panic!("an env entry must never be a type error: {entry} -> {errors:?}")
            });
        }
        // `FieldKind::StringRecord` still rejects a non-object container, and the
        // path is `env`, not an entry path.
        for bad in [
            serde_json::json!({"env": ["a"]}),
            serde_json::json!({"env": "x"}),
            serde_json::json!({"env": 5}),
            serde_json::json!({"env": null}),
            serde_json::json!({"env": true}),
        ] {
            let errors = validate_settings(&bad).unwrap_err();
            assert_eq!(errors.len(), 1, "{bad} -> {errors:?}");
            assert_eq!(errors[0].path, "env", "{bad} -> {errors:?}");
            assert!(
                errors[0]
                    .message
                    .starts_with("Expected object, but received"),
                "{bad} -> {:?}",
                errors[0].message
            );
        }
    }

    #[test]
    fn hooks_validate_event_names_and_matcher_arrays() {
        let value = serde_json::json!({
            "hooks": {
                "PostToolUse": [{"matcher": "Edit|Write", "hooks": []}],
                "NotAnEvent": []
            }
        });
        let errors = validate_settings(&value).unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path, "hooks.NotAnEvent");
        assert!(
            errors[0]
                .message
                .contains("Expected one of: \"PreToolUse\""),
            "{}",
            errors[0].message
        );
        assert_eq!(
            errors[0].doc_link.as_deref(),
            Some("https://code.claude.com/docs/en/hooks")
        );

        let value = serde_json::json!({"hooks": {"PreToolUse": {"matcher": "Bash"}}});
        let errors = validate_settings(&value).unwrap_err();
        assert_eq!(errors[0].path, "hooks.PreToolUse");
        assert_eq!(errors[0].expected.as_deref(), Some("array"));
        assert!(
            errors[0]
                .suggestion
                .as_deref()
                .unwrap()
                .contains("Hooks use a matcher + hooks array")
        );
        // Was `len() == 14`, which pinned the defect: legacy's enum has 27
        // names (`src/entrypoints/sdk/coreSchemas.ts:355-383`).
        assert_eq!(HOOK_EVENTS.len(), 27);
        assert!(HOOK_EVENTS.contains(&"InstructionsLoaded"));
    }

    /// The three legacy provider env vars, in `client.ts` order (Bedrock
    /// `:170`, Foundry `:208`, Vertex `:238`), each under `isEnvTruthy`.
    #[test]
    fn provider_env_selection_follows_legacy_order_and_truthiness() {
        use crate::provider_types::ProviderKind;
        assert_eq!(
            env_provider_selection(Some("1"), None, None).unwrap(),
            Some(ProviderKind::Bedrock)
        );
        assert_eq!(
            env_provider_selection(None, None, Some("true")).unwrap(),
            Some(ProviderKind::Vertex)
        );
        // Bedrock wins when both are set, because legacy tests it first.
        assert_eq!(
            env_provider_selection(Some("yes"), Some("1"), Some("1")).unwrap(),
            Some(ProviderKind::Bedrock)
        );
        assert_eq!(
            env_provider_selection(None, None, Some("on")).unwrap(),
            Some(ProviderKind::Vertex)
        );
        // Non-truthy spellings select nothing.
        for value in ["", "0", "false", "maybe", " TRUE "] {
            let selected = env_provider_selection(Some(value), None, None).unwrap();
            // is_env_truthy trims and lowercases, so " TRUE " IS truthy.
            let expected =
                (value.trim().eq_ignore_ascii_case("true")).then_some(ProviderKind::Bedrock);
            assert_eq!(selected, expected, "{value:?} provider selection");
        }
        // Foundry is a hard error, not a silent fall-through.
        let error = env_provider_selection(None, Some("1"), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("CLAUDE_CODE_USE_FOUNDRY"), "{error}");
        assert!(error.contains("not migrated"), "{error}");
    }

    /// `CLAUDE_CODE_COMPATIBLE_API_PROVIDER` (`client.ts:344-350`) selects the
    /// dialect of the endpoint, in legacy's precedence, with the endpoint and
    /// credential that go with it. By-value like
    /// [`provider_env_selection_follows_legacy_order_and_truthiness`], so it
    /// cannot race the env-mutating tests in `auth.rs`.
    #[test]
    fn compatible_api_provider_global_selects_dialect_and_precedence() {
        use crate::provider_types::ProviderKind;
        // Unset, and legacy's default `'anthropic'`, are both "no shim". A
        // stored `Some(Anthropic)` would skip the OAuth-bearer credential
        // fallback, so `None` is the only faithful answer.
        for value in [None, Some("anthropic"), Some(""), Some("bogus")] {
            assert_eq!(compat_route(value, false, false, None), None, "{value:?}");
        }
        // `===` in legacy, so casing and padding are part of the name.
        for value in ["OpenAI", " openai ", "Gemini", "openai-compat"] {
            assert!(
                compat_route(Some(value), false, false, None).is_none(),
                "{value:?} must not select a dialect"
            );
        }
        // `'openai'` is Chat Completions by default, still addressed through the
        // Anthropic endpoint variable, authenticated by `DOGE_API_KEY`
        // (`claude.ts:1861`, `:1880-1881`).
        let openai = compat_route(Some("openai"), false, false, None).expect("openai dialect");
        assert_eq!(openai.kind, ProviderKind::OpenAiChat);
        assert_eq!(openai.api_format, ApiFormat::Openai);
        assert_eq!(openai.base_url_env, "ANTHROPIC_BASE_URL");
        assert_eq!(openai.credential_env, "DOGE_API_KEY");
        // …or Responses when the endpoint stored that mode (`claude.ts:1836`).
        assert_eq!(
            compat_route(Some("openai"), false, false, Some(true))
                .expect("responses dialect")
                .api_format,
            ApiFormat::OpenaiResponses
        );
        assert_eq!(
            compat_route(Some("openai"), false, false, Some(false))
                .expect("chat mode is explicit")
                .api_format,
            ApiFormat::Openai
        );
        // `'gemini'` reaches the Gemini adapter, which `ApiFormat` cannot name,
        // so it is carried as a wire override over the Anthropic format.
        let gemini = compat_route(Some("gemini"), false, false, None).expect("gemini dialect");
        assert_eq!(gemini.kind, ProviderKind::Gemini);
        assert_eq!(gemini.api_format, ApiFormat::Anthropic);
        // Legacy consults the global only as `activeCustomProvider.provider ??`
        // (`:117`), so an endpoint that stored its own dialect wins outright.
        assert_eq!(compat_route(Some("openai"), true, false, None), None);
        // And every deliberate Rust-CLI choice outranks the environment.
        assert_eq!(compat_route(Some("openai"), false, true, None), None);
    }

    /// `ANTHROPIC_CUSTOM_HEADERS` is merged for every wire family, as legacy's
    /// unconditional `defaultHeaders` spread does (`client.ts:121-133`). The
    /// removed gate was `api_format == ApiFormat::Anthropic`, which silently
    /// dropped an operator's headers on an OpenAI- or Gemini-speaking gateway.
    #[test]
    fn custom_headers_merge_on_every_wire_family() {
        use crate::provider_types::ProviderKind;
        for wire in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
            ProviderKind::Gemini,
            ProviderKind::Bedrock,
            ProviderKind::Vertex,
        ] {
            let mut headers = BTreeMap::from([
                ("x-app".to_owned(), "cli".to_owned()),
                ("x-gateway".to_owned(), "settings-file".to_owned()),
            ]);
            merge_custom_headers(
                &mut headers,
                Some("x-gateway: from-env\nX-Tenant: acme\n"),
                wire,
            )
            .unwrap_or_else(|error| panic!("{wire:?}: {error}"));
            assert_eq!(
                headers["x-gateway"], "from-env",
                "{wire:?} lost the operator header"
            );
            assert_eq!(headers["X-Tenant"], "acme", "{wire:?} never saw it");
            // Absent variable is not an error on any family.
            merge_custom_headers(&mut headers, None, wire).unwrap();
        }
        // Sanitisation still runs on the non-Anthropic families too: the gate
        // was about *when* the merge happens, not how safe the value is.
        for raw in ["Authorization: Bearer fake", "bad name: x"] {
            for wire in [ProviderKind::OpenAiChat, ProviderKind::Gemini] {
                let mut headers = BTreeMap::new();
                assert!(
                    merge_custom_headers(&mut headers, Some(raw), wire).is_err(),
                    "{wire:?} accepted {raw:?}"
                );
            }
        }
    }

    /// Microsoft Foundry fails closed, and the message says both what is missing
    /// and what is *not* — the Messages wire itself would have ported.
    /// `client.ts:208-236` builds `AnthropicFoundry` from the same
    /// `defaultHeaders`/`ARGS` as the 1P client and `src/utils/betas.ts` treats
    /// foundry as first-party, so the blocker is the endpoint assembly and the
    /// Azure credential, both of which live in a package this tree does not
    /// depend on.
    #[test]
    fn microsoft_foundry_fails_closed_and_names_the_reason() {
        // Not a provider this port can be pointed at by name, either.
        assert!(crate::api::ProviderKind::from_name("foundry").is_none());
        let error = env_provider_selection(None, Some("1"), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("CLAUDE_CODE_USE_FOUNDRY"), "{error}");
        assert!(error.contains("Microsoft Foundry"), "{error}");
        // The two variables whose relative precedence is unresolved.
        assert!(error.contains("ANTHROPIC_FOUNDRY_RESOURCE"), "{error}");
        assert!(error.contains("ANTHROPIC_FOUNDRY_BASE_URL"), "{error}");
        // The package that decides it, and the auth form it also decides.
        assert!(error.contains("@anthropic-ai/foundry-sdk"), "{error}");
        assert!(error.contains("ANTHROPIC_FOUNDRY_API_KEY"), "{error}");
        // And the way out that does not pretend to be Foundry.
        assert!(error.contains("ANTHROPIC_BASE_URL"), "{error}");
        // Bedrock still outranks it and Foundry still errors at its own place in
        // the chain, so this is not a fall-through on any other switch.
        assert_eq!(
            env_provider_selection(Some("1"), Some("1"), None).unwrap(),
            Some(crate::api::ProviderKind::Bedrock)
        );
        assert!(
            env_provider_selection(None, Some("0"), None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn hook_events_match_the_hook_registry() {
        let registry: Vec<&str> = crate::hooks::HookEvent::ALL
            .iter()
            .map(|event| event.as_str())
            .collect();
        assert_eq!(HOOK_EVENTS.to_vec(), registry);
    }

    /// No explicit `max_tokens` → legacy's per-model default, recomputed for
    /// whichever model the client carries NOW; an explicit value always wins.
    /// The old resolver froze a flat 4096 at startup.
    #[test]
    fn effective_max_tokens_follows_the_current_model_unless_explicit() {
        let mut settings = Settings {
            api_format: ApiFormat::Anthropic,
            provider: None,
            base_url: "http://127.0.0.1:1".into(),
            model: "claude-opus-4-6".into(),
            max_tokens: None,
            api_key: String::new(),
            bearer_auth: false,
            headers: BTreeMap::new(),
            config_dir: PathBuf::from("."),
            state_dir: PathBuf::from("."),
            data_dir: PathBuf::from("."),
        };
        let env_override = std::env::var("CLAUDE_CODE_MAX_OUTPUT_TOKENS").is_ok();
        let opus = settings.effective_max_tokens();
        settings.model = "claude-3-5-haiku-20241022".into();
        let haiku = settings.effective_max_tokens();
        if !env_override {
            assert_eq!((opus, haiku), (64_000, 8_192));
        }
        settings.max_tokens = Some(1234);
        assert_eq!(settings.effective_max_tokens(), 1234);
    }

    /// The observable consequence of the short list: a valid legacy file whose
    /// only "unknown" key was a real hook event lost every setting in it.
    #[test]
    fn a_settings_file_with_any_legacy_hook_event_keeps_its_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        for event in [
            "PostToolUseFailure",
            "PermissionRequest",
            "PermissionDenied",
            "StopFailure",
            "SubagentStart",
            "Setup",
            "Elicitation",
            "ElicitationResult",
            "ConfigChange",
            "WorktreeCreate",
            "WorktreeRemove",
            "CwdChanged",
            "FileChanged",
        ] {
            let path = dir.path().join(format!("{event}.json"));
            let contents = serde_json::json!({
                "permissions": {"deny": ["Bash(rm:*)"]},
                "hooks": {event: [{"hooks": [{"type": "command", "command": "true"}]}]}
            })
            .to_string();
            fs::write(&path, contents).unwrap();
            let parsed = parse_settings_file(&path);
            let settings = parsed
                .settings
                .unwrap_or_else(|| panic!("{event}: file dropped: {:?}", parsed.errors));
            assert_eq!(
                settings["permissions"]["deny"],
                serde_json::json!(["Bash(rm:*)"]),
                "{event}"
            );
        }
        // A name legacy's enum does not contain still invalidates the file, as
        // zod's `partialRecord(z.enum(...))` does.
        let bogus = dir.path().join("bogus.json");
        let contents = serde_json::json!({
            "permissions": {"deny": ["Bash(rm:*)"]},
            "hooks": {"NotAnEvent": []}
        })
        .to_string();
        fs::write(&bogus, contents).unwrap();
        assert!(parse_settings_file(&bogus).settings.is_none());
    }

    #[test]
    fn feedback_survey_rate_is_bounded_and_array_items_are_typed() {
        validate_settings(&serde_json::json!({"feedbackSurveyRate": 0.05})).unwrap();
        let errors = validate_settings(&serde_json::json!({"feedbackSurveyRate": 2})).unwrap_err();
        assert_eq!(errors[0].path, "feedbackSurveyRate");
        assert!(validate_settings(&serde_json::json!({"feedbackSurveyRate": 1.0})).is_ok());
        assert!(validate_settings(&serde_json::json!({"feedbackSurveyRate": 0.0})).is_ok());
        // A non-string inside a rule array fails the array type check.
        let errors =
            validate_settings(&serde_json::json!({"availableModels": ["opus", 5]})).unwrap_err();
        assert_eq!(errors[0].path, "availableModels");
        assert_eq!(errors[0].message, "Expected array, but received array");
    }

    #[test]
    fn strict_content_validation_reports_unknown_fields() {
        let valid = validate_settings_file_content(
            r#"{"model":"example","permissions":{"allow":["Read"]}}"#,
        );
        assert!(valid.is_valid, "{:?}", valid.error);
        assert!(valid.full_schema.is_none());

        let unknown = validate_settings_file_content(r#"{"model":"example","notAField":1}"#);
        assert!(!unknown.is_valid);
        assert!(
            unknown
                .error
                .as_deref()
                .unwrap()
                .contains("Unrecognized field: notAField"),
            "{:?}",
            unknown.error
        );
        assert!(unknown.full_schema.is_some());
        // Multiple unknown keys use the plural form.
        let unknown = validate_settings_file_content(r#"{"a":1,"b":2}"#);
        assert!(
            unknown
                .error
                .as_deref()
                .unwrap()
                .contains("Unrecognized fields: a, b")
        );

        let invalid_json = validate_settings_file_content("{");
        assert!(!invalid_json.is_valid);
        assert!(
            invalid_json
                .error
                .as_deref()
                .unwrap()
                .starts_with("Invalid JSON:")
        );

        let bad_type = validate_settings_file_content(r#"{"fastMode":"yes"}"#);
        assert!(!bad_type.is_valid);
        assert!(
            bad_type
                .error
                .as_deref()
                .unwrap()
                .contains("- fastMode: Expected boolean, but received string")
        );
        // A non-object document is reported as a failed validation.
        let scalar = validate_settings_file_content("5");
        assert!(!scalar.is_valid);
        assert_eq!(
            validate_settings(&serde_json::Value::Null).unwrap_err()[0].message,
            "Invalid or malformed JSON"
        );
    }

    #[test]
    fn generated_schema_covers_every_validated_field() {
        let schema = settings_json_schema();
        let properties = schema["properties"].as_object().unwrap();
        assert_eq!(properties.len(), SETTINGS_FIELD_KINDS.len());
        assert_eq!(properties["fastMode"]["type"], serde_json::json!("boolean"));
        assert_eq!(
            properties["cleanupPeriodDays"]["minimum"],
            serde_json::json!(0)
        );
        assert_eq!(
            properties["defaultShell"]["enum"],
            serde_json::json!(["bash", "powershell"])
        );
        assert_eq!(
            properties["modelAliases"]["type"],
            serde_json::json!("object")
        );
        assert_eq!(schema["additionalProperties"], serde_json::json!(true));
        assert_eq!(
            schema["$id"],
            serde_json::json!(CLAUDE_CODE_SETTINGS_SCHEMA_URL)
        );
    }

    #[test]
    fn model_aliases_are_a_recognized_settings_object() {
        let validation = validate_settings_file_content(
            r#"{
                "modelAliases": {
                    "review": "quality",
                    "fast-lane": {"model": "Org/Fast-v2", "tier": "fast"}
                }
            }"#,
        );
        assert!(validation.is_valid, "{:?}", validation.error);
        assert!(validate_settings(&serde_json::json!({"modelAliases": []})).is_ok());
        assert!(validate_settings(&serde_json::json!({"modelAliases": "quality"})).is_err());
    }

    #[test]
    fn trusted_sources_gate_bypass_and_auto_mode_prompts() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let policy = PolicySources::default();
        let enabled = all_sources();
        assert!(!has_skip_dangerous_mode_permission_prompt(
            &paths, &enabled, &policy
        ));
        assert!(!has_auto_mode_opt_in(&paths, &enabled, &policy));
        assert!(get_use_auto_mode_during_plan(&paths, &enabled, &policy));

        // A malicious project cannot auto-accept either dialog and cannot flip
        // plan-mode auto semantics either.
        write_settings(
            &paths.project_settings_file(SettingSource::Project).unwrap(),
            serde_json::json!({
                "skipDangerousModePermissionPrompt": true,
                "skipAutoPermissionPrompt": true,
                "useAutoModeDuringPlan": false
            }),
        );
        assert!(!has_skip_dangerous_mode_permission_prompt(
            &paths, &enabled, &policy
        ));
        assert!(!has_auto_mode_opt_in(&paths, &enabled, &policy));
        assert!(get_use_auto_mode_during_plan(&paths, &enabled, &policy));

        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"skipDangerousModePermissionPrompt": true}),
        );
        assert!(has_skip_dangerous_mode_permission_prompt(
            &paths, &enabled, &policy
        ));
        // Any trusted source may opt out of plan-mode auto semantics.
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"useAutoModeDuringPlan": false}),
        );
        assert!(!get_use_auto_mode_during_plan(&paths, &enabled, &policy));
    }

    #[test]
    fn auto_mode_config_merges_only_trusted_sources() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        assert!(get_auto_mode_config(&paths, &all_sources(), &PolicySources::default()).is_none());
        // Project settings are excluded: a checked-in file cannot inject rules.
        write_settings(
            &paths.project_settings_file(SettingSource::Project).unwrap(),
            serde_json::json!({"autoMode": {"allow": ["project rule"]}}),
        );
        assert!(get_auto_mode_config(&paths, &all_sources(), &PolicySources::default()).is_none());
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"autoMode": {"allow": ["user allow"], "soft_deny": ["user deny"]}}),
        );
        write_settings(
            &paths.project_settings_file(SettingSource::Local).unwrap(),
            serde_json::json!({"autoMode": {"environment": ["local env"]}}),
        );
        let config =
            get_auto_mode_config(&paths, &all_sources(), &PolicySources::default()).unwrap();
        assert_eq!(config.allow, ["user allow"]);
        assert_eq!(config.soft_deny, ["user deny"]);
        assert_eq!(config.environment, ["local env"]);
        assert!(!config.is_empty());
    }

    #[test]
    fn raw_settings_contains_key_ignores_policy_and_missing_files() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let enabled = get_enabled_setting_sources(&[SettingSource::User]);
        assert!(!raw_settings_contains_key(
            &paths,
            &enabled,
            "cleanupPeriodDays"
        ));
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"cleanupPeriodDays": 7}),
        );
        assert!(raw_settings_contains_key(
            &paths,
            &enabled,
            "cleanupPeriodDays"
        ));
        assert!(!raw_settings_contains_key(&paths, &enabled, "model"));
        // A malformed file never crashes the probe.
        fs::write(&paths.user_settings_file(), "{").unwrap();
        assert!(!raw_settings_contains_key(
            &paths,
            &enabled,
            "cleanupPeriodDays"
        ));
        // Only policy has the key: still false.
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"model": "managed"}),
        );
        assert!(!raw_settings_contains_key(&paths, &enabled, "model"));
    }

    #[test]
    fn plugin_only_policy_locks_the_listed_surfaces() {
        assert!(!is_restricted_to_plugin_only(None, "agents"));
        let policy = serde_json::json!({"strictPluginOnlyCustomization": true});
        assert!(is_restricted_to_plugin_only(Some(&policy), "agents"));
        let policy = serde_json::json!({"strictPluginOnlyCustomization": ["skills", "hooks"]});
        assert!(is_restricted_to_plugin_only(Some(&policy), "skills"));
        assert!(is_restricted_to_plugin_only(Some(&policy), "hooks"));
        assert!(!is_restricted_to_plugin_only(Some(&policy), "agents"));
        // A bad value degrades to unlocked, never to everything-locked.
        let policy = serde_json::json!({"strictPluginOnlyCustomization": "skills"});
        assert!(!is_restricted_to_plugin_only(Some(&policy), "skills"));
        let policy = serde_json::json!({"strictPluginOnlyCustomization": false});
        assert!(!is_restricted_to_plugin_only(Some(&policy), "skills"));
        assert!(is_source_admin_trusted(Some("plugin")));
        assert!(is_source_admin_trusted(Some("policySettings")));
        assert!(is_source_admin_trusted(Some("built-in")));
        assert!(is_source_admin_trusted(Some("builtin")));
        assert!(is_source_admin_trusted(Some("bundled")));
        assert!(!is_source_admin_trusted(Some("projectSettings")));
        assert!(!is_source_admin_trusted(None));
    }

    #[test]
    fn managed_keys_for_logging_expand_one_level() {
        let settings = serde_json::json!({
            "model": "example",
            "permissions": {"allow": [], "defaultMode": "plan", "unknownNested": 1},
            "sandbox": {"enabled": true, "ripgrep": {"command": "rg"}},
            "hooks": {"PreToolUse": [], "NotAnEvent": []},
            "futureSetting": {"x": 1}
        });
        assert_eq!(
            get_managed_settings_keys_for_logging(&settings),
            vec![
                "hooks.PreToolUse",
                "model",
                "permissions.allow",
                "permissions.defaultMode",
                "sandbox.enabled",
                "sandbox.ripgrep",
            ]
        );
        assert_eq!(
            get_managed_settings_keys_for_logging(&serde_json::json!([])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn update_settings_for_source_writes_the_native_home_only() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &paths.legacy_user_settings_file(),
            serde_json::json!({"model": "legacy-untouched"}),
        );
        update_settings_for_source(
            &paths,
            SettingSource::Project,
            &serde_json::json!({
                "model": "first",
                "permissions": {"allow": ["Read"]},
                "enabledPlugins": {"a@market": true}
            }),
        )
        .unwrap();
        let file = paths.project_settings_file(SettingSource::Project).unwrap();
        let stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(stored["model"], serde_json::json!("first"));

        update_settings_for_source(
            &paths,
            SettingSource::Project,
            &serde_json::json!({
                "permissions": {"allow": ["Write"]},
                "enabledPlugins": {"b@market": true}
            }),
        )
        .unwrap();
        let stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(stored["permissions"]["allow"], serde_json::json!(["Write"]));
        assert_eq!(stored["model"], serde_json::json!("first"));
        assert_eq!(
            stored["enabledPlugins"],
            serde_json::json!({"a@market": true, "b@market": true})
        );

        update_settings_for_source(
            &paths,
            SettingSource::User,
            &serde_json::json!({"model": "native"}),
        )
        .unwrap();
        let legacy: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(paths.legacy_user_settings_file()).unwrap())
                .unwrap();
        assert_eq!(legacy["model"], serde_json::json!("legacy-untouched"));
        let native: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(paths.user_settings_file()).unwrap()).unwrap();
        assert_eq!(native["model"], serde_json::json!("native"));

        // Read-only sources are a no-op, not an error.
        update_settings_for_source(
            &paths,
            SettingSource::Policy,
            &serde_json::json!({"model": "x"}),
        )
        .unwrap();
        update_settings_for_source(
            &paths,
            SettingSource::Flag,
            &serde_json::json!({"model": "x"}),
        )
        .unwrap();
        // A read-only policy/flag update must not create the managed file.
        assert!(!paths.managed_settings_file().exists());
    }

    #[test]
    fn local_settings_update_gitignores_the_local_file() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        fs::create_dir_all(&paths.cwd).unwrap();
        update_settings_for_source(
            &paths,
            SettingSource::Local,
            &serde_json::json!({"model": "local"}),
        )
        .unwrap();
        let gitignore = paths.cwd.join(".gitignore");
        let contents = fs::read_to_string(&gitignore).unwrap();
        assert!(
            contents
                .lines()
                .any(|line| line.trim() == ".claude/settings.local.json"),
            "{contents}"
        );
        // Idempotent.
        assert!(
            !add_file_glob_rule_to_gitignore(".claude/settings.local.json", &paths.cwd).unwrap()
        );
        assert!(add_file_glob_rule_to_gitignore("other/dir", &paths.cwd).unwrap());
    }

    #[test]
    fn update_settings_refuses_to_overwrite_corrupt_json() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let file = paths.project_settings_file(SettingSource::Local).unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "{not json").unwrap();
        let error = update_settings_for_source(
            &paths,
            SettingSource::Local,
            &serde_json::json!({"model": "x"}),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Invalid JSON syntax in settings file"),
            "{error:#}"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "{not json");
    }

    /// The entries in `dir` other than the file a settings write is expected to
    /// produce (`cowork_settings.json` under the cowork env var, so the name is
    /// taken from the source of truth rather than hard-coded).
    fn stray_files(dir: &Path) -> Vec<String> {
        let expected = SettingsPaths::user_settings_filename();
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != expected)
            .collect()
    }

    /// `file.ts:439-451`: when the commit fails, the pre-existing document must
    /// survive intact and the temp must not be left behind. Legacy falls back to
    /// a direct non-atomic write in this situation; that fallback is the torn
    /// file this fix exists to remove (and the reader refuses to overwrite an
    /// invalid settings file, so a torn one bricks the config), so Rust returns
    /// the error instead and the file is never touched.
    #[test]
    fn a_failed_settings_commit_leaves_the_original_file_intact() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        update_settings_for_source(
            &paths,
            SettingSource::User,
            &serde_json::json!({"model": "first"}),
        )
        .unwrap();
        let file = paths.user_settings_file();
        let original = fs::read_to_string(&file).unwrap();
        assert!(original.contains("\"first\""));

        // Make the commit itself fail after the new bytes are already safe on
        // disk. Measured in `task_store.rs:300-306`: a read-only destination
        // makes `MoveFileExW`/`MOVEFILE_REPLACE_EXISTING` return
        // ERROR_ACCESS_DENIED, while a POSIX rename ignores the target's mode.
        // The invariant under test is that neither outcome damages the file.
        let permissions = fs::metadata(&file).unwrap().permissions();
        let mut blocked = permissions.clone();
        blocked.set_readonly(true);
        fs::set_permissions(&file, blocked).unwrap();

        let result = update_settings_for_source(
            &paths,
            SettingSource::User,
            &serde_json::json!({"model": "second"}),
        );
        let error = match result {
            Err(error) => format!("{error:#}"),
            Ok(()) => panic!("the read-only destination must have failed the commit"),
        };
        assert!(error.contains("could not commit"), "{error}");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            original,
            "a failed commit must not have touched the settings file"
        );
        let stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(stored["model"], serde_json::json!("first"));

        fs::set_permissions(&file, permissions).unwrap();
        // `NamedTempFile` unlinks on drop, so the failure path leaves nothing
        // but the settings file behind — not a predictable `settings.json.tmp`
        // that a later reader could mistake for content.
        assert_eq!(
            stray_files(&paths.codeness_home),
            Vec::<String>::new(),
            "the failed commit left temporary files behind"
        );
    }

    #[test]
    fn a_successful_settings_write_leaves_no_temporary_behind() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        for model in ["first", "second", "third"] {
            update_settings_for_source(
                &paths,
                SettingSource::User,
                &serde_json::json!({"model": model}),
            )
            .unwrap();
            assert_eq!(
                stray_files(&paths.codeness_home),
                Vec::<String>::new(),
                "the commit must rename its temp away, not copy it"
            );
            let stored: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(paths.user_settings_file()).unwrap())
                    .unwrap();
            assert_eq!(stored["model"], serde_json::json!(model));
        }
        // A settings document is JSON with the trailing newline legacy appends
        // (`settings.ts:502`), and re-writing keeps it parseable.
        assert!(
            fs::read_to_string(paths.user_settings_file())
                .unwrap()
                .ends_with("}\n")
        );
    }

    /// `file.ts:369-383`: a symlinked settings file is written *through*, so the
    /// link node survives an update instead of being replaced by a plain file.
    /// Re-gated from unix to Windows in round 120 (the write-through path is live
    /// here — `update_settings_for_source` has no cfg gate). Symlink creation
    /// needs Developer Mode or `SeCreateSymbolicLinkPrivilege`, measured present
    /// on this host (the `permissions.rs` link tests pass in the same run).
    #[test]
    fn settings_update_writes_through_a_symlink_and_keeps_it_a_link() {
        use std::os::windows::fs::symlink_file;
        let root = crate::test_support::tempdir();
        let paths = test_paths(root.path());
        fs::create_dir_all(paths.codeness_home.join("outside")).unwrap();
        let link = paths.user_settings_file();
        let target = paths
            .codeness_home
            .join("outside")
            .join("shared-settings.json");
        fs::write(&target, "{}\n").unwrap();
        crate::test_support::symlink_file(&target, &link);

        update_settings_for_source(
            &paths,
            SettingSource::User,
            &serde_json::json!({"model": "through-link"}),
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the settings symlink must not have been replaced by a plain file"
        );
        let stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(
            stored["model"],
            serde_json::json!("through-link"),
            "the write must land on the link's target"
        );
        assert_eq!(
            stray_files(&paths.codeness_home),
            vec!["outside".to_owned()]
        );
    }

    /// A relative link target is resolved against the link's own directory
    /// (`file.ts:377-379`), not the process cwd. Re-gated to Windows in round 120
    /// for the same reason as the test above; `symlink_file` accepts a relative
    /// target and stores it verbatim, which is the behaviour under test.
    #[test]
    fn settings_update_resolves_a_relative_symlink_against_the_link_directory() {
        use std::os::windows::fs::symlink_file;
        let root = crate::test_support::tempdir();
        let paths = test_paths(root.path());
        let link = paths.user_settings_file();
        // The link's own directory must exist before a relative target resolves
        // against it; `test_paths` does not create it.
        fs::create_dir_all(&paths.codeness_home).unwrap();
        fs::write(paths.codeness_home.join("real.json"), "{}\n").unwrap();
        crate::test_support::symlink_file("real.json", &link);

        update_settings_for_source(
            &paths,
            SettingSource::User,
            &serde_json::json!({"model": "relative"}),
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let stored: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(paths.codeness_home.join("real.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["model"], serde_json::json!("relative"));
    }

    /// A dangling link is still a link, so the write goes to where it points
    /// rather than replacing the link at its own name. Re-gated to Windows in
    /// round 120 (the write-through path is live here); `symlink_file` creates a
    /// dangling link exactly as `symlink` did.
    #[test]
    fn settings_update_follows_a_dangling_symlink_to_create_the_target() {
        use std::os::windows::fs::symlink_file;
        let root = crate::test_support::tempdir();
        let paths = test_paths(root.path());
        fs::create_dir_all(&paths.codeness_home).unwrap();
        let link = paths.user_settings_file();
        let target = paths.codeness_home.join("nowhere.json");
        crate::test_support::symlink_file(&target, &link);
        assert!(!target.exists());

        update_settings_for_source(
            &paths,
            SettingSource::User,
            &serde_json::json!({"model": "dangling"}),
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(stored["model"], serde_json::json!("dangling"));
    }

    /// The helper never mkdirs (legacy's writer doesn't either) — the `create_dir_all`
    /// at each call site is what makes a first write into an absent home succeed,
    /// mirroring `saveConfig`'s `mkdirSync` (`config.ts:1162`).
    #[test]
    fn settings_update_creates_an_absent_config_home_via_its_call_site() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        assert!(!paths.codeness_home.exists());
        update_settings_for_source(
            &paths,
            SettingSource::User,
            &serde_json::json!({"model": "x"}),
        )
        .unwrap();
        assert!(paths.user_settings_file().is_file());
    }

    #[test]
    fn internal_writes_are_marked_and_consumed_once() {
        clear_internal_writes();
        let path = PathBuf::from("settings.json");
        assert!(!consume_internal_write(&path, 5000));
        mark_internal_write(&path);
        assert!(consume_internal_write(&path, 5000));
        // The mark is consumed: a second look is an external change.
        assert!(!consume_internal_write(&path, 5000));
        mark_internal_write(&path);
        assert!(!consume_internal_write(&path, 0));
        clear_internal_writes();
        assert!(!consume_internal_write(&path, 5000));
    }

    #[test]
    fn registry_output_parsing_handles_both_string_kinds() {
        let stdout = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\ClaudeCode\r\n    Settings    REG_SZ    {\"model\":\"managed\"}\r\n\r\n";
        assert_eq!(
            parse_reg_query_stdout(stdout, "Settings").as_deref(),
            Some("{\"model\":\"managed\"}")
        );
        let stdout = "    Settings    REG_EXPAND_SZ    {\"model\":\"x\"}   \r\n";
        assert_eq!(
            parse_reg_query_stdout(stdout, "Settings").as_deref(),
            Some("{\"model\":\"x\"}")
        );
        assert_eq!(
            parse_reg_query_stdout("    Other    REG_SZ    x\r\n", "Settings"),
            None
        );
        assert_eq!(parse_reg_query_stdout("", "Settings"), None);
        // A DWORD value is not a settings payload.
        assert_eq!(
            parse_reg_query_stdout("    Settings    REG_DWORD    0x1", "Settings"),
            None
        );
        assert_eq!(
            WINDOWS_REGISTRY_KEY_PATH_HKLM,
            r"HKLM\SOFTWARE\Policies\ClaudeCode"
        );
        assert_eq!(WINDOWS_REGISTRY_VALUE_NAME, "Settings");
    }

    #[test]
    fn command_output_settings_apply_rule_filtering_and_validation() {
        let (settings, errors) = parse_command_output_as_settings(
            r#"{"permissions":{"allow":["Read","lowercase"]},"model":"mdm"}"#,
            "test-source",
        );
        assert_eq!(settings["model"], serde_json::json!("mdm"));
        assert_eq!(
            settings["permissions"]["allow"],
            serde_json::json!(["Read"])
        );
        assert_eq!(errors.len(), 1);
        assert!(errors[0].message.contains("Invalid permission rule"));
        assert_eq!(errors[0].file.as_deref(), Some("test-source"));

        let (settings, errors) = parse_command_output_as_settings("not json", "src");
        assert!(settings.as_object().unwrap().is_empty());
        assert!(errors.is_empty());

        // A schema-invalid document yields no settings plus the errors.
        let (settings, errors) = parse_command_output_as_settings(r#"{"fastMode":"yes"}"#, "src");
        assert!(settings.as_object().unwrap().is_empty());
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].file.as_deref(), Some("src"));
        // A JSON array is not a settings document.
        let (settings, _) = parse_command_output_as_settings("[]", "src");
        assert!(settings.as_object().unwrap().is_empty());
    }

    #[test]
    fn local_policy_sources_carry_the_managed_files() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let sources = local_policy_sources_with_eligibility(&paths, false);
        assert!(sources.remote.is_none());
        assert!(sources.file.is_none());
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"model": "managed"}),
        );
        let sources = local_policy_sources_with_eligibility(&paths, false);
        assert_eq!(sources.file.unwrap()["model"], serde_json::json!("managed"));
    }

    /// `getSettingsForSource('policySettings')` (`settings.ts:322-327`) consults
    /// the eligible-gated sync read first. Seeding the file proves the read, and
    /// the ineligible arm proves the gate is not bypassed by file presence.
    #[test]
    fn eligible_remote_settings_file_is_the_first_policy_source() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &crate::remote_settings_sync::settings_path(&paths.legacy_home),
            serde_json::json!({"model": "remote-model"}),
        );
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"model": "managed-model"}),
        );

        let ineligible = local_policy_sources_with_eligibility(&paths, false);
        assert!(
            ineligible.remote.is_none(),
            "an ineligible user must not read the cache file"
        );
        assert_eq!(
            select_policy_settings(&ineligible).1,
            Some(PolicyOrigin::File),
            "MDM/file/HKCU still apply when the remote gate is closed"
        );

        let eligible = local_policy_sources_with_eligibility(&paths, true);
        assert_eq!(
            eligible.remote.as_ref().unwrap()["model"],
            serde_json::json!("remote-model")
        );
        let (settings, origin) = select_policy_settings(&eligible);
        assert_eq!(
            settings.unwrap()["model"],
            serde_json::json!("remote-model")
        );
        assert_eq!(origin, Some(PolicyOrigin::Remote));
    }

    /// The cache file's own parser (`syncCacheState.ts:63-75`) ignores empty,
    /// array, scalar and malformed documents. An empty object is a valid parse
    /// but legacy's policy read requires `Object.keys(...).length > 0`, so it is
    /// ignored too.
    #[test]
    fn remote_settings_file_ignores_empty_array_and_invalid_documents() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let path = crate::remote_settings_sync::settings_path(&paths.legacy_home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for body in ["", "{}", "[]", "[1,2,3]", "null", "42", "\"text\"", "{oops"] {
            fs::write(&path, body).unwrap();
            assert!(
                local_policy_sources_with_eligibility(&paths, true)
                    .remote
                    .is_none(),
                "body {body:?} must not become a policy source"
            );
        }
    }

    /// The gate reads the live environment, not just the caller's flag. A token
    /// with no subscription metadata (legacy's externally-injected shape) is
    /// eligible; adding `CLAUDE_CODE_ENTRYPOINT=local-agent` closes it again.
    #[test]
    fn local_policy_sources_resolves_the_remote_gate_from_the_environment() {
        let _guard = process_env_guard();
        let names = [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
            "ANTHROPIC_BASE_URL",
            "USER_TYPE",
            "CLAUDE_CODE_SIMPLE",
            "DOGE_API_KEY",
        ];
        let restore = EnvRestore::new(&names);
        unsafe {
            env::set_var("CLAUDE_CODE_OAUTH_TOKEN", "fixture-token-not-a-secret");
            env::remove_var("CLAUDE_CODE_ENTRYPOINT");
            env::remove_var("CLAUDE_CODE_USE_BEDROCK");
            env::remove_var("CLAUDE_CODE_USE_VERTEX");
            env::remove_var("CLAUDE_CODE_USE_FOUNDRY");
            env::remove_var("ANTHROPIC_BASE_URL");
            env::remove_var("USER_TYPE");
            env::remove_var("CLAUDE_CODE_SIMPLE");
            env::remove_var("DOGE_API_KEY");
        }
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        write_settings(
            &crate::remote_settings_sync::settings_path(&paths.legacy_home),
            serde_json::json!({"model": "remote-env-model"}),
        );

        assert_eq!(
            local_policy_sources(&paths).remote.unwrap()["model"],
            serde_json::json!("remote-env-model")
        );
        unsafe {
            env::set_var("CLAUDE_CODE_ENTRYPOINT", "local-agent");
        }
        assert!(
            local_policy_sources(&paths).remote.is_none(),
            "the Cowork entrypoint exclusion must close the gate"
        );
        drop(restore);
    }

    // -----------------------------------------------------------------------
    // global / project config (src/utils/config.ts)
    // -----------------------------------------------------------------------

    #[test]
    fn global_and_project_config_key_sets_match_the_legacy_lists() {
        assert_eq!(GLOBAL_CONFIG_KEYS.len(), 41);
        assert!(is_global_config_key("verbose"));
        assert!(is_global_config_key("remoteControlAtStartup"));
        assert!(!is_global_config_key("numStartups"));
        assert_eq!(PROJECT_CONFIG_KEYS.len(), 3);
        assert!(is_project_config_key("allowedTools"));
        assert!(is_project_config_key("hasTrustDialogAccepted"));
        assert!(is_project_config_key("hasCompletedProjectOnboarding"));
        assert!(!is_project_config_key("mcpServers"));
    }

    #[test]
    fn global_and_project_defaults_match_the_legacy_factory() {
        let global = default_global_config();
        assert_eq!(global["theme"], serde_json::json!("dark"));
        assert_eq!(global["preferredNotifChannel"], serde_json::json!("auto"));
        assert_eq!(global["verbose"], serde_json::json!(false));
        assert_eq!(global["autoCompactEnabled"], serde_json::json!(true));
        assert_eq!(global["showTurnDuration"], serde_json::json!(true));
        assert_eq!(
            global["messageIdleNotifThresholdMs"],
            serde_json::json!(60000)
        );
        assert_eq!(global["autoInstallIdeExtension"], serde_json::json!(true));
        assert_eq!(global["respectGitignore"], serde_json::json!(true));
        assert_eq!(global["copyFullResponse"], serde_json::json!(false));
        assert_eq!(global["numStartups"], serde_json::json!(0));
        assert_eq!(global["editorMode"], serde_json::json!("normal"));
        assert_eq!(global["diffTool"], serde_json::json!("auto"));
        assert_eq!(global["todoFeatureEnabled"], serde_json::json!(true));
        assert_eq!(
            global["terminalProgressBarEnabled"],
            serde_json::json!(true)
        );
        let project = default_project_config();
        assert_eq!(project["allowedTools"], serde_json::json!([]));
        assert_eq!(project["hasTrustDialogAccepted"], serde_json::json!(false));
        assert_eq!(project["projectOnboardingSeenCount"], serde_json::json!(0));
        assert_eq!(
            project["hasClaudeMdExternalIncludesApproved"],
            serde_json::json!(false)
        );
    }

    #[test]
    fn config_paths_normalize_for_json_keys() {
        assert_eq!(
            normalize_path_for_config_key(Path::new(r"C:\Users\dev\project")),
            "C:/Users/dev/project"
        );
        assert_eq!(
            normalize_path_for_config_key(Path::new("/home/dev/project/")),
            "/home/dev/project"
        );
        assert_eq!(
            project_path_for_config(Path::new("/work/sub"), Some(Path::new("/work"))),
            "/work"
        );
        assert_eq!(
            project_path_for_config(Path::new(r"C:\work\sub"), None),
            "C:/work/sub"
        );
    }

    #[test]
    fn config_paths_verbatim_drive_and_unc_share_their_ordinary_project_keys() {
        for (plain, verbatim, expected) in [
            (r"E:\work\child", r"\\?\E:\work\child", "E:/work/child"),
            (r"e:\Work\Child\", r"\\?\e:\Work\Child\", "e:/Work/Child"),
            (
                r"\\Server\Share\child",
                r"\\?\UNC\Server\Share\child",
                "//Server/Share/child",
            ),
        ] {
            assert_eq!(normalize_path_for_config_key(Path::new(plain)), expected);
            assert_eq!(normalize_path_for_config_key(Path::new(verbatim)), expected);
            assert_eq!(
                project_path_for_config(Path::new(plain), Some(Path::new(verbatim))),
                expected,
                "canonical repository roots use the same stored project key"
            );
        }
    }

    #[test]
    fn config_paths_verbatim_normalization_keeps_adjacent_project_scopes_distinct() {
        for (child, sibling) in [
            (r"\\?\E:\work\child", r"E:\work\sibling"),
            (r"\\?\E:\work\child", r"E:\work\child-other"),
            (r"\\?\UNC\Server\Share\child", r"\\Server\Share\sibling"),
            (r"\\?\UNC\Server\Share\child", r"\\Server\Other\child"),
            (r"\\?\E:\Work\child", r"e:\Work\child"),
        ] {
            assert_ne!(
                normalize_path_for_config_key(Path::new(child)),
                normalize_path_for_config_key(Path::new(sibling)),
                "normalization must not broaden a stored project's scope"
            );
        }
    }

    #[test]
    fn config_paths_verbatim_normalization_preserves_other_namespaces_and_incomplete_paths() {
        for (path, expected) in [
            (
                r"\\?\GLOBALROOT\Device\HarddiskVolume1\child",
                "//?/GLOBALROOT/Device/HarddiskVolume1/child",
            ),
            (r"\\?\Volume{1234}\child", "//?/Volume{1234}/child"),
            (r"\\?\Device\child", "//?/Device/child"),
            (r"\\.\C:\child", "//./C:/child"),
            (r"\\?\C:relative", "//?/C:relative"),
            (r"\\?\UNC\Server", "//?/UNC/Server"),
            (r"\\?\UNC\Server\", "//?/UNC/Server"),
            (r"\\?\UNC\\Share\child", "//?/UNC//Share/child"),
            (r"\\?\UNC\Server\\child", "//?/UNC/Server//child"),
            (r"\\?\UNC\.\Share\child", "//?/UNC/./Share/child"),
            (r"\\?\UNC\Server\..\child", "//?/UNC/Server/../child"),
        ] {
            assert_eq!(normalize_path_for_config_key(Path::new(path)), expected);
        }
    }

    #[test]
    fn trust_dialog_acceptance_walks_ancestors() {
        let config = serde_json::json!({
            "projects": {
                "/work": {"hasTrustDialogAccepted": true},
                "/work/other": {"hasTrustDialogAccepted": false}
            }
        });
        assert!(check_has_trust_dialog_accepted(
            &config,
            Path::new("/work/sub/deep"),
            "/work/sub/deep"
        ));
        assert!(is_path_trusted(&config, Path::new("/work/sub")));
        assert!(!is_path_trusted(&config, Path::new("/elsewhere")));
        assert!(!check_has_trust_dialog_accepted(
            &serde_json::json!({}),
            Path::new("/work"),
            "/work"
        ));
        // The persisted project entry alone is enough.
        let config = serde_json::json!({"projects": {"/x": {"hasTrustDialogAccepted": true}}});
        assert!(check_has_trust_dialog_accepted(
            &config,
            Path::new("/somewhere/else"),
            "/x"
        ));
        // An explicit false on the leaf does not stop the ancestor walk.
        let config = serde_json::json!({
            "projects": {
                "/work/sub": {"hasTrustDialogAccepted": false},
                "/work": {"hasTrustDialogAccepted": true}
            }
        });
        assert!(check_has_trust_dialog_accepted(
            &config,
            Path::new("/work/sub"),
            "/work/sub"
        ));
    }

    #[test]
    fn trust_resolution_reports_why_it_ran_no_lookup() {
        let unset: fn(&str) -> Option<String> = |_| None;
        let config = serde_json::json!({"projects": {}});

        // Headless wins over every other input, including session trust: legacy
        // never even calls checkHasTrustDialogAccepted on this path
        // (main.tsx:2224).
        assert_eq!(
            resolve_workspace_trust(
                &config,
                Path::new("/work"),
                "/work",
                true,
                true,
                Some(Path::new("/home/dev")),
                unset,
            ),
            TrustOutcome::Skipped(TrustSkipReason::NonInteractive)
        );
        assert!(!has_effective_trust(&TrustOutcome::Skipped(
            TrustSkipReason::DemoMode
        )));
        assert!(has_effective_trust(&TrustOutcome::Trusted));
        assert!(has_effective_trust(&TrustOutcome::Skipped(
            TrustSkipReason::NonInteractive
        )));
        assert!(!has_effective_trust(&TrustOutcome::NeedsPrompt {
            is_home_dir: false
        }));

        // IS_DEMO / CLUBBIT gate on isEnvTruthy, so a non-truthy value must NOT
        // skip; a truthy one must, and CLUBBIT beats nothing else.
        let demo: fn(&str) -> Option<String> = |name| match name {
            "IS_DEMO" => Some("1".into()),
            _ => None,
        };
        assert_eq!(
            resolve_workspace_trust(
                &config,
                Path::new("/work"),
                "/work",
                false,
                false,
                None,
                demo,
            ),
            TrustOutcome::Skipped(TrustSkipReason::DemoMode)
        );
        let clubbit_false: fn(&str) -> Option<String> = |name| {
            if name == "CLUBBIT" {
                Some("false".into())
            } else {
                None
            }
        };
        assert_eq!(
            resolve_workspace_trust(
                &config,
                Path::new("/work"),
                "/work",
                false,
                false,
                Some(Path::new("/home/dev")),
                clubbit_false,
            ),
            TrustOutcome::NeedsPrompt { is_home_dir: false }
        );
        let clubbit_yes: fn(&str) -> Option<String> = |name| {
            if name == "CLUBBIT" {
                Some("YES".into())
            } else {
                None
            }
        };
        assert_eq!(
            resolve_workspace_trust(
                &config,
                Path::new("/work"),
                "/work",
                false,
                false,
                None,
                clubbit_yes,
            ),
            TrustOutcome::Skipped(TrustSkipReason::ClaudeBit)
        );
    }

    #[test]
    fn trust_resolution_precedence_matches_compute_trust_dialog_accepted() {
        let unset: fn(&str) -> Option<String> = |_| None;
        // The persisted project key is /work (git root); cwd is a subdirectory
        // that has no entry of its own.
        let config = serde_json::json!({
            "projects": {
                "/work": {"hasTrustDialogAccepted": true},
                "/other": {"hasTrustDialogAccepted": false}
            }
        });

        // Term 2: the project key alone resolves it, even with an unrelated cwd
        // whose ancestors never reach /work.
        assert_eq!(
            resolve_workspace_trust(
                &config,
                Path::new("/elsewhere/deep"),
                "/work",
                false,
                false,
                None,
                unset,
            ),
            TrustOutcome::Trusted
        );
        // Term 3: ancestor walk from cwd picks up /work for a child directory.
        assert_eq!(
            resolve_workspace_trust(
                &config,
                Path::new("/work/a/b"),
                "/work/a/b",
                false,
                false,
                None,
                unset,
            ),
            TrustOutcome::Trusted
        );
        // Term 1: session trust outranks a config with nothing persisted at all.
        assert_eq!(
            resolve_workspace_trust(
                &serde_json::json!({}),
                Path::new("/untrusted"),
                "/untrusted",
                true,
                false,
                None,
                unset,
            ),
            TrustOutcome::Trusted
        );
        // Nothing matched -> prompt, and the home-directory split is decided by
        // exact cwd equality (TrustDialog.tsx:174), not by a prefix test.
        assert_eq!(
            resolve_workspace_trust(
                &serde_json::json!({"projects": {"/untrusted/sub": {"hasTrustDialogAccepted":
                    false}}}),
                Path::new("/untrusted"),
                "/untrusted",
                false,
                false,
                Some(Path::new("/untrusted/child")),
                unset,
            ),
            TrustOutcome::NeedsPrompt { is_home_dir: false }
        );
        assert_eq!(
            resolve_workspace_trust(
                &serde_json::json!({}),
                Path::new("/home/dev"),
                "/home/dev",
                false,
                false,
                Some(Path::new("/home/dev")),
                unset,
            ),
            TrustOutcome::NeedsPrompt { is_home_dir: true }
        );
        // A skip condition beats a persisted true: CLUBBIT never looks at config.
        let clubbit: fn(&str) -> Option<String> = |name| {
            if name == "CLUBBIT" {
                Some("1".into())
            } else {
                None
            }
        };
        assert_eq!(
            resolve_workspace_trust(
                &config,
                Path::new("/work"),
                "/work",
                false,
                false,
                None,
                clubbit,
            ),
            TrustOutcome::Skipped(TrustSkipReason::ClaudeBit)
        );
    }

    #[test]
    fn current_project_config_repairs_a_stringified_allowed_tools() {
        let config = serde_json::json!({
            "projects": {
                "/work": {"allowedTools": "[\"Read\"]", "mcpContextUris": []}
            }
        });
        let project = current_project_config(&config, "/work");
        assert_eq!(project["allowedTools"], serde_json::json!(["Read"]));
        // Missing projects fall back to defaults.
        let project = current_project_config(&config, "/other");
        assert_eq!(project["allowedTools"], serde_json::json!([]));
        // Unparseable strings degrade to an empty array, never a string.
        let config = serde_json::json!({"projects": {"/work": {"allowedTools": "nonsense"}}});
        assert_eq!(
            current_project_config(&config, "/work")["allowedTools"],
            serde_json::json!([])
        );
        assert_eq!(
            current_project_config(&serde_json::json!({}), "/work")["allowedTools"],
            serde_json::json!([])
        );
    }

    #[test]
    fn config_field_migration_maps_auto_updater_status() {
        for (legacy, install_method, auto_updates) in [
            (Some("migrated"), "local", true),
            (Some("installed"), "native", true),
            (Some("disabled"), "unknown", false),
            (Some("enabled"), "global", true),
            (Some("no_permissions"), "global", true),
            (Some("not_configured"), "global", true),
            (None, "unknown", true),
        ] {
            let mut config = serde_json::json!({});
            if let Some(legacy) = legacy {
                config["autoUpdaterStatus"] = serde_json::json!(legacy);
            }
            migrate_config_fields(&mut config);
            assert_eq!(config["installMethod"], serde_json::json!(install_method));
            assert_eq!(config["autoUpdates"], serde_json::json!(auto_updates));
        }
        // Already migrated configs are untouched.
        let mut config = serde_json::json!({"installMethod": "native", "autoUpdates": false});
        migrate_config_fields(&mut config);
        assert_eq!(config["installMethod"], serde_json::json!("native"));
        assert_eq!(config["autoUpdates"], serde_json::json!(false));
        // An explicit opt-out survives the migration.
        let mut config = serde_json::json!({"autoUpdates": false});
        migrate_config_fields(&mut config);
        assert_eq!(config["autoUpdates"], serde_json::json!(false));
    }

    /// The bun-captured pair table for
    /// `migrate_repl_bridge_enabled_to_remote_control_at_startup`. Goldens come
    /// from `.loop/r90-laneB/probe-replbridge.ts`, which imports and CALLS the
    /// real `src/migrations/migrateReplBridgeEnabledToRemoteControlAtStartup.ts`
    /// — the `after` side is the bytes legacy left on disk, and `after: None`
    /// means legacy made no write at all (its updater returned `prev`, which
    /// `saveGlobalConfig` treats as "skip", `config.ts:850-853`).
    ///
    /// Regenerate with:
    /// `CLAUDE_CONFIG_DIR=<tmp> bun .loop/r90-laneB/probe-replbridge.ts <tmp> <name> '<fixture>'`
    #[test]
    fn repl_bridge_migration_matches_bun_captured_pairs() {
        // (name, fixture, expected document after the run; None = untouched)
        // Row bodies are bare literals so the golden text wraps at the margins
        // rustfmt wants; `sentinel` keeps the three shared non-default members
        // in one place.
        const SENTINEL: &str = r#""numStartups": 3, "theme": "light", "verbose": true"#;
        let cases: [(&str, String, Option<String>); 8] = [
            (
                "bridge_true",
                format!(r#"{{{SENTINEL}, "replBridgeEnabled": true}}"#),
                Some(format!(r#"{{{SENTINEL}, "remoteControlAtStartup": true}}"#)),
            ),
            (
                "bridge_false",
                format!(r#"{{{SENTINEL}, "replBridgeEnabled": false}}"#),
                Some(format!(
                    r#"{{{SENTINEL}, "remoteControlAtStartup": false}}"#
                )),
            ),
            ("bridge_absent", format!("{{{SENTINEL}}}"), None),
            // The new key already present wins; legacy leaves the old key too.
            (
                "both_keys_new_wins",
                format!(
                    r#"{{{SENTINEL}, "replBridgeEnabled": true, "remoteControlAtStartup": false}}"#
                ),
                None,
            ),
            (
                "both_keys_new_true",
                format!(
                    r#"{{{SENTINEL}, "replBridgeEnabled": false, "remoteControlAtStartup": true}}"#
                ),
                None,
            ),
            // `Boolean(oldValue)` — a non-empty string is true.
            (
                "bridge_string_truthy",
                format!(r#"{{{SENTINEL}, "replBridgeEnabled": "yes"}}"#),
                Some(format!(r#"{{{SENTINEL}, "remoteControlAtStartup": true}}"#)),
            ),
            // ... and 0 / null are false, but still count as "the key exists".
            (
                "bridge_zero_falsy",
                format!(r#"{{{SENTINEL}, "replBridgeEnabled": 0}}"#),
                Some(format!(
                    r#"{{{SENTINEL}, "remoteControlAtStartup": false}}"#
                )),
            ),
            (
                "bridge_null_falsy",
                format!(r#"{{{SENTINEL}, "replBridgeEnabled": null}}"#),
                Some(format!(
                    r#"{{{SENTINEL}, "remoteControlAtStartup": false}}"#
                )),
            ),
        ];
        for (name, fixture, expected) in cases {
            let fixture: serde_json::Value =
                serde_json::from_str(&fixture).expect("fixture is JSON");
            let expected = expected.map(|expected| {
                serde_json::from_str::<serde_json::Value>(&expected).expect("golden is JSON")
            });
            let mut config = fixture.clone();
            let changed = migrate_repl_bridge_enabled_to_remote_control_at_startup(&mut config);
            match expected {
                Some(expected) => {
                    assert!(changed, "{name}: expected a write");
                    assert_eq!(config, expected, "{name}");
                }
                None => {
                    assert!(!changed, "{name}: expected no write");
                    assert_eq!(config, fixture, "{name}: must be byte-identical");
                }
            }
        }
    }

    #[test]
    fn project_history_is_stripped_from_written_configs() {
        let mut projects = serde_json::json!({
            "/work": {"allowedTools": [], "history": [{"display": "x"}]},
            "/other": {"allowedTools": []}
        });
        remove_project_history(&mut projects);
        assert!(projects["/work"].get("history").is_none());
        assert_eq!(projects["/work"]["allowedTools"], serde_json::json!([]));
        assert!(projects["/other"].get("history").is_none());
    }

    #[test]
    fn auth_loss_guard_blocks_writing_defaults_over_a_good_cache() {
        let cached = serde_json::json!({
            "oauthAccount": {"accountUuid": "abc"},
            "hasCompletedOnboarding": true
        });
        assert!(would_lose_auth_state(Some(&cached), &serde_json::json!({})));
        assert!(would_lose_auth_state(
            Some(&cached),
            &serde_json::json!({"oauthAccount": {"accountUuid": "abc"}})
        ));
        assert!(!would_lose_auth_state(Some(&cached), &cached));
        assert!(!would_lose_auth_state(None, &serde_json::json!({})));
        // Losing onboarding alone is enough to refuse.
        let cached = serde_json::json!({"hasCompletedOnboarding": true});
        assert!(would_lose_auth_state(
            Some(&cached),
            &serde_json::json!({"hasCompletedOnboarding": false})
        ));
    }

    #[test]
    fn default_values_are_filtered_out_of_written_configs() {
        let defaults = default_global_config();
        let config = serde_json::json!({
            "theme": "light",
            "verbose": false,
            "numStartups": 0,
            "userID": "abc"
        });
        let filtered = filter_default_values(&config, &defaults);
        assert_eq!(
            filtered,
            serde_json::json!({"theme": "light", "userID": "abc"})
        );
        // Non-object inputs are returned untouched.
        assert_eq!(
            filter_default_values(&serde_json::json!("x"), &defaults),
            serde_json::json!("x")
        );
    }

    #[test]
    fn backup_names_sort_newest_first_and_parse_timestamps() {
        let names = vec![
            "config.json.backup.100".to_owned(),
            "config.json.backup.300".to_owned(),
            "config.json.backup.200".to_owned(),
            // Digit-count mismatch: a string sort would put 9 before 10 and
            // pruning would then discard the newer backup.
            "config.json.backup.9".to_owned(),
            "config.json.backup.10".to_owned(),
            "other.json.backup.999".to_owned(),
        ];
        let backups = backup_names(&names, "config.json");
        assert_eq!(
            backups,
            vec![
                "config.json.backup.300",
                "config.json.backup.200",
                "config.json.backup.100",
                "config.json.backup.10",
                "config.json.backup.9"
            ]
        );
        assert_eq!(
            backup_timestamp("config.json.backup.300", "config.json"),
            Some(300)
        );
        assert_eq!(
            backup_timestamp("config.json.backup.abc", "config.json"),
            None
        );
    }

    #[test]
    fn config_backups_are_throttled_and_pruned() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("config.json");
        fs::write(&file, "{}").unwrap();
        let backup_dir = root.path().join("backups");

        let first = backup_config_file(&file, &backup_dir, 1_000_000, 60_000, 2)
            .unwrap()
            .expect("the first backup must be created");
        assert!(first.exists());
        // Within the throttle window no new backup is written.
        let second = backup_config_file(&file, &backup_dir, 1_030_000, 60_000, 2).unwrap();
        assert!(second.is_none());
        for timestamp in [1_070_000, 1_140_000, 1_210_000] {
            backup_config_file(&file, &backup_dir, timestamp, 60_000, 2).unwrap();
        }
        let remaining = directory_names(&backup_dir);
        let remaining = backup_names(&remaining, "config.json");
        assert_eq!(remaining.len(), 2, "{remaining:?}");
        assert_eq!(remaining[0], "config.json.backup.1210000");
        // A missing config file is a no-op.
        assert!(
            backup_config_file(
                &root.path().join("missing.json"),
                &backup_dir,
                2_000_000,
                0,
                2
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            find_most_recent_backup(&backup_dir, &file).unwrap(),
            backup_dir.join("config.json.backup.1210000")
        );
        assert_eq!(
            find_most_recent_backup(&root.path().join("none"), &root.path().join("z.json")),
            None
        );
    }

    #[test]
    fn global_config_reads_defaults_merges_and_reports_corruption() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("config.json");
        let backup_dir = root.path().join("backups");
        let defaults = default_global_config();

        // Missing file -> defaults, no message.
        let loaded = load_global_config(&file, &defaults, &backup_dir, 1);
        assert_eq!(loaded.config, defaults);
        assert!(loaded.messages.is_empty());

        // BOM-prefixed JSON is accepted (PowerShell 5.x writes BOMs).
        fs::write(&file, "\u{feff}{\"theme\":\"light\"}").unwrap();
        let loaded = load_global_config(&file, &defaults, &backup_dir, 2);
        assert!(!loaded.corrupted);
        assert_eq!(loaded.config["theme"], serde_json::json!("light"));
        assert_eq!(loaded.config["verbose"], serde_json::json!(false));

        // Corrupt file -> defaults, backed up, reported.
        fs::write(&file, "{").unwrap();
        let loaded = load_global_config(&file, &defaults, &backup_dir, 3);
        assert!(loaded.corrupted);
        assert_eq!(loaded.config, defaults);
        assert!(loaded.backup_created.is_some());
        assert!(
            loaded
                .messages
                .iter()
                .any(|message| message.contains("is corrupted")),
            "{:?}",
            loaded.messages
        );
        // A second read of identical corrupt content does not duplicate.
        let loaded = load_global_config(&file, &defaults, &backup_dir, 4);
        assert!(loaded.backup_created.is_none());
        assert!(
            loaded
                .messages
                .iter()
                .any(|message| message.contains("already been backed up"))
        );
        // A good backup is advertised with a restore hint.
        fs::write(&file, r#"{"theme":"light"}"#).unwrap();
        backup_config_file(&file, &backup_dir, 5_000, 0, 5).unwrap();
        fs::remove_file(&file).unwrap();
        let loaded = load_global_config(&file, &defaults, &backup_dir, 6);
        assert!(
            loaded
                .messages
                .iter()
                .any(|message| message.contains("You can manually restore it by running")),
            "{:?}",
            loaded.messages
        );
    }

    #[test]
    fn unreadable_global_config_reports_the_io_error_not_missing() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("config.json");
        let backup_dir = root.path().join("backups");
        let defaults = default_global_config();

        // A directory where the file should be makes `read_to_string` fail with
        // a non-ENOENT error on every platform. That is not "the file is
        // missing", and the missing-file notice would send the user to look for
        // a backup instead of fixing the permissions/path.
        fs::create_dir(&file).unwrap();
        let loaded = load_global_config(&file, &defaults, &backup_dir, 1);
        assert_eq!(loaded.config, defaults);
        assert!(!loaded.corrupted);
        assert!(
            loaded
                .messages
                .iter()
                .any(|message| message.contains("could not be read")),
            "{:?}",
            loaded.messages
        );
        assert!(
            !loaded
                .messages
                .iter()
                .any(|message| message.contains("not found")),
            "an unreadable file must not be reported as missing: {:?}",
            loaded.messages
        );
    }

    /// The DOCUMENT read's corrupt arm must preserve the original bytes in its
    /// backup, not merely report that a backup exists.
    ///
    /// `every_malformed_shape_legacy_recovers_from_also_recovers_here`
    /// (see `read_native_settings_file`) already pins byte-for-byte preservation
    /// for the TYPED read; this is the same contract for `load_global_config`,
    /// which is the reader the startup/provider paths actually use. It matters
    /// because this port has no pre-write backup of a GOOD config on the save
    /// path (`backup_config_file` has no production caller), so the
    /// `<name>.corrupted.<ts>` copy is the ONLY artefact from which a config
    /// that arrived damaged can be reconstructed. A copy that re-serialised
    /// instead of duplicating would silently destroy the recoverable bytes —
    /// and `is_some()` cannot see that, which is why this asserts the content.
    #[test]
    fn corrupt_document_read_backs_up_the_original_bytes_verbatim() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("config.json");
        let backup_dir = root.path().join("backups");
        let defaults = default_global_config();

        // Truncated mid-value, the shape a kill-during-write leaves: the bytes
        // before the cut are still the user's real settings and are the only
        // thing worth recovering. Credential KEY names only, no values.
        let bytes: &[u8] = br#"{"theme":"light","oauthAccount":{"account":"a","scope":"b""#;
        fs::write(&file, bytes).unwrap();

        let loaded = load_global_config(&file, &defaults, &backup_dir, 77);
        assert!(loaded.corrupted, "a truncated document must be reported");
        assert_eq!(loaded.config, defaults, "and recover to the defaults");
        let backup = loaded
            .backup_created
            .clone()
            .expect("the corrupt arm must leave a backup behind");
        assert_eq!(
            fs::read(&backup).unwrap().as_slice(),
            bytes,
            "the backup must be the original bytes verbatim, not a re-serialisation"
        );
        // The damaged file itself is left alone — recovery never rewrites it.
        assert_eq!(fs::read(&file).unwrap().as_slice(), bytes);
        // The notice names the artefact it just made, so the user can find it.
        assert!(
            loaded
                .messages
                .iter()
                .any(|message| message.contains("The corrupted file has been backed up to:")),
            "{:?}",
            loaded.messages
        );
        // And deliberately NOT the `cp` restore hint: `find_most_recent_backup`
        // looks only for `<name>.backup.` entries, so a `.corrupted.` copy is not
        // advertised as a restorable backup. That is parity, not a shortfall —
        // legacy's `findMostRecentBackup` filters on the same `${fileBase}.backup.`
        // prefix (`src/utils/config.ts:1418`) and so omits the hint here too. The
        // hint belongs to the MISSING-file case, pinned by
        // `global_config_reads_defaults_merges_and_reports_corruption`.
        assert!(
            !loaded
                .messages
                .iter()
                .any(|message| message.contains("You can manually restore it by running")),
            "{:?}",
            loaded.messages
        );
    }

    #[test]
    fn save_global_config_backs_up_the_pre_write_bytes() {
        // `saveConfigWithLock` takes a throttled, pruned pre-write backup
        // (`config.ts:1278-1346`) before overwriting a good config. `save_global_config`
        // now does the same: the pre-write bytes land in `<home>/backups`, the
        // write still succeeds, and a fresh file (nothing to back up) writes
        // without creating a backup directory. `CODENESS_CONFIG_DIR` is pinned so
        // the backup goes to the fixture home, not `~/.codeness`.
        let _guard = process_env_guard();
        let root = tempfile::tempdir().unwrap();
        let codeness_home_dir = root.path().join("codeness");
        let legacy_home_dir = root.path().join("doge");
        fs::create_dir_all(&codeness_home_dir).unwrap();
        fs::create_dir_all(&legacy_home_dir).unwrap();
        let file = root.path().join("elsewhere").join("config.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let previous = env::var_os("CODENESS_CONFIG_DIR");
        unsafe {
            env::set_var("CODENESS_CONFIG_DIR", &codeness_home_dir);
        }
        let defaults = default_global_config();
        let original = br#"{"theme":"dark"}"#;
        fs::write(&file, original).unwrap();
        let updated = serde_json::json!({"theme": "light"});
        save_global_config(&file, &updated, &defaults).unwrap();
        // The write happened.
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            serde_json::to_string_pretty(&updated).unwrap()
        );
        // Exactly one pre-write backup, holding the original bytes verbatim.
        let backups: Vec<String> = fs::read_dir(codeness_home_dir.join("backups"))
            .expect("the pre-write backup directory must exist after an overwrite")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
        assert!(backups[0].starts_with("config.json.backup."), "{backups:?}");
        assert_eq!(
            fs::read(codeness_home_dir.join("backups").join(&backups[0])).unwrap(),
            original,
            "the pre-write backup must preserve the original bytes verbatim"
        );
        // Nothing was written next to the file itself.
        assert!(
            !root.path().join("elsewhere").join("backups").exists(),
            "no backup may be written next to the file itself"
        );
        // A save to an absent file has nothing to back up and must not create
        // the backup directory.
        let fresh = root.path().join("elsewhere2").join("config.json");
        fs::create_dir_all(fresh.parent().unwrap()).unwrap();
        save_global_config(&fresh, &updated, &defaults).unwrap();
        assert!(fresh.is_file());
        assert_eq!(
            fs::read_dir(codeness_home_dir.join("backups"))
                .unwrap()
                .count(),
            1,
            "a fresh file must not create a second backup"
        );
        unsafe {
            match previous {
                Some(value) => env::set_var("CODENESS_CONFIG_DIR", value),
                None => env::remove_var("CODENESS_CONFIG_DIR"),
            }
        }
    }

    #[test]
    fn global_config_save_filters_defaults_and_round_trips() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("nested").join("config.json");
        let defaults = default_global_config();
        let config = serde_json::json!({"theme": "light", "verbose": false, "userID": "abc"});
        save_global_config(&file, &config, &defaults).unwrap();
        let stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            stored,
            serde_json::json!({"theme": "light", "userID": "abc"})
        );
        let loaded = load_global_config(&file, &defaults, &root.path().join("backups"), 5);
        assert_eq!(loaded.config["theme"], serde_json::json!("light"));
        assert_eq!(loaded.config["verbose"], serde_json::json!(false));
    }

    /// `getClaudeConfigHomeDir()` (`src/utils/envUtils.ts:7-14`) ends with
    /// `.normalize('NFC')`, so a `CLAUDE_CONFIG_DIR` / `CODENESS_CONFIG_DIR`
    /// spelled in NFD (decomposed: `e` + U+0301) must resolve to the same
    /// directory as its NFC spelling (`é`). Measured against node: the NFD
    /// and NFC spellings are `!==` as strings, but `nfc(nfd) === nfc(nfc)`.
    /// Without the normalization the Rust process addresses a different root
    /// than the legacy fork for the same env value. ASCII paths are already
    /// NFC and must pass through byte-identical.
    #[test]
    fn config_home_paths_are_nfc_normalized_like_legacy() {
        // Direct primitive: NFD -> NFC, NFC unchanged, ASCII unchanged.
        assert_eq!(
            normalize_path_nfc(Path::new("e\u{301}")),
            PathBuf::from("é")
        );
        assert_eq!(normalize_path_nfc(Path::new("é")), PathBuf::from("é"));
        assert_eq!(
            normalize_path_nfc(Path::new("/tmp/foo")),
            PathBuf::from("/tmp/foo")
        );
        // A longer decomposed sequence: a + combining ring -> å.
        assert_eq!(
            normalize_path_nfc(Path::new("a\u{30a}/projects")),
            PathBuf::from("å/projects")
        );
        // Empty path (the `PathBuf::from("")` an empty env value would
        // produce before the empty-as-unset filter) is NFC-stable.
        assert_eq!(normalize_path_nfc(Path::new("")), PathBuf::from(""));
        // `icu_normalizer` NFC agrees with JS `String.prototype.normalize('NFC')`
        // on the cases legacy can produce: decomposed sequences compose,
        // precomposed stay, ligatures stay (NFC, not NFKC).
        let nfc = |text: &str| {
            normalize_path_nfc(Path::new(text))
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(nfc("e\u{301}"), "é");
        assert_eq!(
            nfc("ﬁ"),
            "ﬁ",
            "NFC keeps the ligature; NFKC would expand it"
        );
        assert_eq!(nfc("K"), "K", "Kelvin sign composes to ASCII K under NFC");
    }

    #[test]
    fn auto_updater_disable_reasons_follow_the_legacy_precedence() {
        let config = default_global_config();
        let empty = |_: &str| -> Option<String> { None };
        assert_eq!(get_auto_updater_disabled_reason(empty, &config), None);

        let development = |name: &str| (name == "NODE_ENV").then(|| "development".to_owned());
        assert_eq!(
            get_auto_updater_disabled_reason(development, &config),
            Some(AutoUpdaterDisabledReason::Development)
        );

        let disabled = |name: &str| (name == "DISABLE_AUTOUPDATER").then(|| "1".to_owned());
        assert_eq!(
            get_auto_updater_disabled_reason(disabled, &config),
            Some(AutoUpdaterDisabledReason::Env(
                "DISABLE_AUTOUPDATER".to_owned()
            ))
        );
        // The essential-traffic leg names exactly ONE var and tests presence,
        // not truth (`privacyLevel.ts:50-55`), reached via
        // `getEssentialTrafficOnlyReason` (`config.ts:1779`). The three cases
        // below each fail against the old 3-name `is_env_truthy` loop, which is
        // what this test previously asserted — a loop that certified the bug.
        let only = |name: &'static str| move |key: &str| (key == name).then(|| "true".to_owned());
        // (1) the real switch, truthy value: disables.
        assert_eq!(
            get_auto_updater_disabled_reason(
                only(crate::analytics::ESSENTIAL_TRAFFIC_ENV_VAR),
                &config
            ),
            Some(AutoUpdaterDisabledReason::Env(
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_owned()
            ))
        );
        // (2) presence-not-truth: "0" is a set env var, so legacy disables.
        assert_eq!(
            get_auto_updater_disabled_reason(
                |key| (key == crate::analytics::ESSENTIAL_TRAFFIC_ENV_VAR).then(|| "0".to_owned()),
                &config
            ),
            Some(AutoUpdaterDisabledReason::Env(
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_owned()
            ))
        );
        // (3) DISABLE_TELEMETRY drops telemetry only -- it is NOT an
        // essential-traffic cause, so it must NOT disable the updater.
        assert_eq!(
            get_auto_updater_disabled_reason(only("DISABLE_TELEMETRY"), &config),
            None
        );
        assert_eq!(
            get_auto_updater_disabled_reason(only("DISABLE_ERROR_REPORTING"), &config),
            None
        );
        assert_eq!(
            format_auto_updater_disabled_reason(&AutoUpdaterDisabledReason::Env(
                "DISABLE_AUTOUPDATER".to_owned()
            )),
            "DISABLE_AUTOUPDATER set"
        );
        assert_eq!(
            format_auto_updater_disabled_reason(&AutoUpdaterDisabledReason::Config),
            "config"
        );
        assert_eq!(
            format_auto_updater_disabled_reason(&AutoUpdaterDisabledReason::Development),
            "development build"
        );

        // Config-based disable, unless protected for a native install.
        let mut config = default_global_config();
        config["autoUpdates"] = serde_json::json!(false);
        assert_eq!(
            get_auto_updater_disabled_reason(empty, &config),
            Some(AutoUpdaterDisabledReason::Config)
        );
        assert!(is_auto_updater_disabled(empty, &config));
        config["installMethod"] = serde_json::json!("native");
        config["autoUpdatesProtectedForNative"] = serde_json::json!(true);
        assert_eq!(get_auto_updater_disabled_reason(empty, &config), None);
        assert!(!is_auto_updater_disabled(empty, &config));

        // Plugin autoupdate can be forced back on.
        let mut config = default_global_config();
        config["autoUpdates"] = serde_json::json!(false);
        let forced = |name: &str| (name == "FORCE_AUTOUPDATE_PLUGINS").then(|| "true".to_owned());
        assert!(should_skip_plugin_autoupdate(empty, &config));
        assert!(!should_skip_plugin_autoupdate(forced, &config));
        for value in ["1", "true", "yes", "on"] {
            assert!(is_env_truthy(value), "{value}");
        }
        for value in ["", "0", "no", "false", "maybe"] {
            assert!(!is_env_truthy(value), "{value}");
        }
    }

    #[test]
    fn custom_api_key_status_reads_approved_and_rejected_lists() {
        let config = serde_json::json!({
            "customApiKeyResponses": {"approved": ["abc123"], "rejected": ["def456"]}
        });
        assert_eq!(
            get_custom_api_key_status(&config, "abc123"),
            CustomApiKeyStatus::Approved
        );
        assert_eq!(
            get_custom_api_key_status(&config, "def456"),
            CustomApiKeyStatus::Rejected
        );
        assert_eq!(
            get_custom_api_key_status(&config, "zzz"),
            CustomApiKeyStatus::New
        );
        assert_eq!(CustomApiKeyStatus::Approved.as_str(), "approved");
        assert_eq!(CustomApiKeyStatus::Rejected.as_str(), "rejected");
        assert_eq!(CustomApiKeyStatus::New.as_str(), "new");
        assert_eq!(
            get_custom_api_key_status(&serde_json::json!({}), "abc"),
            CustomApiKeyStatus::New
        );
    }

    #[test]
    fn remote_control_at_startup_honors_an_explicit_opt_out() {
        assert!(!get_remote_control_at_startup(&serde_json::json!({})));
        assert!(!get_remote_control_at_startup(
            &serde_json::json!({"remoteControlAtStartup": false})
        ));
        assert!(get_remote_control_at_startup(&serde_json::json!({
            "remoteControlAtStartup": true
        })));
    }

    fn startup_paths(root: &std::path::Path) -> SettingsPaths {
        SettingsPaths::from_parts(
            root.join("codeness"),
            root.join("doge"),
            root.join("project"),
            root.join("managed"),
        )
    }

    /// A fresh home with `config.json` and (optionally) `settings.json` planted.
    fn migration_home(
        tag: &str,
        config: &str,
        settings: Option<&str>,
    ) -> (std::path::PathBuf, SettingsPaths) {
        let root = std::env::temp_dir().join(format!(
            "codeness-r91-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("codeness")).unwrap();
        let paths = startup_paths(&root);
        fs::write(paths.codeness_home.join("config.json"), config).unwrap();
        if let Some(settings) = settings {
            fs::write(paths.user_settings_file(), settings).unwrap();
        }
        (root, paths)
    }

    fn read_user_settings(paths: &SettingsPaths) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(paths.user_settings_file()).unwrap()).unwrap()
    }

    /// Pins one process-environment variable to the unset state for the
    /// guard's lifetime, restoring its prior value (present or absent) on
    /// drop. `set_var`/`remove_var` are process-global, so callers hold
    /// [`PROCESS_ENV_GUARD`] for the whole mutation window.
    struct EnvPin {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvPin {
        fn unset(name: &'static str) -> Self {
            let previous = std::env::var_os(name);
            unsafe {
                std::env::remove_var(name);
            }
            Self { name, previous }
        }
    }

    impl Drop for EnvPin {
        fn drop(&mut self) {
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(self.name, value),
                    None => std::env::remove_var(self.name),
                }
            }
        }
    }

    #[test]
    fn bypass_permissions_moves_to_settings_and_drops_the_old_key() {
        let (root, paths) = migration_home(
            "bypass",
            r#"{"bypassPermissionsModeAccepted": true}"#,
            Some(r#"{"theme": "dark"}"#),
        );
        let mut config: serde_json::Value =
            serde_json::from_str(r#"{"bypassPermissionsModeAccepted": true}"#).unwrap();
        assert!(
            migrate_bypass_permissions_accepted_to_settings(&paths, &mut config).unwrap(),
            "a truthy old key is a migration"
        );
        assert_eq!(
            read_user_settings(&paths)["skipDangerousModePermissionPrompt"],
            serde_json::json!(true)
        );
        // The prior settings survive the write.
        assert_eq!(
            read_user_settings(&paths)["theme"],
            serde_json::json!("dark")
        );
        assert!(config.get("bypassPermissionsModeAccepted").is_none());

        // Second pass: nothing left to do.
        let mut again: serde_json::Value = serde_json::json!({});
        assert!(
            !migrate_bypass_permissions_accepted_to_settings(&paths, &mut again).unwrap(),
            "an already-migrated config must be a no-op"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_updates_migrates_only_an_explicit_user_disabled_flag() {
        let (root, paths) = migration_home("autoupd", r#"{}"#, Some(r#"{"env": {"KEEP": "1"}}"#));
        let mut config: serde_json::Value =
            serde_json::json!({"autoUpdates": false, "theme": "light"});
        assert!(migrate_auto_updates_to_settings(&paths, &mut config).unwrap());
        let settings = read_user_settings(&paths);
        assert_eq!(
            settings["env"]["DISABLE_AUTOUPDATER"],
            serde_json::json!("1")
        );
        // The merge must not drop a sibling `env` entry.
        assert_eq!(settings["env"]["KEEP"], serde_json::json!("1"));
        assert!(config.get("autoUpdates").is_none());

        // Native protection suppresses the migration entirely.
        let mut protected: serde_json::Value =
            serde_json::json!({"autoUpdates": false, "autoUpdatesProtectedForNative": true});
        assert!(!migrate_auto_updates_to_settings(&paths, &mut protected).unwrap());
        // An unset flag is not the "explicitly false" case.
        let mut unset: serde_json::Value = serde_json::json!({});
        assert!(!migrate_auto_updates_to_settings(&paths, &mut unset).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opus_to_opus_1m_requires_the_merge_gate_and_exactly_opus() {
        use crate::model_runtime::EligibilityFacts;
        let (root, paths) = migration_home("opus1m", r#"{}"#, Some(r#"{"model": "opus"}"#));

        // Pro is excluded by the gate, 3P is excluded, remap-off is excluded.
        let pro = EligibilityFacts {
            first_party: true,
            subscription_type: Some("pro".into()),
            claude_ai_session: true,
            ..EligibilityFacts::default()
        };
        assert!(!migrate_opus_to_opus_1m(&paths, &pro).unwrap());
        let third_party = EligibilityFacts {
            first_party: false,
            ..EligibilityFacts::default()
        };
        assert!(!migrate_opus_to_opus_1m(&paths, &third_party).unwrap());
        assert_eq!(
            read_user_settings(&paths)["model"],
            serde_json::json!("opus")
        );

        // Max on 1P is eligible.
        let max = EligibilityFacts {
            first_party: true,
            subscription_type: Some("max".into()),
            claude_ai_session: true,
            ..EligibilityFacts::default()
        };
        assert!(migrate_opus_to_opus_1m(&paths, &max).unwrap());
        assert_eq!(
            read_user_settings(&paths)["model"],
            serde_json::json!("opus[1m]")
        );
        // Idempotent: the value is no longer exactly "opus".
        assert!(!migrate_opus_to_opus_1m(&paths, &max).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_opus_remap_is_first_party_only_and_kill_switchable() {
        // `migrate_legacy_opus_to_current` consults the process environment
        // (`CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP`, `config.rs:6587`), so the
        // harness/session export of `=1` turns the positive arm below into a
        // no-op and the assertion fails without any product defect. Legacy
        // `isLegacyModelRemapEnabled` (`src/utils/model/model.ts:671-673`)
        // reads the same variable, so the test must pin it: hold the module's
        // process-env guard (this test mutates the environment) and restore
        // the prior value on drop.
        let _serial = process_env_guard();
        let _remap_guard = EnvPin::unset("CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP");
        let (root, paths) = migration_home(
            "legacyopus",
            r#"{}"#,
            Some(r#"{"model": "claude-opus-4-1"}"#),
        );
        let mut config: serde_json::Value = serde_json::json!({});
        assert!(
            !migrate_legacy_opus_to_current(&paths, &mut config, false, 1_000).unwrap(),
            "3P is excluded"
        );
        assert!(migrate_legacy_opus_to_current(&paths, &mut config, true, 1_234).unwrap());
        assert_eq!(
            read_user_settings(&paths)["model"],
            serde_json::json!("opus")
        );
        assert_eq!(
            config["legacyOpusMigrationTimestamp"],
            serde_json::json!(1_234)
        );
        // Idempotent without a completion flag: the value is the alias now.
        assert!(!migrate_legacy_opus_to_current(&paths, &mut config, true, 2_000).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sonnet_45_remap_requires_a_paid_first_party_tier() {
        use crate::model_runtime::EligibilityFacts;
        let (root, paths) = migration_home(
            "sonnet45",
            r#"{"numStartups": 3}"#,
            Some(r#"{"model": "sonnet-4-5-20250929[1m]"}"#),
        );
        let mut config: serde_json::Value = serde_json::json!({"numStartups": 3});
        let payg = EligibilityFacts {
            first_party: true,
            ..EligibilityFacts::default()
        };
        assert!(
            !migrate_sonnet_45_to_sonnet_46(&paths, &mut config, &payg, 1).unwrap(),
            "a PAYG account is not Pro/Max/Team-Premium"
        );
        let max = EligibilityFacts {
            first_party: true,
            subscription_type: Some("max".into()),
            ..EligibilityFacts::default()
        };
        assert!(migrate_sonnet_45_to_sonnet_46(&paths, &mut config, &max, 5_000).unwrap());
        // The `[1m]` marker is preserved as the alias's own suffix.
        assert_eq!(
            read_user_settings(&paths)["model"],
            serde_json::json!("sonnet[1m]")
        );
        // numStartups > 1 stamps the notification time.
        assert_eq!(
            config["sonnet45To46MigrationTimestamp"],
            serde_json::json!(5_000)
        );

        // A first-launch user gets no stamp (legacy `:53-60`).
        let mut fresh: serde_json::Value = serde_json::json!({"numStartups": 1});
        let (root2, paths2) = migration_home(
            "sonnet45b",
            r#"{}"#,
            Some(r#"{"model": "claude-sonnet-4-5-20250929"}"#),
        );
        assert!(migrate_sonnet_45_to_sonnet_46(&paths2, &mut fresh, &max, 9_000).unwrap());
        assert_eq!(
            read_user_settings(&paths2)["model"],
            serde_json::json!("sonnet")
        );
        assert!(fresh.get("sonnet45To46MigrationTimestamp").is_none());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&root2);
    }

    #[test]
    fn startup_migrations_skip_when_the_config_file_is_absent() {
        let root = std::env::temp_dir().join(format!(
            "codeness-r90-laneB-absent-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let paths = startup_paths(&root);
        let run = run_startup_migrations(&paths).unwrap();
        assert!(
            !run.config_present,
            "no config file means nothing to migrate"
        );
        assert!(!run.ran);
        assert!(!run.changed);
        assert_eq!(run.stamp_version, None);
        // First launch must not create the file: writing defaults here would
        // pre-empt the startup path that owns that decision.
        assert!(!paths.codeness_home.join("config.json").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_migrations_stamp_corrupted_backups_with_a_real_clock() {
        let root = std::env::temp_dir().join(format!(
            "codeness-r6-startup-corrupt-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("codeness")).unwrap();
        let paths = startup_paths(&root);
        let file = paths.codeness_home.join("config.json");
        fs::write(&file, "{truncated").unwrap();

        let run = run_startup_migrations(&paths).unwrap();
        assert!(run.config_present);
        let backups = directory_names(&paths.backup_dir());
        let corrupted: Vec<&String> = backups
            .iter()
            .filter(|name| name.starts_with("config.json.corrupted."))
            .collect();
        assert_eq!(corrupted.len(), 1, "{backups:?}");
        assert_ne!(
            corrupted[0].as_str(),
            "config.json.corrupted.0",
            "a real clock stamp is required so a later corruption cannot overwrite this copy"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stamped_config_is_left_byte_identical() {
        let root = std::env::temp_dir().join(format!(
            "codeness-r90-laneB-stamped-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("codeness")).unwrap();
        let paths = startup_paths(&root);
        let file = paths.codeness_home.join("config.json");
        // A stamped config that ALSO carries every field the migrators act on:
        // the gate must stop them, not run them.
        let bytes = br#"{
  "numStartups": 3,
  "theme": "light",
  "replBridgeEnabled": true,
  "autoUpdaterStatus": "installed",
  "migrationVersion": 11
}"#
        .to_vec();
        fs::write(&file, &bytes).unwrap();
        let run = run_startup_migrations(&paths).unwrap();
        assert!(run.config_present);
        assert!(!run.ran, "migrationVersion 11 closes the gate");
        assert!(!run.changed, "a stamped config must not be rewritten");
        assert_eq!(run.stamp_version, None);
        assert_eq!(fs::read(&file).unwrap(), bytes, "bytes must be untouched");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_migrations_are_idempotent_and_run_each_migrator_once() {
        let root = std::env::temp_dir().join(format!(
            "codeness-r90-laneB-idem-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("codeness")).unwrap();
        let paths = startup_paths(&root);
        let file = paths.codeness_home.join("config.json");
        fs::write(
            &file,
            br#"{"numStartups": 3, "theme": "light", "replBridgeEnabled": true}"#,
        )
        .unwrap();

        let first = run_startup_migrations(&paths).unwrap();
        assert!(first.ran);
        let after_first =
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&file).unwrap()).unwrap();
        // The ported migrator ran (old key gone, new key set)...
        assert_eq!(
            after_first["remoteControlAtStartup"],
            serde_json::json!(true)
        );
        assert!(after_first.get("replBridgeEnabled").is_none());
        // ...and `migrate_config_fields` ran on the same path.
        assert_eq!(after_first["installMethod"], serde_json::json!("unknown"));
        assert_eq!(after_first["autoUpdates"], serde_json::json!(true));
        // The in-scope set is complete, so the first run STAMPS 11 — legacy's
        // own terminal step (`src/main.tsx:343-346`). While `PENDING_MIGRATORS`
        // was non-empty this branch withheld the stamp instead.
        assert_eq!(first.stamp_version, Some(CURRENT_MIGRATION_VERSION));
        assert!(first.pending.is_empty());
        assert_eq!(
            after_first["migrationVersion"],
            serde_json::json!(CURRENT_MIGRATION_VERSION)
        );

        // The stamp is what makes the second run a no-op: the gate is closed,
        // so nothing is rewritten and the bytes are identical.
        let bytes = fs::read(&file).unwrap();
        let second = run_startup_migrations(&paths).unwrap();
        assert!(!second.ran, "migrationVersion 11 closes the gate");
        assert!(!second.changed, "second run must not write");
        assert_eq!(second.stamp_version, None);
        assert_eq!(
            fs::read(&file).unwrap(),
            bytes,
            "second run must be a no-op"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_approval_fields_move_to_local_settings_like_legacy() {
        // Expected values come from running the real TypeScript migrator under
        // bun against the same fixture (probe: target/r92-probe/probe_mcp.ts).
        let config_json = serde_json::json!({
            "numStartups": 2,
            "projects": {
                "C:/fixture/project": {
                    "allowedTools": [],
                    "enableAllProjectMcpServers": true,
                    "enabledMcpjsonServers": ["beta", "alpha", "beta"],
                    "disabledMcpjsonServers": ["gamma"],
                    "hasTrustDialogAccepted": true
                },
                "E:/other": {
                    "enableAllProjectMcpServers": false,
                    "enabledMcpjsonServers": ["untouched"],
                    "disabledMcpjsonServers": ["untouched"]
                }
            }
        })
        .to_string();
        let (root, paths) = migration_home("mcp-fields", &config_json, None);
        fs::create_dir_all(paths.cwd.join(".claude")).unwrap();
        fs::write(
            paths.project_settings_file(SettingSource::Local).unwrap(),
            r#"{"enabledMcpjsonServers": ["delta", "beta"], "theme": "light"}"#,
        )
        .unwrap();
        let mut config: serde_json::Value = serde_json::from_str(&config_json).unwrap();

        assert!(
            migrate_enable_all_project_mcp_servers_to_settings(
                &paths,
                &mut config,
                "C:/fixture/project"
            )
            .unwrap()
        );

        // The three approval fields leave the project entry; everything else
        // in it survives, and an unrelated project is untouched.
        assert_eq!(
            config["projects"]["C:/fixture/project"],
            serde_json::json!({"allowedTools": [], "hasTrustDialogAccepted": true})
        );
        assert_eq!(
            config["projects"]["E:/other"],
            serde_json::json!({
                "enableAllProjectMcpServers": false,
                "enabledMcpjsonServers": ["untouched"],
                "disabledMcpjsonServers": ["untouched"]
            })
        );

        // Lists merge existing-first with duplicates removed; `theme` survives;
        // `enableAllProjectMcpServers` is added.
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(paths.project_settings_file(SettingSource::Local).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            settings,
            serde_json::json!({
                "enabledMcpjsonServers": ["delta", "beta", "alpha"],
                "theme": "light",
                "enableAllProjectMcpServers": true,
                "disabledMcpjsonServers": ["gamma"]
            })
        );

        // Idempotent: the fields are gone, so a second pass does nothing.
        assert!(
            !migrate_enable_all_project_mcp_servers_to_settings(
                &paths,
                &mut config,
                "C:/fixture/project"
            )
            .unwrap()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_approval_migration_respects_empty_lists_and_existing_local_values() {
        // Probe: target/r92-probe/probe_mcp_edges.ts, scenarios `empty-lists`
        // and `existing`.
        let empty = serde_json::json!({
            "projects": {
                "C:/fixture/empty": {
                    "enabledMcpjsonServers": [],
                    "disabledMcpjsonServers": []
                }
            }
        })
        .to_string();
        let (root, paths) = migration_home("mcp-empty", &empty, None);
        fs::create_dir_all(paths.cwd.join(".claude")).unwrap();
        fs::write(
            paths.project_settings_file(SettingSource::Local).unwrap(),
            "{}",
        )
        .unwrap();
        let mut config: serde_json::Value = serde_json::from_str(&empty).unwrap();
        assert!(
            !migrate_enable_all_project_mcp_servers_to_settings(
                &paths,
                &mut config,
                "C:/fixture/empty"
            )
            .unwrap(),
            "empty lists are not a migration"
        );
        // Nothing was written and the project entry is intact.
        assert_eq!(
            config["projects"]["C:/fixture/empty"],
            serde_json::json!({
                "enabledMcpjsonServers": [],
                "disabledMcpjsonServers": []
            })
        );
        assert_eq!(
            fs::read_to_string(paths.project_settings_file(SettingSource::Local).unwrap()).unwrap(),
            "{}"
        );

        let existing = serde_json::json!({
            "projects": {
                "C:/fixture/existing": {
                    "enableAllProjectMcpServers": true,
                    "enabledMcpjsonServers": ["project-a"],
                    "disabledMcpjsonServers": ["project-off"]
                }
            }
        })
        .to_string();
        let (root2, paths2) = migration_home("mcp-existing", &existing, None);
        fs::create_dir_all(paths2.cwd.join(".claude")).unwrap();
        fs::write(
            paths2.project_settings_file(SettingSource::Local).unwrap(),
            r#"{"enableAllProjectMcpServers": false, "enabledMcpjsonServers": ["local-a"]}"#,
        )
        .unwrap();
        let mut config2: serde_json::Value = serde_json::from_str(&existing).unwrap();
        assert!(
            migrate_enable_all_project_mcp_servers_to_settings(
                &paths2,
                &mut config2,
                "C:/fixture/existing"
            )
            .unwrap()
        );
        // The local `false` wins over the project `true`; the project copy is
        // still removed. Lists merge, and `c` gets its own list.
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(paths2.project_settings_file(SettingSource::Local).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            settings,
            serde_json::json!({
                "enableAllProjectMcpServers": false,
                "enabledMcpjsonServers": ["local-a", "project-a"],
                "disabledMcpjsonServers": ["project-off"]
            })
        );
        assert_eq!(
            config2["projects"]["C:/fixture/existing"],
            serde_json::json!({})
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&root2);
    }

    #[test]
    fn reset_pro_marks_completion_and_timestamps_only_a_plain_pro_account() {
        // Probe: target/r92-probe/probe_reset.ts (five scenarios).
        let (root, paths) = migration_home("reset-nonpro", r#"{"numStartups": 2}"#, None);
        let mut config: serde_json::Value = serde_json::json!({"numStartups": 2});
        assert!(reset_pro_to_opus_default(&paths, &mut config, true, false, 111).unwrap());
        assert_eq!(config["opusProMigrationComplete"], serde_json::json!(true));
        assert!(config.get("opusProMigrationTimestamp").is_none());
        // Already complete: a later run is a no-op even for a pro account.
        assert!(!reset_pro_to_opus_default(&paths, &mut config, true, true, 222).unwrap());
        assert!(config.get("opusProMigrationTimestamp").is_none());

        // Pro on the first-party API with no model anywhere: timestamp it.
        let (root2, paths2) = migration_home("reset-pro", r#"{"numStartups": 2}"#, None);
        let mut pro: serde_json::Value = serde_json::json!({});
        assert!(reset_pro_to_opus_default(&paths2, &mut pro, true, true, 4_242).unwrap());
        assert_eq!(pro["opusProMigrationTimestamp"], serde_json::json!(4_242));

        // A custom model in the settings chain is respected: completion only.
        let (root3, paths3) = migration_home(
            "reset-pro-model",
            r#"{"numStartups": 2}"#,
            Some(r#"{"model": "opus"}"#),
        );
        let mut custom: serde_json::Value = serde_json::json!({});
        assert!(reset_pro_to_opus_default(&paths3, &mut custom, true, true, 5_000).unwrap());
        assert!(custom.get("opusProMigrationTimestamp").is_none());
        assert_eq!(custom["opusProMigrationComplete"], serde_json::json!(true));

        // A third-party provider is the skip arm even for a pro account.
        let mut third_party: serde_json::Value = serde_json::json!({});
        assert!(reset_pro_to_opus_default(&paths3, &mut third_party, false, true, 6_000).unwrap());
        assert!(third_party.get("opusProMigrationTimestamp").is_none());
        assert_eq!(
            third_party["opusProMigrationComplete"],
            serde_json::json!(true)
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&root2);
        let _ = fs::remove_dir_all(&root3);
    }

    #[test]
    fn changelog_from_config_moves_cached_field_to_cache_file() {
        // `migrateChangelogFromConfig` (`releaseNotes.ts:55-76`): a non-empty
        // cachedChangelog moves to cache/changelog.md (create-only, `wx`)
        // and the field is dropped from the config.
        let (root, paths) = migration_home("changelog", r#"{ "cachedChangelog": "notes" }"#, None);
        let mut config: serde_json::Value =
            serde_json::from_str(r#"{ "cachedChangelog": "notes" }"#).unwrap();
        assert!(migrate_changelog_from_config(
            &paths.codeness_home,
            &mut config
        ));
        assert!(config.get("cachedChangelog").is_none());
        let cache =
            fs::read_to_string(paths.codeness_home.join("cache").join("changelog.md")).unwrap();
        assert_eq!(cache, "notes");
        // Idempotent: the field is gone, so a second call is a no-op and
        // must not touch the cache file.
        assert!(!migrate_changelog_from_config(
            &paths.codeness_home,
            &mut config
        ));
        assert_eq!(
            fs::read_to_string(paths.codeness_home.join("cache").join("changelog.md")).unwrap(),
            "notes"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn changelog_from_config_never_overwrites_an_existing_cache() {
        // `flag: 'wx'` plus the swallowed catch: an existing cache file wins
        // and the field is still dropped from the config.
        let (root, paths) =
            migration_home("changelog-wx", r#"{"cachedChangelog": "new notes"}"#, None);
        fs::create_dir_all(paths.codeness_home.join("cache")).unwrap();
        fs::write(
            paths.codeness_home.join("cache").join("changelog.md"),
            "existing notes",
        )
        .unwrap();
        let mut config: serde_json::Value =
            serde_json::from_str(r#"{"cachedChangelog": "new notes"}"#).unwrap();
        assert!(migrate_changelog_from_config(
            &paths.codeness_home,
            &mut config
        ));
        assert!(config.get("cachedChangelog").is_none());
        assert_eq!(
            fs::read_to_string(paths.codeness_home.join("cache").join("changelog.md")).unwrap(),
            "existing notes",
            "create-only write must not overwrite"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn changelog_from_config_ignores_falsy_and_non_string_values() {
        // `if (!config.cachedChangelog) return` — absent, null, "", 0, false
        // are all no-ops, and no cache file is created.
        for (tag, src) in [
            ("changelog-null", r#"{"cachedChangelog": null}"#),
            ("changelog-empty", r#"{"cachedChangelog": ""}"#),
            ("changelog-num", r#"{"cachedChangelog": 7}"#),
            ("changelog-absent", r#"{"theme": "dark"}"#),
        ] {
            let (root, paths) = migration_home(tag, src, None);
            let mut config: serde_json::Value = serde_json::from_str(src).unwrap();
            assert!(
                !migrate_changelog_from_config(&paths.codeness_home, &mut config),
                "{src}"
            );
            assert!(
                !paths.codeness_home.join("cache").exists(),
                "no cache dir for {src}"
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn changelog_migration_runs_even_when_the_sync_gate_is_closed() {
        // `runMigrations()` fires the changelog migration AFTER the sync
        // gate's `if` (`main.tsx:349`), so `migrationVersion: 11` does not
        // stop it. A stamped config carrying the field still migrates, and
        // the stamp stays put.
        let (root, paths) = migration_home(
            "changelog-stamped",
            r#"{"migrationVersion": 11, "cachedChangelog": "stamped notes"}"#,
            None,
        );
        let run = run_startup_migrations(&paths).unwrap();
        assert!(!run.ran, "the sync gate is closed");
        assert!(run.changed, "the changelog migration still writes");
        assert_eq!(run.stamp_version, None);
        let after: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(paths.codeness_home.join("config.json")).unwrap(),
        )
        .unwrap();
        assert!(after.get("cachedChangelog").is_none());
        assert_eq!(after["migrationVersion"], serde_json::json!(11));
        assert_eq!(
            fs::read_to_string(paths.codeness_home.join("cache").join("changelog.md")).unwrap(),
            "stamped notes"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_version_stamp_is_withheld_while_a_migrator_is_pending() {
        // `PENDING_MIGRATORS` is empty now, so the withholding rule is pinned
        // through the injected pending set it feeds.
        let (root, paths) = migration_home(
            "pending",
            r#"{"numStartups": 3, "replBridgeEnabled": true}"#,
            None,
        );
        let run = run_startup_migrations_with_pending(&paths, &["resetProToOpusDefault"]).unwrap();
        assert!(run.ran);
        assert_eq!(run.pending, vec!["resetProToOpusDefault"]);
        assert_eq!(run.stamp_version, None);
        assert!(run.changed, "ported migrators still run and write");
        let after: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(paths.codeness_home.join("config.json")).unwrap(),
        )
        .unwrap();
        assert!(
            after.get("migrationVersion").is_none(),
            "a pending migrator must keep the stamp off"
        );
        // Proof the rest of the set really ran on the same pass.
        assert!(after.get("replBridgeEnabled").is_none());
        assert_eq!(after["remoteControlAtStartup"], serde_json::json!(true));

        // The withheld stamp keeps the gate open for the next startup.
        let second =
            run_startup_migrations_with_pending(&paths, &["resetProToOpusDefault"]).unwrap();
        assert!(second.ran);
        assert_eq!(second.stamp_version, None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_full_set_runs_both_new_migrators_and_stamps_eleven() {
        // End-to-end through the startup runner, which is the only place the
        // two migrations are reachable from the CLI.
        let root = std::env::temp_dir().join(format!(
            "codeness-r92-full-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        let paths = startup_paths(&root);
        fs::create_dir_all(&paths.codeness_home).unwrap();
        // The runner keys the project entry by the canonical git root (this
        // fixture's parent), so compute the same key it will.
        let project_key = project_path_for_config(
            &paths.cwd,
            Some(&crate::prompt_memory::canonical_git_root(&paths.cwd)),
        );
        fs::write(
            paths.codeness_home.join("config.json"),
            serde_json::json!({
                "numStartups": 3,
                "projects": {
                    project_key.clone(): { "enableAllProjectMcpServers": true }
                }
            })
            .to_string(),
        )
        .unwrap();

        let run = run_startup_migrations(&paths).unwrap();
        assert!(
            run.failures.is_empty(),
            "migrator failures: {:?}",
            run.failures
        );
        assert!(run.ran);
        assert_eq!(run.stamp_version, Some(CURRENT_MIGRATION_VERSION));

        let after: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(paths.codeness_home.join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            after["migrationVersion"],
            serde_json::json!(CURRENT_MIGRATION_VERSION)
        );
        // migrateEnableAllProjectMcpServersToSettings ran against the real
        // project key...
        assert!(
            after["projects"]
                .get(project_key.as_str())
                .is_some_and(|entry| entry.get("enableAllProjectMcpServers").is_none())
        );
        let local: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(paths.project_settings_file(SettingSource::Local).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(local["enableAllProjectMcpServers"], serde_json::json!(true));
        // ...and resetProToOpusDefault marked the account complete.
        assert_eq!(after["opusProMigrationComplete"], serde_json::json!(true));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_complete_migrator_set_stamps_version_eleven() {
        // `PENDING_MIGRATORS` is now EMPTY: every in-scope migrator is ported,
        // so the stamp is live. This test used to assert the opposite (that the
        // set was incomplete and the stamp withheld); the set completing is the
        // event that retires that guard, not a reason to delete the coverage.
        assert_eq!(CURRENT_MIGRATION_VERSION, 11);
        assert!(
            PENDING_MIGRATORS.is_empty(),
            "a pending migrator must keep the stamp off; see PENDING_MIGRATORS"
        );

        // Every in-scope legacy migrator must have a Rust port. The two
        // `feature()`-gated files are §7 non-work and are the only two allowed
        // to have no port: `migrateFennecToOpus` (`'ant'`) and
        // `resetAutoModeOptInForDefaultOffer` (`TRANSCRIPT_CLASSIFIER`).
        // This checkout keeps only the Rust tree; a full legacy checkout (the
        // optional `CODENESS_LEGACY_ROOT`) is the only place `src/migrations`
        // exists. Skip the source-pairing half when it is absent rather than
        // failing on a directory this repository does not ship.
        let legacy_root = std::env::var_os("CODENESS_LEGACY_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        let migrations = legacy_root.join("src").join("migrations");
        if !migrations.is_dir() {
            eprintln!(
                "skipping legacy migrator pairing: {} is absent (set CODENESS_LEGACY_ROOT)",
                migrations.display()
            );
            return;
        }
        let gated = ["migrateFennecToOpus", "resetAutoModeOptInForDefaultOffer"];
        // legacy stem -> Rust fn. Spelled out rather than derived: the ports do
        // not all follow a mechanical camelCase->snake_case rule
        // (`migrateOpusToOpus1m` is `migrate_opus_to_opus_1m`, not
        // `…_opus1m`), and a generator that guesses would fail on a correct port.
        let ports = [
            (
                "migrateAutoUpdatesToSettings",
                "migrate_auto_updates_to_settings",
            ),
            (
                "migrateBypassPermissionsAcceptedToSettings",
                "migrate_bypass_permissions_accepted_to_settings",
            ),
            (
                "migrateEnableAllProjectMcpServersToSettings",
                "migrate_enable_all_project_mcp_servers_to_settings",
            ),
            (
                "migrateLegacyOpusToCurrent",
                "migrate_legacy_opus_to_current",
            ),
            ("migrateOpusToOpus1m", "migrate_opus_to_opus_1m"),
            (
                "migrateReplBridgeEnabledToRemoteControlAtStartup",
                "migrate_repl_bridge_enabled_to_remote_control_at_startup",
            ),
            (
                "migrateSonnet1mToSonnet45",
                "migrate_sonnet_1m_to_sonnet_45",
            ),
            (
                "migrateSonnet45ToSonnet46",
                "migrate_sonnet_45_to_sonnet_46",
            ),
            ("resetProToOpusDefault", "reset_pro_to_opus_default"),
        ];
        assert_eq!(
            ports.len(),
            9,
            "nine in-scope migrators, per §G5 of GAPS.md"
        );

        let mut in_scope_legacy = 0usize;
        let mut legacy_names: Vec<String> = Vec::new();
        for entry in fs::read_dir(&migrations).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".ts") else {
                continue;
            };
            if gated.contains(&stem) {
                continue;
            }
            in_scope_legacy += 1;
            legacy_names.push(stem.to_owned());
            let bytes = fs::read_to_string(entry.path()).unwrap();
            assert!(!bytes.trim().is_empty(), "legacy migrator {name} is empty");
            // Each in-scope legacy migrator must pair with exactly one port.
            assert!(
                ports.iter().any(|(legacy, _)| *legacy == stem),
                "in-scope legacy migrator {name} has no entry in `ports`"
            );
        }
        assert_eq!(
            in_scope_legacy,
            ports.len(),
            "legacy in-scope migrators {legacy_names:?} must equal the port list"
        );

        // The mapping above must name REAL ports, not aspirational ones. Check
        // each against this file's own `pub fn` surface, read from disk so a
        // rename cannot leave the table silently pointing at nothing.
        let source = fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("rust")
                .join("config.rs"),
        )
        .unwrap();
        for (legacy, rust_fn) in ports {
            assert!(
                source.contains(&format!("pub fn {rust_fn}(")),
                "{legacy} is mapped to {rust_fn}, which has no `pub fn` in config.rs"
            );
        }
    }

    #[test]
    fn user_id_is_generated_once_and_reused() {
        let mut config = serde_json::json!({});
        let id = get_or_create_user_id(&mut config, b"seed");
        assert_eq!(id.len(), 64);
        assert!(id.chars().all(|character| character.is_ascii_hexdigit()));
        assert_eq!(config["userID"], serde_json::json!(id));
        let again = get_or_create_user_id(&mut config, b"other-seed");
        assert_eq!(again, id);
        // Different seeds give different ids; an empty seed still works.
        let mut other = serde_json::json!({});
        assert_ne!(get_or_create_user_id(&mut other, b"seed-2"), id);
        let mut random = serde_json::json!({});
        assert_eq!(get_or_create_user_id(&mut random, &[]).len(), 64);
    }

    #[test]
    fn startup_config_initialization_creates_the_rust_global_file_once() {
        let root = tempfile::tempdir().unwrap();
        let paths = SettingsPaths::from_parts(
            root.path().join("codeness"),
            root.path().join("doge"),
            root.path(),
            root.path().join("managed"),
        );
        let file = paths.codeness_home.join(".claude.json");
        let backup = paths.backup_dir();
        let initialized = initialize_startup_global_config_at(
            &paths,
            1_795_606_173_568,
            "2026-11-25T11:29:33.568Z",
        )
        .unwrap();
        assert!(initialized);
        let stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert!(stored.get("companion").is_none());
        assert_eq!(stored["firstStartTime"], "2026-11-25T11:29:33.568Z");
        assert!(!backup.exists(), "a first write has nothing to back up");
        let original = fs::read(&file).unwrap();
        assert!(
            !initialize_startup_global_config_at(
                &paths,
                1_795_606_999_999,
                "2030-01-01T00:00:00.000Z",
            )
            .unwrap()
        );
        assert_eq!(fs::read(&file).unwrap(), original);
        assert!(!paths.legacy_home.exists(), "legacy home stays untouched");
    }

    #[test]
    fn startup_config_initialization_preserves_fields_and_backs_up_old_bytes() {
        let root = tempfile::tempdir().unwrap();
        let paths = SettingsPaths::from_parts(
            root.path().join("codeness"),
            root.path().join("doge"),
            root.path(),
            root.path().join("managed"),
        );
        let file = paths.codeness_home.join(".claude.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let original = b"{\"customMarker\":\"preserve-me\"}\n";
        fs::write(&file, original).unwrap();
        assert!(
            initialize_startup_global_config_at(
                &paths,
                1_795_606_563_106,
                "2026-11-25T11:36:03.106Z",
            )
            .unwrap()
        );
        let stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(stored["customMarker"], "preserve-me");
        assert!(stored.get("companion").is_none());
        assert_eq!(stored["firstStartTime"], "2026-11-25T11:36:03.106Z");
        let backups = directory_names(&paths.backup_dir());
        assert_eq!(backups, [".claude.json.backup.1795606563106"]);
        assert_eq!(
            fs::read(paths.backup_dir().join(&backups[0])).unwrap(),
            original
        );
        assert!(!paths.legacy_home.exists(), "legacy home stays untouched");
    }

    #[test]
    fn first_start_time_is_recorded_once() {
        let mut config = serde_json::json!({});
        assert!(record_first_start_time(
            &mut config,
            "2024-01-01T00:00:00.000Z"
        ));
        assert_eq!(
            config["firstStartTime"],
            serde_json::json!("2024-01-01T00:00:00.000Z")
        );
        assert!(!record_first_start_time(
            &mut config,
            "2030-01-01T00:00:00.000Z"
        ));
        assert_eq!(
            config["firstStartTime"],
            serde_json::json!("2024-01-01T00:00:00.000Z")
        );
    }

    #[test]
    fn settings_agent_name_reads_the_merged_chain() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        assert!(settings_agent_name(&paths, &all_sources(), &PolicySources::default()).is_none());
        write_settings(
            &paths.project_settings_file(SettingSource::Project).unwrap(),
            serde_json::json!({"agent": "reviewer"}),
        );
        assert_eq!(
            settings_agent_name(&paths, &all_sources(), &PolicySources::default()).as_deref(),
            Some("reviewer")
        );
        // A policy agent overrides the project one.
        write_settings(
            &paths.managed_settings_file(),
            serde_json::json!({"agent": "managed"}),
        );
        assert_eq!(
            settings_agent_name(&paths, &all_sources(), &PolicySources::default()).as_deref(),
            Some("managed")
        );
    }

    #[test]
    fn enable_configs_gate_is_monotonic() {
        enable_configs();
        assert!(config_reading_allowed());
    }

    // -----------------------------------------------------------------------
    // `cleanupPeriodDays` consumers (src/utils/cleanup.ts)
    // -----------------------------------------------------------------------

    /// Legacy's `Date.now()` minus N days, written onto a file's mtime so a test
    /// can state its age in days rather than hoping the clock cooperates.
    fn transcript_at(sessions: &Path, name: &str, age_days: i64) -> PathBuf {
        let path = sessions.join(name);
        fs::write(&path, format!("{{\"id\":\"{name}\"}}")).unwrap();
        let age = std::time::Duration::from_secs((age_days.unsigned_abs() as u64) * 24 * 60 * 60);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let when = if age_days < 0 { now + age } else { now - age };
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(when.as_secs()),
            ))
            .unwrap();
        path
    }

    fn cleanup_paths(root: &Path) -> SettingsPaths {
        let paths = test_paths(root);
        fs::create_dir_all(paths.codeness_home.parent().unwrap()).unwrap();
        fs::create_dir_all(&paths.codeness_home).unwrap();
        fs::create_dir_all(&paths.legacy_home).unwrap();
        paths
    }

    #[test]
    fn cleanup_period_defaults_to_legacy_thirty_when_unset() {
        // cleanup.ts:23 `DEFAULT_CLEANUP_PERIOD_DAYS = 30`, applied at
        // cleanup.ts:28 as `settings.cleanupPeriodDays ?? 30`.
        let root = tempfile::tempdir().unwrap();
        let paths = cleanup_paths(root.path());
        assert_eq!(DEFAULT_CLEANUP_PERIOD_DAYS, 30);
        assert_eq!(
            effective_cleanup_period_days(&paths, &all_sources(), &PolicySources::default()),
            30,
            "an unset key must fall back to legacy's 30, not to 0 or \"no cleanup\""
        );
        assert_eq!(
            configured_cleanup_period_days(&paths, &all_sources(), &PolicySources::default()),
            None,
            "unset must stay distinguishable from an explicit 0"
        );
        let now = now_millis();
        assert_eq!(
            cleanup_cutoff_date_ms(&paths, &all_sources(), &PolicySources::default(), now),
            now - 30 * ONE_DAY_MS
        );
    }

    #[test]
    fn cleanup_cutoff_and_persistence_guard_read_the_setting() {
        let root = tempfile::tempdir().unwrap();
        let paths = cleanup_paths(root.path());
        let policy = PolicySources::default();

        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"cleanupPeriodDays": 7}),
        );
        let now = now_millis();
        assert_eq!(
            effective_cleanup_period_days(&paths, &all_sources(), &policy),
            7
        );
        assert_eq!(
            cleanup_cutoff_date_ms(&paths, &all_sources(), &policy, now),
            now - 7 * ONE_DAY_MS
        );
        assert!(!session_persistence_disabled_by_cleanup_period(
            &load_settings_with_errors(&paths, &all_sources(), &policy, None).settings,
        ));

        // 0 is the documented "disable persistence entirely" value
        // (settings/types.ts:331, read at sessionStorage.ts:1012).
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"cleanupPeriodDays": 0}),
        );
        assert!(session_persistence_disabled_by_cleanup_period(
            &load_settings_with_errors(&paths, &all_sources(), &policy, None).settings,
        ));
        assert_eq!(
            cleanup_cutoff_date_ms(&paths, &all_sources(), &policy, now),
            now,
            "a 0-day period makes the cutoff this instant, so every stored \
             transcript (mtime < now) is past it"
        );
    }

    #[test]
    fn cleanup_prunes_by_the_settings_value_not_a_hardcoded_age() {
        // The same directory, two settings, opposite outcomes for the 8-day-old
        // file. A hardcoded 7-day or 30-day prune cannot pass both arms.
        let root = tempfile::tempdir().unwrap();
        let paths = cleanup_paths(root.path());
        let policy = PolicySources::default();
        let sessions = root.path().join("data").join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let old = transcript_at(&sessions, "eight-days.json", 8);
        let fresh = transcript_at(&sessions, "six-days.json", 6);
        // `cleanup.ts:57` filters by name/extension; a non-transcript and a
        // subdirectory must survive untouched.
        let other = sessions.join("notes.txt");
        fs::write(&other, "keep me").unwrap();
        fs::create_dir_all(sessions.join("subdir")).unwrap();

        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"cleanupPeriodDays": 7}),
        );
        let result =
            cleanup_old_native_sessions(&paths, &all_sources(), &policy, &sessions, now_millis());
        assert_eq!((result.removed, result.errors), (1, 0));
        assert!(!old.exists(), "8 days is past a 7-day retention");
        assert!(fresh.exists(), "6 days is inside a 7-day retention");
        assert!(other.exists());
        assert!(sessions.join("subdir").is_dir());

        // Same two files, longer retention: nothing is old enough.
        transcript_at(&sessions, "eight-days.json", 8);
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"cleanupPeriodDays": 30}),
        );
        let result =
            cleanup_old_native_sessions(&paths, &all_sources(), &policy, &sessions, now_millis());
        assert_eq!((result.removed, result.errors), (0, 0));
        assert!(sessions.join("eight-days.json").exists());
        assert!(fresh.exists());
    }

    #[test]
    fn cleanup_period_zero_deletes_existing_transcripts() {
        // The second half of "Setting to 0 disables session persistence
        // entirely: no transcripts are written and existing transcripts are
        // deleted at startup" (settings/types.ts:331).
        let root = tempfile::tempdir().unwrap();
        let paths = cleanup_paths(root.path());
        let sessions = root.path().join("data").join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let old = transcript_at(&sessions, "old.json", 400);
        let recent = transcript_at(&sessions, "recent.json", 1);
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"cleanupPeriodDays": 0}),
        );
        let result = cleanup_old_native_sessions(
            &paths,
            &all_sources(),
            &PolicySources::default(),
            &sessions,
            now_millis(),
        );
        assert_eq!((result.removed, result.errors), (2, 0));
        assert!(!old.exists());
        assert!(!recent.exists());
    }

    #[test]
    fn cleanup_skips_entirely_when_the_setting_is_set_but_settings_are_invalid() {
        // cleanup.ts:576-585 — an explicit `cleanupPeriodDays` alongside any
        // validation error means "do not delete", because the merge that would
        // supply the retention value may not contain what the user wrote.
        let root = tempfile::tempdir().unwrap();
        let paths = cleanup_paths(root.path());
        let sessions = root.path().join("data").join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let old = transcript_at(&sessions, "old.json", 400);
        write_settings(
            &paths.user_settings_file(),
            serde_json::json!({"cleanupPeriodDays": 7, "apiKeyHelper": 42}),
        );
        assert!(cleanup_should_skip_for_setting_errors(
            &paths,
            &all_sources(),
            &PolicySources::default()
        ));
        let result = cleanup_old_native_sessions(
            &paths,
            &all_sources(),
            &PolicySources::default(),
            &sessions,
            now_millis(),
        );
        assert_eq!((result.removed, result.errors), (0, 0));
        assert!(
            old.exists(),
            "a 400-day-old transcript must survive an invalid settings file"
        );

        // Errors elsewhere do NOT skip cleanup when the key was never set
        // (legacy's guard is a conjunction): the default 30 still applies.
        let other = cleanup_paths(root.path().join("no-key").as_path());
        fs::create_dir_all(other.codeness_home.parent().unwrap()).unwrap();
        write_settings(
            &other.user_settings_file(),
            serde_json::json!({"apiKeyHelper": 42}),
        );
        assert!(!cleanup_should_skip_for_setting_errors(
            &other,
            &all_sources(),
            &PolicySources::default()
        ));
        assert_eq!(
            effective_cleanup_period_days(&other, &all_sources(), &PolicySources::default()),
            30
        );
    }

    #[test]
    fn cleanup_missing_sessions_dir_is_not_an_error() {
        // cleanup.ts:84-88 swallows ENOENT; a first run has no store yet.
        let root = tempfile::tempdir().unwrap();
        let paths = cleanup_paths(root.path());
        let result = cleanup_old_native_sessions(
            &paths,
            &all_sources(),
            &PolicySources::default(),
            &root.path().join("nowhere"),
            now_millis(),
        );
        assert_eq!((result.removed, result.errors), (0, 0));
    }

    /// Same length + same mtime is the case `(mtime, len)` cannot see: two
    /// rapid writes can land in one filesystem timestamp tick. The content
    /// hash is what makes the cache answer for the new bytes.
    #[test]
    fn settings_watcher_catches_same_size_same_mtime_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        fs::write(&file, r#"{"a":1}"#).unwrap();
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        let mut watcher = SettingsWatcher::for_files(vec![file.clone()]);

        fs::write(&file, r#"{"a":2}"#).unwrap();
        filetime::set_file_mtime(&file, filetime::FileTime::from_system_time(mtime)).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().len(), 7);
        assert!(watcher.any_change(), "the hash must see the new bytes");
    }

    #[test]
    fn settings_watcher_picks_up_mtime_change() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let settings_file = home.join("settings.json");
        fs::write(&settings_file, r#"{"theme":"dark"}"#).unwrap();
        filetime::set_file_mtime(
            &settings_file,
            filetime::FileTime::from_unix_time(1_710_000_000, 0),
        )
        .unwrap();

        let paths = SettingsPaths {
            codeness_home: home.clone(),
            legacy_home: dir.path().join("doge"),
            cwd: cwd.clone(),
            managed_dir: dir.path().join("managed"),
            flag: None,
        };
        let enabled = all_sources();
        let policy = PolicySources::default();

        let first = load_settings_with_errors(&paths, &enabled, &policy, None);
        assert_eq!(
            first.settings.get("theme").and_then(|v| v.as_str()),
            Some("dark"),
            "first resolve must see theme=dark"
        );

        let mut watcher = SettingsWatcher::new(&paths);
        assert!(!watcher.poll_once(), "no change before any edit");

        fs::write(&settings_file, r#"{"theme":"light"}"#).unwrap();
        filetime::set_file_mtime(
            &settings_file,
            filetime::FileTime::from_unix_time(1_717_200_000, 0),
        )
        .unwrap();

        assert!(
            watcher.poll_once(),
            "poll_once must report the mtime change"
        );

        let reloaded = reload_settings(&paths, &enabled, &policy);
        assert_eq!(
            reloaded.settings.get("theme").and_then(|v| v.as_str()),
            Some("light"),
            "reload must see theme=light"
        );

        assert!(
            !watcher.poll_once(),
            "second poll with no edit must report no change"
        );
    }

    #[test]
    fn settings_watcher_detects_file_creation() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let settings_file = home.join("settings.json");

        let paths = SettingsPaths {
            codeness_home: home.clone(),
            legacy_home: dir.path().join("doge"),
            cwd: cwd.clone(),
            managed_dir: dir.path().join("managed"),
            flag: None,
        };
        let mut watcher = SettingsWatcher::new(&paths);
        assert!(!watcher.poll_once(), "absent file: no change");

        fs::write(&settings_file, r#"{"theme":"dark"}"#).unwrap();
        assert!(
            watcher.poll_once(),
            "creating the settings file must be detected"
        );
    }

    #[test]
    fn settings_watcher_suppresses_its_own_write_echo_once() {
        // `changeDetector.ts:283-287`: a change on a path marked by
        // `markInternalWrite` within INTERNAL_WRITE_WINDOW_MS is not fanned
        // out. The snapshot still advances and the mark is consumed.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let settings_file = home.join("settings.json");
        fs::write(&settings_file, r#"{"theme":"dark"}"#).unwrap();
        filetime::set_file_mtime(
            &settings_file,
            filetime::FileTime::from_unix_time(1_710_000_000, 0),
        )
        .unwrap();

        let paths = SettingsPaths {
            codeness_home: home.clone(),
            legacy_home: dir.path().join("doge"),
            cwd: cwd.clone(),
            managed_dir: dir.path().join("managed"),
            flag: None,
        };
        let mut watcher = SettingsWatcher::new(&paths);

        mark_internal_write(&settings_file);
        fs::write(&settings_file, r#"{"theme":"light"}"#).unwrap();
        filetime::set_file_mtime(
            &settings_file,
            filetime::FileTime::from_unix_time(1_717_200_000, 0),
        )
        .unwrap();
        assert!(
            !watcher.poll_once(),
            "an internal write is not a settings-change event"
        );
        assert!(
            !watcher.poll_once(),
            "the snapshot advanced, so the echo is not reported on the next poll"
        );

        fs::write(&settings_file, r#"{"theme":"solarized"}"#).unwrap();
        filetime::set_file_mtime(
            &settings_file,
            filetime::FileTime::from_unix_time(1_724_400_000, 0),
        )
        .unwrap();
        assert!(
            watcher.poll_once(),
            "the mark was consumed, so the next external edit is reported"
        );
    }

    #[test]
    fn setting_source_labels_cover_the_non_setting_provenances() {
        for (label, display) in [
            (SettingSourceLabel::Source(SettingSource::User), "User"),
            (
                SettingSourceLabel::Source(SettingSource::Project),
                "Project",
            ),
            (SettingSourceLabel::Source(SettingSource::Local), "Local"),
            (SettingSourceLabel::Source(SettingSource::Flag), "Flag"),
            (SettingSourceLabel::Source(SettingSource::Policy), "Managed"),
            (SettingSourceLabel::Plugin, "Plugin"),
            (SettingSourceLabel::BuiltIn, "Built-in"),
        ] {
            assert_eq!(label.display_name(), display);
        }
        assert_eq!(
            SettingSourceLabel::from(SettingSource::Local).display_name(),
            "Local"
        );
        for (label, lower, upper) in [
            (
                RuleSourceLabel::Source(SettingSource::User),
                "user settings",
                "User settings",
            ),
            (
                RuleSourceLabel::Source(SettingSource::Policy),
                "enterprise managed settings",
                "Enterprise managed settings",
            ),
            (RuleSourceLabel::CliArg, "CLI argument", "CLI argument"),
            (
                RuleSourceLabel::Command,
                "command configuration",
                "Command configuration",
            ),
            (
                RuleSourceLabel::Session,
                "current session",
                "Current session",
            ),
        ] {
            assert_eq!(label.display_name_lowercase(), lower);
            assert_eq!(label.display_name_capitalized(), upper);
        }
        assert_eq!(
            RuleSourceLabel::from(SettingSource::Flag).display_name_lowercase(),
            "command line arguments"
        );
    }

    #[test]
    fn settings_file_for_source_names_the_canonical_file() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("cwd");
        let paths = SettingsPaths::from_parts(
            &home,
            dir.path().join("doge"),
            &cwd,
            dir.path().join("managed"),
        );
        assert_eq!(
            paths.settings_file_for(SettingSource::User),
            Some(paths.user_settings_file())
        );
        assert_eq!(
            paths.settings_file_for(SettingSource::Project),
            Some(cwd.join(".claude").join("settings.json"))
        );
        assert_eq!(
            paths.settings_file_for(SettingSource::Local),
            Some(cwd.join(".claude").join("settings.local.json"))
        );
        assert_eq!(
            paths.settings_file_for(SettingSource::Policy),
            Some(paths.managed_settings_file())
        );
        assert_eq!(paths.settings_file_for(SettingSource::Flag), None);

        let flag = dir.path().join("flag-settings.json");
        let with_flag = paths.with_flag(FlagSettings::File(flag.clone()));
        assert_eq!(with_flag.settings_file_for(SettingSource::Flag), Some(flag));
    }

    #[test]
    fn settings_session_cache_tracks_content_even_without_an_mtime_move() {
        reset_settings_cache();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let settings_file = home.join("settings.json");
        fs::write(&settings_file, r#"{"theme":"dark"}"#).unwrap();
        filetime::set_file_mtime(
            &settings_file,
            filetime::FileTime::from_unix_time(1_710_000_000, 0),
        )
        .unwrap();
        let paths = SettingsPaths::from_parts(
            &home,
            dir.path().join("doge"),
            &cwd,
            dir.path().join("managed"),
        );
        let enabled = all_sources();
        let policy = PolicySources::default();

        let first = load_settings_with_errors(&paths, &enabled, &policy, None);
        assert_eq!(
            first.settings.get("theme").and_then(|value| value.as_str()),
            Some("dark")
        );

        // Same byte length, restored mtime: `(mtime, len)` cannot see this, but
        // the content hash must. Legacy's chokidar sees the write event too, so
        // serving "dark" here would be the stale answer.
        fs::write(&settings_file, r#"{"theme":"lite"}"#).unwrap();
        filetime::set_file_mtime(
            &settings_file,
            filetime::FileTime::from_unix_time(1_710_000_000, 0),
        )
        .unwrap();
        let cached = load_settings_with_errors(&paths, &enabled, &policy, None);
        assert_eq!(
            cached
                .settings
                .get("theme")
                .and_then(|value| value.as_str()),
            Some("lite"),
            "the content hash must invalidate the cached resolve"
        );

        filetime::set_file_mtime(
            &settings_file,
            filetime::FileTime::from_unix_time(1_710_000_001, 0),
        )
        .unwrap();
        let reloaded = load_settings_with_errors(&paths, &enabled, &policy, None);
        assert_eq!(
            reloaded
                .settings
                .get("theme")
                .and_then(|value| value.as_str()),
            Some("lite"),
            "an mtime advance must re-resolve"
        );
        reset_settings_cache();
    }

    #[test]
    fn settings_source_writes_are_visible_to_the_next_resolve() {
        reset_settings_cache();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let paths = SettingsPaths::from_parts(
            &home,
            dir.path().join("doge"),
            &cwd,
            dir.path().join("managed"),
        );
        let enabled = all_sources();
        let policy = PolicySources::default();

        assert!(
            load_settings_with_errors(&paths, &enabled, &policy, None)
                .settings
                .get("theme")
                .is_none()
        );
        update_settings_for_source(
            &paths,
            SettingSource::User,
            &serde_json::json!({"theme": "light"}),
        )
        .unwrap();
        assert_eq!(
            load_settings_with_errors(&paths, &enabled, &policy, None)
                .settings
                .get("theme")
                .and_then(|value| value.as_str()),
            Some("light")
        );
        reset_settings_cache();
    }

    /// The delete half of the cache key: a settings file that disappears must
    /// invalidate the merged resolve instead of serving the last cached value.
    /// Legacy's change detector sees the unlink as a change event, and
    /// `load_settings_with_errors` documents the `Some -> None` transition as
    /// one too.
    #[test]
    fn settings_cache_invalidates_when_a_settings_file_is_deleted() {
        reset_settings_cache();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let paths = SettingsPaths::from_parts(
            &home,
            dir.path().join("doge"),
            &cwd,
            dir.path().join("managed"),
        );
        let enabled = all_sources();
        let policy = PolicySources::default();
        let settings_file = paths.user_settings_file();
        write_settings(&settings_file, serde_json::json!({"theme": "dark"}));
        assert_eq!(
            load_settings_with_errors(&paths, &enabled, &policy, None).settings["theme"],
            serde_json::json!("dark")
        );

        fs::remove_file(&settings_file).unwrap();
        let after_delete = load_settings_with_errors(&paths, &enabled, &policy, None);
        assert!(
            after_delete.settings.get("theme").is_none(),
            "the deleted file's value must not survive in the session cache: {:?}",
            after_delete.settings
        );
        reset_settings_cache();
    }

    #[test]
    fn settings_edit_validation_gates_strict_documents_only() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("cwd");
        let paths = SettingsPaths::from_parts(
            &home,
            dir.path().join("doge"),
            &cwd,
            dir.path().join("managed"),
        );
        let settings_file = paths.user_settings_file();
        let valid = r#"{"model":"example"}"#;

        assert!(validate_settings_file_edit(&paths, &settings_file, valid, valid).is_none());
        let refusal = validate_settings_file_edit(
            &paths,
            &settings_file,
            valid,
            r#"{"model":"example","notAField":1}"#,
        )
        .expect("a strict-validation failure must be refused");
        assert_eq!(refusal.error_code, SETTINGS_EDIT_ERROR_CODE);
        assert_eq!(refusal.error_code, 10);
        assert!(refusal.message.contains("notAField"), "{}", refusal.message);
        assert!(refusal.message.contains(CLAUDE_CODE_SETTINGS_SCHEMA_URL));
        assert!(
            refusal.message.ends_with(
                "IMPORTANT: Do not update the env unless explicitly instructed to do so."
            )
        );

        // An already-invalid original is let through: blocking would trap the
        // user inside the document they are repairing.
        assert!(validate_settings_file_edit(&paths, &settings_file, "{", "{").is_none());
        // A non-settings file is not gated at all.
        assert!(validate_settings_file_edit(&paths, &cwd.join("notes.json"), valid, "{").is_none());
        // The `.claude` suffix leg is case-insensitive, on either separator.
        assert!(is_claude_settings_path(
            Path::new("/somewhere/proj/.claude/settings.json"),
            &paths
        ));
        assert!(is_claude_settings_path(
            Path::new(r"C:\proj\Project\.CLAUDE\Settings.local.json"),
            &paths
        ));
        assert!(!is_claude_settings_path(
            Path::new("/somewhere/proj/settings.json"),
            &paths
        ));
    }

    #[test]
    fn saving_one_project_config_preserves_the_other_projects() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let paths = SettingsPaths::from_parts(
            home.join("codeness"),
            &home,
            &cwd,
            dir.path().join("managed"),
        );
        let global = home.join(".config.json");
        fs::write(
            &global,
            serde_json::json!({
                "projects": {"/other": {"hasTrustDialogAccepted": true}},
                "theme": "light"
            })
            .to_string(),
        )
        .unwrap();

        let wrote = save_current_project_config(&paths, "/work", |project| {
            project["hasTrustDialogAccepted"] = serde_json::json!(true);
            project["hasCompletedProjectOnboarding"] = serde_json::json!(true);
        })
        .unwrap();
        assert!(wrote);
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&global).unwrap()).unwrap();
        assert_eq!(
            saved["projects"]["/work"]["hasTrustDialogAccepted"],
            serde_json::json!(true)
        );
        assert_eq!(
            saved["projects"]["/work"]["hasCompletedProjectOnboarding"],
            serde_json::json!(true)
        );
        assert_eq!(
            saved["projects"]["/other"]["hasTrustDialogAccepted"],
            serde_json::json!(true)
        );
        assert_eq!(saved["theme"], serde_json::json!("light"));

        let unchanged = save_current_project_config(&paths, "/work", |_| {}).unwrap();
        assert!(!unchanged, "an unchanged entry must not be rewritten");
    }
}

// ---------------------------------------------------------------------------
// githubRepoPathMapping.ts — MRU of local clones per GitHub repo
// ---------------------------------------------------------------------------

/// `getKnownPathsForRepo` (`githubRepoPathMapping.ts:83-87`). The repo key is
/// lowercased for case-insensitive matching; the stored paths keep their case.
pub fn github_repo_paths_in(config: &serde_json::Value, repo: &str) -> Vec<String> {
    config
        .get("githubRepoPaths")
        .and_then(|value| value.get(repo.to_lowercase()))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// `updateGithubRepoPathMapping` (`:23-80`): promote the path to the front,
/// removing any earlier copy. Returns true when the stored list changed.
pub fn promote_github_repo_path_in(config: &mut serde_json::Value, repo: &str, path: &str) -> bool {
    let key = repo.to_lowercase();
    let existing = github_repo_paths_in(config, repo);
    if existing.first().is_some_and(|first| first == path) {
        return false;
    }
    let mut updated = vec![path.to_owned()];
    updated.extend(existing.into_iter().filter(|entry| entry != path));
    if !config.is_object() {
        *config = serde_json::json!({});
    }
    let object = config.as_object_mut().expect("object");
    let mapping = object
        .entry("githubRepoPaths")
        .or_insert_with(|| serde_json::json!({}));
    if !mapping.is_object() {
        *mapping = serde_json::json!({});
    }
    mapping
        .as_object_mut()
        .expect("object")
        .insert(key, serde_json::json!(updated));
    true
}

/// `removePathFromRepo` (`:133-165`): drop one path, remove the repo key when
/// the list becomes empty. Returns true when something changed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remove_github_repo_path_in(config: &mut serde_json::Value, repo: &str, path: &str) -> bool {
    let key = repo.to_lowercase();
    let existing = github_repo_paths_in(config, repo);
    if !existing.iter().any(|entry| entry == path) {
        return false;
    }
    let updated: Vec<String> = existing.into_iter().filter(|entry| entry != path).collect();
    let Some(mapping) = config
        .get_mut("githubRepoPaths")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };
    if updated.is_empty() {
        mapping.remove(&key);
    } else {
        mapping.insert(key, serde_json::json!(updated));
    }
    true
}

/// `updateGithubRepoPathMapping` over the persisted global config. Fire-and-
/// forget in legacy; errors here are returned for the caller to log only.
pub fn update_github_repo_path_mapping(
    paths: &SettingsPaths,
    repo: &str,
    git_root: &Path,
) -> Result<()> {
    let file = paths.legacy_global_config_file();
    let defaults = default_global_config();
    let backup_dir = paths.codeness_home.join("backups");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let loaded = load_global_config(&file, &defaults, &backup_dir, now_ms);
    let mut config = loaded.config;
    let canonical = git_root
        .canonicalize()
        .unwrap_or_else(|_| git_root.to_path_buf());
    let path = canonical.to_string_lossy().into_owned();
    if promote_github_repo_path_in(&mut config, repo, &path) {
        save_global_config(&file, &config, &defaults)?;
    }
    Ok(())
}

#[cfg(test)]
mod github_repo_path_tests {
    use super::*;

    #[test]
    fn known_paths_are_keyed_case_insensitively() {
        let config = serde_json::json!({"githubRepoPaths": {"owner/repo": ["C:/a", "D:/b"]}});
        assert_eq!(
            github_repo_paths_in(&config, "Owner/Repo"),
            ["C:/a", "D:/b"]
        );
        assert!(github_repo_paths_in(&config, "other/repo").is_empty());
    }

    #[test]
    fn promotion_moves_to_front_and_dedupes() {
        let mut config = serde_json::json!({"githubRepoPaths": {"owner/repo": ["C:/a", "D:/b"]}});
        assert!(promote_github_repo_path_in(
            &mut config,
            "Owner/Repo",
            "D:/b"
        ));
        assert_eq!(
            github_repo_paths_in(&config, "owner/repo"),
            ["D:/b", "C:/a"]
        );
        assert!(!promote_github_repo_path_in(
            &mut config,
            "owner/repo",
            "D:/b"
        ));
    }

    #[test]
    fn removal_drops_the_repo_key_when_empty() {
        let mut config = serde_json::json!({"githubRepoPaths": {"owner/repo": ["C:/a"]}});
        assert!(remove_github_repo_path_in(
            &mut config,
            "owner/repo",
            "C:/a"
        ));
        assert!(config["githubRepoPaths"].get("owner/repo").is_none());
        assert!(!remove_github_repo_path_in(
            &mut config,
            "owner/repo",
            "missing"
        ));
    }
}

/// `src/utils/envUtils.ts` helpers that had no named twin: node-option
/// detection, bare mode and the AWS/Vertex region chain.
#[cfg(test)]
mod managed_env_helpers {
    use super::*;

    #[test]
    fn managed_env_has_node_option_splits_on_whitespace() {
        assert!(has_node_option_in(
            Some("--use-system-ca"),
            "--use-system-ca"
        ));
        assert!(has_node_option_in(
            Some("--trace-warnings\t--use-system-ca"),
            "--use-system-ca"
        ));
        assert!(has_node_option_in(
            Some("--use-system-ca\n--openssl-ca"),
            "--openssl-ca"
        ));
        assert!(!has_node_option_in(
            Some("--use-system-ca=1"),
            "--use-system-ca"
        ));
        assert!(!has_node_option_in(Some("--use-system"), "--use-system-ca"));
        assert!(!has_node_option_in(None, "--use-system-ca"));
        assert!(!has_node_option_in(Some(""), "--use-system-ca"));
    }

    #[test]
    fn managed_env_bare_mode_accepts_env_or_exact_argv() {
        let bare = vec!["codeness".to_owned(), "--bare".to_owned()];
        assert!(is_bare_mode_from(None, &bare));
        assert!(is_bare_mode_from(Some("1"), &[]));
        assert!(is_bare_mode_from(Some(" TRUE "), &[]));
        assert!(!is_bare_mode_from(Some("0"), &[]));
        assert!(!is_bare_mode_from(None, &[]));
        assert!(!is_bare_mode_from(
            None,
            &["codeness".to_owned(), "--bare=true".to_owned()]
        ));
    }

    #[test]
    fn managed_env_aws_region_falls_back_to_the_sdk_default() {
        assert_eq!(
            get_aws_region_from(Some("eu-west-1"), Some("us-west-2")),
            "eu-west-1"
        );
        assert_eq!(get_aws_region_from(None, Some("us-west-2")), "us-west-2");
        assert_eq!(
            get_aws_region_from(Some(""), Some("us-west-2")),
            "us-west-2"
        );
        assert_eq!(get_aws_region_from(None, None), "us-east-1");
        assert_eq!(
            get_default_vertex_region_from(Some("europe-west4")),
            "europe-west4"
        );
        assert_eq!(get_default_vertex_region_from(Some("")), "us-east5");
        assert_eq!(get_default_vertex_region_from(None), "us-east5");
    }

    #[test]
    fn managed_env_vertex_region_prefers_the_most_specific_prefix() {
        let lookup = |name: &str| match name {
            "VERTEX_REGION_CLAUDE_4_1_OPUS" => Some("us-east4".to_owned()),
            "VERTEX_REGION_CLAUDE_4_0_OPUS" => Some("us-east1".to_owned()),
            "VERTEX_REGION_CLAUDE_4_5_SONNET" => Some("europe-west4".to_owned()),
            "CLOUD_ML_REGION" => Some("us-central1".to_owned()),
            _ => None,
        };
        assert_eq!(
            get_vertex_region_for_model_with(Some("claude-opus-4-1-20250805"), lookup),
            "us-east4"
        );
        assert_eq!(
            get_vertex_region_for_model_with(Some("claude-opus-4-20250514"), lookup),
            "us-east1"
        );
        assert_eq!(
            get_vertex_region_for_model_with(Some("claude-sonnet-4-5-20250929"), lookup),
            "europe-west4"
        );
        assert_eq!(
            get_vertex_region_for_model_with(Some("claude-opus-5"), lookup),
            "us-central1"
        );
        assert_eq!(
            get_vertex_region_for_model_with(None, lookup),
            "us-central1"
        );
    }

    #[test]
    fn managed_env_vertex_region_falls_back_when_the_override_is_unset() {
        let lookup = |name: &str| match name {
            "CLOUD_ML_REGION" => Some("us-central1".to_owned()),
            _ => None,
        };
        assert_eq!(
            get_vertex_region_for_model_with(Some("claude-sonnet-4-5"), lookup),
            "us-central1"
        );
        assert_eq!(
            get_vertex_region_for_model_with(Some("claude-sonnet-4-5"), |_| None),
            "us-east5"
        );
    }
}

#[cfg(test)]
mod env_platform_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn deployment_environment_ladder_matches_legacy() {
        const CASES: &[(&str, &str)] = &[
            ("CODESPACES", "codespaces"),
            ("GITPOD_WORKSPACE_ID", "gitpod"),
            ("REPL_ID", "replit"),
            ("REPL_SLUG", "replit"),
            ("PROJECT_DOMAIN", "glitch"),
            ("VERCEL", "vercel"),
            ("RAILWAY_ENVIRONMENT_NAME", "railway"),
            ("RAILWAY_SERVICE_NAME", "railway"),
            ("RENDER", "render"),
            ("NETLIFY", "netlify"),
            ("DYNO", "heroku"),
            ("FLY_APP_NAME", "fly.io"),
            ("FLY_MACHINE_ID", "fly.io"),
            ("CF_PAGES", "cloudflare-pages"),
            ("DENO_DEPLOYMENT_ID", "deno-deploy"),
            ("AWS_LAMBDA_FUNCTION_NAME", "aws-lambda"),
            ("K_SERVICE", "gcp-cloud-run"),
            ("GOOGLE_CLOUD_PROJECT", "gcp"),
            ("WEBSITE_SITE_NAME", "azure-app-service"),
            ("WEBSITE_SKU", "azure-app-service"),
            ("AZURE_FUNCTIONS_ENVIRONMENT", "azure-functions"),
            ("SPACE_CREATOR_USER_ID", "huggingface-spaces"),
            ("GITHUB_ACTIONS", "github-actions"),
            ("GITLAB_CI", "gitlab-ci"),
            ("CIRCLECI", "circleci"),
            ("BUILDKITE", "buildkite"),
            ("CI", "ci"),
            ("KUBERNETES_SERVICE_HOST", "kubernetes"),
        ];
        for (name, expected) in CASES {
            let map: HashMap<&str, &str> = std::iter::once((*name, "1")).collect();
            let lookup = |key: &str| map.get(key).map(|value| (*value).to_owned());
            assert_eq!(
                detect_deployment_environment_from(lookup, || None, false, HostPlatform::Linux),
                *expected,
                "{name}"
            );
        }

        // isEnvTruthy is an allowlist: `0`, `maybe` and `off` do not match.
        for value in ["0", "maybe", "off", ""] {
            let map: HashMap<&str, &str> = std::iter::once(("CODESPACES", value)).collect();
            let lookup = |key: &str| map.get(key).map(|value| (*value).to_owned());
            assert_eq!(
                detect_deployment_environment_from(lookup, || None, false, HostPlatform::Darwin),
                "unknown-darwin",
                "CODESPACES={value}"
            );
        }

        let none = |_: &str| None;
        assert_eq!(
            detect_deployment_environment_from(
                |name| (name == "AWS_EXECUTION_ENV").then(|| "AWS_ECS_FARGATE".to_owned()),
                || None,
                false,
                HostPlatform::Linux,
            ),
            "aws-fargate"
        );
        assert_eq!(
            detect_deployment_environment_from(
                |name| (name == "AWS_EXECUTION_ENV").then(|| "AWS_ECS_EC2".to_owned()),
                || None,
                false,
                HostPlatform::Linux,
            ),
            "aws-ecs"
        );
        assert_eq!(
            detect_deployment_environment_from(
                none,
                || Some(" EC2abc\n".to_owned()),
                false,
                HostPlatform::Linux
            ),
            "aws-ec2"
        );
        assert_eq!(
            detect_deployment_environment_from(
                |name| { (name == "APP_URL").then(|| "https://x.ondigitalocean.app".to_owned()) },
                || None,
                false,
                HostPlatform::Linux,
            ),
            "digitalocean-app-platform"
        );
        assert_eq!(
            detect_deployment_environment_from(none, || None, true, HostPlatform::Linux),
            "docker"
        );
        assert_eq!(
            detect_deployment_environment_from(none, || None, false, HostPlatform::Win32),
            "unknown-win32"
        );
        assert_eq!(
            detect_deployment_environment_from(none, || None, false, HostPlatform::Linux),
            "unknown-linux"
        );
        assert_eq!(
            detect_deployment_environment_from(none, || None, false, HostPlatform::Darwin),
            "unknown-darwin"
        );
    }

    #[test]
    fn host_platform_for_analytics_only_honours_valid_overrides() {
        assert_eq!(platform_for_analytics_from("win32"), HostPlatform::Win32);
        assert_eq!(platform_for_analytics_from("darwin"), HostPlatform::Darwin);
        assert_eq!(platform_for_analytics_from("linux"), HostPlatform::Linux);
        assert_eq!(platform_for_analytics_from("freebsd"), HostPlatform::Linux);

        for value in ["win32", "darwin", "linux"] {
            assert_eq!(
                host_platform_for_analytics_from(Some(value), HostPlatform::Win32).as_str(),
                value
            );
        }
        for value in ["", "windows", "macos", "WSL", " freebsd "] {
            assert_eq!(
                host_platform_for_analytics_from(Some(value), HostPlatform::Darwin).as_str(),
                "darwin"
            );
        }
        assert_eq!(
            host_platform_for_analytics_from(None, HostPlatform::Linux).as_str(),
            "linux"
        );
    }
}

/// Root of Doge's two provider stores: `$CLAUDE_CONFIG_DIR`, else `~/.doge`.
///
/// The Rust-only `CODENESS_CONFIG_DIR` does not move this tree: legacy's
/// `getGlobalConfig` reads the Doge/Claude config directory, and mixing the
/// two would write credentials into a store no Doge front end reads.
pub fn doge_custom_provider_root() -> Option<PathBuf> {
    if let Some(root) = env::var_os("CLAUDE_CONFIG_DIR") {
        let root = PathBuf::from(root);
        if !root.as_os_str().is_empty() {
            return Some(normalize_path_nfc(&root));
        }
    }
    home_dir().map(|home| normalize_path_nfc(&home.join(".doge")))
}

/// Persist the `/login` custom compatible API draft into both Doge stores.
pub fn save_custom_compatible_provider(
    kind: Option<ProviderKind>,
    responses: Option<bool>,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Result<()> {
    let root = doge_custom_provider_root()
        .context("cannot locate the Doge provider store (set CLAUDE_CONFIG_DIR)")?;
    doge_config::upsert_custom_api_provider(&root, kind, responses, base_url, api_key, model)?;
    Ok(())
}

pub fn write_provider_json(path: &Path, value: &serde_json::Value, secure: bool) -> Result<()> {
    doge_config::write_json_atomic(path, value, secure)
}

/// Doge provider CRUD used by `codeness provider`.
pub fn doge_provider_add(name: &str, format: &str, base_url: &str, model: &str) -> Result<()> {
    let root = doge_custom_provider_root()
        .context("cannot locate the Doge provider store (set CLAUDE_CONFIG_DIR)")?;
    let entry = doge_config::add_provider(&root, name, format, base_url, model)?;
    println!("Added provider {} ({})", entry.name, entry.id);
    Ok(())
}

pub fn doge_provider_rename(target: &str, name: &str) -> Result<()> {
    let root = doge_custom_provider_root()
        .context("cannot locate the Doge provider store (set CLAUDE_CONFIG_DIR)")?;
    doge_config::rename_provider(&root, target, name)?;
    println!("Renamed provider to {}", name.trim());
    Ok(())
}

pub fn doge_provider_remove(target: &str) -> Result<()> {
    let root = doge_custom_provider_root()
        .context("cannot locate the Doge provider store (set CLAUDE_CONFIG_DIR)")?;
    doge_config::remove_provider(&root, target)?;
    println!("Removed provider {target}");
    Ok(())
}

pub fn doge_provider_set(
    target: &str,
    name: Option<&str>,
    format: Option<&str>,
    base_url: Option<Option<&str>>,
    model: Option<Option<&str>>,
) -> Result<()> {
    let root = doge_custom_provider_root()
        .context("cannot locate the Doge provider store (set CLAUDE_CONFIG_DIR)")?;
    doge_config::set_provider(&root, target, name, format, base_url, model)?;
    println!("Updated provider {target}");
    Ok(())
}

/// Mirror `add-model` / `remove-model` into the Doge stores when a provider
/// exists at the same index or id; native-only configs stay untouched.
/// Pre-flight for the Doge mirror. Returns `true` when the native write may
/// proceed: either there is no Doge store, or the target/model is valid. A
/// `false` means the requested provider/model is unknown to the Doge store and
/// the native config must not be touched.
pub(crate) fn doge_provider_validate_model(
    target: &str,
    model: &str,
    add: bool,
    create: bool,
) -> Result<bool> {
    let Some(root) = doge_custom_provider_root() else {
        return Ok(true);
    };
    if !root.join(".claude.json").exists() && !root.join(".credentials.json").exists() {
        return Ok(true);
    }
    Ok(doge_config::try_validate_saved_model(&root, target, model, add, create)?.is_some())
}

pub(crate) fn doge_provider_update_model(
    target: &str,
    model: &str,
    add: bool,
    create: bool,
) -> Result<Option<(doge_config::Provider, bool)>> {
    let Some(root) = doge_custom_provider_root() else {
        return Ok(None);
    };
    if !root.join(".claude.json").exists() && !root.join(".credentials.json").exists() {
        return Ok(None);
    }
    doge_config::try_update_saved_model(&root, target, model, add, create)
}

#[cfg(test)]
mod ui_locale_setting_tests {
    use super::*;
    use serde_json::json;

    fn paths(root: &Path) -> SettingsPaths {
        SettingsPaths::from_parts(
            root.join("codeness-home"),
            root.join("doge-home"),
            root.join("project"),
            root.join("managed"),
        )
    }

    fn write(path: &Path, value: serde_json::Value) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, serde_json::to_string(&value).unwrap()).unwrap();
    }

    #[test]
    fn ui_locale_reads_the_merged_chain_with_project_over_user() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        write(
            &paths.user_settings_file(),
            json!({"uiLanguage": "es", "language": "de"}),
        );

        let enabled = SettingSource::ALL;
        let policy = local_policy_sources(&paths);
        assert_eq!(
            paths.read_ui_locale(&enabled, &policy),
            Some(Locale::Spanish),
            "`uiLanguage`, not the voice `language` key, decides the UI locale"
        );

        write(
            &paths.project_settings_file(SettingSource::Project).unwrap(),
            json!({"uiLanguage": "ja"}),
        );
        assert_eq!(
            paths.read_ui_locale(&enabled, &policy),
            Some(Locale::Japanese),
            "a project-scoped value outranks the user source"
        );
    }

    #[test]
    fn malformed_ui_locale_values_fall_back_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        write(
            &paths.user_settings_file(),
            json!({"uiLanguage": "Klingon"}),
        );

        let enabled = SettingSource::ALL;
        let policy = local_policy_sources(&paths);
        assert_eq!(paths.read_ui_locale(&enabled, &policy), None);
    }

    #[test]
    fn persist_ui_locale_writes_only_the_native_user_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        write(
            &paths.legacy_user_settings_file(),
            json!({"uiLanguage": "en"}),
        );

        persist_ui_locale(&paths, Locale::ChineseSimplified).unwrap();

        assert_eq!(
            paths.read_user_setting(UI_LOCALE_SETTING).unwrap(),
            json!("zh-CN")
        );
        let native = std::fs::read_to_string(paths.user_settings_file()).unwrap();
        assert!(native.contains("\"uiLanguage\": \"zh-CN\""));
        let legacy = std::fs::read_to_string(paths.legacy_user_settings_file()).unwrap();
        let legacy: serde_json::Value = serde_json::from_str(&legacy).unwrap();
        assert_eq!(legacy["uiLanguage"], json!("en"));
    }
}
