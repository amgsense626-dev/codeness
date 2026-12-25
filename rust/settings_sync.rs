//! User settings sync service — the `src/services/settingsSync/` port.
//!
//! Legacy: `index.ts` (581 L) + `types.ts` (67 L). Two entry points:
//!
//! * `uploadUserSettingsInBackground()` (`index.ts:60-111`) — interactive CLI
//!   only. Reads the local user settings / user memory / project-local pair,
//!   diffs them against the remote entries, and PUTs only the changed ones.
//! * `downloadUserSettings()` / `redownloadUserSettings()` (`index.ts:129-202`)
//!   — CCR only. GETs the remote document and writes the known keys to disk.
//!   The first call caches one promise; the redownload replaces it with a
//!   no-retry fetch so `/reload-plugins` sees mid-session pushes.
//!
//! Wire contract (`types.ts:16-33,61-67`): `GET`/`PUT`
//! `{BASE_API_URL}/api/claude_code/user_settings`; the GET envelope is
//! `{userId, version, lastModified, checksum, content:{entries}}`, a 404 means
//! "no settings yet", and the PUT body is `{entries}`. Entry keys are opaque
//! Codeness strings (`~/.codeness/settings.json`, `~/.codeness/CLAUDE.md`,
//! `projects/{id}/...`) and are preserved verbatim even though this port reads
//! and writes the Rust-native paths.
//!
//! ## Gate decision (measured, not invented)
//!
//! Both legacy entry points are behind statically-false build literals:
//! `feature('UPLOAD_USER_SETTINGS')` (`index.ts:63`) and
//! `feature('DOWNLOAD_USER_SETTINGS')` (`index.ts:160`). The tree's 87-literal
//! probe (`.tmp-vim-probe/feature-all-gates.json`) returns both **FALSE**, and
//! `docs/rust-rewrite/FEATURE_INVENTORY.md:902` records the §7 ruling. The
//! second legacy gate is a GrowthBook cached value
//! (`tengu_enable_settings_sync_push` / `tengu_strap_foyer`, default false).
//!
//! This build therefore keeps the same reachable state — no fetch, no write —
//! with two documented local stand-ins, one per direction:
//! `CODENESS_SETTINGS_SYNC_UPLOAD=1` and `CODENESS_SETTINGS_SYNC_DOWNLOAD=1`.
//! They have no legacy counterpart; they are the only way to open the ported
//! capability in this restored build. The default is **closed**, which is
//! exactly what the measured legacy literals say. `grep -r CODENESS_SETTINGS_SYNC
//! src/` is empty.
//!
//! ## Deliberate no-ops in this port
//!
//! * `markInternalWrite` / `resetSettingsCache` / `clearMemoryFileCaches`
//!   (`index.ts:519,571-576`) have no Rust equivalent: this CLI has no
//!   settings file watcher and no merged-settings cache (settings are re-read
//!   from disk), so [`apply_remote_entries`] reports the writes instead of
//!   firing hooks.
//! * `checkAndRefreshOAuthTokenIfNeeded()` (`index.ts:249,351`) is not called
//!   here; the shared auth/retry layer owns refresh. A 401 still maps to the
//!   legacy skip-retry auth verdict.
//! * The environment/file-descriptor OAuth token source is only partially
//!   represented: `CLAUDE_CODE_OAUTH_TOKEN` is honoured, the descriptor form
//!   is not (no descriptor transport in this crate).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;

/// Legacy `SETTINGS_SYNC_TIMEOUT_MS` (`index.ts:51`).
pub const SETTINGS_SYNC_TIMEOUT_MS: u64 = 10_000;
/// Legacy `DEFAULT_MAX_RETRIES` (`index.ts:52`).
pub const DEFAULT_MAX_RETRIES: usize = 3;
/// Legacy `MAX_FILE_SIZE_BYTES` (`index.ts:53`): the backend's per-file limit.
pub const MAX_FILE_SIZE_BYTES: usize = 500 * 1024;

/// `SYNC_KEYS.USER_SETTINGS` (`types.ts:62`). The strings are the wire
/// contract and must not be changed to the Rust home.
pub const USER_SETTINGS_KEY: &str = "~/.codeness/settings.json";
/// `SYNC_KEYS.USER_MEMORY` (`types.ts:63`).
pub const USER_MEMORY_KEY: &str = "~/.codeness/CLAUDE.md";

/// Local stand-in for `feature('UPLOAD_USER_SETTINGS')` + the GrowthBook
/// `tengu_enable_settings_sync_push` leg. Default false, as measured.
pub const UPLOAD_GATE_ENV: &str = "CODENESS_SETTINGS_SYNC_UPLOAD";
/// Local stand-in for `feature('DOWNLOAD_USER_SETTINGS')` + the GrowthBook
/// `tengu_strap_foyer` leg. Default false, as measured.
pub const DOWNLOAD_GATE_ENV: &str = "CODENESS_SETTINGS_SYNC_DOWNLOAD";

/// `SYNC_KEYS.projectSettings` (`types.ts:64-65`).
pub fn project_settings_key(project_id: &str) -> String {
    format!("projects/{project_id}/.codeness/settings.local.json")
}

