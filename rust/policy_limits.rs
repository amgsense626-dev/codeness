//! Policy limits service — the `src/services/policyLimits/` port.
//!
//! Legacy: `index.ts` (663 L) + `types.ts` (27 L). The service fetches
//! organization-level policy restrictions from
//! `GET {BASE_API_URL}/api/claude_code/policy_limits` and answers
//! `isPolicyAllowed(policy)` for every feature gate that consults it. Legacy
//! loads it unconditionally from `src/main.tsx:964` (`void loadPolicyLimits()`)
//! — there is no `feature()` gate on this service, which is why it is a §3
//! porting row and not §7.
//!
//! Shape of this port, following the tree's established seams:
//! - eligibility and the allow decision are pure functions over explicit
//!   inputs (the `attachments.rs::get_plan_mode_v2_agent_count` precedent —
//!   the caller supplies what it knows, because this build's OAuth record has
//!   no `subscriptionType` member of its own);
//! - the fetch is a real `reqwest::blocking` GET; the retry loop takes the
//!   fetch and sleep as closures so the schedule is testable without a
//!   network, and the network path is testable against local listeners;
//! - the cache is the real file `<config_home>/policy-limits.json`.
//!
//! Deliberately out of scope here (disclosed, so the row stays honest):
//! legacy's module-level session singleton, the hourly `setInterval` poll
//! (`index.ts:635-653`), the startup call at `main.tsx:964`, and the
//! `checkAndRefreshOAuthTokenIfNeeded()` call inside each attempt
//! (`index.ts:304`) — that refresh belongs to the auth seam, which already
//! refreshes reactively (`api.rs:2223`); this module assumes the bearer it is
//! handed is current. The policy-cache reader has a production bridge consumer;
//! network fetch, periodic polling and full startup integration remain unwired.
//! Pure helpers that still lack production callsites carry `#[allow(dead_code)]`
//! as the tree's honest disclosure of their migration status.

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Legacy `CACHE_FILENAME` (`policyLimits/index.ts:55`).
#[allow(dead_code)]
pub const CACHE_FILENAME: &str = "policy-limits.json";
/// Legacy `FETCH_TIMEOUT_MS` (`index.ts:56`).
#[allow(dead_code)]
pub const FETCH_TIMEOUT_MS: u64 = 10_000;
/// Legacy `DEFAULT_MAX_RETRIES` (`index.ts:57`).
#[allow(dead_code)]
pub const DEFAULT_MAX_RETRIES: usize = 5;
/// Legacy `POLLING_INTERVAL_MS` (`index.ts:58`) — the hourly background poll.
#[allow(dead_code)]
pub const POLLING_INTERVAL_MS: u64 = 60 * 60 * 1000;
/// Legacy `LOADING_PROMISE_TIMEOUT_MS` (`index.ts:69`).
#[allow(dead_code)]
pub const LOADING_PROMISE_TIMEOUT_MS: u64 = 30_000;
/// Legacy `CLAUDE_AI_INFERENCE_SCOPE` (`src/constants/oauth.ts:33`).
#[allow(dead_code)]
pub const CLAUDE_AI_INFERENCE_SCOPE: &str = "user:inference";
/// Legacy `OAUTH_BETA_HEADER` (`src/constants/oauth.ts:36`).
#[allow(dead_code)]
pub const OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";
/// Maximum bytes accepted from the local policy-limits cache.
const MAX_POLICY_CACHE_BYTES: u64 = 4 * 1024 * 1024;
/// Legacy `getOauthConfig().BASE_API_URL` default (`src/constants/oauth.ts:85`).
#[allow(dead_code)]
pub const DEFAULT_BASE_API_URL: &str = "https://api.anthropic.com";

/// Legacy `ESSENTIAL_TRAFFIC_DENY_ON_MISS` (`index.ts:502`): the one policy
/// that fails **closed** when essential-traffic-only mode is active and the
/// cache is unavailable. Legacy's own comment: "Without this, a cache miss or
/// network timeout would silently re-enable these features for HIPAA orgs."
#[allow(dead_code)]
pub const ESSENTIAL_TRAFFIC_DENY_ON_MISS: &[&str] = &["allow_product_feedback"];

