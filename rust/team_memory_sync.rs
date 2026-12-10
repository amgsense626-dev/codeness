//! Team memory sync service — the `src/services/teamMemorySync/` port that
//! `rust/team_secret_scanner.rs` did not already cover.
//!
//! Legacy: `index.ts` (1,164 L) + `types.ts` (146 L) + `watcher.ts` (365 L) +
//! `teamMemSecretGuard.ts` (40 L). `secretScanner.ts` (294 L) is the sibling
//! module `team_secret_scanner.rs`; this file consumes it and never re-derives a
//! rule. Team memory is scoped per repo (owner/name from the git remote) and
//! shared by every authenticated org member.
//!
//! ## Wire contract (`index.ts:1-31`)
//!
//! ```text
//! GET  {base}/api/claude_code/team_memory?repo={owner/name}             → TeamMemoryData
//! GET  {base}/api/claude_code/team_memory?repo={owner/name}&view=hashes → metadata + entryChecksums only
//! PUT  {base}/api/claude_code/team_memory?repo={owner/name}             → upsert entries
//! 404 = no data yet, 304 = ETag matched, 412 = precondition failed, 413 = too
//! many entries (structured body)
//! ```
//!
//! ## Sync semantics (`index.ts:14-19`) — the rules, not the syntax
//!
//! * **Pull**: server wins per key. Every returned entry is written over the
//!   local file. Entries whose on-disk bytes already match are skipped so the
//!   mtime survives (the memory-file caches key off mtime).
//! * **Push**: only keys whose local `hashContent` differs from
//!   [`SyncState::server_checksums`] are uploaded. The server upserts, so keys
//!   absent from the PUT are preserved.
//! * **Deletions never propagate.** Deleting a local file leaves it on the
//!   server, and the next pull restores it — asserted by
//!   `pull_restores_a_locally_deleted_file`.
//! * **ETag**: `state.last_known_checksum` threads `If-None-Match` on GET and
//!   `If-Match` on PUT. A 412 means a teammate committed between our read and
//!   our write; the conflict loop refetches only per-key hashes
//!   (`?view=hashes`), so the retry delta naturally drops keys the teammate's
//!   push already matched.
//! * **413**: the server's structured body carries the *effective*
//!   `max_entries` (GrowthBook-tunable per org), so no client-side default
//!   exists. The value is cached and the next push truncates to it.
//!
//! ## What this port does not do (disclosed, not faked)
//!
//! * **No `fs.watch` leg.** Legacy watches the team directory with
//!   `fs.watch({recursive: true})` (`watcher.ts:167-229`). This crate has no
//!   directory-watch abstraction (the only watchers in-tree are the TUI's
//!   task-dir poll at `tty.rs:18179` and `fs.watchFile`-style polling in
//!   `git_state.rs`), so [`TeamMemoryWatcher`] ports the *debounce and
//!   suppression state machine* — the part with the bug history (`watcher.ts:45-51`:
//!   one no-oauth device emitted 167K push events over 2.5 days) — and takes one
//!   event at a time from the caller. A real watcher would feed
//!   [`TeamMemoryWatcher::on_watch_event`].
//! * **No `clearMemoryFileCaches()`** after a pull (`index.ts:853-855`): this
//!   CLI re-reads memory from disk per turn, so there is no cache to clear.
//! * **No telemetry sink.** Every `logEvent('tengu_team_mem_*', …)` payload is
//!   modelled as a field on the result structs ([`PullOutcome::error_type`],
//!   [`PushOutcome::conflict_retries`], …) for a wiring lane to forward; this
//!   module never calls the analytics queue, matching how `teleport.rs:41`
//!   documents the same boundary.
//! * **No production caller yet.** See the `mod` line note the lane report
//!   hands to the orchestrator.
//!
//! ## Deliberate behaviours worth keeping
//!
//! * A secret-bearing file is excluded from the upload and reported by rule id
//!   and label only — never the matched value (`index.ts:596-615`, PSR
//!   M22174). [`read_local_team_memory`] delegates the decision to
//!   `team_secret_scanner::team_mem_upload_choice`, so the size-cap precedence
//!   and the "first match only" rule stay in one place.
//! * Local paths from the server are validated before any write
//!   (`teamMemPaths.ts:265-284`): null bytes, percent-encoded traversal, NFKC
//!   traversal, backslashes, absolute paths, `..` escapes and symlink escapes
//!   are all refused. A refused key is skipped; it never aborts the batch.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::team_secret_scanner::SkippedSecretFile;

/// `TEAM_MEMORY_SYNC_TIMEOUT_MS` (`index.ts:71`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TEAM_MEMORY_SYNC_TIMEOUT_MS: u64 = 30_000;
/// `MAX_FILE_SIZE_BYTES` (`index.ts:75`): the server's per-entry default.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_FILE_SIZE_BYTES: u64 = 250_000;
/// `MAX_PUT_BODY_BYTES` (`index.ts:89`): stays under the API gateway's
/// unstructured HTML 413, which fires near 256-512KB (`index.ts:80-88`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_PUT_BODY_BYTES: usize = 200_000;
/// `MAX_RETRIES` (`index.ts:90`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_RETRIES: usize = 3;
/// `MAX_CONFLICT_RETRIES` (`index.ts:91`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_CONFLICT_RETRIES: usize = 2;
/// `DEBOUNCE_MS` (`watcher.ts:35`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEBOUNCE_MS: u64 = 2_000;
/// `getTeamMemorySyncEndpoint`'s env override (`index.ts:164-166`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TEAM_MEMORY_SYNC_URL_ENV: &str = "TEAM_MEMORY_SYNC_URL";
/// `CLAUDE_AI_PROFILE_SCOPE` (`src/constants/oauth.ts:34`). Team memory needs
/// the profile scope *and* the inference scope; `rust/settings_sync.rs:135`
/// deliberately needs only the latter, so the two predicates differ on purpose.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CLAUDE_AI_PROFILE_SCOPE: &str = "user:profile";

// ─── Sync state (`index.ts:93-127`) ─────────────────────────

/// Mutable per-session state, created once by the caller and threaded through
/// every call. Legacy's comment: "All mutable state … lives in a SyncState
/// object created by the caller and threaded through every call. This avoids
/// module-level mutable state and gives tests natural isolation."
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SyncState {
    /// Last known server checksum (ETag) for conditional requests.
    pub last_known_checksum: Option<String>,
    /// Per-key `sha256:<hex>` of what we believe the server holds. Filled from
    /// `entryChecksums` on pull and from local hashes on a successful push; the
    /// push delta is `local_hash != server_checksums[key]`.
    pub server_checksums: BTreeMap<String, String>,
    /// Server-enforced `max_entries`, learned only from a structured 413.
    /// `None` means "send everything and let the server be authoritative".
    pub server_max_entries: Option<usize>,
}

/// `createSyncState()` (`index.ts:121-127`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_sync_state() -> SyncState {
    SyncState::default()
}

/// `hashContent()` (`index.ts:129-136`): `sha256:` + hex over the **UTF-8
/// bytes** of the content. The format matches the server's `entryChecksums`
/// values so local-vs-server comparison is string equality.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn hash_content(content: &str) -> String {
    format!(
        "sha256:{}",
        crate::policy_limits::hex_sha256(content.as_bytes())
    )
}

// ─── Batching (`index.ts:415-460`) ──────────────────────────

/// `batchDeltaByBytes()`: greedy bin-packing over **sorted** keys, measured on
/// the serialized body so what we count is what goes on the wire.
///
/// Sorting is load-bearing, not cosmetic: deterministic batches keep the ETag
/// chain stable when the conflict loop retries after a partial commit. A single
/// entry larger than [`MAX_PUT_BODY_BYTES`] gets its own solo batch, which is
/// safe because [`MAX_FILE_SIZE_BYTES`] already caps a file at 250K and the
/// gateway's real threshold is higher than our soft cap.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn batch_delta_by_bytes(delta: &BTreeMap<String, String>) -> Vec<BTreeMap<String, String>> {
    if delta.is_empty() {
        return Vec::new();
    }
    // `Buffer.byteLength('{"entries":{}}', 'utf8')`.
    const EMPTY_BODY_BYTES: usize = 14;
    // `jsonStringify(k)` + `jsonStringify(v)` + 2 for "colon + comma". The comma
    // over-counts by one on the final entry of a batch — harmless slack legacy
    // also carries (`index.ts:436-440`).
    let entry_bytes = |key: &str, value: &str| -> usize {
        crate::json::stringify_js(&Value::String(key.to_owned())).len()
            + crate::json::stringify_js(&Value::String(value.to_owned())).len()
            + 2
    };

    let mut batches: Vec<BTreeMap<String, String>> = Vec::new();
    let mut current: BTreeMap<String, String> = BTreeMap::new();
    let mut current_bytes = EMPTY_BODY_BYTES;
    // `Object.keys(delta).sort()` — byte order here, which equals JS' UTF-16
    // code-unit order for every BMP key. Team-memory keys are paths.
    for (key, value) in delta {
        let added = entry_bytes(key, value);
        if current_bytes + added > MAX_PUT_BODY_BYTES && !current.is_empty() {
            batches.push(std::mem::take(&mut current));
            current_bytes = EMPTY_BODY_BYTES;
        }
        current.insert(key.clone(), value.clone());
        current_bytes += added;
    }
    batches.push(current);
    batches
}