/// `SYNC_KEYS.projectMemory` (`types.ts:66`).
pub fn project_memory_key(project_id: &str) -> String {
    format!("projects/{project_id}/CLAUDE.local.md")
}

/// The two direction gates, resolved from the environment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SettingsSyncGates {
    pub upload: bool,
    pub download: bool,
}

impl SettingsSyncGates {
    /// Production resolution: each `CODENESS_*` stand-in uses legacy
    /// `isEnvTruthy` semantics (only `1/true/yes/on`).
    pub fn from_env() -> Self {
        Self::resolve(|name| std::env::var(name).ok())
    }

    /// Testable resolution without process-global environment writes.
    pub fn resolve(read: impl Fn(&str) -> Option<String>) -> Self {
        let truthy =
            |name: &str| read(name).is_some_and(|value| crate::config::is_env_truthy(&value));
        Self {
            upload: truthy(UPLOAD_GATE_ENV),
            download: truthy(DOWNLOAD_GATE_ENV),
        }
    }
}

/// The eligibility inputs `isUsingOAuth` + `getIsInteractive` read
/// (`index.ts:60-74,157-169,212-221`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncEligibility {
    /// `getAPIProvider() === 'firstParty'`.
    pub api_provider_first_party: bool,
    /// `isFirstPartyAnthropicBaseUrl()`.
    pub base_url_first_party: bool,
    /// `getIsInteractive()` — upload only; download is CCR/headless.
    pub interactive: bool,
    /// `getClaudeAIOAuthTokens()?.accessToken`.
    pub oauth_access_token: Option<String>,
    /// `getClaudeAIOAuthTokens()?.scopes`.
    pub oauth_scopes: Vec<String>,
}

/// `isUsingOAuth` (`index.ts:212-221`): first-party provider *and* first-party
/// base URL *and* a non-empty bearer carrying `user:inference`. There is no
/// API-key fallback in this service — `getSettingsSyncAuthHeaders` only ever
/// builds a bearer (`index.ts:227-245`).
pub fn is_using_oauth(eligibility: &SyncEligibility) -> bool {
    if !eligibility.api_provider_first_party || !eligibility.base_url_first_party {
        return false;
    }
    let has_token = eligibility
        .oauth_access_token
        .as_deref()
        .is_some_and(|token| !token.trim().is_empty());
    has_token
        && eligibility
            .oauth_scopes
            .iter()
            .any(|scope| scope == crate::policy_limits::CLAUDE_AI_INFERENCE_SCOPE)
}

/// Upload eligibility: the direction gate (which folds the build literal and
/// the GrowthBook push flag), interactivity, and OAuth.
pub fn upload_eligible(direction_gate: bool, eligibility: &SyncEligibility) -> bool {
    direction_gate && eligibility.interactive && is_using_oauth(eligibility)
}

/// Download eligibility: the direction gate (build literal + `tengu_strap_foyer`)
/// and OAuth. Deliberately *not* interactive-gated: CCR is headless.
pub fn download_eligible(direction_gate: bool, eligibility: &SyncEligibility) -> bool {
    direction_gate && is_using_oauth(eligibility)
}

/// `getSettingsSyncEndpoint` (`index.ts:223-225`), with the base trimmed
/// exactly like legacy's template string (double slashes are preserved there,
/// but a resolved `BASE_API_URL` never has one; trimming is the safer local
/// contract).
pub fn endpoint(base_api_url: &str) -> String {
    format!(
        "{}/api/claude_code/user_settings",
        base_api_url.trim_end_matches('/')
    )
}

/// `getSettingsSyncAuthHeaders` (`index.ts:227-245`): bearer + OAuth beta, or
/// the legacy `'No OAuth token available'` failure `skipRetry` verdict.
pub fn auth_headers(access_token: Option<&str>) -> Result<Vec<(String, String)>, String> {
    match access_token.filter(|token| !token.trim().is_empty()) {
        Some(token) => Ok(vec![
            ("Authorization".to_owned(), format!("Bearer {token}")),
            (
                "anthropic-beta".to_owned(),
                crate::policy_limits::OAUTH_BETA_HEADER.to_owned(),
            ),
        ]),
        None => Err("No OAuth token available".to_owned()),
    }
}

/// `UserSyncData` (`types.ts:25-35`): the parsed GET envelope. Unknown keys are
/// ignored, matching Zod's default strip behaviour.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserSyncData {
    pub user_id: String,
    pub version: i64,
    pub last_modified: String,
    pub checksum: String,
    pub entries: BTreeMap<String, String>,
}

/// `SettingsSyncFetchResult` (`types.ts:40-46`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchResult {
    /// A parsed 200 envelope.
    Data(UserSyncData),
    /// 404: no settings exist yet.
    Empty,
    /// A failed attempt; `skip_retry` reproduces legacy's auth verdict.
    Failed { error: String, skip_retry: bool },
}

/// `SettingsSyncUploadResult` (`types.ts:51-56`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UploadResult {
    pub success: bool,
    pub checksum: Option<String>,
    pub last_modified: Option<String>,
    pub error: Option<String>,
}

impl UploadResult {
    fn failure(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            ..Self::default()
        }
    }
}

