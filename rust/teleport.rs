//! `teleport` subsystem -- offline-testable core, ported from
//! `src/utils/teleport/` (api.ts, environments.ts, environmentSelection.ts,
//! gitBundle.ts; 851 legacy lines, zero prior Rust owner).
//!
//! TypeScript is the specification. Every user-visible string, URL path,
//! header shape, retry bound and fallback tier below is copied from the
//! legacy source, with the legacy file/line noted where it is subtle.
//!
//! ## What this module ports
//!
//! - `api.ts`: types for the Sessions API (`SessionResource`, `SessionContext`,
//!   sources/outcomes), `getOAuthHeaders`, the `CCR_BYOC_BETA` constant,
//!   `prepareApiRequest` error texts, the retry policy
//!   (`TELEPORT_RETRY_DELAYS` 2s/4s/8s/16s, 4 retries = 5 attempts) and the
//!   `isTransientNetworkError` decision, `fetchSession`'s status-to-text
//!   mapping, `fetchCodeSessionsFromSessionsAPI`'s status text and
//!   `SessionResource -> CodeSession` transform, `getBranchFromSession`.
//! - `environments.ts`: environment types, both URL paths, the
//!   create-default-cloud-environment request body (byte-exact), the auth
//!   gate, and the double-wrapped fetch error text.
//! - `environmentSelection.ts`: the whole selection algorithm, with the
//!   settings reads injected as closures (`SETTING_SOURCES` order preserved,
//!   reverse iteration, `flagSettings` skipped).
//! - `gitBundle.ts`: the entire bundle pipeline -- ref sweep, empty-repo
//!   detection, `stash create` WIP capture, the `--all -> HEAD -> squashed-root`
//!   fallback chain with the size cap, upload hand-off, and the always-run
//!   cleanup -- behind `GitRunner` / `BundleUploader` seams so the chain is
//!   deterministic in tests and real-git integration tests use MinGit.
//!   `detectRepository.ts::parseGitRemote` / `parseGitHubRepository` are
//!   included because the transform needs them.
//!
//! ## Deferred on purpose (each needs peer-owned machinery)
//!
//! - OAuth token refresh, `getOrganizationUUID`'s profile-network fallback
//!   (`client.ts:446-455`, behind a `user:profile` scope check). The
//!   non-network `getOrganizationUUID` legs (global config → token record →
//!   `profile.organization.uuid`) are ported in
//!   `crate::tools::remote_trigger::resolve_organization_uuid` and re-exported
//!   here as [`resolve_organization_uuid`]; the HTTP transport itself
//!   (`TeleportClient`, [`attempt_get`]) is wired in this module.
//! - `logError`/`logForDebugging`/analytics wiring: events and debug lines are
//!   emitted through caller-supplied callbacks; the call site passes them to
//!   the real loggers.
//! - `CodeSessionSchema` (zod) validation -- accept/reject semantics are
//!   simple enough to port, but zod's exact message strings need a decision
//!   this module does not make on its own.
//! - `AbortSignal` plumbing on git calls; `findGitRoot`'s LRU memoization.
//! - `findGitRoot`'s `normalize('NFC')`: no `unicode-normalization`
//!   dependency exists in the workspace, so the returned path is the
//!   lexically-resolved one. Divergence is real on NFD filesystems (macOS
//!   HFS+/APFS); on Windows/NTFS paths in tests it is a no-op.

use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{ContentBlock, Message, RichMessage};
use crate::session;
use crate::tools::{ToolCall, ToolResult};

/// `environments.ts:53-56,89-117` and `api.ts` GET call sites — the axios
/// timeout on every teleport request is 15s. `remote_trigger`'s 20s is its
/// own tool's, taken from `RemoteTriggerTool.ts:140`.
pub const TELEPORT_REQUEST_TIMEOUT: Duration = Duration::from_millis(15_000);
/// axios' default `Accept`, as sent by `remote_trigger::HttpTransport`.
pub const TELEPORT_ACCEPT_HEADER: &str = "application/json, text/plain, */*";

// ---------------------------------------------------------------------------
// constants
// ---------------------------------------------------------------------------

/// `api.ts:19` -- `CCR_BYOC_BETA`.
pub const CCR_BYOC_BETA: &str = "ccr-byoc-2025-07-29";

/// Production `BASE_API_URL` (`src/constants/oauth.ts`). Call sites that need
/// staging must pass their own base into the URL builders below.
pub const PROD_BASE_API_URL: &str = "https://api.anthropic.com";

/// `api.ts:16` -- exponential backoff for teleport requests. The table length
/// is also the retry count: 4 retries after the initial attempt = 5 total.
pub const TELEPORT_RETRY_DELAYS: [u64; 4] = [2_000, 4_000, 8_000, 16_000];
pub const MAX_TELEPORT_RETRIES: usize = TELEPORT_RETRY_DELAYS.len();

/// `gitBundle.ts:26` -- `DEFAULT_BUNDLE_MAX_BYTES` (GrowthBook
/// `tengu_ccr_bundle_max_bytes` overrides it at the call site).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_BUNDLE_MAX_BYTES: u64 = 100 * 1024 * 1024;

/// `src/utils/settings/constants.ts` -- order matters, later sources override
/// earlier ones. `environmentSelection.ts` iterates this in reverse.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SETTING_SOURCES: [&str; 5] = [
    "userSettings",
    "projectSettings",
    "localSettings",
    "flagSettings",
    "policySettings",
];

/// `environments.ts:35-37` and `api.ts:187-189` -- verbatim, the same text in
/// both places.
pub const WEB_SESSION_AUTH_ERROR: &str = "Claude Code web sessions require authentication with a Claude.ai account. API key authentication is not sufficient. Please run /login to authenticate, or check your authentication status with /status.";
pub const ORG_UUID_ERROR: &str = "Unable to get organization UUID";
/// `environments.ts:82`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const NO_ACCESS_TOKEN_ERROR: &str = "No access token available";

/// `gitBundle.ts:104` -- the last-resort too-large text (verbatim, no
/// trailing period).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const REPO_TOO_LARGE_ERROR: &str =
    "Repo is too large to bundle. Please setup GitHub on https://claude.ai/code";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const NOT_A_GIT_REPO_ERROR: &str = "Not in a git repository";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const EMPTY_REPO_ERROR: &str = "Repository has no commits yet";
/// `gitBundle.ts:248` -- fixed relative path so the CCR receiver can find it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SEED_BUNDLE_RELATIVE_PATH: &str = "_source_seed.bundle";

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SEED_STASH_REF: &str = "refs/seed/stash";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SEED_ROOT_REF: &str = "refs/seed/root";

// ---------------------------------------------------------------------------
// headers and auth-gate error texts
// ---------------------------------------------------------------------------

/// `api.ts:276-282` -- `getOAuthHeaders`, insertion order preserved.
pub fn get_oauth_headers(access_token: &str) -> [(&'static str, String); 3] {
    [
        ("Authorization", format!("Bearer {access_token}")),
        ("Content-Type", "application/json".to_string()),
        ("anthropic-version", "2023-06-01".to_string()),
    ]
}

/// `environments.ts:48-51` -- OAuth headers plus `x-organization-uuid`.
/// Notably **without** `anthropic-beta`.
pub fn environment_headers(access_token: &str, org_uuid: &str) -> Vec<(&'static str, String)> {
    let mut headers = get_oauth_headers(access_token).to_vec();
    headers.push(("x-organization-uuid", org_uuid.to_string()));
    headers
}

/// `api.ts:212-216` (and the other Sessions API call sites) -- OAuth headers,
/// then `anthropic-beta`, then `x-organization-uuid`.
pub fn sessions_headers(access_token: &str, org_uuid: &str) -> Vec<(&'static str, String)> {
    let mut headers = get_oauth_headers(access_token).to_vec();
    headers.push(("anthropic-beta", CCR_BYOC_BETA.to_string()));
    headers.push(("x-organization-uuid", org_uuid.to_string()));
    headers
}

/// `api.ts:181-198` -- `prepareApiRequest`. The token check is
/// `accessToken === undefined`, so an empty-string token **passes** here;
/// `environments.ts:33-38` uses `!accessToken`, which rejects it. Both
/// behaviours are ported as-is because both are user-visible.
pub fn prepare_api_request(
    access_token: Option<&str>,
    org_uuid: Option<&str>,
) -> Result<(String, String), String> {
    let Some(token) = access_token else {
        return Err(WEB_SESSION_AUTH_ERROR.to_string());
    };
    // `!orgUUID` is falsy for both null and "".
    match org_uuid {
        Some(uuid) if !uuid.is_empty() => Ok((token.to_string(), uuid.to_string())),
        _ => Err(ORG_UUID_ERROR.to_string()),
    }
}

/// `environments.ts:33-38` -- the `!accessToken` gate (empty string fails).
pub fn require_access_token_environments(access_token: Option<&str>) -> Result<String, String> {
    match access_token {
        Some(token) if !token.is_empty() => Ok(token.to_string()),
        _ => Err(WEB_SESSION_AUTH_ERROR.to_string()),
    }
}

// ---------------------------------------------------------------------------
// URLs and request bodies
// ---------------------------------------------------------------------------

/// `environments.ts:45`.
pub fn environments_url(base_api_url: &str) -> String {
    format!("{base_api_url}/v1/environment_providers")
}

/// `environments.ts:88`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_cloud_environment_url(base_api_url: &str) -> String {
    format!("{base_api_url}/v1/environment_providers/cloud/create")
}

/// `api.ts:209`.
pub fn sessions_url(base_api_url: &str) -> String {
    format!("{base_api_url}/v1/sessions")
}

/// `api.ts:294`, `api.ts:432`.
pub fn session_url(base_api_url: &str, session_id: &str) -> String {
    format!("{base_api_url}/v1/sessions/{session_id}")
}

/// `api.ts:369`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn session_events_url(base_api_url: &str, session_id: &str) -> String {
    format!("{base_api_url}/v1/sessions/{session_id}/events")
}

/// `environments.ts:89-118` -- the POST body for
/// `createDefaultCloudEnvironment`, byte-exact (key order included). Built by
/// hand rather than via `serde_json` because `Value` key order is not
/// insertion order by default.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_cloud_environment_body(name: &str) -> String {
    format!(
        concat!(
            "{{\"name\":{},\"kind\":\"anthropic_cloud\",\"description\":\"\",",
            "\"config\":{{\"environment_type\":\"anthropic\",\"cwd\":\"/home/user\",",
            "\"init_script\":null,\"environment\":{{}},",
            "\"languages\":[{{\"name\":\"python\",\"version\":\"3.11\"}},",
            "{{\"name\":\"node\",\"version\":\"20\"}}],",
            "\"network_config\":{{\"allowed_hosts\":[],\"allow_default_hosts\":true}}}}}}"
        ),
        json_stringify_string(name)
    )
}

/// `JSON.stringify` for a string: escapes `"` `\` and the control escapes
/// `\b \t \n \f \r`, other U+0000-U+001F as lowercase `\u00xx`; non-ASCII
/// passes through unescaped. Lone surrogates cannot exist in `&str`, so the
/// only divergence is unreachable.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn json_stringify_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{9}' => out.push_str("\\t"),
            '\u{a}' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\u{d}' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// retry policy
// ---------------------------------------------------------------------------

/// Classification of a failed request, mirroring what `axios.isAxiosError`
/// plus `error.response` give the legacy code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportErrorKind {
    /// Network error, no response received.
    NoResponse,
    /// Response with status >= 500.
    ServerStatus(u16),
    /// Response with status < 500 (won't be retried).
    ClientStatus(u16),
    /// Not an axios error at all.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    NotAxiosError,
}

impl TransportErrorKind {
    /// `status` is the HTTP status of a received response.
    pub fn from_status(status: u16) -> Self {
        if status >= 500 {
            TransportErrorKind::ServerStatus(status)
        } else {
            TransportErrorKind::ClientStatus(status)
        }
    }
}

/// `api.ts:24-41` -- `isTransientNetworkError`. The status is re-checked
/// rather than trusted, because legacy checks `error.response.status >= 500`
/// directly.
pub fn is_transient_network_error(kind: TransportErrorKind) -> bool {
    match kind {
        TransportErrorKind::NoResponse => true,
        TransportErrorKind::ServerStatus(status) => status >= 500,
        TransportErrorKind::ClientStatus(_) | TransportErrorKind::NotAxiosError => false,
    }
}

/// `api.ts:72` -- `TELEPORT_RETRY_DELAYS[attempt] ?? 2000`.
pub fn retry_delay_ms(attempt: usize) -> u64 {
    TELEPORT_RETRY_DELAYS.get(attempt).copied().unwrap_or(2_000)
}

/// Injected sleep so tests never actually wait.
pub trait RetrySleeper {
    fn sleep_ms(&self, ms: u64);
}

/// `api.ts:47-81` -- `axiosGetWithRetry` with the transport injected as
/// `attempt` (returns `Ok` or a `(kind, message)` pair). Debug lines go to
/// `debug` verbatim, including the message text.
pub fn axios_get_with_retry<T, S: RetrySleeper>(
    mut attempt: impl FnMut() -> Result<T, (TransportErrorKind, String)>,
    sleeper: &S,
    mut debug: impl FnMut(String),
) -> Result<T, (TransportErrorKind, String)> {
    let mut last_error: Option<(TransportErrorKind, String)> = None;

    for attempt_index in 0..=MAX_TELEPORT_RETRIES {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) => {
                if !is_transient_network_error(error.0) {
                    return Err(error);
                }
                if attempt_index >= MAX_TELEPORT_RETRIES {
                    debug(format!(
                        "Teleport request failed after {} attempts: {}",
                        attempt_index + 1,
                        error.1
                    ));
                    return Err(error);
                }
                let delay = retry_delay_ms(attempt_index);
                debug(format!(
                    "Teleport request failed (attempt {}/{}), retrying in {}ms: {}",
                    attempt_index + 1,
                    MAX_TELEPORT_RETRIES + 1,
                    delay,
                    error.1
                ));
                sleeper.sleep_ms(delay);
                last_error = Some(error);
            }
        }
    }

    // Unreachable: the loop returns on the final iteration. Mirrors the
    // legacy tail `throw lastError`.
    Err(last_error.expect("retry loop always returns on the last attempt"))
}

/// Production `RetrySleeper`: block the calling thread for `ms`. The retry
/// driver itself is synchronous (`reqwest::blocking`), so the legacy
/// `await sleep(delay)` (`api.ts:76`) maps onto a thread sleep rather than a
/// `tokio::time::sleep` — the caller thread is already the request thread.
pub struct ThreadSleeper;