// ─── Eligibility & endpoint (`index.ts:146-184`) ────────────

/// The inputs `isUsingOAuth()` reads (`index.ts:151-161`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamMemoryEligibility {
    /// `getAPIProvider() === 'firstParty'`.
    pub api_provider_first_party: bool,
    /// `isFirstPartyAnthropicBaseUrl()`.
    pub base_url_first_party: bool,
    /// `getClaudeAIOAuthTokens()?.accessToken`.
    pub oauth_access_token: Option<String>,
    /// `getClaudeAIOAuthTokens()?.scopes`.
    pub oauth_scopes: Vec<String>,
}

/// `isUsingOAuth()`: first-party provider **and** first-party base URL **and** a
/// bearer carrying both `user:inference` and `user:profile`. There is no API-key
/// path — team memory is OAuth-only.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_using_oauth(eligibility: &TeamMemoryEligibility) -> bool {
    if !eligibility.api_provider_first_party || !eligibility.base_url_first_party {
        return false;
    }
    let has_token = eligibility
        .oauth_access_token
        .as_deref()
        .is_some_and(|token| !token.trim().is_empty());
    let has_scope = |scope: &str| eligibility.oauth_scopes.iter().any(|s| s == scope);
    has_token
        && has_scope(crate::policy_limits::CLAUDE_AI_INFERENCE_SCOPE)
        && has_scope(CLAUDE_AI_PROFILE_SCOPE)
}

/// `isTeamMemorySyncAvailable()` (`index.ts:759-764`) — the exported predicate.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_team_memory_sync_available(eligibility: &TeamMemoryEligibility) -> bool {
    is_using_oauth(eligibility)
}

/// `getTeamMemorySyncEndpoint()` (`index.ts:163-167`), minus the slug: the
/// caller appends `&view=hashes` for the metadata probe.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn endpoint(base_api_url: &str, repo_slug: &str) -> String {
    format!(
        "{}/api/claude_code/team_memory?repo={}",
        base_api_url.trim_end_matches('/'),
        // `encodeURIComponent(repoSlug)`. `rust/mcp.rs:5400`'s helper leaves
        // `!'()*` unescaped, exactly as JS does; `owner/repo` only needs the
        // slash escaped, which it does.
        crate::mcp::encode_uri_component(repo_slug)
    )
}

/// `process.env.TEAM_MEMORY_SYNC_URL || getOauthConfig().BASE_API_URL`
/// (`index.ts:164-165`). Empty or whitespace-only reads as unset.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn configured_sync_base_url(read: impl Fn(&str) -> Option<String>) -> Option<String> {
    read(TEAM_MEMORY_SYNC_URL_ENV)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// One sync request's fixed inputs. `repo_slug` and `access_token` are resolved
/// by the caller because both are session facts, not service state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamMemorySyncRequest {
    /// `TEAM_MEMORY_SYNC_URL` or `BASE_API_URL`, already trimmed.
    pub base_api_url: String,
    /// `owner/name` from [`github_repo`].
    pub repo_slug: String,
    pub access_token: String,
    pub user_agent: String,
}

impl TeamMemorySyncRequest {
    /// `getTeamMemorySyncEndpoint(repoSlug)`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn url(&self) -> String {
        endpoint(&self.base_api_url, &self.repo_slug)
    }

    /// The `?view=hashes` probe URL (`index.ts:326`).
    pub fn hashes_url(&self) -> String {
        format!("{}&view=hashes", self.url())
    }

    /// `getAuthHeaders()` (`index.ts:169-184`): bearer + OAuth beta +
    /// user-agent, in that order (axios sends insertion order).
    pub fn auth_headers(&self) -> Result<Vec<(String, String)>, String> {
        if self.access_token.trim().is_empty() {
            return Err("No OAuth token available for team memory sync".to_owned());
        }
        Ok(vec![
            (
                "Authorization".to_owned(),
                format!("Bearer {}", self.access_token),
            ),
            (
                "anthropic-beta".to_owned(),
                crate::policy_limits::OAUTH_BETA_HEADER.to_owned(),
            ),
            ("User-Agent".to_owned(), self.user_agent.clone()),
        ])
    }
}

// ─── Transport seam ─────────────────────────────────────────

/// HTTP verb of one sync request. Legacy issues exactly these two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TeamMemoryHttpMethod {
    Get,
    Put,
}

/// One fully-built request. `headers` is insertion-ordered and excludes axios'
/// default `Accept`, which the reqwest transport adds first (the convention
/// `teleport.rs:407-418` documents for the same reason).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamMemoryHttpRequest {
    pub method: TeamMemoryHttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// One received response. `etag` is the raw header value; the quote-stripping
/// happens in the caller, matching `index.ts:250`'s `replace(/^"|"$/g, '')`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamMemoryHttpResponse {
    pub status: u16,
    pub etag: Option<String>,
    pub body: String,
}

/// `classifyAxiosError` (`src/utils/errors.ts`) over the sync endpoints, as
/// kinds rather than axios shapes.
///
/// The distinction matters because the three call sites differ: a GET rejects
/// any status outside `200|304|404`, so a 500 arrives here as [`Self::Http`]; a
/// PUT rejects anything outside `200|412`, so a 413 arrives as [`Self::Http`]
/// with the structured body still attached to the transport error's response.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TeamMemoryTransportError {
    /// 401/403 — `classifyAxiosError`'s `auth` arm.
    Auth { status: u16, message: String },
    /// `ECONNABORTED` — axios' timeout code.
    Timeout { message: String },
    /// `ECONNREFUSED` / `ENOTFOUND`.
    Network { message: String },
    /// Any other received status; `body` is the response text so the 413 parser
    /// can still read `error.details`.
    Http {
        status: u16,
        message: String,
        body: String,
    },
    /// Not an axios error at all (client construction, TLS init, …).
    Other { message: String },
}

impl TeamMemoryTransportError {
    /// The HTTP status, when the failure carried one. Mirrors
    /// `classifyAxiosError`'s optional `status`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Auth { status, .. } => Some(*status),
            Self::Http { status, .. } => Some(*status),
            Self::Timeout { .. } | Self::Network { .. } | Self::Other { .. } => None,
        }
    }

    /// The message `classifyAxiosError` returns: axios' own text for a status
    /// rejection, the runtime's text otherwise.
    pub fn message(&self) -> &str {
        match self {
            Self::Auth { message, .. }
            | Self::Timeout { message }
            | Self::Network { message }
            | Self::Http { message, .. }
            | Self::Other { message } => message,
        }
    }

    /// The error body, for the structured 413 parser. Empty when the failure
    /// had no response (timeout/network/other).
    pub fn body(&self) -> &str {
        match self {
            Self::Http { body, .. } => body,
            _ => "",
        }
    }

    /// `axios.isAxiosError(e) && e.response?.data` — used by the PUT catch to
    /// stringify the body into its debug line.
    pub fn has_response(&self) -> bool {
        matches!(self, Self::Auth { .. } | Self::Http { .. })
    }
}

/// The injectable HTTP seam. Production is [`ReqwestTeamMemoryTransport`];
/// tests script responses so no test reaches a socket.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait TeamMemoryTransport {
    fn send(
        &self,
        request: &TeamMemoryHttpRequest,
    ) -> Result<TeamMemoryHttpResponse, TeamMemoryTransportError>;
}

/// Blocking `reqwest` transport, shaped like `teleport.rs`'s
/// [`crate::teleport::TeleportClient`]: no status rejection at this layer, so
/// every received status reaches the per-endpoint mapping.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ReqwestTeamMemoryTransport {
    client: reqwest::blocking::Client,
}

impl ReqwestTeamMemoryTransport {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(TEAM_MEMORY_SYNC_TIMEOUT_MS))
            .build()?;
        Ok(Self { client })
    }
}

impl TeamMemoryTransport for ReqwestTeamMemoryTransport {
    fn send(
        &self,
        request: &TeamMemoryHttpRequest,
    ) -> Result<TeamMemoryHttpResponse, TeamMemoryTransportError> {
        let base = match request.method {
            TeamMemoryHttpMethod::Get => self.client.get(&request.url),
            TeamMemoryHttpMethod::Put => self.client.put(&request.url),
        };
        // axios' default `Accept`, sent before the explicit headers.
        let mut call = base.header(reqwest::header::ACCEPT, "application/json, text/plain, */*");
        for (name, value) in &request.headers {
            call = call.header(name, value);
        }
        if let Some(body) = &request.body {
            call = call.body(body.clone());
        }
        let response = call.send().map_err(classify_reqwest_error)?;
        let status = response.status().as_u16();
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        // A body read that fails after the status arrived is a transport
        // failure with no usable status, which is what axios' own
        // `ECONNABORTED` arm looks like.
        let body = response
            .text()
            .map_err(|error| TeamMemoryTransportError::Other {
                message: error.to_string(),
            })?;
        Ok(TeamMemoryHttpResponse { status, etag, body })
    }
}