/// `UserSyncDataSchema().safeParse` (`types.ts:16-33`).
pub fn parse_user_sync_data(value: &Value) -> Result<UserSyncData, String> {
    let object = value.as_object().ok_or("envelope is not an object")?;
    let user_id = object
        .get("userId")
        .and_then(Value::as_str)
        .ok_or("userId missing")?
        .to_owned();
    let version = object
        .get("version")
        .and_then(Value::as_i64)
        .ok_or("version missing")?;
    let last_modified = object
        .get("lastModified")
        .and_then(Value::as_str)
        .ok_or("lastModified missing")?
        .to_owned();
    let checksum = object
        .get("checksum")
        .and_then(Value::as_str)
        .ok_or("checksum missing")?
        .to_owned();
    let content = object
        .get("content")
        .and_then(Value::as_object)
        .ok_or("content missing")?;
    let entries = content
        .get("entries")
        .and_then(Value::as_object)
        .ok_or("entries missing")?;
    let mut parsed = BTreeMap::new();
    for (key, value) in entries {
        let value = value
            .as_str()
            .ok_or_else(|| format!("entry {key} is not a string"))?;
        parsed.insert(key.clone(), value.to_owned());
    }
    Ok(UserSyncData {
        user_id,
        version,
        last_modified,
        checksum,
        entries: parsed,
    })
}

/// One GET/PUT request against the sync endpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsSyncRequest {
    /// `getOauthConfig().BASE_API_URL`.
    pub base_api_url: String,
    pub access_token: Option<String>,
    pub user_agent: String,
}

impl SettingsSyncRequest {
    fn url(&self) -> String {
        endpoint(&self.base_api_url)
    }

    fn headers(&self) -> Result<Vec<(String, String)>, String> {
        auth_headers(self.access_token.as_deref())
    }
}

/// The transport boundary: production sends through [`send_http`]; tests pass
/// a fake, and the loopback tests use [`send_http`] against a local listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Put,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// Transport verdict, shaped after the Axios classification legacy uses
/// (`classifyAxiosError`, `src/utils/errors.ts:213-237`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpOutcome {
    // Keep the raw bytes so invalid UTF-8 fails JSON parsing before any local writes.
    Response { status: u16, body: Vec<u8> },
    Timeout,
    Connect,
    Other(String),
}

const MAX_SETTINGS_SYNC_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Real blocking HTTP. `reqwest` mirrors the sibling
/// `remote_settings_sync`/`policy_limits` services.
pub fn send_http(request: &HttpRequest) -> HttpOutcome {
    use std::io::Read as _;

    let client = match reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(SETTINGS_SYNC_TIMEOUT_MS))
        .timeout(Duration::from_millis(SETTINGS_SYNC_TIMEOUT_MS))
        .build()
    {
        Ok(client) => client,
        Err(error) => return HttpOutcome::Other(error.to_string()),
    };
    let mut builder = match request.method {
        HttpMethod::Get => client.get(&request.url),
        HttpMethod::Put => client.put(&request.url),
    };
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    if let Some(body) = &request.body {
        builder = builder.body(body.clone());
    }
    match builder.send() {
        Ok(response) => {
            let status = response.status().as_u16();
            if response
                .content_length()
                .is_some_and(|length| length > MAX_SETTINGS_SYNC_BODY_BYTES as u64)
            {
                return HttpOutcome::Other(format!(
                    "settings sync response exceeds {MAX_SETTINGS_SYNC_BODY_BYTES} bytes"
                ));
            }
            let mut body = Vec::new();
            if let Err(error) = response
                .take(MAX_SETTINGS_SYNC_BODY_BYTES as u64 + 1)
                .read_to_end(&mut body)
            {
                return HttpOutcome::Other(error.to_string());
            }
            if body.len() > MAX_SETTINGS_SYNC_BODY_BYTES {
                return HttpOutcome::Other(format!(
                    "settings sync response exceeds {MAX_SETTINGS_SYNC_BODY_BYTES} bytes"
                ));
            }
            HttpOutcome::Response { status, body }
        }
        Err(error) if error.is_timeout() => HttpOutcome::Timeout,
        Err(error) if error.is_connect() => HttpOutcome::Connect,
        Err(error) => HttpOutcome::Other(error.to_string()),
    }
}