impl RetrySleeper for ThreadSleeper {
    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

// ---------------------------------------------------------------------------
// HTTP transport (`reqwest` backing for the `attempt` closure)
// ---------------------------------------------------------------------------

/// One received HTTP response, before the per-endpoint status mapping:
/// status, canonical reason phrase, raw body bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct TeleportResponse {
    pub status: u16,
    pub status_text: String,
    pub body: Vec<u8>,
}

/// Map a `reqwest::Error` onto the [`TransportErrorKind`] that
/// `isTransientNetworkError` (`api.ts:24-41`) classifies over axios' shape.
///
/// axios distinguishes "no response received" (network error) from
/// "response with status" (default `validateStatus` rejects only 5xx).
/// reqwest makes the same cut with `error.status()`: no status means
/// connect/timeout/redirect-policy, all `NoResponse` analogues (transient);
/// a status means the response arrived, so it is `ServerStatus`/`ClientStatus`
/// by the same >= 500 line. The message is the reqwest source text — the
/// debug line prints it verbatim like `errorMessage(error)`.
fn classify_reqwest_error(error: reqwest::Error) -> (TransportErrorKind, String) {
    let kind = match error.status() {
        Some(status) => TransportErrorKind::from_status(status.as_u16()),
        None => TransportErrorKind::NoResponse,
    };
    (kind, error.to_string())
}

/// HTTP verb of one teleport request. POST is `teleportToRemote`'s session
/// creation and `archiveRemoteSession`'s archive; PATCH is not used by the
/// teleport host today and stays available for `updateSessionTitle`'s shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeleportHttpMethod {
    Get,
    Post,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Patch,
}

/// One fully-built teleport request. `headers` is insertion-ordered and
/// excludes axios' default `Accept`, which the transport adds first. `timeout`
/// overrides the client-wide 15s (`teleport-events` 20s, session events 30s,
/// archive 10s in legacy).
#[derive(Debug, Clone, PartialEq)]
pub struct TeleportHttpRequest {
    pub method: TeleportHttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout: Option<Duration>,
}

impl TeleportHttpRequest {
    pub fn get(url: impl Into<String>, headers: &[(&'static str, String)]) -> Self {
        Self {
            method: TeleportHttpMethod::Get,
            url: url.into(),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_string(), value.clone()))
                .collect(),
            body: None,
            timeout: None,
        }
    }

    pub fn post_json(
        url: impl Into<String>,
        headers: &[(&'static str, String)],
        body: &str,
    ) -> Self {
        Self {
            method: TeleportHttpMethod::Post,
            url: url.into(),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_string(), value.clone()))
                .collect(),
            body: Some(body.to_string()),
            timeout: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// The injectable HTTP seam. Production is [`TeleportClient`]; tests record
/// requests and script responses without a socket.
pub trait TeleportTransport {
    fn send(
        &self,
        request: &TeleportHttpRequest,
    ) -> Result<TeleportResponse, (TransportErrorKind, String)>;
}

/// Blocking `reqwest` transport for the teleport endpoints. 15s default
/// timeout (`environments.ts`, `api.ts` call sites; per-request overrides are
/// applied when set), redirects followed (axios' default), and — matching
/// `fetchSession`'s `validateStatus: < 500` / `fetchEnvironments`' inner
/// `status !== 200` — no status rejection at the transport layer: every
/// received status is returned verbatim for the per-endpoint mapping
/// (`fetch_environments_result` &c.).
pub struct TeleportClient {
    client: reqwest::blocking::Client,
}

impl TeleportClient {
    pub fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::blocking::Client::builder()
            .timeout(TELEPORT_REQUEST_TIMEOUT)
            .build()?;
        Ok(Self { client })
    }

    








     

    /// One request, headers in the caller-supplied insertion order, `Accept`
    /// added first (axios' default, as `remote_trigger::HttpTransport`).
    pub fn send(
        &self,
        request: &TeleportHttpRequest,
    ) -> Result<TeleportResponse, (TransportErrorKind, String)> {
        let mut call = match request.method {
            TeleportHttpMethod::Get => self.client.get(&request.url),
            TeleportHttpMethod::Post => self.client.post(&request.url),
            TeleportHttpMethod::Patch => self.client.patch(&request.url),
        }
        .header(reqwest::header::ACCEPT, TELEPORT_ACCEPT_HEADER);
        for (name, value) in &request.headers {
            call = call.header(name, value);
        }
        if let Some(timeout) = request.timeout {
            call = call.timeout(timeout);
        }
        if let Some(body) = &request.body {
            call = call.body(body.clone());
        }
        let response = call.send().map_err(classify_reqwest_error)?;
        let status = response.status().as_u16();
        let status_text = response
            .status()
            .canonical_reason()
            .unwrap_or("")
            .to_string();
        let body = match response.bytes().map_err(classify_reqwest_error) {
            Ok(bytes) => bytes.to_vec(),
            Err((_kind, message)) => {
                return Err((TransportErrorKind::NoResponse, message));
            }
        };
        Ok(TeleportResponse {
            status,
            status_text,
            body,
        })
    }

    /// One GET, retained for the pre-existing fetch entries.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn get(
        &self,
        url: &str,
        headers: &[(&'static str, String)],
    ) -> Result<TeleportResponse, (TransportErrorKind, String)> {
        self.send(&TeleportHttpRequest::get(url, headers))
    }
}

impl TeleportTransport for TeleportClient {
    fn send(
        &self,
        request: &TeleportHttpRequest,
    ) -> Result<TeleportResponse, (TransportErrorKind, String)> {
        TeleportClient::send(self, request)
    }
}

impl Default for TeleportClient {
    fn default() -> Self {
        Self::new().expect("teleport reqwest client builder only fails on TLS init")
    }
}

/// The `attempt` closure for [`axios_get_with_retry`] over a real
/// [`TeleportClient`]: each invocation re-sends the same GET, classifies a
/// transport failure for the retry decision, and otherwise returns the raw
/// response for the per-endpoint status mapping.
///
/// `T` is the success payload the caller wants from `TeleportResponse`;
/// 5xx statuses are *not* short-circuited here because `fetchSession`'s
/// `< 500` validateStatus and `fetchEnvironments`' inner check both need the
/// body, and `axiosGetWithRetry`'s transient decision is the only retry gate
/// legacy applies.
pub fn attempt_get<'a, H: TeleportTransport + ?Sized, T>(
    client: &'a H,
    url: &str,
    headers: &[(&'static str, String)],
    decode: impl Fn(&TeleportResponse) -> Result<T, (TransportErrorKind, String)> + 'a,
) -> impl FnMut() -> Result<T, (TransportErrorKind, String)> + 'a {
    let url_owned = url.to_string();
    let headers_owned: Vec<(&'static str, String)> = headers.to_vec();
    move || {
        let request = TeleportHttpRequest::get(&url_owned, &headers_owned);
        let response = client.send(&request)?;
        decode(&response)
    }
}

// ---------------------------------------------------------------------------
// fetch entries (credential gate -> URL/headers -> retry -> outcome mapping)
// ---------------------------------------------------------------------------

/// `environments.ts:32-69` — `fetchEnvironments`, wired end-to-end over a
/// [`TeleportClient`] with the caller-supplied credential facts (the
/// `CallContext` shape from `remote_trigger`, filled via
/// [`resolve_access_token`] / [`resolve_organization_uuid`]).
///
/// Gate order is legacy's: `!accessToken` (empty string fails,
/// [`require_access_token_environments`]), then the org UUID
/// (`ORG_UUID_ERROR`). The GET itself goes through
/// [`axios_get_with_retry`] with [`attempt_get`]; a 200 body is deserialized
/// into [`EnvironmentListResponse`]. Every other received status feeds
/// [`fetch_environments_result`] as a `Status` outcome (the double-wrap
/// is faithful), and a transport failure that survives the retry schedule
/// feeds it as `Transport`.
/// The profile-fetch fallback (`client.ts:446-455`) is *not* reachable from
/// this entry: `resolve_organization_uuid` does not make the network call,
/// so a missing org UUID is the `Unable to get organization UUID` error
/// legacy itself throws when the profile fetch also finds nothing.
pub fn fetch_environments<H: TeleportTransport + ?Sized>(
    client: &H,
    base_api_url: &str,
    access_token: &str,
    org_uuid: &str,
    debug: impl FnMut(String),
) -> Result<Vec<EnvironmentResource>, String> {
    let token = require_access_token_environments(Some(access_token))?;
    let uuid = (!org_uuid.is_empty())
        .then_some(org_uuid)
        .ok_or_else(|| ORG_UUID_ERROR.to_string())?;
    let url = environments_url(base_api_url);
    let headers = environment_headers(&token, uuid);

    let outcome = axios_get_with_retry(
        attempt_get(client, &url, &headers, |response: &TeleportResponse| {
            Ok::<_, (TransportErrorKind, String)>(response.clone())
        }),
        &ThreadSleeper,
        debug,
    );

    match outcome {
        Ok(response) if response.status == 200 => {
            let list: EnvironmentListResponse =
                serde_json::from_slice(&response.body).map_err(|error| error.to_string())?;
            Ok(list.environments)
        }
        Ok(response) => fetch_environments_result(EnvironmentsFetchOutcome::Status {
            status: response.status,
            status_text: response.status_text,
        }),
        Err((_kind, message)) => {
            fetch_environments_result(EnvironmentsFetchOutcome::Transport { message })
        }
    }
}

/// `api.ts:204-268` — `fetchCodeSessionsFromSessionsAPI`, wired end-to-end.
/// Gate is [`prepare_api_request`] (`accessToken === undefined` fails,
/// empty-string token passes). The list GET goes through
/// [`axios_get_with_retry`]; a 200 body deserializes into
/// [`ListSessionsResponse`] and the `SessionResource -> CodeSession`
/// transform runs per element. A non-200 received status maps through
/// [`SessionsFetchOutcome::Status`] (statusText-only message) and a
/// transport failure that exhausts the retry schedule rethrows
/// `Request failed with status code …` via `ServerError` only when the
/// reqwest error carried a status.
pub fn fetch_code_sessions<H: TeleportTransport + ?Sized>(
    client: &H,
    base_api_url: &str,
    access_token: Option<&str>,
    org_uuid: Option<&str>,
    debug: impl FnMut(String),
) -> Result<Vec<CodeSession>, String> {
    let (token, uuid) = prepare_api_request(access_token, org_uuid)?;
    let url = sessions_url(base_api_url);
    let headers = sessions_headers(&token, &uuid);

    let outcome = axios_get_with_retry(
        attempt_get(client, &url, &headers, |response: &TeleportResponse| {
            Ok::<_, (TransportErrorKind, String)>(response.clone())
        }),
        &ThreadSleeper,
        debug,
    );

    match outcome {
        Ok(response) if response.status == 200 => {
            let list: ListSessionsResponse =
                serde_json::from_slice(&response.body).map_err(|error| error.to_string())?;
            fetch_code_sessions_result(SessionsFetchOutcome::Ok(list.data))
        }
        Ok(response) => fetch_code_sessions_result(SessionsFetchOutcome::Status {
            status: response.status,
            status_text: response.status_text,
        }),
        Err((kind, message)) => match kind {
            TransportErrorKind::ServerStatus(status) | TransportErrorKind::ClientStatus(status) => {
                fetch_code_sessions_result(SessionsFetchOutcome::ServerError { status })
            }
            _ => Err(message),
        },
    }
}

/// `api.ts:289-327` — `fetchSession(sessionId)`, wired end-to-end. The single
/// GET uses `validateStatus: < 500` in legacy; here every received status is
/// returned by the transport and mapped by [`SessionFetchOutcome`] (404/401
/// special texts, otherwise the API `error.message` or the
/// `Failed to fetch session: …` fallback). A 5xx that *was* rejected by
/// axios arrives as `ServerError` in the mapping.
pub fn fetch_session<H: TeleportTransport + ?Sized>(
    client: &H,
    base_api_url: &str,
    session_id: &str,
    access_token: Option<&str>,
    org_uuid: Option<&str>,
) -> Result<SessionResource, String> {
    let (token, uuid) = prepare_api_request(access_token, org_uuid)?;
    let url = session_url(base_api_url, session_id);
    let headers = sessions_headers(&token, &uuid);

    // `fetchSession` is a single attempt in legacy (no axiosGetWithRetry),
    // so the transport result maps directly.
    let response = client
        .send(&TeleportHttpRequest::get(&url, &headers))
        .map_err(|(_kind, message)| message)?;
    if response.status == 200 {
        let session: SessionResource =
            serde_json::from_slice(&response.body).map_err(|error| error.to_string())?;
        return Ok(session);
    }
    let api_message = serde_json::from_slice::<serde_json::Value>(&response.body)
        .ok()
        .and_then(|value| {
            value
                .get("error")?
                .get("message")?
                .as_str()
                .map(str::to_owned)
        });
    fetch_session_result(
        session_id,
        SessionFetchOutcome::Status {
            status: response.status,
            status_text: response.status_text,
            api_message,
        },
    )
}

// ---------------------------------------------------------------------------
// environment types + fetch error mapping
// ---------------------------------------------------------------------------

/// `environments.ts:9,12-18`. `kind` and `state` stay `String` on purpose:
/// legacy has no runtime validation here (no zod), so unknown values must
/// flow through unchanged. `environment_kind_is_bridge` is the only check
/// the selection code performs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentResource {
    pub kind: String,
    pub environment_id: String,
    pub name: String,
    pub created_at: String,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentListResponse {
    pub environments: Vec<EnvironmentResource>,
    pub has_more: bool,
    pub first_id: Option<String>,
    pub last_id: Option<String>,
}

/// Result of the transport half of `fetchEnvironments`, which this module
/// does not perform. `Status` carries a non-2xx-turned-response or a 2xx that
/// is not 200 (the inner `status !== 200` check); `Transport` carries
/// `err.message` for a thrown/network error.
#[derive(Debug, Clone, PartialEq)]
pub enum EnvironmentsFetchOutcome {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Ok(Vec<EnvironmentResource>),
    Status {
        status: u16,
        status_text: String,
    },
    Transport {
        message: String,
    },
}

/// `environments.ts:47-69`. Note the legacy structure: the inner non-200
/// throw lives *inside* the `try`, so its message is caught and wrapped
/// again. A 201 response therefore surfaces as
/// `Failed to fetch environments: Failed to fetch environments: 201 Created`.
/// That double wrap is faithful, not a bug introduced here.
pub fn fetch_environments_result(
    outcome: EnvironmentsFetchOutcome,
) -> Result<Vec<EnvironmentResource>, String> {
    match outcome {
        EnvironmentsFetchOutcome::Ok(list) => Ok(list),
        EnvironmentsFetchOutcome::Status {
            status,
            status_text,
        } => Err(format!(
            "Failed to fetch environments: Failed to fetch environments: {status} {status_text}"
        )),
        EnvironmentsFetchOutcome::Transport { message } => {
            Err(format!("Failed to fetch environments: {message}"))
        }
    }
}

// ---------------------------------------------------------------------------
// sessions API types
// ---------------------------------------------------------------------------

/// `api.ts:84,150-155`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionResource {
    #[serde(rename = "type")]
    pub resource_type: String,
    pub id: String,
    /// Nullable in the API; absent or null both mean "no title".
    pub title: Option<String>,
    /// Passed through as-is (`as CodeSession['status']`, no validation).
    pub session_status: String,
    pub environment_id: String,
    pub created_at: String,
    pub updated_at: String,
    pub session_context: SessionContext,
}

/// `api.ts:114-125`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionContext {
    pub sources: Vec<SessionContextSource>,
    pub cwd: String,
    pub outcomes: Option<Vec<Outcome>>,
    pub custom_system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_bundle_file_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_pr: Option<GithubPr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse_outcome_branches: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GithubPr {
    pub owner: String,
    pub repo: String,
    pub number: i64,
}

/// `api.ts:86-98`. Internally tagged like the API; unknown tags fall into
/// `Other` because legacy `.find()` simply skips them (`#[serde(other)]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionContextSource {
    GitRepository {
        #[serde(default)]
        url: String,
        #[serde(default)]
        revision: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allow_unrestricted_git_push: Option<bool>,
    },
    KnowledgeBase {
        knowledge_base_id: String,
    },
    #[serde(other)]
    Other,
}

/// `api.ts:101-112`. `git_info.type` is always `'github'` today; kept as a
/// field for round-tripping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutcomeGitInfo {
    #[serde(rename = "type", default)]
    pub info_type: String,
    pub repo: String,
    pub branches: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outcome {
    GitRepository {
        git_info: OutcomeGitInfo,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListSessionsResponse {
    pub data: Vec<SessionResource>,
    pub has_more: bool,
    pub first_id: Option<String>,
    pub last_id: Option<String>,
}

/// `api.ts:338-342` -- `getBranchFromSession`: first `git_repository`
/// outcome's first branch.
pub fn get_branch_from_session(session: &SessionResource) -> Option<String> {
    session
        .session_context
        .outcomes
        .as_ref()?
        .iter()
        .find_map(|outcome| match outcome {
            Outcome::GitRepository { git_info } => git_info.branches.first().cloned(),
            Outcome::Other => None,
        })
}

// ---------------------------------------------------------------------------
// SessionResource -> CodeSession transform
// ---------------------------------------------------------------------------

/// `api.ts:145-175` -- `CodeSession` shape (schema-inferred).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeSession {
    pub id: String,
    pub title: String,
    pub description: String,
    pub status: String,
    pub repo: Option<CodeSessionRepo>,
    pub turns: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeSessionRepo {
    pub name: String,
    pub owner: CodeSessionOwner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeSessionOwner {
    pub login: String,
}

/// `api.ts:227-261` -- the transform inside `fetchCodeSessionsFromSessionsAPI`.
/// Title falls back to `Untitled` on null/empty (`||` truthiness), status is
/// passed through unvalidated, `description` is always empty, `turns` is
/// always empty, and the repo only materializes when the first git source has
/// a truthy URL that `parse_github_repository` can read.
pub fn session_to_code_session(session: &SessionResource) -> CodeSession {
    let repo = session
        .session_context
        .sources
        .iter()
        .find_map(|source| match source {
            SessionContextSource::GitRepository { url, revision, .. } => Some((url, revision)),
            _ => None,
        })
        .and_then(|(url, revision)| {
            if url.is_empty() {
                // `if (gitSource?.url)` -- falsy URL means no repo at all.
                return None;
            }
            let repo_path = parse_github_repository(url)?;
            let (owner, name) = repo_path.split_once('/')?;
            if owner.is_empty() || name.is_empty() {
                return None;
            }
            Some(CodeSessionRepo {
                name: name.to_string(),
                owner: CodeSessionOwner {
                    login: owner.to_string(),
                },
                default_branch: revision.clone().filter(|branch| !branch.is_empty()),
            })
        });

    CodeSession {
        id: session.id.clone(),
        title: session
            .title
            .clone()
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| "Untitled".to_string()),
        description: String::new(),
        status: session.session_status.clone(),
        repo,
        turns: Vec::new(),
        created_at: session.created_at.clone(),
        updated_at: session.updated_at.clone(),
    }
}

/// `api.ts:222-268` -- `fetchCodeSessionsFromSessionsAPI`'s status handling.
/// The non-200 message uses `statusText` only; thrown errors are rethrown
/// unwrapped (unlike `fetchEnvironments`). `ServerError` stands for the axios
/// rejection when `validateStatus` is the default (5xx), whose message shape
/// is `Request failed with status code {status}`.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionsFetchOutcome {
    Ok(Vec<SessionResource>),
    Status { status: u16, status_text: String },
    ServerError { status: u16 },
}

pub fn fetch_code_sessions_result(
    outcome: SessionsFetchOutcome,
) -> Result<Vec<CodeSession>, String> {
    match outcome {
        SessionsFetchOutcome::Ok(sessions) => {
            Ok(sessions.iter().map(session_to_code_session).collect())
        }
        SessionsFetchOutcome::Status { status_text, .. } => {
            // The `status !== 200` guard's message uses statusText only; a
            // 200 never reaches here in the legacy flow.
            Err(format!("Failed to fetch code sessions: {status_text}"))
        }
        SessionsFetchOutcome::ServerError { status } => {
            Err(format!("Request failed with status code {status}"))
        }
    }
}

/// `api.ts:301-324` -- `fetchSession`'s mapping. `validateStatus: < 500`
/// means 4xx responses reach this code and 5xx reject as axios errors.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SessionFetchOutcome {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Ok(Box<SessionResource>),
    Status {
        status: u16,
        status_text: String,
        api_message: Option<String>,
    },
    ServerError {
        status: u16,
    },
}

pub fn fetch_session_result(
    session_id: &str,
    outcome: SessionFetchOutcome,
) -> Result<SessionResource, String> {
    match outcome {
        SessionFetchOutcome::Ok(session) => Ok(*session),
        SessionFetchOutcome::ServerError { status } => {
            Err(format!("Request failed with status code {status}"))
        }
        SessionFetchOutcome::Status {
            status,
            status_text,
            api_message,
        } => {
            if status == 404 {
                return Err(format!("Session not found: {session_id}"));
            }
            if status == 401 {
                return Err("Session expired. Please run /login to sign in again.".to_string());
            }
            Err(api_message
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| format!("Failed to fetch session: {status} {status_text}")))
        }
    }
}

// ---------------------------------------------------------------------------
// environment selection
// ---------------------------------------------------------------------------

/// `environmentSelection.ts:8-12`.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvironmentSelectionInfo {
    pub available_environments: Vec<EnvironmentResource>,
    pub selected_environment: Option<EnvironmentResource>,
    pub selected_environment_source: Option<String>,
}