/// `classifyAxiosError`'s no-response arms. `reqwest` splits the same way with
/// `is_timeout` / `is_connect` (compare `teleport.rs:379-395`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn classify_reqwest_error(error: reqwest::Error) -> TeamMemoryTransportError {
    if error.is_timeout() {
        return TeamMemoryTransportError::Timeout {
            message: error.to_string(),
        };
    }
    if error.is_connect() {
        return TeamMemoryTransportError::Network {
            message: error.to_string(),
        };
    }
    TeamMemoryTransportError::Other {
        message: error.to_string(),
    }
}

/// `classifyAxiosError` for a received status: 401/403 is `auth`, everything
/// else is an `http` failure whose message is axios' own text.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn classify_status(status: u16, body: &str) -> TeamMemoryTransportError {
    let message = format!("Request failed with status code {status}");
    if status == 401 || status == 403 {
        TeamMemoryTransportError::Auth { status, message }
    } else {
        TeamMemoryTransportError::Http {
            status,
            message,
            body: body.to_owned(),
        }
    }
}
// ─── Typed results (`types.ts:74-156`) ──────────────────────

/// `TeamMemoryDataSchema` (`types.ts:16-38`): the GET envelope. `entry_checksums`
/// is optional for forward-compat with a pre-#283027 server, and empty when
/// `entries` is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamMemoryData {
    pub organization_id: String,
    pub repo: String,
    pub version: i64,
    pub last_modified: String,
    pub checksum: String,
    pub entries: BTreeMap<String, String>,
    pub entry_checksums: BTreeMap<String, String>,
}

/// `TeamMemorySyncFetchResult` (`types.ts:77-87`). The four terminal states are
/// variants rather than four flags because legacy's callers always branch on
/// `success` / `notModified` / `isEmpty` in that order; a state machine makes
/// the same order structural.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum FetchOutcome {
    /// 200 with a parsed envelope.
    Data {
        data: TeamMemoryData,
        checksum: Option<String>,
    },
    /// 304: ETag matched, nothing changed.
    NotModified { checksum: Option<String> },
    /// 404: no data exists yet — success, not an error.
    Empty,
    /// A failed attempt. `skip_retry` reproduces the auth/parse legs, where a
    /// retry can never help.
    Failed {
        error: String,
        skip_retry: bool,
        error_type: FetchErrorType,
        http_status: Option<u16>,
    },
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl FetchOutcome {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn success(&self) -> bool {
        !matches!(self, Self::Failed { .. })
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Failed { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// `errorType?: 'auth' | 'timeout' | 'network' | 'parse' | 'unknown'` — the
/// fetch-side union from `types.ts:85`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum FetchErrorType {
    Auth,
    Timeout,
    Network,
    Parse,
    Unknown,
}

impl FetchErrorType {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::Parse => "parse",
            Self::Unknown => "unknown",
        }
    }
}

/// `TeamMemoryHashesResult` (`types.ts:94-102`): the `?view=hashes` probe.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HashesResult {
    pub version: Option<i64>,
    pub checksum: Option<String>,
    pub entry_checksums: BTreeMap<String, String>,
}

/// `TeamMemorySyncUploadResult` (`types.ts:129-156`), including the structured
/// 413 fields. `server_error_code` is the string legacy passes straight through
/// to the Datadog facet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct UploadResult {
    pub success: bool,
    pub checksum: Option<String>,
    pub last_modified: Option<String>,
    /// 412 Precondition Failed.
    pub conflict: bool,
    pub error: Option<String>,
    pub error_type: Option<PushErrorType>,
    pub http_status: Option<u16>,
    pub server_error_code: Option<String>,
    pub server_max_entries: Option<usize>,
    pub server_received_entries: Option<usize>,
}

/// `TeamMemorySyncPushResult`'s `errorType` union (`types.ts:115-123`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PushErrorType {
    Auth,
    Timeout,
    Network,
    Conflict,
    Unknown,
    NoOauth,
    NoRepo,
}

impl PushErrorType {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::Conflict => "conflict",
            Self::Unknown => "unknown",
            Self::NoOauth => "no_oauth",
            Self::NoRepo => "no_repo",
        }
    }
}

/// `TeamMemorySyncPushResult` (`types.ts:107-124`). `conflict_retries` and
/// `put_batches` are the two push telemetry fields legacy folds into
/// `tengu_team_mem_sync_push`; they live here so the wiring lane can forward
/// them without re-running the loop.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PushOutcome {
    pub success: bool,
    pub files_uploaded: usize,
    pub checksum: Option<String>,
    pub conflict: bool,
    pub conflict_retries: usize,
    pub put_batches: Option<usize>,
    pub error: Option<String>,
    pub skipped_secrets: Vec<SkippedSecretFile>,
    pub error_type: Option<PushErrorType>,
    pub http_status: Option<u16>,
    pub server_error_code: Option<String>,
    pub server_max_entries: Option<usize>,
    pub server_received_entries: Option<usize>,
}

/// `pullTeamMemory`'s return (`index.ts:773-780`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PullOutcome {
    pub success: bool,
    pub files_written: usize,
    /// Every entry the server returned, whether or not it reached disk.
    pub entry_count: usize,
    pub not_modified: bool,
    pub error: Option<String>,
}

/// `syncTeamMemory`'s return (`index.ts:1153-1158`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SyncOutcome {
    pub success: bool,
    pub files_pulled: usize,
    pub files_pushed: usize,
    pub error: Option<String>,
}

// ─── Envelope parsing (`types.ts:16-57`) ────────────────────

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn string_map(value: Option<&Value>, what: &str) -> Result<BTreeMap<String, String>, String> {
    let object = value
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{what} missing"))?;
    let mut parsed = BTreeMap::new();
    for (key, value) in object {
        let value = value
            .as_str()
            .ok_or_else(|| format!("{what}[{key}] is not a string"))?;
        parsed.insert(key.clone(), value.to_owned());
    }
    Ok(parsed)
}

/// `TeamMemoryDataSchema().safeParse` (`types.ts:29-38`). Zod strips unknown
/// keys, so this ignores them too.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_team_memory_data(value: &Value) -> Result<TeamMemoryData, String> {
    let object = value.as_object().ok_or("envelope is not an object")?;
    let required_str = |name: &str| -> Result<String, String> {
        object
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("{name} missing"))
    };
    let organization_id = required_str("organizationId")?;
    let repo = required_str("repo")?;
    let version = object
        .get("version")
        .and_then(Value::as_i64)
        .ok_or("version missing")?;
    let last_modified = required_str("lastModified")?;
    let checksum = required_str("checksum")?;
    let content = object
        .get("content")
        .and_then(Value::as_object)
        .ok_or("content missing")?;
    let entries = string_map(content.get("entries"), "content.entries")?;
    // Optional: absent on a pre-#283027 deploy, and legacy logs that fact and
    // lets the next push be a full snapshot rather than a delta.
    let entry_checksums = match content.get("entryChecksums") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(_) => string_map(content.get("entryChecksums"), "content.entryChecksums")?,
    };
    Ok(TeamMemoryData {
        organization_id,
        repo,
        version,
        last_modified,
        checksum,
        entries,
        entry_checksums,
    })
}

/// `TeamMemoryTooManyEntriesSchema().safeParse` (`types.ts:47-57`). All three
/// numbers are modelled as `usize`; the schema's `.positive()` is what the
/// server guarantees, and a zero/negative value simply fails the parse here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_too_many_entries(value: &Value) -> Option<(String, usize, usize)> {
    let details = value.get("error")?.get("details")?;
    let code = details.get("error_code")?.as_str()?;
    if code != "team_memory_too_many_entries" {
        return None;
    }
    let max_entries = details.get("max_entries")?.as_i64()?;
    let received_entries = details.get("received_entries")?.as_i64()?;
    if max_entries <= 0 || received_entries <= 0 {
        return None;
    }
    Some((
        code.to_owned(),
        usize::try_from(max_entries).ok()?,
        usize::try_from(received_entries).ok()?,
    ))
}

/// `JSON.stringify(error.response?.data ?? '')` (`index.ts:268-270`). An empty
/// body stands in for the `?? ''` fallback, which stringifies to `""`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn stringify_response_body(body: &str) -> String {
    if body.trim().is_empty() {
        return "\"\"".to_owned();
    }
    match serde_json::from_str::<Value>(body) {
        Ok(value) => crate::json::stringify_js(&value),
        // A non-JSON body (the gateway's HTML 413) stringifies as a JS string.
        Err(_) => crate::json::stringify_js(&Value::String(body.to_owned())),
    }
}