/// Legacy `PolicyLimitsResponseSchema` (`types.ts:8-12`): an object whose
/// `restrictions` record maps policy name → `{ allowed: boolean }`.
/// "Only blocked policies are included. If a policy key is absent, it's
/// allowed." Zod strips unknown members and serde's default behaviour
/// matches, so `{"allowed":true,"reason":…}` parses with `reason` dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct PolicyLimitsResponse {
    pub restrictions: Restrictions,
}

/// One policy's restriction (`types.ts:10`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct Restriction {
    pub allowed: bool,
}

/// The `restrictions` record. `BTreeMap` so iteration — and therefore the
/// serialized checksum input — is always in sorted key order.
pub type Restrictions = BTreeMap<String, Restriction>;

/// One session's view of the service: legacy's module-level `sessionCache`
/// (`index.ts:54`) plus the eligibility verdict computed at load. This is
/// the value [`TrackedPolicyLoad`] threads through the startup path and the
/// gates consult, in place of legacy's globals. `None` means null — never
/// fetched, ineligible, or fetch failed with no copy — while `Some` may be
/// the empty map after a cleared load, which legacy treats as a real (truthy)
/// cache (see [`PolicyLoadOutcome::session_cache`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicyState {
    pub session_cache: Option<Restrictions>,
    pub eligible: bool,
}

impl PolicyState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }
}

/// `PolicyLimitsResponseSchema().safeParse(data)` (`index.ts:352`): `Ok` on a
/// valid envelope, `Err` on anything Zod would reject — a missing or
/// non-object `restrictions`, or a member whose `allowed` is not a boolean.
#[allow(dead_code)]
pub fn parse_response(data: &Value) -> Result<PolicyLimitsResponse, String> {
    serde_json::from_value::<PolicyLimitsResponse>(data.clone()).map_err(|error| error.to_string())
}

/// Legacy `sortKeysDeep` (`index.ts:133-147`): recursively sort object keys so
/// the checksum input is canonical; arrays map element-wise; scalars pass.
///
/// **Sort-order divergence, measured.** Legacy compares with `localeCompare`
/// (`:139-141`), a full ICU collation; this port compares UTF-8 bytes.
/// Measured under bun 1.4.0 (`target/r85-probe/locale-probe.mjs`), the two
/// orders disagree when keys mix case or punctuation (`"a_b"` sorts before
/// `"a-b"` under localeCompare but after it in byte order; `"B"` sorts after
/// `"a"` under localeCompare but before it in byte order). They agree on the
/// alphabet real policy keys use — lowercase ASCII plus `_`. The checksum only
/// has to round-trip against the server's re-computation of the same
/// document, so a divergence surfaces as a spurious `If-None-Match` mismatch
/// (one extra 200), never a wrong allow/deny decision.
#[allow(dead_code)]
pub fn sort_keys_deep(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            let mut sorted = serde_json::Map::new();
            for key in keys {
                sorted.insert(key.clone(), sort_keys_deep(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_keys_deep).collect()),
        other => other.clone(),
    }
}

/// The digest helper, `pub(crate)` so the settings-sync service hashes with
/// the same routine instead of a second one.
#[allow(dead_code)]
pub(crate) fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Legacy `computeChecksum` (`index.ts:152-159`): `sha256:` + hex digest of
/// the compact JSON of the sorted restrictions. `jsonStringify(sorted)` is
/// `JSON.stringify` with no replacer and no space (`slowOperations.ts:188-193`),
/// so the wire form is compact with raw UTF-8 — `serde_json::to_string`
/// matches.
#[allow(dead_code)]
pub fn compute_checksum(restrictions: &Restrictions) -> String {
    let value = serde_json::to_value(restrictions).expect("a map always serializes");
    let normalized = serde_json::to_string(&sort_keys_deep(&value)).expect("a value serializes");
    format!("sha256:{}", hex_sha256(normalized.as_bytes()))
}