/// `environmentSelection.ts:24-77`. `merged_default_environment_id` is
/// `getSettings_DEPRECATED()?.remote?.defaultEnvironmentId`; `source_default_id`
/// returns that same field for one named source (`None` when the source has
/// no value). Pure so the priority walk is testable without settings IO.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_environment_selection_info<F>(
    environments: Vec<EnvironmentResource>,
    merged_default_environment_id: Option<&str>,
    source_default_id: F,
) -> EnvironmentSelectionInfo
where
    F: Fn(&str) -> Option<String>,
{
    if environments.is_empty() {
        return EnvironmentSelectionInfo {
            available_environments: Vec::new(),
            selected_environment: None,
            selected_environment_source: None,
        };
    }

    // `environments.find(env => env.kind !== 'bridge') ?? environments[0]`
    let mut selected_environment = environments
        .iter()
        .find(|env| env.kind != "bridge")
        .cloned()
        .unwrap_or_else(|| environments[0].clone());
    let mut selected_environment_source: Option<String> = None;

    // `if (defaultEnvironmentId)` -- empty string is falsy.
    if let Some(default_id) = merged_default_environment_id.filter(|id| !id.is_empty()) {
        if let Some(matching) = environments
            .iter()
            .find(|env| env.environment_id == default_id)
        {
            selected_environment = matching.clone();
            // Lowest to highest priority... so the last match wins. The loop
            // runs in reverse and breaks, which is the same thing.
            for source in SETTING_SOURCES.iter().rev() {
                if *source == "flagSettings" {
                    continue;
                }
                if source_default_id(source).as_deref() == Some(default_id) {
                    selected_environment_source = Some((*source).to_string());
                    break;
                }
            }
        }
    }

    EnvironmentSelectionInfo {
        available_environments: environments,
        selected_environment: Some(selected_environment),
        selected_environment_source,
    }
}

// ---------------------------------------------------------------------------
// git remote parsing (detectRepository.ts, needed by the transform)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedRepository {
    pub host: String,
    pub owner: String,
    pub name: String,
}

/// `detectRepository.ts` -- `looksLikeRealHostname`: a dot, and a purely
/// alphabetic last segment (rejects SSH aliases like `github.com-work`).
pub fn looks_like_real_hostname(host: &str) -> bool {
    if !host.contains('.') {
        return false;
    }
    let Some(last_segment) = host.rsplit('.').next() else {
        return false;
    };
    !last_segment.is_empty() && last_segment.chars().all(|c| c.is_ascii_alphabetic())
}

fn ssh_remote_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^git@([^:]+):([^/]+)/([^/]+?)(?:\.git)?$").expect("ssh remote regex")
    })
}

fn url_remote_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(https?|ssh|git)://(?:[^@]+@)?([^/:]+(?::\d+)?)/([^/]+)/([^/]+?)(?:\.git)?$")
            .expect("url remote regex")
    })
}

/// `detectRepository.ts::parseGitRemote`. Faithful to the source regexes:
/// ssh form, url form (https/http/ssh/git), then `None`. Note the JS
/// behaviour copied here: once a regex matches, an unreal hostname returns
/// `None` rather than falling through to the next form.
pub fn parse_git_remote(input: &str) -> Option<ParsedRepository> {
    let trimmed = js_trim(input);

    if let Some(caps) = ssh_remote_regex().captures(trimmed) {
        let host = caps.get(1)?.as_str();
        let owner = caps.get(2)?.as_str();
        let name = caps.get(3)?.as_str();
        if !looks_like_real_hostname(host) {
            return None;
        }
        return Some(ParsedRepository {
            host: host.to_string(),
            owner: owner.to_string(),
            name: name.to_string(),
        });
    }

    if let Some(caps) = url_remote_regex().captures(trimmed) {
        let protocol = caps.get(1)?.as_str();
        let host_with_port = caps.get(2)?.as_str();
        let owner = caps.get(3)?.as_str();
        let name = caps.get(4)?.as_str();
        let host_without_port = host_with_port.split(':').next().unwrap_or("");
        if !looks_like_real_hostname(host_without_port) {
            return None;
        }
        // Only preserve the port for HTTP(S); ssh/git ports are not usable
        // for web URLs.
        let host = if protocol == "https" || protocol == "http" {
            host_with_port
        } else {
            host_without_port
        };
        return Some(ParsedRepository {
            host: host.to_string(),
            owner: owner.to_string(),
            name: name.to_string(),
        });
    }

    None
}

/// `detectRepository.ts::parseGitHubRepository`: `owner/repo` for
/// github.com only (GHE returns `None`), and a plain `owner/repo` short form
/// when the input has no scheme and no `@`.
pub fn parse_github_repository(input: &str) -> Option<String> {
    let trimmed = js_trim(input);

    if let Some(parsed) = parse_git_remote(trimmed) {
        if parsed.host != "github.com" {
            return None;
        }
        return Some(format!("{}/{}", parsed.owner, parsed.name));
    }

    if !trimmed.contains("://") && !trimmed.contains('@') && trimmed.contains('/') {
        let parts: Vec<&str> = trimmed.split('/').collect();
        if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
            let repo = parts[1].strip_suffix(".git").unwrap_or(parts[1]);
            return Some(format!("{}/{}", parts[0], repo));
        }
    }

    None
}

// ---------------------------------------------------------------------------
// gitBundle
// ---------------------------------------------------------------------------

/// `gitBundle.ts:28`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum BundleScope {
    All,
    Head,
    Squashed,
}

impl BundleScope {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            BundleScope::All => "all",
            BundleScope::Head => "head",
            BundleScope::Squashed => "squashed",
        }
    }
}

/// `gitBundle.ts:40`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum BundleFailReason {
    GitError,
    TooLarge,
    EmptyRepo,
}

impl BundleFailReason {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            BundleFailReason::GitError => "git_error",
            BundleFailReason::TooLarge => "too_large",
            BundleFailReason::EmptyRepo => "empty_repo",
        }
    }
}

/// `gitBundle.ts:30-38` -- the discriminated union, `failReason` optional.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum BundleUploadResult {
    Success {
        file_id: String,
        bundle_size_bytes: u64,
        scope: BundleScope,
        has_wip: bool,
    },
    Failure {
        error: String,
        fail_reason: Option<BundleFailReason>,
    },
}

/// `execFileNoThrowWithCwd`'s resolved shape (execa with `reject: false`).
#[derive(Debug, Clone, PartialEq)]
pub struct CommandOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The git subprocess + filesystem surface `gitBundle` uses. Real
/// implementations shell out to `git`; tests script the outputs.
pub trait GitRunner {
    /// `execFileNoThrowWithCwd(gitExe(), args, { cwd })` with
    /// `preserveOutputOnError: true`. Never throws; spawn failure surfaces as
    /// a non-zero `code` with `stderr` carrying the OS error.
    fn run(&self, args: &[&str], cwd: &Path) -> CommandOutput;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn file_size(&self, path: &Path) -> io::Result<u64>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    /// `generateTempFilePath('ccr-seed', '.bundle')`.
    fn temp_bundle_path(&self) -> PathBuf;
}

/// The `uploadFile(bundlePath, '_source_seed.bundle', config)` hand-off.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct UploadOutcome {
    pub success: bool,
    pub file_id: String,
    pub size: u64,
    pub error: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait BundleUploader {
    fn upload(&mut self, path: &Path, relative_path: &str) -> UploadOutcome;
}

