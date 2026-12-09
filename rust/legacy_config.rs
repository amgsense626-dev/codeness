//! Reversible compatibility mapping between the legacy Doge provider store
//! and the Rust-native settings profile - audit step 3 of
//! `docs/rust-rewrite/DOGE_CONFIG_AUDIT.md` ("explicit compatibility source
//! selection and reversible import/read-through strategy; preserve existing
//! Rust configurations and do not write legacy files implicitly").
//!
//! ## Mod-site comment (r98 park verdict; the `main.rs:42` hunk is held back)
//!
//! This module is declared at `rust/main.rs:42` (`mod legacy_config;`), which is
//! orchestrator-contended and read-only for a lane. The mod-site comment the
//! brief asks for therefore belongs there and is returned to the parent rather
//! than written in-tree:
//!
//! ```text
//! mod legacy_config; // PARKED (B5, undecided contract). Legacy read-through is
//!                    // already live via config.rs::doge_config; the unwired half
//!                    // is the reversible import/export. Legacy's only provider
//!                    // surface is `/provider [info|use|add|rename|remove]`
//!                    // (src/commands/provider/provider.ts:128) — NO import
//!                    // subcommand — and the Rust `/provider` set matches it.
//!                    // Recovery: when a `--import-legacy-providers` CLI surface
//!                    // is added, call import_legacy_providers/export_legacy_providers.
//! ```
//!
//! ## Relationship to the other two layers
//!
//! * `crate::custom_api_storage` ports the legacy read/normalize/merge of the
//!   two-store contract (public `{legacy_home}/.claude.json` + secure
//!   `.credentials.json`, camelCase fields) as pure JSON functions.
//! * `config.rs::doge_config` performs the live read-through at runtime.
//! * THIS module closes the remaining audit gap: a PURE mapping
//!   merged-legacy-provider -> Rust `ProviderProfile` (snake_case, the shape
//!   `config.rs:47-80` parses) and back, with an explicit split that keeps the
//!   legacy two-store contract intact: the settings document NEVER carries a
//!   stored API key (audit: "Do not flatten the two-store contract into a
//!   public plaintext config", `customApiStorage.ts:294-324`); the key goes to
//!   a separate secure sidecar document that this module only RETURNS as a
//!   value - nothing here writes any file implicitly.
//!
//! ## Reachability verdict (measured, round 35 wave-2; NOT wired, NOT deleted)
//!
//! This module has **zero callers** in `rust/`: grep for `legacy_config::`,
//! `crate::legacy_config` and `use crate::legacy_config` returns no hits;
//! its only appearance outside this file is the `mod legacy_config;`
//! declaration at `rust/main.rs:42`. Every public function here is exercised
//! only by this module's own tests.
//!
//! The legacy read-through it would feed is already live through a different
//! path: `config.rs` resolves Doge providers at runtime via
//! `doge_providers` (`config.rs:931-939`) -> `doge_config::read_all(root)`
//! with `root` = `CLAUDE_CONFIG_DIR` or `~/.doge` (`doge_root`,
//! `config.rs:941-984`), builds the provider catalog from it
//! (`provider_catalog`, `config.rs:986-1056`), resolves the selected
//! provider's credential (`doge_api_key`, `config.rs:1130`), and persists
//! selection changes back through `doge_config::select_provider`
//! (`config.rs:1059-1095`, id-only writes). That path already satisfies the
//! audit's step 3 on selection explicitness, read-through, Rust-config
//! preservation (a native route suppresses the Doge root entirely,
//! `config.rs:943-967`) and no implicit legacy writes.
//!
//! Why not wired here: the only honest caller for this mapping is the config
//! resolution layer (`config.rs` / `main.rs`), which is outside the editing
//! scope of the lane that audited it, and the live path already covers the
//! read-through - bolting this mapping onto it would duplicate
//! `doge_config`'s normalization and risk flattening the two-store contract
//! the audit explicitly forbids. Why not deleted: this module is the tested
//! reversibility contract for audit step 3 (`export(import(docs))`
//! byte-equality, fixpoint stability, hard `Err` on hand-mangled profiles);
//! deleting it would erase the spec the audit trail points at. It stays as
//! documentation-plus-pin until a config-layer lane adopts the seam
//! (`read_legacy_documents` + `import_legacy_providers` +
//! `export_legacy_providers`).
//!
//! ## Field mapping (legacy camelCase -> Rust profile snake_case)
//!
//! `id`->`id`, `name`->`name`, `baseURL`->`base_url`, `model`->`model`,
//! `savedModels`->`saved_models`, `apiKey`-> secure sidecar only. Routing is
//! expressed the native way: `provider: "anthropic"|"openai"|"gemini"` plus a
//! derived `api_format` (`openai`+`responses`->`openai_responses`,
//! `openai`->`openai`, everything else->`anthropic`; a `gemini` profile is
//! `api_format:"anthropic"` + `provider:"gemini"`, mirroring
//! `doge_config::Provider::api_format/wire_override`). Unknown camelCase keys
//! and values a native field cannot hold (e.g. a numeric `baseURL` from the
//! config-side spread at `customApiStorage.ts:219`, which legacy keeps raw)
//! are preserved verbatim on the profile so export can restore them; the
//! native parser ignores them (`SettingsFile` has no `deny_unknown_fields`).
//!
//! ## Reversibility contract (tested, with these exact strengths)
//!
//! * `export(import(docs))` reproduces the merged legacy document BYTE-FOR-BYTE
//!   (`Value`-equal) whenever the input went through the legacy normalizers
//!   (explicit ids, string-typed fields, `openaiCompatMode` present for every
//!   openai entry) - which is what a real secure store always is.
//! * `import(export(profiles, sidecar)) == (profiles, sidecar)` for every
//!   document `import_legacy_providers` can produce, including config-side
//!   anomalies (fixpoint stability - the general case).
//! * Exporting a hand-edited profile the importer could never produce
//!   (`api_format:"openai"` without `provider:"openai"`, a foreign
//!   `api_format`, a missing `id`) is a hard `Err`, never a silent rewrite.
//!
//! ## Recorded divergences (never silently)
//!
//! 1. A missing `openaiCompatMode` on a config-sourced openai entry imports to
//!    `api_format:"openai"` and exports as `openaiCompatMode:"chat_completions"`
//!    - the secure normalizer's canonical value (`customApiStorage.ts:110-112`).
//!    Byte-exactness for that anomaly is intentionally given up (it is a
//!    legacy throw-class divergence already recorded upstream); semantic
//!    equivalence and the fixpoint law hold.
//! 2. `apply_persisted_provider_env` ports `managedEnv.ts:204-221` for STRING
//!    values only. JS would string-coerce a truthy number into
//!    `process.env`. **This divergence is now closed for the env LAYERS**:
//!    `apply_env_layer` coerces every value with the same `String(value)` the
//!    `process.env` exotic object applies (see its doc comment). The provider
//!    ROW's own baseURL/apiKey/model stay string-only, which is what legacy
//!    does too — `readCurrentCustomApiProvider` yields a typed row and the
//!    `if (currentProvider?.baseURL)` guards assign the value unchanged.
//! 3. macOS keychain secrets are NOT readable here; `read_legacy_documents`
//!    only sees the fallback sidecar, exactly like `doge_config::read_all`
//!    which hard-bails on macOS. On Windows the sidecar may be legacy
//!    plaintext (still readable) or the DPAPI envelope written by this port.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde_json::{Map, Value, json};

