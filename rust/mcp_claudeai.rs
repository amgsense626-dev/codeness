//! Claude.ai MCP configs — the `src/services/mcp/claudeai.ts` port (170 L).
//!
//! Legacy answers one question per CLI session: which MCP servers does the
//! user's claude.ai organization expose? `fetchClaudeAIMcpConfigsIfEligible`
//! (`claudeai.ts:39-134`) gates on three things in order — the
//! `ENABLE_CLAUDEAI_MCP_SERVERS` defined-falsy switch, the presence of a
//! claude.ai OAuth access token, and that token carrying `user:mcp_servers` —
//! then GETs `{BASE_API_URL}/v1/mcp_servers?limit=1000` with
//! `anthropic-beta: mcp-servers-2025-12-04` and
//! `anthropic-version: 2023-06-01`. Successful rows become
//! `{type:'claudeai-proxy', url, id, scope:'claudeai'}` entries keyed by
//! `claude.ai <display_name>`, with `(2)`, `(3)`, … suffixes when the
//! *normalized* names collide. Every failure — transport, non-2xx, malformed
//! body, ineligible — is the empty map (`:129-133`), and the whole result is
//! memoized for the process lifetime.
//!
//! ## Where legacy calls it, and what this port wires
//!
//! Three production call sites exist in `src/`:
//!
//! 1. `src/main.tsx:1794` — print-mode startup, guarded by
//!    `isNonInteractiveSession && !strictMcpConfig && !doesEnterpriseMcpConfigExist()
//!    && !isBareMode()`, policy-filtered before use.
//! 2. `src/services/mcp/config.ts:1269` — `getAllMcpConfigs()`, after
//!    `getClaudeCodeMcpConfigs` and with claude.ai having lowest precedence.
//! 3. `src/services/mcp/useManageMCPConnections.ts:871` / `:872` —
//!    interactive two-phase loading, which calls
//!    `clearClaudeAIMcpConfigsCache()` before every auth-version change.
//!
//! Site 2 is wired: `rust/mcp.rs::list_all_servers` calls
//! [`fetch_claude_ai_mcp_configs_if_eligible`] and feeds the result through
//! `merge_claude_ai_mcp_servers`, which applies enterprise policy, URL-signature
//! dedup and lowest precedence, exactly as `getAllMcpConfigs` does. The CLI's
//! `mcp list` verb (`mcp_list_report`) is that path, so eligible org connectors
//! appear in `claude mcp list`. The enterprise lock short-circuits before the
//! fetch, matching `config.ts:1263-1266`.
//!
//! ## The `claudeai-proxy` transport
//!
//! A connector is not a new wire protocol. Legacy hands
//! `${MCP_PROXY_URL}${MCP_PROXY_PATH.replace('{server_id}', id)}`
//! (`client.ts:876`) to the SAME `StreamableHTTPClientTransport` the `http`
//! arm uses (`:896`), so the request shaping — `initialize`, `tools/list`,
//! `mcp-session-id`, `Accept: application/json, text/event-stream` — is the
//! port's existing HTTP path (`mcp.rs` `HttpMcpClient`). What is transport
//! specific, and what this module owns, is:
//!
//! * the three proxy tables (`getOauthConfig().MCP_PROXY_*`,
//!   `oauth.ts:102-103`, `:140-141`, `:171-172`), selected by `USER_TYPE=ant`
//!   plus `USE_LOCAL_OAUTH` / `USE_STAGING_OAUTH` exactly as `getOauthConfig`
//!   does — and NOT rewritten by `CLAUDE_CODE_CUSTOM_OAUTH_URL`, whose override
//!   object (`oauth.ts:208-221`) lists no `MCP_PROXY_*` field;
//! * the two `requestInit` headers legacy sets itself (`client.ts:889-892`):
//!   `User-Agent: getMCPUserAgent()` and `X-Mcp-Client-Session-Id:
//!   getSessionId()`;
//! * the bearer: `getClaudeAIOAuthTokens()`, refreshed eagerly before a request
//!   and once more on a 401 (`createClaudeAiProxyFetch`, `:368-417`).
//!
//! [`connect_live_claude_ai_proxy`] is the whole construction, and
//! [`ClaudeAiProxyServerConfig`] is the config shape the `mcp.rs` arm must
//! deserialize. The variant that would CALL it does not exist yet:
//! `McpServerEntry` (`mcp.rs:7461-7468`) has no `claudeai-proxy` arm, so the
//! registry still cannot select the client this module builds — the loader
//! refuses the type by name (`mcp.rs:13690-13701`) and `mcp list`'s probe is
//! still reported through its string arm. The exact `mcp.rs` hunk travels with
//! this lane's report; [`connect_live_claude_ai_proxy`] is what that arm calls.
//!
//! Sites 1 and 3 remain unwired by name. Print mode's startup connect path is a
//! different assembly (it never calls the fetch at all), and the interactive
//! manager does not exist here — so `clear_claude_ai_mcp_configs_cache`, the
//! two markers and the analytics name have no production consumer yet.
//! `#![allow(dead_code)]` covers exactly those parked helpers; the
//! fetch/cache/merge path is live.
//!
//! ## Shape
//!
//! Eligibility, suffixing, parsing and the marker arithmetic are pure
//! functions over explicit inputs. The fetch takes its transport as a closure,
//! so the status/body arms are testable without a socket; the real transport is
//! one `reqwest::blocking` GET with legacy's 5-second timeout. The memoized
//! cache and the MCP auth cache are explicit values, not process globals,
//! because this port has no module-level singleton to hang them on.
//!
//! The proxy transport follows the same rule: the URL, header, auth and
//! 401-retry decisions are pure functions of explicit inputs, and only
//! [`connect_live_claude_ai_proxy`] reads the environment and the credential
//! store.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::telemetry::is_env_defined_falsy;