/// The production `uploadFile(bundlePath, '_source_seed.bundle', config)` from
/// `gitBundle.ts:248`: the real Files API client
/// ([`crate::files_api::upload_file`]) rather than a scripted seam. Legacy
/// constructs `FilesApiConfig` from the session JWT; the caller passes the
/// same fields here, so the transport, retry schedule, size cap and multipart
/// shape are the Files API module's, not a second implementation.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FilesApiBundleUploader {
    pub config: crate::files_api::FilesApiConfig,
}

impl BundleUploader for FilesApiBundleUploader {
    fn upload(&mut self, path: &Path, relative_path: &str) -> UploadOutcome {
        let file_path = path.to_string_lossy().to_string();
        match crate::files_api::upload_file(&file_path, relative_path, &self.config) {
            crate::files_api::UploadResult::Success { file_id, size, .. } => UploadOutcome {
                success: true,
                file_id,
                size,
                error: None,
            },
            crate::files_api::UploadResult::Failure { error, .. } => UploadOutcome {
                success: false,
                file_id: String::new(),
                size: 0,
                error: Some(error),
            },
        }
    }
}

/// One `logEvent('tengu_ccr_bundle_upload', ...)` payload. The call site
/// forwards this to the analytics module; optional fields are absent for the
/// outcomes that do not set them in legacy.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BundleEvent {
    pub outcome: &'static str,
    pub max_bytes: Option<u64>,
    pub size_bytes: Option<u64>,
    pub scope: Option<&'static str>,
    pub has_wip: Option<bool>,
}

impl BundleEvent {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn empty_repo() -> Self {
        BundleEvent {
            outcome: "empty_repo",
            max_bytes: None,
            size_bytes: None,
            scope: None,
            has_wip: None,
        }
    }

    fn create_failed(reason: BundleFailReason, max_bytes: u64) -> Self {
        BundleEvent {
            outcome: reason.as_str(),
            max_bytes: Some(max_bytes),
            size_bytes: None,
            scope: None,
            has_wip: None,
        }
    }

    fn upload_failed() -> Self {
        BundleEvent {
            outcome: "failed",
            max_bytes: None,
            size_bytes: None,
            scope: None,
            has_wip: None,
        }
    }

    fn success(size_bytes: u64, scope: BundleScope, has_wip: bool) -> Self {
        BundleEvent {
            outcome: "success",
            max_bytes: None,
            size_bytes: Some(size_bytes),
            scope: Some(scope.as_str()),
            has_wip: Some(has_wip),
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum BundleCreateResult {
    // The created size is only used for the cap checks inside the fallback
    // chain; legacy's caller ignores it too (it reports `upload.size`).
    Ok {
        scope: BundleScope,
    },
    Failed {
        error: String,
        fail_reason: BundleFailReason,
    },
}

/// `findGitRoot` (`src/utils/git.ts`): walk up from `start` looking for a
/// `.git` entry (directory for a regular repo, file for worktree/submodule),
/// root directory included. Returns the lexically-resolved containing
/// directory. No LRU cache and no NFC normalization here (documented at the
/// module level).
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let absolute = lexical_absolute(start);

    let mut current: Option<&Path> = Some(absolute.as_path());
    while let Some(dir) = current {
        let candidate = dir.join(".git");
        if let Ok(metadata) = std::fs::metadata(&candidate) {
            if metadata.is_dir() || metadata.is_file() {
                return Some(dir.to_path_buf());
            }
        }
        current = dir.parent();
    }
    None
}

/// `path.resolve`-style lexical absolutization (no symlink resolution).
fn lexical_absolute(start: &Path) -> PathBuf {
    let base = if start.is_absolute() {
        start.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(start),
            Err(_) => start.to_path_buf(),
        }
    };
    let mut out = PathBuf::new();
    for component in base.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Git executable name: `gitExe()` resolves via PATH with a `'git'` fallback;
/// `Command::new("git")` does the same lookup at spawn time.
pub const GIT_EXE: &str = "git";

/// Real subprocess runner. `git` is looked up on PATH, matching `gitExe()`'s
/// `whichSync('git') || 'git'`.
pub struct RealGitRunner;

impl GitRunner for RealGitRunner {
    fn run(&self, args: &[&str], cwd: &Path) -> CommandOutput {
        match Command::new(GIT_EXE).args(args).current_dir(cwd).output() {
            Ok(output) => CommandOutput {
                code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            },
            Err(error) => CommandOutput {
                code: -1,
                stdout: String::new(),
                stderr: error.to_string(),
            },
        }
    }

    fn file_size(&self, path: &Path) -> io::Result<u64> {
        std::fs::metadata(path).map(|metadata| metadata.len())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    fn temp_bundle_path(&self) -> PathBuf {
        std::env::temp_dir().join(format!("ccr-seed-{}.bundle", random_uuid_v4()))
    }
}

/// `crypto.randomUUID()` shape (`xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx`,
/// lowercase hex). Uses `getrandom` like the rest of the Rust tree.
fn random_uuid_v4() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        // Extremely unlikely; keep the path unique anyway.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let pid = u64::from(std::process::id());
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        bytes[..8].copy_from_slice(&nanos.to_le_bytes());
        bytes[8..].copy_from_slice(&(pid ^ count).to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut hex = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            hex.push('-');
        }
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// `gitBundle.ts:152-292` -- `createAndUploadGitBundle`.
///
/// `max_bytes_override` is the GrowthBook value at the call site
/// (`tengu_ccr_bundle_max_bytes`); `None` means the 100MB default.
/// `on_event` receives the analytics payloads; `on_debug` receives the
/// `logForDebugging` lines. Emission order matches the legacy call order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_and_upload_git_bundle<R: GitRunner, U: BundleUploader>(
    runner: &R,
    uploader: &mut U,
    cwd: &Path,
    max_bytes_override: Option<u64>,
    on_event: &mut dyn FnMut(&BundleEvent),
    on_debug: &mut dyn FnMut(&str),
) -> BundleUploadResult {
    let Some(git_root) = find_git_root(cwd) else {
        return BundleUploadResult::Failure {
            error: NOT_A_GIT_REPO_ERROR.to_string(),
            fail_reason: None,
        };
    };

    // Sweep stale refs from a crashed prior run before --all bundles them.
    // Runs before the empty-repo check so it's never skipped by an early
    // return.
    for reference in [SEED_STASH_REF, SEED_ROOT_REF] {
        runner.run(&["update-ref", "-d", reference], &git_root);
    }

    // `git bundle create` refuses to create an empty bundle (exit 128), and
    // `stash create` fails with "You do not have the initial commit yet".
    // Check for any refs (not just HEAD).
    let ref_check = runner.run(&["for-each-ref", "--count=1", "refs/"], &git_root);
    if ref_check.code == 0 && ref_check.stdout.trim().is_empty() {
        on_event(&BundleEvent::empty_repo());
        return BundleUploadResult::Failure {
            error: EMPTY_REPO_ERROR.to_string(),
            fail_reason: Some(BundleFailReason::EmptyRepo),
        };
    }

    // stash create writes a dangling commit; untracked files excluded.
    let stash_result = runner.run(&["stash", "create"], &git_root);
    let wip_stash_sha = if stash_result.code == 0 {
        stash_result.stdout.trim().to_string()
    } else {
        String::new()
    };
    let has_wip = !wip_stash_sha.is_empty();
    if stash_result.code != 0 {
        on_debug(&format!(
            "[gitBundle] git stash create failed ({}), proceeding without WIP: {}",
            stash_result.code,
            slice_utf16_units(&stash_result.stderr, 200)
        ));
    } else if has_wip {
        on_debug(&format!(
            "[gitBundle] Captured WIP as stash {wip_stash_sha}"
        ));
        runner.run(&["update-ref", SEED_STASH_REF, &wip_stash_sha], &git_root);
    }

    let bundle_path = runner.temp_bundle_path();

    let result = run_bundle_body(
        runner,
        uploader,
        &git_root,
        &bundle_path,
        has_wip,
        max_bytes_override,
        on_event,
        on_debug,
    );

    // finally: always delete the bundle path (a no-op failure when git never
    // created it is expected and logged) and sweep the refs.
    if runner.remove_file(&bundle_path).is_err() {
        on_debug(&format!(
            "[gitBundle] Could not delete {} (non-fatal)",
            bundle_path.display()
        ));
    }
    for reference in [SEED_STASH_REF, SEED_ROOT_REF] {
        runner.run(&["update-ref", "-d", reference], &git_root);
    }

    result
}

#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn run_bundle_body<R: GitRunner, U: BundleUploader>(
    runner: &R,
    uploader: &mut U,
    git_root: &Path,
    bundle_path: &Path,
    has_wip: bool,
    max_bytes_override: Option<u64>,
    on_event: &mut dyn FnMut(&BundleEvent),
    on_debug: &mut dyn FnMut(&str),
) -> BundleUploadResult {
    let max_bytes = max_bytes_override.unwrap_or(DEFAULT_BUNDLE_MAX_BYTES);

    let bundle = bundle_with_fallback(runner, git_root, bundle_path, max_bytes, has_wip, on_debug);
    let scope = match bundle {
        BundleCreateResult::Ok { scope } => scope,
        BundleCreateResult::Failed { error, fail_reason } => {
            on_debug(&format!("[gitBundle] {error}"));
            on_event(&BundleEvent::create_failed(fail_reason, max_bytes));
            return BundleUploadResult::Failure {
                error,
                fail_reason: Some(fail_reason),
            };
        }
    };

    let upload = uploader.upload(bundle_path, SEED_BUNDLE_RELATIVE_PATH);
    if !upload.success {
        on_event(&BundleEvent::upload_failed());
        return BundleUploadResult::Failure {
            error: upload.error.unwrap_or_default(),
            fail_reason: None,
        };
    }

    on_debug(&format!(
        "[gitBundle] Uploaded {} bytes as file_id {}",
        upload.size, upload.file_id
    ));
    on_event(&BundleEvent::success(upload.size, scope, has_wip));
    BundleUploadResult::Success {
        file_id: upload.file_id,
        bundle_size_bytes: upload.size,
        scope,
        has_wip,
    }
}

/// `gitBundle.ts:50-146` -- `_bundleWithFallback`: `--all` -> `HEAD` ->
/// squashed-root, each bounded by `max_bytes` (`<=` passes). `has_stash`
/// becomes the extra `refs/seed/stash` ref on the `--all`/`HEAD` bundles and
/// picks the stash tree for the squashed tier.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn bundle_with_fallback<R: GitRunner>(
    runner: &R,
    git_root: &Path,
    bundle_path: &Path,
    max_bytes: u64,
    has_stash: bool,
    on_debug: &mut dyn FnMut(&str),
) -> BundleCreateResult {
    let bundle_path_str = bundle_path.to_string_lossy().to_string();
    let mk_bundle = |base: &str| -> CommandOutput {
        let mut args = vec!["bundle", "create", bundle_path_str.as_str(), base];
        if has_stash {
            args.push(SEED_STASH_REF);
        }
        runner.run(&args, git_root)
    };

    let all_result = mk_bundle("--all");
    if all_result.code != 0 {
        return BundleCreateResult::Failed {
            error: format!(
                "git bundle create --all failed ({}): {}",
                all_result.code,
                slice_utf16_units(&all_result.stderr, 200)
            ),
            fail_reason: BundleFailReason::GitError,
        };
    }
    let all_size = match runner.file_size(bundle_path) {
        Ok(size) => size,
        Err(error) => {
            // Legacy rejects here (stat throws through the single `finally`).
            // Surfacing it as a git_error failure keeps the caller's error
            // path non-panicking; unreachable without a real stat failure.
            return BundleCreateResult::Failed {
                error: error.to_string(),
                fail_reason: BundleFailReason::GitError,
            };
        }
    };
    if all_size <= max_bytes {
        return BundleCreateResult::Ok {
            scope: BundleScope::All,
        };
    }

    on_debug(&format!(
        "[gitBundle] --all bundle is {}MB (> {}MB), retrying HEAD-only",
        js_to_fixed(all_size as f64 / 1024.0 / 1024.0, 1),
        js_to_fixed(max_bytes as f64 / 1024.0 / 1024.0, 0)
    ));

    let head_result = mk_bundle("HEAD");
    if head_result.code != 0 {
        return BundleCreateResult::Failed {
            error: format!(
                "git bundle create HEAD failed ({}): {}",
                head_result.code,
                slice_utf16_units(&head_result.stderr, 200)
            ),
            fail_reason: BundleFailReason::GitError,
        };
    }
    let head_size = match runner.file_size(bundle_path) {
        Ok(size) => size,
        Err(error) => {
            return BundleCreateResult::Failed {
                error: error.to_string(),
                fail_reason: BundleFailReason::GitError,
            };
        }
    };
    if head_size <= max_bytes {
        return BundleCreateResult::Ok {
            scope: BundleScope::Head,
        };
    }

    on_debug(&format!(
        "[gitBundle] HEAD bundle is {}MB, retrying squashed-root",
        js_to_fixed(head_size as f64 / 1024.0 / 1024.0, 1)
    ));

    let tree_ref = if has_stash {
        "refs/seed/stash^{tree}"
    } else {
        "HEAD^{tree}"
    };
    let commit_tree = runner.run(&["commit-tree", tree_ref, "-m", "seed"], git_root);
    if commit_tree.code != 0 {
        return BundleCreateResult::Failed {
            error: format!(
                "git commit-tree failed ({}): {}",
                commit_tree.code,
                slice_utf16_units(&commit_tree.stderr, 200)
            ),
            fail_reason: BundleFailReason::GitError,
        };
    }
    let squashed_sha = commit_tree.stdout.trim().to_string();
    runner.run(&["update-ref", SEED_ROOT_REF, &squashed_sha], git_root);

    let squash_result = runner.run(
        &["bundle", "create", bundle_path_str.as_str(), SEED_ROOT_REF],
        git_root,
    );
    if squash_result.code != 0 {
        return BundleCreateResult::Failed {
            error: format!(
                "git bundle create refs/seed/root failed ({}): {}",
                squash_result.code,
                slice_utf16_units(&squash_result.stderr, 200)
            ),
            fail_reason: BundleFailReason::GitError,
        };
    }
    let squash_size = match runner.file_size(bundle_path) {
        Ok(size) => size,
        Err(error) => {
            return BundleCreateResult::Failed {
                error: error.to_string(),
                fail_reason: BundleFailReason::GitError,
            };
        }
    };
    if squash_size <= max_bytes {
        return BundleCreateResult::Ok {
            scope: BundleScope::Squashed,
        };
    }

    BundleCreateResult::Failed {
        error: REPO_TOO_LARGE_ERROR.to_string(),
        fail_reason: BundleFailReason::TooLarge,
    }
}