/// `fetchTeamMemoryOnce`'s catch arms (`index.ts:266-305`). The pre-request
/// `getAuthHeaders()` failure is constructed at its own call site, because
/// legacy gives it a different sentence.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn map_fetch_transport_error(error: &TeamMemoryTransportError) -> FetchOutcome {
    let status = error.status();
    match error {
        TeamMemoryTransportError::Auth { .. } => FetchOutcome::Failed {
            error: format!(
                "Not authorized for team memory sync: {}",
                stringify_response_body(error.body())
            ),
            skip_retry: true,
            error_type: FetchErrorType::Auth,
            http_status: status,
        },
        TeamMemoryTransportError::Timeout { .. } => FetchOutcome::Failed {
            error: "Team memory sync request timeout".to_owned(),
            skip_retry: false,
            error_type: FetchErrorType::Timeout,
            http_status: None,
        },
        TeamMemoryTransportError::Network { .. } => FetchOutcome::Failed {
            error: "Cannot connect to server".to_owned(),
            skip_retry: false,
            error_type: FetchErrorType::Network,
            http_status: None,
        },
        TeamMemoryTransportError::Http { message, .. }
        | TeamMemoryTransportError::Other { message } => FetchOutcome::Failed {
            error: message.clone(),
            skip_retry: false,
            error_type: FetchErrorType::Unknown,
            http_status: status,
        },
    }
}

/// `fetchTeamMemoryOnce` (`index.ts:188-306`).
///
/// `etag` is the *unquoted* checksum; legacy strips quotes then re-wraps:
/// `If-None-Match: "<etag>"` (`index.ts:207-209`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fetch_team_memory_once(
    state: &mut SyncState,
    request: &TeamMemorySyncRequest,
    etag: Option<&str>,
    transport: &dyn TeamMemoryTransport,
) -> FetchOutcome {
    let mut headers = match request.auth_headers() {
        Ok(headers) => headers,
        Err(_) => {
            return FetchOutcome::Failed {
                error: "No OAuth token available for team memory sync".to_owned(),
                skip_retry: true,
                error_type: FetchErrorType::Auth,
                http_status: None,
            };
        }
    };
    if let Some(etag) = etag {
        headers.push((
            "If-None-Match".to_owned(),
            format!("\"{}\"", etag.replace('"', "")),
        ));
    }
    let response = match transport.send(&TeamMemoryHttpRequest {
        method: TeamMemoryHttpMethod::Get,
        url: request.url(),
        headers,
        body: None,
    }) {
        Ok(response) => response,
        Err(error) => return map_fetch_transport_error(&error),
    };

    match response.status {
        304 => FetchOutcome::NotModified {
            checksum: etag.map(str::to_owned),
        },
        404 => {
            // The server holds nothing: drop the ETag so the next request is
            // unconditional, and (in the pull) drop stale per-key checksums so
            // the next push does not skip entries it thinks are there.
            state.last_known_checksum = None;
            FetchOutcome::Empty
        }
        200 => {
            let parsed = serde_json::from_str::<Value>(&response.body)
                .ok()
                .and_then(|value| parse_team_memory_data(&value).ok());
            let Some(data) = parsed else {
                return FetchOutcome::Failed {
                    error: "Invalid team memory response format".to_owned(),
                    skip_retry: true,
                    error_type: FetchErrorType::Parse,
                    http_status: None,
                };
            };
            // `data.checksum || etag.replace(/^"|"$/g, '') || undefined` — the
            // ETag only wins when the body's checksum is falsy (empty string).
            let response_checksum = if data.checksum.is_empty() {
                response
                    .etag
                    .as_deref()
                    .map(|etag| etag.trim_matches('"').to_owned())
                    .filter(|etag| !etag.is_empty())
            } else {
                Some(data.checksum.clone())
            };
            if let Some(checksum) = &response_checksum {
                state.last_known_checksum = Some(checksum.clone());
            }
            FetchOutcome::Data {
                data,
                checksum: response_checksum,
            }
        }
        status => map_fetch_transport_error(&classify_status(status, &response.body)),
    }
}

/// `fetchTeamMemory` (`index.ts:387-410`): `MAX_RETRIES + 1` attempts; success
/// (including 304/404) and `skip_retry` return immediately.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fetch_team_memory(
    state: &mut SyncState,
    request: &TeamMemorySyncRequest,
    etag: Option<&str>,
    transport: &dyn TeamMemoryTransport,
    max_retries: usize,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
) -> FetchOutcome {
    for attempt in 1..=max_retries + 1 {
        let result = fetch_team_memory_once(state, request, etag, transport);
        match &result {
            FetchOutcome::Failed {
                skip_retry: false, ..
            } => {
                if attempt > max_retries {
                    return result;
                }
                sleep(delay_for(attempt));
            }
            _ => return result,
        }
    }
    unreachable!("the loop returns within max_retries + 1 attempts")
}

/// `fetchTeamMemoryHashes` (`index.ts:315-385`): metadata-only probe used by
/// the 412 conflict loop, so a conflict costs one small GET instead of ~300KB
/// of entry bodies.
///
/// A 404 clears the ETag and reports success with an empty map — the server
/// legitimately has nothing yet. Missing `entryChecksums` on a 200 is a *parse*
/// failure, not success: it means the deploy is pre-#283027, and legacy fails
/// the push rather than silently uploading a full snapshot mid-conflict.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fetch_team_memory_hashes(
    state: &mut SyncState,
    request: &TeamMemorySyncRequest,
    transport: &dyn TeamMemoryTransport,
) -> Result<HashesResult, String> {
    let headers = request
        .auth_headers()
        .map_err(|_| "No OAuth token available for team memory sync".to_owned())?;
    let response = match transport.send(&TeamMemoryHttpRequest {
        method: TeamMemoryHttpMethod::Get,
        url: request.hashes_url(),
        headers,
        body: None,
    }) {
        Ok(response) => response,
        Err(error) => {
            return Err(match error {
                TeamMemoryTransportError::Auth { .. } => "Not authorized".to_owned(),
                TeamMemoryTransportError::Timeout { .. } => "Timeout".to_owned(),
                TeamMemoryTransportError::Network { .. } => "Network error".to_owned(),
                other => other.message().to_owned(),
            });
        }
    };
    if response.status == 404 {
        state.last_known_checksum = None;
        return Ok(HashesResult {
            version: None,
            checksum: None,
            entry_checksums: BTreeMap::new(),
        });
    }
    if response.status != 200 {
        return Err(classify_status(response.status, &response.body)
            .message()
            .to_owned());
    }
    let value: Value = serde_json::from_str(&response.body).map_err(|_| {
        "Server did not return entryChecksums (?view=hashes unsupported)".to_owned()
    })?;
    let checksum = value
        .get("checksum")
        .and_then(Value::as_str)
        .filter(|checksum| !checksum.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            response
                .etag
                .as_deref()
                .map(|etag| etag.trim_matches('"').to_owned())
                .filter(|etag| !etag.is_empty())
        });
    let Some(entry_checksums) = value.get("entryChecksums") else {
        return Err("Server did not return entryChecksums (?view=hashes unsupported)".to_owned());
    };
    if entry_checksums.is_null() {
        return Err("Server did not return entryChecksums (?view=hashes unsupported)".to_owned());
    }
    let entry_checksums = string_map(Some(entry_checksums), "entryChecksums")?;
    if let Some(checksum) = &checksum {
        state.last_known_checksum = Some(checksum.clone());
    }
    Ok(HashesResult {
        version: value.get("version").and_then(Value::as_i64),
        checksum,
        entry_checksums,
    })
}

// ─── Upload (`index.ts:462-553`) ────────────────────────────