/// Legacy `ENABLE_CLAUDEAI_MCP_SERVERS` (`claudeai.ts:42`).
///
/// The gate is DEFINED-falsy, not truthy: an unset variable leaves the service
/// enabled, and only `0`/`false`/`no`/`off` (after trim+lowercase) disable it.
pub const ENABLE_CLAUDEAI_MCP_SERVERS: &str = "ENABLE_CLAUDEAI_MCP_SERVERS";
/// Legacy `FETCH_TIMEOUT_MS` (`claudeai.ts:30`).
pub const FETCH_TIMEOUT_MS: u64 = 5_000;
/// Legacy `MCP_SERVERS_BETA_HEADER` (`claudeai.ts:31`).
pub const MCP_SERVERS_BETA_HEADER: &str = "mcp-servers-2025-12-04";
/// The `anthropic-version` the request pins (`claudeai.ts:87`).
pub const ANTHROPIC_VERSION_HEADER: &str = "2023-06-01";
/// Legacy page size (`claudeai.ts:78`). The response's `has_more`/`next_page`
/// are never read: one page of 1000 is the whole fetch, and the TS response
/// type carries the fields only because the API returns them.
pub const MCP_SERVERS_PAGE_LIMIT: usize = 1000;
/// Scope stamped on every generated config (`claudeai.ts:117`).
pub const CLAUDE_AI_MCP_SCOPE: &str = "claudeai";
/// The OAuth scope eligibility requires (`claudeai.ts:66`). Checked directly
/// instead of `isClaudeAISubscriber()` so a user holding both an API key and an
/// OAuth token can still reach claude.ai MCPs in print mode.
pub const CLAUDE_AI_MCP_SERVERS_SCOPE: &str = "user:mcp_servers";
/// Global-config key for the connector-seen marker (`claudeai.ts:156-158`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CLAUDE_AI_MCP_EVER_CONNECTED_KEY: &str = "claudeAiMcpEverConnected";
/// Analytics event legacy emits for each eligibility verdict
/// (`claudeai.ts:44`). Kept as a name, not a dispatch: the Rust analytics
/// service is inert by parity (`rust/analytics.rs` module docs) and legacy's
/// `logEvent` body is itself gutted in this restore.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CLAUDE_AI_MCP_ELIGIBILITY_EVENT: &str = "tengu_claudeai_mcp_eligibility";
/// Prefix legacy prepends to every display name (`claudeai.ts:100`).
pub const CLAUDE_AI_SERVER_PREFIX: &str = "claude.ai ";

/// One `data[]` row from `GET /v1/mcp_servers` (`claudeai.ts:16-22`).
///
/// The legacy type also carries `type: 'mcp_server'` and `created_at`; neither
/// is read by the fetch, so they are tolerated-and-ignored here (serde's
/// default for unknown fields) rather than required. `id`, `display_name` and
/// `url` are required because every one of them is copied into the generated
/// config; a row missing one is a malformed body, which legacy treats as a
/// failed fetch (`:129-133`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeAiMcpServer {
    pub id: String,
    pub display_name: String,
    pub url: String,
}

/// `ClaudeAIMcpServersResponse` (`claudeai.ts:24-28`), reduced to the one
/// member the fetch reads. A missing or non-array `data` is an error, matching
/// the `TypeError` axios would throw on `response.data.data`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeAiMcpServersResponse {
    pub data: Vec<ClaudeAiMcpServer>,
}

/// The four eligibility verdicts, in legacy's check order
/// (`claudeai.ts:42-75`). Only [`Self::Eligible`] reaches the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeAiMcpEligibility {
    /// `isEnvDefinedFalsy(ENABLE_CLAUDEAI_MCP_SERVERS)`.
    DisabledEnvVar,
    /// No access token, or an empty one (`!tokens?.accessToken`).
    NoOauthToken,
    /// The token's `scopes` lack `user:mcp_servers`.
    MissingScope,
    /// Fetch.
    Eligible,
}

impl ClaudeAiMcpEligibility {
    /// The `state` value legacy attaches to `tengu_claudeai_mcp_eligibility`
    /// (`claudeai.ts:45-72`), verbatim.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn analytics_state(self) -> &'static str {
        match self {
            Self::DisabledEnvVar => "disabled_env_var",
            Self::NoOauthToken => "no_oauth_token",
            Self::MissingScope => "missing_scope",
            Self::Eligible => "eligible",
        }
    }

    pub fn is_eligible(self) -> bool {
        matches!(self, Self::Eligible)
    }
}

/// The two observable members of `getClaudeAIOAuthTokens()`
/// (`src/utils/auth.ts:1259-1310`).
///
/// The token source is [`crate::auth::settings_sync_oauth_tokens`], this tree's
/// existing port of that accessor: `CLAUDE_CODE_OAUTH_TOKEN` first (with the
/// synthetic inference-only scope list, which is exactly why an env token is
/// `MissingScope` here), then the stored `oauth.json` record, and `None` under
/// `--bare`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeAiOauthTokens {
    pub access_token: String,
    pub scopes: Vec<String>,
}

/// Read the live claude.ai OAuth token record.
pub fn live_claude_ai_oauth_tokens() -> Option<ClaudeAiOauthTokens> {
    let config_dir = crate::auth::config_dir().ok()?;
    let (access_token, scopes) = crate::auth::settings_sync_oauth_tokens(&config_dir)?;
    Some(ClaudeAiOauthTokens {
        access_token,
        scopes,
    })
}

/// `claudeai.ts:42-75` in order: env gate, token presence, scope. Pure so the
/// three arms need no environment juggling.
///
/// `env_value` is the raw variable (`None` when unset). An empty string is not
/// defined-falsy in legacy — `isEnvDefinedFalsy('')` hits `if (!envVar) return
/// false` (`src/utils/envUtils.ts:41-47`) — and
/// [`crate::telemetry::is_env_defined_falsy`] keeps that distinction.
pub fn claude_ai_mcp_eligibility(
    env_value: Option<&str>,
    tokens: Option<&ClaudeAiOauthTokens>,
) -> ClaudeAiMcpEligibility {
    if is_env_defined_falsy(env_value) {
        return ClaudeAiMcpEligibility::DisabledEnvVar;
    }
    let Some(tokens) = tokens else {
        return ClaudeAiMcpEligibility::NoOauthToken;
    };
    // `!tokens?.accessToken`: JS treats only the empty string as falsy here.
    // The upstream accessor already trims, so no trim is repeated.
    if tokens.access_token.is_empty() {
        return ClaudeAiMcpEligibility::NoOauthToken;
    }
    if !tokens
        .scopes
        .iter()
        .any(|scope| scope == CLAUDE_AI_MCP_SERVERS_SCOPE)
    {
        return ClaudeAiMcpEligibility::MissingScope;
    }
    ClaudeAiMcpEligibility::Eligible
}

