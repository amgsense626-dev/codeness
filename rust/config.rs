use std::{
    collections::{BTreeMap, HashSet},
    env, fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::i18n::Locale;
use crate::{cli_args::Options, config_transaction};

// Re-export so callers can use crate::config::{ApiFormat, ProviderKind}.
// The canonical definitions live in `provider_types` (api ↔ config cycle break).
pub use crate::provider_types::{ApiFormat, ProviderKind};

/// Public settings/configuration documents are not transcripts and should
/// remain far smaller than the native session cap.
pub(crate) const MAX_PUBLIC_CONFIG_BYTES: u64 = 64 * 1024 * 1024;
/// A repository `.gitignore` is edited only to add one local settings rule;
/// bound the best-effort read while leaving ample room for generated projects.
const MAX_GITIGNORE_BYTES: u64 = 4 * 1024 * 1024;

pub fn read_public_config_bytes(file: &Path) -> Result<Option<Vec<u8>>> {
    config_transaction::read_bounded_document(file, MAX_PUBLIC_CONFIG_BYTES, "configuration")
}

/// Load the unfiltered object under the target lock. The read-only settings
/// parser can discard unknown or invalid fields, which an edit must preserve.
fn read_settings_for_edit(target: &Path) -> Result<serde_json::Value> {
    let Some(bytes) = read_public_config_bytes(target)? else {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    };
    let text = std::str::from_utf8(&bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Failed to read raw settings from {}: {error}",
                target.display()
            ),
        )
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim().is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    let value: serde_json::Value = serde_json::from_str(text).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Invalid JSON syntax in settings file at {}: {error}",
                target.display()
            ),
        )
    })?;
    if !value.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("settings document {} is not an object", target.display()),
        )
        .into());
    }
    Ok(value)
}

fn commit_settings_edit(file: &Path, target: &Path, value: &serde_json::Value) -> Result<()> {
    if !value.is_object() {
        bail!(
            "edited settings document {} is not an object",
            target.display()
        );
    }
    let mut contents = serde_json::to_vec_pretty(value)?;
    contents.push(b'\n');
    ensure_public_config_size(target, contents.len())?;
    crate::fs_atomic::write_atomic(
        target,
        &contents,
        &crate::fs_atomic::WriteOptions::default(),
    )?;
    // A failed replacement has no watcher echo. Marking it would suppress the
    // next external edit to this path.
    mark_internal_write(file);
    Ok(())
}

/// Read/edit/commit an explicitly selected public settings document under its
/// stable resolved-target lock. Callers choose the path and edit the latest
/// object supplied here; a snapshot read before the lock is not accepted.
pub(crate) fn update_public_settings_document(
    file: &Path,
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<()>,
) -> Result<()> {
    config_transaction::update(
        file,
        read_settings_for_edit,
        |value| {
            let object = value
                .as_object_mut()
                .context("settings document is not an object")?;
            edit(object)
        },
        |target, value| commit_settings_edit(file, target, value),
    )
}

fn ensure_public_config_size(file: &Path, size: usize) -> Result<()> {
    ensure_public_config_size_with_limit(file, size, MAX_PUBLIC_CONFIG_BYTES)
}

fn ensure_public_config_size_with_limit(file: &Path, size: usize, max_bytes: u64) -> Result<()> {
    let size = u64::try_from(size).context("configuration size does not fit in u64")?;
    if size > max_bytes {
        bail!(
            "configuration {} exceeds the {}-byte size limit",
            file.display(),
            max_bytes
        );
    }
    Ok(())
}

#[cfg(test)]
mod public_config_write_bound_tests {
    use super::*;
    use serde_json::json;

    fn oversized_value() -> serde_json::Value {
        json!({"oversized": "x".repeat(MAX_PUBLIC_CONFIG_BYTES as usize + 1)})
    }

    #[test]
    fn public_config_writer_size_guard_accepts_exact_cap_and_rejects_one_byte_over() {
        let path = Path::new("synthetic-config.json");
        assert!(ensure_public_config_size_with_limit(path, 8, 8).is_ok());
        let error = ensure_public_config_size_with_limit(path, 9, 8)
            .expect_err("one byte over the public cap must be rejected");
        assert!(error.to_string().contains("size limit"));
    }

    #[test]
    fn global_config_writer_serializes_and_writes_at_injected_exact_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        let defaults = default_global_config();
        let config = json!({"synthetic": "ok"});
        let protected = crate::auth::protect_global_config(&config).unwrap();
        let filtered = filter_default_values(&protected, &defaults);
        let expected = serde_json::to_string_pretty(&filtered).unwrap();
        let exact_limit = expected.len() as u64;

        save_global_config_unlocked_with_limit(&file, &config, &defaults, None, exact_limit)
            .expect("serialized config at exact limit is written");
        let previous = fs::read(&file).unwrap();
        assert_eq!(previous, expected.as_bytes());

        let oversized = json!({"synthetic": "okx"});
        assert_eq!(
            serde_json::to_string_pretty(&oversized).unwrap().len(),
            expected.len() + 1
        );
        let error =
            save_global_config_unlocked_with_limit(&file, &oversized, &defaults, None, exact_limit)
                .expect_err("serialized config one byte over limit is rejected");
        assert!(error.to_string().contains("size limit"));
        assert_eq!(fs::read(&file).unwrap(), previous);
    }

    #[test]
    fn oversized_settings_edit_is_rejected_without_creating_the_document() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SettingsPaths::from_parts(dir.path(), dir.path(), dir.path(), dir.path());
        let file = paths.project_settings_file(SettingSource::Project).unwrap();
        let error = edit_settings_for_source(&paths, SettingSource::Project, |current| {
            *current = oversized_value();
            Ok(())
        })
        .unwrap_err();
        assert!(error.to_string().contains("size limit"));
        assert!(!file.exists());
    }

    #[test]
    fn oversized_global_config_save_preserves_the_existing_document() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        let original = br#"{"sentinel":true}"#;
        fs::write(&file, original).unwrap();
        let defaults = default_global_config();
        let error = save_global_config_unlocked(&file, &oversized_value(), &defaults, None)
            .expect_err("oversized public config must be rejected");
        assert!(error.to_string().contains("size limit"));
        assert_eq!(fs::read(&file).unwrap(), original);
    }

    #[test]
    fn oversized_codeness_public_provider_write_preserves_the_existing_document() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        let original = br#"{"sentinel":true}"#;
        fs::write(&file, original).unwrap();
        let error = codeness_config::write_json_atomic(&file, &oversized_value(), false)
            .expect_err("oversized public provider config must be rejected");
        assert!(error.to_string().contains("size limit"));
        assert_eq!(fs::read(&file).unwrap(), original);
    }
}

#[path = "codeness_config.rs"]
mod codeness_config;
pub(crate) use codeness_config::update_provider_api_key as update_codeness_provider_api_key;

// These filesystem-bound regressions belong to the root binary. The standalone
// `codeness-transaction` harness compiles `codeness_config.rs` in isolation and
// intentionally has no filesystem/transaction modules or tempfile dependency.
#[cfg(test)]
#[path = "../tests/codeness_config_read_bounds_regressions.rs"]
mod codeness_config_read_bounds_regressions;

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
pub(crate) const MAX_OAUTH_FILE_BYTES: u64 = 64 * 1024;
pub(crate) const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";

/// Resolved runtime configuration.
///
/// Combines settings from CLI arguments, environment variables, config files,
/// and legacy Codeness configuration (read-only).
///
/// # Resolution Order
///
/// Settings are resolved in this priority (highest to lowest):
/// 1. CLI arguments (`--model`, `--base-url`, etc.)
/// 2. `CODENESS_*` environment variables
/// 3. Explicit config file (`--settings`)
/// 4. Default config (`~/.codeness/config.json`)
/// 5. Legacy Codeness config (read-through, no writes)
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
    Codeness,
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
            ProviderCatalogBackend::Codeness => codeness_custom_provider_root()?,
            ProviderCatalogBackend::Native => env::var_os("CODENESS_CONFIG_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .map(|value| normalize_path_nfc(&value))
                .or_else(|| home_dir().map(|home| normalize_path_nfc(&home.join(".codeness"))))?,
        };
        match self.backend {
            ProviderCatalogBackend::Native => {
                codeness_config::read_native_stored_api_key(&root, id)
            }
            ProviderCatalogBackend::Codeness => codeness_config::read_stored_api_key(&root, id),
        }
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