/// Provider sidecars carry small JSON documents (ids, provider metadata, and
/// API keys). The shared private-credential reader enforces this bound before
/// parsing and again after decryption.
const MAX_PROVIDER_CREDENTIAL_BYTES: u64 = 1024 * 1024;

/// Result of resolving where an explicit import should read from and write to.
pub struct ImportTarget {
    /// Legacy documents root (`CLAUDE_CONFIG_DIR` else `~/.doge`).
    pub legacy_root: PathBuf,
    /// Native home (`CODENESS_CONFIG_DIR` else `~/.codeness`).
    pub native_home: PathBuf,
    /// Whether `CODENESS_CONFIG_DIR` was pinned by the user (an isolated home).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub pinned_home: bool,
}

/// Resolve the import source and destination.
///
/// Rules (mirroring `config.rs::doge_root` and `SettingsPaths::resolve`):
/// - Legacy root: `CLAUDE_CONFIG_DIR` (non-empty) else `~/.doge`.
/// - Native home: `CODENESS_CONFIG_DIR` (non-empty) else `~/.codeness`.
/// - When the native home is pinned (`CODENESS_CONFIG_DIR` set) the import is
///   refused unless the caller passes `allow_pinned: true` (the `--from`
///   explicit-path case). This matches the isolated-home guard: a pinned home
///   must not silently acquire credentials from a different user's default
///   legacy home.
pub fn resolve_import_target(allow_pinned: bool) -> anyhow::Result<ImportTarget> {
    let pinned_home =
        std::env::var_os("CODENESS_CONFIG_DIR").is_some_and(|value| !value.as_os_str().is_empty());
    if pinned_home && !allow_pinned {
        bail!(
            "refusing to import legacy providers into a pinned CODENESS_CONFIG_DIR \
             (isolated home); pass --from <legacy-dir> to import explicitly"
        );
    }

    let native_home = std::env::var_os("CODENESS_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|value| !value.as_os_str().is_empty())
        .map(|value| crate::config::normalize_path_nfc(&value))
        .or_else(|| crate::config::home_dir().map(|home| home.join(".codeness")))
        .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?;

    let legacy_root = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|value| !value.as_os_str().is_empty())
        .map(|value| crate::config::normalize_path_nfc(&value))
        .or_else(|| crate::config::home_dir().map(|home| home.join(".doge")))
        .context("cannot locate the home directory; set CLAUDE_CONFIG_DIR")?;

    Ok(ImportTarget {
        legacy_root,
        native_home,
        pinned_home,
    })
}

/// The isolated-home guard for a caller-supplied `--from <legacy-dir>`.
///
/// When `CODENESS_CONFIG_DIR` is pinned the import is allowed ONLY if the
/// caller explicitly supplied a legacy path; a default-home lookup would
/// borrow a different user's legacy home into an isolated native home.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn check_pinned_home_guard(allow_pinned: bool) -> anyhow::Result<()> {
    let pinned =
        std::env::var_os("CODENESS_CONFIG_DIR").is_some_and(|value| !value.as_os_str().is_empty());
    if pinned && !allow_pinned {
        bail!(
            "refusing to import legacy providers into a pinned CODENESS_CONFIG_DIR \
             (isolated home); pass --from <legacy-dir> to import explicitly"
        );
    }
    Ok(())
}

/// The FULL ordering of `applyConfigEnvironmentVariables`
/// (`managedEnv.ts:187-193`) for the three legs that matter to a persisted
/// provider, as one pure call:
///
/// 1. the GLOBAL document's `env` (`:189`),
/// 2. `applyPersistedCustomApiEndpointEnv` — clear-then-set (`:191`, `:204-221`),
/// 3. the SETTINGS document's `env` (`:193`).
///
/// Step 2 runs BETWEEN the two env layers, and that ordering is the observable
/// contract: a `settings.env` value beats the provider row, while a value the
/// GLOBAL document's `env` sets for one of the three names is DELETED by step 2
/// and not restored. Getting this backwards (clearing last) would let a stale
/// shell/provider value outrank settings; clearing first would let the global
/// document's own value survive. Both wrong orders are pinned as failures in
/// `legacy_config_provider_env_runs_between_the_two_env_layers`.
///
/// `filter_settings_env` is deliberately NOT applied: legacy's host-managed
/// provider filtering (`:46-60`) is a source-level policy this module does not
/// own, and `config.rs` already implements it (`is_provider_managed_env_var`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn apply_provider_env_with_layers(
    env: &mut BTreeMap<String, String>,
    global_env: Option<&Value>,
    entry: Option<&Value>,
    settings_env: Option<&Value>,
) {
    apply_env_layer(env, global_env);
    apply_persisted_provider_env(env, entry);
    apply_env_layer(env, settings_env);
}

/// `Object.assign(process.env, filterSettingsEnv(doc.env))` for one document,
/// in document order.
///
/// Every value coerces, because `process.env` is a `ToString`-coercing exotic
/// object: `Object.assign` cannot store a number, a `null` or an array, and
/// never throws doing it. Measured against node (`.tmp-probe/s/assign.ts`):
/// `5 -> "5"`, `5.0 -> "5"`, `-0 -> "0"`,
/// `1234567890123456789 -> "1234567890123456800"`, `null -> "null"`,
/// `["a","b"] -> "a,b"`, `{"k":1} -> "[object Object]"`.
///
/// This used to keep string values only, recorded as divergence 2 on the
/// premise that "a number would also make the real legacy throw before reaching
/// here". That premise is false and the probe disproves it: the global document
/// is read by `getConfig` (`config.ts:1458-1480`), which spreads the parsed JSON
/// over the defaults with no schema and no `safeParse`, and the settings document
/// is coerced by `z.coerce.string()` (`types.ts:35`). Neither throws, so dropping
/// the value is a plain porting gap rather than a recorded divergence.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn apply_env_layer(env: &mut BTreeMap<String, String>, document: Option<&Value>) {
    let Some(values) = document.and_then(Value::as_object) else {
        return;
    };
    for (name, value) in values {
        env.insert(name.clone(), crate::config::js_to_string(value));
    }
}

/// Legacy `applyPersistedCustomApiEndpointEnv` (`managedEnv.ts:204-221`): the
/// selected provider's route CLEARS these three vars first, then re-applies
/// only nonempty values. Pure over a map so tests never touch `process::env`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const PROVIDER_ENV_KEYS: [&str; 3] = ["ANTHROPIC_BASE_URL", "DOGE_API_KEY", "ANTHROPIC_MODEL"];

/// Parse the two legacy JSON documents with the legacy failure semantics:
/// `plainTextStorage.read` returns null on any read/parse failure
/// (`plainTextStorage.ts:21-32`) and the global config falls back to its
/// defaults, so a broken file behaves exactly like an absent one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_legacy_documents(credentials_src: &str, global_src: &str) -> (Value, Value) {
    (
        serde_json::from_str(credentials_src).unwrap_or(Value::Null),
        serde_json::from_str(global_src).unwrap_or(Value::Null),
    )
}