/// `uploadTeamMemory` (`index.ts:462-553`) — one PUT of one batch.
///
/// `if_match_checksum` is `state.lastKnownChecksum`; the header is
/// `If-Match: "<checksum>"` with the quotes stripped and re-applied
/// (`index.ts:480-482`). A 412 comes back as `conflict: true`, which the push
/// loop treats as "refetch hashes and retry", not as a failure to report.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn upload_team_memory(
    state: &mut SyncState,
    request: &TeamMemorySyncRequest,
    entries: &BTreeMap<String, String>,
    if_match_checksum: Option<&str>,
    transport: &dyn TeamMemoryTransport,
) -> UploadResult {
    let mut headers = match request.auth_headers() {
        Ok(headers) => headers,
        Err(_) => {
            return UploadResult {
                error: Some("No OAuth token available for team memory sync".to_owned()),
                error_type: Some(PushErrorType::Auth),
                ..UploadResult::default()
            };
        }
    };
    headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    if let Some(checksum) = if_match_checksum {
        headers.push((
            "If-Match".to_owned(),
            format!("\"{}\"", checksum.replace('"', "")),
        ));
    }
    let body = crate::json::stringify_js(&serde_json::json!({ "entries": entries }));

    let response = match transport.send(&TeamMemoryHttpRequest {
        method: TeamMemoryHttpMethod::Put,
        url: request.url(),
        headers,
        body: Some(body),
    }) {
        Ok(response) => response,
        Err(error) => return upload_failure_from_transport(&error),
    };

    if response.status == 412 {
        return UploadResult {
            success: false,
            conflict: true,
            error: Some("ETag mismatch".to_owned()),
            ..UploadResult::default()
        };
    }
    if response.status != 200 {
        return upload_failure_from_transport(&classify_status(response.status, &response.body));
    }

    let parsed = serde_json::from_str::<Value>(&response.body).ok();
    let checksum = parsed
        .as_ref()
        .and_then(|value| value.get("checksum"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(checksum) = &checksum {
        state.last_known_checksum = Some(checksum.clone());
    }
    UploadResult {
        success: true,
        checksum,
        last_modified: parsed
            .as_ref()
            .and_then(|value| value.get("lastModified"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        ..UploadResult::default()
    }
}

/// The PUT catch block (`index.ts:516-552`): `errorType = kind === 'http' ||
/// kind === 'other' ? 'unknown' : kind`, plus the structured 413 parse.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn upload_failure_from_transport(error: &TeamMemoryTransportError) -> UploadResult {
    let error_type = match error {
        TeamMemoryTransportError::Auth { .. } => PushErrorType::Auth,
        TeamMemoryTransportError::Timeout { .. } => PushErrorType::Timeout,
        TeamMemoryTransportError::Network { .. } => PushErrorType::Network,
        TeamMemoryTransportError::Http { .. } | TeamMemoryTransportError::Other { .. } => {
            PushErrorType::Unknown
        }
    };
    let http_status = error.status();
    let mut result = UploadResult {
        success: false,
        error: Some(error.message().to_owned()),
        error_type: Some(error_type),
        http_status,
        ..UploadResult::default()
    };
    // Parse the structured 413 (`anthropic/anthropic#293258`). Only a body that
    // matches the schema contributes; the gateway's unstructured HTML 413
    // leaves all three fields empty, which is the distinction legacy's comment
    // at `index.ts:80-88` measures by latency.
    if http_status == Some(413) && error.has_response() {
        if let Some((code, max_entries, received_entries)) =
            serde_json::from_str::<Value>(error.body())
                .ok()
                .as_ref()
                .and_then(parse_too_many_entries)
        {
            result.server_error_code = Some(code);
            result.server_max_entries = Some(max_entries);
            result.server_received_entries = Some(received_entries);
        }
    }
    result
}

// ─── Local reads: the walk, the size cap, the secret refusal ─

/// One walk's product: the uploadable entries and the files the secret scan
/// refused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LocalTeamMemory {
    pub entries: BTreeMap<String, String>,
    pub skipped_secrets: Vec<SkippedSecretFile>,
}

/// `readLocalTeamMemory` (`index.ts:557-673`).
///
/// The walk is depth-first and **sorted**, which legacy's comment calls out as
/// load-bearing for a different reason: its `Promise.all` resolved in completion
/// order, so the N-of-M truncation picked a different subset each push and the
/// "delta" ballooned to a full snapshot. A deterministic order fixes the same
/// class of bug here without the parallel walk.
///
/// Per-file precedence is legacy's: the size cap is checked before the secret
/// scan (an oversized file is skipped without a credential report), and only the
/// first match of a secret-bearing file is reported — one secret is enough to
/// skip a file, and logging more would spread credential locations around.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_local_team_memory(
    team_dir: &Path,
    max_entries: Option<usize>,
    max_file_size_bytes: u64,
) -> LocalTeamMemory {
    let mut result = LocalTeamMemory::default();
    let real_root = std::fs::canonicalize(team_dir).unwrap_or_else(|_| team_dir.to_path_buf());
    walk_team_dir(
        team_dir,
        &real_root,
        team_dir,
        max_file_size_bytes,
        &mut result,
    );

    // Truncate only after a cap was LEARNED from a structured 413 — the server's
    // per-org cap is GrowthBook-tunable, so any compile-time default would
    // drift. Before the first 413 everything is sent and the server is
    // authoritative (it validates the merged count and rejects atomically).
    if let Some(max_entries) = max_entries
        && result.entries.len() > max_entries
    {
        let kept: BTreeMap<String, String> = result
            .entries
            .iter()
            .take(max_entries)
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        result.entries = kept;
    }
    result
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_link_like(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return true;
    };
    if metadata.file_type().is_symlink() {
        return true;
    }
    false
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn walk_team_dir(
    root: &Path,
    real_root: &Path,
    dir: &Path,
    max_file_size_bytes: u64,
    result: &mut LocalTeamMemory,
) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        // `ENOENT`/`EACCES`/`EPERM` were swallowed by legacy's walkDir
        // (`index.ts:624-632`); every other errno propagated. A walk that cannot
        // read one directory should not abort the whole upload, so the port
        // records nothing and continues — the same outcome for the three
        // swallowed codes, and strictly less destructive for the rest.
        return;
    };
    let mut children: Vec<PathBuf> = read_dir
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    children.sort();
    for path in children {
        // `read_dir` returns entries, not containment proofs. A symlink inside
        // team memory can point at any file the user can read; following it
        // would upload that file under an innocent-looking key. Refuse links
        // outright, then require the resolved target (which also resolves a
        // Windows junction) to stay beneath the canonical team root.
        if is_link_like(&path) {
            continue;
        }
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            let Ok(real) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !is_within(&real, real_root, false) {
                continue;
            }
            walk_team_dir(root, real_root, &path, max_file_size_bytes, result);
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let Ok(real) = std::fs::canonicalize(&path) else {
            continue;
        };
        if !is_within(&real, real_root, false) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            // Legacy skips unreadable files (`index.ts:618-620`).
            continue;
        };
        // `readFile(path, 'utf8')` replaces invalid bytes rather than throwing.
        let content = String::from_utf8_lossy(&bytes).into_owned();
        let rel_path = relative_forward_slashed(root, &path);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        match crate::team_secret_scanner::team_mem_upload_choice(
            &name,
            &rel_path,
            metadata.len(),
            max_file_size_bytes,
            &content,
        ) {
            crate::team_secret_scanner::UploadChoice::Include => {
                result.entries.insert(rel_path, content);
            }
            crate::team_secret_scanner::UploadChoice::Oversized { .. } => {}
            crate::team_secret_scanner::UploadChoice::Secret(skipped) => {
                result.skipped_secrets.push(skipped);
            }
        }
    }
}

/// `relative(teamDir, fullPath).replaceAll('\\', '/')` (`index.ts:594`): the
/// wire key is always forward-slashed, on every platform.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn relative_forward_slashed(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative
        .components()
        .filter(|component| !matches!(*component, Component::CurDir))
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

// ─── Local writes: key validation, then the write ───────────

/// Why a server-supplied key was refused. Every variant is a
/// `PathTraversalError` in legacy (`teamMemPaths.ts:22-64,265-284`) — the
/// message text is what `logForDebugging` printed, so it is kept verbatim.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PathTraversalError {
    pub message: String,
}

impl std::fmt::Display for PathTraversalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PathTraversalError {}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn traversal(message: String) -> PathTraversalError {
    PathTraversalError { message }
}

/// `decodeURIComponent` (`teamMemPaths.ts:28-35`). A malformed escape makes
/// legacy's `try` fail and fall back to the raw key, which is what `None` means
/// here — no URL-encoded traversal is then possible.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn decode_uri_component(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3)?;
            let digits = std::str::from_utf8(hex).ok()?;
            let value = u8::from_str_radix(digits, 16).ok()?;
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `sanitizePathKey` (`teamMemPaths.ts:22-64`), rule for rule.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn sanitize_path_key(key: &str) -> Result<(), PathTraversalError> {
    if key.contains('\0') {
        return Err(traversal(format!("Null byte in path key: \"{key}\"")));
    }
    if let Some(decoded) = decode_uri_component(key)
        && decoded != key
        && (decoded.contains("..") || decoded.contains('/'))
    {
        return Err(traversal(format!(
            "URL-encoded traversal in path key: \"{key}\""
        )));
    }
    // Unicode normalization attack: fullwidth ．．／ fold to ASCII separators
    // under NFKC. `fs.writeFile` treats them as literal bytes, but a downstream
    // layer or filesystem may normalize, so they are refused for
    // defense-in-depth (PSR M22187 vector 4).
    let normalized = icu_normalizer::ComposingNormalizerBorrowed::new_nfkc()
        .normalize(key)
        .into_owned();
    if normalized != key
        && (normalized.contains("..")
            || normalized.contains('/')
            || normalized.contains('\\')
            || normalized.contains('\0'))
    {
        return Err(traversal(format!(
            "Unicode-normalized traversal in path key: \"{key}\""
        )));
    }
    if key.contains('\\') {
        return Err(traversal(format!("Backslash in path key: \"{key}\"")));
    }
    if key.starts_with('/') {
        return Err(traversal(format!("Absolute path key: \"{key}\"")));
    }
    Ok(())
}

/// `path.resolve`-style lexical normalization: absolute against `base`, `.` and
/// `..` folded without touching the filesystem.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn lexical_resolve(base: &Path, path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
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