/// Resolves native sources first, then Codeness provider compatibility.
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
    /// A named native credential or stored Codeness key wins over generic keys.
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
        // The canonical config document was already read here; the settings
        // file still contributes through the user chain. An explicit alternate
        // CLAUDE_CONFIG_DIR may supply a separate lower-precedence read source.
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
        // Consult the alternate read source only when it is a distinct file.
        // Both default roots now name ~/.codeness; do not read settings twice.
        let legacy_settings_model = (settings_gates_allow
            && settings_paths.legacy_user_settings_file() != settings_paths.user_settings_file())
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
        let codeness_providers =
            self.codeness_providers_tolerating(&source, &file, allow_missing_credentials)?;
        let using_codeness = codeness_providers
            .as_ref()
            .is_some_and(|list| !list.entries.is_empty());
        let mut native_id = if using_codeness {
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
            native_id.and_then(|id| codeness_config::read_native_stored_api_key(&config_dir, id))
        } else {
            None
        };
        let codeness = if let Some(id) = selected_id.filter(|_| using_codeness) {
            Some(
                codeness_providers
                    .as_ref()
                    .and_then(|list| list.entries.iter().find(|entry| entry.id == id))
                    .with_context(|| format!("unknown Codeness provider id: {id}"))?
                    .clone(),
            )
        } else {
            codeness_providers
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
            // `activeCustomProvider.provider`: a Codeness row that stored a valid
            // `provider`. An unrecognised value normalizes to `undefined`
            // (`customApiStorage.ts:60-63`) and so does NOT count as naming one.
            codeness.as_ref().is_some_and(|entry| entry.kind.is_some()),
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
            codeness.as_ref().and_then(|entry| entry.responses),
        );
        let api_format = if explicit_selection {
            profile
                .map(|entry| entry.api_format)
                .or_else(|| codeness.as_ref().map(codeness_config::Provider::api_format))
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
                .map_or_else(
                    || {
                        Ok(codeness
                            .as_ref()
                            .map_or(ApiFormat::default(), codeness_config::Provider::api_format))
                    },
                    |value| parse_format(&value),
                )?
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
                .or_else(|| {
                    codeness
                        .as_ref()
                        .and_then(codeness_config::Provider::wire_override)
                })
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
                _ => codeness
                    .as_ref()
                    .and_then(codeness_config::Provider::wire_override)
                    // `ApiFormat` cannot name Gemini, so a compatible endpoint
                    // the global put on the Gemini wire is carried here — the
                    // same channel a Codeness row with `provider: "gemini"` uses.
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
                ApiFormat::Anthropic => DEFAULT_ANTHROPIC_BASE_URL.to_owned(),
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
            .or(file.base_url.filter(|_| !using_codeness))
            .or_else(|| {
                (!explicit_selection)
                    .then(|| env::var("CODENESS_BASE_URL").ok())
                    .flatten()
            })
            .or(provider_base_url.filter(|_| !explicit_selection))
            .or_else(|| {
                codeness
                    .as_ref()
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
                codeness
                    .as_ref()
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
            .or(file
                .model
                .filter(|_| !explicit_selection || !using_codeness))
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
            // Every provider needs an explicit deployment or configured tier.
            // The empty-resolution path below handles headless validation and
            // lets interactive sessions reach the configuration repair UI.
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
            codeness
                .as_ref()
                .and_then(|entry| entry.api_key.clone())
                .filter(|value| !value.trim().is_empty())
                // An imported native profile's own stored key is its
                // credential; a generic environment key must not silently
                // replace the account the user imported.
                .or_else(|| native_stored_key.clone())
                .or_else(|| from_env(route.credential_env))
                .or_else(|| from_env(api_key_name))
                .or_else(|| provider_key_names.iter().find_map(|name| from_env(name)))
                .with_context(|| {
                    format!(
                        "set {} or a stored credential for the compatible endpoint",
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
        } else if explicit_selection && codeness.is_some() {
            codeness
                .as_ref()
                .and_then(|entry| entry.api_key.clone())
                .filter(|value| !value.trim().is_empty())
                .or_else(|| {
                    env::var("CODENESS_API_KEY")
                        .ok()
                        .filter(|value| !value.trim().is_empty())
                })
                .context("selected Codeness provider has no API key")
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
            // exports the stored key INTO `CODENESS_API_KEY`, and `auth.ts` asks
            // the variable first. An UNSET variable still falls through to the
            // stored row below, so an import keeps working untouched.
            value
        } else if let Some(value) = native_stored_key.clone() {
            // The selected native profile's own stored key beats generic
            // environment sources, matching the Codeness row's precedence
            // (`resolve_provider` doc). The `api_key_env` branch above wins
            // when the profile names a variable that is actually set.
            value
        } else if let Some(value) = codeness_api_key(
            codeness
                .as_ref()
                .filter(|entry| entry.stored_key_precedes_codeness_env()),
        ) {
            // OpenAI/Gemini rows keep their stored-account preference now that
            // the provider environment key and generic key share one name.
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
        } else if let Some(value) = codeness_api_key(
            codeness
                .as_ref()
                .filter(|entry| !entry.stored_key_precedes_codeness_env()),
        ) {
            // Other rows retain the generic/family-environment-first fallback.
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
                let value = anthropic_oauth_credential(&base_url, || {
                    crate::auth::config_dir().ok()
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
        let profile_id = codeness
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

    /// [`Self::codeness_providers`] with the startup tolerance applied.
    ///
    /// A corrupt legacy provider store (`~/.codeness/.credentials.json`) is the
    /// same recoverable-document class as a stale provider list:
    /// `codeness_config::read_all` makes a malformed secure sidecar a hard error
    /// specifically so a *writer* never overwrites an unreadable credential
    /// store with an empty one. Startup is only a reader, and it must not brick
    /// the CLI before the TUI has a repair surface. Interactive mode therefore
    /// degrades to "no legacy provider" — the file is left exactly as it was,
    /// so nothing is lost — while headless, which has no `/provider` to repair
    /// it, keeps the strict error.
    fn codeness_providers_tolerating(
        &self,
        source: &SettingsSource,
        file: &SettingsFile,
        tolerate: bool,
    ) -> Result<Option<codeness_config::Providers>> {
        match self.codeness_providers(source, file) {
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

    fn codeness_providers(
        &self,
        source: &SettingsSource,
        file: &SettingsFile,
    ) -> Result<Option<codeness_config::Providers>> {
        self.codeness_root(source, file)?
            .map(|root| codeness_config::read_all(&root))
            .transpose()
    }

    fn codeness_root(
        &self,
        source: &SettingsSource,
        file: &SettingsFile,
    ) -> Result<Option<PathBuf>> {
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
                Some(home) => normalize_path_nfc(&home.join(".codeness")),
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
            .codeness_providers_tolerating(&source, &file, tolerate_stale)?
            .filter(|list| !list.entries.is_empty())
        {
            return Ok(ProviderCatalog {
                backend: ProviderCatalogBackend::Codeness,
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
                        .and_then(|root| {
                            codeness_config::read_native_stored_api_key(root, &entry.id)
                        })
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
            ProviderCatalogBackend::Codeness => {
                let root = self
                    .codeness_root(&source, &file)?
                    .context("Codeness provider storage is unavailable")?;
                codeness_config::select_provider(&root, id)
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
                config_transaction::update(
                    &path,
                    |target| {
                        config_transaction::read_object(target)?
                            .with_context(|| format!("settings disappeared: {}", path.display()))
                    },
                    |value| {
                        let still_exists = value
                            .get("providers")
                            .and_then(serde_json::Value::as_array)
                            .is_some_and(|entries| {
                                entries.iter().any(|entry| {
                                    entry.get("id").and_then(serde_json::Value::as_str) == Some(id)
                                })
                            });
                        if !still_exists {
                            bail!("unknown provider id: {id}");
                        }
                        value["current_provider_id"] = serde_json::json!(id);
                        Ok(())
                    },
                    |target, value| {
                        let protected = crate::auth::protect_global_config(value)?;
                        codeness_config::write_json_atomic(target, &protected, false)
                    },
                )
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
/// `missing Chat choices`. The Codeness path never had this problem because
/// `codeness_config::Provider::wire_override` yields only Gemini and the mode comes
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

fn codeness_api_key(provider: Option<&codeness_config::Provider>) -> Option<String> {
    // The resolver consults the single canonical environment key once. This
    // helper supplies only the selected row, never another profile's key.
    provider
        .and_then(|entry| entry.api_key.clone())
        .filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod oauth_file_limit_tests {
    use super::*;

    fn json_document_with_size(size: usize) -> Vec<u8> {
        const PREFIX: &[u8] = br#"{"access_token":"synthetic-token","padding":""#;
        const SUFFIX: &[u8] = b"\"}";
        assert!(size >= PREFIX.len() + SUFFIX.len());
        let mut contents = Vec::with_capacity(size);
        contents.extend_from_slice(PREFIX);
        contents.resize(size - SUFFIX.len(), b'x');
        contents.extend_from_slice(SUFFIX);
        contents
    }

    #[test]
    fn accepts_native_oauth_json_at_the_file_size_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("oauth.json");
        let contents = json_document_with_size(MAX_OAUTH_FILE_BYTES as usize);
        fs::write(path, contents).unwrap();

        assert_eq!(
            crate::auth::native_oauth_token(directory.path()).as_deref(),
            Some("synthetic-token")
        );
    }

    #[test]
    fn rejects_native_oauth_json_one_byte_over_the_file_size_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("oauth.json");
        let contents = json_document_with_size(MAX_OAUTH_FILE_BYTES as usize + 1);
        fs::write(path, contents).unwrap();

        assert!(crate::auth::native_oauth_token(directory.path()).is_none());
    }
}

/// Resolve the OAuth credential exactly as the Anthropic request path does.
/// The config-home lookup stays lazy so an explicit environment token does not
/// require a home directory. Native `oauth.json` is read without a base-URL
/// gate; only the upstream Claude Code fallback is restricted to a first-party
/// URL, after the native record is missing or unusable.
pub(crate) fn anthropic_oauth_credential(
    base_url: &str,
    config_dir: impl FnOnce() -> Option<PathBuf>,
) -> Option<String> {
    env::var("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .or_else(|| env::var("ANTHROPIC_AUTH_TOKEN").ok())
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            // OAuth lives in the writable CodeNess home, not the settings
            // document root. A native record wins regardless of base URL;
            // Claude Code's home is the fallback, matching the request path's
            // existing account choice.
            let dir = config_dir()?;
            crate::auth::native_oauth_token(&dir).or_else(|| {
                upstream_oauth_base_url_is_allowed(base_url)
                    .then(|| crate::auth::upstream_oauth_token(&dir))
                    .flatten()
            })
        })
}

/// Base-URL gate for the upstream Claude Code fallback on auth surfaces that
/// have the process environment rather than a fully resolved `Settings` value.
/// `CODENESS_BASE_URL` keeps its resolver precedence over `ANTHROPIC_BASE_URL`;
/// with neither set, the same first-party default applies. A present empty
/// value remains an explicit, invalid URL and therefore cannot activate an
/// upstream stored credential. Native `oauth.json` is checked before this gate.
pub(crate) fn environment_stored_oauth_base_url_is_allowed() -> bool {
    let base_url = env::var("CODENESS_BASE_URL")
        .ok()
        .or_else(|| env::var("ANTHROPIC_BASE_URL").ok())
        .unwrap_or_else(|| DEFAULT_ANTHROPIC_BASE_URL.to_owned());
    upstream_oauth_base_url_is_allowed(&base_url)
}

/// Whether an upstream Claude Code credential may be reused for `base_url`.
/// This predicate does not apply to the native `oauth.json` record.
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
        self.max_tokens_for_model_at_origin(model, None)
    }

    pub(crate) fn max_tokens_for_model_at_origin(&self, model: &str, origin: Option<&str>) -> u32 {
        self.max_tokens.unwrap_or_else(|| {
            let tokens = crate::compact::model_max_output_tokens_for_deployment(model, origin);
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
            .split_once(':')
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
    let contents = match read_public_config_bytes(file) {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(contents) => contents,
            Err(error) => {
                report_config_messages(
                    file,
                    "",
                    &[format!("configuration is not valid UTF-8: {error}")],
                );
                return SettingsFile::default();
            }
        },
        Ok(None) => {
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
    let contents = match read_public_config_bytes(file) {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(contents) => contents,
            Err(error) => {
                report_config_messages(
                    file,
                    "",
                    &[format!("configuration is not valid UTF-8: {error}")],
                );
                return serde_json::Value::Null;
            }
        },
        Ok(None) => {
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
/// already backed up rather than duplicated. Recovery backups use the same
/// redaction as pre-write backups; a document that cannot be handled safely is
/// never copied verbatim.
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
    match crate::auth::redact_config_backup(contents.as_bytes()) {
        Err(error) => messages.push(format!(
            "The corrupted file was not backed up because it could not be safely redacted: {error}"
        )),
        Ok(redacted) => match fs::create_dir_all(backup_dir) {
            Err(error) => messages.push(format!(
                "The corrupted file was not backed up because the backup directory could not be created: {error}"
            )),
            Ok(()) => match create_corrupted_backup(backup_dir, &file_base, &redacted, now_ms) {
                Ok(None) => {
                    messages.push("The corrupted file has already been backed up.".to_owned());
                }
                Ok(Some(path)) => {
                    messages.push(format!(
                        "The corrupted file has been backed up to: {}",
                        path.display()
                    ));
                    backup_created = Some(path);
                }
                Err(error) => messages.push(format!(
                    "The corrupted file was not backed up because it could not be written: {error}"
                )),
            },
        },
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

fn corrupted_backup_matches(path: &Path, expected: &[u8]) -> bool {
    use io::Read;

    if !fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.len() == expected.len() as u64)
    {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut buffer = [0; 8192];
    for chunk in expected.chunks(buffer.len()) {
        let block = &mut buffer[..chunk.len()];
        if file.read_exact(block).is_err() || block != chunk {
            return false;
        }
    }
    matches!(file.read(&mut buffer[..1]), Ok(0))
}

/// Some readers use a fixed timestamp of zero. Publish without replacing a
/// previous recovery, even if another reader just claimed the same name.
fn create_corrupted_backup(
    dir: &Path,
    file_base: &str,
    redacted: &[u8],
    mut timestamp: u64,
) -> Result<Option<PathBuf>> {
    use io::Write;

    let prefix = format!("{file_base}.corrupted.");
    if directory_names(dir).iter().any(|name| {
        name.starts_with(&prefix) && corrupted_backup_matches(&dir.join(name), redacted)
    }) {
        return Ok(None);
    }

    let mut name = format!("{prefix}{timestamp}");
    let (mut destination, mut staged) = crate::fs_atomic::temporary_sibling(&dir.join(&name))?;
    staged.write_all(redacted)?;
    staged.as_file().sync_all()?;
    loop {
        match staged.persist_noclobber(&destination) {
            Ok(_) => return Ok(Some(dir.join(name))),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                if corrupted_backup_matches(&destination, redacted) {
                    return Ok(None);
                }
                staged = error.file;
                timestamp = timestamp
                    .checked_add(1)
                    .context("backup timestamp overflow")?;
                name = format!("{prefix}{timestamp}");
                destination.set_file_name(&name);
            }
            Err(error) => return Err(error.error.into()),
        }
    }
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
    "CODENESS_API_KEY",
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
    "CODENESS_API_KEY",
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
    let Ok(Some(bytes)) = read_public_config_bytes(file) else {
        return;
    };
    let Ok(contents) = String::from_utf8(bytes) else {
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
            // Apply the same Windows name equivalence before filtering as at
            // merge/apply time; case aliases must not bypass host-owned keys.
            let name = if cfg!(windows) {
                name.to_ascii_uppercase()
            } else {
                name.clone()
            };
            let value = js_to_string(raw);
            if self.ssh_tunnel_auth && SSH_TUNNEL_PROTECTED_VARS.contains(&name.as_str()) {
                continue;
            }
            if self.host_managed_provider && is_provider_managed_env_var(&name) {
                continue;
            }
            if self.spawn_env_keys.as_ref().is_some_and(|keys| {
                keys.contains(&name)
                    || (cfg!(windows) && keys.iter().any(|key| key.eq_ignore_ascii_case(&name)))
            }) {
                continue;
            }
            out.insert(name, value);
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

/// Reset persisted routing hints, but never delete the operator's canonical
/// CODENESS_API_KEY. Host-managed and SSH filters still protect that key from
/// settings-sourced overrides; stored provider keys are not exported here.
const PERSISTED_PROVIDER_ENV_VARS: [&str; 2] = ["ANTHROPIC_BASE_URL", "ANTHROPIC_MODEL"];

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

/// The routing-only reset derived from `applyPersistedCustomApiEndpointEnv`.
///
/// Legacy deletes routing/key names and then re-lays them from the persisted row
/// (`:211-221`). This port applies the DELETE and deliberately not the re-layer, so
/// the position in the plan is still legacy's (between the global-document assign and
/// the trusted-source loop — `:137` -> `:138` -> `:144` in the safe stage,
/// `:190` -> `:191` -> `:193` in the full one) and only the restore is dropped. The
/// measured behaviour of the interleaving is encoded in
/// `reset_persisted_provider_env`'s tests: a shell-exported routing hint is `<deleted>`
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
/// * **It fights this port's credential isolation.** `SettingsResolver::codeness_root`
///   (`config.rs:647-682`) refuses the stored Codeness credential whenever a route was
///   chosen explicitly — and `ANTHROPIC_BASE_URL` is one of the eight names that gate
///   it. The resolver reads the selected row's key directly; publishing that key
///   into the canonical environment at startup closes that gate for the
///   rest of the run and lets a stored key authenticate a route the user pointed
///   elsewhere. Measured:
///   `tests/codeness_config_fixture.rs::explicit_routes_and_settings_never_borrow_stored_
///   codeness_credentials` reached its own mock carrying `fake-must-not-leak` WITH the
///   restore, and passes without it (fixture suite 1 pass / 6 fail -> 5 pass / 2 fail).
///
/// CODENESS_API_KEY is now the sole primary key name, not a disposable persisted
/// provider placeholder. Leave shell/trusted-source assignments intact; do not
/// restore a stored row into it. Host-managed/SSH and pre-/post-trust filters
/// continue to decide which settings assignments are allowed.
///
/// So parity and the fork's isolation contract genuinely collide here, and the
/// restore is the half that loses. The narrow divergence it buys: a child process
/// this port spawns does not inherit the active row's base URL/key/model (a nested
/// `codeness` re-reads the row from disk and resolves the same values, since
/// `CLAUDE_CONFIG_DIR` is untouched). Routing hints are still reset at the same
/// point, while the explicit canonical key survives. Stored-row re-layering is
/// deliberately NOT reproduced here; see the reasons above and the wiring request in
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
    /// `~/.codeness` (or `$CODENESS_CONFIG_DIR`) — the writable state root.
    pub codeness_home: PathBuf,
    /// Alternate read root from `$CLAUDE_CONFIG_DIR`, else `~/.codeness`.
    /// It may equal codeness_home; this field itself never grants write access.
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
            .unwrap_or_else(|| normalize_path_nfc(&home.join(".codeness")));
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
    /// `SettingsResolver::codeness_root` (`$CLAUDE_CONFIG_DIR`, else `~/.codeness`), so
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
                .or_else(|| home_dir().map(|home| home.join(".codeness")))
                .map(|value| normalize_path_nfc(&value))
                .unwrap_or_else(|| PathBuf::from(".codeness")),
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
    /// A distinct alternate settings file is lowest precedence. The canonical
    /// order is config.json then settings.json, with settings winning even when
    /// both default roots coincide. Every exact path is read at most once.
    pub fn files_for_source(&self, source: SettingSource) -> Vec<PathBuf> {
        match source {
            SettingSource::User => {
                let canonical = self.user_settings_file();
                let native_config = self.native_config_file();
                let legacy = self.legacy_user_settings_file();
                let mut files = Vec::new();
                if legacy != canonical {
                    files.push(legacy);
                }
                for candidate in [native_config, canonical] {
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

    /// Read one key from the merged **user** settings source: a distinct alternate
    /// settings file, then canonical config.json, then canonical settings.json.
    /// Coincident default roots contribute each file once. Later files win,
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
    /// which is `~/.codeness` by default and must not shadow it.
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
    /// 2. no `CLAUDE_CONFIG_DIR` → `getCodenessGlobalConfigFile()`,
    ///    `<home>/.claude.json` (`src/utils/codenessConfigDir.ts:8-10`).
    /// 3. `CLAUDE_CONFIG_DIR` set → `<home>/.claude<suffix>.json`, with the
    ///    suffix from [`crate::auth::oauth_config_file_suffix`]
    ///    (`src/constants/oauth.ts:18-31`).
    ///
    /// `<home>` is [`Self::legacy_home`], which is `$CLAUDE_CONFIG_DIR` else
    /// `~/.codeness` (`:2197`) — exactly legacy's `getClaudeConfigHomeDir()`
    /// (`src/utils/envUtils.ts:7-14`) and `getCodenessConfigDir()`
    /// (`src/utils/codenessConfigDir.ts:4-6`), so all three legs land in one root.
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
    // Settings documents have a public-read cap. The watcher should treat an
    // oversized or unreadable file as an unavailable fingerprint, just as it
    // already does for metadata/read failures, instead of allocating it in full.
    let bytes = read_public_config_bytes(path).ok()??;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(FileFingerprint {
        modified,
        len: bytes.len() as u64,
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
        // `getCodenessGlobalConfigFile()`.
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
    /// `customApiConfig.apiKey || process.env.CODENESS_API_KEY` (`claude.ts:1861`,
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
        credential_env: "CODENESS_API_KEY",
    };
    match kind {
        // `chat_completions` when the mode is absent (`claude.ts:1836`,
        // `customApiStorage.ts:64-69`).
        ProviderKind::OpenAiChat => Some(route(match endpoint_openai_mode {
            Some(true) => ApiFormat::OpenaiResponses,
            _ => ApiFormat::Openai,
        })),
        // `ApiFormat` cannot name Gemini, so the caller carries the family in
        // `Settings::provider` — the channel a Codeness row with
        // `provider: "gemini"` already uses (`codeness_config.rs` `wire_override`).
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
                // Windows environment names are case-insensitive. Collapse
                // aliases while source precedence is still known, before the
                // env BTreeMap orders differently-cased spellings for apply.
                // Otherwise a lower-priority `codeness_api_key` could overwrite
                // a trusted flag's `CODENESS_API_KEY` at process-environment time.
                if cfg!(windows) && key == "env" {
                    if let (Some(target_env), Some(source_env)) = (
                        target_map
                            .get_mut(key)
                            .and_then(serde_json::Value::as_object_mut),
                        value.as_object(),
                    ) {
                        for (name, value) in source_env {
                            target_env.retain(|existing, _| {
                                existing == name || !existing.eq_ignore_ascii_case(name)
                            });
                            match target_env.get_mut(name) {
                                Some(existing) => merge_settings(existing, value),
                                None => {
                                    target_env.insert(name.clone(), value.clone());
                                }
                            }
                        }
                        continue;
                    }
                }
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
    let contents = match read_public_config_bytes(path) {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(contents) => contents,
            Err(_) => {
                return ParsedSettingsFile {
                    settings: None,
                    errors: Vec::new(),
                };
            }
        },
        Err(error) => {
            let size_limited = error
                .chain()
                .any(|cause| cause.to_string().contains("size limit"));
            if size_limited {
                return ParsedSettingsFile {
                    settings: None,
                    errors: vec![ValidationError::new(
                        Some(path.to_string_lossy().into_owned()),
                        "",
                        format!(
                            "Settings file exceeds the {MAX_PUBLIC_CONFIG_BYTES}-byte size limit"
                        ),
                    )],
                };
            }
            // `handleFileSystemError` logs ENOENT and nothing else reaches the
            // caller (settings.ts:157-170, 227-230).
            return ParsedSettingsFile {
                settings: None,
                errors: Vec::new(),
            };
        }
        Ok(None) => {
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
    /// The legacy validator accepts an object, boolean, or array container.
    /// Kept separate from [`FieldKind::Object`] so generated schemas preserve
    /// the same top-level type contract.
    ObjectBooleanOrArray,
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
    ("fileSuggestion", FieldKind::ObjectBooleanOrArray),
    ("respectGitignore", FieldKind::Bool),
    ("cleanupPeriodDays", FieldKind::NonNegativeInteger),
    ("env", FieldKind::StringRecord),
    ("attribution", FieldKind::ObjectBooleanOrArray),
    ("includeCoAuthoredBy", FieldKind::Bool),
    ("includeGitInstructions", FieldKind::Bool),
    ("permissions", FieldKind::Object),
    ("model", FieldKind::String),
    ("modelSelection", FieldKind::ObjectBooleanOrArray),
    ("modelAliases", FieldKind::ObjectBooleanOrArray),
    ("availableModels", FieldKind::StringArray),
    ("modelOverrides", FieldKind::StringRecord),
    ("enableAllProjectMcpServers", FieldKind::Bool),
    ("enabledMcpjsonServers", FieldKind::StringArray),
    ("disabledMcpjsonServers", FieldKind::StringArray),
    ("allowedMcpServers", FieldKind::ObjectBooleanOrArray),
    ("deniedMcpServers", FieldKind::ObjectBooleanOrArray),
    ("hooks", FieldKind::Object),
    ("worktree", FieldKind::ObjectBooleanOrArray),
    ("disableAllHooks", FieldKind::Bool),
    ("defaultShell", FieldKind::Enum(&["bash", "powershell"])),
    ("allowManagedHooksOnly", FieldKind::Bool),
    ("allowedHttpHookUrls", FieldKind::StringArray),
    ("httpHookAllowedEnvVars", FieldKind::StringArray),
    ("allowManagedPermissionRulesOnly", FieldKind::Bool),
    ("allowManagedMcpServersOnly", FieldKind::Bool),
    (
        "strictPluginOnlyCustomization",
        FieldKind::ObjectBooleanOrArray,
    ),
    ("statusLine", FieldKind::ObjectBooleanOrArray),
    ("enabledPlugins", FieldKind::ObjectBooleanOrArray),
    ("extraKnownMarketplaces", FieldKind::ObjectBooleanOrArray),
    ("strictKnownMarketplaces", FieldKind::ObjectBooleanOrArray),
    ("blockedMarketplaces", FieldKind::ObjectBooleanOrArray),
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
    ("sandbox", FieldKind::ObjectBooleanOrArray),
    ("feedbackSurveyRate", FieldKind::Number),
    ("spinnerTipsEnabled", FieldKind::Bool),
    ("spinnerVerbs", FieldKind::ObjectBooleanOrArray),
    ("spinnerTipsOverride", FieldKind::ObjectBooleanOrArray),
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
    ("pluginConfigs", FieldKind::ObjectBooleanOrArray),
    ("remote", FieldKind::ObjectBooleanOrArray),
    ("autoUpdatesChannel", FieldKind::Enum(&["latest", "stable"])),
    ("minimumVersion", FieldKind::String),
    ("plansDirectory", FieldKind::String),
    ("channelsEnabled", FieldKind::Bool),
    ("allowedChannelPlugins", FieldKind::ObjectBooleanOrArray),
    ("prefersReducedMotion", FieldKind::Bool),
    ("autoMemoryEnabled", FieldKind::Bool),
    ("autoMemoryDirectory", FieldKind::String),
    ("autoDreamEnabled", FieldKind::Bool),
    ("showThinkingSummaries", FieldKind::Bool),
    ("skipDangerousModePermissionPrompt", FieldKind::Bool),
    ("skipAutoPermissionPrompt", FieldKind::Bool),
    ("useAutoModeDuringPlan", FieldKind::Bool),
    ("autoMode", FieldKind::ObjectBooleanOrArray),
    ("disableAutoMode", FieldKind::Enum(&["disable"])),
    ("sshConfigs", FieldKind::ObjectBooleanOrArray),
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
    if let Some(permissions) = object.get("permissions").filter(|value| value.is_object()) {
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
    if let Some(hooks) = object.get("hooks").filter(|value| value.is_object()) {
        validate_hooks(hooks, &mut errors);
    }
    if let Some(cleanup) = object.get("cleanupPeriodDays") {
        if cleanup.as_f64().is_some_and(|number| number < 0.0) {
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
    if kind == FieldKind::NonNegativeInteger
        && value
            .as_f64()
            .is_some_and(|number| number >= 0.0 && number.fract() != 0.0)
    {
        errors.push(invalid_type(None, key, "integer", value));
        return;
    }
    let valid = match kind {
        FieldKind::Bool => value.is_boolean(),
        FieldKind::String => value.is_string(),
        FieldKind::Number => value.is_number(),
        // The number type check is separate from integer/minimum rules, as in
        // Zod's `.nonnegative().int()` chain.
        FieldKind::NonNegativeInteger => value.is_number(),
        FieldKind::StringArray => value
            .as_array()
            .is_some_and(|items| items.iter().all(serde_json::Value::is_string)),
        FieldKind::Object => value.is_object(),
        FieldKind::ObjectBooleanOrArray => {
            value.is_object() || value.is_boolean() || value.is_array()
        }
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
        FieldKind::Object | FieldKind::ObjectBooleanOrArray | FieldKind::StringRecord => {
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
            FieldKind::ObjectBooleanOrArray => {
                serde_json::json!({ "type": ["object", "boolean", "array"] })
            }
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
            let Ok(Some(bytes)) = read_public_config_bytes(&file) else {
                continue;
            };
            let Ok(contents) = String::from_utf8(bytes) else {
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
// retention job that deletes `~/.codeness` transcripts would break the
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
    // Follow the entire final-leaf symlink chain (including dangling links),
    // so atomic replacement never replaces an intermediate link itself.
    let target = config_transaction::resolve_symlink_chain(path)?;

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

/// Settings-sync's whole-file replacement holds the lock for the resolved
/// target and commits to that same path. Revalidating after lock acquisition
/// prevents a retargeted alias from being written under the old target's lock.
pub(crate) fn write_text_atomically_under_resolved_document_lock(
    path: &Path,
    contents: &[u8],
) -> Result<()> {
    config_transaction::run_resolved_target(path, |target| {
        crate::fs_atomic::write_atomic(target, contents, &crate::fs_atomic::WriteOptions::default())
    })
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
/// An explicit alternate read root is not a write destination. The write goes
/// through [`update_settings_for_source`], which validates existing JSON and
/// resets the settings cache. With coincident roots this is the same settings file.
pub fn persist_ui_locale(paths: &SettingsPaths, locale: Locale) -> Result<()> {
    update_settings_for_source(
        paths,
        SettingSource::User,
        &serde_json::json!({ UI_LOCALE_SETTING: locale.code() }),
    )
}

/// `updateSettingsForSource`. User writes go to codeness_home, never to a
/// separately configured alternate read root. Returns an error instead of
/// overwriting a file with invalid JSON; coincident roots name the same file.
pub fn update_settings_for_source(
    paths: &SettingsPaths,
    source: SettingSource,
    update: &serde_json::Value,
) -> Result<()> {
    edit_settings_for_source(paths, source, |current| {
        apply_settings_update(current, update);
        Ok(())
    })
}

/// Edit a settings document while holding its resolved target's lock.
pub(crate) fn edit_settings_for_source(
    paths: &SettingsPaths,
    source: SettingSource,
    edit: impl FnOnce(&mut serde_json::Value) -> Result<()>,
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
    config_transaction::run_resolved_target(&file, |target| {
        let mut current = read_settings_for_edit(target)?;
        edit(&mut current)?;
        commit_settings_edit(&file, target, &current)
    })?;
    reset_settings_cache();
    if source == SettingSource::Local
        && let Some(relative) = SettingsPaths::relative_settings_file_for(source)
    {
        let _ = add_file_glob_rule_to_gitignore(relative, &paths.cwd);
    }
    Ok(())
}

#[cfg(test)]
mod settings_edit_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn both_settings_editors_accept_bom_and_preserve_unrelated_values() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SettingsPaths::from_parts(dir.path(), dir.path(), dir.path(), dir.path());
        let file = paths.user_settings_file();
        let original = b"\xef\xbb\xbf{\"model\":\"kept\",\"custom\":[1,true]}";
        let expected = Some(json!({"model":"kept", "custom":[1,true], "uiLanguage":"en"}));
        fs::write(&file, original).unwrap();
        update_settings_for_source(&paths, SettingSource::User, &json!({"uiLanguage":"en"}))
            .unwrap();
        assert_eq!(config_transaction::read_object(&file).unwrap(), expected);

        fs::write(&file, original).unwrap();
        update_public_settings_document(&file, |object| {
            object.insert("uiLanguage".into(), json!("en"));
            Ok(())
        })
        .unwrap();
        assert_eq!(config_transaction::read_object(&file).unwrap(), expected);
    }

    #[test]
    fn damaged_or_non_object_settings_never_reach_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SettingsPaths::from_parts(dir.path(), dir.path(), dir.path(), dir.path());
        let file = paths.user_settings_file();
        for original in [
            b"{broken".as_slice(),
            b"\xff",
            b"[1]",
            b"null",
            b"42",
            b"false",
            br#""keep""#,
        ] {
            fs::write(&file, original).unwrap();
            let error = edit_settings_for_source(&paths, SettingSource::User, |_| {
                panic!("invalid document reached the editor")
            })
            .unwrap_err();
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read(&file).unwrap(), original);
        }
    }

    #[test]
    fn invalid_edit_result_leaves_the_original_document_intact() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SettingsPaths::from_parts(dir.path(), dir.path(), dir.path(), dir.path());
        let file = paths.user_settings_file();
        let original = br#"{"keep":true}"#;
        fs::write(&file, original).unwrap();
        assert!(update_settings_for_source(&paths, SettingSource::User, &json!([])).is_err());
        assert_eq!(fs::read(&file).unwrap(), original);
    }

    #[cfg(windows)]
    #[test]
    fn failed_atomic_replacement_does_not_suppress_the_next_external_edit() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SettingsPaths::from_parts(dir.path(), dir.path(), dir.path(), dir.path());
        let file = paths.user_settings_file();
        fs::write(&file, b"{}").unwrap();
        let mut watcher = SettingsWatcher::for_files(vec![file.clone()]);
        let original = fs::metadata(&file).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&file, readonly).unwrap();
        let result = update_settings_for_source(&paths, SettingSource::User, &json!({"x":1}));
        fs::set_permissions(&file, original).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read(&file).unwrap(), b"{}");
        fs::write(&file, br#"{"external":true}"#).unwrap();
        assert!(watcher.poll_once());
    }
}

/// `addFileGlobRuleToGitignore` — best-effort; the local settings file is
/// gitignored so it never gets committed.
pub fn add_file_glob_rule_to_gitignore(relative_path: &str, cwd: &Path) -> Result<bool> {
    let gitignore = cwd.join(".gitignore");
    // This edit is explicitly best-effort. Preserve the prior empty fallback
    // for missing and other read errors. Do not truncate a document because an
    // oversized or non-regular .gitignore failed the bounded reader.
    let existing = match read_gitignore_bounded(&gitignore) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => return Ok(false),
        Err(_) => String::new(),
    };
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

fn read_gitignore_bounded(path: &Path) -> std::io::Result<String> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            ".gitignore is not a regular file",
        ));
    }
    read_gitignore_bounded_from_reader(file, metadata.len(), MAX_GITIGNORE_BYTES)
}

fn read_gitignore_bounded_from_reader(
    mut reader: impl std::io::Read,
    metadata_len: u64,
    max_bytes: u64,
) -> std::io::Result<String> {
    use std::io::Read as _;

    if metadata_len > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            ".gitignore exceeds its size limit",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata_len).unwrap_or(0));
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            ".gitignore grew past its size limit while reading",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod gitignore_read_bounds_tests {
    use super::{
        MAX_GITIGNORE_BYTES, add_file_glob_rule_to_gitignore, read_gitignore_bounded,
        read_gitignore_bounded_from_reader,
    };
    use std::io::{self, Cursor, Read};

    struct GrowingReader {
        remaining: usize,
        consumed: usize,
    }

    impl Read for GrowingReader {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(output.len());
            output[..count].fill(b'x');
            self.remaining -= count;
            self.consumed += count;
            Ok(count)
        }
    }

    #[test]
    fn gitignore_reader_accepts_exact_limit_and_rejects_one_byte_over() {
        assert_eq!(
            read_gitignore_bounded_from_reader(Cursor::new(b"four"), 4, 4).unwrap(),
            "four"
        );
        assert!(read_gitignore_bounded_from_reader(Cursor::new(b"large"), 4, 4).is_err());
        assert!(read_gitignore_bounded_from_reader(Cursor::new(b"large"), 5, 4).is_err());
    }

    #[test]
    fn gitignore_reader_stops_at_cap_plus_one_when_file_grows() {
        let mut reader = GrowingReader {
            remaining: 100,
            consumed: 0,
        };
        assert!(read_gitignore_bounded_from_reader(&mut reader, 1, 8).is_err());
        assert_eq!(reader.consumed, 9);
    }

    #[test]
    fn oversized_gitignore_is_left_intact_by_the_best_effort_update() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".gitignore");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_GITIGNORE_BYTES + 1).unwrap();
        assert!(read_gitignore_bounded(&path).is_err());
        assert!(
            !add_file_glob_rule_to_gitignore(".codeness/settings.local.json", directory.path())
                .unwrap()
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            MAX_GITIGNORE_BYTES + 1
        );
    }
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
/// key are preserved; the write goes through [`update_global_config`]
/// so the usual pre-write backup applies.
pub fn save_current_project_config(
    paths: &SettingsPaths,
    project_path: &str,
    update: impl FnOnce(&mut serde_json::Value),
) -> Result<bool> {
    let file = paths.legacy_global_config_file();
    let defaults = default_global_config();
    let backup_dir = paths.backup_dir();
    update_global_config(&file, &defaults, Some(&backup_dir), |config| {
        let current = current_project_config(config, project_path);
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
        Ok(true)
    })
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
        Some("enabled" | "no_permissions" | "not_configured") => ("global", auto_updates),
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
        let bytes = read_public_config_bytes(file)?
            .with_context(|| format!("{} disappeared before backup", file.display()))?;
        let bytes = crate::auth::redact_config_backup(&bytes)?;
        write_text_atomically(&path, &bytes)
            .with_context(|| format!("could not back up {}", file.display()))?;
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
    let contents = match read_public_config_bytes(file) {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(contents) => contents,
            Err(error) => {
                return GlobalConfigLoad {
                    config: defaults.clone(),
                    messages: vec![format!(
                        "CodeNess configuration file at {} could not be read as UTF-8: {error}",
                        file.display()
                    )],
                    corrupted: false,
                    backup_created: None,
                };
            }
        },
        Ok(None) => {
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

/// Coordinate a non-global document's full read/edit/commit lifecycle with
/// the same stable sibling locks. Do not call a locking writer recursively.
pub(crate) fn with_document_lock<T>(file: &Path, action: impl FnOnce() -> Result<T>) -> Result<T> {
    config_transaction::run(file, action)
}

pub(crate) fn recover_pending_provider_transaction_if_present(file: &Path) -> Result<()> {
    codeness_config::recover_pending_provider_transaction_if_present(file)
}

pub(crate) fn ensure_no_pending_provider_transaction_under_public_lock(file: &Path) -> Result<()> {
    codeness_config::ensure_no_pending_provider_transaction_under_public_lock(file)
}

/// Update the latest document while holding its cross-process lock. Callers
/// must edit the supplied value, not replace it with a previously read snapshot.
pub fn update_global_config<T>(
    file: &Path,
    defaults: &serde_json::Value,
    backup_dir: Option<&Path>,
    update: impl FnOnce(&mut serde_json::Value) -> Result<T>,
) -> Result<T> {
    // Lock-ordering invariant: recover any pending Codeness provider transaction
    // BEFORE acquiring `.claude.json.lock`, so recovery always locks in strict
    // private (`.credentials.json.lock`) -> public (`.claude.json.lock`) order
    // and can never AB-BA deadlock with a concurrent provider update.
    codeness_config::recover_pending_provider_transaction_if_present(file)?;
    config_transaction::update(
        file,
        |target| {
            codeness_config::ensure_no_pending_provider_transaction_under_public_lock(target)?;
            let mut config = defaults.clone();
            if let Some(stored) = config_transaction::read_object(target)? {
                merge_settings(&mut config, &stored);
            }
            Ok(config)
        },
        update,
        |target, config| save_global_config_unlocked(target, config, defaults, backup_dir),
    )
}

/// `file` is the resolved target whose document lock is held by the caller.
fn save_global_config_unlocked(
    file: &Path,
    config: &serde_json::Value,
    defaults: &serde_json::Value,
    backup_dir: Option<&Path>,
) -> Result<()> {
    save_global_config_unlocked_with_limit(
        file,
        config,
        defaults,
        backup_dir,
        MAX_PUBLIC_CONFIG_BYTES,
    )
}

fn save_global_config_unlocked_with_limit(
    file: &Path,
    config: &serde_json::Value,
    defaults: &serde_json::Value,
    backup_dir: Option<&Path>,
    max_bytes: u64,
) -> Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let protected = crate::auth::protect_global_config(config)?;
    let filtered = filter_default_values(&protected, defaults);
    let contents = serde_json::to_string_pretty(&filtered)?;
    ensure_public_config_size_with_limit(file, contents.len(), max_bytes)?;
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
    // Legacy's `saveConfig` asks for `0o600` (`config.ts:1171-1178`), which is
    // not expressible on Windows; the writer preserves an existing file's
    // read-only flag instead.
    crate::fs_atomic::write_atomic(
        file,
        contents.as_bytes(),
        &crate::fs_atomic::WriteOptions::default(),
    )?;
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
    /// The file was rewritten through the locked global-config writer.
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
        other => bail!("{other} is not iterable"),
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
    config_transaction::run_resolved_target(&file, |target| {
        if !target.is_file() {
            return Ok(MigrationRun {
                pending,
                ..MigrationRun::default()
            });
        }
        let now_ms = now_millis();
        let mut config = defaults.clone();
        if let Some(stored) = config_transaction::read_object(target)? {
            merge_settings(&mut config, &stored);
        }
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
            save_global_config_unlocked(target, &config, &defaults, Some(&backup))?;
        }
        Ok(MigrationRun {
            config_present: true,
            ran,
            changed,
            stamp_version,
            pending,
            failures,
        })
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

/// Lookup retains compatibility with existing legacy entries, including raw
/// values produced by the old last-20-character rule for short keys. New
/// provider writers no longer add a short key and remove its exact legacy
/// approval when that provider is edited.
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

#[cfg(test)]
mod custom_api_key_approval_compat_tests {
    use super::{CustomApiKeyStatus, get_custom_api_key_status};
    use serde_json::json;

    #[test]
    fn legacy_short_key_approvals_remain_readable_until_a_writer_migrates_them() {
        let legacy = json!({
            "customApiKeyResponses": {"approved": ["synthetic-short-key"], "rejected": []}
        });
        assert_eq!(
            get_custom_api_key_status(&legacy, "synthetic-short-key"),
            CustomApiKeyStatus::Approved
        );

        let migrated = json!({
            "customApiKeyResponses": {"approved": [], "rejected": []}
        });
        assert_eq!(
            get_custom_api_key_status(&migrated, "synthetic-short-key"),
            CustomApiKeyStatus::New
        );
    }

    #[test]
    fn provider_writer_migrates_a_short_approval_without_public_key_material() {
        let key = "synthetic-short-key";
        let current = json!({
            "customApiKeyResponses": {"approved": [key], "rejected": []}
        });
        let next = json!({
            "currentProviderId": "provider-one",
            "providers": [{"id": "provider-one", "apiKey": key}]
        });
        let persisted = crate::custom_api_storage::persist_custom_api_providers(&next, &current);
        let public = json!({
            "customApiKeyResponses": persisted.public_patch["customApiKeyResponses"].clone()
        });

        assert!(!persisted.public_patch.to_string().contains(key));
        assert_eq!(
            get_custom_api_key_status(&public, key),
            CustomApiKeyStatus::New
        );
        assert_eq!(persisted.secure_document["providers"][0]["apiKey"], key);
    }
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
/// persisted `userID` when the resolved global config has one. When an
/// existing profile has no identity, mint and persist it using the locked latest
/// document, so concurrent processes converge on the same value. If reading or
/// committing fails, retain an ephemeral in-memory id for this process.
///
/// An absent profile is never created by this getter. This preserves the
/// credential-resolution "dual store without writes" contract: headless runs
/// against a fresh configuration directory must not create config.json just
/// to obtain a telemetry identity. Such profiles send a different ephemeral
/// device id on each run until an explicit writable flow creates the profile.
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
                        // Return the identity chosen from the locked latest
                        // document, including one another process just minted.
                        if let Ok(persisted_id) =
                            update_global_config(&file, &defaults, Some(&backup), |current| {
                                Ok(get_or_create_user_id(current, &[]))
                            })
                        {
                            return persisted_id;
                        }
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
    // Lock-ordering invariant: recover any pending Codeness provider transaction
    // BEFORE acquiring `.claude.json.lock`, so recovery always locks in strict
    // private (`.credentials.json.lock`) -> public (`.claude.json.lock`) order
    // and can never AB-BA deadlock with a concurrent provider update.
    codeness_config::recover_pending_provider_transaction_if_present(&file)?;
    config_transaction::run_resolved_target(&file, |target| {
        codeness_config::ensure_no_pending_provider_transaction_under_public_lock(target)?;
        let loaded = load_global_config(target, &defaults, &backup_dir, now_ms);
        for message in &loaded.messages {
            eprintln!("codeness: {message}");
        }
        let mut config = loaded.config;
        // Keep the tolerant read above for its corruption warning/backup, but
        // never use its defaults as the source for overwriting an existing
        // document. The strict reader distinguishes missing from malformed,
        // non-object and unreadable files while this same document lock is held.
        let was_present = config_transaction::read_object(target)?.is_some();
        if was_present && config.get("firstStartTime").is_some() {
            return Ok(false);
        }
        record_first_start_time(&mut config, now_iso);
        if was_present {
            backup_config_file(
                target,
                &backup_dir,
                now_ms,
                MIN_BACKUP_INTERVAL_MS,
                MAX_BACKUPS,
            )?;
        }
        save_global_config_unlocked(target, &config, &defaults, None)?;
        Ok(true)
    })
}

#[cfg(test)]
mod startup_global_config_tests {
    use super::*;

    fn isolated_paths(home: &Path) -> SettingsPaths {
        SettingsPaths::from_parts(home, home, home, home)
    }

    #[test]
    fn oversized_global_config_uses_default_recovery_without_loading_the_document() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        let sparse = fs::File::create(&file).unwrap();
        sparse.set_len(MAX_PUBLIC_CONFIG_BYTES + 1).unwrap();
        let defaults = default_global_config();

        let loaded = load_global_config(&file, &defaults, &dir.path().join("backups"), 0);
        assert_eq!(loaded.config, defaults);
        assert!(!loaded.corrupted);
        assert!(
            loaded
                .messages
                .iter()
                .any(|message| message.contains("size limit"))
        );
    }

    #[test]
    fn distinct_recoveries_preserve_earlier_backups_at_a_fixed_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.json");
        let backups = dir.path().join("backups");
        let recover = |contents: &str| {
            fs::write(&file, contents).unwrap();
            let loaded = load_global_config(&file, &serde_json::json!({}), &backups, 0);
            assert!(loaded.corrupted);
            assert_eq!(fs::read_to_string(&file).unwrap(), contents);
            loaded.backup_created
        };
        let first = "{} // first";
        let second = "{} // other";
        let original = recover(first).unwrap();
        let next = recover(second).unwrap();
        assert_eq!(fs::read_to_string(original).unwrap(), first);
        assert_eq!(fs::read_to_string(next).unwrap(), second);
        assert!(recover(first).is_none());
        assert!(recover(second).is_none());
        assert_eq!(fs::read_dir(&backups).unwrap().count(), 2);
    }

    #[test]
    fn concurrent_recoveries_publish_each_payload_once_at_the_same_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let backups = dir.path();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for index in 0..8 {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    let bytes = if index % 2 == 0 { b"first" } else { b"other" };
                    create_corrupted_backup(backups, "config.json", bytes, 0).unwrap();
                });
            }
        });
        let mut copies: Vec<_> = fs::read_dir(backups)
            .unwrap()
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        copies.sort();
        assert_eq!(copies, ["first", "other"]);
    }

    #[test]
    fn oversized_settings_file_does_not_enter_settings_parse() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        let sparse = fs::File::create(&file).unwrap();
        sparse.set_len(MAX_PUBLIC_CONFIG_BYTES + 1).unwrap();

        let parsed = parse_settings_file(&file);
        assert!(parsed.settings.is_none());
        assert_eq!(parsed.errors.len(), 1);
        assert!(parsed.errors[0].message.contains("size limit"));
    }

    #[test]
    fn settings_chain_surfaces_oversized_file_as_a_validation_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = isolated_paths(dir.path());
        let file = paths.project_settings_file(SettingSource::Project).unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let sparse = fs::File::create(&file).unwrap();
        sparse.set_len(MAX_PUBLIC_CONFIG_BYTES + 1).unwrap();

        let loaded = load_settings_with_errors(
            &paths,
            &[SettingSource::Project],
            &PolicySources::default(),
            None,
        );
        assert!(
            loaded
                .settings
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
        );
        assert_eq!(loaded.errors.len(), 1);
        assert!(loaded.errors[0].message.contains("size limit"));
        let lines = settings_error_lines(&loaded.errors);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("size limit"));
    }

    #[test]
    fn oversized_settings_watcher_treats_document_as_unavailable_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        let sparse = fs::File::create(&file).unwrap();
        sparse.set_len(MAX_PUBLIC_CONFIG_BYTES + 1).unwrap();

        assert!(file_fingerprint(&file).is_none());
    }

    #[test]
    fn existing_damaged_documents_are_not_replaced_by_startup_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let paths = isolated_paths(dir.path());
        let file = dir.path().join(".claude.json");

        for invalid in [b"{broken".as_slice(), b"[]", b"null", b"42"] {
            fs::write(&file, invalid).unwrap();
            assert!(initialize_startup_global_config_at(&paths, 123, "synthetic-time").is_err());
            assert_eq!(fs::read(&file).unwrap(), invalid);
        }
    }

    #[test]
    fn unreadable_existing_document_is_not_replaced_by_startup_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let paths = isolated_paths(dir.path());
        let file = dir.path().join(".claude.json");
        fs::create_dir(&file).unwrap();

        assert!(initialize_startup_global_config_at(&paths, 123, "synthetic-time").is_err());
        assert!(file.is_dir());
    }

    #[test]
    fn failed_corruption_backup_still_prevents_startup_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let paths = isolated_paths(dir.path());
        let file = dir.path().join(".claude.json");
        let original = b"{broken";
        fs::write(&file, original).unwrap();
        // The corruption recovery's best-effort backup cannot create this path.
        fs::write(dir.path().join("backups"), b"not a directory").unwrap();

        assert!(initialize_startup_global_config_at(&paths, 123, "synthetic-time").is_err());
        assert_eq!(fs::read(&file).unwrap(), original);
    }

    #[test]
    fn failed_prewrite_backup_prevents_startup_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let paths = isolated_paths(dir.path());
        let file = dir.path().join(".claude.json");
        let original = br#"{"kept":true}"#;
        fs::write(&file, original).unwrap();
        // A file at the backup-directory path makes create_dir_all fail.
        fs::write(dir.path().join("backups"), b"not a directory").unwrap();

        assert!(initialize_startup_global_config_at(&paths, 123, "synthetic-time").is_err());
        assert_eq!(fs::read(&file).unwrap(), original);
    }

    #[test]
    fn missing_document_still_initializes_from_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let paths = isolated_paths(dir.path());
        let file = dir.path().join(".claude.json");

        assert!(initialize_startup_global_config_at(&paths, 123, "synthetic-time").unwrap());
        let stored: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(stored["firstStartTime"], "synthetic-time");
        assert!(stored.get("theme").is_none());
        let loaded = load_global_config(&file, &default_global_config(), &paths.backup_dir(), 124);
        assert_eq!(loaded.config["theme"], "dark");
    }

    fn seed_two_provider_documents(root: &Path) -> (serde_json::Value, serde_json::Value) {
        let public = serde_json::json!({
            "customApiProviders": [
                {"id": "one", "name": "One", "provider": "openai"},
                {"id": "two", "name": "Two", "provider": "anthropic"}
            ],
            "currentCustomApiProviderId": "one"
        });
        let private = serde_json::json!({
            "customApiEndpoint": {
                "providers": [
                    {"id": "one", "apiKey": "synthetic-key-one"},
                    {"id": "two", "apiKey": "synthetic-key-two"}
                ],
                "currentProviderId": "one"
            }
        });
        write_provider_json(&root.join(".claude.json"), &public, false).unwrap();
        write_provider_json(&root.join(".credentials.json"), &private, true).unwrap();
        (public, private)
    }

    #[test]
    fn provider_first_write_failure_aborts_prepared_journal_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        seed_two_provider_documents(root);
        let journal_path = root.join(".codeness-provider-transaction.json");

        let err =
            codeness_config::select_provider_with_writer(root, "two", |_path, _val, secure| {
                if !secure {
                    bail!("synthetic first-write failure");
                }
                panic!("second document write must not execute after first write failure");
            })
            .unwrap_err();
        assert!(err.to_string().contains("synthetic first-write failure"));
        assert!(
            !journal_path.exists(),
            "orphan Prepared journal must be removed after first-write failure"
        );

        // A subsequent provider selection succeeds without any recovery wedge.
        codeness_config::select_provider(root, "two").unwrap();
        assert!(!journal_path.exists());
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(stored["currentCustomApiProviderId"], "two");
    }

    #[test]
    fn update_global_config_recovers_pending_prepared_provider_journal_before_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (mut public_after, mut private_after) = seed_two_provider_documents(root);
        let public_path = root.join(".claude.json");
        let private_path = root.join(".credentials.json");
        let journal_path = root.join(".codeness-provider-transaction.json");

        let public_before = fs::read(&public_path).unwrap();
        let private_before = crate::auth::read_private_credential_file_zeroizing(
            &private_path,
            1024 * 1024,
            "provider credentials",
            "synthetic",
        )
        .unwrap();
        public_after["currentCustomApiProviderId"] = serde_json::json!("two");
        private_after["customApiEndpoint"]["currentProviderId"] = serde_json::json!("two");

        // Simulate a crash after writing Prepared journal + public_after, before private_after.
        codeness_config::write_prepared_provider_transaction_for_test(
            root,
            Some(&public_before),
            &public_after,
            Some(private_before.as_ref()),
            &private_after,
        )
        .unwrap();
        write_provider_json(&public_path, &public_after, false).unwrap();
        assert!(journal_path.exists());

        // A non-provider global config update must recover the Prepared journal first
        // so `.claude.json` is restored to `one` and never wedges provider recovery.
        let defaults = default_global_config();
        let backup_dir = root.join("backups");
        update_global_config(&public_path, &defaults, Some(&backup_dir), |cfg| {
            cfg["unrelatedField"] = serde_json::json!("preserved");
            Ok(())
        })
        .unwrap();

        assert!(!journal_path.exists());
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(&public_path).unwrap()).unwrap();
        assert_eq!(stored["currentCustomApiProviderId"], "one");
        assert_eq!(stored["unrelatedField"], "preserved");

        // Subsequent provider update succeeds cleanly.
        codeness_config::select_provider(root, "two").unwrap();
        let after: serde_json::Value =
            serde_json::from_slice(&fs::read(&public_path).unwrap()).unwrap();
        assert_eq!(after["currentCustomApiProviderId"], "two");
        assert_eq!(after["unrelatedField"], "preserved");
    }

    #[test]
    fn startup_global_config_recovers_pending_prepared_provider_journal_before_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let paths = isolated_paths(root);
        let (mut public_after, mut private_after) = seed_two_provider_documents(root);
        let public_path = root.join(".claude.json");
        let private_path = root.join(".credentials.json");
        let journal_path = root.join(".codeness-provider-transaction.json");

        let public_before = fs::read(&public_path).unwrap();
        let private_before = crate::auth::read_private_credential_file_zeroizing(
            &private_path,
            1024 * 1024,
            "provider credentials",
            "synthetic",
        )
        .unwrap();
        public_after["currentCustomApiProviderId"] = serde_json::json!("two");
        private_after["customApiEndpoint"]["currentProviderId"] = serde_json::json!("two");

        codeness_config::write_prepared_provider_transaction_for_test(
            root,
            Some(&public_before),
            &public_after,
            Some(private_before.as_ref()),
            &private_after,
        )
        .unwrap();
        write_provider_json(&public_path, &public_after, false).unwrap();
        assert!(journal_path.exists());

        assert!(initialize_startup_global_config_at(&paths, 123, "synthetic-time").unwrap());
        assert!(!journal_path.exists());
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(&public_path).unwrap()).unwrap();
        assert_eq!(stored["currentCustomApiProviderId"], "one");
        assert_eq!(stored["firstStartTime"], "synthetic-time");

        codeness_config::select_provider(root, "two").unwrap();
        let after: serde_json::Value =
            serde_json::from_slice(&fs::read(&public_path).unwrap()).unwrap();
        assert_eq!(after["currentCustomApiProviderId"], "two");
    }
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
    let canonical = git_root
        .canonicalize()
        .unwrap_or_else(|_| git_root.to_path_buf());
    let path = canonical.to_string_lossy().into_owned();
    update_global_config(&file, &defaults, Some(&backup_dir), |config| {
        promote_github_repo_path_in(config, repo, &path);
        Ok(())
    })
}