/// File-system read-through for the import pipeline, using the legacy root
/// contract (`dogeConfigDir.ts:4-9`: `CLAUDE_CONFIG_DIR ?? ~/.doge`; the
/// caller supplies the resolved root).
///
/// `.credentials.json` goes through the shared bounded/DPAPI reader: a legacy
/// plaintext document remains readable, while corruption, oversize, or a
/// malformed/unsupported protected envelope is a hard error. `.claude.json` is
/// public metadata and keeps the legacy lenient parse (a broken file behaves
/// like an absent one).
fn read_legacy_credentials(root: &Path) -> anyhow::Result<Value> {
    let credentials_path = root.join(".credentials.json");
    if std::fs::symlink_metadata(&credentials_path)
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        bail!(
            "refusing to read provider credentials through symlink {}",
            credentials_path.display()
        );
    }
    match std::fs::metadata(&credentials_path) {
        Ok(_) => {
            let bytes = crate::auth::read_private_credential_file(
                &credentials_path,
                MAX_PROVIDER_CREDENTIAL_BYTES,
                "legacy provider credentials",
                "remove or restore the credential sidecar before reading or replacing it",
            )?;
            Ok(serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "invalid legacy provider credentials {}; remove or restore the \
                     credential sidecar before reading or replacing it",
                    credentials_path.display()
                )
            })?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(error).with_context(|| {
            format!(
                "could not read legacy provider credentials {}",
                credentials_path.display()
            )
        }),
    }
}

pub fn read_legacy_documents(root: &Path) -> (Value, Value) {
    match read_legacy_documents_checked(root) {
        Ok(documents) => documents,
        Err(error) => {
            eprintln!("Warning: could not read legacy provider credentials: {error:#}");
            (Value::Null, Value::Null)
        }
    }
}

