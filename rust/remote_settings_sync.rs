//! Remote managed settings service — the `src/services/remoteManagedSettings/`
//! port.
//!
//! Legacy: `index.ts` (584 L) + `syncCache.ts` (112 L) + `syncCacheState.ts`
//! (96 L) + `types.ts` (31 L) + the pure half of `securityCheck` (the
//! decision logic in `components/ManagedSettingsSecurityDialog/utils.ts`,
//! 144 L). The service fetches enterprise managed settings from
//! `GET {BASE_API_URL}/api/claude_code/settings`, caches them at
//! `<config_home>/remote-settings.json`, and exposes the sync read the
//! settings pipeline consults (`managedEnv.ts` reads
//! `isRemoteManagedSettingsEligible()` between the non-policy legs and the
//! policy leg — the seam `config.rs:2164-2172` documents as unportable
//! because this subsystem did not exist).
//!
//! Deliberately out of scope here (disclosed, so the row stays honest):
//! - the interactive security dialog (`securityCheck.tsx` renders ink
//!   components); this port carries the pure decision core and the
//!   non-interactive rule (`securityCheck.tsx:34-36` — a non-interactive
//!   session skips the dialog, "consistent with trust dialog behavior"),
//!   and threads the gate in as a closure for an interactive caller;
//! - the hourly `setInterval` poll (`index.ts:558-574`) and the loading
//!   promise (`initializeRemoteManagedSettingsLoadingPromise`) — thread and
//!   lifecycle wiring, not service logic;
//! - legacy's own `loadRemoteManagedSettings()`/`refreshRemoteManagedSettings()`
//!   are **no-ops** in this tree (`index.ts:514-516`, `:523-525` — bare
//!   `return`), so the fetch path is reached only through the poll and the
//!   sync read through the settings pipeline; this port exposes the pieces
//!   those two entry points would drive.
//!
//! The read path is the load-bearing half: `config.rs`'s env-application
//! chain needs `isRemoteManagedSettingsEligible()` at the exact point
//! legacy's does, and `getRemoteManagedSettingsSyncFromCache()` is the
//! tri-state read (undetermined → null, ineligible → null, eligible →
//! session cache, then file).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::policy_limits::{
    CLAUDE_AI_INFERENCE_SCOPE, OAUTH_BETA_HEADER, hex_sha256, sort_keys_deep,
};

/// Legacy `SETTINGS_FILENAME` (`syncCacheState.ts:27`).
#[allow(dead_code)]
pub const SETTINGS_FILENAME: &str = "remote-settings.json";
/// Legacy `SETTINGS_TIMEOUT_MS` (`index.ts:52`).
#[allow(dead_code)]
pub const SETTINGS_TIMEOUT_MS: u64 = 10_000;
/// Managed settings are a small JSON document; cap the response body so a bad
/// endpoint cannot turn startup settings sync into an unbounded allocation.
pub const MAX_REMOTE_SETTINGS_BODY_BYTES: usize = 4 * 1024 * 1024;
/// The persisted remote settings cache uses the same bound as its response
/// body. A corrupt local cache must not turn a settings lookup into an
/// unbounded allocation.
const MAX_REMOTE_SETTINGS_FILE_BYTES: u64 = MAX_REMOTE_SETTINGS_BODY_BYTES as u64;
/// Legacy `DEFAULT_MAX_RETRIES` (`index.ts:53`).
#[allow(dead_code)]
pub const DEFAULT_MAX_RETRIES: usize = 5;
/// Legacy `POLLING_INTERVAL_MS` (`index.ts:54`).
#[allow(dead_code)]
pub const POLLING_INTERVAL_MS: u64 = 60 * 60 * 1000;

/// Legacy `DANGEROUS_SHELL_SETTINGS` (`src/utils/managedEnvConstants.ts:75-82`):
/// the top-level settings keys whose presence is dangerous enough to gate
/// behind a security prompt.
pub const DANGEROUS_SHELL_SETTINGS: &[&str] = &[
    "apiKeyHelper",
    "awsAuthRefresh",
    "awsCredentialExport",
    "gcpAuthRefresh",
    "otelHeadersHelper",
    "statusLine",
];

/// Legacy `computeChecksumFromSettings` (`index.ts:131-137`): `sha256:` + hex
/// over the compact JSON of the deeply-sorted settings.
///
/// Legacy's comment names the server contract — Python
/// `json.dumps(settings, sort_keys=True, separators=(",", ":"))` — but its
/// own implementation is `JSON.stringify(sorted)` (`slowOperations.ts:188`),
/// which keeps non-ASCII raw where Python's `ensure_ascii` default escapes
/// it. This port matches the *implementation* (measured:
/// `JSON.stringify({keY:"väl"})` → `{"keY":"väl"}`, locale-probe.mjs), like
/// `policy_limits::compute_checksum`.
///
/// The sort here is legacy's plain `Object.keys(obj).sort()`
/// (`index.ts:118`) — UTF-16 code-unit order, which for UTF-8 byte order
/// agrees on every BMP key and diverges only on supplementary-plane keys
/// (surrogate pairs sort below U+E000–U+FFFF). Settings keys are ASCII in
/// practice; no `localeCompare` caveat applies to this service, unlike
/// `policy_limits`.
#[allow(dead_code)]
pub fn compute_checksum_from_settings(settings: &Value) -> String {
    let normalized = serde_json::to_string(&sort_keys_deep(settings)).expect("a value serializes");
    format!("sha256:{}", hex_sha256(normalized.as_bytes()))
}