/// Root of Codeness's two provider stores: `$CLAUDE_CONFIG_DIR`, else `~/.codeness`.
///
/// `CODENESS_CONFIG_DIR` does not retarget this explicit read/CRUD root. Preserve
/// its separation from the writable state override; the unpinned defaults may
/// coincide, but this does not relax the resolver's credential isolation gate.
pub fn codeness_custom_provider_root() -> Option<PathBuf> {
    if let Some(root) = env::var_os("CLAUDE_CONFIG_DIR") {
        let root = PathBuf::from(root);
        if !root.as_os_str().is_empty() {
            return Some(normalize_path_nfc(&root));
        }
    }
    home_dir().map(|home| normalize_path_nfc(&home.join(".codeness")))
}

/// Persist the `/login` custom compatible API draft into both Codeness stores.
pub fn save_custom_compatible_provider(
    kind: Option<ProviderKind>,
    responses: Option<bool>,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Result<()> {
    let root = codeness_custom_provider_root()
        .context("cannot locate the Codeness provider store (set CLAUDE_CONFIG_DIR)")?;
    codeness_config::upsert_custom_api_provider(&root, kind, responses, base_url, api_key, model)?;
    Ok(())
}

#[cfg(test)]
pub fn write_provider_json(path: &Path, value: &serde_json::Value, secure: bool) -> Result<()> {
    codeness_config::write_json_atomic(path, value, secure)
}

/// Codeness provider CRUD used by `codeness provider`.
pub fn codeness_provider_add(name: &str, format: &str, base_url: &str, model: &str) -> Result<()> {
    let root = codeness_custom_provider_root()
        .context("cannot locate the Codeness provider store (set CLAUDE_CONFIG_DIR)")?;
    let entry = codeness_config::add_provider(&root, name, format, base_url, model)?;
    println!("Added provider {} ({})", entry.name, entry.id);
    Ok(())
}

pub fn codeness_provider_rename(target: &str, name: &str) -> Result<()> {
    let root = codeness_custom_provider_root()
        .context("cannot locate the Codeness provider store (set CLAUDE_CONFIG_DIR)")?;
    codeness_config::rename_provider(&root, target, name)?;
    println!("Renamed provider to {}", name.trim());
    Ok(())
}

pub fn codeness_provider_remove(target: &str) -> Result<()> {
    let root = codeness_custom_provider_root()
        .context("cannot locate the Codeness provider store (set CLAUDE_CONFIG_DIR)")?;
    codeness_config::remove_provider(&root, target)?;
    println!("Removed provider {target}");
    Ok(())
}

pub fn codeness_provider_set(
    target: &str,
    name: Option<&str>,
    format: Option<&str>,
    base_url: Option<Option<&str>>,
    model: Option<Option<&str>>,
) -> Result<()> {
    let root = codeness_custom_provider_root()
        .context("cannot locate the Codeness provider store (set CLAUDE_CONFIG_DIR)")?;
    codeness_config::set_provider(&root, target, name, format, base_url, model)?;
    println!("Updated provider {target}");
    Ok(())
}

/// Mirror `add-model` / `remove-model` into the Codeness stores when a provider
/// exists at the same index or id; native-only configs stay untouched.
/// Pre-flight for the Codeness mirror. Returns `true` when the native write may
/// proceed: either there is no Codeness store, or the target/model is valid. A
/// `false` means the requested provider/model is unknown to the Codeness store and
/// the native config must not be touched.
pub(crate) fn codeness_provider_validate_model(
    target: &str,
    model: &str,
    add: bool,
    create: bool,
) -> Result<bool> {
    let Some(root) = codeness_custom_provider_root() else {
        return Ok(true);
    };
    if !root.join(".claude.json").exists() && !root.join(".credentials.json").exists() {
        return Ok(true);
    }
    Ok(codeness_config::try_validate_saved_model(&root, target, model, add, create)?.is_some())
}

pub(crate) fn codeness_provider_update_model(
    target: &str,
    model: &str,
    add: bool,
    create: bool,
) -> Result<Option<(codeness_config::Provider, bool)>> {
    let Some(root) = codeness_custom_provider_root() else {
        return Ok(None);
    };
    if !root.join(".claude.json").exists() && !root.join(".credentials.json").exists() {
        return Ok(None);
    }
    codeness_config::try_update_saved_model(&root, target, model, add, create)
}

#[cfg(test)]
#[path = "../tests/corrupted_config_backup_regressions.rs"]
mod corrupted_config_backup_regressions;

#[cfg(test)]
mod readme_provider_example_tests {
    use super::{ApiFormat, SettingsFile, validate_provider_profiles};

    #[test]
    fn readme_openai_provider_example_deserializes_through_settings_schema() {
        let section = include_str!("../README.md")
            .split_once("### 将服务配置与凭据来源绑定")
            .expect("README provider configuration heading is present")
            .1;
        let example = section
            .split_once("```json")
            .expect("README provider JSON fence is present")
            .1
            .split_once("```")
            .expect("README provider JSON fence is closed")
            .0;
        let settings: SettingsFile = serde_json::from_str(example.trim())
            .expect("README provider example matches the settings schema");
        let document: serde_json::Value = serde_json::from_str(example.trim()).unwrap();

        assert_eq!(settings.current_provider_id.as_deref(), Some("my-openai"));
        let [profile] = settings.providers.as_slice() else {
            panic!("README example must contain one provider profile");
        };
        assert_eq!(profile.id, "my-openai");
        assert_eq!(profile.provider.as_deref(), Some("openai"));
        assert_eq!(profile.api_format, ApiFormat::Openai);
        assert_eq!(profile.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
        assert!(document["providers"][0].get("api_key").is_none());
        assert!(validate_provider_profiles(&settings).is_ok());
    }
}

#[cfg(all(test, windows))]
mod windows_environment_merge_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn flag_gateway_credentials_replace_lower_priority_case_aliases() {
        let mut settings = json!({
            "env": {
                "codeness_api_key": "synthetic-native-key",
                "anthropic_model": "old-model",
                "anthropic_custom_headers": "Authorization: synthetic-old-bearer",
                "KEEP": "unchanged"
            },
            "providers": [{"id": "native"}],
            "other": {"a": true}
        });
        merge_settings(
            &mut settings,
            &json!({
                "env": {
                    "CODENESS_API_KEY": "synthetic-gateway-key",
                    "ANTHROPIC_MODEL": "fixture/model-one",
                    "ANTHROPIC_CUSTOM_HEADERS": ""
                },
                "other": {"b": true}
            }),
        );
        let env = settings["env"].as_object().unwrap();
        assert!(!env.contains_key("codeness_api_key"));
        assert!(!env.contains_key("anthropic_model"));
        assert!(!env.contains_key("anthropic_custom_headers"));
        assert_eq!(env["CODENESS_API_KEY"], "synthetic-gateway-key");
        assert_eq!(env["ANTHROPIC_MODEL"], "fixture/model-one");
        assert_eq!(env["ANTHROPIC_CUSTOM_HEADERS"], "");
        assert_eq!(env["KEEP"], "unchanged");
        assert_eq!(settings["providers"], json!([{"id": "native"}]));
        assert_eq!(settings["other"], json!({"a": true, "b": true}));
    }

    #[test]
    fn higher_priority_policy_keeps_precedence_in_both_case_directions() {
        let mut settings = json!({"env": {"CODENESS_MODEL": "flag-model"}});
        merge_settings(
            &mut settings,
            &json!({"env": {"codeness_model": "policy-model"}}),
        );
        assert_eq!(settings["env"], json!({"codeness_model": "policy-model"}));
        merge_settings(
            &mut settings,
            &json!({"env": {"CODENESS_MODEL": "later-model"}}),
        );
        assert_eq!(settings["env"], json!({"CODENESS_MODEL": "later-model"}));
    }

    #[test]
    fn full_environment_plan_keeps_only_one_case_of_flag_gateway_key() {
        let user = json!({"env": {"codeness_api_key": "synthetic-native-key", "KEEP": "yes"}});
        let flag = json!({"env": {"CODENESS_API_KEY": "synthetic-gateway-key"}});
        let mut merged = user.clone();
        merge_settings(&mut merged, &flag);
        let sources = ConfigEnvironmentSources {
            user,
            flag,
            merged,
            ..Default::default()
        };
        let assignments = plan_full_config_environment(&sources, &SettingsEnvFilters::default());
        let keys: Vec<_> = assignments
            .iter()
            .filter(|(key, value)| key.eq_ignore_ascii_case("CODENESS_API_KEY") && value.is_some())
            .collect();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].1.as_deref(), Some("synthetic-gateway-key"));
    }

    #[test]
    fn case_aliases_cannot_bypass_host_or_ssh_environment_filters() {
        let settings = json!({"env": {
            "anthropic_base_url": "http://127.0.0.1:3425",
            "anthropic_auth_token": "synthetic-key",
            "codeness_api_key": "synthetic-key",
            "Safe_Custom_Variable": "retained"
        }});
        let host = SettingsEnvFilters {
            host_managed_provider: true,
            ..Default::default()
        };
        let ssh = SettingsEnvFilters {
            ssh_tunnel_auth: true,
            ..Default::default()
        };
        for filters in [host, ssh] {
            let values = filters.apply(&settings);
            assert!(!values.contains_key("ANTHROPIC_BASE_URL"));
            assert!(!values.contains_key("ANTHROPIC_AUTH_TOKEN"));
            assert!(!values.contains_key("CODENESS_API_KEY"));
            assert_eq!(
                values.get("SAFE_CUSTOM_VARIABLE").map(String::as_str),
                Some("retained")
            );
        }
    }

    #[test]
    fn case_aliases_cannot_override_desktop_spawn_environment() {
        let filters = SettingsEnvFilters::default()
            .with_ccd_spawn_env_keys(Some(["CoDeNeSs_ApI_KeY".to_owned()].into_iter().collect()));
        let values = filters.apply(&json!({"env": {"codeness_api_key": "synthetic-key"}}));
        assert!(values.is_empty());
    }
}