/// Whether `candidate` is `root` or beneath it when equality is acceptable
/// (`isRealPathWithinTeamDir`'s explicit `realCandidate === realTeamDir` arm).
/// Windows comparisons fold case, the way `rust/tools/team.rs`'s `component_eq`
/// documents for the same containment question: a case mismatch must never
/// *widen* a guard.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_within(candidate: &Path, root: &Path, allow_equal: bool) -> bool {
    let fold = |path: &Path| -> Vec<String> {
        path.components()
            .filter(|component| !matches!(component, Component::CurDir))
            .map(|component| {
                let text = component.as_os_str().to_string_lossy().into_owned();
                if cfg!(windows) {
                    text.to_lowercase()
                } else {
                    text
                }
            })
            .collect()
    };
    let candidate = fold(candidate);
    let root = fold(root);
    let length_ok = if allow_equal {
        candidate.len() >= root.len()
    } else {
        candidate.len() > root.len()
    };
    length_ok && root.iter().zip(candidate.iter()).all(|(a, b)| a == b)
}

/// `realpathDeepestExisting` (`teamMemPaths.ts:109-171`): resolve symlinks on
/// the deepest ancestor that exists, then rejoin the non-existent tail.
///
/// A dangling symlink is a real attack — `writeFile` would follow it and
/// truncate a file outside the team directory — so it is refused rather than
/// walked past. `lstat` is what distinguishes it from a truly absent path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn realpath_deepest_existing(path: &Path) -> Result<PathBuf, PathTraversalError> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        let Some(parent) = current.parent().map(Path::to_path_buf) else {
            break;
        };
        if parent == current {
            break;
        }
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut joined = real;
                for component in tail.iter().rev() {
                    joined.push(component);
                }
                return Ok(joined);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Distinguish "does not exist" from "dangling symlink".
                match std::fs::symlink_metadata(&current) {
                    Ok(metadata) if metadata.is_symlink() => {
                        return Err(traversal(format!(
                            "Dangling symlink detected (target does not exist): \"{}\"",
                            current.display()
                        )));
                    }
                    _ => {}
                }
            }
            Err(error) => {
                // ELOOP and anything unclassifiable fail closed: containment
                // cannot be verified, so the entry is skipped rather than
                // written.
                //
                // `ErrorKind::FilesystemLoop` would say this directly, but it is
                // still unstable (`io_error_more`, rust-lang#86442), so the two
                // raw codes are checked instead: `ELOOP` (40 on Linux/macOS) and
                // `ERROR_TOO_MANY_LINKS` (114 on Windows).
                if matches!(error.raw_os_error(), Some(40 | 114)) {
                    return Err(traversal(format!(
                        "Symlink loop detected in path: \"{}\"",
                        current.display()
                    )));
                }
                if error.kind() != std::io::ErrorKind::NotADirectory
                    && error.kind() != std::io::ErrorKind::InvalidFilename
                {
                    return Err(traversal(format!(
                        "Cannot verify path containment ({:?}): \"{}\"",
                        error.kind(),
                        current.display()
                    )));
                }
            }
        }
        if let Some(name) = current.file_name() {
            tail.push(name.to_owned());
        }
        current = parent;
    }
    Ok(path.to_path_buf())
}

/// `isRealPathWithinTeamDir` (`teamMemPaths.ts:183-206`): a missing team
/// directory cannot contain a symlink, so containment is vacuously true; any
/// other `realpath` failure fails closed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_real_path_within_team_dir(real_candidate: &Path, team_dir: &Path) -> bool {
    match std::fs::canonicalize(team_dir) {
        Ok(real_team_dir) => is_within(real_candidate, &real_team_dir, true),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.kind() == std::io::ErrorKind::NotADirectory =>
        {
            true
        }
        Err(_) => false,
    }
}

/// `validateTeamMemKey` (`teamMemPaths.ts:265-284`): the two-pass containment
/// check legacy runs on every server-supplied key before it touches disk.
///
/// The lexical pass rejects `..` and prefix attacks (a sibling named
/// `team-evil` does not start with `team/`); the realpath pass then rejects a
/// pre-existing symlink inside the team directory pointing outward.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn validate_team_mem_key(
    team_dir: &Path,
    relative_key: &str,
) -> Result<PathBuf, PathTraversalError> {
    sanitize_path_key(relative_key)?;
    let root = lexical_resolve(
        &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        team_dir,
    );
    let full_path = root.join(relative_key);
    let resolved = lexical_resolve(&root, &full_path);
    if !is_within(&resolved, &root, false) {
        return Err(traversal(format!(
            "Key escapes team memory directory: \"{relative_key}\""
        )));
    }
    let real_path = realpath_deepest_existing(&resolved)?;
    if !is_real_path_within_team_dir(&real_path, &root) {
        return Err(traversal(format!(
            "Key escapes team memory directory via symlink: \"{relative_key}\""
        )));
    }
    Ok(resolved)
}

/// `writeRemoteEntriesToLocal` (`index.ts:689-755`): the count of files whose
/// bytes actually changed.
///
/// Unchanged files are left alone on purpose — the memory-file caches key off
/// mtime, so rewriting identical content would show up as an edit. Legacy
/// parallelizes this (`Promise.all`); the port walks in sorted order, which
/// produces the same set of writes with a deterministic report.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_remote_entries_to_local(
    team_dir: &Path,
    entries: &BTreeMap<String, String>,
    max_file_size_bytes: u64,
) -> usize {
    let mut written = 0;
    for (relative_key, content) in entries {
        let Ok(target) = validate_team_mem_key(team_dir, relative_key) else {
            continue;
        };
        if content.len() as u64 > max_file_size_bytes {
            continue;
        }
        // Skip if on-disk content already matches (`index.ts:714-734`).
        if let Ok(existing) = std::fs::read(&target)
            && existing == content.as_bytes()
        {
            continue;
        }
        if let Some(parent) = target.parent()
            && !parent.as_os_str().is_empty()
            && std::fs::create_dir_all(parent).is_err()
        {
            continue;
        }
        if std::fs::write(&target, content.as_bytes()).is_ok() {
            written += 1;
        }
    }
    written
}
// ─── Public API: pull, push, sync (`index.ts:757-1191`) ─────

/// `pullTeamMemory` (`index.ts:770-867`): server wins per key, then the count of
/// files whose bytes changed.
///
/// `skip_etag_cache` is the full-sync flag `syncTeamMemory` passes — with it, the
/// GET is unconditional regardless of `state.last_known_checksum`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn pull_team_memory(
    state: &mut SyncState,
    eligibility: &TeamMemoryEligibility,
    repo_slug: Option<&str>,
    request: &TeamMemorySyncRequest,
    team_dir: &Path,
    skip_etag_cache: bool,
    transport: &dyn TeamMemoryTransport,
    max_retries: usize,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
) -> PullOutcome {
    if !is_using_oauth(eligibility) {
        return PullOutcome {
            error: Some("OAuth not available".to_owned()),
            ..PullOutcome::default()
        };
    }
    if repo_slug.is_none() {
        return PullOutcome {
            error: Some("No git remote found".to_owned()),
            ..PullOutcome::default()
        };
    }

    let etag = if skip_etag_cache {
        None
    } else {
        state.last_known_checksum.clone()
    };
    let result = fetch_team_memory(
        state,
        request,
        etag.as_deref(),
        transport,
        max_retries,
        delay_for,
        sleep,
    );
    match result {
        FetchOutcome::Failed { error, .. } => PullOutcome {
            success: false,
            files_written: 0,
            entry_count: 0,
            not_modified: false,
            error: Some(error),
        },
        FetchOutcome::NotModified { .. } => PullOutcome {
            success: true,
            files_written: 0,
            entry_count: 0,
            not_modified: true,
            error: None,
        },
        FetchOutcome::Empty => {
            // The server holds nothing: clear stale per-key checksums so the
            // next push does not skip entries it believes are already there
            // (`index.ts:824-830`).
            state.server_checksums.clear();
            PullOutcome {
                success: true,
                ..PullOutcome::default()
            }
        }
        FetchOutcome::Data { data, .. } => {
            // A response without `entryChecksums` (a pre-#283027 deploy) leaves
            // the map empty, so the next push is a full snapshot rather than a
            // delta. It self-corrects on the first successful push.
            state.server_checksums = data.entry_checksums.clone();
            let files_written =
                write_remote_entries_to_local(team_dir, &data.entries, MAX_FILE_SIZE_BYTES);
            PullOutcome {
                success: true,
                files_written,
                entry_count: data.entries.len(),
                not_modified: false,
                error: None,
            }
        }
    }
}

/// `pushTeamMemory`'s inputs. Bundled so the signature stays readable — legacy
/// reads these from module scope.
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PushContext<'a> {
    pub eligibility: &'a TeamMemoryEligibility,
    pub repo_slug: Option<&'a str>,
    pub request: &'a TeamMemorySyncRequest,
    pub team_dir: &'a Path,
    /// `MAX_FILE_SIZE_BYTES` in production; a test can tighten it.
    pub max_file_size_bytes: u64,
}