/// `getSettingsPath` (`syncCacheState.ts:59-61`):
/// `<claude config home>/remote-settings.json`.
#[allow(dead_code)]
pub fn settings_path(config_home: &Path) -> PathBuf {
    config_home.join(SETTINGS_FILENAME)
}

/// The eligibility inputs `isRemoteManagedSettingsEligible` reads
/// (`syncCache.ts:60-107`).
///
/// `subscription_type` is a double option on purpose: legacy's branch is
/// `tokens.subscriptionType === null` — **explicitly** null, not merely
/// absent. Externally-injected tokens (`CLAUDE_CODE_OAUTH_TOKEN`, the file
/// descriptor, the Agent SDK) are *constructed* with `subscriptionType:
/// null`, and the syncCache comment says keychain records missing the
/// metadata surface the same way. A record with the key absent (`None` here)
/// fails both legs, exactly as `undefined === null` is false in legacy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct RemoteEligibilityInputs {
    /// `getAPIProvider() === 'firstParty'`.
    pub api_provider_first_party: bool,
    /// `isFirstPartyAnthropicBaseUrl()`.
    pub base_url_first_party: bool,
    /// `process.env.CLAUDE_CODE_ENTRYPOINT` — the `local-agent` (Cowork VM)
    /// entrypoint is excluded outright (`syncCache.ts:70-73`).
    pub entrypoint: Option<String>,
    /// `getAnthropicApiKeyWithSource({skipRetrievingKeyFromApiKeyHelper: true})`.
    pub api_key: Option<String>,
    /// `getClaudeAIOAuthTokens()?.accessToken`.
    pub oauth_access_token: Option<String>,
    /// `…?.scopes`.
    pub oauth_scopes: Vec<String>,
    /// `…?.subscriptionType` — see the struct comment for the double option.
    pub subscription_type: Option<Option<String>>,
}

/// Legacy `isRemoteManagedSettingsEligible` (`syncCache.ts:60-107`), arm for
/// arm. The OAuth-checks-before-API-key order of the legacy body only affects
/// which subprocess runs (`security find-generic-password` costs 20-50 ms);
/// on explicit inputs the arms are pure and order-free, so this reproduces
/// the *decision*:
///
/// 1. third-party provider → false;
/// 2. custom base URL → false;
/// 3. `CLAUDE_CODE_ENTRYPOINT === 'local-agent'` → false;
/// 4. token present and subscriptionType **explicitly null** → true (the API
///    decides; an ineligible org pays one round-trip — `syncCache.ts:78-88`);
/// 5. token + inference scope + `enterprise`/`team` → true;
/// 6. an actual API key → true;
/// 7. otherwise false.
///
/// Note the asymmetry with `policy_limits::is_policy_limits_eligible`: there
/// a null subscriptionType is NOT eligible (policy limits demand a proven
/// Team/Enterprise org); here it is.
#[allow(dead_code)]
pub fn is_remote_managed_settings_eligible(inputs: &RemoteEligibilityInputs) -> bool {
    if !inputs.api_provider_first_party {
        return false;
    }
    if !inputs.base_url_first_party {
        return false;
    }
    if inputs.entrypoint.as_deref() == Some("local-agent") {
        return false;
    }
    let has_token = inputs
        .oauth_access_token
        .as_deref()
        .is_some_and(|token| !token.trim().is_empty());
    if has_token && inputs.subscription_type == Some(None) {
        return true;
    }
    if has_token
        && inputs
            .oauth_scopes
            .iter()
            .any(|scope| scope == CLAUDE_AI_INFERENCE_SCOPE)
        && matches!(
            inputs
                .subscription_type
                .as_ref()
                .map(|tier| tier.as_deref()),
            Some(Some("enterprise" | "team"))
        )
    {
        return true;
    }
    inputs
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
}

/// The leaf state module (`syncCacheState.ts`), ported as a struct the caller
/// owns instead of legacy's module singleton.
///
/// `eligible` is the tri-state: `None` = not yet determined (reads return
/// null), `Some(false)` = ineligible, `Some(true)` = proceed. The
/// undetermined state is load-bearing: `managedEnv.ts` calls
/// `isRemoteManagedSettingsEligible()` *after* the userSettings/flag env
/// legs, so the first check must not have run before that point.
#[derive(Debug, Default, Clone, PartialEq)]
#[allow(dead_code)]
pub struct SyncCacheState {
    eligible: Option<bool>,
    session_cache: Option<Value>,
}

/// What one `getRemoteManagedSettingsSyncFromCache` read concluded.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)]
pub enum CacheRead {
    /// The tri-state gate closed: undetermined or ineligible → null.
    Unavailable,
    /// Served from the session cache (no file touched).
    Session(Value),
    /// Read from disk for the first time this session — legacy's
    /// "just became available" arm, where `resetSettingsCache()` fires
    /// (`syncCacheState.ts:88-98`, the gh-23085 note). This port has no
    /// merged-settings cache to flush (`grep resetSettingsCache rust/` →
    /// nothing: the settings pipeline re-reads from disk), so the hook is a
    /// recorded no-op here, carried by the variant so a future caller that
    /// adds a merged cache knows the flush belongs on this arm.
    Fresh(Value),
    /// Eligible but no usable cache anywhere.
    Empty,
}