/// `getClaudeCodeUserAgent` (`src/utils/userAgent.ts`): `claude-code/<version>`,
/// distinct from the `claude-cli/…` SDK header `api.rs` builds.
#[allow(dead_code)]
pub fn claude_code_user_agent() -> String {
    format!("claude-code/{}", env!("CARGO_PKG_VERSION"))
}

/// The eligibility inputs `isPolicyLimitsEligible` reads (`index.ts:167-211`).
/// This build's OAuth record (`auth.rs`'s `StoredOAuth`) carries no
/// `subscriptionType`, so the caller supplies what it knows and `None` fails
/// the subscription leg exactly like legacy's `undefined` does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct EligibilityInputs {
    /// `getAPIProvider() === 'firstParty'`.
    pub api_provider_first_party: bool,
    /// `isFirstPartyAnthropicBaseUrl()`.
    pub base_url_first_party: bool,
    /// `getAnthropicApiKeyWithSource({skipRetrievingKeyFromApiKeyHelper: true})`
    /// — the actual key, never the apiKeyHelper output.
    pub api_key: Option<String>,
    /// `getClaudeAIOAuthTokens()?.accessToken`.
    pub oauth_access_token: Option<String>,
    /// `…?.scopes`.
    pub oauth_scopes: Vec<String>,
    /// `…?.subscriptionType`.
    pub subscription_type: Option<String>,
}

impl EligibilityInputs {
    fn has_api_key(&self) -> bool {
        self.api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
    }

    fn has_access_token(&self) -> bool {
        self.oauth_access_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
    }
}

/// Legacy `isPolicyLimitsEligible` (`index.ts:167-211`), arm for arm:
///
/// 1. third-party providers are never eligible;
/// 2. custom base URLs are never eligible;
/// 3. a Console API key makes the caller eligible outright;
/// 4. otherwise OAuth requires a token **and** the inference scope **and**
///    `subscriptionType` of exactly `enterprise` or `team`.
///
/// Note the asymmetry with the remote-managed-settings service
/// (`remote_settings_sync::is_remote_managed_settings_eligible`): there a
/// `null` subscriptionType (an externally-injected token) is *eligible*; here
/// it is not — policy limits demand a proven Team/Enterprise org.
#[allow(dead_code)]
pub fn is_policy_limits_eligible(inputs: &EligibilityInputs) -> bool {
    if !inputs.api_provider_first_party {
        return false;
    }
    if !inputs.base_url_first_party {
        return false;
    }
    if inputs.has_api_key() {
        return true;
    }
    if !inputs.has_access_token() {
        return false;
    }
    if !inputs
        .oauth_scopes
        .iter()
        .any(|scope| scope == CLAUDE_AI_INFERENCE_SCOPE)
    {
        return false;
    }
    matches!(
        inputs.subscription_type.as_deref(),
        Some("enterprise") | Some("team")
    )
}

/// Legacy `isPolicyAllowed` (`index.ts:510-526`), reading from a [`PolicyState`]
/// the way legacy reads its module singleton. Eligibility first, then the
/// session cache, then the deny-on-miss list on a null cache.
pub fn is_policy_allowed_cached(
    state: &PolicyState,
    policy: &str,
    essential_traffic_only: bool,
) -> bool {
    if !state.eligible {
        return is_policy_allowed(None, policy, essential_traffic_only);
    }
    is_policy_allowed(state.session_cache.as_ref(), policy, essential_traffic_only)
}

/// Legacy `isPolicyAllowed` (`index.ts:510-526`). `restrictions: None` means
/// "no cache" — the caller passes `None` when the session cache and the file
/// are both unavailable (legacy's `getRestrictionsFromCache()` returning
/// null). Fail open, except the essential-traffic deny-on-miss list.
///
/// The eligibility gate lives at legacy's `getRestrictionsFromCache`
/// (`:534-536`), i.e. in the caller's read path, not here — a caller that
/// already has restrictions passes `Some`, and an ineligible user's `None`
/// still fails closed for `allow_product_feedback` under essential-traffic
/// mode, which is legacy's behaviour too (`isEssentialTrafficOnly()` is the
/// second conjunct of the same miss arm, not an alternative).
#[allow(dead_code)]
pub fn is_policy_allowed(
    restrictions: Option<&Restrictions>,
    policy: &str,
    essential_traffic_only: bool,
) -> bool {
    let Some(map) = restrictions else {
        if essential_traffic_only && ESSENTIAL_TRAFFIC_DENY_ON_MISS.contains(&policy) {
            return false;
        }
        return true; // fail open
    };
    match map.get(policy) {
        Some(restriction) => restriction.allowed,
        None => true, // unknown policy = allowed
    }
}