/// `fetchUserSettingsOnce` (`index.ts:247-313`) with the transport injected.
pub fn fetch_once(
    request: &SettingsSyncRequest,
    send: &dyn Fn(&HttpRequest) -> HttpOutcome,
) -> FetchResult {
    let headers = match request.headers() {
        Ok(headers) => headers,
        Err(error) => {
            return FetchResult::Failed {
                error,
                skip_retry: true,
            };
        }
    };
    let mut all_headers = headers;
    all_headers.push(("User-Agent".to_owned(), request.user_agent.clone()));
    let outcome = send(&HttpRequest {
        method: HttpMethod::Get,
        url: request.url(),
        headers: all_headers,
        body: None,
    });
    match outcome {
        HttpOutcome::Response { status: 404, .. } => FetchResult::Empty,
        HttpOutcome::Response { status: 200, body } => match serde_json::from_slice(&body) {
            Ok(value) => match parse_user_sync_data(&value) {
                Ok(data) => FetchResult::Data(data),
                Err(_) => FetchResult::Failed {
                    error: "Invalid settings sync response format".to_owned(),
                    skip_retry: false,
                },
            },
            Err(_) => FetchResult::Failed {
                error: "Invalid settings sync response format".to_owned(),
                skip_retry: false,
            },
        },
        HttpOutcome::Response {
            status: 401 | 403, ..
        } => FetchResult::Failed {
            error: "Not authorized for settings sync".to_owned(),
            skip_retry: true,
        },
        HttpOutcome::Response { status, .. } => FetchResult::Failed {
            error: format!("Request failed with status code {status}"),
            skip_retry: false,
        },
        HttpOutcome::Timeout => FetchResult::Failed {
            error: "Settings sync request timeout".to_owned(),
            skip_retry: false,
        },
        HttpOutcome::Connect => FetchResult::Failed {
            error: "Cannot connect to server".to_owned(),
            skip_retry: false,
        },
        HttpOutcome::Other(error) => FetchResult::Failed {
            error,
            skip_retry: false,
        },
    }
}