impl CacheRead {
    /// The settings value, if the read produced one.
    #[allow(dead_code)]
    pub fn value(&self) -> Option<&Value> {
        match self {
            CacheRead::Unavailable | CacheRead::Empty => None,
            CacheRead::Session(value) | CacheRead::Fresh(value) => Some(value),
        }
    }
}

impl SyncCacheState {
    /// `setEligibility` (`syncCacheState.ts:49-51`): mirrors the computed
    /// value and returns it.
    #[allow(dead_code)]
    pub fn set_eligibility(&mut self, value: bool) -> bool {
        self.eligible = Some(value);
        value
    }

    /// `resetSyncCache` (`syncCacheState.ts:41-44`): clears both halves.
    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.eligible = None;
        self.session_cache = None;
    }

    /// `setSessionCache` (`syncCacheState.ts:37-39`).
    #[allow(dead_code)]
    pub fn set_session_cache(&mut self, value: Option<Value>) {
        self.session_cache = value;
    }

    /// The gate the settings pipeline checks.
    #[allow(dead_code)]
    pub fn eligible_is_true(&self) -> bool {
        self.eligible == Some(true)
    }

    /// `getRemoteManagedSettingsSyncFromCache` (`syncCacheState.ts:76-100`).
    /// `eligible !== true` → null; session cache wins over the file; the file
    /// read strips the BOM, rejects non-object JSON (arrays included), and
    /// arms the once-only `Fresh` signal.
    #[allow(dead_code)]
    pub fn get_from_cache(&mut self, config_home: &Path) -> CacheRead {
        if self.eligible != Some(true) {
            return CacheRead::Unavailable;
        }
        if let Some(cached) = &self.session_cache {
            return CacheRead::Session(cached.clone());
        }
        match load_settings_file(&settings_path(config_home)) {
            Some(value) => {
                self.session_cache = Some(value.clone());
                CacheRead::Fresh(value)
            }
            None => CacheRead::Empty,
        }
    }
}

/// `loadSettings` (`syncCacheState.ts:63-75`): sync read, BOM stripped
/// (`stripBOM`, `jsonRead.ts:14-16`), parsed, then `!data || typeof data !==
/// 'object' || Array.isArray(data)` → null.
fn load_settings_file(path: &Path) -> Option<Value> {
    let bytes = crate::config_transaction::read_bounded_document(
        path,
        MAX_REMOTE_SETTINGS_FILE_BYTES,
        "remote settings cache",
    )
    .ok()??;
    let mut content = String::from_utf8(bytes).ok()?;
    if content.starts_with('\u{FEFF}') {
        content.remove(0);
    }
    let data: Value = serde_json::from_str(&content).ok()?;
    match data {
        Value::Object(object) => Some(Value::Object(object)),
        _ => None,
    }
}

#[cfg(test)]
mod bounded_cache_read_tests {
    use super::{
        MAX_REMOTE_SETTINGS_FILE_BYTES, SETTINGS_FILENAME, load_settings_file, save_settings,
        serialize_settings_bounded,
    };
    use std::fs;

    #[test]
    fn remote_settings_cache_accepts_valid_json_and_rejects_sparse_oversize() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS_FILENAME);
        fs::write(&path, br#"{"enabled":true}"#).unwrap();
        assert_eq!(load_settings_file(&path).unwrap()["enabled"], true);

        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_REMOTE_SETTINGS_FILE_BYTES + 1).unwrap();
        assert!(load_settings_file(&path).is_none());
        assert!(path.exists());
    }

    #[test]
    fn settings_serializer_accepts_exact_limit_and_rejects_over_limit() {
        let value = serde_json::Value::String("x".repeat(6));
        assert_eq!(
            serialize_settings_bounded(&value, 8).unwrap(),
            br#""xxxxxx""#
        );
        assert_eq!(
            serialize_settings_bounded(&value, 7).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn oversized_save_keeps_existing_remote_settings_cache() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS_FILENAME);
        let previous = br#"{"existing":true}"#;
        fs::write(&path, previous).unwrap();
        let oversized =
            serde_json::Value::String("x".repeat(MAX_REMOTE_SETTINGS_FILE_BYTES as usize + 1));

        let error = save_settings(&path, &oversized).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(path).unwrap(), previous);
    }

    #[test]
    fn save_replaces_cache_with_a_complete_parseable_document() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS_FILENAME);
        fs::write(&path, br#"{"old":true}"#).unwrap();
        let settings = serde_json::json!({"enabled": true, "nested": {"value": 7}});

        save_settings(&path, &settings).unwrap();

        assert_eq!(load_settings_file(&path).unwrap(), settings);
    }
}

// ---------------------------------------------------------------------------
// The live read path (`managedEnv.ts:159` + `settings.ts:324,383,682`)
// ---------------------------------------------------------------------------