/// One request to `GET /v1/mcp_servers` (`claudeai.ts:77-90`).
///
/// `base_api_url` is `getOauthConfig().BASE_API_URL`. In Rust that is
/// [`crate::auth::configured_api_base_url`], which resolves the same production
/// default through the allowlisted `CLAUDE_CODE_CUSTOM_OAUTH_URL` gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeAiMcpFetchRequest {
    pub base_api_url: String,
    pub access_token: String,
}

impl ClaudeAiMcpFetchRequest {
    pub fn new(base_api_url: impl Into<String>, access_token: impl Into<String>) -> Self {
        Self {
            base_api_url: base_api_url.into(),
            access_token: access_token.into(),
        }
    }

    /// `${baseUrl}/v1/mcp_servers?limit=1000` (`claudeai.ts:78`).
    pub fn endpoint(&self) -> String {
        format!(
            "{}/v1/mcp_servers?limit={MCP_SERVERS_PAGE_LIMIT}",
            self.base_api_url.trim_end_matches('/')
        )
    }

    /// The exact header set from `claudeai.ts:83-88`. Header names are
    /// case-insensitive on the wire; the spellings are legacy's so a test can
    /// compare them literally.
    pub fn headers(&self) -> [(&'static str, String); 4] {
        [
            ("Authorization", format!("Bearer {}", self.access_token)),
            ("Content-Type", "application/json".to_owned()),
            ("anthropic-beta", MCP_SERVERS_BETA_HEADER.to_owned()),
            ("anthropic-version", ANTHROPIC_VERSION_HEADER.to_owned()),
        ]
    }
}

/// Why a fetch produced no rows. Legacy collapses all of these into `{}`; the
/// distinction exists for the debug log and tests, never for callers deciding
/// what to do — every arm becomes the empty map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeAiMcpFetchError {
    /// Transport failure, including the 5-second timeout.
    Transport(String),
    /// Axios' default `validateStatus` rejects every non-2xx response.
    Status(u16),
    /// A 2xx body that is not the `{data: [...]}` envelope.
    Body(String),
}

impl std::fmt::Display for ClaudeAiMcpFetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(formatter, "{error}"),
            Self::Status(status) => write!(formatter, "status {status}"),
            Self::Body(error) => write!(formatter, "invalid response: {error}"),
        }
    }
}

impl std::error::Error for ClaudeAiMcpFetchError {}

/// `axios.get(url, {headers, timeout: 5000})` (`claudeai.ts:82-90`): one GET,
/// no retries, default redirect following.
fn http_get_once(request: &ClaudeAiMcpFetchRequest) -> std::result::Result<(u16, String), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(FETCH_TIMEOUT_MS))
        .build()
        .map_err(|error| error.to_string())?;
    let mut builder = client.get(request.endpoint());
    for (name, value) in request.headers() {
        builder = builder.header(name, value);
    }
    let response = builder
        .send()
        .map_err(|error| classify_reqwest_error(&error))?;
    let status = response.status().as_u16();
    let body = response.text().map_err(|error| error.to_string())?;
    Ok((status, body))
}

fn classify_reqwest_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "Claude.ai MCP request timeout".to_owned();
    }
    if error.is_connect() {
        return "Cannot connect to server".to_owned();
    }
    error.to_string()
}

/// [`fetch_claude_ai_mcp_configs`] with the transport injected: `transport`
/// returns `(status, body)`. Tests use this to pin the URL/headers and every
/// failure arm without opening a socket.
pub fn fetch_claude_ai_mcp_configs_with_transport<T>(
    request: &ClaudeAiMcpFetchRequest,
    transport: T,
) -> std::result::Result<Vec<ClaudeAiMcpServer>, ClaudeAiMcpFetchError>
where
    T: FnOnce(&ClaudeAiMcpFetchRequest) -> std::result::Result<(u16, String), String>,
{
    let (status, body) = transport(request).map_err(ClaudeAiMcpFetchError::Transport)?;
    if !(200..300).contains(&status) {
        return Err(ClaudeAiMcpFetchError::Status(status));
    }
    parse_claude_ai_mcp_servers(&body)
}

/// The real fetch (`claudeai.ts:82-90`).
pub fn fetch_claude_ai_mcp_configs(
    request: &ClaudeAiMcpFetchRequest,
) -> std::result::Result<Vec<ClaudeAiMcpServer>, ClaudeAiMcpFetchError> {
    fetch_claude_ai_mcp_configs_with_transport(request, http_get_once)
}

/// `JSON.parse(body).data` for the 2xx arm. `has_more`/`next_page` and any
/// other unknown members are ignored.
pub fn parse_claude_ai_mcp_servers(
    body: &str,
) -> std::result::Result<Vec<ClaudeAiMcpServer>, ClaudeAiMcpFetchError> {
    serde_json::from_str::<ClaudeAiMcpServersResponse>(body)
        .map(|response| response.data)
        .map_err(|error| ClaudeAiMcpFetchError::Body(error.to_string()))
}

/// The name/collision loop of `claudeai.ts:92-119`.
///
/// For each server the base name is `claude.ai <display_name>`. While the
/// **final normalized name** (including any suffix) is already used, the count
/// increments and the candidate becomes `<base> (<count>)`. Counting starts at
/// 1 so the first collision is `(2)`, exactly as legacy. Checking the final
/// normalized name rather than the base name is what keeps a suffixed row from
/// colliding with another row whose own text normalizes to that suffix — the
/// `"Example Server 2"` / `"Example Server! (2)"` case called out at
/// `claudeai.ts:93-96`.
pub fn build_claude_ai_mcp_configs(servers: &[ClaudeAiMcpServer]) -> BTreeMap<String, Value> {
    let mut configs = BTreeMap::new();
    let mut used_normalized_names: BTreeSet<String> = BTreeSet::new();
    for server in servers {
        let base_name = format!("{CLAUDE_AI_SERVER_PREFIX}{}", server.display_name);
        let mut final_name = base_name.clone();
        let mut final_normalized = crate::mcp::normalize_name_for_mcp(&final_name);
        let mut count = 1;
        while used_normalized_names.contains(&final_normalized) {
            count += 1;
            final_name = format!("{base_name} ({count})");
            final_normalized = crate::mcp::normalize_name_for_mcp(&final_name);
        }
        used_normalized_names.insert(final_normalized);
        configs.insert(
            final_name,
            json!({
                "type": "claudeai-proxy",
                "url": server.url.clone(),
                "id": server.id.clone(),
                "scope": CLAUDE_AI_MCP_SCOPE,
            }),
        );
    }
    configs
}

