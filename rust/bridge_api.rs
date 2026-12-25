//! Remote-control bridge HTTP/API surface.
//!
//! Port of the two legacy wire layers:
//!
//! - `src/bridge/bridgeApi.ts` — `createBridgeApiClient` plus
//!   `validateBridgeId`, `BridgeFatalError`, `isExpiredErrorType`,
//!   `isSuppressible403` and the shared `handleErrorStatus` mapping.
//! - `src/bridge/codeSessionApi.ts` — `createCodeSession` and
//!   `fetchRemoteCredentials`.
//!
//! Both files talk to the same Anthropic-owned HTTP API. The port keeps the
//! exact request URLs, methods, bodies, headers, per-request timeouts and the
//! legacy error texts so callers (the bridge transport, still ported by other
//! lanes) observe the same wire shapes and the same failures.
//!
//! Deliberate implementation notes, all recorded in the lane report:
//!
//! - Legacy uses `axios` with `validateStatus: status => status < 500`. A 4xx
//!   is therefore a *response* handed to `handleErrorStatus`, while a 5xx is a
//!   transport rejection (`code: 'ERR_BAD_RESPONSE'`, message
//!   `Request failed with status code <n>`). [`BridgeApiError`] carries those
//!   axios codes so the poll loop can keep classifying errors exactly as
//!   `bridgeMain.ts` does (`isConnectionError` / `isServerError`).
//! - Legacy `pollForWork` takes an `AbortSignal`. Rust has no `AbortSignal`;
//!   [`CancelHandle`] is the equivalent. A cancelled poll returns the axios
//!   cancellation shape (`message: "canceled"`, `code: "ERR_CANCELED"`).
//! - `codeSessionApi.ts` logs through the CLI-wide `logForDebugging`. The SDK
//!   subpath deliberately does not bundle that tree, so the Rust port exposes
//!   [`with_code_session_debug_sink`] — a thread-local sink that tests and a
//!   future CLI wiring point can install; with no sink the messages print to
//!   stderr only when `CLAUDE_DEBUG` is truthy (the same gate
//!   `lifecycle.rs` uses for its bridge diagnostics).
//! - `debugBody` redaction, truncation and the `[bridge:api] …` message texts
//!   are reproduced verbatim. JSON object key order inside those *diagnostic*
//!   strings differs (Rust's `serde_json` sorts `Value` maps); no wire request
//!   body relies on that order — request bodies are serialized from structs in
//!   legacy field order.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Constants (`src/bridge/bridgeApi.ts`, `src/bridge/codeSessionApi.ts`,
// `src/bridge/types.ts`)
// ---------------------------------------------------------------------------

/// `BETA_HEADER` (`bridgeApi.ts:38`): the `anthropic-beta` value every bridge
/// API request carries.
pub const BETA_HEADER: &str = "environments-2025-11-01";

/// `ANTHROPIC_VERSION` (`codeSessionApi.ts:16`) and the literal used by
/// `getHeaders` (`bridgeApi.ts:80`).
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// `BRIDGE_LOGIN_INSTRUCTION` (`types.ts:5-6`): login guidance appended to
/// bridge auth errors and thrown alone when no token is available.
pub const BRIDGE_LOGIN_INSTRUCTION: &str = "Remote Control is only available with claude.ai subscriptions. Please use `/login` to sign in with your claude.ai account.";

/// `DEFAULT_SESSION_TIMEOUT_MS` (`types.ts:2`) — 24 hours.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_SESSION_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

/// `timeout: 15_000` on registration (`bridgeApi.ts:181`).
pub const REGISTER_TIMEOUT: Duration = Duration::from_secs(15);

/// `timeout: 10_000` on every other bridge request (`bridgeApi.ts:220`,
/// `:264`, `:290`, `:312`, `:336`, `:376`, `:407`, `:435`).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// `timeout: 10_000` on the work poll (`bridgeApi.ts:220`).
pub const POLL_TIMEOUT: Duration = Duration::from_secs(10);

/// `EMPTY_POLL_LOG_INTERVAL` (`bridgeApi.ts:74`).
const EMPTY_POLL_LOG_INTERVAL: u32 = 100;

/// `DEBUG_MSG_LIMIT` (`debugUtils.ts:9`).
const DEBUG_MSG_LIMIT: usize = 2000;
/// `REDACT_MIN_LENGTH` (`debugUtils.ts:24`).
const REDACT_MIN_LENGTH: usize = 16;

/// axios error codes the legacy bridge loop branches on
/// (`bridgeMain.ts:1580-1610`).
pub const ECONNREFUSED: &str = "ECONNREFUSED";
pub const ECONNRESET: &str = "ECONNRESET";
pub const ETIMEDOUT: &str = "ETIMEDOUT";
pub const ENETUNREACH: &str = "ENETUNREACH";
pub const EHOSTUNREACH: &str = "EHOSTUNREACH";
pub const ECONNABORTED: &str = "ECONNABORTED";
pub const ERR_BAD_RESPONSE: &str = "ERR_BAD_RESPONSE";
pub const ERR_CANCELED: &str = "ERR_CANCELED";

// ---------------------------------------------------------------------------
// Errors (`bridgeApi.ts:55-66`, `:454-500`)
// ---------------------------------------------------------------------------

/// `BridgeFatalError` (`bridgeApi.ts:56-66`): an auth/expiry failure the poll
/// loop must not retry. Carries the HTTP status and the server-provided error
/// type (`error.type` in the response body).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeFatalError {
    pub message: String,
    pub status: u16,
    pub error_type: Option<String>,
}

impl fmt::Display for BridgeFatalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for BridgeFatalError {}

/// A non-fatal error raised by the API layer.
///
/// Legacy throws a plain `Error(message)` from `handleErrorStatus` and axios
/// throws its own `AxiosError` (which additionally carries `code`). The
/// `code` field is preserved because `bridgeMain.ts` classifies retryable
/// transport failures by `err.code`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlainError {
    pub message: String,
    pub code: Option<String>,
}

/// Errors produced by the bridge API client. Mirrors the legacy distinction
/// between `BridgeFatalError` and plain `Error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeApiError {
    Fatal(BridgeFatalError),
    Plain(PlainError),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BridgeApiError {
    pub fn plain(message: impl Into<String>) -> Self {
        Self::Plain(PlainError {
            message: message.into(),
            code: None,
        })
    }

    pub fn coded(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self::Plain(PlainError {
            message: message.into(),
            code: Some(code.into()),
        })
    }

    /// The message `errorMessage(err)` would print.
    pub fn message(&self) -> &str {
        match self {
            Self::Fatal(error) => &error.message,
            Self::Plain(error) => &error.message,
        }
    }

    /// The axios-style `err.code`, when the legacy error would carry one.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Fatal(_) => None,
            Self::Plain(error) => error.code.as_deref(),
        }
    }

    pub fn fatal(&self) -> Option<&BridgeFatalError> {
        match self {
            Self::Fatal(error) => Some(error),
            Self::Plain(_) => None,
        }
    }

    pub fn fatal_status(&self) -> Option<u16> {
        self.fatal().map(|error| error.status)
    }

    /// `loopSignal.aborted`-style cancellation (`ERR_CANCELED`).
    pub fn is_canceled(&self) -> bool {
        self.code() == Some(ERR_CANCELED)
    }
}