/// Resolve [`RemoteEligibilityInputs`] from the live process, the way
/// `isRemoteManagedSettingsEligible` (`syncCache.ts:60-107`) reads them.
///
/// - provider: `getAPIProvider()` (`providers.ts:6-14`) is first-party unless
///   one of the three cloud switches is truthy;
/// - base URL: `isFirstPartyAnthropicBaseUrl()` (`providers.ts:25-40`) is true
///   when `ANTHROPIC_BASE_URL` is unset/empty, and otherwise matches
///   `api.anthropic.com` (plus `api-staging.anthropic.com` for `USER_TYPE=ant`);
/// - OAuth: `getClaudeAIOAuthTokens()` (`auth.ts:1259-1310`) — the env token is
///   synthesized with `subscriptionType: null` and the inference scope, the
///   stored record supplies its own scopes and tier. `--bare` returns none.
///
/// `api_key` is filled by the caller only after the cheap OAuth arms fail; the
/// `getAnthropicApiKeyWithSource({skipRetrievingKeyFromApiKeyHelper: true})`
/// arm maps to [`crate::auth::anthropic_api_key_with_source`] with an
/// `apiKeyHelper` result discarded, which is what the skip option suppresses in
/// legacy. That function takes `preferThirdPartyAuthentication()` from process
/// state this module does not own, so it is called with `false`: the gate can
/// be narrower for an unapproved env key, never wider.
fn environment_inputs(
    paths: &crate::config::SettingsPaths,
    api_key: Option<String>,
) -> RemoteEligibilityInputs {
    let api_provider_first_party = !(crate::config::env_truthy("CLAUDE_CODE_USE_BEDROCK")
        || crate::config::env_truthy("CLAUDE_CODE_USE_VERTEX")
        || crate::config::env_truthy("CLAUDE_CODE_USE_FOUNDRY"));
    let base_url_first_party = match std::env::var("ANTHROPIC_BASE_URL") {
        Ok(base) if !base.is_empty() => reqwest::Url::parse(&base)
            .map(|url| crate::api::is_first_party_base_url(&url))
            .unwrap_or(false),
        _ => true,
    };
    let (oauth_access_token, oauth_scopes, subscription_type) = oauth_metadata(paths);
    RemoteEligibilityInputs {
        api_provider_first_party,
        base_url_first_party,
        entrypoint: std::env::var("CLAUDE_CODE_ENTRYPOINT").ok(),
        api_key,
        oauth_access_token,
        oauth_scopes,
        subscription_type,
    }
}

fn read_oauth_document(config_dir: &Path) -> anyhow::Result<Value> {
    let path = config_dir.join("oauth.json");
    let contents = crate::auth::read_private_credential_file(
        &path,
        crate::config::MAX_OAUTH_FILE_BYTES,
        "OAuth credentials",
        "run `codeness auth login` to replace the file",
    )?;
    serde_json::from_slice(&contents).map_err(|error| {
        anyhow::anyhow!(
            "invalid OAuth credentials {}; run `codeness auth login` to replace the file: {error}",
            path.display()
        )
    })
}

fn stored_subscription_type(config_dir: &Path) -> Option<Option<String>> {
    let record = read_oauth_document(config_dir).ok()?;
    record
        .get("subscriptionType")
        .or_else(|| record.get("subscription_type"))
        .map(|value| match value {
            Value::Null => None,
            Value::String(value) => Some(value.clone()),
            _ => None,
        })
}

/// The OAuth half of [`environment_inputs`], with legacy's `null` vs
/// `undefined` distinction preserved in `subscription_type`.
fn oauth_metadata(
    paths: &crate::config::SettingsPaths,
) -> (Option<String>, Vec<String>, Option<Option<String>>) {
    if crate::config::env_truthy("CLAUDE_CODE_SIMPLE") {
        return (None, Vec::new(), None);
    }
    if let Ok(token) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        && !token.trim().is_empty()
    {
        return (
            Some(token),
            vec![CLAUDE_AI_INFERENCE_SCOPE.to_owned()],
            Some(None),
        );
    }
    let Some((token, scopes)) = crate::auth::settings_sync_oauth_tokens(&paths.codeness_home)
    else {
        return (None, Vec::new(), None);
    };
    let subscription_type = stored_subscription_type(&paths.codeness_home);
    (Some(token), scopes, subscription_type)
}

fn api_key_from_environment(paths: &crate::config::SettingsPaths) -> Option<String> {
    match crate::auth::anthropic_api_key_with_source(
        crate::config::env_truthy("CLAUDE_CODE_SIMPLE"),
        false,
        paths,
    ) {
        Ok(key) if key.source != "apiKeyHelper" => key.key,
        _ => None,
    }
}

/// Legacy `isRemoteManagedSettingsEligible()` (`syncCache.ts:60-107`) over the
/// live environment. The cheap provider/base-URL/entrypoint legs run before the
/// API-key lookup so an ordinary first-party OAuth user never pays for it.
pub fn remote_managed_settings_eligible(paths: &crate::config::SettingsPaths) -> bool {
    let mut inputs = environment_inputs(paths, None);
    if !inputs.api_provider_first_party
        || !inputs.base_url_first_party
        || inputs.entrypoint.as_deref() == Some("local-agent")
    {
        return false;
    }
    if is_remote_managed_settings_eligible(&inputs) {
        return true;
    }
    inputs.api_key = api_key_from_environment(paths);
    is_remote_managed_settings_eligible(&inputs)
}