/// `fetchUserSettings` (`index.ts:315-345`): `maxRetries + 1` attempts; success
/// (including the 404-empty verdict) and `skipRetry` return immediately.
pub fn fetch_with_retry(
    max_retries: usize,
    fetch_once: &dyn Fn() -> FetchResult,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
) -> FetchResult {
    for attempt in 1..=max_retries + 1 {
        let result = fetch_once();
        match &result {
            FetchResult::Data(_) | FetchResult::Empty => return result,
            FetchResult::Failed {
                skip_retry: true, ..
            } => return result,
            FetchResult::Failed {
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

/// `uploadUserSettings` (`index.ts:347-392`) with the transport injected.
pub fn upload_once(
    request: &SettingsSyncRequest,
    entries: &BTreeMap<String, String>,
    send: &dyn Fn(&HttpRequest) -> HttpOutcome,
) -> UploadResult {
    let headers = match request.headers() {
        Ok(headers) => headers,
        Err(error) => return UploadResult::failure(error),
    };
    let mut all_headers = headers;
    all_headers.push(("User-Agent".to_owned(), request.user_agent.clone()));
    all_headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    let body = serde_json::json!({ "entries": entries }).to_string();
    match send(&HttpRequest {
        method: HttpMethod::Put,
        url: request.url(),
        headers: all_headers,
        body: Some(body),
    }) {
        HttpOutcome::Response {
            status: 200..=299,
            body,
        } => {
            let parsed = serde_json::from_slice::<Value>(&body).ok();
            UploadResult {
                success: true,
                checksum: parsed
                    .as_ref()
                    .and_then(|value| value.get("checksum"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                last_modified: parsed
                    .as_ref()
                    .and_then(|value| value.get("lastModified"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                error: None,
            }
        }
        HttpOutcome::Response { status, .. } => {
            UploadResult::failure(format!("Request failed with status code {status}"))
        }
        HttpOutcome::Timeout => UploadResult::failure("Settings sync request timeout"),
        HttpOutcome::Connect => UploadResult::failure("Cannot connect to server"),
        HttpOutcome::Other(error) => UploadResult::failure(error),
    }
}

/// The local files the service reads and writes. The paths are the Rust-native
/// chain targets; the wire keys stay legacy's opaque strings.
#[derive(Clone, Debug)]
pub struct SyncPaths {
    pub user_settings: PathBuf,
    pub user_memory: PathBuf,
    pub local_settings: PathBuf,
    pub local_memory: PathBuf,
}

impl SyncPaths {
    /// Map a resolved settings-path set onto the four files.
    pub fn from_settings_paths(paths: &crate::config::SettingsPaths) -> Self {
        Self {
            user_settings: paths.user_settings_file(),
            user_memory: paths.memory_path(crate::config::MemoryType::User),
            local_settings: paths
                .project_settings_file(crate::config::SettingSource::Local)
                .expect("the local settings source is always project-relative"),
            local_memory: paths.memory_path(crate::config::MemoryType::Local),
        }
    }
}

/// `tryReadFileForSync` (`index.ts:398-416`): missing, over 500 KB, empty, or
/// whitespace-only files contribute no entry. `readFile('utf8')` in Node
/// replaces invalid bytes; `from_utf8_lossy` matches that instead of failing
/// the whole sync.
pub fn try_read_file_for_sync(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let bytes = read_sync_file_bytes(file, metadata.len(), MAX_FILE_SIZE_BYTES)?;
    let content = String::from_utf8_lossy(&bytes).into_owned();
    // A replacement character can take more bytes than the invalid input.
    if exceeds_size_limit(&content) || content.trim().is_empty() {
        return None;
    }
    Some(content)
}

/// Read from the same opened file handle used for the metadata precheck. The
/// extra byte detects replacement/growth after metadata was observed without
/// allowing an over-limit document to be fully allocated.
fn read_sync_file_bytes(
    mut reader: impl Read,
    metadata_len: u64,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let max_bytes_u64 = u64::try_from(max_bytes).ok()?;
    if metadata_len > max_bytes_u64 {
        return None;
    }
    let capacity = usize::try_from(metadata_len).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    reader
        .by_ref()
        .take(max_bytes_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > max_bytes {
        return None;
    }
    Some(bytes)
}

#[cfg(test)]
mod bounded_sync_file_read_tests {
    use super::{MAX_FILE_SIZE_BYTES, read_sync_file_bytes, try_read_file_for_sync};
    use std::io::{self, Cursor, Read};

    struct CountingReader {
        remaining: usize,
        bytes_read: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(buffer.len());
            buffer[..count].fill(b'x');
            self.remaining -= count;
            self.bytes_read += count;
            Ok(count)
        }
    }

    #[test]
    fn reader_accepts_exact_limit_and_rejects_metadata_or_read_growth_over_limit() {
        assert_eq!(
            read_sync_file_bytes(Cursor::new(b"four"), 4, 4).unwrap(),
            b"four"
        );
        assert!(read_sync_file_bytes(Cursor::new(b"large"), 5, 4).is_none());
        assert!(read_sync_file_bytes(Cursor::new(b"large"), 4, 4).is_none());
    }

    #[test]
    fn reader_rejects_oversized_metadata_without_reading() {
        struct NoRead;
        impl Read for NoRead {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                panic!("oversized metadata must reject before reading");
            }
        }
        assert!(read_sync_file_bytes(NoRead, 5, 4).is_none());
    }

    #[test]
    fn reader_stops_after_one_growth_sentinel_byte() {
        let mut reader = CountingReader {
            remaining: 100,
            bytes_read: 0,
        };
        assert!(read_sync_file_bytes(&mut reader, 1, 16).is_none());
        assert_eq!(reader.bytes_read, 17);
    }

    #[test]
    fn path_reader_preserves_missing_blank_and_oversized_fallbacks() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing-settings.json");
        assert!(try_read_file_for_sync(&missing).is_none());
        let blank = directory.path().join("blank-settings.json");
        std::fs::write(&blank, b" \n\t").unwrap();
        assert!(try_read_file_for_sync(&blank).is_none());
        let oversized = directory.path().join("oversized-settings.json");
        let file = std::fs::File::create(&oversized).unwrap();
        file.set_len(MAX_FILE_SIZE_BYTES as u64 + 1).unwrap();
        assert!(try_read_file_for_sync(&oversized).is_none());
        assert_eq!(
            std::fs::metadata(&oversized).unwrap().len(),
            MAX_FILE_SIZE_BYTES as u64 + 1
        );
    }

    #[test]
    fn path_reader_keeps_node_lossy_utf8_decoding() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lossy-settings.json");
        std::fs::write(&path, [b'a', 0xff, b'b']).unwrap();
        assert_eq!(try_read_file_for_sync(&path).as_deref(), Some("a\u{fffd}b"));
    }
}

/// `buildEntriesFromLocalFiles` (`index.ts:418-459`). Project keys exist only
/// when a git remote hash was found.
pub fn build_local_entries(
    paths: &SyncPaths,
    project_id: Option<&str>,
) -> BTreeMap<String, String> {
    let mut entries = BTreeMap::new();
    if let Some(content) = try_read_file_for_sync(&paths.user_settings) {
        entries.insert(USER_SETTINGS_KEY.to_owned(), content);
    }
    if let Some(content) = try_read_file_for_sync(&paths.user_memory) {
        entries.insert(USER_MEMORY_KEY.to_owned(), content);
    }
    if let Some(project_id) = project_id {
        if let Some(content) = try_read_file_for_sync(&paths.local_settings) {
            entries.insert(project_settings_key(project_id), content);
        }
        if let Some(content) = try_read_file_for_sync(&paths.local_memory) {
            entries.insert(project_memory_key(project_id), content);
        }
    }
    entries
}

/// The `pickBy` diff (`index.ts:87-90`): a local entry is uploaded only when
/// the remote value is not *strictly* equal. Remote-only entries are ignored;
/// this service never deletes.
pub fn changed_entries(
    local: &BTreeMap<String, String>,
    remote: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    local
        .iter()
        .filter(|(key, value)| remote.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// What [`apply_remote_entries`] wrote. The boolean flags mirror the two cache
/// invalidation legs legacy arms (`settingsWritten` / `memoryWritten`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyReport {
    pub applied_count: usize,
    pub settings_written: bool,
    pub memory_written: bool,
    pub written: Vec<PathBuf>,
    /// Errors from attempted writes. Skipped or unmatched entries are not
    /// failures, preserving the legacy no-op behavior.
    pub write_errors: Vec<String>,
}

/// `writeFileForSync` (`index.ts:461-478`): create parents, write UTF-8, and
/// report failure instead of propagating it.
fn write_file_for_sync(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    // A remote entry is a whole-file payload, not a patch: preserve its exact
    // bytes while serializing the atomic replacement with settings editors.
    crate::config::write_text_atomically_under_resolved_document_lock(path, content.as_bytes())
        .map_err(|error| error.to_string())
}

fn exceeds_size_limit(content: &str) -> bool {
    content.len() > MAX_FILE_SIZE_BYTES
}

/// `applyRemoteEntriesToLocal` (`index.ts:480-581`). Only the four known keys
/// are honoured; project keys require a matching `project_id`; the 500 KB
/// ceiling is defence in depth. Empty strings are skipped (`if (content)`
/// truthiness), whitespace-only strings are not.
pub fn apply_remote_entries(
    paths: &SyncPaths,
    entries: &BTreeMap<String, String>,
    project_id: Option<&str>,
) -> ApplyReport {
    let mut report = ApplyReport::default();
    let apply = |content: &str, path: &Path, is_memory: bool, report: &mut ApplyReport| {
        if content.is_empty() || exceeds_size_limit(content) {
            return;
        }
        match write_file_for_sync(path, content) {
            Ok(()) => {
                report.applied_count += 1;
                report.written.push(path.to_path_buf());
                if is_memory {
                    report.memory_written = true;
                } else {
                    report.settings_written = true;
                }
            }
            Err(error) => report.write_errors.push(error),
        }
    };

    if let Some(content) = entries.get(USER_SETTINGS_KEY) {
        apply(content, &paths.user_settings, false, &mut report);
    }
    if let Some(content) = entries.get(USER_MEMORY_KEY) {
        apply(content, &paths.user_memory, true, &mut report);
    }
    if let Some(project_id) = project_id {
        if let Some(content) = entries.get(&project_settings_key(project_id)) {
            apply(content, &paths.local_settings, false, &mut report);
        }
        if let Some(content) = entries.get(&project_memory_key(project_id)) {
            apply(content, &paths.local_memory, true, &mut report);
        }
    }
    report
}

/// What one upload run concluded (`index.ts:60-111`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadOutcome {
    SkippedIneligible,
    FetchFailed {
        error: String,
    },
    NoChanges,
    Uploaded {
        entry_count: usize,
        checksum: Option<String>,
        last_modified: Option<String>,
    },
    UploadFailed {
        entry_count: usize,
        error: String,
    },
}

/// `uploadUserSettingsInBackground`'s body (`index.ts:60-111`) with every
/// external dependency injected:
///
/// `eligible` folds the direction gate, interactivity and OAuth; `fetch` is the
/// (possibly retried) GET; `upload` is the PUT.
pub fn upload_with(
    eligible: bool,
    fetch: &dyn Fn() -> FetchResult,
    paths: &SyncPaths,
    project_id: Option<&str>,
    upload: &dyn Fn(&BTreeMap<String, String>) -> UploadResult,
) -> UploadOutcome {
    if !eligible {
        return UploadOutcome::SkippedIneligible;
    }
    let remote = match fetch() {
        FetchResult::Data(data) => data.entries,
        FetchResult::Empty => BTreeMap::new(),
        FetchResult::Failed { error, .. } => return UploadOutcome::FetchFailed { error },
    };
    let local = build_local_entries(paths, project_id);
    let changed = changed_entries(&local, &remote);
    if changed.is_empty() {
        return UploadOutcome::NoChanges;
    }
    let result = upload(&changed);
    if result.success {
        UploadOutcome::Uploaded {
            entry_count: changed.len(),
            checksum: result.checksum,
            last_modified: result.last_modified,
        }
    } else {
        UploadOutcome::UploadFailed {
            entry_count: changed.len(),
            error: result.error.unwrap_or_else(|| "Unknown error".to_owned()),
        }
    }
}

/// What one download run concluded (`index.ts:157-202`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadOutcome {
    Skipped,
    FetchFailed {
        error: String,
    },
    Empty,
    /// The fetch succeeded and all attempted writes succeeded. Legacy returns
    /// `true` even when no key matched (`index.ts:191-193`).
    Applied(ApplyReport),
    /// At least one eligible entry was attempted but its file write failed.
    ApplyFailed(ApplyReport),
}

impl DownloadOutcome {
    /// Legacy's `doDownloadUserSettings` boolean.
    pub fn applied(&self) -> bool {
        matches!(self, DownloadOutcome::Applied(_))
    }
}

/// `doDownloadUserSettings`'s body (`index.ts:157-202`) with the transport,
/// retry policy and filesystem injected.
#[allow(clippy::too_many_arguments)]
pub fn download_with(
    eligible: bool,
    max_retries: usize,
    fetch_once: &dyn Fn() -> FetchResult,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
    paths: &SyncPaths,
    project_id: Option<&str>,
) -> DownloadOutcome {
    if !eligible {
        return DownloadOutcome::Skipped;
    }
    let result = fetch_with_retry(max_retries, fetch_once, delay_for, sleep);
    match result {
        FetchResult::Failed { error, .. } => DownloadOutcome::FetchFailed { error },
        FetchResult::Empty => DownloadOutcome::Empty,
        FetchResult::Data(data) => {
            let report = apply_remote_entries(paths, &data.entries, project_id);
            if report.write_errors.is_empty() {
                DownloadOutcome::Applied(report)
            } else {
                DownloadOutcome::ApplyFailed(report)
            }
        }
    }
}

/// The module-level `downloadPromise` (`index.ts:113-155`), modelled as a
/// one-shot per generation. [`download`](Self::download) joins the existing
/// generation; [`redownload`](Self::redownload) installs a fresh one.
#[derive(Default)]
pub struct DownloadCache {
    promise: Mutex<Option<Arc<OnceLock<bool>>>>,
}

impl DownloadCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn download(&self, run: impl FnOnce() -> bool) -> bool {
        let promise = {
            let mut guard = self
                .promise
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .get_or_insert_with(|| Arc::new(OnceLock::new()))
                .clone()
        };
        *promise.get_or_init(run)
    }

    pub fn redownload(&self, run: impl FnOnce() -> bool) -> bool {
        let promise = Arc::new(OnceLock::new());
        {
            let mut guard = self
                .promise
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = Some(promise.clone());
        }
        *promise.get_or_init(run)
    }

    /// Legacy `_resetDownloadPromiseForTesting` (`index.ts:117-120`).
    #[allow(dead_code)]
    pub fn reset(&self) {
        let mut guard = self
            .promise
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }
}

/// The process-wide cached download promise.
static DOWNLOAD_CACHE: OnceLock<DownloadCache> = OnceLock::new();

fn download_cache() -> &'static DownloadCache {
    DOWNLOAD_CACHE.get_or_init(DownloadCache::new)
}

/// Legacy `downloadUserSettings` (`index.ts:129-135`): the first call starts
/// the fetch, later calls join it.
pub fn download_user_settings() -> bool {
    download_cache().download(|| process_download(DEFAULT_MAX_RETRIES))
}

/// Legacy `redownloadUserSettings` (`index.ts:137-155`): replace the cached
/// generation and fetch with **no** retries (user-initiated, fail-open).
pub fn redownload_user_settings() -> bool {
    download_cache().redownload(|| process_download(0))
}

/// Legacy `_resetDownloadPromiseForTesting` (`index.ts:117-120`).
#[allow(dead_code)]
pub fn reset_download_promise_for_testing() {
    download_cache().reset();
}

/// The production upload entry point. Callers spawn it, as legacy's `void
/// import(...).then(...)` does (`src/main.tsx:969-971`).
pub fn upload_user_settings_in_background(interactive: bool) {
    let gates = SettingsSyncGates::from_env();
    if !gates.upload || !interactive {
        return;
    }
    let Some(context) = process_context(interactive) else {
        return;
    };
    let fetch = || {
        fetch_with_retry(
            DEFAULT_MAX_RETRIES,
            &|| fetch_once(&context.request, &send_http),
            &default_delay,
            &std::thread::sleep,
        )
    };
    let upload =
        |entries: &BTreeMap<String, String>| upload_once(&context.request, entries, &send_http);
    let _ = upload_with(
        upload_eligible(gates.upload, &context.eligibility),
        &fetch,
        &context.paths,
        context.project_id.as_deref(),
        &upload,
    );
}

fn process_download(max_retries: usize) -> bool {
    let gates = SettingsSyncGates::from_env();
    if !gates.download {
        return false;
    }
    let Some(context) = process_context(false) else {
        return false;
    };
    let outcome = download_with(
        download_eligible(gates.download, &context.eligibility),
        max_retries,
        &|| fetch_once(&context.request, &send_http),
        &default_delay,
        &std::thread::sleep,
        &context.paths,
        context.project_id.as_deref(),
    );
    outcome.applied()
}

struct ProcessContext {
    request: SettingsSyncRequest,
    eligibility: SyncEligibility,
    paths: SyncPaths,
    project_id: Option<String>,
}

/// Resolve credentials, provider facts and paths for one production run. Every
/// failure is a fail-open `None`, matching the service's catch-all arms.
fn process_context(interactive: bool) -> Option<ProcessContext> {
    let config_dir = crate::auth::config_dir().ok()?;
    let (access_token, scopes) = crate::auth::settings_sync_oauth_tokens(&config_dir)?;
    let base_api_url = crate::auth::configured_api_base_url().ok()?;
    let paths = crate::config::SettingsPaths::resolve().ok()?;
    let project_id = repo_remote_hash(&paths.cwd);
    Some(ProcessContext {
        eligibility: SyncEligibility {
            api_provider_first_party: process_provider_is_first_party(),
            base_url_first_party: process_base_url_is_first_party(&base_api_url),
            interactive,
            oauth_access_token: Some(access_token.clone()),
            oauth_scopes: scopes,
        },
        request: SettingsSyncRequest {
            base_api_url,
            access_token: Some(access_token),
            user_agent: crate::policy_limits::claude_code_user_agent(),
        },
        paths: SyncPaths::from_settings_paths(&paths),
        project_id,
    })
}

/// `getAPIProvider() === 'firstParty'`: none of the three third-party provider
/// flags is on. Native provider *selection* is not re-read here; a selected
/// non-Anthropic wire with an otherwise first-party base is the one documented
/// approximation (the direction gate is closed by default).
fn process_provider_is_first_party() -> bool {
    ![
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .iter()
    .any(|name| std::env::var(name).is_ok_and(|value| crate::config::is_env_truthy(&value)))
}

/// `isFirstPartyAnthropicBaseUrl()` over the resolved OAuth API base.
fn process_base_url_is_first_party(base_api_url: &str) -> bool {
    reqwest::Url::parse(base_api_url)
        .map(|url| crate::api::is_first_party_base_url(&url))
        .unwrap_or(false)
}

fn default_delay(attempt: usize) -> Duration {
    Duration::from_millis(
        crate::retry::get_retry_delay(attempt, None, crate::retry::DEFAULT_MAX_DELAY_MS, 0.0).max(0)
            as u64,
    )
}

/// `getRepoRemoteHash` (`src/utils/git.ts:329-338`) over
/// `git config --get remote.origin.url`, which also works from a linked
/// worktree (git resolves the common dir). The hash is the first 16 hex chars
/// of SHA-256 over the normalized URL.
pub fn repo_remote_hash(cwd: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&output.stdout);
    let normalized = normalize_git_remote_url(&url)?;
    Some(crate::policy_limits::hex_sha256(normalized.as_bytes())[..16].to_owned())
}

/// `normalizeGitRemoteUrl` (`src/utils/git.ts:283-327`). Kept byte-for-byte on
/// the remote forms that matter here; the local CCR proxy form is included
/// because it is what a remote session sees.
pub fn normalize_git_remote_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("git@")
        && let Some((host, path)) = rest.split_once(':')
    {
        let path = path.strip_suffix(".git").unwrap_or(path);
        return Some(format!("{host}/{path}").to_ascii_lowercase());
    }
    for scheme in ["https://", "http://", "ssh://"] {
        if let Some(rest) = trimmed.strip_prefix(scheme) {
            let (authority, path) = rest.split_once('/')?;
            let host = authority.rsplit('@').next().unwrap_or(authority);
            let path = path.strip_suffix(".git").unwrap_or(path);
            // Legacy parses with `new URL`, whose `hostname` excludes the
            // port (`isLocalHost(host)` compares hostnames).
            let hostname = if let Some(end) = host.find("]:") {
                &host[..end + 1]
            } else if host.starts_with('[') {
                host
            } else {
                host.split(':').next().unwrap_or(host)
            };
            let local_host = matches!(hostname, "127.0.0.1" | "localhost" | "[::1]");
            if local_host && let Some(proxy_path) = path.strip_prefix("git/") {
                let segments: Vec<&str> = proxy_path.split('/').collect();
                if segments.len() >= 3 && segments[0].contains('.') {
                    return Some(proxy_path.to_ascii_lowercase());
                }
                if segments.len() == 2 {
                    return Some(format!("github.com/{proxy_path}").to_ascii_lowercase());
                }
            }
            return Some(format!("{host}/{path}").to_ascii_lowercase());
        }
    }
    None
}

#[cfg(test)]
mod sync_encoding_tests {
    use super::*;
    use std::fs;

    fn paths(root: &Path) -> SyncPaths {
        SyncPaths {
            user_settings: root.join("settings.json"),
            user_memory: root.join("CLAUDE.md"),
            local_settings: root.join("settings.local.json"),
            local_memory: root.join("CLAUDE.local.md"),
        }
    }

    #[test]
    fn malformed_utf8_download_preserves_local_entries_until_a_valid_retry() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        fs::write(&paths.user_memory, b"local").unwrap();
        let request = SettingsSyncRequest {
            access_token: Some("synthetic".into()),
            ..SettingsSyncRequest::default()
        };
        let mut bytes = serde_json::to_vec(&serde_json::json!({
            "userId": "test", "version": 1, "lastModified": "now", "checksum": "abc",
            "content": {"entries": {USER_MEMORY_KEY: "remote!"}}
        }))
        .unwrap();
        let index = bytes.iter().position(|byte| *byte == b'!').unwrap();
        let download = |body: &[u8]| {
            let send = |_: &HttpRequest| HttpOutcome::Response {
                status: 200,
                body: body.to_vec(),
            };
            download_with(
                true,
                0,
                &|| fetch_once(&request, &send),
                &|_| Duration::ZERO,
                &|_| unreachable!(),
                &paths,
                None,
            )
        };

        bytes[index] = 0xff;
        let outcome = download(&bytes);
        assert_eq!(fs::read(&paths.user_memory).unwrap(), b"local");
        assert!(matches!(outcome, DownloadOutcome::FetchFailed { .. }));

        bytes[index] = b'!';
        assert!(download(&bytes).applied());
        assert_eq!(fs::read(&paths.user_memory).unwrap(), b"remote!");
    }

    #[test]
    fn upload_checks_the_decoded_byte_limit_per_entry() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        fs::write(&paths.user_settings, b"{}").unwrap();
        let mut bytes = vec![b'x'; MAX_FILE_SIZE_BYTES - 2];
        bytes[0] = 0xff; // One invalid byte expands to a three-byte replacement character.
        fs::write(&paths.user_memory, &bytes).unwrap();
        let entries = build_local_entries(&paths, None);
        assert_eq!(entries[USER_MEMORY_KEY].len(), MAX_FILE_SIZE_BYTES);

        bytes.push(b'x');
        fs::write(&paths.user_memory, bytes).unwrap();
        let entries = build_local_entries(&paths, None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[USER_SETTINGS_KEY], "{}");
    }
}

#[cfg(test)]
#[path = "../tests/settings_sync_regressions.rs"]
mod tests;