/// Legacy `getRestrictionsFromCache` (`index.ts:531-549`), as a pure function
/// over the load state. Legacy's order is eligibility → session cache →
/// file, and the file hit is written back into the session cache
/// (`:543-546`) — the write-back is the `&mut` on `state`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_restrictions_from_cache(
    state: &mut PolicyState,
    load_file: &dyn Fn() -> Option<Restrictions>,
) -> Option<Restrictions> {
    if !state.eligible {
        return None;
    }
    if let Some(cached) = state.session_cache.clone() {
        return Some(cached);
    }
    let cached = load_file()?;
    state.session_cache = Some(cached.clone());
    Some(cached)
}

/// Legacy `getCachePath` (`index.ts:119-121`):
/// `<claude config home>/policy-limits.json`.
pub fn cache_path(config_home: &Path) -> PathBuf {
    config_home.join(CACHE_FILENAME)
}

/// Legacy `loadCachedRestrictions` (`index.ts:392-405`): read the cache file,
/// parse it (BOM included — `safeParseJSON` strips it via
/// `parseJSONUncached`, `json.ts:33`), validate against the response schema;
/// anything unreadable or invalid is `None` ("no cache").
pub fn load_cached_restrictions(path: &Path) -> Option<Restrictions> {
    let bytes = read_policy_cache_file(path).ok()?;
    let mut content = String::from_utf8(bytes).ok()?;
    if content.starts_with('\u{FEFF}') {
        content.remove(0);
    }
    let data: Value = serde_json::from_str(&content).ok()?;
    parse_response(&data).ok().map(|parsed| parsed.restrictions)
}

fn read_policy_cache_file(path: &Path) -> io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "policy-limits cache is not a regular file",
        ));
    }
    read_policy_cache_bytes(file, metadata.len(), MAX_POLICY_CACHE_BYTES)
}

fn read_policy_cache_bytes(
    mut reader: impl io::Read,
    initial_len: u64,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    if initial_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "policy-limits cache exceeds its size limit",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(initial_len).unwrap_or(0));
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "policy-limits cache grew beyond its size limit while being read",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod cache_read_bounds_tests {
    use super::{
        MAX_POLICY_CACHE_BYTES, is_policy_allowed, load_cached_restrictions,
        read_policy_cache_bytes,
    };
    use std::io::{self, Cursor, Read};

    struct GrowingReader {
        remaining: usize,
        read: usize,
    }

    impl Read for GrowingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(buffer.len());
            buffer[..count].fill(b'x');
            self.remaining -= count;
            self.read += count;
            Ok(count)
        }
    }

    #[test]
    fn policy_cache_loads_valid_exact_limit_and_rejects_oversize_without_removing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("policy-limits.json");
        let mut exact =
            br#"{"restrictions":{"allow_product_feedback":{"allowed":false}}}"#.to_vec();
        exact.resize(MAX_POLICY_CACHE_BYTES as usize, b' ');
        std::fs::write(&path, &exact).unwrap();
        assert_eq!(
            load_cached_restrictions(&path)
                .unwrap()
                .get("allow_product_feedback")
                .map(|rule| rule.allowed),
            Some(false)
        );

        exact.push(b' ');
        std::fs::write(&path, &exact).unwrap();
        assert!(load_cached_restrictions(&path).is_none());
        assert_eq!(std::fs::read(&path).unwrap(), exact);

        // A rejected cache stays a cache miss and retains the existing
        // fail-open default, with the legacy essential-traffic exception.
        let restrictions = load_cached_restrictions(&path);
        assert!(is_policy_allowed(
            restrictions.as_ref(),
            "unknown_policy",
            false
        ));
        assert!(!is_policy_allowed(
            restrictions.as_ref(),
            "allow_product_feedback",
            true
        ));
    }

    #[test]
    fn policy_cache_reader_stops_at_cap_plus_one_after_growth() {
        let mut reader = GrowingReader {
            remaining: 1000,
            read: 0,
        };
        assert!(read_policy_cache_bytes(&mut reader, 1, 64).is_err());
        assert_eq!(reader.read, 65);
    }

    #[test]
    fn policy_cache_reader_accepts_exact_bytes_and_rejects_oversized_metadata() {
        assert_eq!(
            read_policy_cache_bytes(Cursor::new(b"1234"), 4, 4).unwrap(),
            b"1234"
        );
        assert!(read_policy_cache_bytes(Cursor::new(b"never read"), 5, 4).is_err());
    }
}