/// The eligible-gated sync read: legacy
/// `getRemoteManagedSettingsSyncFromCache()` (`syncCacheState.ts:76-100`),
/// used by `getSettingsForSource('policySettings')` and the merged chain
/// (`settings.ts:324,383,682`).
///
/// `eligible` is the caller-resolved [`remote_managed_settings_eligible`]
/// verdict. The read is file-only — [`fetch_once`] and [`fetch_and_load`] are
/// deliberately NOT on this path — and an empty object is returned as `None`
/// because legacy's policy read requires `Object.keys(...).length > 0`
/// (`settings.ts:325`).
pub fn policy_settings_from_cache(
    paths: &crate::config::SettingsPaths,
    eligible: bool,
) -> Option<Value> {
    if !eligible {
        return None;
    }
    let mut state = SyncCacheState::default();
    state.set_eligibility(true);
    let value = match state.get_from_cache(&paths.legacy_home) {
        CacheRead::Fresh(value) | CacheRead::Session(value) => value,
        CacheRead::Unavailable | CacheRead::Empty => return None,
    };
    if value.as_object().is_some_and(|object| !object.is_empty()) {
        Some(value)
    } else {
        None
    }
}

/// The response envelope (`types.ts:14-24`): `{ uuid, checksum, settings }`.
/// `RemoteManagedSettingsResponseSchema` uses a permissive `z.record` for
/// `settings`; the **full** `SettingsSchema` validation runs in
/// `fetchRemoteManagedSettings` (`index.ts:322-331`) — here that is
/// [`crate::config::validate_settings`].
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)]
pub struct RemoteSettingsEnvelope {
    pub uuid: String,
    pub checksum: String,
    pub settings: Value,
}

/// One fetch attempt's verdict — the shapes `fetchRemoteManagedSettings`
/// returns (`index.ts:287-338`):
/// - 304 → `settings: null` (the cache is still valid);
/// - 204/404 → `settings: {}` — an empty object **on purpose**, "so callers
///   don't fall back to cached settings" (`index.ts:297-299`);
/// - 200 → the parsed, fully validated settings;
/// - failures with legacy's sentences and the `skipRetry` flag.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)]
pub enum RemoteSettingsFetch {
    NotModified,
    Settings(Value),
    Empty,
    Failed { error: String, skip_retry: bool },
}

/// The request one attempt makes (`index.ts:248-285`).
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct RemoteSettingsRequest {
    /// The API root; `/api/claude_code/settings` is appended here.
    pub endpoint: String,
    pub api_key: Option<String>,
    pub oauth_access_token: Option<String>,
    pub cached_checksum: Option<String>,
    pub user_agent: String,
}

impl RemoteSettingsRequest {
    fn headers(&self) -> Result<Vec<(String, String)>, RemoteSettingsFetch> {
        // getRemoteSettingsAuthHeaders (`index.ts:166-203`) — same shape as
        // the policy service: x-api-key first, bearer + beta header second,
        // neither → the skip-retry failure.
        if let Some(key) = self.api_key.as_deref().filter(|key| !key.trim().is_empty()) {
            return Ok(vec![("x-api-key".to_owned(), key.to_owned())]);
        }
        if let Some(token) = self
            .oauth_access_token
            .as_deref()
            .filter(|token| !token.trim().is_empty())
        {
            return Ok(vec![
                ("Authorization".to_owned(), format!("Bearer {token}")),
                ("anthropic-beta".to_owned(), OAUTH_BETA_HEADER.to_owned()),
            ]);
        }
        Err(RemoteSettingsFetch::Failed {
            error: "Authentication required for remote settings".to_owned(),
            skip_retry: true,
        })
    }

    fn url(&self) -> String {
        // getRemoteManagedSettingsEndpoint (`index.ts:105-107`).
        format!(
            "{}/api/claude_code/settings",
            self.endpoint.trim_end_matches('/')
        )
    }
}

/// Legacy `fetchRemoteManagedSettings` (`index.ts:248-361`) — one attempt.
/// `validateStatus: 200 || 204 || 304 || 404` (`index.ts:283-285`) — note the
/// 204 arm the policy service lacks.
#[allow(dead_code)]
pub fn fetch_once(request: &RemoteSettingsRequest) -> RemoteSettingsFetch {
    let headers = match request.headers() {
        Ok(headers) => headers,
        Err(failure) => return failure,
    };

    let client = match reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(SETTINGS_TIMEOUT_MS))
        .timeout(Duration::from_millis(SETTINGS_TIMEOUT_MS))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return RemoteSettingsFetch::Failed {
                error: error.to_string(),
                skip_retry: false,
            };
        }
    };

    let mut builder = client
        .get(request.url())
        .header("User-Agent", &request.user_agent);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    if let Some(checksum) = &request.cached_checksum {
        builder = builder.header("If-None-Match", format!("\"{checksum}\""));
    }

    let response = match builder.send() {
        Ok(response) => response,
        Err(error) => {
            let status = error.status();
            return RemoteSettingsFetch::Failed {
                error: classify_reqwest_error(&error),
                skip_retry: status
                    .is_some_and(|status| status.as_u16() == 401 || status.as_u16() == 403),
            };
        }
    };

    let status = response.status().as_u16();
    match status {
        // 304: "cached version is still valid" (`index.ts:288-295`).
        304 => RemoteSettingsFetch::NotModified,
        // 204/404: "no settings exist or feature flag is off. Return empty
        // object (not null) so callers don't fall back to cached settings."
        // (`index.ts:297-306`.)
        204 | 404 => RemoteSettingsFetch::Empty,
        200 => match read_json_bounded(response, MAX_REMOTE_SETTINGS_BODY_BYTES) {
            Ok(data) => match parse_envelope(&data) {
                Ok(envelope) => {
                    // Full validation of the settings structure
                    // (`index.ts:322-331`) — `SettingsSchema().safeParse` in
                    // legacy, `config::validate_settings` here.
                    if crate::config::validate_settings(&envelope.settings).is_err() {
                        RemoteSettingsFetch::Failed {
                            error: "Invalid settings structure".to_owned(),
                            skip_retry: false,
                        }
                    } else {
                        RemoteSettingsFetch::Settings(envelope.settings)
                    }
                }
                Err(_) => RemoteSettingsFetch::Failed {
                    error: "Invalid remote settings format".to_owned(),
                    skip_retry: false,
                },
            },
            Err(error) => RemoteSettingsFetch::Failed {
                error: error.to_string(),
                skip_retry: false,
            },
        },
        // 401/403 responses are rejected by validateStatus, land in
        // classifyAxiosError's auth arm and return the skip-retry sentence
        // (`index.ts:345-352`). The catch's own `status === 404` arm is
        // unreachable through this path because 404 is in validateStatus; it
        // existed for axios errors that carry a response body anyway.
        401 | 403 => RemoteSettingsFetch::Failed {
            error: "Not authorized for remote settings".to_owned(),
            skip_retry: true,
        },
        // classifyAxiosError's default arm — retried.
        _ => RemoteSettingsFetch::Failed {
            error: format!("Request failed with status code {status}"),
            skip_retry: false,
        },
    }
}