/// The whole `fetchClaudeAIMcpConfigsIfEligible` body as a pure function of
/// its inputs, with the fetch injected.
///
/// Ineligible states never call `fetch` (legacy returns before the axios call),
/// and a fetch error is the empty map (`claudeai.ts:129-133`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_claude_ai_mcp_configs<T>(
    env_value: Option<&str>,
    tokens: Option<&ClaudeAiOauthTokens>,
    base_api_url: &str,
    fetch: T,
) -> BTreeMap<String, Value>
where
    T: FnOnce(
        &ClaudeAiMcpFetchRequest,
    ) -> std::result::Result<Vec<ClaudeAiMcpServer>, ClaudeAiMcpFetchError>,
{
    if !claude_ai_mcp_eligibility(env_value, tokens).is_eligible() {
        return BTreeMap::new();
    }
    let Some(tokens) = tokens else {
        return BTreeMap::new();
    };
    let request = ClaudeAiMcpFetchRequest::new(base_api_url, tokens.access_token.as_str());
    match fetch(&request) {
        Ok(servers) => build_claude_ai_mcp_configs(&servers),
        Err(_) => BTreeMap::new(),
    }
}

/// The session-lifetime memoization `lodash.memoize` gives
/// `fetchClaudeAIMcpConfigsIfEligible` (`claudeai.ts:39`, cleared at `:141`).
///
/// Legacy caches the promise under a single `undefined` key, so the empty map —
/// whether from ineligibility or a failed fetch — is a real cached value and a
/// second call never retries. [`Self::clear`] is the `cache.clear?.()` half of
/// [`clear_claude_ai_mcp_configs_cache`].
#[derive(Clone, Debug, Default)]
pub struct ClaudeAiMcpConfigsCache {
    cached: Option<BTreeMap<String, Value>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ClaudeAiMcpConfigsCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// `None` until the first fetch (or after a clear); the empty map is
    /// `Some({})`, never `None`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn cached(&self) -> Option<&BTreeMap<String, Value>> {
        self.cached.as_ref()
    }

    pub fn is_cached(&self) -> bool {
        self.cached.is_some()
    }

    pub fn clear(&mut self) {
        self.cached = None;
    }

    /// Cache the first result, including an empty one. A cached value is
    /// cloned out, so callers own their copy just as legacy callers own the
    /// resolved object.
    pub fn get_or_fetch<F>(&mut self, fetch: F) -> BTreeMap<String, Value>
    where
        F: FnOnce() -> BTreeMap<String, Value>,
    {
        if let Some(cached) = &self.cached {
            return cached.clone();
        }
        let configs = fetch();
        self.cached = Some(configs.clone());
        configs
    }
}

/// `fetchClaudeAIMcpConfigsIfEligible()` (`claudeai.ts:39-134`) against the
/// live environment and network.
///
/// The `logForDebugging` lines are routed through [`crate::log_debug`], the
/// process sink installed by `main.rs`; they are silent unless `--debug` armed
/// it, exactly like legacy's `shouldLogDebugMessage` gate. The analytics event
/// is not dispatched: [`ClaudeAiMcpEligibility::analytics_state`] names the
/// values and [`CLAUDE_AI_MCP_ELIGIBILITY_EVENT`] the event, because both the
/// legacy `logEvent` body and this port's analytics service are inert.
pub fn fetch_claude_ai_mcp_configs_if_eligible(
    cache: &mut ClaudeAiMcpConfigsCache,
) -> BTreeMap<String, Value> {
    cache.get_or_fetch(|| {
        let env_value = std::env::var(ENABLE_CLAUDEAI_MCP_SERVERS).ok();
        let tokens = live_claude_ai_oauth_tokens();
        let eligibility = claude_ai_mcp_eligibility(env_value.as_deref(), tokens.as_ref());
        match eligibility {
            ClaudeAiMcpEligibility::DisabledEnvVar => {
                crate::log_debug("[claudeai-mcp] Disabled via env var");
                return BTreeMap::new();
            }
            ClaudeAiMcpEligibility::NoOauthToken => {
                crate::log_debug("[claudeai-mcp] No access token");
                return BTreeMap::new();
            }
            ClaudeAiMcpEligibility::MissingScope => {
                crate::log_debug(&format!(
                    "[claudeai-mcp] Missing {CLAUDE_AI_MCP_SERVERS_SCOPE} scope (scopes={})",
                    scopes_label(tokens.as_ref())
                ));
                return BTreeMap::new();
            }
            ClaudeAiMcpEligibility::Eligible => {}
        }
        let (Some(tokens), Ok(base_api_url)) =
            (tokens.as_ref(), crate::auth::configured_api_base_url())
        else {
            // An unapproved `CLAUDE_CODE_CUSTOM_OAUTH_URL` throws from
            // `getOauthConfig()`, which legacy's try/catch turns into `{}`.
            crate::log_debug("[claudeai-mcp] Fetch failed");
            return BTreeMap::new();
        };
        let request =
            ClaudeAiMcpFetchRequest::new(base_api_url.as_str(), tokens.access_token.as_str());
        crate::log_debug(&format!(
            "[claudeai-mcp] Fetching from {}",
            request.endpoint()
        ));
        match fetch_claude_ai_mcp_configs(&request) {
            Ok(servers) => {
                let configs = build_claude_ai_mcp_configs(&servers);
                crate::log_debug(&format!("[claudeai-mcp] Fetched {} servers", configs.len()));
                configs
            }
            Err(error) => {
                crate::log_debug(&format!("[claudeai-mcp] Fetch failed: {error}"));
                BTreeMap::new()
            }
        }
    })
}