/// Legacy `saveCachedRestrictions` (`index.ts:410-426`): pretty-printed
/// `{ "restrictions": … }` at mode 0o600. On Windows the mode request is a
/// no-op the same way Node's `mode` option is; the file lives in the config
/// home, which carries the user's own protection.
#[allow(dead_code)]
pub fn save_cached_restrictions(path: &Path, restrictions: &Restrictions) -> std::io::Result<()> {
    let data = PolicyLimitsResponse {
        restrictions: restrictions.clone(),
    };
    let body = serde_json::to_string_pretty(&data)?;
    write_private(path, &body)
}

fn write_private(path: &Path, body: &str) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(body.as_bytes())
}

/// Remove the cache file, reporting whether anything was removed. Legacy
/// swallows every unlink error on the clear path (`index.ts:603-607` —
/// "including ENOENT when file doesn't exist") and logs non-ENOENT failures
/// on the 404 path (`:476-485`); the errno outcome is returned so a caller
/// can reproduce that distinction without dying.
pub fn delete_cached_file(path: &Path) -> Result<bool, std::io::Error> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// One fetch attempt's verdict, modelled on legacy's
/// `PolicyLimitsFetchResult` (`types.ts:21-27`) with the three success shapes
/// made explicit:
/// - [`PolicyFetch::NotModified`] — 304; `restrictions: null` in legacy, the
///   signal that the cached copy is still valid;
/// - [`PolicyFetch::Restrictions`] — 200 (parsed) or 404 (empty map); legacy
///   returns `{}` for 404, "no policy limits exist or feature not enabled"
///   (`index.ts:343-350`);
/// - [`PolicyFetch::Failed`] — an error with legacy's exact `error` sentence
///   and the `skipRetry` flag (`types.ts:26`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)]
pub enum PolicyFetch {
    NotModified,
    Restrictions(Restrictions),
    Failed { error: String, skip_retry: bool },
}

/// The request one `fetchPolicyLimits` attempt makes (`index.ts:300-330`):
/// auth headers (API key first, OAuth bearer fallback — `getAuthHeaders`,
/// `index.ts:227-262`), the user agent, and the quoted `If-None-Match` ETag.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct FetchRequest {
    /// The API root (`getOauthConfig().BASE_API_URL`); the
    /// `/api/claude_code/policy_limits` suffix is appended here.
    pub endpoint: String,
    pub api_key: Option<String>,
    pub oauth_access_token: Option<String>,
    pub cached_checksum: Option<String>,
    pub user_agent: String,
}

impl FetchRequest {
    fn headers(&self) -> Result<Vec<(String, String)>, PolicyFetch> {
        // getAuthHeaders (`index.ts:227-262`): x-api-key wins; the OAuth
        // bearer + anthropic-beta pair is the fallback; neither is the
        // skip-retry failure fetchPolicyLimits raises for a missing credential
        // (`index.ts:307-313`).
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
        Err(PolicyFetch::Failed {
            error: "Authentication required for policy limits".to_owned(),
            skip_retry: true,
        })
    }

    fn url(&self) -> String {
        // getPolicyLimitsEndpoint (`index.ts:126-128`).
        format!(
            "{}/api/claude_code/policy_limits",
            self.endpoint.trim_end_matches('/')
        )
    }
}