fn read_json_bounded(
    response: reqwest::blocking::Response,
    limit: usize,
) -> std::result::Result<Value, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(format!("response body exceeds {limit} bytes"));
    }
    let mut bytes = Vec::new();
    response
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > limit {
        return Err(format!("response body exceeds {limit} bytes"));
    }
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

fn classify_reqwest_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "Remote settings request timeout".to_owned();
    }
    if error.is_connect() {
        return "Cannot connect to server".to_owned();
    }
    error.to_string()
}

fn parse_envelope(data: &Value) -> Result<RemoteSettingsEnvelope, String> {
    let object = data
        .as_object()
        .ok_or_else(|| "envelope is not an object".to_owned())?;
    let uuid = object
        .get("uuid")
        .and_then(Value::as_str)
        .ok_or_else(|| "uuid missing".to_owned())?;
    let checksum = object
        .get("checksum")
        .and_then(Value::as_str)
        .ok_or_else(|| "checksum missing".to_owned())?;
    let settings = object
        .get("settings")
        .and_then(Value::as_object)
        .ok_or_else(|| "settings missing".to_owned())?;
    Ok(RemoteSettingsEnvelope {
        uuid: uuid.to_owned(),
        checksum: checksum.to_owned(),
        settings: Value::Object(settings.clone()),
    })
}

/// `clearRemoteManagedSettingsCache`'s unlink half (`index.ts:402-407`):
/// remove the settings file, swallowing ENOENT exactly like legacy's empty
/// catch and reporting whether anything was removed.
#[allow(dead_code)]
pub fn delete_settings_file(path: &Path) -> Result<bool, std::io::Error> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Legacy `saveSettings` (`index.ts:367-386`): pretty-printed settings,
/// **fsync'd** (`handle.datasync()`), save errors ignored by the caller ("we'll
/// refetch on next startup"). Legacy's `mode: 0o600` has no Windows analogue.
#[allow(dead_code)]
pub fn save_settings(path: &Path, settings: &Value) -> std::io::Result<()> {
    let body = serialize_settings_bounded(settings, MAX_REMOTE_SETTINGS_FILE_BYTES)?;
    crate::config::write_text_atomically_under_resolved_document_lock(path, &body)
        .map_err(std::io::Error::other)
}

/// Serialize directly into a capped buffer. Checking a String or Vec only
/// after the pretty-serializer returns would allocate the entire oversized
/// document before rejecting it.
fn serialize_settings_bounded(settings: &Value, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    struct CappedWriter {
        bytes: Vec<u8>,
        limit: usize,
        exceeded: bool,
    }

    impl std::io::Write for CappedWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self
                .bytes
                .len()
                .checked_add(bytes.len())
                .is_none_or(|length| length > self.limit)
            {
                self.exceeded = true;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "remote settings cache exceeds its size limit",
                ));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let limit = usize::try_from(max_bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "remote settings size limit does not fit this platform",
        )
    })?;
    let mut writer = CappedWriter {
        bytes: Vec::with_capacity(limit.min(4096)),
        limit,
        exceeded: false,
    };
    if let Err(error) = serde_json::to_writer_pretty(&mut writer, settings) {
        if writer.exceeded {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("remote settings cache exceeds the {max_bytes}-byte size limit"),
            ));
        }
        return Err(std::io::Error::other(error));
    }
    Ok(writer.bytes)
}

// ---------------------------------------------------------------------------
// The pure security-check core (`securityCheck.tsx` +
// `ManagedSettingsSecurityDialog/utils.ts`)
// ---------------------------------------------------------------------------

/// `DangerousSettings` (`utils.ts:14-20`).
#[derive(Clone, Debug, Default, PartialEq)]
#[allow(dead_code)]
pub struct DangerousSettings {
    pub shell_settings: BTreeMap<String, String>,
    pub env_vars: BTreeMap<String, String>,
    pub has_hooks: bool,
    pub hooks: Option<Value>,
}