/// `pushTeamMemory` (`index.ts:889-1146`) — delta upload with optimistic
/// locking.
///
/// Local-wins-on-conflict is the deliberate opposite of [`sync_team_memory`]'s
/// pull-first order: this runs because the user just edited a file, and that
/// edit must not be silently discarded because a teammate pushed meanwhile.
/// Content-level merge is not attempted — see `index.ts:879-887` for the
/// reasoning the port inherits.
///
/// The three things that make the retry converge:
/// 1. Local hashes are computed **once**; only `server_checksums` changes.
/// 2. Each successful batch updates `server_checksums`, so a later failure
///    resumes from the uncommitted tail instead of re-uploading.
/// 3. A 412 refetches hashes only (`?view=hashes`), so keys the teammate's push
///    made identical drop out of the next delta naturally.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn push_team_memory(
    state: &mut SyncState,
    context: &PushContext<'_>,
    transport: &dyn TeamMemoryTransport,
) -> PushOutcome {
    if !is_using_oauth(context.eligibility) {
        return PushOutcome {
            error: Some("OAuth not available".to_owned()),
            error_type: Some(PushErrorType::NoOauth),
            ..PushOutcome::default()
        };
    }
    if context.repo_slug.is_none() {
        return PushOutcome {
            error: Some("No git remote found".to_owned()),
            error_type: Some(PushErrorType::NoRepo),
            ..PushOutcome::default()
        };
    }

    // Read (and secret-scan) the local tree exactly once. Conflict resolution
    // never re-reads from disk: the delta against a refreshed serverChecksums
    // already excludes server-origin content, so the user's edit survives.
    let local = read_local_team_memory(
        context.team_dir,
        state.server_max_entries,
        context.max_file_size_bytes,
    );
    let entries = local.entries;
    let skipped_secrets = local.skipped_secrets;

    let local_hashes: BTreeMap<String, String> = entries
        .iter()
        .map(|(key, content)| (key.clone(), hash_content(content)))
        .collect();

    let mut saw_conflict = false;
    let mut conflict_retries = 0usize;

    for conflict_attempt in 0..=MAX_CONFLICT_RETRIES {
        let delta: BTreeMap<String, String> = local_hashes
            .iter()
            .filter(|(key, local_hash)| state.server_checksums.get(*key) != Some(*local_hash))
            .map(|(key, _)| (key.clone(), entries[key].clone()))
            .collect();

        if delta.is_empty() {
            // Nothing to upload: the fast path after a fresh pull with no local
            // edits, and the convergence point after a 412 where the teammate's
            // push was a superset of ours.
            return PushOutcome {
                success: true,
                files_uploaded: 0,
                conflict: saw_conflict,
                conflict_retries,
                skipped_secrets,
                ..PushOutcome::default()
            };
        }

        let batches = batch_delta_by_bytes(&delta);
        let mut files_uploaded = 0usize;
        let mut last: Option<UploadResult> = None;

        for batch in &batches {
            // Cloned out because `state` is borrowed mutably by the call itself;
            // legacy reads `state.lastKnownChecksum` at the same point.
            let if_match = state.last_known_checksum.clone();
            let result = upload_team_memory(
                state,
                context.request,
                batch,
                if_match.as_deref(),
                transport,
            );
            let succeeded = result.success;
            last = Some(result);
            if !succeeded {
                break;
            }
            // The keys are on the server now; record the hashes we computed so
            // the next batch (or the conflict-loop retry) does not resend them.
            for key in batch.keys() {
                if let Some(hash) = local_hashes.get(key) {
                    state.server_checksums.insert(key.clone(), hash.clone());
                }
            }
            files_uploaded += batch.len();
        }

        // `batches` is non-empty (the delta was), so at least one PUT ran.
        let result = last.expect("a non-empty delta produces at least one batch");
        let put_batches = (batches.len() > 1).then_some(batches.len());

        if result.success {
            return PushOutcome {
                success: true,
                files_uploaded,
                checksum: result.checksum,
                conflict: saw_conflict,
                conflict_retries,
                put_batches,
                skipped_secrets,
                ..PushOutcome::default()
            };
        }

        if !result.conflict {
            // A structured 413 carries the effective per-org cap. Cache it so the
            // next push trims correctly; this push still fails, because
            // re-trimming mid-push would need a re-read and the delta
            // recomputed — and shrinking below the server's current count needs
            // `soft_delete_keys` anyway (`index.ts:1046-1059`).
            if let Some(max_entries) = result.server_max_entries {
                state.server_max_entries = Some(max_entries);
            }
            return PushOutcome {
                success: false,
                // Non-zero when earlier batches committed before this one
                // failed: those keys are on the server, and they will not be
                // re-uploaded because server_checksums was updated.
                files_uploaded,
                checksum: result.checksum,
                conflict: false,
                conflict_retries,
                put_batches,
                error: result.error,
                skipped_secrets,
                error_type: result.error_type,
                http_status: result.http_status,
                server_error_code: result.server_error_code,
                server_max_entries: result.server_max_entries,
                server_received_entries: result.server_received_entries,
            };
        }

        // 412: refresh the per-key hashes and retry with a tighter delta.
        saw_conflict = true;
        if conflict_attempt >= MAX_CONFLICT_RETRIES {
            return PushOutcome {
                success: false,
                conflict: true,
                conflict_retries,
                error: Some("Conflict resolution failed after retries".to_owned()),
                skipped_secrets,
                ..PushOutcome::default()
            };
        }
        conflict_retries += 1;

        match fetch_team_memory_hashes(state, context.request, transport) {
            Ok(probe) => {
                state.server_checksums = probe.entry_checksums;
            }
            Err(error) => {
                // A transient probe failure is fine: the push is failed and the
                // watcher retries on the next edit.
                return PushOutcome {
                    success: false,
                    conflict: true,
                    conflict_retries,
                    error: Some(format!("Conflict resolution hashes probe failed: {error}")),
                    skipped_secrets,
                    ..PushOutcome::default()
                };
            }
        }
    }

    PushOutcome {
        success: false,
        error: Some("Unexpected end of conflict resolution loop".to_owned()),
        conflict_retries,
        skipped_secrets,
        ..PushOutcome::default()
    }
}

/// `syncTeamMemory` (`index.ts:1153-1191`): pull first (server wins), then push
/// the delta. The full-sync order is what makes "deletions do not propagate"
/// visible — a pull restores the deleted file before the push can miss it.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sync_team_memory(
    state: &mut SyncState,
    eligibility: &TeamMemoryEligibility,
    context: &PushContext<'_>,
    transport: &dyn TeamMemoryTransport,
    max_retries: usize,
    delay_for: &dyn Fn(usize) -> Duration,
    sleep: &dyn Fn(Duration),
) -> SyncOutcome {
    let pull = pull_team_memory(
        state,
        eligibility,
        context.repo_slug,
        context.request,
        context.team_dir,
        true,
        transport,
        max_retries,
        delay_for,
        sleep,
    );
    if !pull.success {
        return SyncOutcome {
            success: false,
            files_pulled: 0,
            files_pushed: 0,
            error: pull.error,
        };
    }
    let push = push_team_memory(state, context, transport);
    if !push.success {
        return SyncOutcome {
            success: false,
            files_pulled: pull.files_written,
            files_pushed: 0,
            error: push.error,
        };
    }
    SyncOutcome {
        success: true,
        files_pulled: pull.files_written,
        files_pushed: push.files_uploaded,
        error: None,
    }
}

// ─── Watcher (`watcher.ts`) ─────────────────────────────────

/// `isPermanentFailure` (`watcher.ts:53-73`): permanent means "retrying without
/// user action fails the same way".
///
/// * `no_oauth` / `no_repo` are pre-request client checks with no status.
/// * 4xx except 409/429 is a client error. 409 is a transient conflict — the
///   server state changed under us and a fresh push can succeed. 429 is a rate
///   limit, which the watcher's own backoff handles.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_permanent_failure(result: &PushOutcome) -> bool {
    if matches!(
        result.error_type,
        Some(PushErrorType::NoOauth) | Some(PushErrorType::NoRepo)
    ) {
        return true;
    }
    matches!(result.http_status, Some(status) if (400..500).contains(&status) && status != 409 && status != 429)
}

/// One watcher event. Legacy's `fs.watch` callback takes
/// `(eventType, filename)` and stats the path to tell an unlink from a write,
/// because `fs.watch` reports all three mutations as `rename`
/// (`watcher.ts:160-166`). A real Rust watcher would feed this; the state
/// machine below is what this port owns.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum WatcherEvent {
    /// A create or modify anywhere under the team directory.
    Changed { path: String },
    /// The path no longer exists — legacy's `ENOENT` from the disambiguating
    /// `stat`. This is the only event that clears suppression.
    Unlinked { path: String },
    /// `filename === null`: watch fired without naming a path.
    Unnamed,
}