fn scopes_label(tokens: Option<&ClaudeAiOauthTokens>) -> String {
    match tokens {
        Some(tokens) if !tokens.scopes.is_empty() => tokens.scopes.join(","),
        _ => "none".to_owned(),
    }
}

/// `clearClaudeAIMcpConfigsCache()` (`claudeai.ts:140-144`): drop the memoized
/// configs and the MCP needs-auth cache, so freshly-authorized connectors get
/// re-connected. The auth-cache path is resolved here as
/// `getMcpAuthCachePath()` does.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_claude_ai_mcp_configs_cache(
    cache: &mut ClaudeAiMcpConfigsCache,
    registry: &mut crate::mcp::McpRegistry,
) {
    let path = crate::mcp::mcp_auth_cache_path();
    clear_claude_ai_mcp_configs_cache_with_path(cache, registry, path.as_deref());
}

/// [`clear_claude_ai_mcp_configs_cache`] with the cache path injected; `None`
/// wipes only the in-memory entries, which keeps tests hermetic.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_claude_ai_mcp_configs_cache_with_path(
    cache: &mut ClaudeAiMcpConfigsCache,
    registry: &mut crate::mcp::McpRegistry,
    auth_cache_path: Option<&Path>,
) {
    cache.clear();
    registry.clear_mcp_auth_cache(auth_cache_path);
}

/// `hasClaudeAiMcpEverConnected(name)` (`claudeai.ts:162-164`) over an
/// in-memory config document. Missing, non-array and non-string entries are all
/// "not seen"; legacy's `?? []` covers the missing case and `includes` is
/// strict equality, so `["1"]` never matches the string `"1"`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_claude_ai_mcp_ever_connected_in_config(config: &Value, name: &str) -> bool {
    config
        .get(CLAUDE_AI_MCP_EVER_CONNECTED_KEY)
        .and_then(Value::as_array)
        .is_some_and(|seen| seen.iter().any(|entry| entry.as_str() == Some(name)))
}

/// `markClaudeAiMcpConnected(name)` (`claudeai.ts:154-160`) over an in-memory
/// config document. Idempotent: an already-present name returns `false` and
/// leaves the document untouched, the same-reference return legacy uses to
/// skip the write.
///
/// A malformed (non-array) marker member is replaced by a one-element array.
/// Legacy's type says `string[]`; this is the only place the restore can meet
/// a hand-edited document, and replacing is the behaviour that cannot lose the
/// connector being recorded.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn mark_claude_ai_mcp_connected_in_config(config: &mut Value, name: &str) -> bool {
    let Some(object) = config.as_object_mut() else {
        return false;
    };
    if object
        .get(CLAUDE_AI_MCP_EVER_CONNECTED_KEY)
        .and_then(Value::as_array)
        .is_some_and(|seen| seen.iter().any(|entry| entry.as_str() == Some(name)))
    {
        return false;
    }
    match object.get_mut(CLAUDE_AI_MCP_EVER_CONNECTED_KEY) {
        Some(Value::Array(seen)) => seen.push(Value::String(name.to_owned())),
        _ => {
            object.insert(CLAUDE_AI_MCP_EVER_CONNECTED_KEY.to_owned(), json!([name]));
        }
    }
    true
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// The global-config ladder (`getGlobalConfig`): the Rust port's faithful
/// `.claude.json` / `.config.json` / OAuth-suffixed fallback, plus the backup
/// directory the writer uses.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn global_config_ladder() -> Result<(PathBuf, Value, PathBuf)> {
    let paths = crate::config::SettingsPaths::resolve()?;
    Ok((
        paths.legacy_global_config_file(),
        crate::config::default_global_config(),
        paths.codeness_home.join("backups"),
    ))
}

/// `markClaudeAiMcpConnected` (`claudeai.ts:154-160`) against the live global
/// config. Returns `true` only when the file was written.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn mark_claude_ai_mcp_connected(name: &str) -> Result<bool> {
    let (file, defaults, backup_dir) = global_config_ladder()?;
    mark_claude_ai_mcp_connected_in_file(&file, &defaults, &backup_dir, now_millis(), name)
}

/// [`mark_claude_ai_mcp_connected`] with every path injected, so a test never
/// touches the host's real config.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn mark_claude_ai_mcp_connected_in_file(
    file: &Path,
    defaults: &Value,
    backup_dir: &Path,
    now_ms: u64,
    name: &str,
) -> Result<bool> {
    let mut config = crate::config::load_global_config(file, defaults, backup_dir, now_ms).config;
    if !mark_claude_ai_mcp_connected_in_config(&mut config, name) {
        return Ok(false);
    }
    crate::config::save_global_config(file, &config, defaults)?;
    Ok(true)
}

/// `hasClaudeAiMcpEverConnected` (`claudeai.ts:162-164`) against the live
/// global config. A config that cannot be resolved or read answers `false`,
/// matching `getGlobalConfig()`'s defaults fallback.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_claude_ai_mcp_ever_connected(name: &str) -> bool {
    let Ok((file, defaults, backup_dir)) = global_config_ladder() else {
        return false;
    };
    has_claude_ai_mcp_ever_connected_in_file(&file, &defaults, &backup_dir, now_millis(), name)
}

/// [`has_claude_ai_mcp_ever_connected`] with every path injected.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_claude_ai_mcp_ever_connected_in_file(
    file: &Path,
    defaults: &Value,
    backup_dir: &Path,
    now_ms: u64,
    name: &str,
) -> bool {
    let config = crate::config::load_global_config(file, defaults, backup_dir, now_ms).config;
    has_claude_ai_mcp_ever_connected_in_config(&config, name)
}

// ---------------------------------------------------------------------------
// claudeai-proxy transport
//
// Legacy `connectToServer`'s `claudeai-proxy` arm (`client.ts:862-896`) plus
// the fetch wrapper it installs (`createClaudeAiProxyFetch`, `:368-418`).
// ---------------------------------------------------------------------------