/// `extractDangerousSettings` (`utils.ts:26-83`): dangerous shell keys by
/// name; env vars by **not** being on the `SAFE_ENV_VARS` allowlist
/// (uppercased, `config::is_safe_env_var`); hooks by non-empty object.
#[allow(dead_code)]
pub fn extract_dangerous_settings(settings: Option<&Value>) -> DangerousSettings {
    let Some(settings) = settings.and_then(Value::as_object) else {
        return DangerousSettings::default();
    };
    let mut dangerous = DangerousSettings::default();
    for key in DANGEROUS_SHELL_SETTINGS {
        if let Some(Value::String(value)) = settings.get(*key) {
            if !value.is_empty() {
                dangerous
                    .shell_settings
                    .insert((*key).to_owned(), value.clone());
            }
        }
    }
    if let Some(Value::Object(env)) = settings.get("env") {
        for (key, value) in env {
            if let Value::String(value) = value {
                if !value.is_empty() && !crate::config::is_safe_env_var(key) {
                    dangerous.env_vars.insert(key.clone(), value.clone());
                }
            }
        }
    }
    let hooks = settings.get("hooks");
    let has_hooks = matches!(hooks, Some(Value::Object(entries)) if !entries.is_empty());
    if has_hooks {
        dangerous.has_hooks = true;
        dangerous.hooks = hooks.cloned();
    }
    dangerous
}

/// `hasDangerousSettings` (`utils.ts:88-96`).
#[allow(dead_code)]
pub fn has_dangerous_settings(dangerous: &DangerousSettings) -> bool {
    !dangerous.shell_settings.is_empty() || !dangerous.env_vars.is_empty() || dangerous.has_hooks
}

/// `hasDangerousSettingsChanged` (`utils.ts:101-131`): any change to the
/// dangerous subset — compared as the compact JSON of
/// `{shellSettings, envVars, hooks}` — triggers the prompt.
#[allow(dead_code)]
pub fn has_dangerous_settings_changed(old: Option<&Value>, new: Option<&Value>) -> bool {
    let old_dangerous = extract_dangerous_settings(old);
    let new_dangerous = extract_dangerous_settings(new);
    if !has_dangerous_settings(&new_dangerous) {
        return false;
    }
    if !has_dangerous_settings(&old_dangerous) {
        return true;
    }
    let projection = |dangerous: &DangerousSettings| {
        serde_json::json!({
            "shellSettings": dangerous.shell_settings,
            "envVars": dangerous.env_vars,
            "hooks": dangerous.hooks,
        })
    };
    let old_json = serde_json::to_string(&projection(&old_dangerous)).expect("a value serializes");
    let new_json = serde_json::to_string(&projection(&new_dangerous)).expect("a value serializes");
    old_json != new_json
}

/// `formatDangerousSettingsList` (`utils.ts:136-158`): names only, no values.
#[allow(dead_code)]
pub fn format_dangerous_settings_list(dangerous: &DangerousSettings) -> Vec<String> {
    let mut items: Vec<String> = dangerous.shell_settings.keys().cloned().collect();
    items.extend(dangerous.env_vars.keys().cloned());
    if dangerous.has_hooks {
        items.push("hooks".to_owned());
    }
    items
}

/// `checkManagedSettingsSecurity`'s decision, minus the dialog
/// (`securityCheck.tsx:22-61`). `interactive: false` reproduces the shipped
/// CLI's behaviour exactly: the dialog is skipped and the result is
/// `NoCheckNeeded` — the settings apply — "consistent with trust dialog
/// behavior" (`securityCheck.tsx:33-36`). An interactive caller passes
/// `interactive: true` and resolves the returned [`SecurityCheck::Pending`]
/// with the user's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum SecurityCheck {
    /// No dangerous settings, or none changed, or the session is
    /// non-interactive — legacy's `no_check_needed`.
    NoCheckNeeded,
    /// Dangerous settings changed and the session is interactive: show the
    /// dialog; the caller resolves the user's answer.
    Pending,
}

/// The interactive-aware decision: [`SecurityCheck::Pending`] only when the
/// change is dangerous, new, and someone is there to ask.
#[allow(dead_code)]
pub fn check_managed_settings_security(
    cached: Option<&Value>,
    new: Option<&Value>,
    interactive: bool,
) -> SecurityCheck {
    if interactive && security_check_required(cached, new) {
        SecurityCheck::Pending
    } else {
        SecurityCheck::NoCheckNeeded
    }
}

/// The half of the check that never needs a user: whether the change is
/// dangerous *and new* (`securityCheck.tsx:24-31`). A caller wires the
/// interactive dialog around this; `handleSecurityCheckResult`'s
/// `gracefulShutdownSync(1)` on rejection (`securityCheck.tsx:67-73`) stays
/// caller-side because it exits the process.
#[allow(dead_code)]
pub fn security_check_required(cached: Option<&Value>, new: Option<&Value>) -> bool {
    let Some(new) = new else {
        return false;
    };
    if !has_dangerous_settings(&extract_dangerous_settings(Some(new))) {
        return false;
    }
    has_dangerous_settings_changed(cached, Some(new))
}

// ---------------------------------------------------------------------------
// The load pipeline
// ---------------------------------------------------------------------------