impl fmt::Display for BridgeApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for BridgeApiError {}

// ---------------------------------------------------------------------------
// Debug helpers (`src/bridge/debugUtils.ts:11-53`, `:106-121`)
// ---------------------------------------------------------------------------

/// `SECRET_FIELD_NAMES` (`debugUtils.ts:11-17`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const SECRET_FIELD_NAMES: [&str; 5] = [
    "session_ingress_token",
    "environment_secret",
    "access_token",
    "secret",
    "token",
];

fn secret_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        // `debugUtils.ts:19-22`: `"(${names})"\s*:\s*"([^"]*)"` with the `g`
        // flag. Rust's `replace_all` is the global replacement.
        Regex::new(
            r#""(session_ingress_token|environment_secret|access_token|secret|token)"\s*:\s*"([^"]*)""#,
        )
        .expect("the redaction pattern is a valid regex")
    })
}

/// `redactSecrets` (`debugUtils.ts:26-34`).
pub fn redact_secrets(raw: &str) -> String {
    let pattern = secret_pattern();
    pattern
        .replace_all(raw, |captures: &regex::Captures<'_>| {
            let field = &captures[1];
            let value = &captures[2];
            if value.chars().count() < REDACT_MIN_LENGTH {
                format!("\"{field}\":\"[REDACTED]\"")
            } else {
                let head: String = value.chars().take(8).collect();
                let tail: String = {
                    let mut reversed: Vec<char> = value.chars().rev().take(4).collect();
                    reversed.reverse();
                    reversed.into_iter().collect()
                };
                format!("\"{field}\":\"{head}...{tail}\"")
            }
        })
        .into_owned()
}

/// `debugTruncate` (`debugUtils.ts:37-43`) — kept for parity with the helper
/// `debugBody` delegates to.
pub fn debug_truncate(value: &str) -> String {
    let flat = value.replace('\n', "\\n");
    if flat.chars().count() <= DEBUG_MSG_LIMIT {
        return flat;
    }
    let head: String = flat.chars().take(DEBUG_MSG_LIMIT).collect();
    format!("{head}... ({} chars)", flat.chars().count())
}

/// `debugBody` for a JSON-serializable value (`debugUtils.ts:46-53`).
pub fn debug_body_value<T: Serialize>(data: &T) -> String {
    let raw = crate::json::to_string_js(data).unwrap_or_else(|error| {
        // `jsonStringify` cannot fail for the shapes this module logs; keep
        // the failure visible instead of silently logging "null".
        format!("<unserializable: {error}>")
    });
    debug_truncate(&redact_secrets(&raw))
}

/// `debugBody` for an already-serialized string (`debugUtils.ts:47-52`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn debug_body_str(data: &str) -> String {
    debug_truncate(&redact_secrets(data))
}

/// `extractErrorDetail` (`debugUtils.ts:106-121`): `data.message` first, then
/// `data.error.message`.
pub fn extract_error_detail(data: &Value) -> Option<String> {
    let object = data.as_object()?;
    if let Some(message) = object.get("message").and_then(Value::as_str) {
        return Some(message.to_owned());
    }
    object
        .get("error")
        .and_then(Value::as_object)
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// `extractErrorTypeFromData` (`bridgeApi.ts:526-539`): `data.error.type`.
fn extract_error_type_from_data(data: &Value) -> Option<String> {
    data.as_object()?
        .get("error")
        .and_then(Value::as_object)
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn env_flag_debug() -> bool {
    std::env::var("CLAUDE_DEBUG").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

// ---------------------------------------------------------------------------
// Protocol types (`src/bridge/types.ts`)
// ---------------------------------------------------------------------------

/// `SpawnMode` (`types.ts:69`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpawnMode {
    #[default]
    SingleSession,
    Worktree,
    SameDir,
}

impl SpawnMode {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SingleSession => "single-session",
            Self::Worktree => "worktree",
            Self::SameDir => "same-dir",
        }
    }
}

/// `BridgeConfig` (`types.ts:81-115`). Only
/// [`BridgeApiClient::register_bridge_environment`] consumes it, but the whole
/// shape is mapped so the transport lane can construct one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeConfig {
    pub dir: String,
    pub machine_name: String,
    pub branch: String,
    pub git_repo_url: Option<String>,
    pub max_sessions: u32,
    pub spawn_mode: SpawnMode,
    pub verbose: bool,
    pub sandbox: bool,
    /// Client-generated UUID identifying this bridge instance.
    pub bridge_id: String,
    /// Sent as `metadata.worker_type`; the backend treats it as opaque.
    pub worker_type: String,
    /// Client-generated UUID for idempotent environment registration.
    pub environment_id: String,
    /// Backend-issued id to reuse on re-register (`--session-id` resume).
    pub reuse_environment_id: Option<String>,
    pub api_base_url: String,
    pub session_ingress_url: String,
    pub debug_file: Option<String>,
    pub session_timeout_ms: Option<u64>,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            dir: String::new(),
            machine_name: String::new(),
            branch: String::new(),
            git_repo_url: None,
            max_sessions: 0,
            spawn_mode: SpawnMode::default(),
            verbose: false,
            sandbox: false,
            bridge_id: String::new(),
            worker_type: String::new(),
            environment_id: String::new(),
            reuse_environment_id: None,
            api_base_url: String::new(),
            session_ingress_url: String::new(),
            debug_file: None,
            session_timeout_ms: None,
        }
    }
}

/// `WorkData` (`types.ts:18-21`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkData {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
}

/// `WorkResponse` (`types.ts:23-31`). Field names are the wire names; the
/// legacy `type` property is exposed as `kind` because `type` is a Rust
/// keyword.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub environment_id: String,
    pub state: String,
    pub data: WorkData,
    pub secret: String,
    pub created_at: String,
}

/// Registration response (`bridgeApi.ts:143-144`, `types.ts:134-137`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredEnvironment {
    pub environment_id: String,
    pub environment_secret: String,
}

/// `PermissionResponseEvent` (`types.ts:124-131`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PermissionResponseEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub response: PermissionResponseBody,
}

/// Inner `response` of [`PermissionResponseEvent`] (`types.ts:126-130`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PermissionResponseBody {
    pub subtype: String,
    pub request_id: String,
    pub response: Value,
}

impl PermissionResponseEvent {
    /// Build the `control_response` event the SDK protocol expects
    /// (`types.ts:119-131`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn success(request_id: impl Into<String>, response: Value) -> Self {
        Self {
            kind: "control_response".to_owned(),
            response: PermissionResponseBody {
                subtype: "success".to_owned(),
                request_id: request_id.into(),
                response,
            },
        }
    }
}

/// `heartbeatWork` return value (`types.ts:171-175`, `bridgeApi.ts:387-417`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkHeartbeat {
    pub lease_extended: bool,
    pub state: String,
}