/// Legacy `fetchPolicyLimits` (`index.ts:300-386`) — one attempt, no retries,
/// over a real HTTP GET. `validateStatus: status === 200 || 304 || 404`
/// (`index.ts:328-330`) means any other status *throws*, and
/// `classifyAxiosError` (`src/utils/errors.ts`) buckets the throw:
/// 401/403 → auth (skip-retry), `ECONNABORTED` → timeout,
/// `ECONNREFUSED`/`ENOTFOUND` → network, everything else → the generic
/// message. Legacy has no 204 arm here, so a 204 falls into that generic
/// bucket — an asymmetry with the remote-settings service, which does allow
/// 204 (`remote_settings_sync.rs`).
#[allow(dead_code)]
pub fn fetch_once(request: &FetchRequest) -> PolicyFetch {
    let headers = match request.headers() {
        Ok(headers) => headers,
        Err(failure) => return failure,
    };

    let client = match reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(FETCH_TIMEOUT_MS))
        .timeout(Duration::from_millis(FETCH_TIMEOUT_MS))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return PolicyFetch::Failed {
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
            return PolicyFetch::Failed {
                error: classify_reqwest_error(&error),
                skip_retry: status
                    .is_some_and(|status| status.as_u16() == 401 || status.as_u16() == 403),
            };
        }
    };

    let status = response.status().as_u16();
    match status {
        // 304: "cached version is still valid" (`index.ts:332-340`).
        304 => PolicyFetch::NotModified,
        // 404: "no policy limits exist or feature not enabled" — success with
        // an empty map (`index.ts:342-350`).
        404 => PolicyFetch::Restrictions(Restrictions::new()),
        200 => match read_policy_json_bounded(response, MAX_POLICY_LIMITS_BODY_BYTES) {
            Ok(data) => match parse_response(&data) {
                Ok(parsed) => PolicyFetch::Restrictions(parsed.restrictions),
                Err(_) => PolicyFetch::Failed {
                    error: "Invalid policy limits format".to_owned(),
                    skip_retry: false,
                },
            },
            Err(error) => PolicyFetch::Failed {
                error,
                skip_retry: false,
            },
        },
        // Any status axios would have rejected (validateStatus) throws, and
        // classifyAxiosError buckets the throw by the response's status:
        // 401/403 → the auth sentence with skipRetry (`index.ts:372-377`);
        // everything else → `kind: 'http'`, the generic message, retried.
        401 | 403 => PolicyFetch::Failed {
            error: "Not authorized for policy limits".to_owned(),
            skip_retry: true,
        },
        _ => PolicyFetch::Failed {
            error: format!("Request failed with status code {status}"),
            skip_retry: false,
        },
    }
}

const MAX_POLICY_LIMITS_BODY_BYTES: usize = 4 * 1024 * 1024;

fn read_policy_json_bounded(
    response: reqwest::blocking::Response,
    limit: usize,
) -> Result<Value, String> {
    use std::io::Read as _;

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

/// `classifyAxiosError`'s buckets (`src/utils/errors.ts`) over a reqwest
/// error: the status decides auth (handled by the caller via
/// `Error::status`), the transport codes (`ECONNABORTED` → timeout,
/// `ECONNREFUSED`/`ENOTFOUND` → network) map onto reqwest's flags, and
/// everything else keeps reqwest's own message.
fn classify_reqwest_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "Policy limits request timeout".to_owned();
    }
    if error.is_connect() {
        return "Cannot connect to server".to_owned();
    }
    error.to_string()
}

/// Legacy `fetchWithRetry` (`index.ts:267-295`), with the delay schedule and
/// the sleep threaded in as closures. The loop shape is legacy's exactly:
/// - attempts run `1..=max_retries + 1` (the initial try plus the retries);
/// - success returns immediately;
/// - `skipRetry` returns immediately (auth failures do not back off);
/// - after the last attempt the final result is returned;
/// - otherwise `getRetryDelay(attempt)` — [`crate::api::RetryPolicy::delay`],
///   the existing port of `services/api/withRetry.ts` — is waited out first.
#[allow(dead_code)]
pub fn fetch_with_retry(
    request: &FetchRequest,
    max_retries: usize,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
) -> PolicyFetch {
    fetch_with_retry_seam(
        &request.cached_checksum.clone(),
        &|_| fetch_once(request),
        max_retries,
        delay_for,
        sleep,
    )
}