/// What `fetchAndLoadRemoteManagedSettings` concluded (`index.ts:415-503`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)]
pub enum RemoteSettingsLoadOutcome {
    /// Ineligible, or failed with no cache: legacy returns null — continue
    /// without remote settings (fail open).
    None,
    /// Fetch failed but cached settings exist (`index.ts:432-442`).
    StaleCache(Value),
    /// 304 with cached settings (`index.ts:445-450`).
    CacheValid(Value),
    /// Fresh non-empty settings applied, session cache set, file rewritten
    /// (`index.ts:452-474`).
    Applied(Value),
    /// User rejected the security prompt — legacy returns the cached
    /// settings, or null without a cache (`index.ts:458-468`).
    Rejected(Option<Value>),
    /// Empty settings (204/404, or 304 with no cache): session cache emptied
    /// and the file deleted (`index.ts:476-491`).
    Cleared,
}

/// Legacy `fetchAndLoadRemoteManagedSettings` (`index.ts:415-503`) with the
/// seams threaded in: `cached` is what the sync cache read, `fetch` the
/// (retried) network call, `security_gate` the approval decision over
/// `(cached, new)`, `save`/`delete_file` the cache mutations.
///
/// The arms that differ from the policy service are pinned by tests:
/// - an **empty** success clears (does not fall back) even when a cache
///   exists — "This ensures stale settings don't persist when a user's
///   remote settings are removed" (`index.ts:476-478`);
/// - a security **rejection** returns the cached settings rather than
///   applying, and does not touch the file (`index.ts:458-468`);
/// - a 304 with no cache runs the empty arm (same
///   `result.settings === null && cachedSettings` guard shape as the policy
///   service), i.e. [`RemoteSettingsLoadOutcome::Cleared`].
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn fetch_and_load(
    eligible: bool,
    cached: Option<Value>,
    fetch: &dyn Fn(Option<String>) -> RemoteSettingsFetch,
    security_gate: &dyn Fn(Option<&Value>, &Value) -> bool,
    save: &dyn Fn(&Value) -> Result<(), std::io::Error>,
    delete_file: &dyn Fn() -> Result<bool, std::io::Error>,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
) -> RemoteSettingsLoadOutcome {
    if !eligible {
        return RemoteSettingsLoadOutcome::None;
    }

    let cached_checksum = cached.as_ref().map(compute_checksum_from_settings);
    let result = fetch_with_retry_seam(
        &cached_checksum,
        fetch,
        DEFAULT_MAX_RETRIES,
        delay_for,
        sleep,
    );

    let apply = |result: RemoteSettingsFetch, cached: Option<Value>| -> RemoteSettingsLoadOutcome {
        match result {
            RemoteSettingsFetch::NotModified => {
                // Legacy's guard needed `cachedSettings`; without one the
                // empty arm runs (`newSettings = result.settings || {}`).
                let _ = delete_file();
                RemoteSettingsLoadOutcome::Cleared
            }
            RemoteSettingsFetch::Empty => {
                let _ = delete_file();
                RemoteSettingsLoadOutcome::Cleared
            }
            RemoteSettingsFetch::Settings(new) => {
                let has_content = new.as_object().is_some_and(|object| !object.is_empty());
                if has_content {
                    if !security_gate(cached.as_ref(), &new) {
                        // "User rejected - don't apply settings, return
                        // cached or null" (`index.ts:462-468`).
                        return match cached {
                            Some(cached) => RemoteSettingsLoadOutcome::Rejected(Some(cached)),
                            None => RemoteSettingsLoadOutcome::Rejected(None),
                        };
                    }
                    let _ = save(&new);
                    RemoteSettingsLoadOutcome::Applied(new)
                } else {
                    let _ = delete_file();
                    RemoteSettingsLoadOutcome::Cleared
                }
            }
            RemoteSettingsFetch::Failed { .. } => unreachable!("failures are routed below"),
        }
    };

    match (cached, result) {
        (Some(cached), RemoteSettingsFetch::Failed { .. }) => {
            RemoteSettingsLoadOutcome::StaleCache(cached)
        }
        (None, RemoteSettingsFetch::Failed { .. }) => RemoteSettingsLoadOutcome::None,
        (Some(cached), RemoteSettingsFetch::NotModified) => {
            RemoteSettingsLoadOutcome::CacheValid(cached)
        }
        (cached, result) => apply(result, cached),
    }
}

fn fetch_with_retry_seam(
    cached_checksum: &Option<String>,
    fetch: &dyn Fn(Option<String>) -> RemoteSettingsFetch,
    max_retries: usize,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
) -> RemoteSettingsFetch {
    for attempt in 1..=max_retries + 1 {
        let result = fetch(cached_checksum.clone());
        match &result {
            RemoteSettingsFetch::NotModified
            | RemoteSettingsFetch::Settings(_)
            | RemoteSettingsFetch::Empty => return result,
            RemoteSettingsFetch::Failed {
                skip_retry: true, ..
            } => return result,
            RemoteSettingsFetch::Failed {
                skip_retry: false, ..
            } => {
                if attempt > max_retries {
                    return result;
                }
                sleep(delay_for(attempt));
            }
        }
    }
    unreachable!("the loop returns within max_retries + 1 attempts")
}

/// Legacy `fetchWithRetry` (`index.ts:209-242`) over the real
/// [`fetch_once`], same loop contract as
/// [`crate::policy_limits::fetch_with_retry`].
#[allow(dead_code)]
pub fn fetch_with_retry(
    request: &RemoteSettingsRequest,
    max_retries: usize,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
) -> RemoteSettingsFetch {
    fetch_with_retry_seam(
        &request.cached_checksum.clone(),
        &|_| fetch_once(request),
        max_retries,
        delay_for,
        sleep,
    )
}