/// `RemoteCredentials` (`codeSessionApi.ts:86-91`). The JWT is opaque — do not
/// decode it.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RemoteCredentials {
    pub worker_jwt: String,
    pub api_base_url: String,
    pub expires_in: f64,
    pub worker_epoch: i64,
}

// ---------------------------------------------------------------------------
// Pure predicates (`bridgeApi.ts:41-53`, `:502-524`)
// ---------------------------------------------------------------------------

/// `SAFE_ID_PATTERN` (`bridgeApi.ts:41`). JavaScript's `$` (no `m` flag)
/// matches only at the very end of the input, which Rust's `$` also does.
fn safe_id_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^[a-zA-Z0-9_-]+$").expect("the bridge id pattern is a valid regex")
    })
}

/// `validateBridgeId` (`bridgeApi.ts:48-53`). Rejects empty ids and anything
/// outside `[a-zA-Z0-9_-]`, preventing path traversal through a server-provided
/// id interpolated into a URL path.
pub fn validate_bridge_id<'a>(id: &'a str, label: &str) -> Result<&'a str, BridgeApiError> {
    if id.is_empty() || !safe_id_pattern().is_match(id) {
        return Err(BridgeApiError::plain(format!(
            "Invalid {label}: contains unsafe characters"
        )));
    }
    Ok(id)
}

/// `isExpiredErrorType` (`bridgeApi.ts:503-508`): case-sensitive `includes`.
pub fn is_expired_error_type(error_type: Option<&str>) -> bool {
    error_type.is_some_and(|value| value.contains("expired") || value.contains("lifetime"))
}

/// `isSuppressible403` (`bridgeApi.ts:516-524`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_suppressible_403(error: &BridgeFatalError) -> bool {
    if error.status != 403 {
        return false;
    }
    error.message.contains("external_poll_sessions")
        || error.message.contains("environments:manage")
}