/// Legacy `getOauthConfig().MCP_PROXY_PATH` for prod and staging
/// (`src/constants/oauth.ts:103`, `:141`).
pub const MCP_PROXY_PATH: &str = "/v1/mcp/{server_id}";
/// Legacy `PROD_OAUTH_CONFIG.MCP_PROXY_URL` (`oauth.ts:102`).
pub const PROD_MCP_PROXY_URL: &str = "https://mcp-proxy.anthropic.com";
/// Legacy `STAGING_OAUTH_CONFIG.MCP_PROXY_URL` (`oauth.ts:140`), which only an
/// `ant` build with `USE_STAGING_OAUTH` can select.
pub const STAGING_MCP_PROXY_URL: &str = "https://mcp-proxy-staging.anthropic.com";
/// Legacy local dev proxy (`oauth.ts:171-172`), reached with `ant` +
/// `USE_LOCAL_OAUTH`. Its path is a different shape from prod's: the local
/// toolbox routes through `/v1/toolbox/shttp`.
pub const LOCAL_MCP_PROXY_URL: &str = "http://localhost:8205";
pub const LOCAL_MCP_PROXY_PATH: &str = "/v1/toolbox/shttp/mcp/{server_id}";
/// The one path parameter legacy substitutes (`client.ts:876`).
pub const MCP_PROXY_SERVER_ID_PLACEHOLDER: &str = "{server_id}";
/// The session header legacy sets in `requestInit` (`client.ts:891`).
pub const CLAUDE_AI_PROXY_SESSION_HEADER: &str = "X-Mcp-Client-Session-Id";
/// Legacy's throw when a connector is connected without a claude.ai token
/// (`client.ts:871-873`), verbatim.
pub const CLAUDE_AI_PROXY_MISSING_TOKEN: &str = "No claude.ai OAuth token found";

/// Legacy `getOauthConfigType()` (`src/constants/oauth.ts:6-16`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OauthConfigType {
    Prod,
    Staging,
    Local,
}

/// `getOauthConfigType` as a pure function: only `USER_TYPE === 'ant'` reaches
/// the local/staging tables, local wins over staging, and truthiness is
/// `isEnvTruthy` rather than presence.
pub fn oauth_config_type_from(
    user_type: Option<&str>,
    use_local_oauth: bool,
    use_staging_oauth: bool,
) -> OauthConfigType {
    if user_type != Some("ant") {
        return OauthConfigType::Prod;
    }
    if use_local_oauth {
        return OauthConfigType::Local;
    }
    if use_staging_oauth {
        return OauthConfigType::Staging;
    }
    OauthConfigType::Prod
}

/// [`oauth_config_type_from`] over the process environment.
pub fn live_oauth_config_type() -> OauthConfigType {
    let user_type = std::env::var("USER_TYPE").ok();
    oauth_config_type_from(
        user_type.as_deref(),
        crate::config::env_truthy("USE_LOCAL_OAUTH"),
        crate::config::env_truthy("USE_STAGING_OAUTH"),
    )
}

/// One `{MCP_PROXY_URL, MCP_PROXY_PATH}` pair from legacy's OAuth config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McpProxyConfig {
    pub url: &'static str,
    pub path: &'static str,
}

impl McpProxyConfig {
    /// `${url}${path.replace('{server_id}', id)}` (`client.ts:876`).
    ///
    /// JavaScript's single-argument `String.replace` swaps the FIRST match, so
    /// an id that itself contains `{server_id}` is left alone in the tail;
    /// every legacy table has exactly one placeholder, but the spelling is
    /// kept because a test (and a reader) can tell this apart from
    /// `replaceAll`.
    pub fn proxy_url(&self, connector_id: &str) -> String {
        format!(
            "{}{}",
            self.url,
            self.path
                .replacen(MCP_PROXY_SERVER_ID_PLACEHOLDER, connector_id, 1)
        )
    }
}

impl OauthConfigType {
    /// The `MCP_PROXY_*` pair for this config type.
    pub fn mcp_proxy(self) -> McpProxyConfig {
        match self {
            Self::Prod => McpProxyConfig {
                url: PROD_MCP_PROXY_URL,
                path: MCP_PROXY_PATH,
            },
            Self::Staging => McpProxyConfig {
                url: STAGING_MCP_PROXY_URL,
                path: MCP_PROXY_PATH,
            },
            Self::Local => McpProxyConfig {
                url: LOCAL_MCP_PROXY_URL,
                path: LOCAL_MCP_PROXY_PATH,
            },
        }
    }
}

/// [`OauthConfigType::mcp_proxy`] for the live process.
///
/// `getOauthConfig()` throws on an unapproved `CLAUDE_CODE_CUSTOM_OAUTH_URL`
/// before any field is read (`oauth.ts:200-207`), and the override object it
/// then builds (`:208-221`) rewrites `BASE_API_URL`, the authorize/token URLs
/// and the file suffix but **not** `MCP_PROXY_URL`/`MCP_PROXY_PATH`. So the
/// custom base is validated here and then discarded: a FedStart deployment
/// keeps proxying connectors through Anthropic's proxy table, which is what
/// legacy does.
pub fn live_mcp_proxy_config() -> Result<McpProxyConfig> {
    let _approved_base = crate::auth::custom_oauth_base()?;
    Ok(live_oauth_config_type().mcp_proxy())
}

/// The full proxy endpoint for one connector, from the live OAuth config.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn claude_ai_proxy_url(connector_id: &str) -> Result<String> {
    Ok(live_mcp_proxy_config()?.proxy_url(connector_id))
}

/// Legacy `getMCPUserAgent()` (`src/utils/http.ts:37-50`):
/// `claude-code/<VERSION>` plus an optional
/// ` (<entrypoint>, agent-sdk/<v>, client-app/<v>)` suffix, in that order, with
/// empty variables treated as absent.
///
/// Byte-identical to the private `mcp.rs` helper the HTTP/WS handshakes use
/// (`mcp.rs:10342-10369`); it is repeated here rather than made public so this
/// module owns the two headers legacy's proxy arm sets itself.
pub fn claude_ai_proxy_user_agent_with(
    entrypoint: Option<&str>,
    agent_sdk_version: Option<&str>,
    client_app: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if let Some(value) = entrypoint.filter(|value| !value.is_empty()) {
        parts.push(value.to_owned());
    }
    if let Some(value) = agent_sdk_version.filter(|value| !value.is_empty()) {
        parts.push(format!("agent-sdk/{value}"));
    }
    if let Some(value) = client_app.filter(|value| !value.is_empty()) {
        parts.push(format!("client-app/{value}"));
    }
    let suffix = if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    };
    format!("claude-code/{}{suffix}", crate::bootstrap::legacy_version())
}

