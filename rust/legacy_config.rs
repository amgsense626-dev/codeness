//! Reversible compatibility mapping between the legacy-format Codeness provider store
//! and the Rust-native settings profile - audit step 3 of
//! the provider configuration audit ("explicit compatibility source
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
//!                    // already live via config.rs::codeness_config; the unwired half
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
//! * `config.rs::codeness_config` performs the live read-through at runtime.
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
//! path: `config.rs` resolves Codeness providers at runtime via
//! `codeness_providers` (`config.rs:931-939`) -> `codeness_config::read_all(root)`
//! with `root` = `CLAUDE_CONFIG_DIR` or `~/.codeness` (`codeness_root`,
//! `config.rs:941-984`), builds the provider catalog from it
//! (`provider_catalog`, `config.rs:986-1056`), resolves the selected
//! provider's credential (`codeness_api_key`, `config.rs:1130`), and persists
//! selection changes back through `codeness_config::select_provider`
//! (`config.rs:1059-1095`, id-only writes). That path already satisfies the
//! audit's step 3 on selection explicitness, read-through, Rust-config
//! preservation (a native route suppresses the Codeness compatibility root entirely,
//! `config.rs:943-967`) and no implicit legacy writes.
//!
//! Why not wired here: the only honest caller for this mapping is the config
//! resolution layer (`config.rs` / `main.rs`), which is outside the editing
//! scope of the lane that audited it, and the live path already covers the
//! read-through - bolting this mapping onto it would duplicate
//! `codeness_config`'s normalization and risk flattening the two-store contract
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
//! `codeness_config::Provider::api_format/wire_override`). Unknown camelCase keys
//! and values a native field cannot hold (e.g. a numeric `baseURL` from the
//! config-side spread at `customApiStorage.ts:219`, which legacy keeps raw)
//! are preserved verbatim on the profile so export can restore them, except
//! `providerRaw`, `api_key_env`, `api_format`, `headers`, and `max_tokens`.
//! These native-only/import-internal fields have no legacy mapping and are
//! discarded when encountered in external records. `providerRaw` is only
//! synthesized internally for a non-string legacy `provider` value, and
//! `api_format` is always derived from legacy routing fields. The native parser
//! otherwise ignores unknown fields (`SettingsFile` has no
//! `deny_unknown_fields`).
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
//!    only sees the fallback sidecar, exactly like `codeness_config::read_all`
//!    which hard-bails on macOS. On Windows the sidecar may be legacy
//!    plaintext (still readable) or the DPAPI envelope written by this port.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde_json::{Map, Value, json};

#[path = "legacy_sidecar.rs"]
mod sidecar;

/// Provider sidecars carry small JSON documents (ids, provider metadata, and
/// API keys). The shared private-credential reader enforces this bound before
/// parsing and again after decryption.
const MAX_PROVIDER_CREDENTIAL_BYTES: u64 = 1024 * 1024;

/// Result of resolving where an explicit import should read from and write to.
pub struct ImportTarget {
    /// Legacy-format documents root (`CLAUDE_CONFIG_DIR` else `~/.codeness`).
    pub legacy_root: PathBuf,
    /// Native home (`CODENESS_CONFIG_DIR` else `~/.codeness`).
    pub native_home: PathBuf,
    /// Whether `CODENESS_CONFIG_DIR` was pinned by the user (an isolated home).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub pinned_home: bool,
}

/// Resolve the import source and destination.
///
/// Rules (mirroring `config.rs::codeness_root` and `SettingsPaths::resolve`):
/// - Legacy-format root: `CLAUDE_CONFIG_DIR` (non-empty) else `~/.codeness`.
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
        .or_else(|| crate::config::home_dir().map(|home| home.join(".codeness")))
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
pub const PROVIDER_ENV_KEYS: [&str; 3] =
    ["ANTHROPIC_BASE_URL", "CODENESS_API_KEY", "ANTHROPIC_MODEL"];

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
/// contract (`CLAUDE_CONFIG_DIR ?? ~/.codeness`; the
/// caller supplies the resolved root).
///
/// `.credentials.json` goes through the shared bounded/DPAPI reader: a legacy
/// plaintext document remains readable, while corruption, oversize, or a
/// malformed/unsupported protected envelope is a hard error. `.claude.json` is
/// public metadata and keeps the legacy lenient parse (a broken file behaves
/// like an absent one).
#[cfg(not(test))]
fn read_legacy_credential_bytes(
    path: &Path,
    max_bytes: u64,
    what: &str,
    recovery: &str,
) -> anyhow::Result<crate::auth::ZeroizingBytes> {
    crate::auth::read_private_credential_file_zeroizing(path, max_bytes, what, recovery)
}