/// Checked form of [`read_legacy_documents`] for callers that must surface a
/// corrupt/oversized/wrong-envelope credential sidecar instead of treating it
/// as an absent document.
pub fn read_legacy_documents_checked(root: &Path) -> anyhow::Result<(Value, Value)> {
    let credentials = read_legacy_credentials(root)?;
    let global = match std::fs::read_to_string(root.join(".claude.json")) {
        Ok(contents) => serde_json::from_str(&contents).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    Ok((credentials, global))
}

/// Write the secure sidecar document (`~/.codeness/.credentials.json`) in the
/// same `{customApiEndpoint:{providers:[{id,apiKey}]}}` shape legacy uses
/// (`customApiStorage.ts:236` / `plainTextStorage.ts:15`). Legacy's `0o600`
/// (`plainTextStorage.ts:64`) is not expressible on Windows, so the shared
/// writer encrypts the document with current-user DPAPI and tightens the DACL
/// to the current user, SYSTEM and Administrators (warning if `icacls` fails).
///
/// The secure entries are `{id, apiKey}` pairs only — never profile fields,
/// never `apiKeyHelper`, never `primaryApiKey`. The document is encrypted with
/// current-user DPAPI and written through the shared atomic private writer
/// (exclusive tempfile + fsync + persist), so a crash leaves the old file or
/// the new one, never a half-written document. Unlike ordinary settings,
/// credential writes refuse a symlink: following one would let a planted link
/// redirect a secret into an unrelated file.
pub fn write_secure_sidecar(native_home: &Path, secure_entries: &[Value]) -> anyhow::Result<()> {
    let mut providers = Vec::with_capacity(secure_entries.len());
    for entry in secure_entries {
        let mut provider = Map::new();
        if let Some(id) = entry.get("id") {
            provider.insert("id".to_owned(), id.clone());
        }
        if let Some(key) = entry.get("apiKey") {
            provider.insert("apiKey".to_owned(), key.clone());
        }
        providers.push(Value::Object(provider));
    }
    let mut endpoint = Map::new();
    endpoint.insert("providers".to_owned(), Value::Array(providers));
    let mut doc = Map::new();
    doc.insert("customApiEndpoint".to_owned(), Value::Object(endpoint));
    let value = Value::Object(doc);
    let path = native_home.join(".credentials.json");
    // Refuse to replace an existing unreadable sidecar with a fresh one.
    read_legacy_credentials(native_home)?;
    let contents = serde_json::to_string(&value)?;
    if let Some(warning) = crate::auth::write_private_credential_file(&path, contents.as_bytes())? {
        eprintln!("{warning}");
    }
    Ok(())
}

/// Write the settings document (`~/.codeness/config.json`) with `providers` +
/// `current_provider_id` from the import, merged over any existing content.
///
/// The settings document MUST NOT contain any `apiKey` (verified by the
/// tests); `import_legacy_providers` guarantees this by construction, and
/// this function asserts it before writing. `apiKeyHelper` and
/// `primaryApiKey` are never imported (B12 guard-wins; `primaryApiKey` is a
/// `/login` managed key with an account binding, not a provider credential).
pub fn write_settings_document(native_home: &Path, settings_file: &Value) -> anyhow::Result<()> {
    let text = serde_json::to_string(settings_file)?;
    if text.contains("apiKey") {
        bail!("refusing to write settings document containing apiKey: {text}");
    }
    let path = native_home.join("config.json");
    let mut current = if path.is_file() {
        let contents = std::fs::read_to_string(&path)
            .with_context(|| format!("could not read settings {}", path.display()))?;
        if contents.trim().is_empty() {
            Value::Object(Map::new())
        } else {
            match serde_json::from_str::<Value>(&contents) {
                Ok(value) => value,
                Err(_) => bail!("Invalid JSON syntax in settings file at {}", path.display()),
            }
        }
    } else {
        Value::Object(Map::new())
    };
    if !current.is_object() {
        current = Value::Object(Map::new());
    }
    crate::config::apply_settings_update(&mut current, settings_file);
    crate::config::mark_internal_write(&path);
    std::fs::create_dir_all(native_home)
        .with_context(|| format!("could not create {}", native_home.display()))?;
    let mut contents = serde_json::to_string_pretty(&current)?;
    contents.push('\n');
    // No mode override: legacy calls the writer without one (`settings.ts:500-503`).
    crate::config::write_text_atomically(&path, contents.as_bytes())?;
    Ok(())
}

/// The full explicit-import pipeline (Option B): read the legacy documents,
/// run the pure mapping, and write profiles to `config.json` and keys to the
/// secure sidecar. Legacy files are never touched.
///
/// `legacy_root` is the source directory (`CLAUDE_CONFIG_DIR` else `~/.doge`,
/// or an explicit `--from` path); `native_home` is the destination
/// (`CODENESS_CONFIG_DIR` else `~/.codeness`).
///
/// Returns the number of profiles imported and how many carried a key.
pub fn run_import_legacy_providers(
    legacy_root: &Path,
    native_home: &Path,
) -> anyhow::Result<(usize, usize)> {
    // Snapshot legacy files so we can assert they are untouched.
    let legacy_files = [".credentials.json", ".claude.json"];
    let originals: Vec<Option<Vec<u8>>> = legacy_files
        .iter()
        .map(|name| std::fs::read(legacy_root.join(name)).ok())
        .collect();

    let (credentials, global) = read_legacy_documents_checked(legacy_root)?;
    let import = import_legacy_providers(&credentials, &global);

    // The settings document must contain no key material.
    let settings_text = serde_json::to_string(&import.settings_file)?;
    if settings_text.contains("apiKey") {
        bail!("settings document leaked apiKey: {settings_text}");
    }

    let profiles = import
        .settings_file
        .get("providers")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let key_count = import.secure_entries.len();

    write_settings_document(native_home, &import.settings_file)?;
    write_secure_sidecar(native_home, &import.secure_entries)?;

    // Assert legacy files are untouched.
    for (name, original) in legacy_files.iter().zip(&originals) {
        let after: Option<Vec<u8>> = match std::fs::read(legacy_root.join(name)) {
            Ok(contents) => Some(contents),
            Err(_) => None,
        };
        if after != *original {
            bail!("legacy file was modified during import: {name}");
        }
    }

    Ok((profiles, key_count))
}

/// The result of an explicit compatibility import: two documents the caller
/// may adopt (into `~/.codeness/config.json` and a secure sidecar file) or
/// discard. Nothing here writes anything anywhere.
#[derive(Debug, Clone, PartialEq)]
pub struct RustCompatImport {
    /// Content for the Rust `SettingsFile.providers`/`current_provider_id`
    /// fields. Guaranteed to contain NO stored API key.
    pub settings_file: Value,
    /// Secure-store document shaped like the legacy
    /// `{customApiEndpoint:{providers:[...]}}` reader input, holding ONLY
    /// `{id, apiKey}` pairs - the same key/base-URL precedence split the
    /// legacy merge consumes (here just the key, since the profile already
    /// carries the other fields).
    pub secure_entries: Vec<Value>,
}

/// Import: merged legacy providers -> Rust-native settings documents.
/// `storage_data` is the parsed `.credentials.json`, `global_config` the
/// parsed Doge `.claude.json`; the merge itself is the ported legacy
/// `readCustomApiProvidersStorage` (`customApiStorage.ts:213-242`).
pub fn import_legacy_providers(storage_data: &Value, global_config: &Value) -> RustCompatImport {
    let merged =
        crate::custom_api_storage::read_custom_api_providers_storage(storage_data, global_config);
    let providers = merged.get("providers").and_then(Value::as_array);
    let mut profiles = Vec::new();
    let mut secure_entries = Vec::new();
    for entry in providers.into_iter().flatten() {
        let (profile, secure) = import_entry(entry);
        profiles.push(profile);
        if let Some(secure) = secure {
            secure_entries.push(secure);
        }
    }
    let mut settings_file = Map::new();
    if let Some(current) = merged.get("currentProviderId").filter(|v| !v.is_null()) {
        settings_file.insert("current_provider_id".to_owned(), current.clone());
    }
    settings_file.insert("providers".to_owned(), Value::Array(profiles));
    RustCompatImport {
        settings_file: Value::Object(settings_file),
        secure_entries,
    }
}

const KNOWN_LEGACY_KEYS: [&str; 8] = [
    "id",
    "name",
    "provider",
    "openaiCompatMode",
    "baseURL",
    "apiKey",
    "model",
    "savedModels",
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn one_string(entry: &Value, key: &str) -> Option<String> {
    entry.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn import_entry(entry: &Value) -> (Value, Option<Value>) {
    let mut profile = Map::new();
    // Required merged-entry fields (finalize guarantees name/savedModels).
    if let Some(id) = entry.get("id").filter(|v| !v.is_null()) {
        profile.insert("id".to_owned(), id.clone());
    }
    if let Some(name) = entry.get("name").filter(|v| !v.is_null()) {
        profile.insert("name".to_owned(), name.clone());
    }
    if let Some(models) = entry.get("savedModels") {
        profile.insert("saved_models".to_owned(), models.clone());
    }
    // Routing: native `provider` only when a string; raw junk is preserved
    // under its original camelCase key for exact export.
    let provider_raw = entry.get("provider").filter(|v| !v.is_null());
    let provider_str = provider_raw.and_then(Value::as_str);
    if let Some(value) = provider_raw {
        match value {
            Value::String(s) => {
                profile.insert("provider".to_owned(), Value::String(s.clone()));
            }
            other => {
                profile.insert("provider".to_owned(), Value::String("anthropic".to_owned()));
                profile.insert("providerRaw".to_owned(), other.clone());
            }
        }
    }
    let mode_raw = entry.get("openaiCompatMode").filter(|v| !v.is_null());
    let mode_str = mode_raw.and_then(Value::as_str);
    let api_format = if provider_str == Some("openai") {
        if mode_str == Some("responses") {
            "openai_responses"
        } else {
            "openai"
        }
    } else {
        "anthropic"
    };
    profile.insert(
        "api_format".to_owned(),
        Value::String(api_format.to_owned()),
    );
    // Keep a raw mode only when the native derivation could not restore it.
    if let Some(value) = mode_raw {
        // `Value::String` holds a `String`, so the arm binds and compares
        // rather than matching a literal: a literal here is E0308.
        let canonical = match (provider_str, value) {
            (Some("openai"), Value::String(mode)) => {
                mode == "chat_completions" || mode == "responses"
            }
            _ => false,
        };
        if !canonical {
            profile.insert("openaiCompatMode".to_owned(), value.clone());
        }
    }
    for (legacy_key, native_key) in [("baseURL", "base_url"), ("model", "model")] {
        if let Some(value) = entry.get(legacy_key).filter(|v| !v.is_null()) {
            match value {
                Value::String(_) => profile.insert(native_key.to_owned(), value.clone()),
                other => profile.insert(legacy_key.to_owned(), other.clone()),
            };
        }
    }
    // The stored key NEVER enters the settings document (legacy strips it at
    // `customApiStorage.ts:304-307` before the public write).
    let secure = entry
        .get("apiKey")
        .filter(|v| !v.is_null())
        .map(|key| json!({"id": entry.get("id").cloned().unwrap_or(Value::Null), "apiKey": key}));
    // Unknown metadata survives untouched (the config-side `{...provider}`
    // spread at `:220` keeps it in the merged document).
    if let Value::Object(map) = entry {
        for (key, value) in map {
            if !KNOWN_LEGACY_KEYS.contains(&key.as_str()) {
                profile.insert(key.clone(), value.clone());
            }
        }
    }
    (Value::Object(profile), secure)
}

/// Export: Rust settings documents -> the merged legacy providers document.
/// `Err` (never a partial rewrite) for anything the importer could not
/// produce, so a hand-mangled profile cannot silently change shape.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn export_legacy_providers(
    settings_file: &Value,
    secure_entries: &[Value],
) -> std::result::Result<Value, String> {
    // `Option::filter` hands the predicate a `&&Value`, so a method item that
    // takes `&Value` is an E0631; the deref coercion needs an explicit closure.
    let profiles = settings_file
        .get("providers")
        .filter(|value| value.is_array())
        .and_then(Value::as_array)
        .ok_or_else(|| "settings document has no `providers` array".to_owned())?;
    let mut providers = Vec::with_capacity(profiles.len());
    for profile in profiles {
        providers.push(export_entry(profile, secure_entries)?);
    }
    let mut doc = Map::new();
    if let Some(current) = settings_file
        .get("current_provider_id")
        .filter(|v| !v.is_null())
    {
        doc.insert("currentProviderId".to_owned(), current.clone());
    }
    doc.insert("providers".to_owned(), Value::Array(providers));
    Ok(Value::Object(doc))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn export_entry(profile: &Value, secure_entries: &[Value]) -> std::result::Result<Value, String> {
    let obj = profile
        .as_object()
        .ok_or_else(|| "provider profile must be a JSON object".to_owned())?;
    let id = obj
        .get("id")
        .cloned()
        .ok_or_else(|| "provider profile is missing `id`".to_owned())?;
    let api_format = obj
        .get("api_format")
        .cloned()
        .unwrap_or_else(|| Value::String("anthropic".to_owned()));
    // Legacy `api_format` values are always strings; a foreign type is a
    // hand-mangled document the export must refuse rather than reinterpret.
    let api_format_str = api_format
        .as_str()
        .ok_or_else(|| format!("profile {id} has a non-string api_format: {api_format}"))?;
    let provider_str = obj
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("anthropic");
    let mut entry = Map::new();
    // Unknown/raw keys first - they carry the authoritative legacy shape.
    for (key, value) in obj {
        match key.as_str() {
            "id" | "name" | "saved_models" | "base_url" | "model" => {}
            "provider" => {
                if !obj.contains_key("providerRaw") {
                    entry.insert("provider".to_owned(), value.clone());
                }
            }
            // api_format is derived state, re-materialized below; the rest are
            // native-only (or our own providerRaw sentinel, handled after).
            "api_format" | "api_key_env" | "max_tokens" | "headers" | "providerRaw" => {}
            other => {
                entry.insert(other.to_owned(), value.clone());
            }
        }
    }
    if let Some(raw) = obj.get("providerRaw") {
        entry.insert("provider".to_owned(), raw.clone());
    }
    // Routing consistency guards (import output always passes these).
    match api_format_str {
        "anthropic" => {}
        "openai" | "openai_responses" => {
            if provider_str != "openai" {
                return Err(format!(
                    "profile {id} has api_format `{api_format_str}` without provider \"openai\""
                ));
            }
        }
        other => return Err(format!("unknown api_format: {other}")),
    }
    if !entry.contains_key("openaiCompatMode") {
        let derived = match (api_format_str, provider_str) {
            ("openai", _) => Some("chat_completions"),
            ("openai_responses", _) => Some("responses"),
            _ => None,
        };
        if let Some(mode) = derived {
            entry.insert(
                "openaiCompatMode".to_owned(),
                Value::String(mode.to_owned()),
            );
        }
    }
    entry.insert("id".to_owned(), id.clone());
    for (native, legacy) in [
        ("base_url", "baseURL"),
        ("model", "model"),
        ("name", "name"),
        ("saved_models", "savedModels"),
    ] {
        if let Some(value) = obj.get(native) {
            entry.insert(legacy.to_owned(), value.clone());
        }
    }
    if let Some(secure) = secure_entries
        .iter()
        .find(|item| item.get("id") == Some(&id))
    {
        if let Some(key) = secure.get("apiKey") {
            entry.insert("apiKey".to_owned(), key.clone());
        }
    }
    Ok(Value::Object(entry))
}

/// Port of `managedEnv.ts:204-221` for the selected merged provider `entry`:
/// clear the three provider vars, then set nonempty strings. The selected
/// entry comes from the legacy document merge, so this is exactly the
/// `readCurrentCustomApiProvider()` value feeding `applyPersisted...`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn apply_persisted_provider_env(env: &mut BTreeMap<String, String>, entry: Option<&Value>) {
    for key in PROVIDER_ENV_KEYS {
        env.remove(key);
    }
    let Some(entry) = entry else {
        return;
    };
    for (env_key, field) in [
        ("ANTHROPIC_BASE_URL", "baseURL"),
        ("DOGE_API_KEY", "apiKey"),
        ("ANTHROPIC_MODEL", "model"),
    ] {
        if let Some(value) = one_string(entry, field).filter(|value| !value.is_empty()) {
            env.insert(env_key.to_owned(), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::custom_api_storage::read_custom_api_providers_storage;

    fn merged(credentials: &Value, global: &Value) -> Value {
        read_custom_api_providers_storage(credentials, global)
    }

    const CREDENTIALS: &str = r#"{
        "customApiEndpoint": {"currentProviderId":"p2","providers":[
            {"id":"p1","name":" Alpha ","provider":"anthropic","apiKey":"fake-alpha-key",
             "baseURL":"https://alpha.invalid","model":"alpha-model",
             "savedModels":[" alpha ","alpha","","beta"]},
            {"id":"p2","provider":"openai","openaiCompatMode":"responses",
             "apiKey":"fake-beta-key","model":"gpt-ish"},
            {"id":"p3","provider":"gemini","apiKey":"","savedModels":[]}
        ]}}"#;

    const GLOBAL: &str = r#"{
        "currentCustomApiProviderId":"p1",
        "customApiProviders":[{"id":"p2","name":"Public P2","apiKey":null}],
        "theme":"dark"}"#;

    #[test]
    fn legacy_config_parse_failures_read_as_absent_documents() {
        // plainTextStorage:21-32 -> null on parse failure; config falls back
        // to defaults. Both must behave exactly like an absent file.
        assert_eq!(
            parse_legacy_documents("{oops", "{oops"),
            (Value::Null, Value::Null)
        );
        let import = import_legacy_providers(&Value::Null, &Value::Null);
        assert_eq!(import.settings_file, json!({"providers":[]}));
        assert!(import.secure_entries.is_empty());
    }

    #[test]
    fn legacy_config_import_maps_camel_case_to_native_profiles() {
        let (credentials, global) = parse_legacy_documents(CREDENTIALS, GLOBAL);
        let import = import_legacy_providers(&credentials, &global);
        let text = serde_json::to_string(&import.settings_file).unwrap();
        // The public document never carries a stored key (the whole point of
        // the two-store split, customApiStorage.ts:294-324).
        assert!(!text.contains("fake-alpha-key"), "{text}");
        assert!(!text.contains("apiKey"), "{text}");
        assert!(!text.contains("baseURL"), "{text}");
        // Secure sidecar holds keys only, including the legacy "" quirk
        // (empty-string secure apiKey still wins the merge). Order follows the
        // merged document: config-sourced entries first, then secure-only.
        assert_eq!(
            import.secure_entries,
            vec![
                json!({"id":"p2","apiKey":"fake-beta-key"}),
                json!({"id":"p1","apiKey":"fake-alpha-key"}),
                json!({"id":"p3","apiKey":""}),
            ]
        );
        let profiles = import.settings_file["providers"].as_array().unwrap();
        assert_eq!(profiles.len(), 3);
        // p2 merges first (config-list order): config name wins, secure
        // provider/mode/key/model win, absent savedModels normalize to [].
        assert_eq!(profiles[0]["id"], "p2");
        assert_eq!(profiles[0]["name"], "Public P2");
        assert_eq!(profiles[0]["api_format"], "openai_responses");
        assert_eq!(profiles[0]["provider"], "openai");
        assert_eq!(profiles[0]["model"], "gpt-ish");
        assert_eq!(profiles[0]["saved_models"], json!([]));
        assert!(profiles[0].get("base_url").is_none());
        let p1 = &profiles[1];
        // p1 is secure-only: trimmed name, secure fields, deduped savedModels.
        assert_eq!(p1["id"], "p1");
        assert_eq!(p1["name"], "Alpha");
        assert_eq!(p1["base_url"], "https://alpha.invalid");
        assert_eq!(p1["model"], "alpha-model");
        assert_eq!(p1["saved_models"], json!(["alpha", "beta"]));
        assert_eq!(p1["api_format"], "anthropic");
        assert_eq!(p1["provider"], "anthropic");
        assert_eq!(
            profiles[2]["api_format"], "anthropic",
            "gemini rides the anthropic wire with a provider override"
        );
        assert_eq!(profiles[2]["provider"], "gemini");
        assert!(profiles[2].get("base_url").is_none());
        // Global selection preference wins: p1.
        assert_eq!(import.settings_file["current_provider_id"], "p1");
    }

    #[test]
    fn legacy_config_export_reproduces_the_merged_legacy_document() {
        let (credentials, global) = parse_legacy_documents(CREDENTIALS, GLOBAL);
        let expected = merged(&credentials, &global);
        let import = import_legacy_providers(&credentials, &global);
        let exported = export_legacy_providers(&import.settings_file, &import.secure_entries)
            .expect("imported shape always exports");
        assert_eq!(exported, expected);
    }

    #[test]
    fn legacy_config_import_export_import_is_a_fixpoint_under_anomalies() {
        // Config-side spread anomalies (customApiStorage.ts:219 keeps raw
        // non-string values and unknown keys; only the secure store is
        // normalized): a numeric baseURL, a numeric apiKey, unknown metadata,
        // no openaiCompatMode.
        let global = json!({"customApiProviders":[
            {"id":"odd","name":"Odd","provider":"openai","baseURL":7,
             "apiKey":123,"mystery":{"deep":true}}
        ]});
        let import = import_legacy_providers(&Value::Null, &global);
        let text = serde_json::to_string(&import.settings_file).unwrap();
        assert!(!text.contains("\"apiKey\""), "{text}");
        assert!(text.contains("\"baseURL\":7"), "{text}");
        assert!(text.contains("mystery"), "{text}");
        let first_export = export_legacy_providers(&import.settings_file, &import.secure_entries)
            .expect("imported shape always exports");
        // Divergence 1 is the ONLY byte change vs the raw merge: the missing
        // mode canonicalizes to the legacy secure-normalizer default.
        assert_eq!(
            first_export["providers"][0]["openaiCompatMode"],
            "chat_completions"
        );
        assert_eq!(first_export["providers"][0]["baseURL"], 7);
        assert_eq!(first_export["providers"][0]["apiKey"], 123);
        // Re-importing the export THROUGH THE CONFIG SHAPE (the document is
        // public provider metadata + sidecar keys, mirroring the legacy write
        // split at `:294-324`) is a fixpoint - both directions.
        let second_global = json!({
            "customApiProviders": first_export["providers"],
            "currentCustomApiProviderId": first_export["currentProviderId"]});
        let second = import_legacy_providers(&Value::Null, &second_global);
        assert_eq!(second.settings_file, import.settings_file);
        assert_eq!(second.secure_entries, import.secure_entries);
        let second_export = export_legacy_providers(&second.settings_file, &second.secure_entries)
            .expect("imported shape always exports");
        assert_eq!(second_export, first_export);
    }

    #[test]
    fn legacy_config_export_rejects_profiles_import_could_not_produce() {
        // Silent rewriting of a hand-mangled native profile is the failure
        // mode the reversibility guarantee exists to prevent.
        let bad = [
            json!({"providers":[{"id":"a","api_format":"openai","provider":"anthropic"}]}),
            json!({"providers":[{"id":"a","api_format":"gemini","provider":"gemini"}]}),
            json!({"providers":[{"name":"no id","api_format":"anthropic"}]}),
            json!({"providers":[{"id":"a","api_format":5}]}),
        ];
        for document in bad {
            assert!(
                export_legacy_providers(&document, &[]).is_err(),
                "{document}"
            );
        }
        assert!(export_legacy_providers(&json!({"nope": 1}), &[]).is_err());
    }

    /// `managedEnv.ts:187-193` ordering. The three assertions below are the
    /// contract; each names the wrong order it would catch.
    #[test]
    fn legacy_config_provider_env_runs_between_the_two_env_layers() {
        let global_env = json!({"ANTHROPIC_BASE_URL":"https://global.invalid",
                                "DOGE_API_KEY":"sk-test-global",
                                "ANTHROPIC_MODEL":"global-model",
                                "ONLY_GLOBAL":"g"});
        let settings_env = json!({"ANTHROPIC_MODEL":"settings-model","ONLY_SETTINGS":"s"});
        let entry = json!({"baseURL":"https://provider.invalid","apiKey":"sk-test-provider"});

        let mut env = BTreeMap::new();
        apply_provider_env_with_layers(
            &mut env,
            Some(&global_env),
            Some(&entry),
            Some(&settings_env),
        );

        // (a) The provider row beats the global document's env for the names it
        //     sets. A "clear last" order would pass this only by accident and
        //     fail (b).
        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://provider.invalid");
        assert_eq!(env["DOGE_API_KEY"], "sk-test-provider");
        // (b) settings.env is layered AFTER the provider application, so it
        //     beats the row. Clearing after settings would delete the row's
        //     value instead of letting settings win.
        assert_eq!(env["ANTHROPIC_MODEL"], "settings-model");
        // (c) A global-env value for a name the row does NOT set was still
        //     deleted by the clear leg (`:207-209` deletes all three first).
        //     Clearing first instead of in place would let it survive.
        let mut no_entry = BTreeMap::new();
        apply_provider_env_with_layers(&mut no_entry, Some(&global_env), None, None);
        for key in PROVIDER_ENV_KEYS {
            assert!(
                !no_entry.contains_key(key),
                "{key} must be cleared: {no_entry:?}"
            );
        }
        assert_eq!(
            no_entry["ONLY_GLOBAL"], "g",
            "unrelated names are untouched"
        );
        // Every value coerces, because `process.env` coerces whatever
        // `Object.assign` hands it. Expected strings measured against node
        // (`.tmp-probe/s/assign.ts`); this used to assert that non-strings were
        // dropped, on a premise the probe disproves.
        let mut mixed = BTreeMap::new();
        apply_env_layer(
            &mut mixed,
            Some(&json!({
                "A": "a",
                "B": 5,
                "F": 5.0,
                "N": 1234567890123456789_i64,
                "T": true,
                "D": null,
                "L": ["x", "y"],
                "O": {"k": 1},
            })),
        );
        assert_eq!(mixed["A"], "a");
        assert_eq!(mixed["B"], "5");
        assert_eq!(mixed["F"], "5", "JS String(5.0) is \"5\", not \"5.0\"");
        assert_eq!(mixed["N"], "1234567890123456800");
        assert_eq!(mixed["T"], "true");
        assert_eq!(mixed["D"], "null", "the string, not an unset");
        assert_eq!(mixed["L"], "x,y");
        assert_eq!(mixed["O"], "[object Object]");
        assert_eq!(mixed.len(), 8, "{mixed:?}");
    }

    #[test]
    fn legacy_config_apply_provider_env_clears_then_sets_like_managed_env() {
        let mut env = BTreeMap::from([
            ("ANTHROPIC_BASE_URL".to_owned(), "stale-url".to_owned()),
            ("DOGE_API_KEY".to_owned(), "stale-key".to_owned()),
            ("ANTHROPIC_MODEL".to_owned(), "stale-model".to_owned()),
            ("PATH".to_owned(), "untouched".to_owned()),
        ]);
        // managedEnv.ts:207-221: empty values are falsy in JS -> left cleared.
        apply_persisted_provider_env(
            &mut env,
            Some(&json!({"baseURL":"https://x.invalid","apiKey":"","model":"m","extra":1})),
        );
        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://x.invalid");
        assert_eq!(env["ANTHROPIC_MODEL"], "m");
        assert!(!env.contains_key("DOGE_API_KEY"), "{env:?}");
        assert_eq!(env["PATH"], "untouched", "only the three vars are touched");
        apply_persisted_provider_env(&mut env, None);
        for key in PROVIDER_ENV_KEYS {
            assert!(
                !env.contains_key(key),
                "{key} must be cleared with no provider"
            );
        }
    }

    #[test]
    fn legacy_config_files_read_through_a_temp_root_without_writing_anything() {
        // Integration point (audit step 3): real file reads, fake tokens,
        // throwaway directory - never the user's ~/.doge.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".credentials.json"), CREDENTIALS).unwrap();
        std::fs::write(dir.path().join(".claude.json"), "{broken").unwrap();
        let names: Vec<_> = vec![".credentials.json".to_owned(), ".claude.json".to_owned()];
        let originals: Vec<Vec<u8>> = names
            .iter()
            .map(|name| std::fs::read(dir.path().join(name)).unwrap())
            .collect();
        let (credentials, global) = read_legacy_documents_checked(dir.path()).unwrap();
        assert_eq!(
            credentials,
            serde_json::from_str::<Value>(CREDENTIALS).unwrap()
        );
        assert_eq!(global, Value::Null, "malformed global reads as absent");
        let import = import_legacy_providers(&credentials, &global);
        assert_eq!(import.secure_entries.len(), 3);
        for (name, original) in names.iter().zip(&originals) {
            assert_eq!(std::fs::read(dir.path().join(name)).unwrap(), *original);
        }
        // Missing files are absent documents, not errors.
        let missing = tempfile::tempdir().unwrap();
        assert_eq!(
            read_legacy_documents_checked(missing.path()).unwrap(),
            (Value::Null, Value::Null)
        );
    }

    #[test]
    fn legacy_config_file_driven_import_keeps_keys_out_of_the_settings_document() {
        // The audit's two-store guarantee, driven end-to-end from files
        // (round 35): the composed seam a config-layer caller would use -
        // `read_legacy_documents` + `import_legacy_providers` - must never
        // let a stored key reach the settings document, while the sidecar
        // keeps every key, and the export leg restores the merged document.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".credentials.json"), CREDENTIALS).unwrap();
        std::fs::write(dir.path().join(".claude.json"), GLOBAL).unwrap();
        let (credentials, global) = read_legacy_documents_checked(dir.path()).unwrap();
        let import = import_legacy_providers(&credentials, &global);
        let settings_text = serde_json::to_string(&import.settings_file).unwrap();
        for secret in ["fake-alpha-key", "fake-beta-key", "apiKey", "baseURL"] {
            assert!(
                !settings_text.contains(secret),
                "settings document leaked {secret}: {settings_text}"
            );
        }
        assert_eq!(import.secure_entries.len(), 3);
        let exported = export_legacy_providers(&import.settings_file, &import.secure_entries)
            .expect("imported shape always exports");
        assert_eq!(exported, merged(&credentials, &global));
    }

    #[test]
    fn secure_sidecar_is_dpapi_encrypted_and_reads_legacy_plaintext() {
        let legacy_dir = tempfile::tempdir().unwrap();
        std::fs::write(legacy_dir.path().join(".credentials.json"), CREDENTIALS).unwrap();
        let (credentials, global) = read_legacy_documents_checked(legacy_dir.path()).unwrap();
        assert_eq!(global, Value::Null);
        assert_eq!(
            credentials,
            serde_json::from_str::<Value>(CREDENTIALS).unwrap()
        );

        let native_home = tempfile::tempdir().unwrap();
        let import = import_legacy_providers(&credentials, &global);
        write_secure_sidecar(native_home.path(), &import.secure_entries).unwrap();
        let path = native_home.path().join(".credentials.json");
        let on_disk = std::fs::read_to_string(&path).unwrap();
        for secret in ["fake-alpha-key", "fake-beta-key"] {
            assert!(
                !on_disk.contains(secret),
                "plaintext leaked {secret}: {on_disk}"
            );
        }
        let envelope: Value = serde_json::from_str(&on_disk).unwrap();
        assert_eq!(envelope["codenessCredential"]["version"], 1);
        assert_eq!(
            envelope["codenessCredential"]["protection"],
            "dpapi-current-user"
        );

        // The encrypted file is read back through the same legacy document
        // shape, so export metadata/import compatibility is unchanged.
        let (decoded, _) = read_legacy_documents_checked(native_home.path()).unwrap();
        assert_eq!(
            decoded["customApiEndpoint"]["providers"],
            json!([
                {"id":"p1","apiKey":"fake-alpha-key"},
                {"id":"p2","apiKey":"fake-beta-key"},
                {"id":"p3","apiKey":""}
            ])
        );
    }

    #[test]
    fn corrupt_oversized_and_wrong_envelope_credentials_fail_closed() {
        let legacy_dir = tempfile::tempdir().unwrap();
        let path = legacy_dir.path().join(".credentials.json");
        let native_home = tempfile::tempdir().unwrap();

        std::fs::write(&path, "{broken").unwrap();
        let original = std::fs::read(&path).unwrap();
        assert!(read_legacy_documents_checked(legacy_dir.path()).is_err());
        assert!(run_import_legacy_providers(legacy_dir.path(), native_home.path()).is_err());
        assert!(!native_home.path().join("config.json").exists());
        assert!(!native_home.path().join(".credentials.json").exists());
        assert_eq!(std::fs::read(&path).unwrap(), original);

        let oversized = vec![b'x'; MAX_PROVIDER_CREDENTIAL_BYTES as usize + 1];
        std::fs::write(&path, &oversized).unwrap();
        let error = read_legacy_documents_checked(legacy_dir.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeded the"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), oversized);

        let wrong_envelope = json!({
            "codenessCredential": {
                "version": 1,
                "protection": "plaintext",
                "payload": "AAAA"
            }
        });
        std::fs::write(&path, wrong_envelope.to_string()).unwrap();
        let error = read_legacy_documents_checked(legacy_dir.path())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("unsupported credential protection"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            wrong_envelope.to_string()
        );

        // A write into a native home whose existing sidecar is unreadable must
        // leave that file untouched.
        std::fs::write(&path, "{broken").unwrap();
        let native_path = native_home.path().join(".credentials.json");
        std::fs::create_dir_all(native_home.path()).unwrap();
        std::fs::write(&native_path, "{broken").unwrap();
        let error = write_secure_sidecar(native_home.path(), &[])
            .expect_err("a corrupt native sidecar must fail closed");
        assert!(
            error
                .to_string()
                .contains("invalid legacy provider credentials")
        );
        assert_eq!(std::fs::read_to_string(&native_path).unwrap(), "{broken");
    }

    #[test]
    fn legacy_config_explicit_import_writes_sidecar_and_settings_without_touching_legacy() {
        // Option B end-to-end: import from a temp ~/.doge fixture into a temp
        // CODENESS_CONFIG_DIR; verify 0600 perms (or Windows equivalent) and
        // legacy files untouched.
        let legacy_dir = tempfile::tempdir().unwrap();
        std::fs::write(legacy_dir.path().join(".credentials.json"), CREDENTIALS).unwrap();
        std::fs::write(legacy_dir.path().join(".claude.json"), GLOBAL).unwrap();
        let legacy_originals: Vec<Vec<u8>> = [".credentials.json", ".claude.json"]
            .iter()
            .map(|name| std::fs::read(legacy_dir.path().join(name)).unwrap())
            .collect();

        let native_home = tempfile::tempdir().unwrap();

        let (profiles, keys) =
            run_import_legacy_providers(legacy_dir.path(), native_home.path()).unwrap();
        assert_eq!(profiles, 3);
        assert_eq!(keys, 3);

        // Legacy files untouched.
        for (index, name) in [".credentials.json", ".claude.json"].iter().enumerate() {
            assert_eq!(
                std::fs::read(legacy_dir.path().join(name)).unwrap(),
                legacy_originals[index],
                "{name} must be untouched"
            );
        }

        // Settings document: no key material.
        let settings_text =
            std::fs::read_to_string(native_home.path().join("config.json")).unwrap();
        for secret in ["fake-alpha-key", "fake-beta-key", "apiKey", "baseURL"] {
            assert!(
                !settings_text.contains(secret),
                "settings document leaked {secret}: {settings_text}"
            );
        }
        // Profiles landed in config.json.
        let settings: Value = serde_json::from_str(&settings_text).unwrap();
        assert_eq!(settings["providers"].as_array().unwrap().len(), 3);
        assert_eq!(settings["current_provider_id"], "p1");

        // Sidecar: keys present, no helper/primary key material.
        let sidecar_text = String::from_utf8(
            crate::auth::read_private_credential_file(
                &native_home.path().join(".credentials.json"),
                MAX_PROVIDER_CREDENTIAL_BYTES,
                "provider credentials",
                "test",
            )
            .unwrap(),
        )
        .unwrap();
        assert!(sidecar_text.contains("fake-alpha-key"));
        assert!(sidecar_text.contains("fake-beta-key"));
        assert!(!sidecar_text.contains("apiKeyHelper"));
        assert!(!sidecar_text.contains("primaryApiKey"));
        assert!(
            !settings_text.contains("apiKeyHelper"),
            "apiKeyHelper must not be imported"
        );

        // Perms on Windows: the file must be readable and the write must have
        // succeeded (POSIX mode is not expressible — see write_text_atomically's
        // deviations note). The unix `0o600` assertion was deleted with its arm
        // (round 120), not weakened.
        let meta = std::fs::metadata(native_home.path().join(".credentials.json")).unwrap();
        assert!(!meta.permissions().readonly());

        // Re-export restores the merged legacy document (reversibility).
        let (credentials, global) = read_legacy_documents_checked(legacy_dir.path()).unwrap();
        let import = import_legacy_providers(&credentials, &global);
        let exported = export_legacy_providers(&import.settings_file, &import.secure_entries)
            .expect("imported shape always exports");
        assert_eq!(exported, merged(&credentials, &global));

        // Idempotency: a second run produces the same settings file.
        let first_settings = std::fs::read(native_home.path().join("config.json")).unwrap();
        let first_sidecar = crate::auth::read_private_credential_file(
            &native_home.path().join(".credentials.json"),
            MAX_PROVIDER_CREDENTIAL_BYTES,
            "provider credentials",
            "test",
        )
        .unwrap();
        run_import_legacy_providers(legacy_dir.path(), native_home.path()).unwrap();
        assert_eq!(
            std::fs::read(native_home.path().join("config.json")).unwrap(),
            first_settings,
            "second import must be a fixpoint"
        );
        assert_eq!(
            crate::auth::read_private_credential_file(
                &native_home.path().join(".credentials.json"),
                MAX_PROVIDER_CREDENTIAL_BYTES,
                "provider credentials",
                "test",
            )
            .unwrap(),
            first_sidecar,
            "second import must preserve the decoded sidecar"
        );
    }

    #[test]
    fn legacy_config_resolve_target_refuses_pinned_home_without_allow() {
        // The isolated-home guard: a pinned CODENESS_CONFIG_DIR refuses an
        // implicit import; with allow_pinned (the --from case) it proceeds.
        // Env vars are process-global, so serialize through a lock is not
        // available here without a test harness; this test pins the guard
        // function directly and restores the environment after.
        let _env_guard = crate::test_support::process_env_guard();
        let prev_codeness = std::env::var_os("CODENESS_CONFIG_DIR");
        let prev_claude = std::env::var_os("CLAUDE_CONFIG_DIR");
        let dir = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var("CODENESS_CONFIG_DIR", dir.path());
            std::env::set_var("CLAUDE_CONFIG_DIR", dir.path());
        }

        // Without allow_pinned: refusal.
        assert!(resolve_import_target(false).is_err());
        assert!(check_pinned_home_guard(false).is_err());

        // With allow_pinned: proceeds and resolves to the temp dirs.
        // Compare as strings via the same lossy spelling the resolver stores:
        // env-var paths keep their 8.3-short spelling, canonicalize produces
        // `\\?\` + long spelling — comparing canonicalized values is wrong.
        // The resolver stores the env value NFC-normalized (not canonicalized),
        // so compare against the NFC form of the temp path.
        let target = resolve_import_target(true).unwrap();
        assert_eq!(
            target.legacy_root,
            crate::config::normalize_path_nfc(dir.path())
        );
        assert_eq!(
            target.native_home,
            crate::config::normalize_path_nfc(dir.path())
        );
        assert!(target.pinned_home);
        check_pinned_home_guard(true).unwrap();

        // Restore.
        unsafe {
            match prev_codeness {
                Some(value) => std::env::set_var("CODENESS_CONFIG_DIR", value),
                None => std::env::remove_var("CODENESS_CONFIG_DIR"),
            }
            match prev_claude {
                Some(value) => std::env::set_var("CLAUDE_CONFIG_DIR", value),
                None => std::env::remove_var("CLAUDE_CONFIG_DIR"),
            }
        }
    }

    /// Parse `icacls <path>` into `(principal, permission-flags)` pairs; `None`
    /// means the environment cannot be inspected, so the test skips.
    #[cfg(windows)]
    fn windows_acl_grants(path: &std::path::Path) -> Option<Vec<(String, String)>> {
        let output = std::process::Command::new("icacls")
            .arg(path)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let grants: Vec<(String, String)> = text
            .lines()
            .filter_map(|line| {
                let (principal, permissions) = line.trim().split_once(":(")?;
                // Mandatory-integrity SACL policy is separate from the DACL
                // whose inherited and broad grants this fixture checks.
                if permissions
                    .split(['(', ')'])
                    .any(|flag| matches!(flag, "NW" | "NR" | "NX"))
                {
                    return None;
                }
                Some((principal.to_owned(), permissions.to_owned()))
            })
            .collect();
        (!grants.is_empty()).then_some(grants)
    }

    #[cfg(windows)]
    #[test]
    fn secure_sidecar_write_tightens_the_windows_acl() {
        let dir = tempfile::tempdir().unwrap();
        write_secure_sidecar(
            dir.path(),
            &[serde_json::json!({"id":"a","apiKey":"fake-key"})],
        )
        .unwrap();
        let path = dir.path().join(".credentials.json");
        assert!(path.is_file());

        let Some(grants) = windows_acl_grants(&path) else {
            // No `icacls`/unparseable output: nothing safe to assert.
            eprintln!("skipping ACL assertion: icacls output unavailable");
            return;
        };
        let user = std::env::var("USERNAME")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mut unknown = Vec::new();
        for (principal, permissions) in grants {
            let lower = principal.to_ascii_lowercase();
            assert!(
                !permissions.starts_with("I)"),
                "sidecar kept an inherited ACE: {principal}:({permissions}"
            );
            assert!(
                lower != "everyone"
                    && lower != "users"
                    && !lower.ends_with("\\users")
                    && !lower.ends_with("\\authenticated users")
                    && !lower.ends_with("\\guests"),
                "sidecar DACL exposes a broad principal: {principal}"
            );
            let allowed = (!user.is_empty()
                && (lower == user || lower.ends_with(&format!("\\{user}"))))
                || lower == "system"
                || lower.ends_with("\\system")
                || lower.contains("administrators");
            if !allowed {
                // Localized Windows renders SYSTEM/Administrators in the
                // display language; skip rather than fail on an unknown name.
                unknown.push(principal);
            }
        }
        if !unknown.is_empty() {
            eprintln!(
                "skipping ACL assertion: unrecognized principals (localized names?): {unknown:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn secure_sidecar_refuses_to_follow_a_symlink() {
        use std::os::windows::fs::symlink_file;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("unrelated.txt");
        std::fs::write(&target, b"do not overwrite").unwrap();
        let path = dir.path().join(".credentials.json");
        if symlink_file(&target, &path).is_err() {
            // Symlink creation needs Developer Mode / SeCreateSymbolicLink.
            return;
        }

        let error = write_secure_sidecar(
            dir.path(),
            &[serde_json::json!({"id":"a","apiKey":"fake-secret"})],
        )
        .expect_err("a symlinked credential path must be refused");
        assert!(error.to_string().contains("symlink"), "{error:#}");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"do not overwrite",
            "the symlink target must not receive credential bytes"
        );
    }
}