/// The live `getMCPUserAgent()` value for the current process.
pub fn claude_ai_proxy_user_agent() -> String {
    let entrypoint = std::env::var("CLAUDE_CODE_ENTRYPOINT").ok();
    let agent_sdk_version = std::env::var("CLAUDE_AGENT_SDK_VERSION").ok();
    let client_app = std::env::var("CLAUDE_AGENT_SDK_CLIENT_APP").ok();
    claude_ai_proxy_user_agent_with(
        entrypoint.as_deref(),
        agent_sdk_version.as_deref(),
        client_app.as_deref(),
    )
}

/// The proxy transport's own header set: exactly the three headers legacy's
/// arm contributes beyond the shared Streamable-HTTP ones.
///
/// * `User-Agent` and `X-Mcp-Client-Session-Id` are the `requestInit` pair
///   (`client.ts:889-892`); `getSessionId()` is this port's
///   [`crate::api::process_session_id`].
/// * `Authorization` is what `createClaudeAiProxyFetch` sets per request
///   (`client.ts:377-379`).
///
/// `Content-Type`, `Accept: application/json, text/event-stream`,
/// `mcp-protocol-version` and the echoed `mcp-session-id` are NOT here: the
/// shared HTTP client already writes all four (`mcp.rs` `HttpMcpClient::post`),
/// and a second copy would put duplicate `Accept` values on the wire.
pub fn claude_ai_proxy_headers(
    user_agent: &str,
    session_id: &str,
    access_token: &str,
) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Authorization".to_owned(), format!("Bearer {access_token}")),
        ("User-Agent".to_owned(), user_agent.to_owned()),
        (
            CLAUDE_AI_PROXY_SESSION_HEADER.to_owned(),
            session_id.to_owned(),
        ),
    ])
}

/// Legacy `McpClaudeAIProxyServerConfigSchema` (`types.ts:108-115`) plus the
/// `name` the loader injects: `{type: 'claudeai-proxy', url, id}`.
///
/// `url` is the CONNECTOR's address, not the proxy's — it is what `mcp list`
/// renders and what `getServerUrl` reports; the transport ignores it. There is
/// no `scope` field: zod strips a file-supplied one for every transport, and
/// the claude.ai provenance is carried on `ScopedMcpServer.scope` by the merge
/// path (`merge_claude_ai_mcp_servers`), exactly as `addScopeToServers` does.
#[derive(Clone, Debug, Deserialize)]
pub struct ClaudeAiProxyTransport {
    pub url: String,
    pub id: String,
}

/// One `claudeai-proxy` server entry: the injected `name` plus the schema
/// fields.
#[derive(Clone, Debug, Deserialize)]
pub struct ClaudeAiProxyServerConfig {
    pub name: String,
    #[serde(flatten)]
    pub transport: ClaudeAiProxyTransport,
}

impl ClaudeAiProxyServerConfig {
    /// [`McpClaudeAIProxyServerConfigSchema`](Self) over a `mcpServers` value,
    /// the way `parse_server_configs` parses every other transport.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn from_value(name: &str, value: &Value) -> Result<Self> {
        let mut document = value.clone();
        document
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("MCP server '{name}' must be an object"))?
            .insert("name".to_owned(), Value::String(name.to_owned()));
        serde_json::from_value(document)
            .map_err(|error| anyhow::anyhow!("MCP server '{name}': {error}"))
    }
}

/// Why a connector cannot be authorized. Legacy has one arm: no token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeAiProxyAuthError {
    /// `!tokens` in the connect arm (`client.ts:870-873`) or inside the fetch
    /// wrapper (`:372-375`).
    NoToken,
}

impl std::fmt::Display for ClaudeAiProxyAuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoToken => write!(formatter, "{CLAUDE_AI_PROXY_MISSING_TOKEN}"),
        }
    }
}

impl std::error::Error for ClaudeAiProxyAuthError {}

impl ClaudeAiProxyAuthError {
    /// The port's typed error: `McpErrorKind::Auth` is what
    /// `register_startup_entry` turns into the needs-auth slot
    /// (`mcp.rs:15663-15675`), so a connector without a claude.ai token is
    /// recorded and rendered rather than crashing the run.
    pub fn into_mcp_error(self) -> crate::mcp::McpError {
        crate::mcp::McpError {
            kind: crate::mcp::McpErrorKind::Auth,
            message: self.to_string(),
            code: None,
            data: None,
        }
    }
}

/// The claude.ai bearer a connector request carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeAiProxyAuth {
    access_token: String,
}