#[cfg(test)]
struct LegacyZeroizingBytes(Vec<u8>);

#[cfg(test)]
impl std::ops::Deref for LegacyZeroizingBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
impl Drop for LegacyZeroizingBytes {
    fn drop(&mut self) {
        let cap = self.0.capacity();
        if cap > 0 {
            let ptr = self.0.as_mut_ptr();
            for offset in 0..cap {
                // SAFETY: `ptr..ptr.add(cap)` is uniquely owned live memory for `self.0`.
                unsafe {
                    std::ptr::write_volatile(ptr.add(offset), 0);
                }
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        }
        self.0.clear();
    }
}

// `tests/codeness-transaction/harness.rs` stubs `crate::auth::read_private_credential_file`
// (returning `Vec<u8>`) without exposing `read_private_credential_file_zeroizing`.
#[cfg(test)]
fn read_legacy_credential_bytes(
    path: &Path,
    max_bytes: u64,
    what: &str,
    recovery: &str,
) -> anyhow::Result<LegacyZeroizingBytes> {
    Ok(LegacyZeroizingBytes(
        crate::auth::read_private_credential_file(path, max_bytes, what, recovery)?,
    ))
}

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
            let bytes = read_legacy_credential_bytes(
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

fn parse_legacy_public_document(read_result: anyhow::Result<Option<Vec<u8>>>) -> Value {
    match read_result {
        // `.claude.json` keeps the legacy lenient parse contract: corruption
        // behaves like an absent document. The filesystem reader itself is
        // bounded, so oversize/read failures take the same fallback.
        Ok(Some(contents)) => serde_json::from_slice(&contents).unwrap_or(Value::Null),
        Ok(None) | Err(_) => Value::Null,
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
    let global_path = root.join(".claude.json");
    // The shared reader checks metadata and reads cap+1 bytes from the same
    // opened handle, so concurrent growth cannot bypass the allocation cap.
    let global =
        parse_legacy_public_document(crate::config::read_public_config_bytes(&global_path));
    Ok((credentials, global))
}

#[cfg(test)]
mod public_document_read_tests {
    use super::parse_legacy_public_document;
    use serde_json::json;

    #[test]
    fn public_document_reader_preserves_lenient_legacy_fallbacks() {
        assert_eq!(
            parse_legacy_public_document(Ok(Some(br#"{"keep":true}"#.to_vec()))),
            json!({"keep": true})
        );
        assert_eq!(
            parse_legacy_public_document(Ok(None)),
            serde_json::Value::Null
        );
        assert_eq!(
            parse_legacy_public_document(Ok(Some(b"not json".to_vec()))),
            serde_json::Value::Null
        );
        assert_eq!(
            parse_legacy_public_document(Err(anyhow::anyhow!("configuration exceeds size limit"))),
            serde_json::Value::Null
        );
    }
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
///
/// Replace only the import-owned providers list in the latest decoded private
/// object, under its stable document lock. Empty entries explicitly clear that
/// list; an equal result does not rewrite. Other document/endpoint fields stay
/// private and never enter the public-settings backup path. This transaction
/// covers the sidecar only, not the separate settings write in the import.
pub fn write_secure_sidecar(native_home: &Path, secure_entries: &[Value]) -> anyhow::Result<()> {
    let path = native_home.join(".credentials.json");
    // Preserve the existing refusal before the shared reader follows metadata,
    // including a dangling link or an otherwise equal/no-op document.
    if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        bail!(
            "refusing to read provider credentials through symlink {}",
            path.display()
        );
    }
    crate::auth::update_private_credential_document(&path, |document| {
        sidecar::replace_providers(document, secure_entries)
    })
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
    crate::config::update_global_config(
        &path,
        &crate::config::default_global_config(),
        Some(&native_home.join("backups")),
        |current| {
            crate::config::apply_settings_update(current, settings_file);
            crate::config::mark_internal_write(&path);
            Ok(())
        },
    )
}

/// Reject self-import before preview reads or final import writes. Canonical
/// path checks inspect directory identity only, never configuration contents.
pub fn ensure_distinct_import_roots(legacy_root: &Path, native_home: &Path) -> anyhow::Result<()> {
    // Both formats now default to the same branded home. Never import a
    // sidecar onto itself: the source must remain unchanged, even on failure.
    let same_root = legacy_root == native_home
        || match (
            std::fs::canonicalize(legacy_root),
            std::fs::canonicalize(native_home),
        ) {
            (Ok(source), Ok(destination)) => source == destination,
            _ => false,
        };
    if same_root {
        bail!("source and destination config homes must differ; pass --from <source-dir>");
    }
    Ok(())
}

/// The full explicit-import pipeline (Option B): read the legacy documents,
/// run the pure mapping, and write profiles to `config.json` and keys to the
/// secure sidecar. Legacy files are never touched.
///
/// `legacy_root` is the source directory (`CLAUDE_CONFIG_DIR` else `~/.codeness`,
/// or an explicit `--from` path); `native_home` is the destination
/// (`CODENESS_CONFIG_DIR` else `~/.codeness`).
///
/// Returns the number of profiles imported and how many carried a key.
pub fn run_import_legacy_providers(
    legacy_root: &Path,
    native_home: &Path,
) -> anyhow::Result<(usize, usize)> {
    ensure_distinct_import_roots(legacy_root, native_home)?;

    // Snapshot legacy files so we can assert they are untouched.
    let legacy_files = [".credentials.json", ".claude.json"];
    let originals: Vec<Option<Vec<u8>>> = legacy_files
        .iter()
        .map(|name| std::fs::read(legacy_root.join(name)).ok())
        .collect();

    let (credentials, global) = read_legacy_documents_checked(legacy_root)?;
    let import = import_legacy_providers(&credentials, &global)?;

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
/// parsed Codeness `.claude.json`; the merge itself is the ported legacy
/// `readCustomApiProvidersStorage` (`customApiStorage.ts:213-242`).
pub fn import_legacy_providers(
    storage_data: &Value,
    global_config: &Value,
) -> anyhow::Result<RustCompatImport> {
    let merged =
        crate::custom_api_storage::read_custom_api_providers_storage(storage_data, global_config);
    let providers = merged
        .get("providers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    // Native profiles require nonblank string ids, and those ids must be
    // unique. Reject malformed records at the pure import boundary, before
    // the caller can write either settings or credentials. Keep valid ids
    // opaque: uniqueness is exact and does not normalize whitespace.
    let mut seen_ids = HashSet::with_capacity(providers.len());
    for entry in providers {
        let Some(id) = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            bail!("provider id must be a nonempty string in legacy provider records");
        };
        if !seen_ids.insert(id) {
            bail!("duplicate provider id in legacy provider records");
        }
    }

    let mut profiles = Vec::new();
    let mut secure_entries = Vec::new();
    for entry in providers {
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
    Ok(RustCompatImport {
        settings_file: Value::Object(settings_file),
        secure_entries,
    })
}

// Explicitly handled and quarantined fields are listed here so they are not
// copied as metadata. Native-only/import-internal controls have no correct
// legacy mapping and must never be activated by raw unknown-field copying.
const KNOWN_LEGACY_KEYS: [&str; 13] = [
    "id",
    "name",
    "provider",
    "openaiCompatMode",
    "baseURL",
    "apiKey",
    "model",
    "savedModels",
    "providerRaw",
    "api_key_env",
    "api_format",
    "headers",
    "max_tokens",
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
    // Unrelated unknown metadata survives untouched (the config-side
    // `{...provider}` spread at `:220` keeps it in the merged document).
    // The reserved native controls are explicitly excluded here.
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
        ("CODENESS_API_KEY", "apiKey"),
        ("ANTHROPIC_MODEL", "model"),
    ] {
        if let Some(value) = one_string(entry, field).filter(|value| !value.is_empty()) {
            env.insert(env_key.to_owned(), value);
        }
    }
}