/// `handleErrorStatus` (`bridgeApi.ts:454-500`).
fn handle_error_status(status: u16, data: &Value, context: &str) -> Result<(), BridgeApiError> {
    if status == 200 || status == 204 {
        return Ok(());
    }
    let detail = extract_error_detail(data);
    let error_type = extract_error_type_from_data(data);
    // `${detail ? `: ${detail}` : ''}` is a truthiness test: an empty string
    // message adds no suffix. (The 404/410 branches below use `detail ?? …`,
    // which is nullish and therefore keeps an empty string.)
    let suffix = match detail.as_deref() {
        Some(detail) if !detail.is_empty() => format!(": {detail}"),
        _ => String::new(),
    };
    match status {
        401 => Err(BridgeApiError::Fatal(BridgeFatalError {
            message: format!(
                "{context}: Authentication failed (401){suffix}. {BRIDGE_LOGIN_INSTRUCTION}"
            ),
            status: 401,
            error_type,
        })),
        403 => {
            let message = if is_expired_error_type(error_type.as_deref()) {
                "Remote Control session has expired. Please restart with `claude remote-control` or /remote-control.".to_owned()
            } else {
                format!(
                    "{context}: Access denied (403){suffix}. Check your organization permissions."
                )
            };
            Err(BridgeApiError::Fatal(BridgeFatalError {
                message,
                status: 403,
                error_type,
            }))
        }
        404 => Err(BridgeApiError::Fatal(BridgeFatalError {
            message: detail.unwrap_or_else(|| {
                format!(
                    "{context}: Not found (404). Remote Control may not be available for this organization."
                )
            }),
            status: 404,
            error_type,
        })),
        410 => Err(BridgeApiError::Fatal(BridgeFatalError {
            message: detail.unwrap_or_else(|| {
                "Remote Control session has expired. Please restart with `claude remote-control` or /remote-control.".to_owned()
            }),
            status: 410,
            error_type: error_type.or_else(|| Some("environment_expired".to_owned())),
        })),
        429 => Err(BridgeApiError::plain(format!(
            "{context}: Rate limited (429). Polling too frequently."
        ))),
        _ => Err(BridgeApiError::plain(format!(
            "{context}: Failed with status {status}{suffix}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Cancellation (Rust stand-in for `AbortSignal`, `bridgeApi.ts:202`)
// ---------------------------------------------------------------------------

/// Cancellation token replacing the legacy `AbortSignal` parameter of
/// `pollForWork` (`bridgeApi.ts:202`). Cheap to clone; share it with the
/// thread that wants to abort the in-flight long poll.
#[derive(Clone, Debug, Default)]
pub struct CancelHandle(Arc<AtomicBool>);

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl CancelHandle {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    /// `controller.abort()`.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// `signal.aborted`.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// HTTP plumbing shared by both legacy files
// ---------------------------------------------------------------------------

/// `{ status, data }` as returned by the axios call sites
/// (`bridgeApi.ts:107`).
#[derive(Clone, Debug)]
struct HttpOutcome {
    status: u16,
    data: Value,
}

/// axios `validateStatus: status => status < 500` rejects 5xx with
/// `ERR_BAD_RESPONSE` and the message below (`bridgeApi.ts:182`).
fn server_error(status: u16) -> BridgeApiError {
    BridgeApiError::coded(
        format!("Request failed with status code {status}"),
        ERR_BAD_RESPONSE,
    )
}

/// axios parses a JSON body; an unparseable non-empty body falls back to the
/// raw string (`silentJSONParsing` default true), while an empty body becomes
/// the empty string. Both are represented faithfully enough for every caller
/// here, which only distinguishes "falsy" from "object".
fn parse_body(bytes: &[u8]) -> Value {
    if bytes.is_empty() {
        return Value::Null;
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(value) => value,
        Err(_) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
    }
}

/// axios error code for an underlying socket error, as Node reports it. This is
/// the load-bearing half of `bridgeMain.ts`'s `isConnectionError` check.
fn code_for_io_kind(kind: std::io::ErrorKind) -> Option<&'static str> {
    match kind {
        std::io::ErrorKind::ConnectionRefused => Some(ECONNREFUSED),
        std::io::ErrorKind::ConnectionReset => Some(ECONNRESET),
        std::io::ErrorKind::HostUnreachable => Some(EHOSTUNREACH),
        std::io::ErrorKind::NetworkUnreachable => Some(ENETUNREACH),
        std::io::ErrorKind::TimedOut => Some(ETIMEDOUT),
        _ => None,
    }
}

/// Map a reqwest transport failure onto the axios error shape the bridge loop
/// classifies (`bridgeMain.ts:1580-1610` uses `err.code`).
fn map_transport_error(error: reqwest::Error, timeout: Duration) -> BridgeApiError {
    if error.is_timeout() {
        // Probed against axios 1.x: `timeout of 150ms exceeded`, code
        // ECONNABORTED.
        return BridgeApiError::coded(
            format!("timeout of {}ms exceeded", timeout.as_millis()),
            ECONNABORTED,
        );
    }
    if let Some(kind) = source_io_kind(&error)
        && let Some(code) = code_for_io_kind(kind)
    {
        return BridgeApiError::coded(error.to_string(), code);
    }
    BridgeApiError::plain(error.to_string())
}

/// Walk reqwest's source chain for the underlying `io::Error`.
fn source_io_kind(error: &reqwest::Error) -> Option<std::io::ErrorKind> {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(error);
    while let Some(current) = source {
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            return Some(io.kind());
        }
        source = current.source();
    }
    None
}

const MAX_BRIDGE_API_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

fn execute_inner(
    method: reqwest::Method,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    timeout: Duration,
) -> Result<HttpOutcome, BridgeApiError> {
    use std::io::Read as _;

    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeout.min(Duration::from_secs(10)))
        .timeout(timeout)
        .build()
        .map_err(|error| {
            BridgeApiError::plain(format!("could not initialize HTTP client: {error}"))
        })?;
    let mut request = client.request(method, &url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    if let Some(body) = body {
        request = request.body(body);
    }
    let response = request
        .send()
        .map_err(|error| map_transport_error(error, timeout))?;
    let status = response.status().as_u16();
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BRIDGE_API_RESPONSE_BYTES as u64)
    {
        return Err(BridgeApiError::plain(format!(
            "bridge API response body exceeds {MAX_BRIDGE_API_RESPONSE_BYTES} bytes"
        )));
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_BRIDGE_API_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| BridgeApiError::plain(format!("bridge API body read failed: {error}")))?;
    if bytes.len() > MAX_BRIDGE_API_RESPONSE_BYTES {
        return Err(BridgeApiError::plain(format!(
            "bridge API response body exceeds {MAX_BRIDGE_API_RESPONSE_BYTES} bytes"
        )));
    }
    if status >= 500 {
        return Err(server_error(status));
    }
    Ok(HttpOutcome {
        status,
        data: parse_body(&bytes),
    })
}

/// Run one request. With a [`CancelHandle`] the blocking request runs on a
/// helper thread so cancellation can return without waiting for the socket
/// timeout; the helper thread stays detached (it owns the request and ends on
/// its own timeout), matching axios aborting the socket from the caller's
/// point of view.
fn execute(
    method: reqwest::Method,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    timeout: Duration,
    cancel: Option<&CancelHandle>,
) -> Result<HttpOutcome, BridgeApiError> {
    let Some(cancel) = cancel else {
        return execute_inner(method, url, headers, body, timeout);
    };
    if cancel.is_cancelled() {
        return Err(BridgeApiError::coded("canceled", ERR_CANCELED));
    }
    let (sender, receiver) = channel();
    let watcher = cancel.clone();
    std::thread::spawn(move || {
        let _ = sender.send(execute_inner(method, url, headers, body, timeout));
    });
    loop {
        match receiver.recv_timeout(Duration::from_millis(25)) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {
                if watcher.is_cancelled() {
                    return Err(BridgeApiError::coded("canceled", ERR_CANCELED));
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(BridgeApiError::plain(
                    "request failed: worker thread disconnected",
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// `createBridgeApiClient` (`src/bridge/bridgeApi.ts:68-452`)
// ---------------------------------------------------------------------------

/// `BridgeApiDeps` (`bridgeApi.ts:12-36`).
pub struct BridgeApiDeps {
    pub base_url: String,
    /// `getAccessToken` — returns `None` like an `undefined` token.
    /// `Send + Sync` so the client can sit behind the bridge host's async
    /// (`Send`) trait surface.
    pub get_access_token: Box<dyn Fn() -> Option<String> + Send + Sync>,
    pub runner_version: String,
    /// `onDebug` — receives the legacy `[bridge:api] …` messages verbatim.
    pub on_debug: Option<Box<dyn Fn(&str) + Send + Sync>>,
    /// `onAuth401` — attempt an OAuth refresh; `true` means the request is
    /// retried once with the fresh token. Legacy's handler is async; this
    /// blocking port runs it inline.
    pub on_auth_401: Option<Box<dyn Fn(&str) -> bool + Send + Sync>>,
    /// `getTrustedDeviceToken` — sent as `X-Trusted-Device-Token` when
    /// non-empty (`bridgeApi.ts:84-87`).
    pub get_trusted_device_token: Option<Box<dyn Fn() -> Option<String> + Send + Sync>>,
}

impl BridgeApiDeps {
    pub fn new(
        base_url: impl Into<String>,
        runner_version: impl Into<String>,
        get_access_token: Box<dyn Fn() -> Option<String> + Send + Sync>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            get_access_token,
            runner_version: runner_version.into(),
            on_debug: None,
            on_auth_401: None,
            get_trusted_device_token: None,
        }
    }
}

/// Build the live `getTrustedDeviceToken` provider (`trustedDevice.ts:54-59`)
/// for [`BridgeApiDeps::get_trusted_device_token`].
///
/// `gate_enabled` is consulted on **every** call, matching `:43-44`'s "the
/// GrowthBook gate is checked live so a gate flip after GrowthBook refresh
/// takes effect without a restart". Only the token lookup is memoized, like
/// `readStoredToken` (`:45-52`): a miss is cached too (`lodash.memoize` caches
/// `undefined`), which is why enrollment and logout clear the cache
/// (`:86`, `:198`).
///
/// `env` and `stored` are injected so the bridge tests (and a future host) can
/// drive the decision layer without touching the process environment or a real
/// credential store. Production supplies `std::env::var` and the plaintext
/// secure store; see `bridge_init::trusted_device_token_provider`.
pub fn trusted_device_token_provider<G, E, S>(
    gate_enabled: G,
    env: E,
    stored: S,
) -> Box<dyn Fn() -> Option<String> + Send + Sync>
where
    G: Fn() -> bool + Send + Sync + 'static,
    E: Fn(&str) -> Option<String> + Send + Sync + 'static,
    S: Fn() -> Option<String> + Send + Sync + 'static,
{
    let cache = std::sync::Mutex::new(crate::trusted_device::MemoizedToken::new());
    Box::new(move || {
        // `getTrustedDeviceToken` (`:54-59`): gate off returns `undefined`
        // without consulting env or storage, and without populating the cache.
        if !gate_enabled() {
            return None;
        }
        let mut cache = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.get(&|| {
            // `readStoredToken` (`:45-52`): the env var wins, and a truthy env
            // token short-circuits the storage read. The empty string is
            // JS-falsy (`:48`), so it falls through to storage instead. The
            // lookup is handed back through a wrapper so the injected reader
            // runs once, exactly like the single `process.env` read at `:47`.
            let env_token = env(crate::trusted_device::TRUSTED_DEVICE_TOKEN_ENV_VAR);
            let stored_token = if env_token.as_deref().is_some_and(|token| !token.is_empty()) {
                None
            } else {
                stored()
            };
            let env_lookup = |name: &str| {
                if name == crate::trusted_device::TRUSTED_DEVICE_TOKEN_ENV_VAR {
                    env_token.clone()
                } else {
                    env(name)
                }
            };
            crate::trusted_device::token_for_request(true, &env_lookup, stored_token.as_deref())
        })
    })
}

/// The bridge API client returned by `createBridgeApiClient`
/// (`bridgeApi.ts:141-451`).
pub struct BridgeApiClient {
    deps: BridgeApiDeps,
    /// `consecutiveEmptyPolls` (`bridgeApi.ts:73`). Atomic because the client
    /// may be shared by a poll thread and shutdown code.
    consecutive_empty_polls: AtomicU32,
}

impl BridgeApiClient {
    pub fn new(deps: BridgeApiDeps) -> Self {
        Self {
            deps,
            consecutive_empty_polls: AtomicU32::new(0),
        }
    }

    fn debug(&self, message: String) {
        if let Some(on_debug) = &self.deps.on_debug {
            on_debug(&message);
        }
    }

    /// `getHeaders` (`bridgeApi.ts:76-89`).
    fn get_headers(&self, access_token: &str) -> Vec<(String, String)> {
        let mut headers = vec![
            ("Authorization".to_owned(), format!("Bearer {access_token}")),
            ("Content-Type".to_owned(), "application/json".to_owned()),
            // axios's default `Accept` (probed against axios 1.14.0); it is
            // present on every legacy bridge request.
            (
                "Accept".to_owned(),
                "application/json, text/plain, */*".to_owned(),
            ),
            ("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned()),
            ("anthropic-beta".to_owned(), BETA_HEADER.to_owned()),
            (
                "x-environment-runner-version".to_owned(),
                self.deps.runner_version.clone(),
            ),
        ];
        if let Some(get_token) = &self.deps.get_trusted_device_token
            && let Some(device_token) = get_token()
            && !device_token.is_empty()
        {
            headers.push(("X-Trusted-Device-Token".to_owned(), device_token));
        }
        headers
    }

    /// `resolveAuth` (`bridgeApi.ts:91-97`).
    fn resolve_auth(&self) -> Result<String, BridgeApiError> {
        match (self.deps.get_access_token)() {
            Some(token) if !token.is_empty() => Ok(token),
            _ => Err(BridgeApiError::plain(BRIDGE_LOGIN_INSTRUCTION)),
        }
    }

    /// `withOAuthRetry` (`bridgeApi.ts:106-139`).
    fn with_oauth_retry<F>(&self, context: &str, send: F) -> Result<HttpOutcome, BridgeApiError>
    where
        F: Fn(&str) -> Result<HttpOutcome, BridgeApiError>,
    {
        let access_token = self.resolve_auth()?;
        let response = send(&access_token)?;

        if response.status != 401 {
            return Ok(response);
        }

        let Some(on_auth_401) = &self.deps.on_auth_401 else {
            self.debug(format!(
                "[bridge:api] {context}: 401 received, no refresh handler"
            ));
            return Ok(response);
        };

        self.debug(format!(
            "[bridge:api] {context}: 401 received, attempting token refresh"
        ));
        if on_auth_401(&access_token) {
            self.debug(format!(
                "[bridge:api] {context}: Token refreshed, retrying request"
            ));
            let new_token = self.resolve_auth()?;
            let retry_response = send(&new_token)?;
            if retry_response.status != 401 {
                return Ok(retry_response);
            }
            self.debug(format!(
                "[bridge:api] {context}: Retry after refresh also got 401"
            ));
        } else {
            self.debug(format!("[bridge:api] {context}: Token refresh failed"));
        }

        Ok(response)
    }

    /// `registerBridgeEnvironment` (`bridgeApi.ts:142-197`).
    pub fn register_bridge_environment(
        &self,
        config: &BridgeConfig,
    ) -> Result<RegisteredEnvironment, BridgeApiError> {
        self.debug(format!(
            "[bridge:api] POST /v1/environments/bridge bridgeId={}",
            config.bridge_id
        ));

        let response = self.with_oauth_retry("Registration", |token| {
            let body = RegisterBody {
                machine_name: &config.machine_name,
                directory: &config.dir,
                branch: &config.branch,
                git_repo_url: config.git_repo_url.as_deref(),
                max_sessions: config.max_sessions,
                metadata: WorkerMetadata {
                    worker_type: &config.worker_type,
                },
                // JS: `...(config.reuseEnvironmentId && { environment_id })`
                // — an empty string is falsy and therefore omitted.
                environment_id: config
                    .reuse_environment_id
                    .as_deref()
                    .filter(|value| !value.is_empty()),
            };
            execute(
                reqwest::Method::POST,
                format!("{}/v1/environments/bridge", self.deps.base_url),
                self.get_headers(token),
                Some(crate::json::to_string_js(&body).expect("registration body serializes")),
                REGISTER_TIMEOUT,
                None,
            )
        })?;

        handle_error_status(response.status, &response.data, "Registration")?;
        let registered: RegisteredEnvironment = serde_json::from_value(response.data.clone())
            .map_err(|error| {
                BridgeApiError::plain(format!("Registration: malformed response body: {error}"))
            })?;
        self.debug(format!(
            "[bridge:api] POST /v1/environments/bridge -> {} environment_id={}",
            response.status, registered.environment_id
        ));
        // Legacy logs the *request* fields it knows about; `environment_id` is
        // never part of this diagnostic body (`bridgeApi.ts:192-194`).
        let debug_request = RegisterDebugBody {
            machine_name: &config.machine_name,
            directory: &config.dir,
            branch: &config.branch,
            git_repo_url: config.git_repo_url.as_deref(),
            max_sessions: config.max_sessions,
            metadata: WorkerMetadata {
                worker_type: &config.worker_type,
            },
        };
        self.debug(format!(
            "[bridge:api] >>> {}",
            debug_body_value(&debug_request)
        ));
        self.debug(format!(
            "[bridge:api] <<< {}",
            debug_body_value(&response.data)
        ));
        Ok(registered)
    }

    /// `pollForWork` (`bridgeApi.ts:199-247`).
    pub fn poll_for_work(
        &self,
        environment_id: &str,
        environment_secret: &str,
        cancel: Option<&CancelHandle>,
        reclaim_older_than_ms: Option<u64>,
    ) -> Result<Option<WorkResponse>, BridgeApiError> {
        validate_bridge_id(environment_id, "environmentId")?;

        // Save and reset so errors break the "consecutive empty" streak.
        let previous_empty_polls = self.consecutive_empty_polls.swap(0, Ordering::SeqCst);

        let mut url = format!(
            "{}/v1/environments/{environment_id}/work/poll",
            self.deps.base_url
        );
        if let Some(reclaim) = reclaim_older_than_ms {
            url.push_str(&format!("?reclaim_older_than_ms={reclaim}"));
        }

        let response = execute(
            reqwest::Method::GET,
            url,
            self.get_headers(environment_secret),
            None,
            POLL_TIMEOUT,
            cancel,
        )?;

        handle_error_status(response.status, &response.data, "Poll")?;

        // `if (!response.data)` — empty body/`null`/`""`/`0`/`false`.
        if js_falsy(&response.data) {
            let consecutive_empty_polls = previous_empty_polls + 1;
            self.consecutive_empty_polls
                .store(consecutive_empty_polls, Ordering::SeqCst);
            if consecutive_empty_polls == 1
                || consecutive_empty_polls % EMPTY_POLL_LOG_INTERVAL == 0
            {
                self.debug(format!(
                    "[bridge:api] GET .../work/poll -> {} (no work, {consecutive_empty_polls} consecutive empty polls)",
                    response.status
                ));
            }
            return Ok(None);
        }

        let work: WorkResponse =
            serde_json::from_value(response.data.clone()).map_err(|error| {
                BridgeApiError::plain(format!("Poll: malformed work response: {error}"))
            })?;
        let session_suffix = if work.data.id.is_empty() {
            String::new()
        } else {
            format!(" sessionId={}", work.data.id)
        };
        self.debug(format!(
            "[bridge:api] GET .../work/poll -> {} workId={} type={}{session_suffix}",
            response.status, work.id, work.data.kind
        ));
        self.debug(format!(
            "[bridge:api] <<< {}",
            debug_body_value(&response.data)
        ));
        Ok(Some(work))
    }

    /// `acknowledgeWork` (`bridgeApi.ts:249-271`).
    pub fn acknowledge_work(
        &self,
        environment_id: &str,
        work_id: &str,
        session_token: &str,
    ) -> Result<(), BridgeApiError> {
        validate_bridge_id(environment_id, "environmentId")?;
        validate_bridge_id(work_id, "workId")?;

        self.debug(format!("[bridge:api] POST .../work/{work_id}/ack"));

        let response = execute(
            reqwest::Method::POST,
            format!(
                "{}/v1/environments/{environment_id}/work/{work_id}/ack",
                self.deps.base_url
            ),
            self.get_headers(session_token),
            Some("{}".to_owned()),
            REQUEST_TIMEOUT,
            None,
        )?;

        handle_error_status(response.status, &response.data, "Acknowledge")?;
        self.debug(format!(
            "[bridge:api] POST .../work/{work_id}/ack -> {}",
            response.status
        ));
        Ok(())
    }

    /// `stopWork` (`bridgeApi.ts:273-299`).
    pub fn stop_work(
        &self,
        environment_id: &str,
        work_id: &str,
        force: bool,
    ) -> Result<(), BridgeApiError> {
        validate_bridge_id(environment_id, "environmentId")?;
        validate_bridge_id(work_id, "workId")?;

        self.debug(format!(
            "[bridge:api] POST .../work/{work_id}/stop force={force}"
        ));

        let response = self.with_oauth_retry("StopWork", |token| {
            execute(
                reqwest::Method::POST,
                format!(
                    "{}/v1/environments/{environment_id}/work/{work_id}/stop",
                    self.deps.base_url
                ),
                self.get_headers(token),
                Some(
                    crate::json::to_string_js(&StopBody { force })
                        .expect("the stop body serializes"),
                ),
                REQUEST_TIMEOUT,
                None,
            )
        })?;

        handle_error_status(response.status, &response.data, "StopWork")?;
        self.debug(format!(
            "[bridge:api] POST .../work/{work_id}/stop -> {}",
            response.status
        ));
        Ok(())
    }

    /// `deregisterEnvironment` (`bridgeApi.ts:301-323`).
    pub fn deregister_environment(&self, environment_id: &str) -> Result<(), BridgeApiError> {
        validate_bridge_id(environment_id, "environmentId")?;

        self.debug(format!(
            "[bridge:api] DELETE /v1/environments/bridge/{environment_id}"
        ));

        let response = self.with_oauth_retry("Deregister", |token| {
            execute(
                reqwest::Method::DELETE,
                format!(
                    "{}/v1/environments/bridge/{environment_id}",
                    self.deps.base_url
                ),
                self.get_headers(token),
                None,
                REQUEST_TIMEOUT,
                None,
            )
        })?;

        handle_error_status(response.status, &response.data, "Deregister")?;
        self.debug(format!(
            "[bridge:api] DELETE /v1/environments/bridge/{environment_id} -> {}",
            response.status
        ));
        Ok(())
    }

    /// `archiveSession` (`bridgeApi.ts:325-356`). 409 means "already archived"
    /// and is not an error.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn archive_session(&self, session_id: &str) -> Result<(), BridgeApiError> {
        validate_bridge_id(session_id, "sessionId")?;

        self.debug(format!(
            "[bridge:api] POST /v1/sessions/{session_id}/archive"
        ));

        let response = self.with_oauth_retry("ArchiveSession", |token| {
            execute(
                reqwest::Method::POST,
                format!("{}/v1/sessions/{session_id}/archive", self.deps.base_url),
                self.get_headers(token),
                Some("{}".to_owned()),
                REQUEST_TIMEOUT,
                None,
            )
        })?;

        // 409 = already archived (idempotent, not an error).
        if response.status == 409 {
            self.debug(format!(
                "[bridge:api] POST /v1/sessions/{session_id}/archive -> 409 (already archived)"
            ));
            return Ok(());
        }

        handle_error_status(response.status, &response.data, "ArchiveSession")?;
        self.debug(format!(
            "[bridge:api] POST /v1/sessions/{session_id}/archive -> {}",
            response.status
        ));
        Ok(())
    }

    /// `reconnectSession` (`bridgeApi.ts:358-385`).
    pub fn reconnect_session(
        &self,
        environment_id: &str,
        session_id: &str,
    ) -> Result<(), BridgeApiError> {
        validate_bridge_id(environment_id, "environmentId")?;
        validate_bridge_id(session_id, "sessionId")?;

        self.debug(format!(
            "[bridge:api] POST /v1/environments/{environment_id}/bridge/reconnect session_id={session_id}"
        ));

        let response = self.with_oauth_retry("ReconnectSession", |token| {
            execute(
                reqwest::Method::POST,
                format!(
                    "{}/v1/environments/{environment_id}/bridge/reconnect",
                    self.deps.base_url
                ),
                self.get_headers(token),
                Some(
                    crate::json::to_string_js(&ReconnectBody { session_id })
                        .expect("the reconnect body serializes"),
                ),
                REQUEST_TIMEOUT,
                None,
            )
        })?;

        handle_error_status(response.status, &response.data, "ReconnectSession")?;
        self.debug(format!(
            "[bridge:api] POST .../bridge/reconnect -> {}",
            response.status
        ));
        Ok(())
    }

    /// `heartbeatWork` (`bridgeApi.ts:387-417`).
    pub fn heartbeat_work(
        &self,
        environment_id: &str,
        work_id: &str,
        session_token: &str,
    ) -> Result<WorkHeartbeat, BridgeApiError> {
        validate_bridge_id(environment_id, "environmentId")?;
        validate_bridge_id(work_id, "workId")?;

        self.debug(format!("[bridge:api] POST .../work/{work_id}/heartbeat"));

        let response = execute(
            reqwest::Method::POST,
            format!(
                "{}/v1/environments/{environment_id}/work/{work_id}/heartbeat",
                self.deps.base_url
            ),
            self.get_headers(session_token),
            Some("{}".to_owned()),
            REQUEST_TIMEOUT,
            None,
        )?;

        handle_error_status(response.status, &response.data, "Heartbeat")?;
        let heartbeat: WorkHeartbeat =
            serde_json::from_value(response.data.clone()).map_err(|error| {
                BridgeApiError::plain(format!("Heartbeat: malformed response body: {error}"))
            })?;
        self.debug(format!(
            "[bridge:api] POST .../work/{work_id}/heartbeat -> {} lease_extended={} state={}",
            response.status, heartbeat.lease_extended, heartbeat.state
        ));
        Ok(heartbeat)
    }

    /// `sendPermissionResponseEvent` (`bridgeApi.ts:419-450`).
    pub fn send_permission_response_event(
        &self,
        session_id: &str,
        event: &PermissionResponseEvent,
        session_token: &str,
    ) -> Result<(), BridgeApiError> {
        validate_bridge_id(session_id, "sessionId")?;

        self.debug(format!(
            "[bridge:api] POST /v1/sessions/{session_id}/events type={}",
            event.kind
        ));

        let body = EventsBody {
            events: std::slice::from_ref(event),
        };
        let serialized = crate::json::to_string_js(&body).expect("the events body serializes");
        let response = execute(
            reqwest::Method::POST,
            format!("{}/v1/sessions/{session_id}/events", self.deps.base_url),
            self.get_headers(session_token),
            Some(serialized),
            REQUEST_TIMEOUT,
            None,
        )?;

        handle_error_status(
            response.status,
            &response.data,
            "SendPermissionResponseEvent",
        )?;
        self.debug(format!(
            "[bridge:api] POST /v1/sessions/{session_id}/events -> {}",
            response.status
        ));
        self.debug(format!("[bridge:api] >>> {}", debug_body_value(&body)));
        self.debug(format!(
            "[bridge:api] <<< {}",
            debug_body_value(&response.data)
        ));
        Ok(())
    }
}

// Request bodies. These are structs (not `serde_json::json!` maps) so the
// serialized key order matches the literal object order in the legacy source,
// which is the order `debugBody` prints. Shape, not order, is on the wire.

#[derive(Serialize)]
struct WorkerMetadata<'a> {
    worker_type: &'a str,
}

#[derive(Serialize)]
struct RegisterBody<'a> {
    machine_name: &'a str,
    directory: &'a str,
    branch: &'a str,
    git_repo_url: Option<&'a str>,
    max_sessions: u32,
    metadata: WorkerMetadata<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment_id: Option<&'a str>,
}

#[derive(Serialize)]
struct RegisterDebugBody<'a> {
    machine_name: &'a str,
    directory: &'a str,
    branch: &'a str,
    git_repo_url: Option<&'a str>,
    max_sessions: u32,
    metadata: WorkerMetadata<'a>,
}

#[derive(Serialize)]
struct StopBody {
    force: bool,
}

#[derive(Serialize)]
struct ReconnectBody<'a> {
    session_id: &'a str,
}

#[derive(Serialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct EventsBody<'a> {
    events: &'a [PermissionResponseEvent],
}

/// JavaScript falsiness for the `if (!response.data)` check
/// (`bridgeApi.ts:229`).
fn js_falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value == 0.0),
        Value::String(value) => value.is_empty(),
        Value::Array(_) | Value::Object(_) => false,
    }
}