// ---------------------------------------------------------------------------
// teleport.tsx -- resume, validation, and remote-session transport
// ---------------------------------------------------------------------------
//
// `src/utils/teleport.tsx` (1225 lines) is the caller of the directory this
// module already ports. The ten exports below keep legacy's user-visible
// strings, URL paths, header order, pagination caps and failure modes. The
// two halves are deliberately separate:
//
// * the git/transcript half takes the existing [`GitRunner`] seam, so local
//   checks and branch checkout run against real git in production and against
//   scripted output in tests;
// * the transport half takes [`TeleportTransport`], so every API call is
//   exercised by a recording mock with no socket.
//
// Deferred because the peer machinery does not exist (each is named at its
// call site): OAuth token refresh, `getOrganizationUUID`'s profile-network
// fallback, `generateTitleAndBranch`'s Haiku call (the fallback title/branch
// is used), GrowthBook bundle gates and the git-bundle uploader (a caller may
// pass an already-uploaded `file_id`), and the Ink prerequisite dialog.

/// `teleport.tsx:430-441` -- the policy refusal from `teleportResumeCodeSession`.
pub const TELEPORT_RESUME_POLICY_ERROR: &str =
    "Remote sessions are disabled by your organization's policy.";
/// `teleport.tsx:440` -- no OAuth access token.
pub const TELEPORT_NO_ACCESS_TOKEN_ERROR: &str = WEB_SESSION_AUTH_ERROR;
/// `teleport.tsx:450`.
pub const TELEPORT_NO_ORG_UUID_FOR_SESSION_ERROR: &str =
    "Unable to get organization UUID for constructing session URL";
/// `teleport.tsx:584` / `:614`.
pub const TELEPORT_FETCH_LOGS_ERROR: &str = "Failed to fetch session logs";
/// `teleport.tsx:178` -- `validateGitState`'s message, verbatim.
pub const TELEPORT_GIT_NOT_CLEAN_ERROR: &str = "Git working directory is not clean. Please commit or stash your changes before using --teleport.";
/// `teleport.tsx:56` -- the suggestion system message when checkout succeeded.
pub const TELEPORT_RESUMED_SYSTEM_MESSAGE: &str = "Session resumed";
/// `teleport.tsx:611` -- `/status` hint appended to a 404.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TELEPORT_STATUS_HINT: &str = "Run /status in Claude Code to check your account.";
/// `teleport.tsx:68` -- the meta user notice. `{cwd}` is the updated working
/// directory (`getOriginalCwd()` in legacy).
pub const TELEPORT_RESUME_NOTICE: &str = "This session is being continued from another machine. Application state may have changed. The updated working directory is {cwd}";

/// `--teleport` with no value opens the interactive picker in legacy
/// (`main.tsx:3511-3520`). This host has no picker, so it refuses by name
/// instead of pretending the flag did something.
pub const TELEPORT_INTERACTIVE_REFUSAL: &str = "Error: --teleport without a session id requires the interactive session picker, which this host does not implement. Pass a session id: codeness --teleport <session-id>.";

/// The two shapes of `--teleport [session]` (`main.tsx:3510-3525`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeleportArg<'a> {
    /// Bare `--teleport` (clap's `default_missing_value = ""`).
    Interactive,
    /// A session id. Legacy treats every non-empty string as an id; it does
    /// not parse URLs or aliases here.
    Session(&'a str),
}

pub fn route_teleport_arg(value: &str) -> TeleportArg<'_> {
    if value.is_empty() {
        TeleportArg::Interactive
    } else {
        TeleportArg::Session(value)
    }
}

/// `TeleportOperationError` (`src/utils/errors.ts`): a message plus the
/// red/`Error: ` formatted line the CLI prints and embeds in the resume
/// system message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeleportOperationError {
    pub message: String,
    pub formatted_message: String,
}

impl TeleportOperationError {
    pub fn new(message: impl Into<String>, formatted_message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            formatted_message: formatted_message.into(),
        }
    }

    /// Legacy's catch-all: `new TeleportOperationError(err.message, chalk.red(\`Error: ${err.message}\n\`))`.
    pub fn wrapped(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            formatted_message: format!("Error: {message}\n"),
            message,
        }
    }
}

impl std::fmt::Display for TeleportOperationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TeleportOperationError {}

/// `TeleportProgressStep` (`teleport.tsx:47`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeleportProgressStep {
    Validating,
    FetchingLogs,
    FetchingBranch,
    CheckingOut,
    Done,
}

/// `TeleportRemoteResponse` (`conversationRecovery.ts`): raw transcript entries
/// plus the branch the session's outcome points at.
#[derive(Debug, Clone, PartialEq)]
pub struct TeleportRemoteResponse {
    pub log: Vec<Value>,
    pub branch: Option<String>,
}

/// `TeleportResult` (`teleport.tsx:43`): what the resume path consumes.
#[derive(Debug, Clone)]
pub struct TeleportResult {
    pub messages: Vec<Message>,
    pub rich_history: Vec<RichMessage>,
    pub branch_name: String,
    pub branch_error: Option<TeleportOperationError>,
}

#[derive(Debug, Clone)]
pub struct TeleportResumeMessages {
    pub messages: Vec<Message>,
    pub rich_history: Vec<RichMessage>,
}

// ---- local git validation -------------------------------------------------

/// `teleport.tsx:172-181` -- `validateGitState`.
///
/// `git --no-optional-locks status --porcelain -uno`: untracked files are
/// ignored because a branch switch keeps them. Legacy does not inspect the
/// exit code, so a failed status still counts as clean when stdout is empty.
pub fn validate_git_state<R: GitRunner + ?Sized>(
    runner: &R,
    cwd: &Path,
) -> Result<(), TeleportOperationError> {
    let status = runner.run(
        &["--no-optional-locks", "status", "--porcelain", "-uno"],
        cwd,
    );
    if status.stdout.trim().is_empty() {
        Ok(())
    } else {
        Err(TeleportOperationError::new(
            TELEPORT_GIT_NOT_CLEAN_ERROR,
            format!("Error: {TELEPORT_GIT_NOT_CLEAN_ERROR}\n"),
        ))
    }
}

/// `detectRepository.ts:32-59` -- `detectCurrentRepositoryWithHost`.
///
/// Legacy reads `[remote "origin"] url` from `.git/config` (falling back to
/// the worktree's commondir). `git config --get remote.origin.url` is the same
/// value and resolves the worktree/common-dir split itself, so the fallback is
/// not duplicated here.
pub fn detect_current_repository<R: GitRunner + ?Sized>(
    runner: &R,
    cwd: &Path,
) -> Option<ParsedRepository> {
    let root = find_git_root(cwd)?;
    let output = runner.run(&["config", "--get", "remote.origin.url"], &root);
    if output.code != 0 {
        return None;
    }
    let url = js_trim(&output.stdout);
    if url.is_empty() {
        return None;
    }
    parse_git_remote(url)
}

/// `RepoValidationResult` (`teleport.tsx:349-358`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoValidationStatus {
    Match,
    Mismatch,
    NotInRepo,
    NoRepoRequired,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoValidationResult {
    pub status: RepoValidationStatus,
    pub session_repo: Option<String>,
    pub current_repo: Option<String>,
    pub session_host: Option<String>,
    pub current_host: Option<String>,
    pub error_message: Option<String>,
}

impl RepoValidationResult {
    fn status(status: RepoValidationStatus) -> Self {
        Self {
            status,
            session_repo: None,
            current_repo: None,
            session_host: None,
            current_host: None,
            error_message: None,
        }
    }
}

fn strip_port(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => host,
    }
}

/// `teleport.tsx:367-421` -- `validateSessionRepository`.
///
/// The `error` status exists in legacy for a thrown detector; the pure port
/// has no throwing leg, so it is not produced here. Host/repo comparisons are
/// case-insensitive and host ports are stripped first, exactly like legacy.
pub fn validate_session_repository(
    session_data: &SessionResource,
    current: Option<&ParsedRepository>,
) -> RepoValidationResult {
    let current_repo = current.map(|repo| format!("{}/{}", repo.owner, repo.name));
    let git_source = session_data
        .session_context
        .sources
        .iter()
        .find_map(|source| match source {
            SessionContextSource::GitRepository { url, .. } => Some(url.as_str()),
            _ => None,
        });
    let Some(url) = git_source.filter(|url| !url.is_empty()) else {
        return RepoValidationResult::status(RepoValidationStatus::NoRepoRequired);
    };
    let session_parsed = parse_git_remote(url);
    let session_repo = session_parsed
        .as_ref()
        .map(|repo| format!("{}/{}", repo.owner, repo.name))
        .or_else(|| parse_github_repository(url));
    let Some(session_repo) = session_repo else {
        return RepoValidationResult::status(RepoValidationStatus::NoRepoRequired);
    };

    let Some(current) = current else {
        return RepoValidationResult {
            status: RepoValidationStatus::NotInRepo,
            session_repo: Some(session_repo),
            current_repo: None,
            session_host: session_parsed.as_ref().map(|repo| repo.host.clone()),
            current_host: None,
            error_message: None,
        };
    };

    let repo_match = current_repo
        .as_deref()
        .is_some_and(|current| current.eq_ignore_ascii_case(&session_repo));
    let host_match = session_parsed.as_ref().is_none_or(|session_repo| {
        strip_port(&current.host.to_lowercase()) == strip_port(&session_repo.host.to_lowercase())
    });
    if repo_match && host_match {
        return RepoValidationResult {
            status: RepoValidationStatus::Match,
            session_repo: Some(session_repo),
            current_repo,
            session_host: None,
            current_host: None,
            error_message: None,
        };
    }
    RepoValidationResult {
        status: RepoValidationStatus::Mismatch,
        session_repo: Some(session_repo),
        current_repo,
        session_host: session_parsed.as_ref().map(|repo| repo.host.clone()),
        current_host: Some(current.host.clone()),
        error_message: None,
    }
}

// ---- branch checkout ------------------------------------------------------

/// `teleport.tsx:287-292` -- `getCurrentBranch`.
pub fn current_branch<R: GitRunner + ?Sized>(runner: &R, cwd: &Path) -> String {
    runner
        .run(&["branch", "--show-current"], cwd)
        .stdout
        .trim()
        .to_string()
}

/// `teleport.tsx:187-209` -- `fetchFromOrigin`. Failures are logged only; the
/// `refspec` retry fetches the bare ref when the local-branch mapping failed.
fn fetch_from_origin<R: GitRunner + ?Sized>(
    runner: &R,
    cwd: &Path,
    branch: &str,
    on_debug: &mut dyn FnMut(&str),
) {
    let fetch = runner.run(&["fetch", "origin", &format!("{branch}:{branch}")], cwd);
    if fetch.code == 0 {
        return;
    }
    if fetch.stderr.contains("refspec") {
        on_debug(&format!(
            "Specific branch fetch failed, trying to fetch ref: {branch}"
        ));
        let ref_fetch = runner.run(&["fetch", "origin", branch], cwd);
        if ref_fetch.code != 0 {
            on_debug(&format!(
                "Failed to fetch from remote origin: {}",
                ref_fetch.stderr
            ));
        }
    } else {
        on_debug(&format!(
            "Failed to fetch from remote origin: {}",
            fetch.stderr
        ));
    }
}

/// `teleport.tsx:215-246` -- `ensureUpstreamIsSet`. Every failure is debug-only.
fn ensure_upstream_is_set<R: GitRunner + ?Sized>(
    runner: &R,
    cwd: &Path,
    branch_name: &str,
    on_debug: &mut dyn FnMut(&str),
) {
    let upstream = format!("{branch_name}@{{upstream}}");
    if runner
        .run(&["rev-parse", "--abbrev-ref", &upstream], cwd)
        .code
        == 0
    {
        on_debug(&format!("Branch '{branch_name}' already has upstream set"));
        return;
    }
    let remote_ref = format!("origin/{branch_name}");
    if runner
        .run(&["rev-parse", "--verify", &remote_ref], cwd)
        .code
        != 0
    {
        on_debug(&format!(
            "Remote branch '{remote_ref}' does not exist, skipping upstream setup"
        ));
        return;
    }
    on_debug(&format!(
        "Setting upstream for '{branch_name}' to '{remote_ref}'"
    ));
    let set = runner.run(
        &["branch", "--set-upstream-to", &remote_ref, branch_name],
        cwd,
    );
    if set.code != 0 {
        on_debug(&format!(
            "Failed to set upstream for '{branch_name}': {}",
            set.stderr
        ));
    } else {
        on_debug(&format!("Successfully set upstream for '{branch_name}'"));
    }
}

/// `teleport.tsx:251-282` -- `checkoutBranch`, with the same three attempts:
/// local branch, `-b --track origin/<branch>`, then `--track origin/<branch>`.
fn checkout_branch<R: GitRunner + ?Sized>(
    runner: &R,
    cwd: &Path,
    branch_name: &str,
    on_debug: &mut dyn FnMut(&str),
) -> Result<(), TeleportOperationError> {
    let mut checkout = runner.run(&["checkout", branch_name], cwd);
    if checkout.code != 0 {
        on_debug(&format!(
            "Local checkout failed, trying to checkout from origin: {}",
            checkout.stderr
        ));
        let remote_ref = format!("origin/{branch_name}");
        checkout = runner.run(
            &["checkout", "-b", branch_name, "--track", &remote_ref],
            cwd,
        );
        if checkout.code != 0 {
            on_debug(&format!(
                "Remote checkout with -b failed, trying without -b: {}",
                checkout.stderr
            ));
            checkout = runner.run(&["checkout", "--track", &remote_ref], cwd);
        }
    }
    if checkout.code != 0 {
        return Err(TeleportOperationError::new(
            format!(
                "Failed to checkout branch '{branch_name}': {}",
                checkout.stderr
            ),
            format!("Failed to checkout branch '{branch_name}'\n"),
        ));
    }
    ensure_upstream_is_set(runner, cwd, branch_name, on_debug);
    Ok(())
}

/// `checkOutTeleportedSessionBranch` (`teleport.tsx:315-344`). A checkout
/// failure is non-fatal: the caller resumes on whatever branch is current and
/// embeds the error in the resume system message.
pub fn check_out_teleported_session_branch<R: GitRunner + ?Sized>(
    runner: &R,
    cwd: &Path,
    branch: Option<&str>,
    mut on_debug: impl FnMut(&str),
) -> (String, Option<TeleportOperationError>) {
    let current = current_branch(runner, cwd);
    on_debug(&format!("Current branch before teleport: '{current}'"));
    if let Some(branch) = branch {
        on_debug(&format!("Switching to branch '{branch}'..."));
        fetch_from_origin(runner, cwd, branch, &mut on_debug);
        if let Err(error) = checkout_branch(runner, cwd, branch, &mut on_debug) {
            let branch_name = current_branch(runner, cwd);
            return (branch_name, Some(error));
        }
        let branch_name = current_branch(runner, cwd);
        on_debug(&format!("Branch after checkout: '{branch_name}'"));
        return (branch_name, None);
    }
    on_debug("No branch specified, staying on current branch");
    (current_branch(runner, cwd), None)
}