impl ClaudeAiProxyAuth {
    /// `getClaudeAIOAuthTokens()` gated the way the connect arm does it: a
    /// missing record and an empty `accessToken` are both legacy's `!tokens`
    /// (`client.ts:870-873`, and the same test at `:372-375`).
    pub fn from_tokens(
        tokens: Option<&ClaudeAiOauthTokens>,
    ) -> std::result::Result<Self, ClaudeAiProxyAuthError> {
        match tokens {
            Some(tokens) if !tokens.access_token.is_empty() => Ok(Self {
                access_token: tokens.access_token.clone(),
            }),
            _ => Err(ClaudeAiProxyAuthError::NoToken),
        }
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    /// `checkAndRefreshOAuthTokenIfNeeded()` as the fetch wrapper calls it
    /// before every request (`client.ts:371`): refresh only when the stored
    /// credential is inside its five-minute expiry buffer, and adopt a token
    /// another process refreshed first.
    ///
    /// [`crate::auth::refresh_stored_oauth`] is exactly that non-forcing half:
    /// it returns the stored token when it differs from the one passed in, and
    /// only exchanges the refresh token when the caller's copy is the stored
    /// one AND it is expired. A store that cannot be read, a credential with no
    /// refresh token, or a non-Claude.ai scope set all leave this token alone —
    /// the request then goes out with what it has and the provider decides.
    pub fn refreshed_if_expired(self, config_dir: &Path) -> Self {
        match crate::auth::refresh_stored_oauth(config_dir, self.access_token()) {
            Ok(Some(refreshed)) if !refreshed.access_token.is_empty() => Self {
                access_token: refreshed.access_token,
            },
            _ => self,
        }
    }
}

/// The live bearer: [`live_claude_ai_oauth_tokens`], then the eager refresh.
///
/// No scope check: legacy's connect arm reads `getClaudeAIOAuthTokens()` and
/// asks only for an `accessToken` (`client.ts:870`). The `user:mcp_servers`
/// scope gates the CONFIG FETCH (`claudeai.ts:66-72`), not the transport, so a
/// connector already in the config list connects with whatever bearer the user
/// has.
pub fn live_claude_ai_proxy_auth() -> std::result::Result<ClaudeAiProxyAuth, ClaudeAiProxyAuthError>
{
    let auth = ClaudeAiProxyAuth::from_tokens(live_claude_ai_oauth_tokens().as_ref())?;
    match crate::auth::config_dir() {
        Ok(config_dir) => Ok(auth.refreshed_if_expired(&config_dir)),
        Err(_) => Ok(auth),
    }
}

/// The retry decision of `createClaudeAiProxyFetch` (`client.ts:389-417`).
///
/// `refreshed` is what `handleOAuth401Error(sentToken)` produced (`:398`), and
/// `reread` is the "ELOCKED contention: another connector may have won the
/// lockfile" read (`:404-408`). Legacy retries exactly once, and only when the
/// token that would be sent is DIFFERENT from the one that just failed —
/// otherwise a connector whose downstream service genuinely wants its own auth
/// would pay two round trips for every request (`:394-397`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn proxy_retry_token_after_401(
    sent_token: &str,
    refreshed: Option<&str>,
    reread: Option<&str>,
) -> Option<String> {
    if let Some(token) = refreshed.filter(|token| !token.is_empty() && *token != sent_token) {
        return Some(token.to_owned());
    }
    reread
        .filter(|token| !token.is_empty() && *token != sent_token)
        .map(str::to_owned)
}

/// [`proxy_retry_token_after_401`] over the port's credential store: the
/// forced-refresh outcome plus legacy's contention re-read.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn refresh_claude_ai_proxy_token_after_401(
    config_dir: &Path,
    sent_token: &str,
) -> Option<String> {
    let refreshed = crate::auth::refresh_stored_oauth(config_dir, sent_token)
        .ok()
        .flatten()
        .map(|credential| credential.access_token);
    let reread = crate::auth::settings_sync_oauth_tokens(config_dir).map(|(token, _)| token);
    proxy_retry_token_after_401(sent_token, refreshed.as_deref(), reread.as_deref())
}

/// [`claude_ai_proxy_http_config`] with the proxy table injected, so the URL and
/// header shape are testable without a live OAuth config.
///
/// The result is a plain [`crate::mcp::HttpServerConfig`]: legacy constructs the
/// same `StreamableHTTPClientTransport` for `http` and `claudeai-proxy`
/// (`client.ts:857`, `:896`), so the proxy transport inherits the port's
/// request shaping, session header, 60 s per-request timeout and 401 →
/// [`crate::mcp::McpErrorKind::Auth`] classification unchanged.
pub fn claude_ai_proxy_http_config_with(
    proxy: McpProxyConfig,
    config: &ClaudeAiProxyServerConfig,
    session_id: &str,
    access_token: &str,
) -> crate::mcp::HttpServerConfig {
    crate::mcp::HttpServerConfig {
        name: config.name.clone(),
        transport: crate::mcp::HttpConfig {
            url: proxy.proxy_url(&config.transport.id),
            headers: claude_ai_proxy_headers(
                &claude_ai_proxy_user_agent(),
                session_id,
                access_token,
            ),
            // A connector config has neither field in legacy's schema: no
            // `headersHelper` (the arm sets only its two headers) and no
            // per-server `oauth` block (`ClaudeAuthProvider` is created for
            // `http` only, `client.ts:798`). No `scope` either: claudeai-proxy
            // never consults one.
            headers_helper: None,
            oauth: None,
            scope: None,
        },
    }
}

/// [`claude_ai_proxy_http_config_with`] against the live proxy table.
pub fn claude_ai_proxy_http_config(
    config: &ClaudeAiProxyServerConfig,
    session_id: &str,
    auth: &ClaudeAiProxyAuth,
) -> Result<crate::mcp::HttpServerConfig> {
    Ok(claude_ai_proxy_http_config_with(
        live_mcp_proxy_config()?,
        config,
        session_id,
        auth.access_token(),
    ))
}

/// One connector's streamable-HTTP client, built from an already-resolved
/// bearer.
///
/// This is the `McpServerEntry::ClaudeAiProxy` connect arm: it returns the same
/// [`crate::mcp::McpClient`] trait object every other transport does, so
/// discovery, tool normalization, prompts, resources, list-changed and progress
/// all run through the shared registry paths.
pub fn connect_claude_ai_proxy(
    config: &ClaudeAiProxyServerConfig,
    session_id: &str,
    auth: &ClaudeAiProxyAuth,
) -> Result<Box<dyn crate::mcp::McpClient>> {
    let http = claude_ai_proxy_http_config(config, session_id, auth)?;
    let headers = http.transport.headers.clone();
    Ok(Box::new(crate::mcp::HttpMcpClient::connect_with_headers(
        &http, headers,
    )?))
}

/// The production connect: live proxy table, live claude.ai bearer.
///
/// A missing claude.ai token is legacy's throw, typed as
/// [`crate::mcp::McpErrorKind::Auth`] so the registry records the connector as
/// needing auth instead of reporting a generic transport failure. It is
/// deliberately NOT reported as a successful connection: nothing is fabricated,
/// and no request is sent without a bearer.
pub fn connect_live_claude_ai_proxy(
    config: &ClaudeAiProxyServerConfig,
    session_id: &str,
) -> Result<Box<dyn crate::mcp::McpClient>> {
    let auth =
        live_claude_ai_proxy_auth().map_err(|error| anyhow::Error::new(error.into_mcp_error()))?;
    connect_claude_ai_proxy(config, session_id, &auth)
}















































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