// ---------------------------------------------------------------------------
// `createCodeSession` / `fetchRemoteCredentials`
// (`src/bridge/codeSessionApi.ts:26-168`)
// ---------------------------------------------------------------------------

/// `oauthHeaders` (`codeSessionApi.ts:18-24`). Note this header set is
/// deliberately smaller than the bridge client's: no beta header and no
/// runner-version header.
fn oauth_headers(access_token: &str) -> Vec<(String, String)> {
    vec![
        ("Authorization".to_owned(), format!("Bearer {access_token}")),
        ("Content-Type".to_owned(), "application/json".to_owned()),
        // axios's default `Accept`, same as the bridge client.
        (
            "Accept".to_owned(),
            "application/json, text/plain, */*".to_owned(),
        ),
        ("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned()),
    ]
}

thread_local! {
    /// `logForDebugging` sink for the SDK-facing wrappers, installable per
    /// thread (tests, and the future CLI wiring) without pulling the CLI debug
    /// tree into this module.
    static CODE_SESSION_DEBUG_SINK: std::cell::RefCell<Option<std::rc::Rc<dyn Fn(&str)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Install a diagnostic sink for [`create_code_session`] and
/// [`fetch_remote_credentials`] for the duration of `run`. Thread-local, so
/// parallel tests do not observe each other's messages.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn with_code_session_debug_sink<T>(
    sink: std::rc::Rc<dyn Fn(&str)>,
    run: impl FnOnce() -> T,
) -> T {
    CODE_SESSION_DEBUG_SINK.with(|slot| *slot.borrow_mut() = Some(sink));
    let result = run();
    CODE_SESSION_DEBUG_SINK.with(|slot| *slot.borrow_mut() = None);
    result
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn log_for_debugging(message: &str) {
    let sink = CODE_SESSION_DEBUG_SINK.with(|slot| slot.borrow().clone());
    if let Some(sink) = sink {
        sink(message);
        return;
    }
    if env_flag_debug() {
        eprintln!("{message}");
    }
}

/// `jsonStringify(data).slice(0, 200)` (`codeSessionApi.ts:75`, `:144`,
/// `:158`).
fn json_head(value: &Value) -> String {
    let raw = crate::json::stringify_js(value);
    raw.chars().take(200).collect()
}

/// `createCodeSession` (`codeSessionApi.ts:26-80`).
///
/// Returns `None` on every failure path (`null` in legacy): transport errors,
/// non-200/201 statuses, and a body without a `cse_*` `session.id`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_code_session(
    base_url: &str,
    access_token: &str,
    title: &str,
    timeout_ms: u64,
    tags: Option<&[String]>,
) -> Option<String> {
    let url = format!("{base_url}/v1/code/sessions");
    let body = CreateSessionBody {
        title,
        bridge: BridgeOptions {},
        tags: tags.filter(|tags| !tags.is_empty()),
    };
    let body = crate::json::to_string_js(&body).expect("the create-session body serializes");
    let response = match execute_inner(
        reqwest::Method::POST,
        url,
        oauth_headers(access_token),
        Some(body),
        Duration::from_millis(timeout_ms),
    ) {
        Ok(response) => response,
        Err(error) => {
            log_for_debugging(&format!(
                "[code-session] Session create request failed: {}",
                error.message()
            ));
            return None;
        }
    };

    if response.status != 200 && response.status != 201 {
        let detail = extract_error_detail(&response.data);
        log_for_debugging(&format!(
            "[code-session] Session create failed {}{}",
            response.status,
            detail
                .as_deref()
                .map(|detail| format!(": {detail}"))
                .unwrap_or_default()
        ));
        return None;
    }

    let Some(session_id) = response
        .data
        .as_object()
        .and_then(|data| data.get("session"))
        .and_then(Value::as_object)
        .and_then(|session| session.get("id"))
        .and_then(Value::as_str)
    else {
        log_for_debugging(&format!(
            "[code-session] No session.id (cse_*) in response: {}",
            json_head(&response.data)
        ));
        return None;
    };
    if !session_id.starts_with("cse_") {
        log_for_debugging(&format!(
            "[code-session] No session.id (cse_*) in response: {}",
            json_head(&response.data)
        ));
        return None;
    }
    Some(session_id.to_owned())
}

/// `fetchRemoteCredentials` (`codeSessionApi.ts:93-168`).
///
/// Returns `None` on every failure path (`null` in legacy). `worker_epoch` is
/// accepted as a JSON number or a string (protojson serializes int64 as a
/// string) and must be a safe integer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fetch_remote_credentials(
    session_id: &str,
    base_url: &str,
    access_token: &str,
    timeout_ms: u64,
    trusted_device_token: Option<&str>,
) -> Option<RemoteCredentials> {
    let url = format!("{base_url}/v1/code/sessions/{session_id}/bridge");
    let mut headers = oauth_headers(access_token);
    if let Some(device_token) = trusted_device_token.filter(|token| !token.is_empty()) {
        headers.push(("X-Trusted-Device-Token".to_owned(), device_token.to_owned()));
    }
    let response = match execute_inner(
        reqwest::Method::POST,
        url,
        headers,
        Some("{}".to_owned()),
        Duration::from_millis(timeout_ms),
    ) {
        Ok(response) => response,
        Err(error) => {
            log_for_debugging(&format!(
                "[code-session] /bridge request failed: {}",
                error.message()
            ));
            return None;
        }
    };

    if response.status != 200 {
        let detail = extract_error_detail(&response.data);
        log_for_debugging(&format!(
            "[code-session] /bridge failed {}{}",
            response.status,
            detail
                .as_deref()
                .map(|detail| format!(": {detail}"))
                .unwrap_or_default()
        ));
        return None;
    }

    let data = &response.data;
    let Some(object) = data.as_object() else {
        log_for_debugging(&format!(
            "[code-session] /bridge response malformed (need worker_jwt, expires_in, api_base_url, worker_epoch): {}",
            json_head(data)
        ));
        return None;
    };
    let worker_jwt = object.get("worker_jwt").and_then(Value::as_str);
    let expires_in = object.get("expires_in").and_then(Value::as_f64);
    let api_base_url = object.get("api_base_url").and_then(Value::as_str);
    let worker_epoch_present = object.contains_key("worker_epoch");
    let (Some(worker_jwt), Some(expires_in), Some(api_base_url)) =
        (worker_jwt, expires_in, api_base_url)
    else {
        log_for_debugging(&format!(
            "[code-session] /bridge response malformed (need worker_jwt, expires_in, api_base_url, worker_epoch): {}",
            json_head(data)
        ));
        return None;
    };
    if !worker_epoch_present {
        log_for_debugging(&format!(
            "[code-session] /bridge response malformed (need worker_jwt, expires_in, api_base_url, worker_epoch): {}",
            json_head(data)
        ));
        return None;
    }

    // protojson serializes int64 as a string to avoid JS precision loss; Go
    // may also return a number. `Number(raw)` then `Number.isSafeInteger`.
    let raw_epoch = &data["worker_epoch"];
    let epoch = match raw_epoch {
        Value::String(raw) => js_number(raw),
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    if !is_safe_integer(epoch) {
        log_for_debugging(&format!(
            "[code-session] /bridge worker_epoch invalid: {}",
            json_head(raw_epoch)
        ));
        return None;
    }

    Some(RemoteCredentials {
        worker_jwt: worker_jwt.to_owned(),
        api_base_url: api_base_url.to_owned(),
        expires_in,
        worker_epoch: epoch as i64,
    })
}

/// `registerWorker` (`src/bridge/workSecret.ts:97-127`): POST
/// `{session_url}/worker/register` and return the server-issued
/// `worker_epoch`, which the child CLI must send on every CCR v2 request.
/// `worker_epoch` arrives as a JSON number or a string (protojson int64)
/// and must be a safe integer; anything else is legacy's thrown error.
pub fn register_worker(session_url: &str, access_token: &str) -> Result<u64, String> {
    let headers = oauth_headers(access_token);
    let response = execute_inner(
        reqwest::Method::POST,
        format!("{session_url}/worker/register"),
        headers,
        Some("{}".to_owned()),
        Duration::from_secs(10),
    )
    .map_err(|error| format!("registerWorker request failed: {}", error.message()))?;
    if response.status != 200 {
        let detail = extract_error_detail(&response.data);
        return Err(format!(
            "registerWorker failed {}{}",
            response.status,
            detail
                .as_deref()
                .map(|detail| format!(": {detail}"))
                .unwrap_or_default()
        ));
    }
    let raw = &response.data["worker_epoch"];
    let epoch = match raw {
        Value::String(raw) => js_number(raw),
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    if !is_safe_integer(epoch) || epoch < 0.0 {
        return Err(format!(
            "registerWorker: invalid worker_epoch in response: {}",
            json_head(&response.data)
        ));
    }
    Ok(epoch as u64)
}

#[derive(Serialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct BridgeOptions {}

#[derive(Serialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct CreateSessionBody<'a> {
    title: &'a str,
    // `bridge: {}` is the positive signal for the oneof runner; omitting it
    // (or sending `environment_id: ""`) now 400s (`codeSessionApi.ts:38-41`).
    bridge: BridgeOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<&'a [String]>,
}

/// `Number.isFinite(value) && Number.isSafeInteger(value)`
/// (`codeSessionApi.ts:152-156`).
fn is_safe_integer(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0
}

/// JavaScript `Number(string)` for the values `protojson` can produce.
fn js_number(raw: &str) -> f64 {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    if trimmed == "Infinity" || trimmed == "+Infinity" {
        return f64::INFINITY;
    }
    if trimmed == "-Infinity" {
        return f64::NEG_INFINITY;
    }
    let lower = trimmed.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0b", 2), ("0o", 8)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            if digits.is_empty() {
                return f64::NAN;
            }
            return u128::from_str_radix(digits, radix)
                .map(|value| value as f64)
                .unwrap_or(f64::NAN);
        }
    }
    if !is_decimal_literal(trimmed) {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// The decimal grammar `StringToNumber` accepts: optional sign, digits with at
/// most one dot, optional exponent. Rust's `f64::from_str` additionally
/// accepts `inf`/`NaN`, which JS rejects, so the shape is checked first.
fn is_decimal_literal(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
        index += 1;
    }
    let mut digits = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
        digits += 1;
    }
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return false;
    }
    if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
        index += 1;
        if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
            index += 1;
        }
        let mut exponent_digits = 0;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
            exponent_digits += 1;
        }
        if exponent_digits == 0 {
            return false;
        }
    }
    index == bytes.len()
}