// ---- transcript transformation -------------------------------------------

fn entry_string<'a>(entry: &'a Value, key: &str) -> Option<&'a str> {
    entry.get(key).and_then(Value::as_str)
}

/// `isTranscriptMessage` (`sessionStorage.ts:139-146`): user, assistant,
/// attachment and system entries only. Sidechain entries are filtered at the
/// same point by the teleport caller (`teleport.tsx:589`).
pub fn is_teleport_transcript_entry(entry: &Value) -> bool {
    if entry
        .get("isSidechain")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    matches!(
        entry_string(entry, "type"),
        Some("user" | "assistant" | "attachment" | "system")
    )
}

fn block_from_json(block: &Value) -> Option<ContentBlock> {
    match block.get("type").and_then(Value::as_str)? {
        "codeness_responses_reasoning" => Some(ContentBlock::ResponsesReasoning(
            crate::api::ResponsesReasoningItem::from_storage(block)
                .unwrap_or_else(|_| crate::api::ResponsesReasoningItem::unusable()),
        )),
        "text" => Some(ContentBlock::Text(
            block.get("text").and_then(Value::as_str)?.to_string(),
        )),
        "thinking" => Some(ContentBlock::Thinking {
            thinking: block
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            signature: block
                .get("signature")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }),
        "redacted_thinking" => Some(ContentBlock::RedactedThinking {
            data: block
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }),
        "tool_use" => {
            let id = block.get("id").and_then(Value::as_str)?.to_string();
            let name = block.get("name").and_then(Value::as_str)?.to_string();
            let input = block.get("input").cloned().unwrap_or(Value::Null);
            Some(ContentBlock::ToolUse(ToolCall { id, name, input }))
        }
        "tool_result" => {
            let id = block
                .get("tool_use_id")
                .and_then(Value::as_str)?
                .to_string();
            let content = match block.get("content") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Array(blocks)) => blocks
                    .iter()
                    .filter_map(|block| block.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(""),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            let is_error = block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result = if is_error {
                ToolResult::sent(id, content, true)
            } else {
                ToolResult::success(id, content)
            };
            Some(ContentBlock::ToolResult(result))
        }
        "image" => {
            let source = block.get("source")?;
            let url = match source.get("type").and_then(Value::as_str) {
                Some("base64") => format!(
                    "data:{};base64,{}",
                    source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png"),
                    source
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                ),
                Some("url") => source
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                _ => return None,
            };
            Some(ContentBlock::Image(url))
        }
        "document" => {
            let source = block.get("source")?;
            if source.get("type").and_then(Value::as_str) != Some("base64") {
                return None;
            }
            Some(ContentBlock::Document {
                media_type: source
                    .get("media_type")
                    .and_then(Value::as_str)
                    .unwrap_or("application/pdf")
                    .to_string(),
                data: source
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
        }
        _ => None,
    }
}

fn blocks_from_content(content: Option<&Value>) -> Vec<ContentBlock> {
    match content {
        Some(Value::String(text)) => vec![ContentBlock::Text(text.clone())],
        Some(Value::Array(blocks)) => blocks.iter().filter_map(block_from_json).collect(),
        _ => Vec::new(),
    }
}

fn text_of_blocks(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Convert the filtered teleport log into the text and rich tracks legacy's
/// `deserializeMessages` consumes. Unknown block types are dropped, the same
/// way `session_jsonl::TranscriptEntry::replay_blocks` reports them.
pub fn teleport_log_to_messages(log: &[Value]) -> (Vec<Message>, Vec<RichMessage>) {
    let mut messages = Vec::new();
    let mut rich = Vec::new();
    for entry in log
        .iter()
        .filter(|entry| is_teleport_transcript_entry(entry))
    {
        let kind = entry_string(entry, "type").unwrap_or_default();
        let message = entry.get("message");
        let role = message
            .and_then(|message| message.get("role"))
            .and_then(Value::as_str)
            .unwrap_or(match kind {
                "system" => "system",
                _ => "user",
            });
        let content = message
            .and_then(|message| message.get("content"))
            .or_else(|| entry.get("content"));
        let blocks = blocks_from_content(content);
        let is_meta = entry
            .get("isMeta")
            .and_then(Value::as_bool)
            .or_else(|| {
                message
                    .and_then(|message| message.get("isMeta"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false)
            || kind == "attachment";
        messages.push(Message {
            role: role.to_string(),
            content: text_of_blocks(&blocks),
        });
        rich.push(RichMessage {
            role: role.to_string(),
            content: blocks,
            is_meta: is_meta.then_some(true),
        });
    }
    (messages, rich)
}

/// `createTeleportResumeSystemMessage` (`teleport.tsx:54-60`).
pub fn teleport_resume_system_message(branch_error: Option<&TeleportOperationError>) -> String {
    match branch_error {
        None => TELEPORT_RESUMED_SYSTEM_MESSAGE.to_string(),
        Some(error) => format!(
            "Session resumed without branch: {}",
            error.formatted_message
        ),
    }
}

/// `processMessagesForTeleportResume` (`teleport.tsx:301-308`).
///
/// The resume filters (unresolved tool_use, orphaned thinking, whitespace-only
/// assistant, interruption sentinel) reuse
/// [`session::deserialize_messages_for_resume`], the existing port of
/// `deserializeMessagesWithInterruptDetection`. The teleport notice is a meta
/// user turn followed by the system message, in legacy's order.
pub fn process_messages_for_teleport_resume(
    log: &[Value],
    branch_error: Option<&TeleportOperationError>,
    cwd: &str,
) -> TeleportResumeMessages {
    let (messages, rich) = teleport_log_to_messages(log);
    let deserialized = session::deserialize_messages_for_resume(&messages, &rich);

    let notice = TELEPORT_RESUME_NOTICE.replace("{cwd}", cwd);
    let system = teleport_resume_system_message(branch_error);

    let mut messages = deserialized.messages;
    messages.push(Message::user(&notice));
    messages.push(Message::system(system.clone()));

    let mut rich_history = deserialized.rich_history;
    rich_history.push(RichMessage::meta_user(notice));
    rich_history.push(RichMessage {
        role: "system".to_string(),
        content: vec![ContentBlock::Text(system)],
        is_meta: None,
    });

    TeleportResumeMessages {
        messages,
        rich_history,
    }
}

// ---- API transport --------------------------------------------------------

fn url_with_query(url: &str, params: &[(&str, String)]) -> String {
    if params.is_empty() {
        return url.to_string();
    }
    match reqwest::Url::parse(url) {
        Ok(mut parsed) => {
            {
                let mut pairs = parsed.query_pairs_mut();
                for (name, value) in params {
                    pairs.append_pair(name, value);
                }
                pairs.finish();
            }
            parsed.to_string()
        }
        Err(_) => url.to_string(),
    }
}

fn oauth_org_headers(access_token: &str, org_uuid: &str) -> Vec<(&'static str, String)> {
    let mut headers = get_oauth_headers(access_token).to_vec();
    headers.push(("x-organization-uuid", org_uuid.to_string()));
    headers
}

fn decode_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Option<T> {
    serde_json::from_slice(body).ok()
}

/// `sessionIngress.ts:291-415` -- `getTeleportEvents` (CCR v2).
///
/// `null` means "fall back to session-ingress": 404 on the first page, any
/// non-200, an invalid shape or a transport error. A 401 is the one hard
/// error. The cursor is opaque and echoed until `next_cursor` is absent/null;
/// 100 pages × 1000 events is the loop cap.
pub fn get_teleport_events<H: TeleportTransport + ?Sized>(
    transport: &H,
    base_api_url: &str,
    session_id: &str,
    access_token: &str,
    org_uuid: &str,
    mut debug: impl FnMut(String),
) -> Result<Option<Vec<Value>>, TeleportOperationError> {
    let base_url = format!("{base_api_url}/v1/code/sessions/{session_id}/teleport-events");
    let headers = oauth_org_headers(access_token, org_uuid);
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0usize;
    const MAX_PAGES: usize = 100;

    while pages < MAX_PAGES {
        let mut params = vec![("limit", "1000".to_string())];
        if let Some(cursor) = &cursor {
            params.push(("cursor", cursor.clone()));
        }
        let url = url_with_query(&base_url, &params);
        let response = match transport.send(
            &TeleportHttpRequest::get(&url, &headers).with_timeout(Duration::from_millis(20_000)),
        ) {
            Ok(response) => response,
            Err((_kind, message)) => {
                debug(format!("Teleport events fetch failed: {message}"));
                return Ok(None);
            }
        };
        if response.status == 404 {
            debug(format!(
                "[teleport] Session {session_id} not found (page {pages})"
            ));
            return Ok(if pages == 0 { None } else { Some(all) });
        }
        if response.status == 401 {
            return Err(TeleportOperationError::wrapped(
                "Your session has expired. Please run /login to sign in again.",
            ));
        }
        if response.status != 200 {
            debug(format!(
                "Teleport events returned {}: {}",
                response.status,
                String::from_utf8_lossy(&response.body)
            ));
            return Ok(None);
        }
        let Some(value) = decode_body::<Value>(&response.body) else {
            debug("Teleport events invalid response shape".to_string());
            return Ok(None);
        };
        let Some(data) = value.get("data").and_then(Value::as_array) else {
            debug("Teleport events invalid response shape".to_string());
            return Ok(None);
        };
        for event in data {
            if let Some(payload) = event.get("payload")
                && !payload.is_null()
            {
                all.push(payload.clone());
            }
        }
        pages += 1;
        match value.get("next_cursor").and_then(Value::as_str) {
            Some(next) if !next.is_empty() => cursor = Some(next.to_string()),
            _ => break,
        }
    }
    if pages >= MAX_PAGES {
        debug(format!(
            "Teleport events hit page cap ({MAX_PAGES}) for {session_id}"
        ));
    }
    debug(format!(
        "[teleport] Fetched {} events over {pages} page(s) for {session_id}",
        all.len()
    ));
    Ok(Some(all))
}

/// `sessionIngress.ts:420-485` -- `getSessionLogsViaOAuth`.
///
/// 200 returns `loglines`; 404 returns an empty list (legacy distinguishes
/// "no logs" from "fetch failed"); 401 is a hard error; everything else is
/// `null`.
pub fn get_session_logs_via_oauth<H: TeleportTransport + ?Sized>(
    transport: &H,
    base_api_url: &str,
    session_id: &str,
    access_token: &str,
    org_uuid: &str,
    after_last_compact: bool,
    mut debug: impl FnMut(String),
) -> Result<Option<Vec<Value>>, TeleportOperationError> {
    let base_url = format!("{base_api_url}/v1/session_ingress/session/{session_id}");
    let params: Vec<(&str, String)> = if after_last_compact {
        vec![("after_last_compact", "true".to_string())]
    } else {
        Vec::new()
    };
    let url = url_with_query(&base_url, &params);
    let headers = oauth_org_headers(access_token, org_uuid);
    let response = match transport
        .send(&TeleportHttpRequest::get(&url, &headers).with_timeout(Duration::from_millis(20_000)))
    {
        Ok(response) => response,
        Err((_kind, message)) => {
            debug(format!("Error fetching session logs: {message}"));
            return Ok(None);
        }
    };
    if response.status == 200 {
        let Some(value) = decode_body::<Value>(&response.body) else {
            debug("Invalid session logs response format".to_string());
            return Ok(None);
        };
        let Some(logs) = value.get("loglines").and_then(Value::as_array) else {
            debug("Invalid session logs response format".to_string());
            return Ok(None);
        };
        debug(format!(
            "Fetched {} session logs for session {session_id}",
            logs.len()
        ));
        return Ok(Some(logs.clone()));
    }
    if response.status == 404 {
        debug(format!("No existing logs for session {session_id}"));
        return Ok(Some(Vec::new()));
    }
    if response.status == 401 {
        return Err(TeleportOperationError::wrapped(
            "Your session has expired. Please run /login to sign in again.",
        ));
    }
    debug(format!(
        "Failed to fetch session logs: {} {}",
        response.status, response.status_text
    ));
    Ok(None)
}

/// `teleportFromSessionsAPI` (`teleport.tsx:565-616`).
pub fn teleport_from_sessions_api<H: TeleportTransport + ?Sized>(
    transport: &H,
    base_api_url: &str,
    session_id: &str,
    access_token: &str,
    org_uuid: &str,
    after_last_compact: bool,
    mut on_progress: Option<&mut dyn FnMut(TeleportProgressStep)>,
    session_data: Option<&SessionResource>,
    mut debug: impl FnMut(String),
) -> Result<TeleportRemoteResponse, TeleportOperationError> {
    if let Some(on_progress) = on_progress.as_deref_mut() {
        on_progress(TeleportProgressStep::FetchingLogs);
    }
    let mut logs = get_teleport_events(
        transport,
        base_api_url,
        session_id,
        access_token,
        org_uuid,
        |line| debug(line),
    )?;
    if logs.is_none() {
        debug("[teleport] v2 endpoint returned null, trying session-ingress".to_string());
        logs = get_session_logs_via_oauth(
            transport,
            base_api_url,
            session_id,
            access_token,
            org_uuid,
            after_last_compact,
            |line| debug(line),
        )?;
    }
    let Some(logs) = logs else {
        return Err(TeleportOperationError::wrapped(TELEPORT_FETCH_LOGS_ERROR));
    };
    let messages: Vec<Value> = logs
        .into_iter()
        .filter(is_teleport_transcript_entry)
        .collect();
    debug(format!(
        "[teleport] Filtered transcript to {} messages",
        messages.len()
    ));
    if let Some(on_progress) = on_progress.as_deref_mut() {
        on_progress(TeleportProgressStep::FetchingBranch);
    }
    let branch = session_data.and_then(get_branch_from_session);
    Ok(TeleportRemoteResponse {
        log: messages,
        branch,
    })
}

/// `pollRemoteSessionEvents` (`teleport.tsx:633-715`).
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PollRemoteSessionResponse {
    pub new_events: Vec<Value>,
    pub last_event_id: Option<String>,
    pub branch: Option<String>,
    pub session_status: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn poll_remote_session_events<H: TeleportTransport + ?Sized>(
    transport: &H,
    base_api_url: &str,
    session_id: &str,
    access_token: Option<&str>,
    org_uuid: Option<&str>,
    after_id: Option<&str>,
    skip_metadata: bool,
    mut debug: impl FnMut(String),
) -> Result<PollRemoteSessionResponse, String> {
    let Some(access_token) = access_token.filter(|token| !token.is_empty()) else {
        return Err("No access token for polling".to_string());
    };
    let Some(org_uuid) = org_uuid.filter(|uuid| !uuid.is_empty()) else {
        return Err("No org UUID for polling".to_string());
    };
    let headers = sessions_headers(access_token, org_uuid);
    let events_url = session_events_url(base_api_url, session_id);
    let mut sdk_messages = Vec::new();
    let mut cursor = after_id.map(str::to_string);
    const MAX_EVENT_PAGES: usize = 50;

    for _page in 0..MAX_EVENT_PAGES {
        let params: Vec<(&str, String)> = cursor
            .as_ref()
            .map(|cursor| vec![("after_id", cursor.clone())])
            .unwrap_or_default();
        let url = url_with_query(&events_url, &params);
        let response = transport
            .send(
                &TeleportHttpRequest::get(&url, &headers)
                    .with_timeout(Duration::from_millis(30_000)),
            )
            .map_err(|(_kind, message)| message)?;
        if response.status != 200 {
            // `axios.get` has no `validateStatus` here, so any 4xx/5xx rejects
            // with axios' `Request failed with status code N` message before
            // the `statusText` guard can run. That guard only catches a
            // 2xx-but-not-200 response.
            if response.status >= 400 {
                return Err(format!(
                    "Request failed with status code {}",
                    response.status
                ));
            }
            return Err(format!(
                "Failed to fetch session events: {}",
                response.status_text
            ));
        }
        let Some(value) = decode_body::<Value>(&response.body) else {
            return Err("Invalid events response".to_string());
        };
        let Some(data) = value.get("data").and_then(Value::as_array) else {
            return Err("Invalid events response".to_string());
        };
        for event in data {
            let Some(object) = event.as_object() else {
                continue;
            };
            let Some(event_type) = object.get("type").and_then(Value::as_str) else {
                continue;
            };
            if matches!(event_type, "env_manager_log" | "control_response") {
                continue;
            }
            if object.contains_key("session_id") {
                sdk_messages.push(event.clone());
            }
        }
        let Some(last_id) = value.get("last_id").and_then(Value::as_str) else {
            break;
        };
        cursor = Some(last_id.to_string());
        if value.get("has_more").and_then(Value::as_bool) != Some(true) {
            break;
        }
    }

    if skip_metadata {
        return Ok(PollRemoteSessionResponse {
            new_events: sdk_messages,
            last_event_id: cursor,
            branch: None,
            session_status: None,
        });
    }

    let (mut branch, mut session_status) = (None, None);
    match fetch_session(
        transport,
        base_api_url,
        session_id,
        Some(access_token),
        Some(org_uuid),
    ) {
        Ok(session) => {
            branch = get_branch_from_session(&session);
            session_status = Some(session.session_status.clone());
        }
        Err(error) => debug(format!(
            "teleport: failed to fetch session {session_id} metadata: {error}"
        )),
    }
    Ok(PollRemoteSessionResponse {
        new_events: sdk_messages,
        last_event_id: cursor,
        branch,
        session_status,
    })
}

/// `archiveRemoteSession` (`teleport.tsx:1200-1225`). Fire-and-forget: a
/// missing credential or org UUID is a quiet no-op, 200/409 is success, and a
/// transport failure is reported through `on_error` without propagating.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn archive_remote_session<H: TeleportTransport + ?Sized>(
    transport: &H,
    base_api_url: &str,
    session_id: &str,
    access_token: Option<&str>,
    org_uuid: Option<&str>,
    mut debug: impl FnMut(String),
    mut on_error: impl FnMut(String),
) {
    let Some(access_token) = access_token.filter(|token| !token.is_empty()) else {
        return;
    };
    let Some(org_uuid) = org_uuid.filter(|uuid| !uuid.is_empty()) else {
        return;
    };
    let headers = sessions_headers(access_token, org_uuid);
    let url = format!("{base_api_url}/v1/sessions/{session_id}/archive");
    match transport.send(
        &TeleportHttpRequest::post_json(&url, &headers, "{}")
            .with_timeout(Duration::from_millis(10_000)),
    ) {
        Ok(response) if response.status == 200 || response.status == 409 => {
            debug(format!("[archiveRemoteSession] archived {session_id}"));
        }
        Ok(response) => {
            debug(format!(
                "[archiveRemoteSession] {session_id} failed {}: {}",
                response.status,
                String::from_utf8_lossy(&response.body)
            ));
        }
        Err((_kind, message)) => on_error(message),
    }
}

// ---- teleportResumeCodeSession -------------------------------------------

#[derive(Debug, Clone)]
pub struct TeleportResumeContext<'a> {
    pub base_api_url: &'a str,
    pub access_token: Option<&'a str>,
    pub org_uuid: Option<&'a str>,
    pub policy_allowed: bool,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub after_last_compact: bool,
    /// `detectCurrentRepositoryWithHost()`; the caller owns the git runner.
    pub current_repository: Option<ParsedRepository>,
    /// The session `main.tsx:3531` already fetched. `None` makes the function
    /// fetch it again, which is what `TeleportProgress` does in legacy.
    pub session_data: Option<SessionResource>,
}

/// The credential and repository half of `teleportResumeCodeSession`, split
/// out so the headless host can run the git-clean check in legacy's order
/// (`main.tsx:3531-3564`: fetch + repo validation, then `validateGitState`,
/// then the logs fetch) without resolving or validating twice.
#[derive(Debug, Clone)]
pub struct PreparedTeleportResume {
    pub session: SessionResource,
    pub access_token: String,
    pub org_uuid: String,
}

/// `teleportResumeCodeSession`'s gate + `fetchSession` + repository check
/// (`teleport.tsx:430-490`). Progress is `validating`; no logs are requested.
pub fn prepare_teleport_resume<H: TeleportTransport + ?Sized>(
    transport: &H,
    context: &TeleportResumeContext<'_>,
    session_id: &str,
    on_progress: &mut dyn FnMut(TeleportProgressStep),
    mut debug: impl FnMut(String),
) -> Result<PreparedTeleportResume, TeleportOperationError> {
    if !context.policy_allowed {
        return Err(TeleportOperationError::wrapped(
            TELEPORT_RESUME_POLICY_ERROR,
        ));
    }
    let Some(access_token) = context.access_token.filter(|token| !token.is_empty()) else {
        return Err(TeleportOperationError::wrapped(
            TELEPORT_NO_ACCESS_TOKEN_ERROR,
        ));
    };
    let Some(org_uuid) = context.org_uuid.filter(|uuid| !uuid.is_empty()) else {
        return Err(TeleportOperationError::wrapped(
            TELEPORT_NO_ORG_UUID_FOR_SESSION_ERROR,
        ));
    };
    debug(format!("Resuming code session ID: {session_id}"));
    on_progress(TeleportProgressStep::Validating);
    let session_data = match &context.session_data {
        Some(session) => session.clone(),
        None => fetch_session(
            transport,
            context.base_api_url,
            session_id,
            Some(access_token),
            Some(org_uuid),
        )
        .map_err(TeleportOperationError::wrapped)?,
    };
    let validation =
        validate_session_repository(&session_data, context.current_repository.as_ref());
    match validation.status {
        RepoValidationStatus::Match | RepoValidationStatus::NoRepoRequired => {}
        RepoValidationStatus::NotInRepo => {
            let session_repo = validation.session_repo.unwrap_or_default();
            let display = match validation.session_host.as_deref() {
                Some(host) if !host.eq_ignore_ascii_case("github.com") => {
                    format!("{host}/{session_repo}")
                }
                _ => session_repo,
            };
            return Err(TeleportOperationError::new(
                format!(
                    "You must run claude --teleport {session_id} from a checkout of {display}."
                ),
                format!(
                    "You must run claude --teleport {session_id} from a checkout of {display}.\n"
                ),
            ));
        }
        RepoValidationStatus::Mismatch => {
            let hosts_differ = matches!(
                (validation.session_host.as_deref(), validation.current_host.as_deref()),
                (Some(session), Some(current))
                    if strip_port(&session.to_lowercase())
                        != strip_port(&current.to_lowercase())
            );
            let session_repo = validation.session_repo.unwrap_or_default();
            let current_repo = validation.current_repo.unwrap_or_default();
            let session_display = if hosts_differ {
                format!(
                    "{}/{}",
                    validation.session_host.as_deref().unwrap_or_default(),
                    session_repo
                )
            } else {
                session_repo
            };
            let current_display = if hosts_differ {
                format!(
                    "{}/{}",
                    validation.current_host.as_deref().unwrap_or_default(),
                    current_repo
                )
            } else {
                current_repo
            };
            return Err(TeleportOperationError::new(
                format!(
                    "You must run claude --teleport {session_id} from a checkout of {session_display}.\nThis repo is {current_display}."
                ),
                format!(
                    "You must run claude --teleport {session_id} from a checkout of {session_display}.\nThis repo is {current_display}.\n"
                ),
            ));
        }
        RepoValidationStatus::Error => {
            return Err(TeleportOperationError::wrapped(
                validation
                    .error_message
                    .unwrap_or_else(|| "Failed to validate session repository".to_string()),
            ));
        }
    }
    Ok(PreparedTeleportResume {
        session: session_data,
        access_token: access_token.to_string(),
        org_uuid: org_uuid.to_string(),
    })
}

/// `teleportResumeCodeSession` (`teleport.tsx:430-503`): gate + fetch +
/// repository validation, then the transcript fetch.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn teleport_resume_code_session<H: TeleportTransport + ?Sized>(
    transport: &H,
    context: &TeleportResumeContext<'_>,
    session_id: &str,
    mut on_progress: Option<&mut dyn FnMut(TeleportProgressStep)>,
    mut debug: impl FnMut(String),
) -> Result<TeleportRemoteResponse, TeleportOperationError> {
    let mut progress = |step| {
        if let Some(callback) = on_progress.as_deref_mut() {
            callback(step);
        }
    };
    let prepared =
        prepare_teleport_resume(transport, context, session_id, &mut progress, |line| {
            debug(line)
        })?;
    drop(progress);
    teleport_from_sessions_api(
        transport,
        context.base_api_url,
        session_id,
        &prepared.access_token,
        &prepared.org_uuid,
        context.after_last_compact,
        on_progress,
        Some(&prepared.session),
        debug,
    )
}

// ---- teleportToRemote -----------------------------------------------------

/// `teleportToRemote`'s option bag (`teleport.tsx:730-795`). Options the
/// legacy callers only set for specialized flows (bundle, GitHub PR) are
/// carried but not exercised by the CLI resume host.
#[derive(Debug, Clone, Default)]
pub struct TeleportToRemoteOptions {
    pub initial_message: Option<String>,
    pub branch_name: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub model: Option<String>,
    pub permission_mode: Option<String>,
    pub ultraplan: bool,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub use_default_environment: bool,
    pub environment_id: Option<String>,
    pub environment_variables: BTreeMap<String, String>,
    pub use_bundle: bool,
    pub skip_bundle: bool,
    pub reuse_outcome_branch: Option<String>,
    pub github_pr: Option<GithubPr>,
}

/// Everything `teleportToRemote` reads besides its options. Values the caller
/// already resolved (repository, default branch, environment list) are passed
/// in so the function is testable without spawning git or a second request.
#[derive(Debug, Clone, Default)]
pub struct TeleportCreateContext {
    pub base_api_url: String,
    pub access_token: Option<String>,
    pub org_uuid: Option<String>,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub session_id: String,
    pub repository: Option<ParsedRepository>,
    pub default_branch: Option<String>,
    pub environments: Option<Vec<EnvironmentResource>>,
    pub default_environment_id: Option<String>,
    pub main_loop_model: Option<String>,
    /// A bundle already created and uploaded by the caller (`useBundle`).
    pub bundle_file_id: Option<String>,
    /// The text the legacy `onBundleFail` callback would write to stderr.
    pub bundle_fail_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeleportToRemoteResponse {
    pub id: String,
    pub title: String,
}

fn homegrown_title_and_branch(options: &TeleportToRemoteOptions) -> (String, String) {
    let description = options
        .description
        .as_deref()
        .or(options.initial_message.as_deref())
        .unwrap_or("Background task");
    (
        slice_utf16_units(description, 75),
        "claude/task".to_string(),
    )
}

fn build_session_context(
    ctx: &TeleportCreateContext,
    options: &TeleportToRemoteOptions,
    session_branch: &str,
    seed_bundle_file_id: Option<&str>,
) -> Value {
    let mut sources = Vec::new();
    let mut outcomes = Vec::new();
    if let Some(repository) = &ctx.repository {
        let revision = options
            .branch_name
            .clone()
            .or_else(|| ctx.default_branch.clone());
        let mut source = json!({
            "type": "git_repository",
            "url": format!("https://{}/{}/{}", repository.host, repository.owner, repository.name),
        });
        if let Some(revision) = revision.filter(|revision| !revision.is_empty()) {
            source["revision"] = json!(revision);
        }
        if options.reuse_outcome_branch.is_some() {
            source["allow_unrestricted_git_push"] = json!(true);
        }
        sources.push(source);
        outcomes.push(json!({
            "type": "git_repository",
            "git_info": {
                "type": "github",
                "repo": format!("{}/{}", repository.owner, repository.name),
                "branches": [session_branch],
            },
        }));
    }
    let mut session_context = json!({
        "sources": sources,
        "outcomes": outcomes,
    });
    if let Some(bundle) = seed_bundle_file_id {
        session_context["seed_bundle_file_id"] = json!(bundle);
    }
    let model = options
        .model
        .clone()
        .or_else(|| ctx.main_loop_model.clone());
    if let Some(model) = model {
        session_context["model"] = json!(model);
    }
    if options.reuse_outcome_branch.is_some() {
        session_context["reuse_outcome_branches"] = json!(true);
    }
    if let Some(pr) = &options.github_pr {
        session_context["github_pr"] = json!({
            "owner": pr.owner,
            "repo": pr.repo,
            "number": pr.number,
        });
    }
    session_context
}

fn create_session_request_body(
    ctx: &TeleportCreateContext,
    options: &TeleportToRemoteOptions,
    title: &str,
    environment_id: &str,
    session_branch: &str,
    seed_bundle_file_id: Option<&str>,
) -> Value {
    let session_context = build_session_context(ctx, options, session_branch, seed_bundle_file_id);
    let mut events = Vec::new();
    if let Some(mode) = &options.permission_mode {
        events.push(json!({
            "type": "event",
            "data": {
                "type": "control_request",
                "request_id": format!("set-mode-{}", random_uuid_v4()),
                "request": {
                    "subtype": "set_permission_mode",
                    "mode": mode,
                    "ultraplan": options.ultraplan,
                }
            }
        }));
    }
    if let Some(message) = &options.initial_message {
        events.push(json!({
            "type": "event",
            "data": {
                "uuid": random_uuid_v4(),
                "session_id": "",
                "type": "user",
                "parent_tool_use_id": null,
                "message": {
                    "role": "user",
                    "content": message,
                }
            }
        }));
    }
    let title = if options.ultraplan {
        format!("ultraplan: {title}")
    } else {
        title.to_string()
    };
    json!({
        "title": title,
        "events": events,
        "session_context": session_context,
        "environment_id": environment_id,
    })
}

/// `teleportToRemote` (`teleport.tsx:730-1190`).
///
/// Returns `None` on every failure, matching legacy's catch-all and its
/// explicit `return null` arms: missing credentials, an empty environment
/// list, a non-2xx create, or a response without a string `id`. It never
/// fabricates a session id.
///
/// The Haiku title/branch generator is deferred; [`homegrown_title_and_branch`]
/// is legacy's own fallback (`truncateToWidth(description, 75)` +
/// `claude/task`). Bundle mode consumes an already-uploaded `file_id`; no
/// uploader is wired here, so `use_bundle` without one is a failure, not a
/// silent GitHub fallback.
pub fn teleport_to_remote<H: TeleportTransport + ?Sized>(
    transport: &H,
    context: &TeleportCreateContext,
    options: &TeleportToRemoteOptions,
    mut debug: impl FnMut(String),
) -> Option<TeleportToRemoteResponse> {
    let access_token = context
        .access_token
        .clone()
        .filter(|token| !token.is_empty())?;
    let org_uuid = context.org_uuid.clone().filter(|uuid| !uuid.is_empty())?;
    let headers = sessions_headers(&access_token, &org_uuid);
    let (fallback_title, fallback_branch) = homegrown_title_and_branch(options);

    // Explicit environmentId short-circuits environment selection but keeps
    // repository detection, exactly like legacy.
    if let Some(environment_id) = options.environment_id.as_deref() {
        let title = options
            .title
            .clone()
            .or_else(|| options.description.clone())
            .unwrap_or_else(|| "Remote task".to_string());
        let seed_bundle_file_id = if options.use_bundle {
            match context.bundle_file_id.clone() {
                Some(file_id) => Some(file_id),
                None => {
                    debug(format!(
                        "Bundle upload failed: {}",
                        context
                            .bundle_fail_message
                            .as_deref()
                            .unwrap_or("bundle uploader not wired")
                    ));
                    return None;
                }
            }
        } else {
            None
        };
        let sources = if seed_bundle_file_id.is_some() {
            Vec::new()
        } else {
            context
                .repository
                .as_ref()
                .map(|repository| {
                    let mut source = json!({
                        "type": "git_repository",
                        "url": format!("https://{}/{}/{}", repository.host, repository.owner, repository.name),
                    });
                    if let Some(branch) = &options.branch_name {
                        source["revision"] = json!(branch);
                    }
                    source
                })
                .into_iter()
                .collect::<Vec<_>>()
        };
        let mut env_vars = serde_json::Map::new();
        env_vars.insert("CLAUDE_CODE_OAUTH_TOKEN".to_string(), json!(access_token));
        for (key, value) in &options.environment_variables {
            env_vars.insert(key.clone(), json!(value));
        }
        let mut session_context = json!({
            "sources": sources,
            "outcomes": [],
            "environment_variables": env_vars,
        });
        if let Some(bundle) = &seed_bundle_file_id {
            session_context["seed_bundle_file_id"] = json!(bundle);
        }
        let request_body = json!({
            "title": title,
            "events": [],
            "session_context": session_context,
            "environment_id": environment_id,
        });
        debug(format!(
            "[teleportToRemote] explicit env {environment_id}, {} env vars",
            options.environment_variables.len() + 1
        ));
        return post_create_session(
            transport,
            context.base_api_url.as_str(),
            &headers,
            &request_body,
            title,
            &mut debug,
        );
    }

    let (session_title, session_branch) =
        if options.title.is_some() && options.reuse_outcome_branch.is_some() {
            (
                options.title.clone().unwrap_or_default(),
                options.reuse_outcome_branch.clone().unwrap_or_default(),
            )
        } else {
            (
                options.title.clone().unwrap_or(fallback_title),
                options
                    .reuse_outcome_branch
                    .clone()
                    .unwrap_or(fallback_branch),
            )
        };

    let mut seed_bundle_file_id = None;
    if context.repository.is_none() && !options.skip_bundle && options.use_bundle {
        match context.bundle_file_id.clone() {
            Some(file_id) => seed_bundle_file_id = Some(file_id),
            None => {
                debug(format!(
                    "Bundle upload failed: {}",
                    context
                        .bundle_fail_message
                        .as_deref()
                        .unwrap_or("bundle uploader not wired")
                ));
                return None;
            }
        }
    }

    let environments = match &context.environments {
        Some(environments) => environments.clone(),
        None => match fetch_environments(
            transport,
            &context.base_api_url,
            &access_token,
            &org_uuid,
            |line| debug(line),
        ) {
            Ok(environments) => environments,
            Err(error) => {
                debug(format!(
                    "No environments available for session creation: {error}"
                ));
                return None;
            }
        },
    };
    if environments.is_empty() {
        debug("No environments available for session creation".to_string());
        return None;
    }
    let selected = context
        .default_environment_id
        .as_deref()
        .and_then(|id| {
            environments
                .iter()
                .find(|environment| environment.environment_id == id)
        })
        .or_else(|| {
            environments
                .iter()
                .find(|environment| environment.kind == "anthropic_cloud")
        })
        .or_else(|| {
            environments
                .iter()
                .find(|environment| environment.kind != "bridge")
        })
        .or_else(|| environments.first())?;
    debug(format!(
        "Selected environment: {} ({}, {})",
        selected.environment_id, selected.name, selected.kind
    ));

    let request_body = create_session_request_body(
        context,
        options,
        &session_title,
        &selected.environment_id,
        &session_branch,
        seed_bundle_file_id.as_deref(),
    );
    post_create_session(
        transport,
        context.base_api_url.as_str(),
        &headers,
        &request_body,
        session_title,
        &mut debug,
    )
}

fn post_create_session<H: TeleportTransport + ?Sized>(
    transport: &H,
    base_api_url: &str,
    headers: &[(&'static str, String)],
    request_body: &Value,
    fallback_title: String,
    debug: &mut dyn FnMut(String),
) -> Option<TeleportToRemoteResponse> {
    let url = sessions_url(base_api_url);
    let body = serde_json::to_string(request_body).ok()?;
    let response = transport.send(&TeleportHttpRequest::post_json(&url, headers, &body));
    let response = match response {
        Ok(response) => response,
        Err((_kind, message)) => {
            debug(format!("API request failed: {message}"));
            return None;
        }
    };
    if response.status != 200 && response.status != 201 {
        debug(format!(
            "API request failed with status {}: {}",
            response.status,
            String::from_utf8_lossy(&response.body)
        ));
        return None;
    }
    let value = decode_body::<Value>(&response.body)?;
    let id = value.get("id").and_then(Value::as_str)?.to_string();
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&fallback_title)
        .to_string();
    Some(TeleportToRemoteResponse { id, title })
}

/// `teleportToRemoteWithErrorHandling` (`teleport.tsx:544-553`).
///
/// Legacy first renders `TeleportError` for prerequisite failures. In this
/// host the only check that can be made without the deleted app-state layer
/// is authentication; `needsGitStash` is in legacy's `errorsToIgnore` set, so
/// git dirtiness is deliberately not a prerequisite here. The bundle-failure
/// text is written through `on_stderr`, matching legacy's
/// `process.stderr.write`.
// No CLI surface creates a remote session yet (`--remote` is not wired in
// this tree); the export is ported and tested, and the resume path is the one
// `--teleport` uses.
#[allow(dead_code)]
pub fn teleport_to_remote_with_error_handling<H: TeleportTransport + ?Sized>(
    transport: &H,
    context: &TeleportCreateContext,
    options: &TeleportToRemoteOptions,
    mut on_prerequisite_error: impl FnMut(&str),
    mut on_stderr: impl FnMut(&str),
    debug: impl FnMut(String),
) -> Option<TeleportToRemoteResponse> {
    if context
        .access_token
        .as_deref()
        .is_none_or(|token| token.is_empty())
    {
        on_prerequisite_error(TELEPORT_NO_ACCESS_TOKEN_ERROR);
        return None;
    }
    let result = teleport_to_remote(transport, context, options, debug);
    if result.is_none()
        && options.use_bundle
        && let Some(message) = &context.bundle_fail_message
    {
        on_stderr(message);
    }
    result
}

// ---- headless host --------------------------------------------------------

/// One `--teleport <id>` run, after credential resolution.
#[derive(Debug, Clone)]
pub struct HeadlessTeleportRequest<'a> {
    pub session_id: &'a str,
    pub base_api_url: &'a str,
    pub access_token: Option<&'a str>,
    pub org_uuid: Option<&'a str>,
    pub policy_allowed: bool,
    pub after_last_compact: bool,
    pub cwd: &'a Path,
}

/// The resume payload `main.rs` installs into the process session.
#[derive(Debug, Clone)]
pub struct HeadlessTeleport {
    pub result: TeleportResult,
    pub session_id: String,
}

/// The full headless `--teleport <id>` flow: session fetch + repo validation
/// (`teleportResumeCodeSession`), clean-worktree gate, branch checkout, and
/// the resume transformation. Progress is delivered through `on_progress`
/// (the CLI ignores it; `-p` stdout must stay clean); errors keep legacy's
/// formatted text so the caller can print it verbatim.
///
/// The session document fetched for `main.tsx:3531`'s pre-check is reused for
/// the logs step instead of being fetched a second time the way legacy's
/// `teleportWithProgress` does. The observable sequence of requests and
/// failures is otherwise legacy's: metadata + repo validation, then the
/// dirty-worktree refusal, then the transcript fetch.
pub fn run_headless_teleport<H: TeleportTransport + ?Sized, R: GitRunner + ?Sized>(
    transport: &H,
    git: &R,
    request: &HeadlessTeleportRequest<'_>,
    mut on_progress: impl FnMut(TeleportProgressStep),
    mut debug: impl FnMut(String),
) -> Result<HeadlessTeleport, TeleportOperationError> {
    let current_repository = detect_current_repository(git, request.cwd);
    let context = TeleportResumeContext {
        base_api_url: request.base_api_url,
        access_token: request.access_token,
        org_uuid: request.org_uuid,
        policy_allowed: request.policy_allowed,
        after_last_compact: request.after_last_compact,
        current_repository,
        session_data: None,
    };
    // Legacy order (`main.tsx:3531-3564`): fetch + validate the session
    // repository, THEN refuse a dirty worktree, and only then fetch logs.
    let prepared = prepare_teleport_resume(
        transport,
        &context,
        request.session_id,
        &mut |step| on_progress(step),
        &mut debug,
    )?;
    validate_git_state(git, request.cwd)?;
    on_progress(TeleportProgressStep::FetchingLogs);
    let remote = teleport_from_sessions_api(
        transport,
        request.base_api_url,
        request.session_id,
        &prepared.access_token,
        &prepared.org_uuid,
        request.after_last_compact,
        Some(&mut |step| on_progress(step)),
        Some(&prepared.session),
        &mut debug,
    )?;
    on_progress(TeleportProgressStep::CheckingOut);
    let (branch_name, branch_error) =
        check_out_teleported_session_branch(git, request.cwd, remote.branch.as_deref(), |line| {
            debug(line.to_string())
        });
    let cwd = request.cwd.to_string_lossy().into_owned();
    let resume = process_messages_for_teleport_resume(&remote.log, branch_error.as_ref(), &cwd);
    on_progress(TeleportProgressStep::Done);
    Ok(HeadlessTeleport {
        result: TeleportResult {
            messages: resume.messages,
            rich_history: resume.rich_history,
            branch_name,
            branch_error,
        },
        session_id: request.session_id.to_string(),
    })
}

// ---------------------------------------------------------------------------
// JS-faithful primitives
// ---------------------------------------------------------------------------

/// `String.prototype.trim()`: exactly the 25 whitespace code points JS
/// strips. `char::is_whitespace` differs at U+0085 (Rust strips, JS keeps)
/// and U+FEFF (JS strips, Rust keeps), so neither `str::trim` nor
/// `trim_matches(char::is_whitespace)` is faithful.
pub fn js_trim(s: &str) -> &str {
    fn is_js_whitespace(c: char) -> bool {
        matches!(
            c,
            '\u{9}'
                | '\u{a}'
                | '\u{b}'
                | '\u{c}'
                | '\u{d}'
                | '\u{20}'
                | '\u{a0}'
                | '\u{1680}'
                | '\u{2000}'
                ..='\u{200a}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202f}'
                    | '\u{205f}'
                    | '\u{3000}'
                    | '\u{feff}'
        )
    }
    s.trim_matches(is_js_whitespace)
}

/// `String.prototype.slice(0, limit)` in UTF-16 code units; `from_utf16_lossy`
/// turns a split surrogate pair into U+FFFD exactly like printing a lone
/// surrogate does.
pub fn slice_utf16_units(s: &str, limit: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(limit).collect();
    String::from_utf16_lossy(&units)
}

/// `Number.prototype.toFixed(digits)` for the non-negative finite values this
/// module formats. ECMA-262 picks the larger integer on ties (half away from
/// zero for positives); `f64::round` matches, and the digits are rendered
/// from integers so no binary-float re-rounding can creep in.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let negative = value < 0.0;
    let magnitude = value.abs();
    let mut scale: f64 = 1.0;
    for _ in 0..digits {
        scale *= 10.0;
    }
    let scaled = (magnitude * scale).round();
    // i128 is ample for the sizes here; saturate defensively.
    let scaled = if scaled >= i128::MAX as f64 {
        i128::MAX
    } else {
        scaled as i128
    };
    let scale_int: i128 = 10i128.pow(digits as u32);
    let int_part = scaled / scale_int;
    let frac_part = scaled % scale_int;
    let mut out = String::new();
    if negative && (int_part != 0 || frac_part != 0) {
        out.push('-');
    }
    out.push_str(&int_part.to_string());
    if digits > 0 {
        out.push('.');
        out.push_str(&format!("{:0width$}", frac_part, width = digits));
    }
    out
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------




































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