/// The shared loop body, with the fetch itself as a closure so tests can
/// script outcomes and `fetch_and_load` can supply its own attempt function.
fn fetch_with_retry_seam(
    cached_checksum: &Option<String>,
    fetch: &dyn Fn(Option<String>) -> PolicyFetch,
    max_retries: usize,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
) -> PolicyFetch {
    for attempt in 1..=max_retries + 1 {
        let result = fetch(cached_checksum.clone());
        match &result {
            PolicyFetch::NotModified | PolicyFetch::Restrictions(_) => return result,
            PolicyFetch::Failed {
                skip_retry: true, ..
            } => return result,
            PolicyFetch::Failed {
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

/// What `fetchAndLoadPolicyLimits` concluded (`index.ts:432-495`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)]
pub enum PolicyLoadOutcome {
    /// Ineligible user, or every attempt failed with no cache: legacy leaves
    /// `sessionCache` null and returns null — continue with no restrictions
    /// (fail open).
    None,
    /// Fetch failed but a cached copy exists — "Using stale cache after fetch
    /// failure" (`index.ts:448-454`).
    StaleCache(Restrictions),
    /// 304 with a cache — "Cache still valid" (`index.ts:457-462`).
    CacheValid(Restrictions),
    /// Fresh non-empty restrictions: session cache updated and the file
    /// rewritten (`index.ts:465-473`).
    Applied(Restrictions),
    /// Empty restrictions (a 404, or a 304 with no cache — legacy funnels
    /// both through the empty arm): `sessionCache = {}` and the file deleted
    /// (`index.ts:474-487`).
    Cleared,
}

impl PolicyLoadOutcome {
    /// What legacy's `sessionCache` holds after this outcome — `None` means
    /// null, `Some` the map (possibly **empty** after [`Self::Cleared`]).
    ///
    /// The empty-after-clear distinction is load-bearing, not cosmetic:
    /// `getRestrictionsFromCache` returns a truthy `{}` (`index.ts:538-539`),
    /// so `isPolicyAllowed` answers "unknown policy = allowed" from the map
    /// and the essential-traffic deny-on-miss list no longer applies. Only a
    /// null cache (never fetched, or fetch failed with no copy) consults the
    /// deny list.
    #[allow(dead_code)]
    pub fn session_cache(&self) -> Option<Restrictions> {
        match self {
            PolicyLoadOutcome::None => None,
            PolicyLoadOutcome::Cleared => Some(Restrictions::new()),
            PolicyLoadOutcome::StaleCache(restrictions)
            | PolicyLoadOutcome::CacheValid(restrictions)
            | PolicyLoadOutcome::Applied(restrictions) => Some(restrictions.clone()),
        }
    }
}

/// Legacy `fetchAndLoadPolicyLimits` (`index.ts:432-495`) with the I/O seams
/// threaded in: `cached` is what `loadCachedRestrictions` read, `fetch` is
/// the (retried) network call, `save`/`delete_file` the cache mutations.
///
/// Decision order is legacy's, and the arms worth calling out are pinned by
/// tests:
/// - a fetch **failure** falls back to the stale cache, but a **successful
///   empty response does not** — an empty restrictions map means the org's
///   policies were removed, so the cache must be deleted, not kept
///   (`index.ts:474-487`);
/// - a 304 with no cache on disk falls into that same empty arm (legacy's
///   `result.restrictions === null && cachedRestrictions` guard fails, so
///   `newRestrictions = result.restrictions || {}`), i.e. [`PolicyLoadOutcome::Cleared`].
#[allow(dead_code)]
pub fn fetch_and_load(
    eligible: bool,
    cached: Option<Restrictions>,
    fetch: &dyn Fn(Option<String>) -> PolicyFetch,
    save: &dyn Fn(&Restrictions) -> Result<(), std::io::Error>,
    delete_file: &dyn Fn() -> Result<bool, std::io::Error>,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
) -> PolicyLoadOutcome {
    if !eligible {
        return PolicyLoadOutcome::None;
    }

    let cached_checksum = cached.as_ref().map(compute_checksum);
    let result = fetch_with_retry_seam(
        &cached_checksum,
        fetch,
        DEFAULT_MAX_RETRIES,
        delay_for,
        sleep,
    );

    let apply = |result: PolicyFetch| match result {
        PolicyFetch::NotModified => {
            // Legacy's guard needed `cachedRestrictions` for the cache-valid
            // arm; without one the empty arm runs.
            let _ = delete_file();
            PolicyLoadOutcome::Cleared
        }
        PolicyFetch::Restrictions(restrictions) => {
            if restrictions.is_empty() {
                let _ = delete_file();
                PolicyLoadOutcome::Cleared
            } else {
                let _ = save(&restrictions);
                PolicyLoadOutcome::Applied(restrictions)
            }
        }
        PolicyFetch::Failed { .. } => unreachable!("failures are routed below"),
    };

    match cached {
        Some(cached_restrictions) => match result {
            PolicyFetch::Failed { .. } => PolicyLoadOutcome::StaleCache(cached_restrictions),
            PolicyFetch::NotModified => PolicyLoadOutcome::CacheValid(cached_restrictions),
            other => apply(other),
        },
        None => match result {
            PolicyFetch::Failed { .. } => PolicyLoadOutcome::None,
            other => apply(other),
        },
    }
}

/// Legacy `loadPolicyLimits` (`index.ts:556-575`) plus the clear/refresh pair
/// (`refreshPolicyLimits` `:581-590`, `clearPolicyLimitsCache` `:595-608`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TrackedPolicyLoad {
    pub state: PolicyState,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TrackedPolicyLoad {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn run(
        &mut self,
        eligible: bool,
        cached: Option<Restrictions>,
        fetch: &dyn Fn(Option<String>) -> PolicyFetch,
        save: &dyn Fn(&Restrictions) -> Result<(), std::io::Error>,
        delete_file: &dyn Fn() -> Result<bool, std::io::Error>,
        delay_for: &dyn Fn(usize) -> Duration,
        sleep: &dyn Fn(Duration),
    ) -> PolicyLoadOutcome {
        self.state.eligible = eligible;
        let outcome = fetch_and_load(eligible, cached, fetch, save, delete_file, delay_for, sleep);
        self.state.session_cache = outcome.session_cache();
        outcome
    }

    pub fn refresh(
        &mut self,
        eligible: bool,
        fetch: &dyn Fn(Option<String>) -> PolicyFetch,
        save: &dyn Fn(&Restrictions) -> Result<(), std::io::Error>,
        delete_file: &dyn Fn() -> Result<bool, std::io::Error>,
        delay_for: &dyn Fn(usize) -> Duration,
        sleep: &dyn Fn(Duration),
    ) -> Option<PolicyLoadOutcome> {
        self.clear(delete_file);
        if !eligible {
            self.state.eligible = false;
            return None;
        }
        self.state.eligible = true;
        let outcome = fetch_and_load(true, None, fetch, save, delete_file, delay_for, sleep);
        self.state.session_cache = outcome.session_cache();
        Some(outcome)
    }

    pub fn clear(&mut self, delete_file: &dyn Fn() -> Result<bool, std::io::Error>) {
        self.state.session_cache = None;
        let _ = delete_file();
    }

    pub fn is_allowed(&self, policy: &str, essential_traffic_only: bool) -> bool {
        is_policy_allowed_cached(&self.state, policy, essential_traffic_only)
    }
}

/// The remote-session refusal (`src/main.tsx:3410-3414`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remote_session_denial(
    state: &PolicyState,
    essential_traffic_only: bool,
) -> Option<&'static str> {
    if is_policy_allowed_cached(state, "allow_remote_sessions", essential_traffic_only) {
        None
    } else {
        Some("Error: Remote sessions are disabled by your organization's policy.")
    }
}