/// What the watcher decided to do with an event. Returned rather than performed
/// so the debounce timer stays the caller's (this crate has no task scheduler in
/// the sync path) and tests can assert the decision.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum WatcherDecision {
    /// Nothing to do.
    Idle,
    /// Start (or restart) the debounce timer for [`DEBOUNCE_MS`]; on expiry call
    /// [`TeamMemoryWatcher::ready_to_push`].
    SchedulePush,
    /// Suppression was cleared by an unlink; the caller should schedule a push
    /// (legacy's `pushSuppressedReason = null` then `schedulePush()`).
    ClearedSuppression { reason: String },
}

/// `watcher.ts`'s module state as a struct: the debounce flag, the in-flight
/// flag, the pending-changes flag and the suppression reason.
///
/// The suppression exists because of a measured incident (`watcher.ts:45-51`:
/// one no-oauth device emitted 167K push events over 2.5 days, driven by other
/// sessions' writes into the shared team directory). It persists until an
/// unlink — a file deletion is the user's recovery action for the
/// too-many-entries case — or until the session restarts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamMemoryWatcher {
    /// The reason a permanent failure suppressed pushes, if any.
    pub suppressed_reason: Option<String>,
    pub has_pending_changes: bool,
    pub push_in_progress: bool,
    /// Set when a push finished while changes were pending, so the caller
    /// re-arms instead of dropping the edit.
    pub push_requested_during_push: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TeamMemoryWatcher {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    /// `isPermanentFailure` result for a failed push, recorded once: the first
    /// suppression wins, and a later failure does not overwrite its reason
    /// (`watcher.ts:103-111`).
    ///
    /// The reason spelling is legacy's: `http_<status>` when a status exists,
    /// otherwise the `errorType` (or `"unknown"`).
    pub fn record_push_result(&mut self, result: &PushOutcome) {
        if result.success {
            self.has_pending_changes = false;
            return;
        }
        if is_permanent_failure(result) && self.suppressed_reason.is_none() {
            self.suppressed_reason = Some(match result.http_status {
                Some(status) => format!("http_{status}"),
                None => result
                    .error_type
                    .map(|error_type| error_type.as_str().to_owned())
                    .unwrap_or_else(|| "unknown".to_owned()),
            });
        }
    }

    /// `schedulePush`'s guard (`watcher.ts:132-134`): a suppressed watcher drops
    /// the event silently.
    pub fn on_watch_event(&mut self, event: &WatcherEvent) -> WatcherDecision {
        match event {
            WatcherEvent::Unnamed => {
                if self.suppressed_reason.is_some() {
                    // Legacy returns before scheduling in this arm
                    // (`watcher.ts:183-186`): `filename === null` cannot be
                    // stat'd, so it cannot clear suppression.
                    return WatcherDecision::Idle;
                }
                self.has_pending_changes = true;
                WatcherDecision::SchedulePush
            }
            WatcherEvent::Changed { .. } => {
                if self.suppressed_reason.is_some() {
                    return WatcherDecision::Idle;
                }
                self.has_pending_changes = true;
                WatcherDecision::SchedulePush
            }
            WatcherEvent::Unlinked { .. } => {
                let Some(reason) = self.suppressed_reason.take() else {
                    self.has_pending_changes = true;
                    return WatcherDecision::SchedulePush;
                };
                self.has_pending_changes = true;
                WatcherDecision::ClearedSuppression { reason }
            }
        }
    }

    /// The debounce timer fired. Legacy re-arms when a push is already running
    /// (`watcher.ts:138-145`); the caller owns the clock, so this reports which
    /// branch it is on.
    pub fn ready_to_push(&mut self) -> WatcherDecision {
        if self.push_in_progress {
            return WatcherDecision::SchedulePush;
        }
        if self.suppressed_reason.is_some() {
            return WatcherDecision::Idle;
        }
        self.push_in_progress = true;
        WatcherDecision::SchedulePush
    }

    /// `executePush`'s `finally` (`watcher.ts:123-126`).
    pub fn finish_push(&mut self) {
        self.push_in_progress = false;
    }

    /// `stopTeamMemoryWatcher`'s flush condition (`watcher.ts:345-351`): pending
    /// changes, no suppression, and not already pushing.
    pub fn should_flush_on_stop(&self) -> bool {
        self.has_pending_changes && self.suppressed_reason.is_none() && !self.push_in_progress
    }
}

// ─── Repo slug (`utils/git.ts:getGithubRepo`, `detectRepository.ts`) ──

/// `looksLikeRealHostname` (`detectRepository.ts`): a dot and an all-alphabetic
/// last segment. That rejects SSH config aliases like `github.com-work`, whose
/// last segment is `com-work`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn looks_like_real_hostname(host: &str) -> bool {
    if !host.contains('.') {
        return false;
    }
    let Some(last) = host.rsplit('.').next() else {
        return false;
    };
    !last.is_empty() && last.chars().all(|c| c.is_ascii_alphabetic())
}

/// `parseGitRemote` (`detectRepository.ts`), restricted to the two shapes that
/// carry `owner/name`: `git@host:owner/repo(.git)` and
/// `(https|http|ssh|git)://[user@]host[:port]/owner/repo(.git)`.
///
/// The port returns `(host, owner, name)` so a caller can decide about
/// `github.com`; [`github_repo`] is the shipped predicate.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_git_remote(input: &str) -> Option<(String, String, String)> {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        let (owner, name) = path.split_once('/')?;
        if !name.contains('/') {
            let name = name.strip_suffix(".git").unwrap_or(name);
            if looks_like_real_hostname(host) && !owner.is_empty() && !name.is_empty() {
                return Some((host.to_owned(), owner.to_owned(), name.to_owned()));
            }
        }
        return None;
    }
    for scheme in ["https://", "http://", "ssh://", "git://"] {
        let Some(rest) = trimmed.strip_prefix(scheme) else {
            continue;
        };
        let (authority, path) = rest.split_once('/')?;
        let host_with_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = host_with_port.split(':').next().unwrap_or(host_with_port);
        let (owner, name) = path.split_once('/')?;
        if name.contains('/') {
            return None;
        }
        let name = name.strip_suffix(".git").unwrap_or(name);
        if !looks_like_real_hostname(host) || owner.is_empty() || name.is_empty() {
            return None;
        }
        // Only HTTPS keeps the port: an SSH/git port is not usable for a web
        // URL, so legacy drops it (`detectRepository.ts`).
        let host = match scheme {
            "https://" | "http://" => host_with_port.to_owned(),
            _ => host.to_owned(),
        };
        return Some((host, owner.to_owned(), name.to_owned()));
    }
    None
}

/// `getGithubRepo()` (`src/utils/git.ts`): `owner/name` **only** for
/// `github.com`, because every caller assumes a GitHub repo. A GHE remote
/// returns `None`, which is what makes the watcher skip sync rather than fail
/// noisily with `no_repo` forever (`watcher.ts:240-243`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn github_repo(remote_url: &str) -> Option<String> {
    let (host, owner, name) = parse_git_remote(remote_url)?;
    if host != "github.com" {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

/// The process-level production entry points. Kept in one place so the wiring
/// lane has a single call site to reach.

/// Resolve the live sync request, or `None` when the caller should not sync:
/// no OAuth token, no first-party base, or no github.com remote.
///
/// Every leg fails open (`None`), matching the service's catch-all arms — a
/// session without team memory must never be blocked by its absence.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn process_team_memory_request()
-> Option<(TeamMemorySyncRequest, TeamMemoryEligibility, String)> {
    let config_dir = crate::auth::config_dir().ok()?;
    let (access_token, scopes) = crate::auth::settings_sync_oauth_tokens(&config_dir)?;
    let base_api_url = configured_sync_base_url(|name| std::env::var(name).ok())
        .or_else(|| crate::auth::configured_api_base_url().ok())?;
    let repo_slug = github_repo(&git_remote_url()?)?;
    let eligibility = TeamMemoryEligibility {
        api_provider_first_party: provider_is_first_party(),
        base_url_first_party: reqwest::Url::parse(&base_api_url)
            .map(|url| crate::api::is_first_party_base_url(&url))
            .unwrap_or(false),
        oauth_access_token: Some(access_token.clone()),
        oauth_scopes: scopes,
    };
    let request = TeamMemorySyncRequest {
        base_api_url,
        repo_slug: repo_slug.clone(),
        access_token,
        user_agent: crate::policy_limits::claude_code_user_agent(),
    };
    Some((request, eligibility, repo_slug))
}

/// `getAPIProvider() === 'firstParty'`: none of the three third-party provider
/// flags is on. The same test `rust/settings_sync.rs`'s `process_context` uses —
/// this crate has no single exported predicate for it, and a fourth copy of the
/// flag list would be worse than the duplication.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn provider_is_first_party() -> bool {
    ![
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .iter()
    .any(|name| std::env::var(name).is_ok_and(|value| crate::config::is_env_truthy(&value)))
}

/// `git config --get remote.origin.url` in the current directory. Legacy's
/// `getRemoteUrl()` reads the same config key through its git wrapper.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn git_remote_url() -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["config", "--get", "remote.origin.url"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!url.is_empty()).then_some(url)
}





















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
