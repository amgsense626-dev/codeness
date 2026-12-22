//! Remote Control bridge — REPL (env-based) and env-less cores.
//!
//! Port of `src/bridge/replBridge.ts` (2,406 lines) and
//! `src/bridge/remoteBridgeCore.ts` (1,008 lines), plus the pure helpers those
//! two files rely on (`bridgeMessaging.ts`, `flushGate.ts`, `workSecret.ts`,
//! `sessionIdCompat.ts`, the error/status half of `bridgeApi.ts`,
//! `pollConfigDefaults.ts`, the config defaults and retry/refresh arithmetic
//! from `envLessBridgeConfig.ts` / `jwtUtils.ts`, and `displayTags.ts`).
//!
//! # What is ported here
//!
//! * Wire shapes: `control_request` / `control_response` / `control_cancel_request`
//!   / `result` frames, including `session_id` stamping and the `initialize`
//!   capability payload.
//! * Request/response correlation: `request_id` parsing, subtype dispatch,
//!   outbound-only rejection, unknown-subtype error, permission-mode verdict.
//! * Message/frame routing: ingress JSON parse, camelCase `requestId`
//!   normalisation, control-vs-SDK discrimination, echo/re-delivery dedup,
//!   user-message forwarding, title-text extraction.
//! * Dedup and ordering primitives: [`BoundedUuidSet`], [`FlushGate`],
//!   initial-history capping, trailing-user `running` promotion.
//! * Handle operations: `writeMessages`, `writeSdkMessages`,
//!   `sendControlRequest`, `sendControlResponse`, `sendControlCancelRequest`,
//!   `sendResult`, `getSSESequenceNum`, with the env-based vs env-less
//!   behavioural differences preserved (the env-less core drops control
//!   traffic during 401 recovery and reports CCR worker state; the env-based
//!   core does neither).
//! * Lifecycle decision logic: [`classify_transport_close`],
//!   [`PollErrorBudget`], [`EnvironmentRecreationCounter`],
//!   [`classify_poll_error`], fatal-poll state text, connect causes,
//!   archive telemetry status, retry/backoff arithmetic, token-refresh timing.
//! * Session/URL/secret plumbing: `toCompatSessionId`, `toInfraSessionId`,
//!   `sameSessionId`, `buildSdkUrl`, `buildCCRv2SdkUrl`, `validateBridgeId`,
//!   `decodeWorkSecret`, JWT `exp` decoding, poll interval defaults.
//! * `BridgeFatalError` plus the verbatim `handleErrorStatus` texts for
//!   401/403/404/410/429/other, expiry-type detection, suppressible-403.
//!
//! # Transport construction and remaining seams
//!
//! Both transport adapters now live in this module: [`WsPostTransport`]
//! (`createV1ReplTransport`, `HybridTransport`'s WS-read/POST-write surface) and
//! [`CcrSseTransport`] (`createV2ReplTransport`, `SSETransport` reads + `CCRClient`
//! writes, including the `registerWorker` epoch fallback and the 4090/4091/
//! 4092 close codes). [`ProductionTransportFactory`] selects between them.
//!
//! The remaining seams are the surrounding async orchestration: live OAuth /
//! HTTP clients (`createCodeSession`, `fetchRemoteCredentials`,
//! register/poll/ack/stop/deregister/archive/reconnect/heartbeat) and the
//! top-level await ordering between init and transport construction. Those are
//! expressed as injected dependencies:
//!
//! * [`ReplBridgeTransport`] — the exact surface `replBridge.ts:23-70` consumes.
//! * [`ToSdkMessages`] — the injected `Message[] → SDKMessage[]` conversion.
//! * [`ServerControlHandlers`] — the `onInterrupt`/`onSetModel`/
//!   `onSetMaxThinkingTokens`/`onSetPermissionMode` callbacks.
//! * [`BridgeHandle`] — the returned handle's operations with their ordering.
//! * Lifecycle helpers ([`PollErrorBudget`], [`classify_transport_close`], …)
//!   that the poll-loop and transport-callback driver calls.
//!
//! [`init_bridge_core`] / [`init_env_less_bridge_core`] are ported as blocking
//! drivers over those seams. `main.rs` starts the bridge-init decision but does
//! not yet pair an eligible outcome with these drivers, and the production
//! `BRIDGE_MODE` gate is statically false in this build; see the lane note. No
//! behaviour below invents a wire field: every object shape is copied from the
//! TypeScript above.
//!
//! # Deliberate, documented divergences
//!
//! * JSON parse error text comes from `serde_json`; JavaScript's V8 message
//!   text differs (e.g. `Unexpected token`). Both are logged-only, never sent.
//! * `BoundedUuidSet` with capacity 0 degrades to an unbounded set. Legacy's
//!   `writeIdx = (0 + 1) % 0` is `NaN`; the config floors capacity at 100, so
//!   this branch is unreachable in production.
//! * `Math.random()` jitter is a parameter ([`retry_delay_ms`]) so tests are
//!   deterministic; [`retry_delay_ms_random`] supplies randomness when needed.

// The drivers and both transport adapters are implemented and tested; the
// remaining gap is the `main.rs` pairing for an eligible bridge outcome (the
// production `BRIDGE_MODE` gate is statically false in this build).

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Map, Value, json};

use crate::ccr_client::{
    CcrClient, CcrClientOptions, CcrClock, CcrFatalKind, CcrHttp, ReqwestHttp, StaticEnvironment,
    SystemClock,
};
use crate::remote_transport::{SseConfig, SseTransport, session_ingress_auth_headers};
use crate::structured_io::{DeliveryStatus, IoTransport};

// ─── Constants ──────────────────────────────────────────────────────────────

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// `src/bridge/types.ts:5-6` — verbatim.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BRIDGE_LOGIN_INSTRUCTION: &str = "Remote Control is only available with claude.ai subscriptions. Please use `/login` to sign in with your claude.ai account.";

/// `src/bridge/bridgeApi.ts:38`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BETA_HEADER: &str = "environments-2025-11-01";

/// `src/bridge/replBridge.ts:244-246`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POLL_ERROR_INITIAL_DELAY_MS: u64 = 2_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POLL_ERROR_MAX_DELAY_MS: u64 = 60_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POLL_ERROR_GIVE_UP_MS: u64 = 15 * 60 * 1000;

/// `src/bridge/replBridge.ts:583`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_ENVIRONMENT_RECREATIONS: u32 = 3;

/// `src/bridge/bridgePointer.ts:40`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BRIDGE_POINTER_TTL_MS: u64 = 4 * 60 * 60 * 1000;

/// `src/bridge/flushGate.ts` has no constants; `bridgeMessaging.ts:231` does.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OUTBOUND_ONLY_ERROR: &str =
    "This session is outbound-only. Enable Remote Control locally to allow inbound control.";

/// `src/bridge/replBridge.ts:2000` — the "session ended normally" close code.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CLEAN_CLOSE_CODE: i64 = 1000;

// ─── Poll configuration (`pollConfigDefaults.ts`) ───────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollIntervalConfig {
    pub poll_interval_ms_not_at_capacity: u64,
    pub poll_interval_ms_at_capacity: u64,
    pub non_exclusive_heartbeat_interval_ms: u64,
    pub multisession_poll_interval_ms_not_at_capacity: u64,
    pub multisession_poll_interval_ms_partial_capacity: u64,
    pub multisession_poll_interval_ms_at_capacity: u64,
    pub reclaim_older_than_ms: u64,
    pub session_keepalive_interval_v2_ms: u64,
}

impl Default for PollIntervalConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms_not_at_capacity: 2_000,
            poll_interval_ms_at_capacity: 600_000,
            // 0 = disabled. See pollConfigDefaults.ts:61-65.
            non_exclusive_heartbeat_interval_ms: 0,
            multisession_poll_interval_ms_not_at_capacity: 2_000,
            multisession_poll_interval_ms_partial_capacity: 2_000,
            multisession_poll_interval_ms_at_capacity: 600_000,
            reclaim_older_than_ms: 5_000,
            session_keepalive_interval_v2_ms: 120_000,
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PollIntervalConfig {
    /// `pollConfigDefaults.ts:55-82` — `DEFAULT_POLL_CONFIG`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn defaults() -> Self {
        Self::default()
    }

    /// `replBridge.ts:1534-1535`, `:2008`, `:2375` — the keepalive/heartbeat
    /// gate is `> 0`.
    pub fn heartbeat_enabled(&self) -> bool {
        self.non_exclusive_heartbeat_interval_ms > 0
    }
}

// ─── Env-less config (`envLessBridgeConfig.ts`) ─────────────────────────────

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvLessBridgeConfig {
    pub init_retry_max_attempts: u32,
    pub init_retry_base_delay_ms: f64,
    pub init_retry_jitter_fraction: f64,
    pub init_retry_max_delay_ms: f64,
    pub http_timeout_ms: u64,
    pub uuid_dedup_buffer_size: usize,
    pub heartbeat_interval_ms: u64,
    pub heartbeat_jitter_fraction: f64,
    pub token_refresh_buffer_ms: f64,
    pub teardown_archive_timeout_ms: u64,
    pub connect_timeout_ms: u64,
    pub min_version: String,
    pub should_show_app_upgrade_message: bool,
}

impl Default for EnvLessBridgeConfig {
    fn default() -> Self {
        Self {
            init_retry_max_attempts: 3,
            init_retry_base_delay_ms: 500.0,
            init_retry_jitter_fraction: 0.25,
            init_retry_max_delay_ms: 4_000.0,
            http_timeout_ms: 10_000,
            uuid_dedup_buffer_size: 2_000,
            heartbeat_interval_ms: 20_000,
            heartbeat_jitter_fraction: 0.1,
            token_refresh_buffer_ms: 300_000.0,
            teardown_archive_timeout_ms: 1_500,
            connect_timeout_ms: 15_000,
            min_version: "0.0.0".to_string(),
            should_show_app_upgrade_message: false,
        }
    }
}

impl EnvLessBridgeConfig {
    /// `envLessBridgeConfig.ts:44-58` — `DEFAULT_ENV_LESS_BRIDGE_CONFIG`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn defaults() -> Self {
        Self::default()
    }
}

// ─── State and cause enums (`replBridge.ts:83`, `remoteBridgeCore.ts:79`) ───

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum BridgeState {
    Ready,
    Connected,
    Reconnecting,
    Failed,
}

impl BridgeState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            BridgeState::Ready => "ready",
            BridgeState::Connected => "connected",
            BridgeState::Reconnecting => "reconnecting",
            BridgeState::Failed => "failed",
        }
    }
}

/// `remoteBridgeCore.ts:79` — telemetry discriminator for `ws_connected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ConnectCause {
    Initial,
    ProactiveRefresh,
    Auth401Recovery,
}

impl ConnectCause {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            ConnectCause::Initial => "initial",
            ConnectCause::ProactiveRefresh => "proactive_refresh",
            ConnectCause::Auth401Recovery => "auth_401_recovery",
        }
    }
}

/// `SessionState` as consumed by `CCRClient.reportState` (`replBridgeTransport.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SessionState {
    Idle,
    Running,
    RequiresAction,
}

impl SessionState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            SessionState::Idle => "idle",
            SessionState::Running => "running",
            SessionState::RequiresAction => "requires_action",
        }
    }
}

// ─── Errors (`bridgeApi.ts:55-66`, `:454-500`) ──────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeFatalError {
    pub message: String,
    pub status: u16,
    pub error_type: Option<String>,
}

impl BridgeFatalError {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(message: impl Into<String>, status: u16, error_type: Option<String>) -> Self {
        Self {
            message: message.into(),
            status,
            error_type,
        }
    }
}

impl fmt::Display for BridgeFatalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BridgeFatalError {}

/// The two error classes `bridgeApi.ts` produces: fatal (no retry) and
/// retryable (`Error`, e.g. 429 or a 5xx). `BridgeError::Other` is the
/// transport/`throw new Error` class.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum BridgeError {
    Fatal(BridgeFatalError),
    Other(String),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BridgeError {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn other(msg: impl Into<String>) -> Self {
        BridgeError::Other(msg.into())
    }

    pub fn message(&self) -> &str {
        match self {
            BridgeError::Fatal(e) => &e.message,
            BridgeError::Other(m) => m,
        }
    }

    pub fn is_fatal(&self) -> bool {
        matches!(self, BridgeError::Fatal(_))
    }
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for BridgeError {}

/// `bridgeApi.ts:526-539`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_error_type_from_data(data: &Value) -> Option<String> {
    let err = data.get("error")?;
    err.get("type")?.as_str().map(str::to_string)
}

/// `debugUtils.ts:106-121`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_error_detail(data: &Value) -> Option<String> {
    if !data.is_object() && !data.is_array() {
        return None;
    }
    if let Some(msg) = data.get("message").and_then(Value::as_str) {
        return Some(msg.to_string());
    }
    data.get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// `bridgeApi.ts:502-508`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_expired_error_type(error_type: Option<&str>) -> bool {
    match error_type {
        None => false,
        Some(t) => t.contains("expired") || t.contains("lifetime"),
    }
}

/// `bridgeApi.ts:516-524`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_suppressible_403(err: &BridgeFatalError) -> bool {
    if err.status != 403 {
        return false;
    }
    err.message.contains("external_poll_sessions") || err.message.contains("environments:manage")
}

/// `bridgeApi.ts:454-500` — `handleErrorStatus`, verbatim texts.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn handle_error_status(status: u16, data: &Value, context: &str) -> Result<(), BridgeError> {
    if status == 200 || status == 204 {
        return Ok(());
    }
    let detail = extract_error_detail(data);
    let error_type = extract_error_type_from_data(data);
    let detail_suffix = detail
        .as_deref()
        .filter(|d| !d.is_empty())
        .map_or_else(String::new, |d| format!(": {d}"));
    match status {
        401 => Err(BridgeError::Fatal(BridgeFatalError::new(
            format!(
                "{context}: Authentication failed (401){detail_suffix}. {BRIDGE_LOGIN_INSTRUCTION}"
            ),
            401,
            error_type,
        ))),
        403 => {
            if is_expired_error_type(error_type.as_deref()) {
                Err(BridgeError::Fatal(BridgeFatalError::new(
                    "Remote Control session has expired. Please restart with `claude remote-control` or /remote-control.",
                    403,
                    error_type,
                )))
            } else {
                Err(BridgeError::Fatal(BridgeFatalError::new(
                    format!(
                        "{context}: Access denied (403){detail_suffix}. Check your organization permissions."
                    ),
                    403,
                    error_type,
                )))
            }
        }
        404 => Err(BridgeError::Fatal(BridgeFatalError::new(
            detail.unwrap_or_else(|| {
                format!(
                    "{context}: Not found (404). Remote Control may not be available for this organization."
                )
            }),
            404,
            error_type,
        ))),
        410 => Err(BridgeError::Fatal(BridgeFatalError::new(
            detail.unwrap_or_else(|| {
                "Remote Control session has expired. Please restart with `claude remote-control` or /remote-control.".to_string()
            }),
            410,
            Some(error_type.unwrap_or_else(|| "environment_expired".to_string())),
        ))),
        429 => Err(BridgeError::Other(format!(
            "{context}: Rate limited (429). Polling too frequently."
        ))),
        _ => Err(BridgeError::Other(format!(
            "{context}: Failed with status {status}{detail_suffix}"
        ))),
    }
}

// ─── Session ID / URL helpers (`sessionIdCompat.ts`, `workSecret.ts`) ───────

/// `sessionIdCompat.ts:38-42` with the default shim state (active). Callers
/// that need the kill switch should use [`to_compat_session_id_with_gate`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_compat_session_id(id: &str) -> String {
    to_compat_session_id_with_gate(id, true)
}

/// `sessionIdCompat.ts:38-42`. `shim_enabled == false` returns `id` unchanged.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_compat_session_id_with_gate(id: &str, shim_enabled: bool) -> String {
    if !id.starts_with("cse_") {
        return id.to_string();
    }
    if !shim_enabled {
        return id.to_string();
    }
    format!("session_{}", &id["cse_".len()..])
}

/// `sessionIdCompat.ts:54-57`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_infra_session_id(id: &str) -> String {
    if !id.starts_with("session_") {
        return id.to_string();
    }
    format!("cse_{}", &id["session_".len()..])
}

/// `workSecret.ts:62-73`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn same_session_id(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let body = session_body;
    let ab = body(a);
    let bb = body(b);
    ab.len() >= 4 && ab == bb
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn session_body(s: &str) -> &str {
    match s.rfind('_') {
        Some(idx) => &s[idx + 1..],
        None => s,
    }
}

/// `workSecret.ts:41-48`.
pub fn build_sdk_url(api_base_url: &str, session_id: &str) -> String {
    let is_localhost = api_base_url.contains("localhost") || api_base_url.contains("127.0.0.1");
    let protocol = if is_localhost { "ws" } else { "wss" };
    let version = if is_localhost { "v2" } else { "v1" };
    let without_scheme = api_base_url
        .strip_prefix("https://")
        .or_else(|| api_base_url.strip_prefix("http://"))
        .unwrap_or(api_base_url);
    let host = without_scheme.trim_end_matches('/');
    format!("{protocol}://{host}/{version}/session_ingress/ws/{session_id}")
}

/// `workSecret.ts:81-87`.
pub fn build_ccr_v2_sdk_url(api_base_url: &str, session_id: &str) -> String {
    let base = api_base_url.trim_end_matches('/');
    format!("{base}/v1/code/sessions/{session_id}")
}

/// `bridgeApi.ts:41`, `:48-53`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn validate_bridge_id<'a>(id: &'a str, label: &str) -> Result<&'a str, String> {
    let safe = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !safe {
        return Err(format!("Invalid {label}: contains unsafe characters"));
    }
    Ok(id)
}

// ─── Work secret (`workSecret.ts:6-32`) ─────────────────────────────────────

#[derive(Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct WorkSecret {
    pub version: i64,
    pub session_ingress_token: String,
    pub api_base_url: String,
    /// `secret.use_code_sessions === true`; any other value is `false`.
    pub use_code_sessions: bool,
    /// Remaining secret fields (`sources`, `auth`, `claude_code_args`, …) are
    /// carried through untouched; this port never reads them.
    pub extra: Map<String, Value>,
}

impl std::fmt::Debug for WorkSecret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkSecret")
            .field("version", &self.version)
            .field("session_ingress_token", &"<redacted>")
            .field("api_base_url", &redact_url_for_log(&self.api_base_url))
            .field("use_code_sessions", &self.use_code_sessions)
            .field("extra", &"<redacted>")
            .finish()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn redact_url_for_log(url: &str) -> String {
    reqwest::Url::parse(url).ok().map_or_else(
        || {
            url.split(['?', '#'])
                .next()
                .filter(|head| !head.is_empty())
                .unwrap_or("<redacted-url>")
                .to_owned()
        },
        |mut parsed| {
            parsed.set_query(None);
            parsed.to_string()
        },
    )
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let engines = [
        base64::engine::general_purpose::URL_SAFE_NO_PAD,
        base64::engine::general_purpose::URL_SAFE,
    ];
    for engine in engines {
        if let Ok(bytes) = engine.decode(input) {
            return Some(bytes);
        }
    }
    None
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_display(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(js_display).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `workSecret.ts:6-32`. Errors are the thrown `Error` messages; callers log
/// them as `Failed to decode work secret: {errorMessage}`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn decode_work_secret(secret: &str) -> Result<WorkSecret, String> {
    let bytes = decode_base64url(secret).ok_or_else(|| "Invalid base64url payload".to_string())?;
    let text = String::from_utf8_lossy(&bytes);
    let parsed: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;

    // `parsed.version !== 1` — numeric equality (1 and 1.0 both pass, as in JS).
    let version_ok = parsed
        .get("version")
        .and_then(Value::as_f64)
        .is_some_and(|v| v.total_cmp(&1.0).is_eq());
    if !parsed.is_object() || !version_ok {
        let shown = match parsed.get("version") {
            Some(v) => js_display(v),
            None => "unknown".to_string(),
        };
        return Err(format!("Unsupported work secret version: {shown}"));
    }

    let token = parsed.get("session_ingress_token");
    match token {
        Some(Value::String(s)) if !s.is_empty() => {}
        _ => return Err("Invalid work secret: missing or empty session_ingress_token".to_string()),
    }
    let api_base_url = match parsed.get("api_base_url") {
        Some(Value::String(s)) => s.clone(),
        _ => return Err("Invalid work secret: missing api_base_url".to_string()),
    };

    let mut extra = parsed.as_object().cloned().unwrap_or_default();
    extra.remove("session_ingress_token");
    extra.remove("api_base_url");
    extra.remove("use_code_sessions");

    Ok(WorkSecret {
        version: 1,
        session_ingress_token: token
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        api_base_url,
        use_code_sessions: parsed.get("use_code_sessions") == Some(&Value::Bool(true)),
        extra,
    })
}

// ─── Display tags (`displayTags.ts:15`, `:37-39`) ───────────────────────────

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_tag_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Match `<([a-z][\w-]*)(?:\s[^>]*)?>` at `start`; returns `(tag_name, open_end)`.
/// `\w` in JavaScript is `[A-Za-z0-9_]`; `[\w-]` additionally allows `-`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn match_open_tag(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let mut i = start + 1;
    let first = *bytes.get(i)?;
    if !first.is_ascii_lowercase() {
        return None;
    }
    let name_start = i;
    while i < bytes.len() && is_tag_char(bytes[i] as char) {
        i += 1;
    }
    let name = &text[name_start..i];
    // Optional attribute segment: `\s[^>]*` (forbids a `>` inside attributes).
    if i < bytes.len() {
        let ch = text[i..].chars().next().unwrap_or('\u{fffd}');
        if ch.is_whitespace() {
            i += ch.len_utf8();
            while i < bytes.len() && bytes[i] != b'>' {
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
        }
    }
    if bytes.get(i) != Some(&b'>') {
        return None;
    }
    Some((name.to_string(), i + 1))
}

/// Find `</name>` at or after `from`; returns end index (after `>`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn find_close_tag(text: &str, name: &str, from: usize) -> Option<usize> {
    let needle = format!("</{name}>");
    text[from..]
        .find(&needle)
        .map(|rel| from + rel + needle.len())
}

/// `displayTags.ts:37-39` — `stripDisplayTagsAllowEmpty`. JavaScript's regex
/// uses a backreference, which Rust's `regex` cannot express, so this is a
/// hand-written left-to-right equivalent: at each `<`, try an open tag
/// (lowercase name, optional attributes), then the FIRST matching close tag
/// for that name; if either is absent, copy the byte and continue.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn strip_display_tags_allow_empty(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some((name, open_end)) = match_open_tag(text, i)
            && let Some(close_end) = find_close_tag(text, &name, open_end)
        {
            // The trailing `\n?` is consumed with the block.
            let mut next = close_end;
            if bytes.get(next) == Some(&b'\n') {
                next += 1;
            }
            i = next;
            continue;
        }
        // Copy one UTF-8 scalar, not one byte, so multibyte text survives.
        let ch = text[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out.trim().to_string()
}

// ─── Message helpers (`bridgeMessaging.ts`) ─────────────────────────────────

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_field_truthy(value: &Value, key: &str) -> bool {
    match value.get(key) {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_) | Value::Bool(true)) => true,
    }
}

/// `bridgeMessaging.ts:77-88`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_eligible_bridge_message(m: &Value) -> bool {
    let typ = m.get("type").and_then(Value::as_str).unwrap_or_default();
    if (typ == "user" || typ == "assistant") && js_field_truthy(m, "isVirtual") {
        return false;
    }
    typ == "user"
        || typ == "assistant"
        || (typ == "system" && m.get("subtype").and_then(Value::as_str) == Some("local_command"))
}

/// `bridgeMessaging.ts:103-122`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_title_text(m: &Value) -> Option<String> {
    if m.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    if js_field_truthy(m, "isMeta")
        || js_field_truthy(m, "toolUseResult")
        || js_field_truthy(m, "isCompactSummary")
    {
        return None;
    }
    if let Some(origin) = m.get("origin")
        && origin.get("kind").and_then(Value::as_str) != Some("human")
    {
        return None;
    }
    let content = m
        .get("message")
        .and_then(|message| message.get("content"))?;
    let raw = if let Some(s) = content.as_str() {
        Some(s.to_string())
    } else if let Some(blocks) = content.as_array() {
        blocks
            .iter()
            .find(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|block| block.get("text").and_then(Value::as_str))
            .map(str::to_string)
    } else {
        None
    }?;
    if raw.is_empty() {
        return None;
    }
    let clean = strip_display_tags_allow_empty(&raw);
    if clean.is_empty() { None } else { Some(clean) }
}

/// `bridgeMessaging.ts:36-43`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_sdk_message(value: &Value) -> bool {
    value.get("type").is_some_and(Value::is_string)
}

/// `bridgeMessaging.ts:46-56`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_sdk_control_response(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("control_response")
        && value.get("response").is_some()
}

/// `bridgeMessaging.ts:59-70`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_sdk_control_request(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("control_request")
        && value.get("request_id").is_some()
        && value.get("request").is_some()
}

/// `controlMessageCompat.ts:13-32` — camelCase `requestId` → `snake_case`
/// `request_id`; `snake_case` wins when both are present. Mutates in place.
pub fn normalize_control_message_keys(value: &mut Value) {
    let Some(record) = value.as_object_mut() else {
        return;
    };
    if record.contains_key("requestId")
        && !record.contains_key("request_id")
        && let Some(v) = record.remove("requestId")
    {
        record.insert("request_id".to_string(), v);
    }
    if let Some(response) = record.get_mut("response").and_then(Value::as_object_mut)
        && response.contains_key("requestId")
        && !response.contains_key("request_id")
        && let Some(v) = response.remove("requestId")
    {
        response.insert("request_id".to_string(), v);
    }
}

/// Result of routing one ingress frame. The TypeScript helper performs the
/// side effects; this port returns the action so the driver owns logging,
/// callbacks and transport writes.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum IngressAction {
    /// Forward to `onInboundMessage`; the UUID (if any) was added to the
    /// inbound dedup set.
    UserMessage(Value),
    /// Forward to `onPermissionResponse`.
    PermissionResponse(Value),
    /// Forward to `onControlRequest`.
    ControlRequest(Value),
    /// Echo of a message we posted (`recentPostedUUIDs`).
    IgnoredEcho { typ: String, uuid: String },
    /// Already-forwarded inbound prompt (`recentInboundUUIDs`).
    IgnoredRedelivered { typ: String, uuid: String },
    /// A non-user SDK message; logged and dropped.
    IgnoredNonUser { typ: String },
    /// Parsed JSON that is neither control nor SDK message.
    IgnoredUnknown,
    /// JSON parse failure. The caller logs
    /// `[bridge:repl] Failed to parse ingress message: {message}`.
    ParseError(String),
}

/// `bridgeMessaging.ts:132-208`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn handle_ingress_message(
    data: &str,
    recent_posted_uuids: &mut BoundedUuidSet,
    recent_inbound_uuids: &mut BoundedUuidSet,
) -> IngressAction {
    let mut parsed: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(e) => return IngressAction::ParseError(e.to_string()),
    };
    normalize_control_message_keys(&mut parsed);

    if is_sdk_control_response(&parsed) {
        return IngressAction::PermissionResponse(parsed);
    }
    if is_sdk_control_request(&parsed) {
        return IngressAction::ControlRequest(parsed);
    }
    if !is_sdk_message(&parsed) {
        return IngressAction::IgnoredUnknown;
    }

    let typ = parsed
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let uuid = parsed
        .get("uuid")
        .and_then(Value::as_str)
        .map(str::to_string);

    if let Some(uuid) = &uuid {
        if recent_posted_uuids.contains(uuid) {
            return IngressAction::IgnoredEcho {
                typ,
                uuid: uuid.clone(),
            };
        }
        if recent_inbound_uuids.contains(uuid) {
            return IngressAction::IgnoredRedelivered {
                typ,
                uuid: uuid.clone(),
            };
        }
    }

    if typ == "user" {
        if let Some(uuid) = &uuid {
            recent_inbound_uuids.add(uuid);
        }
        IngressAction::UserMessage(parsed)
    } else {
        IngressAction::IgnoredNonUser { typ }
    }
}

// ─── Server control requests (`bridgeMessaging.ts:212-391`) ─────────────────

/// The `onInterrupt`/`onSetModel`/`onSetMaxThinkingTokens`/`onSetPermissionMode`
/// callbacks, as a trait so the caller owns the policy state.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait ServerControlHandlers {
    fn on_interrupt(&mut self) {}
    fn on_set_model(&mut self, _model: Option<String>) {}
    fn on_set_max_thinking_tokens(&mut self, _max_tokens: Option<i64>) {}

    /// `Ok(())` = success verdict; `Err(text)` = error `control_response`.
    /// `None` = callback not registered (legacy replies with the
    /// "`set_permission_mode` is not supported in this context" error).
    fn on_set_permission_mode(&mut self, _mode: &str) -> Option<Result<(), String>> {
        None
    }
}

/// Default no-op handler set.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct NoopControlHandlers;

impl ServerControlHandlers for NoopControlHandlers {}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ControlRequestContext<'a> {
    pub session_id: &'a str,
    pub transport_configured: bool,
    pub outbound_only: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn control_success(request_id: &Value) -> Value {
    json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": request_id.clone() }
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn control_success_with_body(request_id: &Value, body: &Value) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id.clone(),
            "response": body
        }
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn control_error(request_id: &Value, error: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "error",
            "request_id": request_id.clone(),
            "error": error
        }
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn stamp_session_id(frame: Value, session_id: &str) -> Value {
    let mut frame = frame;
    if let Some(obj) = frame.as_object_mut() {
        obj.insert("session_id".to_string(), json!(session_id));
    }
    frame
}

/// `bridgeMessaging.ts:243-391`.
///
/// Returns `None` when there is no transport to reply on (legacy logs
/// "Cannot respond to `control_request`: transport not configured" and drops).
/// Otherwise returns the full `control_response` frame, already stamped with
/// `session_id`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn handle_server_control_request(
    request: &Value,
    ctx: &ControlRequestContext<'_>,
    handlers: &mut dyn ServerControlHandlers,
) -> Option<Value> {
    if !ctx.transport_configured {
        return None;
    }
    let request_id = request.get("request_id").cloned().unwrap_or(Value::Null);
    let inner = request.get("request").cloned().unwrap_or(Value::Null);
    let subtype = inner
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    // Outbound-only: mutable requests are rejected; initialize still succeeds
    // (the server kills the connection otherwise).
    if ctx.outbound_only && subtype != "initialize" {
        return Some(stamp_session_id(
            control_error(&request_id, OUTBOUND_ONLY_ERROR),
            ctx.session_id,
        ));
    }

    let frame = match subtype.as_str() {
        "initialize" => control_success_with_body(
            &request_id,
            &json!({
                "commands": [],
                "output_style": "normal",
                "available_output_styles": ["normal"],
                "models": [],
                "account": {},
                "pid": std::process::id(),
            }),
        ),
        "set_model" => {
            let model = inner
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string);
            handlers.on_set_model(model);
            control_success(&request_id)
        }
        "set_max_thinking_tokens" => {
            let tokens = inner.get("max_thinking_tokens").and_then(Value::as_i64);
            handlers.on_set_max_thinking_tokens(tokens);
            control_success(&request_id)
        }
        "set_permission_mode" => {
            let mode = inner
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match handlers.on_set_permission_mode(mode) {
                Some(Ok(())) => control_success(&request_id),
                Some(Err(err)) => control_error(&request_id, &err),
                None => control_error(
                    &request_id,
                    "set_permission_mode is not supported in this context (onSetPermissionMode callback not registered)",
                ),
            }
        }
        "interrupt" => {
            handlers.on_interrupt();
            control_success(&request_id)
        }
        other => control_error(
            &request_id,
            &format!("REPL bridge does not handle control_request subtype: {other}"),
        ),
    };
    Some(stamp_session_id(frame, ctx.session_id))
}

// ─── Result message (`bridgeMessaging.ts:399-416`) ──────────────────────────

/// A fresh v4 UUID (lowercase, hyphenated). `randomUUID()` in legacy.
pub fn random_uuid_v4() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("random UUID generation failed: {e}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant 10xx
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    ))
}

/// `bridgeMessaging.ts:399-416` with an injected UUID (tests / daemon replay).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn make_result_message_with_uuid(session_id: &str, uuid: &str) -> Value {
    json!({
        "type": "result",
        "subtype": "success",
        "duration_ms": 0,
        "duration_api_ms": 0,
        "is_error": false,
        "num_turns": 0,
        "result": "",
        "stop_reason": null,
        "total_cost_usd": 0,
        "usage": {
            "input_tokens": 0,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "output_tokens": 0,
            "server_tool_use": { "web_search_requests": 0, "web_fetch_requests": 0 },
            "service_tier": "standard",
            "cache_creation": {
                "ephemeral_1h_input_tokens": 0,
                "ephemeral_5m_input_tokens": 0
            },
            "inference_geo": "",
            "iterations": [],
            "speed": "standard"
        },
        "modelUsage": {},
        "permission_denials": [],
        "session_id": session_id,
        "uuid": uuid,
    })
}

/// `bridgeMessaging.ts:399-416`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn make_result_message(session_id: &str) -> Result<Value, String> {
    Ok(make_result_message_with_uuid(
        session_id,
        &random_uuid_v4()?,
    ))
}

// ─── BoundedUUIDSet (`bridgeMessaging.ts:429-461`) ─────────────────────────

/// FIFO-bounded UUID set backed by a ring buffer plus a hash set.
#[derive(Debug, Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BoundedUuidSet {
    capacity: usize,
    ring: Vec<Option<String>>,
    set: HashSet<String>,
    write_idx: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BoundedUuidSet {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            ring: vec![None; capacity],
            set: HashSet::new(),
            write_idx: 0,
        }
    }

    pub fn add(&mut self, uuid: &str) {
        if self.set.contains(uuid) {
            return;
        }
        if self.capacity == 0 {
            // Documented divergence: legacy's modulo-by-zero is NaN. Config
            // floors this at 100, so production never reaches it.
            self.set.insert(uuid.to_string());
            return;
        }
        if let Some(evicted) = self.ring[self.write_idx].take() {
            self.set.remove(&evicted);
        }
        self.ring[self.write_idx] = Some(uuid.to_string());
        self.set.insert(uuid.to_string());
        self.write_idx = (self.write_idx + 1) % self.capacity;
    }

    pub fn contains(&self, uuid: &str) -> bool {
        self.set.contains(uuid)
    }

    pub fn clear(&mut self) {
        self.set.clear();
        self.ring.fill(None);
        self.write_idx = 0;
    }

    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

// ─── FlushGate (`flushGate.ts`) ────────────────────────────────────────────

#[derive(Debug, Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FlushGate<T> {
    active: bool,
    pending: Vec<T>,
}

impl<T> Default for FlushGate<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<T> FlushGate<T> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self {
            active: false,
            pending: Vec::new(),
        }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// `flushGate.ts:29-31`.
    pub fn start(&mut self) {
        self.active = true;
    }

    /// `flushGate.ts:37-40` — ends the flush and drains queued items.
    pub fn end(&mut self) -> Vec<T> {
        self.active = false;
        std::mem::take(&mut self.pending)
    }

    /// `flushGate.ts:46-50` — true when the items were queued.
    pub fn enqueue(&mut self, items: impl IntoIterator<Item = T>) -> bool {
        if !self.active {
            return false;
        }
        self.pending.extend(items);
        true
    }

    /// `flushGate.ts:56-61` — discards queued items, returns the count.
    pub fn drop_all(&mut self) -> usize {
        self.active = false;
        let count = self.pending.len();
        self.pending.clear();
        count
    }

    /// `flushGate.ts:68-70` — clears the active flag without dropping items.
    pub fn deactivate(&mut self) {
        self.active = false;
    }
}

// ─── Retry / backoff arithmetic ────────────────────────────────────────────

/// `remoteBridgeCore.ts:892-913` — `withRetry` delay for the attempt whose
/// failure number is `attempt` (1-based). `jitter_sample` is `Math.random()`
/// in `[0, 1)`. Returns milliseconds (fractional, as legacy sleeps a float).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn retry_delay_ms(cfg: &EnvLessBridgeConfig, attempt: u32, jitter_sample: f64) -> f64 {
    let exponent = attempt.saturating_sub(1) as i32;
    let base = cfg.init_retry_base_delay_ms * 2f64.powi(exponent);
    let sample = jitter_sample.clamp(0.0, 1.0);
    let jitter = base * cfg.init_retry_jitter_fraction * (2.0 * sample - 1.0);
    (base + jitter).min(cfg.init_retry_max_delay_ms)
}

/// `retry_delay_ms` with a real random sample.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn retry_delay_ms_random(cfg: &EnvLessBridgeConfig, attempt: u32) -> Result<f64, String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| format!("random jitter failed: {e}"))?;
    let sample = u64::from_le_bytes(bytes) as f64 / (u64::MAX as f64 + 1.0);
    Ok(retry_delay_ms(cfg, attempt, sample))
}

/// `withRetry` retries while `attempt < max`; the final attempt does not sleep.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_retry(attempt: u32, max_attempts: u32) -> bool {
    attempt < max_attempts
}

/// `replBridge.ts:2366-2370` — exponential poll backoff, 2s → 60s cap.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn poll_backoff_ms(consecutive_errors: u32) -> u64 {
    if consecutive_errors == 0 {
        return 0;
    }
    let shift = (consecutive_errors - 1).min(6);
    POLL_ERROR_INITIAL_DELAY_MS
        .saturating_mul(1u64 << shift)
        .min(POLL_ERROR_MAX_DELAY_MS)
}

// ─── Token refresh timing (`jwtUtils.ts`) ──────────────────────────────────

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TOKEN_REFRESH_BUFFER_MS: f64 = 5.0 * 60.0 * 1000.0;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const FALLBACK_REFRESH_INTERVAL_MS: u64 = 30 * 60 * 1000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_REFRESH_FAILURES: u32 = 3;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const REFRESH_RETRY_DELAY_MS: u64 = 60_000;
/// `jwtUtils.ts:157` — minimum delay for the opaque-JWT path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MIN_REFRESH_DELAY_MS: f64 = 30_000.0;

/// `jwtUtils.ts:147-163` — `scheduleFromExpiresIn` delay.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn refresh_delay_from_expires_in(expires_in_seconds: f64, buffer_ms: f64) -> f64 {
    (expires_in_seconds * 1000.0 - buffer_ms).max(MIN_REFRESH_DELAY_MS)
}

/// `jwtUtils.ts:124-126` — delay from a decoded `exp` claim. May be ≤ 0,
/// which legacy treats as "refresh immediately".
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn refresh_delay_from_expiry(exp_seconds: f64, now_ms: f64, buffer_ms: f64) -> f64 {
    exp_seconds * 1000.0 - now_ms - buffer_ms
}

/// `jwtUtils.ts:8-13`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_duration(ms: f64) -> String {
    if ms < 60_000.0 {
        return format!("{}s", (ms / 1000.0).round() as i64);
    }
    let minutes = (ms / 60_000.0).floor() as i64;
    let seconds = ((ms % 60_000.0) / 1000.0).round() as i64;
    if seconds > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{minutes}m")
    }
}

/// `jwtUtils.ts:21-32`.
pub fn decode_jwt_payload(token: &str) -> Option<Value> {
    let jwt = token.strip_prefix("sk-ant-si-").unwrap_or(token);
    let parts: Vec<&str> = jwt.split('.').collect();
    if parts.len() != 3 || parts[1].is_empty() {
        return None;
    }
    let bytes = decode_base64url(parts[1])?;
    let text = String::from_utf8_lossy(&bytes);
    serde_json::from_str(&text).ok()
}

/// `jwtUtils.ts:38-49`.
pub fn decode_jwt_expiry(token: &str) -> Option<f64> {
    decode_jwt_payload(token)?
        .get("exp")
        .and_then(Value::as_f64)
}

// ─── Archive telemetry (`remoteBridgeCore.ts:950-1007`) ────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ArchiveStatus {
    Http(u16),
    Timeout,
    Error,
    NoToken,
}

/// `remoteBridgeCore.ts:718-727`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn archive_telemetry_status(status: ArchiveStatus) -> &'static str {
    match status {
        ArchiveStatus::NoToken => "skipped_no_token",
        ArchiveStatus::Timeout | ArchiveStatus::Error => "network_error",
        ArchiveStatus::Http(code) if code >= 500 => "server_5xx",
        ArchiveStatus::Http(code) if code >= 400 => "server_4xx",
        ArchiveStatus::Http(_) => "ok",
    }
}

/// `remoteBridgeCore.ts:739` — `typeof status === 'number' && status < 400`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn archive_ok(status: ArchiveStatus) -> bool {
    matches!(status, ArchiveStatus::Http(code) if code < 400)
}

/// `remoteBridgeCore.ts:740`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn archive_http_status(status: ArchiveStatus) -> Option<u16> {
    match status {
        ArchiveStatus::Http(code) => Some(code),
        _ => None,
    }
}

/// `remoteBridgeCore.ts:741`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn archive_timeout(status: ArchiveStatus) -> bool {
    status == ArchiveStatus::Timeout
}

/// `remoteBridgeCore.ts:742`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn archive_no_token(status: ArchiveStatus) -> bool {
    status == ArchiveStatus::NoToken
}

/// `remoteBridgeCore.ts:1004-1006` — axios `ECONNABORTED` maps to `timeout`,
/// every other thrown error to `error`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn archive_status_for_failure(econnaborted: bool) -> ArchiveStatus {
    if econnaborted {
        ArchiveStatus::Timeout
    } else {
        ArchiveStatus::Error
    }
}

/// `remoteBridgeCore.ts:963-970`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn archive_status_for_token(has_token: bool) -> ArchiveStatus {
    if has_token {
        // Placeholder; the HTTP status replaces this on a successful POST.
        ArchiveStatus::Error
    } else {
        ArchiveStatus::NoToken
    }
}

// ─── Lifecycle classification ──────────────────────────────────────────────

/// JavaScript template interpolation of an optional number: `undefined` for
/// `None` (e.g. `Transport closed (code undefined)`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_optional_number(code: Option<i64>) -> String {
    match code {
        Some(c) => c.to_string(),
        None => "undefined".to_string(),
    }
}

/// `remoteBridgeCore.ts:464`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn transport_closed_message(code: Option<i64>) -> String {
    format!("Transport closed (code {})", js_optional_number(code))
}

/// `replBridge.ts:938-941` — optional close code (`undefined` interpolates).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn connection_lost_message(code: Option<i64>) -> String {
    format!(
        "Remote Control connection lost (code {})",
        js_optional_number(code)
    )
}

/// `remoteBridgeCore.ts:450-465` — env-less `setOnClose`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TransportCloseAction {
    /// `code === 401 && !authRecoveryInFlight` → recover OAuth + rebuild.
    RecoverAuth,
    /// Everything else sets `onStateChange('failed', detail)`.
    Fail(String),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_transport_close(
    code: Option<i64>,
    auth_recovery_in_flight: bool,
) -> TransportCloseAction {
    if code == Some(401) && !auth_recovery_in_flight {
        TransportCloseAction::RecoverAuth
    } else {
        TransportCloseAction::Fail(transport_closed_message(code))
    }
}

/// `replBridge.ts:887-966` — env-based `handleTransportPermanentClose`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PermanentClosePlan {
    /// `code === 1000`: state `failed` / `session ended`, abort poll, teardown.
    SessionEnded,
    /// Any other code: state `reconnecting` with this detail, then
    /// `reconnectEnvironmentWithSession()`.
    EnvironmentReconnect { detail: String },
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_permanent_close(code: Option<i64>) -> PermanentClosePlan {
    match code {
        Some(CLEAN_CLOSE_CODE) => PermanentClosePlan::SessionEnded,
        _ => PermanentClosePlan::EnvironmentReconnect {
            detail: connection_lost_message(code),
        },
    }
}

/// `replBridge.ts:963` — reconnect resolved false.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn reconnect_failed_state() -> (BridgeState, &'static str) {
    (BridgeState::Failed, "reconnection failed")
}

/// `remoteBridgeCore.ts:536` — 401 recovery begins.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn auth_recovery_state() -> (BridgeState, &'static str) {
    (BridgeState::Reconnecting, "JWT expired — refreshing")
}

/// `replBridge.ts:1065-1068`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn heartbeat_fatal_state() -> (BridgeState, &'static str) {
    (
        BridgeState::Reconnecting,
        "Work item lease expired, fetching fresh token",
    )
}

/// `remoteBridgeCore.ts:548`, `:566`, `:585`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn auth_recovery_failure_detail(err: Option<&str>) -> String {
    match err {
        None => "JWT refresh failed: no OAuth token".to_string(),
        Some(e) => format!("JWT refresh failed: {e}"),
    }
}

// ─── Poll error handling (`replBridge.ts:2188-2393`) ───────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PollErrorClass {
    /// 404 with an `onEnvironmentLost` handler installed.
    EnvironmentLost,
    /// 401/403/404/410 (or any `BridgeFatalError`).
    Fatal(BridgeFatalError),
    /// Retryable error (HTTP 5xx, 429, network error).
    Retry,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_poll_error(err: &BridgeError, on_environment_lost: bool) -> PollErrorClass {
    match err {
        BridgeError::Fatal(f) if f.status == 404 && on_environment_lost => {
            PollErrorClass::EnvironmentLost
        }
        BridgeError::Fatal(f) => PollErrorClass::Fatal(f.clone()),
        BridgeError::Other(_) => PollErrorClass::Retry,
    }
}

/// `replBridge.ts:2292-2299` — fatal poll error → state detail (None when the
/// 403 is suppressible and legacy deliberately stays silent).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fatal_poll_state(err: &BridgeFatalError) -> Option<String> {
    if is_suppressible_403(err) {
        return None;
    }
    if is_expired_error_type(err.error_type.as_deref()) {
        Some("session expired · /remote-control to reconnect".to_string())
    } else {
        Some(err.message.clone())
    }
}

/// `replBridge.ts:2306-2370` — one retryable poll error.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PollErrorUpdate {
    /// A gap larger than `2 × POLL_ERROR_MAX_DELAY_MS` was treated as a
    /// system sleep and the budget was reset before counting this error.
    pub sleep_detected: bool,
    /// Time since the previous error, when there was one.
    pub gap_ms: Option<u64>,
    pub consecutive_errors: u32,
    pub elapsed_ms: u64,
    /// `consecutiveErrors === 1` — emit `reconnecting` exactly once.
    pub transition_reconnecting: bool,
    pub backoff_ms: u64,
    /// `elapsed >= POLL_ERROR_GIVE_UP_MS` — emit `failed` / `connection to
    /// server lost` and break.
    pub give_up: bool,
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PollErrorBudget {
    consecutive_errors: u32,
    first_error_ms: Option<u64>,
    last_error_ms: Option<u64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PollErrorBudget {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn consecutive_errors(&self) -> u32 {
        self.consecutive_errors
    }

    /// `replBridge.ts:1960-1969` — returns true when a recovery should emit
    /// `onStateChange('ready')`.
    pub fn on_success(&mut self) -> bool {
        let recovered = self.consecutive_errors > 0;
        self.consecutive_errors = 0;
        self.first_error_ms = None;
        self.last_error_ms = None;
        recovered
    }

    pub fn on_error(&mut self, now_ms: u64) -> PollErrorUpdate {
        let gap_ms = self.last_error_ms.map(|last| now_ms.saturating_sub(last));
        let sleep_detected = gap_ms.is_some_and(|gap| gap > POLL_ERROR_MAX_DELAY_MS * 2);
        if sleep_detected {
            self.consecutive_errors = 0;
            self.first_error_ms = None;
        }
        self.last_error_ms = Some(now_ms);
        self.consecutive_errors += 1;
        let first = *self.first_error_ms.get_or_insert(now_ms);
        let elapsed_ms = now_ms.saturating_sub(first);
        PollErrorUpdate {
            sleep_detected,
            gap_ms,
            consecutive_errors: self.consecutive_errors,
            elapsed_ms,
            transition_reconnecting: self.consecutive_errors == 1,
            backoff_ms: poll_backoff_ms(self.consecutive_errors),
            give_up: elapsed_ms >= POLL_ERROR_GIVE_UP_MS,
        }
    }
}

/// `replBridge.ts:583`, `:617-632`, `:2219-2237` — shared 3-attempt limit.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvironmentRecreationCounter {
    count: u32,
    max: u32,
}

impl Default for EnvironmentRecreationCounter {
    fn default() -> Self {
        Self::new(MAX_ENVIRONMENT_RECREATIONS)
    }
}

impl EnvironmentRecreationCounter {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(max: u32) -> Self {
        Self { count: 0, max }
    }

    /// Increments first, then checks — the 4th attempt (with max 3) fails,
    /// matching `if (environmentRecreations > MAX_ENVIRONMENT_RECREATIONS)`.
    pub fn attempt(&mut self) -> bool {
        self.count += 1;
        self.count <= self.max
    }

    pub fn reset(&mut self) {
        self.count = 0;
    }

    pub fn count(&self) -> u32 {
        self.count
    }
}

// ─── Initial history selection (`replBridge.ts:1248-1271`, `:629-655`) ─────

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct InitialFlush {
    pub eligible_count: usize,
    pub messages: Vec<Value>,
    pub was_capped: bool,
}

/// Eligible history, optionally excluding previously-flushed UUIDs (env-based
/// only), then capped to the most recent `cap` messages (`cap <= 0` disables).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn select_initial_flush(
    messages: &[Value],
    cap: usize,
    previously_flushed: Option<&HashSet<String>>,
) -> InitialFlush {
    let eligible: Vec<Value> = messages
        .iter()
        .filter(|m| {
            is_eligible_bridge_message(m)
                && match (m.get("uuid").and_then(Value::as_str), previously_flushed) {
                    (Some(uuid), Some(set)) => !set.contains(uuid),
                    _ => true,
                }
        })
        .cloned()
        .collect();
    let eligible_count = eligible.len();
    let was_capped = cap > 0 && eligible_count > cap;
    let messages = if was_capped {
        eligible[eligible_count - cap..].to_vec()
    } else {
        eligible
    };
    InitialFlush {
        eligible_count,
        messages,
        was_capped,
    }
}

/// `replBridge.ts:651` / `remoteBridgeCore.ts:651` — trailing eligible message
/// is a user turn → promote CCR state to `running`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn trailing_is_user(eligible: &[Value]) -> bool {
    eligible
        .last()
        .and_then(|m| m.get("type"))
        .and_then(Value::as_str)
        == Some("user")
}

/// Deep-copies a value and overwrites `session_id` (object spread semantics).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn with_session_id(value: &Value, session_id: &str) -> Value {
    match value {
        Value::Object(map) => {
            let mut map = map.clone();
            map.insert("session_id".to_string(), json!(session_id));
            Value::Object(map)
        }
        _ => json!({ "session_id": session_id }),
    }
}

/// `SDKMessage[]` → transport events with `session_id` stamped.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_events(sdk_messages: &[Value], session_id: &str) -> Vec<Value> {
    sdk_messages
        .iter()
        .map(|m| with_session_id(m, session_id))
        .collect()
}

// ─── Transport seam (`replBridgeTransport.ts:23-70`) ───────────────────────

/// Exactly the surface `replBridge.ts` consumes. An async driver implements
/// this over HybridTransport (v1) or SSETransport + CCRClient (v2).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait ReplBridgeTransport: Send {
    fn write(&mut self, message: Value) -> Result<(), String>;
    fn write_batch(&mut self, messages: Vec<Value>) -> Result<(), String>;
    fn close(&mut self);
    fn is_connected_status(&self) -> bool;
    fn get_state_label(&self) -> String;
    /// Inbound delivery (legacy `setOnData`): the transport invokes the
    /// callback with each read frame's text. The bridge construction sites
    /// install it before `connect()`. Defaulted so test doubles keep
    /// compiling; real transports must honour it.
    fn set_on_data(&mut self, _callback: Box<dyn FnMut(String) + Send>) {}
    /// Legacy `setOnClose`: invoked with the close code when the server
    /// closes the read stream.
    fn set_on_close(&mut self, _callback: Box<dyn FnMut(Option<u16>) + Send>) {}
    /// Legacy `setOnConnect`: invoked once the read stream is established.
    fn set_on_connect(&mut self, _callback: Box<dyn FnMut() + Send>) {}
    /// v1 returns 0 (Session-Ingress WS has no SSE sequence numbers).
    fn get_last_sequence_num(&self) -> u64;
    /// v2 returns 0; v1 counts batches dropped at `maxConsecutiveFailures`.
    fn dropped_batch_count(&self) -> u64 {
        0
    }
    /// PUT /worker state (v2 only; v1 is a no-op).
    fn report_state(&mut self, _state: SessionState) {}
    /// PUT /worker external_metadata (v2 only; v1 is a no-op).
    fn report_metadata(&mut self, _metadata: Map<String, Value>) {}
    /// POST /worker/events/{id}/delivery (v2 only; v1 is a no-op).
    fn report_delivery(&mut self, _event_id: &str, _status: &str) {}
    /// Drain the write queue (v2 only; v1 POSTs are already awaited).
    fn flush(&mut self) -> Result<(), String> {
        Ok(())
    }
    /// Start the read stream. Legacy's `connect()` is fire-and-forget; a real
    /// adapter reports readiness through the driver's `on_transport_connect`
    /// entry point (the callback-wiring seam, see the LANE-NOTE).
    fn connect(&mut self) {}
}

// ─── V2 transport (`replBridgeTransport.ts:119-370`) ───────────────────────

/// Shared state between the adapter and its SSE/timer threads. The legacy
/// closure graph is the same: the SSE callbacks reach the CCR client, and the
/// close path can be entered from the reader.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct CcrShared<H: CcrHttp, C: CcrClock> {
    ccr: Mutex<CcrClient<H, C>>,
    on_close: Arc<Mutex<Option<Box<dyn FnMut(Option<u16>) + Send>>>>,
    on_data: Arc<Mutex<Option<Box<dyn FnMut(String) + Send>>>>,
    on_connect: Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>,
    /// Deferred close codes, in occurrence order. SSE callbacks run inside
    /// `read_line`, the CCR `on_fatal` callback runs inside the CCR client's
    /// lock, and `connect()` runs under the bridge handle's lock, so none of
    /// them may call a user callback directly. The pump thread (or the test
    /// drain helper) invokes them after releasing the lock.
    pending_close: Arc<Mutex<VecDeque<u16>>>,
    /// `onConnect` is queued rather than invoked inside `connect()`, matching
    /// legacy's `.then()` ordering and avoiding the handle-lock re-entry.
    connect_pending: AtomicBool,
    initialized: AtomicBool,
    closed: AtomicBool,
    fatal: Arc<AtomicBool>,
}

impl<H: CcrHttp, C: CcrClock> CcrShared<H, C> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn take_pending_close(&self) -> Option<u16> {
        self.pending_close
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
    }

    fn notify_close(&self, code: Option<u16>) {
        let mut callback = self
            .on_close
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(callback) = callback.as_mut() {
            callback(code);
        }
        let mut slot = self
            .on_close
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = callback;
        }
    }

    fn notify_connect(&self) {
        let mut callback = self
            .on_connect
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(callback) = callback.as_mut() {
            callback();
        }
        let mut slot = self
            .on_connect
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = callback;
        }
    }

    /// `sse.setOnClose` leg: stop CCR, defer `code ?? 4092` to the pumper.
    fn request_sse_close(&self, code: Option<i32>) {
        self.ccr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .close();
        let mapped = code
            .map(|value| value.clamp(0, u16::MAX as i32) as u16)
            .or(Some(4092));
        if let Some(code) = mapped {
            self.pending_close
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(code);
        }
    }

    /// `sse.setOnEvent` leg. Legacy overrides CCR's constructor wiring to ACK
    /// both `received` and `processed` (`replBridgeTransport.ts:249-252`).
    fn handle_sse_event(&self, event: &crate::remote_transport::StreamClientEvent) {
        let mut client = self
            .ccr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        client.report_delivery(&event.event_id, DeliveryStatus::Received);
        client.report_delivery(&event.event_id, DeliveryStatus::Processed);
    }

    fn deliver_pending_close(&self) {
        while let Some(code) = self.take_pending_close() {
            self.notify_close(Some(code));
        }
    }

    fn deliver_callbacks(&self) {
        if self.connect_pending.swap(false, Ordering::SeqCst) {
            self.notify_connect();
        }
        self.deliver_pending_close();
    }
}

/// V2 transport: SSE reads plus CCR v2 writes (`replBridgeTransport.ts:119`).
///
/// The legacy adapter is async; this one keeps the same observable surface over
/// the synchronous [`SseTransport`] and [`CcrClient`]. Two threads replace the
/// legacy timers: one pulls SSE blocks and invokes `onData`, the other drives
/// `run_due_timers`/`pump` so heartbeat, worker state, delivery ACKs and
/// buffered events leave the process without a caller pump.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CcrSseTransport<H: CcrHttp + Send + 'static, C: CcrClock + Send + 'static> {
    shared: Arc<CcrShared<H, C>>,
    sse: Arc<Mutex<SseTransport>>,
    pump_stop: Arc<AtomicBool>,
    read_thread: Option<std::thread::JoinHandle<()>>,
    timer_thread: Option<std::thread::JoinHandle<()>>,
    epoch: i64,
    outbound_only: bool,
    start_pumps: bool,
}

/// `name.replace(/\/$/, '') + '/worker/events/stream'` on the session URL.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sse_stream_url(session_url: &str) -> Result<String, String> {
    let mut url = reqwest::Url::parse(session_url)
        .map_err(|error| format!("Invalid session URL: {error}"))?;
    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(&format!("{path}/worker/events/stream"));
    Ok(url.to_string())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn wall_clock_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<H: CcrHttp + Send + 'static, C: CcrClock + Send + 'static> CcrSseTransport<H, C> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn assemble(opts: V2TransportOptions, http: H, clock: C, epoch: i64) -> Result<Self, String> {
        let sse_url = sse_stream_url(&opts.session_url)?;
        let auth_headers = session_ingress_auth_headers(Some(&opts.ingress_token), None);
        let sse_auth = auth_headers.clone();
        let sse = SseTransport::new(
            SseConfig {
                url: sse_url,
                headers: Vec::new(),
                session_id: Some(opts.session_id.clone()),
                initial_sequence_num: opts.initial_sequence_num.min(i64::MAX as u64) as i64,
                read_timeout_ms: 100,
                ..SseConfig::default()
            },
            Arc::new(move || sse_auth.clone()),
            None,
        );

        let on_close: Arc<Mutex<Option<Box<dyn FnMut(Option<u16>) + Send>>>> =
            Arc::new(Mutex::new(None));
        let on_data: Arc<Mutex<Option<Box<dyn FnMut(String) + Send>>>> = Arc::new(Mutex::new(None));
        let on_connect: Arc<Mutex<Option<Box<dyn FnMut() + Send>>>> = Arc::new(Mutex::new(None));
        let pending_close: Arc<Mutex<VecDeque<u16>>> = Arc::new(Mutex::new(VecDeque::new()));
        let fatal = Arc::new(AtomicBool::new(false));
        let fatal_for_ccr = Arc::clone(&fatal);
        let pending_for_ccr = Arc::clone(&pending_close);
        let options = CcrClientOptions {
            heartbeat_interval_ms: opts.heartbeat_interval_ms,
            heartbeat_jitter_fraction: opts.heartbeat_jitter_fraction,
            on_fatal: Some(Box::new(move |kind| {
                // Runs inside the CCR client's lock: only record. The timer
                // thread drains the pending code after releasing the lock.
                fatal_for_ccr.store(true, Ordering::SeqCst);
                if kind == CcrFatalKind::EpochMismatch {
                    pending_for_ccr
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push_back(4090);
                }
            })),
            id_source: None,
        };
        let env = StaticEnvironment {
            headers: auth_headers,
            token: Some(opts.ingress_token.clone()),
            worker_epoch: None,
            user_agent: None,
        };
        let ccr = CcrClient::new(http, clock, Box::new(env), &opts.session_url, options)
            .map_err(|error| error.to_string())?;

        let shared = Arc::new(CcrShared {
            ccr: Mutex::new(ccr),
            on_close,
            on_data,
            on_connect,
            pending_close,
            connect_pending: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            fatal,
        });

        let event_shared = Arc::clone(&shared);
        let mut sse = sse;
        sse.set_on_event(Box::new(move |event| {
            event_shared.handle_sse_event(event);
        }));
        let close_shared = Arc::clone(&shared);
        sse.set_on_close_with_code(Box::new(move |code| {
            close_shared.request_sse_close(code);
        }));

        Ok(Self {
            shared,
            sse: Arc::new(Mutex::new(sse)),
            pump_stop: Arc::new(AtomicBool::new(false)),
            read_thread: None,
            timer_thread: None,
            epoch,
            outbound_only: opts.outbound_only,
            start_pumps: true,
        })
    }

    pub fn epoch(&self) -> i64 {
        self.epoch
    }

    fn handle_sse_close(&self, code: Option<i32>) {
        self.shared.request_sse_close(code);
        self.shared.deliver_pending_close();
    }

    fn handle_sse_event(&self, event: &crate::remote_transport::StreamClientEvent) {
        self.shared.handle_sse_event(event);
    }

    fn start_pumps(&mut self) {
        if !self.start_pumps {
            return;
        }
        let stop = Arc::clone(&self.pump_stop);
        if !self.outbound_only && self.read_thread.is_none() {
            let sse = Arc::clone(&self.sse);
            let shared = Arc::clone(&self.shared);
            let stop = Arc::clone(&stop);
            self.read_thread = Some(std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let mut guard = sse.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let block = guard.read_line();
                    drop(guard);
                    match block {
                        Ok(Some(block)) => {
                            let mut callback = shared
                                .on_data
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .take();
                            if let Some(callback) = callback.as_mut() {
                                callback(block);
                            }
                            let mut slot = shared
                                .on_data
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if slot.is_none() {
                                *slot = callback;
                            }
                        }
                        Ok(None) => {
                            shared.deliver_pending_close();
                            break;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            shared.deliver_pending_close();
                        }
                        Err(_) => {
                            shared.deliver_pending_close();
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
            }));
        }

        self.start_timer_pump();
    }

    fn start_timer_pump(&mut self) {
        if !self.start_pumps || self.timer_thread.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let stop = Arc::clone(&self.pump_stop);
        self.timer_thread = Some(std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                {
                    let mut client = shared
                        .ccr
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    client.run_due_timers(wall_clock_ms());
                    client.pump();
                }
                shared.deliver_callbacks();
                std::thread::sleep(Duration::from_millis(25));
            }
        }));
    }
}

impl<H: CcrHttp + Send + 'static, C: CcrClock + Send + 'static> ReplBridgeTransport
    for CcrSseTransport<H, C>
{
    fn write(&mut self, message: Value) -> Result<(), String> {
        if self.shared.fatal.load(Ordering::SeqCst) {
            return Err("epoch superseded".to_string());
        }
        if self.shared.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.shared
            .ccr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .write_event(&message)
            .map_err(|error| error.message)
    }

    fn write_batch(&mut self, messages: Vec<Value>) -> Result<(), String> {
        for message in messages {
            if self.shared.fatal.load(Ordering::SeqCst) {
                return Err("epoch superseded".to_string());
            }
            if self.shared.closed.load(Ordering::SeqCst) {
                break;
            }
            self.write(message)?;
        }
        Ok(())
    }

    fn close(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        self.pump_stop.store(true, Ordering::SeqCst);
        // Lock order is SSE then CCR everywhere (SSE callbacks take CCR under
        // the reader's SSE lock); keep it here too.
        self.sse
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .close()
            .ok();
        // The blocking CCR client can hold its lock across an uploader retry
        // backoff. Do not make teardown wait for that timer: the pump thread
        // observes `pump_stop` and exits after the current pump, and dropping
        // the transport releases the client.
        if let Ok(mut ccr) = self.shared.ccr.try_lock() {
            ccr.close();
        }
        for worker in [self.read_thread.take(), self.timer_thread.take()]
            .into_iter()
            .flatten()
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            while !worker.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }

    fn is_connected_status(&self) -> bool {
        self.shared.initialized.load(Ordering::SeqCst)
    }

    fn get_state_label(&self) -> String {
        if self.shared.closed.load(Ordering::SeqCst) {
            return "closed".to_string();
        }
        let sse = self
            .sse
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if sse.is_closed_status() {
            return "closed".to_string();
        }
        if sse.is_connected_status() {
            return if self.shared.initialized.load(Ordering::SeqCst) {
                "connected".to_string()
            } else {
                "init".to_string()
            };
        }
        "connecting".to_string()
    }

    fn set_on_data(&mut self, callback: Box<dyn FnMut(String) + Send>) {
        *self
            .shared
            .on_data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
    }

    fn set_on_close(&mut self, callback: Box<dyn FnMut(Option<u16>) + Send>) {
        *self
            .shared
            .on_close
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
    }

    fn set_on_connect(&mut self, callback: Box<dyn FnMut() + Send>) {
        *self
            .shared
            .on_connect
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
    }

    fn get_last_sequence_num(&self) -> u64 {
        self.sse
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_sequence_num()
            .max(0) as u64
    }

    fn dropped_batch_count(&self) -> u64 {
        0
    }

    fn report_state(&mut self, state: SessionState) {
        self.shared
            .ccr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .report_state(state, None);
    }

    fn report_metadata(&mut self, metadata: Map<String, Value>) {
        self.shared
            .ccr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .report_metadata(&Value::Object(metadata));
    }

    fn report_delivery(&mut self, event_id: &str, status: &str) {
        let status = if status == "processing" {
            DeliveryStatus::Processing
        } else {
            DeliveryStatus::Processed
        };
        self.shared
            .ccr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .report_delivery(event_id, status);
    }

    fn flush(&mut self) -> Result<(), String> {
        self.shared
            .ccr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .flush();
        Ok(())
    }

    fn connect(&mut self) {
        if !self.outbound_only {
            let mut sse = self
                .sse
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Err(_error) = sse.connect() {
                drop(sse);
                self.shared.closed.store(true, Ordering::SeqCst);
                self.shared
                    .pending_close
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push_back(4092);
                self.shared
                    .ccr
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .close();
                self.start_timer_pump();
                return;
            }
        }

        let initialized = self
            .shared
            .ccr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .initialize_with_epoch(Some(self.epoch));
        match initialized {
            Ok(_) => {
                self.shared.initialized.store(true, Ordering::SeqCst);
                self.shared.connect_pending.store(true, Ordering::SeqCst);
                self.start_pumps();
            }
            Err(_) => {
                self.shared.closed.store(true, Ordering::SeqCst);
                self.shared
                    .ccr
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .close();
                self.sse
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .close()
                    .ok();
                self.shared
                    .pending_close
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push_back(4091);
                self.start_timer_pump();
            }
        }
    }
}

/// Production construction: `registerWorker` when the caller did not receive
/// an epoch from `/bridge` (`replBridgeTransport.ts:183`).
impl CcrSseTransport<ReqwestHttp, SystemClock> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(opts: V2TransportOptions) -> Result<Self, String> {
        let epoch = match opts.epoch {
            Some(epoch) => epoch,
            None => {
                let registered =
                    crate::bridge_api::register_worker(&opts.session_url, &opts.ingress_token)?;
                registered.min(i64::MAX as u64) as i64
            }
        };
        let http = ReqwestHttp::new().map_err(|error| error.to_string())?;
        Self::assemble(opts, http, SystemClock, epoch)
    }
}

// ─── V1 transport (`HybridTransport`: WS reads, POST writes) ────────────────

/// `POST_TIMEOUT_MS` (`HybridTransport.ts:15`). One stuck POST cannot block
/// the serialized write queue longer than this.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const V1_POST_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(15_000);
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const V1_WS_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// The V1 Session-Ingress transport: WebSocket for reads, HTTP POST for
/// writes (`HybridTransport.ts`). The bridge poll loop owns recovery and this
/// port's transport does not reconnect yet — legacy's `HybridTransport`
/// inherits `autoReconnect: true` and retries the upgrade with a refreshed
/// header (`WebSocketTransport.ts:470-520`), which remains a named seam; the
/// gap matters because `connect()` starts a single read thread and `close()`
/// ends it. Writes POST `{"events": [...]}` with Bearer auth read from
/// [`crate::remote_transport::current_session_ingress_token`] on every POST,
/// exactly as `HybridTransport.postOnce` re-reads it (`HybridTransport.ts:203`),
/// so a token the driver injected after work receipt or connect reaches the
/// next write. 2xx succeeds, 4xx (except 429) is dropped immediately, and
/// 429/5xx/network failures retry with exponential backoff + jitter until
/// `max_consecutive_failures` drops the batch (the `dropped_batch_count` the
/// driver snapshots). The 5-minute keep-alive frame and mTLS/proxy handling
/// are not part of this port (no MTLS or proxy surface exists for the bridge
/// in this tree).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct WsPostTransport {
    ws_url: String,
    post_url: String,
    oauth_token: String,
    max_consecutive_failures: u32,
    on_data: Option<Box<dyn FnMut(String) + Send>>,
    on_close: Option<Box<dyn FnMut(Option<u16>) + Send>>,
    on_connect: Option<Box<dyn FnMut() + Send>>,
    connected: std::sync::atomic::AtomicBool,
    closed: std::sync::atomic::AtomicBool,
    dropped: std::sync::atomic::AtomicU64,
    read_thread: Option<std::thread::JoinHandle<()>>,
    ws_close: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl WsPostTransport {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(opts: V1TransportOptions) -> Self {
        let post_url = convert_ws_url_to_post_url(&opts.ws_url);
        Self {
            ws_url: opts.ws_url,
            post_url,
            oauth_token: opts.oauth_token,
            max_consecutive_failures: opts.max_consecutive_failures,
            on_data: None,
            on_close: None,
            on_connect: None,
            connected: std::sync::atomic::AtomicBool::new(false),
            closed: std::sync::atomic::AtomicBool::new(false),
            dropped: std::sync::atomic::AtomicU64::new(0),
            read_thread: None,
            ws_close: None,
        }
    }

    fn post_batch(&self, events: &[Value]) -> Result<(), String> {
        let body = serde_json::json!({"events": events});
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(V1_POST_TIMEOUT)
            .timeout(V1_POST_TIMEOUT)
            .build()
            .map_err(|error| format!("failed to build bridge POST HTTP client: {error}"))?;
        let mut attempt = 0u32;
        loop {
            // `postOnce` resolves the token per attempt (`HybridTransport.ts:203`):
            // a refresh injected while a batch is retrying reaches the next
            // try, not only the next write. The construction token is what the
            // driver had already written when it built the transport, so it is
            // the fallback when the process-wide store and the inherited env
            // are both empty.
            let token = crate::remote_transport::current_session_ingress_token()
                .or_else(|| Some(self.oauth_token.clone()).filter(|token| !token.is_empty()));
            let Some(token) = token else {
                // Legacy drops the batch when no session token is available.
                return Ok(());
            };
            let request = client
                .post(&self.post_url)
                .bearer_auth(&token)
                .header("content-type", "application/json")
                .json(&body)
                .timeout(V1_POST_TIMEOUT);
            match request.send() {
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) => {
                    let status = response.status().as_u16();
                    if (300..400).contains(&status) {
                        return Err(format!("refused HTTP redirect ({status})"));
                    }
                    if (400..500).contains(&status) && status != 429 {
                        // Permanent: drop, do not retry.
                        return Ok(());
                    }
                }
                Err(_) => {}
            }
            attempt += 1;
            if self.max_consecutive_failures > 0 && attempt >= self.max_consecutive_failures {
                self.dropped
                    .fetch_add(events.len() as u64, std::sync::atomic::Ordering::SeqCst);
                return Ok(());
            }
            let delay = (500u64 << attempt.min(4)).min(8_000);
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
    }
}

impl ReplBridgeTransport for WsPostTransport {
    fn write(&mut self, message: Value) -> Result<(), String> {
        self.post_batch(std::slice::from_ref(&message))
    }

    fn write_batch(&mut self, messages: Vec<Value>) -> Result<(), String> {
        self.post_batch(&messages)
    }

    fn close(&mut self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(flag) = &self.ws_close {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(reader) = self.read_thread.take() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
            while !reader.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if reader.is_finished() {
                let _ = reader.join();
            }
        }
        self.connected
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    fn is_connected_status(&self) -> bool {
        self.connected.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn get_state_label(&self) -> String {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            "closed".to_owned()
        } else if self.connected.load(std::sync::atomic::Ordering::SeqCst) {
            "connected".to_owned()
        } else {
            "idle".to_owned()
        }
    }

    fn set_on_data(&mut self, callback: Box<dyn FnMut(String) + Send>) {
        self.on_data = Some(callback);
    }

    fn set_on_close(&mut self, callback: Box<dyn FnMut(Option<u16>) + Send>) {
        self.on_close = Some(callback);
    }

    fn set_on_connect(&mut self, callback: Box<dyn FnMut() + Send>) {
        self.on_connect = Some(callback);
    }

    fn get_last_sequence_num(&self) -> u64 {
        0
    }

    fn dropped_batch_count(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn connect(&mut self) {
        if self.read_thread.is_some() {
            return;
        }
        let url = self.ws_url.clone();
        let token = self.oauth_token.clone();
        let close_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.ws_close = Some(std::sync::Arc::clone(&close_flag));
        let connected = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let on_data = std::sync::Arc::new(std::sync::Mutex::new(self.on_data.take()));
        let on_close = std::sync::Arc::new(std::sync::Mutex::new(self.on_close.take()));
        let on_connect = std::sync::Arc::new(std::sync::Mutex::new(self.on_connect.take()));
        let connected_flag = std::sync::Arc::clone(&connected);
        self.read_thread = Some(std::thread::spawn(move || {
            use tungstenite::protocol::Message as WsMessage;
            let uri = match url.parse::<tungstenite::http::Uri>() {
                Ok(uri) => uri,
                Err(_) => {
                    if let Some(callback) = on_close
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .as_mut()
                    {
                        callback(None);
                    }
                    return;
                }
            };
            let request = tungstenite::ClientRequestBuilder::new(uri)
                .with_header("Authorization", format!("Bearer {token}"))
                .with_header("anthropic-version", "2023-06-01");
            let result = tungstenite::client::connect_with_config(
                request,
                Some(crate::remote_transport::bounded_ws_config()),
                crate::remote_transport::WS_MAX_REDIRECTS,
            );
            let mut socket = match result {
                Ok((socket, _response)) => socket,
                Err(_) => {
                    if let Some(callback) = on_close
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .as_mut()
                    {
                        callback(None);
                    }
                    return;
                }
            };
            let timeout = Some(V1_WS_POLL_INTERVAL);
            match socket.get_mut() {
                tungstenite::stream::MaybeTlsStream::Plain(stream) => {
                    let _ = stream.set_read_timeout(timeout);
                }
                tungstenite::stream::MaybeTlsStream::Rustls(stream) => {
                    let _ = stream.get_mut().set_read_timeout(timeout);
                }
                _ => {}
            }
            connected_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(callback) = on_connect
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_mut()
            {
                callback();
            }
            // Blocking reads: the loop ends on server close. `close()` does
            // not join this thread (see its note), so there is no shutdown
            // deadlock to break with a timeout here.
            let close_code;
            loop {
                if close_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    close_code = None;
                    break;
                }
                match socket.read() {
                    Ok(WsMessage::Text(text)) => {
                        if let Some(callback) = on_data
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .as_mut()
                        {
                            callback(text.to_string());
                        }
                        if close_flag.load(std::sync::atomic::Ordering::SeqCst) {
                            close_code = None;
                            break;
                        }
                    }
                    Ok(WsMessage::Close(frame)) => {
                        close_code = frame.map(|frame| u16::from(frame.code));
                        break;
                    }
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(error))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => {
                        close_code = None;
                        break;
                    }
                }
            }
            let _ = socket.close(None);
            if let Some(callback) = on_close
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_mut()
            {
                callback(close_code);
            }
        }));
    }
}

/// The injected `Message[] → SDKMessage[]` mapper.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type ToSdkMessages = Box<dyn Fn(&[Value]) -> Vec<Value> + Send + Sync>;

/// Outcome of a handle operation. Every drop path legacy logs is a variant so
/// the driver can log it without the module swallowing anything.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum HandleOutcome {
    NoEligible,
    Queued(usize),
    Sent(usize),
    DroppedNoTransport { count: usize, types: Vec<String> },
    DroppedAuthRecovery,
    Failed(String),
}

// ─── Bridge handle (returned by both `init*BridgeCore`) ────────────────────

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeHandleInit {
    pub bridge_session_id: String,
    pub environment_id: String,
    pub session_ingress_url: String,
    /// UUIDs of `initialMessages` (both cores seed the dedup set with these).
    pub initial_message_uuids: Vec<String>,
    /// 2000 for the env-based core (`replBridge.ts:518`, `:527`); the
    /// env-less core uses `cfg.uuid_dedup_buffer_size`.
    pub uuid_dedup_capacity: usize,
    /// Env-less (`initEnvLessBridgeCore`) vs env-based (`initBridgeCore`).
    pub env_less: bool,
    pub to_sdk_messages: ToSdkMessages,
    pub on_user_message: Option<Box<dyn FnMut(&str, &str) -> bool + Send>>,
    pub on_state_change: Option<Box<dyn FnMut(BridgeState, Option<&str>) + Send>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct HandleState {
    transport: Option<Box<dyn ReplBridgeTransport>>,
    initial_message_uuids: HashSet<String>,
    recent_posted_uuids: BoundedUuidSet,
    recent_inbound_uuids: BoundedUuidSet,
    flush_gate: FlushGate<Value>,
    user_message_callback_done: bool,
    auth_recovery_in_flight: bool,
    last_transport_sequence_num: u64,
    torn_down: bool,
    on_user_message: Option<Box<dyn FnMut(&str, &str) -> bool + Send>>,
    on_state_change: Option<Box<dyn FnMut(BridgeState, Option<&str>) + Send>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeHandle {
    bridge_session_id: String,
    environment_id: String,
    session_ingress_url: String,
    env_less: bool,
    to_sdk_messages: ToSdkMessages,
    state: Mutex<HandleState>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BridgeHandle {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(init: BridgeHandleInit) -> Self {
        let initial: HashSet<String> = init.initial_message_uuids.iter().cloned().collect();
        let mut recent_posted = BoundedUuidSet::new(init.uuid_dedup_capacity);
        // `replBridge.ts:518-521` and `remoteBridgeCore.ts:267-271` both seed
        // the posted ring with the initial message UUIDs.
        for uuid in &init.initial_message_uuids {
            recent_posted.add(uuid);
        }
        let user_message_callback_done = init.on_user_message.is_none();
        Self {
            bridge_session_id: init.bridge_session_id,
            environment_id: init.environment_id,
            session_ingress_url: init.session_ingress_url,
            env_less: init.env_less,
            to_sdk_messages: init.to_sdk_messages,
            state: Mutex::new(HandleState {
                transport: None,
                initial_message_uuids: initial,
                recent_posted_uuids: recent_posted,
                recent_inbound_uuids: BoundedUuidSet::new(init.uuid_dedup_capacity),
                flush_gate: FlushGate::new(),
                user_message_callback_done,
                auth_recovery_in_flight: false,
                last_transport_sequence_num: 0,
                torn_down: false,
                on_user_message: init.on_user_message,
                on_state_change: init.on_state_change,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HandleState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn bridge_session_id(&self) -> &str {
        &self.bridge_session_id
    }

    pub fn environment_id(&self) -> &str {
        &self.environment_id
    }

    pub fn session_ingress_url(&self) -> &str {
        &self.session_ingress_url
    }

    pub fn is_env_less(&self) -> bool {
        self.env_less
    }

    /// Install (or replace) the live transport. Returns the previous one.
    pub fn install_transport(
        &self,
        transport: Box<dyn ReplBridgeTransport>,
    ) -> Option<Box<dyn ReplBridgeTransport>> {
        self.lock().transport.replace(transport)
    }

    /// Null the transport before closing it (the env-based core does this so a
    /// programmatic close is not mistaken for a clean session end).
    pub fn take_transport(&self) -> Option<Box<dyn ReplBridgeTransport>> {
        self.lock().transport.take()
    }

    pub fn has_transport(&self) -> bool {
        self.lock().transport.is_some()
    }

    /// `isAtCapacity: () => transport !== null` (`replBridge.ts:1018`).
    pub fn is_at_capacity(&self) -> bool {
        self.has_transport()
    }

    pub fn transport_connected_status(&self) -> bool {
        self.lock()
            .transport
            .as_ref()
            .map(|t| t.is_connected_status())
            .unwrap_or(false)
    }

    pub fn transport_state_label(&self) -> String {
        self.lock()
            .transport
            .as_ref()
            .map(|t| t.get_state_label())
            .unwrap_or_else(|| "null".to_string())
    }

    /// `Math.max(lastTransportSequenceNum, live)` (`replBridge.ts:1685-1692`).
    pub fn get_sse_sequence_num(&self) -> u64 {
        let state = self.lock();
        let live = state
            .transport
            .as_ref()
            .map(|t| t.get_last_sequence_num())
            .unwrap_or(0);
        state.last_transport_sequence_num.max(live)
    }

    /// Capture the live transport's high-water mark before closing it.
    /// Returns the new `last_transport_sequence_num`.
    pub fn capture_live_sequence(&self) -> u64 {
        let mut state = self.lock();
        if let Some(transport) = state.transport.as_ref() {
            let seq = transport.get_last_sequence_num();
            if seq > state.last_transport_sequence_num {
                state.last_transport_sequence_num = seq;
            }
        }
        state.last_transport_sequence_num
    }

    pub fn record_sequence(&self, seq: u64) -> u64 {
        let mut state = self.lock();
        if seq > state.last_transport_sequence_num {
            state.last_transport_sequence_num = seq;
        }
        state.last_transport_sequence_num
    }

    pub fn last_transport_sequence_num(&self) -> u64 {
        self.lock().last_transport_sequence_num
    }

    pub fn set_auth_recovery_in_flight(&self, in_flight: bool) {
        self.lock().auth_recovery_in_flight = in_flight;
    }

    pub fn auth_recovery_in_flight(&self) -> bool {
        self.lock().auth_recovery_in_flight
    }

    pub fn set_torn_down(&self, torn_down: bool) {
        self.lock().torn_down = torn_down;
    }

    pub fn is_torn_down(&self) -> bool {
        self.lock().torn_down
    }

    pub fn pending_flush_count(&self) -> usize {
        self.lock().flush_gate.pending_count()
    }

    pub fn flush_gate_active(&self) -> bool {
        self.lock().flush_gate.active()
    }

    pub fn start_flush_gate(&self) {
        self.lock().flush_gate.start();
    }

    pub fn deactivate_flush_gate(&self) {
        self.lock().flush_gate.deactivate();
    }

    /// `drop()` — discard queued messages (permanent close/teardown).
    pub fn drop_flush_gate(&self) -> usize {
        self.lock().flush_gate.drop_all()
    }

    pub fn recent_inbound_contains(&self, uuid: &str) -> bool {
        self.lock().recent_inbound_uuids.contains(uuid)
    }

    pub fn recent_inbound_clear(&self) {
        self.lock().recent_inbound_uuids.clear();
    }

    pub fn recent_posted_contains(&self, uuid: &str) -> bool {
        self.lock().recent_posted_uuids.contains(uuid)
    }

    /// Route one ingress frame through the handle's dedup sets
    /// (`bridgeMessaging.ts:132-208`). The driver owns the side effects
    /// (`onInboundMessage`, control replies, logging).
    pub fn process_ingress(&self, data: &str) -> IngressAction {
        let mut state = self.lock();
        let HandleState {
            recent_posted_uuids,
            recent_inbound_uuids,
            ..
        } = &mut *state;
        handle_ingress_message(data, recent_posted_uuids, recent_inbound_uuids)
    }

    /// Write a pre-built frame verbatim. Used for the reply produced by
    /// [`handle_server_control_request`], which already stamps `session_id`.
    pub fn write_frame(&self, frame: Value) -> HandleOutcome {
        let mut state = self.lock();
        let Some(transport) = state.transport.as_mut() else {
            return HandleOutcome::DroppedNoTransport {
                count: 1,
                types: vec![
                    frame
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ],
            };
        };
        match transport.write(frame) {
            Ok(()) => HandleOutcome::Sent(1),
            Err(err) => HandleOutcome::Failed(err),
        }
    }

    /// Re-arm the `onUserMessage` latch after a session swap
    /// (`replBridge.ts:733`): done iff no callback is registered.
    pub fn reset_user_message_callback(&self) {
        let mut state = self.lock();
        state.user_message_callback_done = state.on_user_message.is_none();
    }

    /// `Message[] → SDKMessage[]` through the injected mapper
    /// (`replBridge.ts:1112`, `remoteBridgeCore.ts:611`).
    pub fn convert_to_sdk(&self, messages: &[Value]) -> Vec<Value> {
        (self.to_sdk_messages)(messages)
    }

    /// `newTransport.connect()` (`replBridge.ts:1351`).
    pub fn connect_transport(&self) {
        let mut state = self.lock();
        if let Some(transport) = state.transport.as_mut() {
            transport.connect();
        }
    }

    /// `transport.droppedBatchCount` snapshot (`replBridge.ts:1295`).
    pub fn dropped_batch_count(&self) -> u64 {
        self.lock()
            .transport
            .as_ref()
            .map(|transport| transport.dropped_batch_count())
            .unwrap_or(0)
    }

    /// The live transport's SSE high-water mark
    /// (`transport.getLastSequenceNum()`), 0 when absent.
    pub fn transport_sequence(&self) -> u64 {
        self.lock()
            .transport
            .as_ref()
            .map(|transport| transport.get_last_sequence_num())
            .unwrap_or(0)
    }

    /// `transport.reportState(state)` when a transport is installed.
    pub fn report_transport_state(&self, state: SessionState) {
        let mut guard = self.lock();
        if let Some(transport) = guard.transport.as_mut() {
            transport.report_state(state);
        }
    }

    /// Write already-stamped frames (initial flush / drain paths).
    pub fn write_batch_raw(&self, events: Vec<Value>) -> Result<(), String> {
        let mut state = self.lock();
        let Some(transport) = state.transport.as_mut() else {
            return Err("transport not configured".to_string());
        };
        transport.write_batch(events)
    }

    /// Fire the `onStateChange` callback (both cores' shared state channel).
    pub fn notify_state(&self, state: BridgeState, detail: Option<&str>) {
        let mut guard = self.lock();
        if let Some(callback) = guard.on_state_change.as_mut() {
            callback(state, detail);
        }
    }

    /// `replBridge.ts:1694-1756` / `remoteBridgeCore.ts:767-812`.
    pub fn write_messages(&self, messages: &[Value]) -> HandleOutcome {
        let mut state = self.lock();
        let filtered: Vec<Value> = messages
            .iter()
            .filter(|m| {
                if !is_eligible_bridge_message(m) {
                    return false;
                }
                match m.get("uuid").and_then(Value::as_str) {
                    Some(uuid) => {
                        !state.initial_message_uuids.contains(uuid)
                            && !state.recent_posted_uuids.contains(uuid)
                    }
                    None => true,
                }
            })
            .cloned()
            .collect();
        if filtered.is_empty() {
            return HandleOutcome::NoEligible;
        }

        // Title derivation scans before the flush-gate check: prompts are
        // title-worthy even when they queue behind the history flush.
        if !state.user_message_callback_done {
            match state.on_user_message.as_mut() {
                Some(callback) => {
                    for message in &filtered {
                        if let Some(text) = extract_title_text(message) {
                            if callback(&text, &self.bridge_session_id) {
                                state.user_message_callback_done = true;
                                break;
                            }
                        }
                    }
                }
                None => state.user_message_callback_done = true,
            }
        }

        if state.flush_gate.enqueue(filtered.clone()) {
            return HandleOutcome::Queued(filtered.len());
        }
        if state.transport.is_none() {
            return HandleOutcome::DroppedNoTransport {
                count: filtered.len(),
                types: filtered
                    .iter()
                    .map(|m| {
                        m.get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string()
                    })
                    .collect(),
            };
        }

        for message in &filtered {
            if let Some(uuid) = message.get("uuid").and_then(Value::as_str) {
                state.recent_posted_uuids.add(uuid);
            }
        }
        let sdk_messages = (self.to_sdk_messages)(&filtered);
        let events = build_events(&sdk_messages, &self.bridge_session_id);
        let has_user = filtered
            .iter()
            .any(|m| m.get("type").and_then(Value::as_str) == Some("user"));
        let transport = state.transport.as_mut().expect("checked above");
        // Env-less pushes CCR worker state so the web list shows Running;
        // env-based deliberately does not.
        if self.env_less && has_user {
            transport.report_state(SessionState::Running);
        }
        match transport.write_batch(events) {
            Ok(()) => HandleOutcome::Sent(filtered.len()),
            Err(err) => HandleOutcome::Failed(err),
        }
    }

    /// `replBridge.ts:1757-1778` / `remoteBridgeCore.ts:813-823`.
    pub fn write_sdk_messages(&self, messages: &[Value]) -> HandleOutcome {
        let mut state = self.lock();
        let filtered: Vec<Value> = messages
            .iter()
            .filter(|m| match m.get("uuid").and_then(Value::as_str) {
                Some(uuid) => !state.recent_posted_uuids.contains(uuid),
                None => true,
            })
            .cloned()
            .collect();
        if filtered.is_empty() {
            return HandleOutcome::NoEligible;
        }
        if state.transport.is_none() {
            return HandleOutcome::DroppedNoTransport {
                count: filtered.len(),
                types: Vec::new(),
            };
        }
        for message in &filtered {
            if let Some(uuid) = message.get("uuid").and_then(Value::as_str) {
                state.recent_posted_uuids.add(uuid);
            }
        }
        let events = build_events(&filtered, &self.bridge_session_id);
        let transport = state.transport.as_mut().expect("checked above");
        match transport.write_batch(events) {
            Ok(()) => HandleOutcome::Sent(filtered.len()),
            Err(err) => HandleOutcome::Failed(err),
        }
    }

    /// `replBridge.ts:1779-1791` / `remoteBridgeCore.ts:824-839`.
    pub fn send_control_request(&self, request: &Value) -> HandleOutcome {
        let mut state = self.lock();
        if self.env_less && state.auth_recovery_in_flight {
            return HandleOutcome::DroppedAuthRecovery;
        }
        if state.transport.is_none() {
            return HandleOutcome::DroppedNoTransport {
                count: 1,
                types: vec!["control_request".to_string()],
            };
        }
        let event = with_session_id(request, &self.bridge_session_id);
        let subtype = request
            .get("request")
            .and_then(|r| r.get("subtype"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let transport = state.transport.as_mut().expect("checked above");
        if self.env_less && subtype == "can_use_tool" {
            transport.report_state(SessionState::RequiresAction);
        }
        match transport.write(event) {
            Ok(()) => HandleOutcome::Sent(1),
            Err(err) => HandleOutcome::Failed(err),
        }
    }

    /// `replBridge.ts:1792-1802` / `remoteBridgeCore.ts:840-851`.
    pub fn send_control_response(&self, response: &Value) -> HandleOutcome {
        let mut state = self.lock();
        if self.env_less && state.auth_recovery_in_flight {
            return HandleOutcome::DroppedAuthRecovery;
        }
        if state.transport.is_none() {
            return HandleOutcome::DroppedNoTransport {
                count: 1,
                types: vec!["control_response".to_string()],
            };
        }
        let event = with_session_id(response, &self.bridge_session_id);
        let transport = state.transport.as_mut().expect("checked above");
        if self.env_less {
            transport.report_state(SessionState::Running);
        }
        match transport.write(event) {
            Ok(()) => HandleOutcome::Sent(1),
            Err(err) => HandleOutcome::Failed(err),
        }
    }

    /// `replBridge.ts:1803-1819` / `remoteBridgeCore.ts:852-872`.
    pub fn send_control_cancel_request(&self, request_id: &str) -> HandleOutcome {
        let mut state = self.lock();
        if self.env_less && state.auth_recovery_in_flight {
            return HandleOutcome::DroppedAuthRecovery;
        }
        if state.transport.is_none() {
            return HandleOutcome::DroppedNoTransport {
                count: 1,
                types: vec!["control_cancel_request".to_string()],
            };
        }
        let event = json!({
            "type": "control_cancel_request",
            "request_id": request_id,
            "session_id": self.bridge_session_id,
        });
        let transport = state.transport.as_mut().expect("checked above");
        if self.env_less {
            transport.report_state(SessionState::Running);
        }
        match transport.write(event) {
            Ok(()) => HandleOutcome::Sent(1),
            Err(err) => HandleOutcome::Failed(err),
        }
    }

    /// `replBridge.ts:1820-1831` / `remoteBridgeCore.ts:873-881`.
    pub fn send_result(&self) -> HandleOutcome {
        let mut state = self.lock();
        if self.env_less && state.auth_recovery_in_flight {
            return HandleOutcome::DroppedAuthRecovery;
        }
        if state.transport.is_none() {
            return HandleOutcome::DroppedNoTransport {
                count: 1,
                types: vec!["result".to_string()],
            };
        }
        let message = match make_result_message(&self.bridge_session_id) {
            Ok(message) => message,
            Err(err) => return HandleOutcome::Failed(err),
        };
        let transport = state.transport.as_mut().expect("checked above");
        if self.env_less {
            transport.report_state(SessionState::Idle);
        }
        match transport.write(message) {
            Ok(()) => HandleOutcome::Sent(1),
            Err(err) => HandleOutcome::Failed(err),
        }
    }

    /// `replBridge.ts:848-869` / `remoteBridgeCore.ts:607-622` — drain messages
    /// queued during the initial flush. Env-less also reports `running` when a
    /// drained message is a user turn; env-based does not.
    pub fn drain_flush_gate(&self) -> HandleOutcome {
        let mut state = self.lock();
        let messages = state.flush_gate.end();
        if messages.is_empty() {
            return HandleOutcome::NoEligible;
        }
        if state.transport.is_none() {
            return HandleOutcome::DroppedNoTransport {
                count: messages.len(),
                types: Vec::new(),
            };
        }
        for message in &messages {
            if let Some(uuid) = message.get("uuid").and_then(Value::as_str) {
                state.recent_posted_uuids.add(uuid);
            }
        }
        let sdk_messages = (self.to_sdk_messages)(&messages);
        let events = build_events(&sdk_messages, &self.bridge_session_id);
        let has_user = messages
            .iter()
            .any(|m| m.get("type").and_then(Value::as_str) == Some("user"));
        let transport = state.transport.as_mut().expect("checked above");
        if self.env_less && has_user {
            transport.report_state(SessionState::Running);
        }
        match transport.write_batch(events) {
            Ok(()) => HandleOutcome::Sent(messages.len()),
            Err(err) => HandleOutcome::Failed(err),
        }
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Async driver halves
// ════════════════════════════════════════════════════════════════════════════
//
// Ports `initBridgeCore` / `initEnvLessBridgeCore` (`replBridge.ts:260`,
// `remoteBridgeCore.ts:122`), `startWorkPollLoop` (`replBridge.ts:1851`), the
// reconnect/rebuild/401-recovery/teardown state machines, and transport
// construction. Legacy's `await`s map onto synchronous trait calls: every
// network/timer/transport dependency is a seam so tests drive the machines
// deterministically. Nothing here opens a socket.

/// Cancellation token (Rust stand-in for `AbortSignal`), re-exported so the
/// driver seams do not force callers to import `bridge_api` directly.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type DriverCancel = crate::bridge_api::CancelHandle;

/// The subset of [`crate::bridge_api::BridgeApiClient`] the drivers use.
///
/// The real client is deliberately blocking, so a synchronous trait is a
/// faithful port of the legacy `await` sites. Implementations must not invent
/// behaviour: the shipped adapter forwards to `bridge_api`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait BridgeDriverApi {
    fn register_bridge_environment(
        &mut self,
        config: &crate::bridge_api::BridgeConfig,
    ) -> Result<crate::bridge_api::RegisteredEnvironment, BridgeError>;
    fn deregister_environment(&mut self, environment_id: &str) -> Result<(), BridgeError>;
    fn reconnect_session(
        &mut self,
        environment_id: &str,
        session_id: &str,
    ) -> Result<(), BridgeError>;
    fn stop_work(
        &mut self,
        environment_id: &str,
        work_id: &str,
        force: bool,
    ) -> Result<(), BridgeError>;
    fn poll_for_work(
        &mut self,
        environment_id: &str,
        environment_secret: &str,
        cancel: Option<&DriverCancel>,
        reclaim_older_than_ms: Option<u64>,
    ) -> Result<Option<crate::bridge_api::WorkResponse>, BridgeError>;
    fn acknowledge_work(
        &mut self,
        environment_id: &str,
        work_id: &str,
        session_token: &str,
    ) -> Result<(), BridgeError>;
    fn heartbeat_work(
        &mut self,
        environment_id: &str,
        work_id: &str,
        session_token: &str,
    ) -> Result<crate::bridge_api::WorkHeartbeat, BridgeError>;
    fn archive_session(&mut self, session_id: &str) -> Result<(), BridgeError>;
    /// `createCodeSession` (`codeSessionApi.ts:26-80`); `None` on every
    /// legacy `null` path.
    fn create_code_session(
        &mut self,
        base_url: &str,
        access_token: &str,
        title: &str,
        timeout_ms: u64,
        tags: Option<&[String]>,
    ) -> Option<String>;
    /// `fetchRemoteCredentials` (`codeSessionApi.ts:93-168`).
    fn fetch_remote_credentials(
        &mut self,
        session_id: &str,
        base_url: &str,
        access_token: &str,
        timeout_ms: u64,
    ) -> Option<crate::bridge_api::RemoteCredentials>;
    /// `archiveSession` (`remoteBridgeCore.ts:963-1007`) — the env-less compat
    /// archive that returns the raw HTTP status. `bridge_api` only exposes the
    /// env-based `/v1/sessions/{id}/archive` wrapper (no `x-organization-uuid`
    /// / `ccr-byoc` beta header), so this is the documented approximation.
    fn archive_session_env_less(
        &mut self,
        session_id: &str,
        base_url: &str,
        access_token: Option<&str>,
        org_uuid: &str,
        timeout_ms: u64,
    ) -> ArchiveStatus;
}

/// Production [`BridgeDriverApi`] over the blocking
/// [`crate::bridge_api::BridgeApiClient`]. Error mapping is the shared
/// [`to_bridge_error`]; the free functions cover the code-session calls the
/// client itself does not expose, and `archive_session_env_less` reuses the
/// env-based archive (the documented approximation from the trait doc).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HttpDriverApi {
    inner: crate::bridge_api::BridgeApiClient,
}

impl HttpDriverApi {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(deps: crate::bridge_api::BridgeApiDeps) -> Self {
        Self {
            inner: crate::bridge_api::BridgeApiClient::new(deps),
        }
    }
}

impl BridgeDriverApi for HttpDriverApi {
    fn register_bridge_environment(
        &mut self,
        config: &crate::bridge_api::BridgeConfig,
    ) -> Result<crate::bridge_api::RegisteredEnvironment, BridgeError> {
        self.inner
            .register_bridge_environment(config)
            .map_err(to_bridge_error)
    }

    fn deregister_environment(&mut self, environment_id: &str) -> Result<(), BridgeError> {
        self.inner
            .deregister_environment(environment_id)
            .map_err(to_bridge_error)
    }

    fn reconnect_session(
        &mut self,
        environment_id: &str,
        session_id: &str,
    ) -> Result<(), BridgeError> {
        self.inner
            .reconnect_session(environment_id, session_id)
            .map_err(to_bridge_error)
    }

    fn stop_work(
        &mut self,
        environment_id: &str,
        work_id: &str,
        force: bool,
    ) -> Result<(), BridgeError> {
        self.inner
            .stop_work(environment_id, work_id, force)
            .map_err(to_bridge_error)
    }

    fn poll_for_work(
        &mut self,
        environment_id: &str,
        environment_secret: &str,
        cancel: Option<&DriverCancel>,
        reclaim_older_than_ms: Option<u64>,
    ) -> Result<Option<crate::bridge_api::WorkResponse>, BridgeError> {
        self.inner
            .poll_for_work(
                environment_id,
                environment_secret,
                cancel,
                reclaim_older_than_ms,
            )
            .map_err(to_bridge_error)
    }

    fn acknowledge_work(
        &mut self,
        environment_id: &str,
        work_id: &str,
        session_token: &str,
    ) -> Result<(), BridgeError> {
        self.inner
            .acknowledge_work(environment_id, work_id, session_token)
            .map_err(to_bridge_error)
    }

    fn heartbeat_work(
        &mut self,
        environment_id: &str,
        work_id: &str,
        session_token: &str,
    ) -> Result<crate::bridge_api::WorkHeartbeat, BridgeError> {
        self.inner
            .heartbeat_work(environment_id, work_id, session_token)
            .map_err(to_bridge_error)
    }

    fn archive_session(&mut self, session_id: &str) -> Result<(), BridgeError> {
        self.inner
            .archive_session(session_id)
            .map_err(to_bridge_error)
    }

    fn create_code_session(
        &mut self,
        base_url: &str,
        access_token: &str,
        title: &str,
        timeout_ms: u64,
        tags: Option<&[String]>,
    ) -> Option<String> {
        crate::bridge_api::create_code_session(base_url, access_token, title, timeout_ms, tags)
    }

    fn fetch_remote_credentials(
        &mut self,
        session_id: &str,
        base_url: &str,
        access_token: &str,
        timeout_ms: u64,
    ) -> Option<crate::bridge_api::RemoteCredentials> {
        crate::bridge_api::fetch_remote_credentials(
            session_id,
            base_url,
            access_token,
            timeout_ms,
            None,
        )
    }

    fn archive_session_env_less(
        &mut self,
        session_id: &str,
        _base_url: &str,
        _access_token: Option<&str>,
        _org_uuid: &str,
        _timeout_ms: u64,
    ) -> ArchiveStatus {
        match self.inner.archive_session(session_id) {
            Ok(()) => ArchiveStatus::Http(200),
            Err(crate::bridge_api::BridgeApiError::Fatal(fatal)) => {
                ArchiveStatus::Http(fatal.status)
            }
            Err(_) => ArchiveStatus::Error,
        }
    }
}

/// `createSession` / `archiveSession` / `getCurrentTitle` injection point
/// (`replBridge.ts:132-164`, `remoteBridgeCore.ts` archive). Archive MUST NOT
/// throw — implementations log their own failures (`replBridge.ts:152`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CreateSessionOptions {
    pub environment_id: String,
    pub title: String,
    pub git_repo_url: Option<String>,
    pub branch: String,
    /// Legacy passes `AbortSignal.timeout(15_000)`.
    pub timeout_ms: u64,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait BridgeSessionService {
    fn create_session(&mut self, opts: &CreateSessionOptions) -> Option<String>;
    fn archive_session(&mut self, session_id: &str);
    fn current_title(&mut self) -> String;
    /// `updateSessionBridgeId(toCompatSessionId(newSessionId))` — best effort.
    fn update_session_bridge_id(&mut self, _compat_id: &str) {}
}

/// Production [`BridgeSessionService`] delegating to the session-runner's
/// `create_bridge_session`/`archive_bridge_session` port
/// (`createSession.ts`). The HTTP client is the production reqwest adapter;
/// `current_title` is empty (session-storage titles are owned by the TUI
/// lane — the title is cosmetic, and legacy's `getCurrentTitle` failure
/// mode is also an empty title).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ProductionSessionService {
    deps: crate::session_runner::BridgeSessionApiDeps,
    session_id: Option<String>,
}

impl ProductionSessionService {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(deps: crate::session_runner::BridgeSessionApiDeps) -> Self {
        Self {
            deps,
            session_id: None,
        }
    }
}

impl BridgeSessionService for ProductionSessionService {
    fn create_session(&mut self, opts: &CreateSessionOptions) -> Option<String> {
        crate::session_runner::create_bridge_session(
            &self.deps,
            &crate::session_runner::CreateBridgeSessionArgs {
                environment_id: opts.environment_id.clone(),
                title: Some(opts.title.clone()),
                events: Vec::new(),
                git_repo_url: opts.git_repo_url.clone(),
                branch: opts.branch.clone(),
                signal: None,
                base_url: None,
                get_access_token: None,
                permission_mode: None,
            },
        )
    }

    fn archive_session(&mut self, session_id: &str) {
        let _ = crate::session_runner::archive_bridge_session(
            session_id,
            &self.deps,
            &crate::session_runner::BridgeSessionRequestOpts::default(),
        );
    }

    fn current_title(&mut self) -> String {
        String::new()
    }

    fn update_session_bridge_id(&mut self, compat_id: &str) {
        // `updatePidFile({ bridgeSessionId })` (`concurrentSessions.ts:144`)
        // needs the sessions-dir PID file machinery owned by the session
        // lane; recorded goalpost rather than a partial write here.
        let _ = compat_id;
    }
}

/// Crash-recovery pointer (`bridgePointer.ts`). The store owns the TTL check
/// (`readBridgePointer` returns `None` for stale files).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgePointerRecord {
    pub session_id: String,
    pub environment_id: String,
    /// `'repl'` or `'standalone'` (`bridgePointer.ts`).
    pub source: String,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait BridgePointerStore {
    fn read(&mut self, dir: &str) -> Option<BridgePointerRecord>;
    fn write(&mut self, dir: &str, record: &BridgePointerRecord);
    fn clear(&mut self, dir: &str);
}

/// Production [`BridgePointerStore`] over
/// `<projects>/<sanitized-dir>/bridge-pointer.json` (`bridgePointer.ts`).
/// Staleness is the file mtime (a same-content rewrite refreshes it), an
/// invalid or stale file is deleted, and all IO failures are swallowed —
/// the pointer must never crash the host.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FileBridgePointerStore {
    projects_dir: std::path::PathBuf,
}

const MAX_BRIDGE_POINTER_BYTES: u64 = 64 * 1024;

impl FileBridgePointerStore {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(projects_dir: std::path::PathBuf) -> Self {
        Self { projects_dir }
    }

    fn pointer_path(&self, dir: &str) -> std::path::PathBuf {
        self.projects_dir
            .join(crate::session::sanitize_path(dir))
            .join("bridge-pointer.json")
    }
}

impl BridgePointerStore for FileBridgePointerStore {
    fn read(&mut self, dir: &str) -> Option<BridgePointerRecord> {
        let path = self.pointer_path(dir);
        let file = std::fs::File::open(&path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            self.clear(dir);
            return None;
        }
        let mtime_ms = metadata.modified().ok().and_then(|modified| {
            let now = std::time::SystemTime::now();
            now.duration_since(modified)
                .ok()
                .map(|age| age.as_millis() as u64)
        })?;
        if mtime_ms > BRIDGE_POINTER_TTL_MS {
            self.clear(dir);
            return None;
        }
        let value = read_bridge_pointer_text(file, metadata.len())
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let record = value.as_ref().and_then(|value| {
            Some(BridgePointerRecord {
                session_id: value.get("sessionId")?.as_str()?.to_owned(),
                environment_id: value.get("environmentId")?.as_str()?.to_owned(),
                source: value.get("source")?.as_str()?.to_owned(),
            })
        });
        let record = match record {
            Some(record) if matches!(record.source.as_str(), "repl" | "standalone") => record,
            // Corrupt or schema-invalid: delete so it does not re-prompt.
            _ => {
                self.clear(dir);
                return None;
            }
        };
        Some(record)
    }

    fn write(&mut self, dir: &str, record: &BridgePointerRecord) {
        let path = self.pointer_path(dir);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let value = serde_json::json!({
            "sessionId": record.session_id,
            "environmentId": record.environment_id,
            "source": record.source,
        });
        let _ = std::fs::write(&path, serde_json::to_string(&value).unwrap_or_default());
    }

    fn clear(&mut self, dir: &str) {
        let _ = std::fs::remove_file(self.pointer_path(dir));
    }
}

fn read_bridge_pointer_text(file: std::fs::File, initial_len: u64) -> std::io::Result<String> {
    read_bridge_pointer_text_from_reader(file, initial_len, MAX_BRIDGE_POINTER_BYTES)
}

fn read_bridge_pointer_text_from_reader(
    mut reader: impl std::io::Read,
    initial_len: u64,
    max_bytes: u64,
) -> std::io::Result<String> {
    use std::io::Read as _;

    if initial_len > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bridge pointer exceeds its size limit",
        ));
    }
    let capacity = usize::try_from(initial_len).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bridge pointer grew past its size limit",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod bridge_pointer_read_bounds_tests {
    use super::*;
    use std::io::{self, Cursor, Read};

    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        consumed: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let read = self.inner.read(buffer)?;
            self.consumed += read;
            Ok(read)
        }
    }

    fn read_with_limit(
        reader: &mut impl Read,
        initial_len: u64,
        max_bytes: u64,
    ) -> io::Result<String> {
        super::read_bridge_pointer_text_from_reader(reader, initial_len, max_bytes)
    }

    #[test]
    fn bounded_pointer_reader_accepts_exact_limit_and_rejects_one_byte_over() {
        let mut exact = Cursor::new(b"1234".to_vec());
        assert_eq!(read_with_limit(&mut exact, 4, 4).unwrap(), "1234");

        let mut over = Cursor::new(b"12345".to_vec());
        assert_eq!(
            read_with_limit(&mut over, 5, 4).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn bounded_pointer_reader_stops_at_limit_plus_one_after_growth() {
        let mut reader = CountingReader {
            inner: Cursor::new(vec![b'x'; 100]),
            consumed: 0,
        };
        assert!(read_with_limit(&mut reader, 1, 16).is_err());
        assert_eq!(reader.consumed, 17);
    }

    #[test]
    fn oversized_pointer_metadata_is_rejected_without_reading() {
        let mut reader = CountingReader {
            inner: Cursor::new(b"{}".to_vec()),
            consumed: 0,
        };
        assert!(read_with_limit(&mut reader, 17, 16).is_err());
        assert_eq!(reader.consumed, 0);
    }

    #[test]
    fn file_pointer_over_limit_is_cleared_without_unbounded_read() {
        let directory = tempfile::tempdir().expect("bridge pointer directory");
        let pointer_dir = directory.path().join("demo");
        std::fs::create_dir_all(&pointer_dir).expect("pointer parent");
        let pointer = pointer_dir.join("bridge-pointer.json");
        let file = std::fs::File::create(&pointer).expect("pointer file");
        file.set_len(MAX_BRIDGE_POINTER_BYTES + 1)
            .expect("oversized pointer");

        let mut store = FileBridgePointerStore::new(directory.path().to_owned());
        assert!(store.read("demo").is_none());
        assert!(!pointer.exists(), "invalid oversized pointers are cleared");
    }
}

// ─── Transport construction (`replBridgeTransport.ts:1-70`) ────────────────

#[derive(Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct V1TransportOptions {
    pub ws_url: String,
    pub oauth_token: String,
    pub session_id: String,
    /// `HybridTransport` uploader options (`replBridge.ts:1462-1500`).
    pub max_consecutive_failures: u32,
    pub is_bridge: bool,
}

impl std::fmt::Debug for V1TransportOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("V1TransportOptions")
            .field("ws_url", &redact_url_for_log(&self.ws_url))
            .field("oauth_token", &"<redacted>")
            .field("session_id", &self.session_id)
            .field("max_consecutive_failures", &self.max_consecutive_failures)
            .field("is_bridge", &self.is_bridge)
            .finish()
    }
}

#[derive(Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct V2TransportOptions {
    pub session_url: String,
    pub ingress_token: String,
    pub session_id: String,
    /// `worker_epoch`; absent for the env-based `onWorkReceived` path
    /// (`replBridge.ts:1387`), supplied by the env-less init.
    pub epoch: Option<i64>,
    pub initial_sequence_num: u64,
    pub heartbeat_interval_ms: u64,
    pub heartbeat_jitter_fraction: f64,
    pub outbound_only: bool,
}

impl std::fmt::Debug for V2TransportOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("V2TransportOptions")
            .field("session_url", &redact_url_for_log(&self.session_url))
            .field("ingress_token", &"<redacted>")
            .field("session_id", &self.session_id)
            .field("epoch", &self.epoch)
            .field("initial_sequence_num", &self.initial_sequence_num)
            .field("heartbeat_interval_ms", &self.heartbeat_interval_ms)
            .field("heartbeat_jitter_fraction", &self.heartbeat_jitter_fraction)
            .field("outbound_only", &self.outbound_only)
            .finish()
    }
}

/// `convertWsUrlToPostUrl` (`src/cli/transports/HybridTransport.ts:269-282`):
/// the session-ingress POST endpoint for a WS URL — `wss:`→`https:`,
/// `/ws/`→`/session/`, `/events` appended, query preserved.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn convert_ws_url_to_post_url(ws_url: &str) -> String {
    let protocol = if ws_url.starts_with("wss:") {
        "https:"
    } else {
        "http:"
    };
    let rest = ws_url.split("://").nth(1).unwrap_or(ws_url);
    let (host, path_and_query) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (pathname, search) = match path_and_query.find('?') {
        Some(index) => (&path_and_query[..index], &path_and_query[index..]),
        None => (path_and_query, ""),
    };
    let mut converted = pathname.replace("/ws/", "/session/");
    if !converted.ends_with("/events") {
        if converted.ends_with('/') {
            converted.push_str("events");
        } else {
            converted.push_str("/events");
        }
    }
    format!("{protocol}//{host}{converted}{search}")
}

/// Constructs the transport for either protocol. Legacy v2 construction is
/// async (`registerWorker`); the factory call is synchronous here and returns
/// `Err` where legacy's promise rejects.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait ReplTransportFactory {
    fn create_v1(
        &mut self,
        opts: V1TransportOptions,
    ) -> Result<Box<dyn ReplBridgeTransport>, String>;
    fn create_v2(
        &mut self,
        opts: V2TransportOptions,
    ) -> Result<Box<dyn ReplBridgeTransport>, String>;
}

/// Production [`ReplTransportFactory`]: V1 constructs the
/// [`WsPostTransport`]; V2 constructs [`CcrSseTransport`] over the ported
/// `SseTransport` + `CcrClient` pair (legacy `createV2ReplTransport`,
/// `replBridgeTransport.ts:119`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ProductionTransportFactory;

impl ReplTransportFactory for ProductionTransportFactory {
    fn create_v1(
        &mut self,
        opts: V1TransportOptions,
    ) -> Result<Box<dyn ReplBridgeTransport>, String> {
        Ok(Box::new(WsPostTransport::new(opts)))
    }

    fn create_v2(
        &mut self,
        opts: V2TransportOptions,
    ) -> Result<Box<dyn ReplBridgeTransport>, String> {
        Ok(Box::new(CcrSseTransport::new(opts)?))
    }
}

// ─── Clock and timers (`sleep`, `setInterval`, `setTimeout`) ───────────────

/// Signals a sleep must observe: the loop's abort signal plus (at capacity)
/// the capacity wake (`capacityWake.ts:20-33`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SleepSignal {
    handles: Vec<DriverCancel>,
}

impl SleepSignal {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(handles: Vec<DriverCancel>) -> Self {
        Self { handles }
    }

    pub fn aborted(&self) -> bool {
        self.handles.iter().any(DriverCancel::is_cancelled)
    }
}

/// Injected time source. Tests supply a mock that advances `now_ms` and records
/// `sleep_ms`; the shipped implementation really sleeps.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait BridgeClock {
    fn now_ms(&mut self) -> u64;
    /// Sleep `ms`, waking early when any signal is aborted. Returns `true` when
    /// the full duration elapsed, `false` when an abort cut it short.
    fn sleep_ms(&mut self, ms: u64, signal: &SleepSignal) -> bool;
    /// `Math.random()`.
    fn random_f64(&mut self) -> f64;
}

/// Wall clock + thread sleep. Production wiring uses this; tests never do.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RealClock;

impl BridgeClock for RealClock {
    fn now_ms(&mut self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn sleep_ms(&mut self, ms: u64, signal: &SleepSignal) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        while std::time::Instant::now() < deadline {
            if signal.aborted() {
                return false;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(25)));
        }
        !signal.aborted()
    }

    fn random_f64(&mut self) -> f64 {
        let mut bytes = [0u8; 8];
        if getrandom::fill(&mut bytes).is_err() {
            // getrandom failure is not a value the legacy RNG can produce, but
            // the loop only needs a jitter sample — 0.5 is the neutral point.
            return 0.5;
        }
        (u64::from_le_bytes(bytes) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// `createCapacityWake` (`capacityWake.ts:35-64`). `wake()` aborts the current
/// sleep and arms a fresh controller for the next one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CapacityWake {
    current: std::sync::Mutex<DriverCancel>,
}

impl Default for CapacityWake {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl CapacityWake {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self {
            current: std::sync::Mutex::new(DriverCancel::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DriverCancel> {
        self.current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `wake()` — abort the in-flight sleep, then re-arm.
    pub fn wake(&self) {
        let mut guard = self.lock();
        guard.cancel();
        *guard = DriverCancel::new();
    }

    /// `signal()` — the controller a new sleep should watch.
    pub fn signal(&self) -> DriverCancel {
        self.lock().clone()
    }
}

// ─── Driver dependency bundle ──────────────────────────────────────────────

/// Everything outside the two state machines. Callers supply the real adapter
/// (`BridgeApiClient`, `RealClock`) or mock these in tests.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeDriverDeps {
    pub api: Box<dyn BridgeDriverApi>,
    pub sessions: Box<dyn BridgeSessionService>,
    pub pointer: Box<dyn BridgePointerStore>,
    pub transports: Box<dyn ReplTransportFactory>,
    pub clock: Box<dyn BridgeClock>,
    /// `randomUUID()` — `bridge_id` and `environment_id` (`replBridge.ts:286`).
    pub uuid: Box<dyn FnMut() -> Result<String, String>>,
    pub get_access_token: Box<dyn FnMut() -> Option<String>>,
    /// `onAuth401(staleToken)` — returns `true` when the retry should proceed.
    pub on_auth_401: Option<Box<dyn FnMut(&str) -> bool>>,
    /// `updateSessionIngressAuthToken` (`replBridge.ts:1106`).
    pub update_session_ingress_auth_token: Option<Box<dyn FnMut(&str)>>,
    pub log_debug: Box<dyn FnMut(&str)>,
    /// `logEvent(name, props)`.
    pub log_event: Box<dyn FnMut(&str, Value)>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BridgeDriverDeps {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn debug(&mut self, message: impl AsRef<str>) {
        (self.log_debug)(message.as_ref());
    }

    fn event(&mut self, name: &str, props: Value) {
        (self.log_event)(name, props);
    }

    fn access_token(&mut self) -> Option<String> {
        (self.get_access_token)()
    }

    fn refresh_access_token(&mut self) -> Option<String> {
        let stale = self.access_token();
        if let Some(callback) = self.on_auth_401.as_mut() {
            callback(stale.as_deref().unwrap_or(""));
        }
        self.access_token().or(stale)
    }
}

/// Forward a `bridge_api` error into this module's error shape.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn to_bridge_error(error: crate::bridge_api::BridgeApiError) -> BridgeError {
    match error.fatal() {
        Some(fatal) => BridgeError::Fatal(BridgeFatalError::new(
            fatal.message.clone(),
            fatal.status,
            fatal.error_type.clone(),
        )),
        None => BridgeError::Other(error.message().to_string()),
    }
}

// ─── Work poll loop (`replBridge.ts:1851-2400`) ────────────────────────────

/// `getHeartbeatInfo()` result (`replBridge.ts:1030-1048`).
#[derive(Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HeartbeatInfo {
    pub environment_id: String,
    pub work_id: String,
    pub session_token: String,
}

impl std::fmt::Debug for HeartbeatInfo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HeartbeatInfo")
            .field("environment_id", &self.environment_id)
            .field("work_id", &self.work_id)
            .field("session_token", &"<redacted>")
            .finish()
    }
}

/// Per-iteration view of the driver. Cloned values, so [`poll_loop_step`] can
/// borrow the loop state and the API mutably without aliasing the driver.
#[derive(Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PollLoopHostState {
    pub credentials: (String, String),
    pub poll_config: PollIntervalConfig,
    pub is_at_capacity: bool,
    pub ws_state: String,
    pub heartbeat_info: Option<HeartbeatInfo>,
    /// `onEnvironmentLost` is installed (always true for the env-based driver).
    pub has_environment_lost: bool,
    /// `onHeartbeatFatal` is installed (always true for the env-based driver).
    pub has_heartbeat_fatal_handler: bool,
}

impl std::fmt::Debug for PollLoopHostState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PollLoopHostState")
            .field("credentials", &(self.credentials.0.as_str(), "<redacted>"))
            .field("poll_config", &self.poll_config)
            .field("is_at_capacity", &self.is_at_capacity)
            .field("ws_state", &self.ws_state)
            .field("heartbeat_info", &self.heartbeat_info)
            .field("has_environment_lost", &self.has_environment_lost)
            .field(
                "has_heartbeat_fatal_handler",
                &self.has_heartbeat_fatal_handler,
            )
            .finish()
    }
}

/// Side effects the loop asks the caller to perform. Applied synchronously by
/// the driver; tests assert on the order.
#[derive(Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PollLoopEvent {
    StateChange(BridgeState, Option<String>),
    WorkReceived {
        session_id: String,
        ingress_token: String,
        work_id: String,
        use_code_sessions: bool,
    },
    HeartbeatFatal(BridgeFatalError),
    /// `onFatalError` — caller triggers full teardown.
    FatalError,
    Log(String),
    Analytics(String, Value),
}

impl std::fmt::Debug for PollLoopEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StateChange(state, detail) => formatter
                .debug_tuple("StateChange")
                .field(state)
                .field(detail)
                .finish(),
            Self::WorkReceived {
                session_id,
                work_id,
                use_code_sessions,
                ..
            } => formatter
                .debug_struct("WorkReceived")
                .field("session_id", session_id)
                .field("ingress_token", &"<redacted>")
                .field("work_id", work_id)
                .field("use_code_sessions", use_code_sessions)
                .finish(),
            Self::HeartbeatFatal(error) => formatter
                .debug_tuple("HeartbeatFatal")
                .field(error)
                .finish(),
            Self::FatalError => formatter.write_str("FatalError"),
            Self::Log(message) => formatter.debug_tuple("Log").field(message).finish(),
            Self::Analytics(name, props) => formatter
                .debug_tuple("Analytics")
                .field(name)
                .field(props)
                .finish(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PollLoopStep {
    Continue,
    Stop,
    /// Poll returned a 404 and the caller must run
    /// `reconnectEnvironmentWithSession()` (`replBridge.ts:2239`), then resume
    /// with fresh credentials. The recreation counter was already incremented.
    EnvironmentLost,
}

/// Mutable loop state. Owned by the driver; `cancel`/`capacity_wake` are shared
/// with it so teardown/transport-loss wake the loop.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PollLoopState {
    pub budget: PollErrorBudget,
    pub environment_recreations: EnvironmentRecreationCounter,
    pub suspension_detected: bool,
    pub cancel: DriverCancel,
    pub capacity_wake: CapacityWake,
}

impl Default for PollLoopState {
    fn default() -> Self {
        Self {
            budget: PollErrorBudget::new(),
            environment_recreations: EnvironmentRecreationCounter::default(),
            suspension_detected: false,
            cancel: DriverCancel::new(),
            capacity_wake: CapacityWake::new(),
        }
    }
}

impl PollLoopState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn aborted(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// One iteration of `startWorkPollLoop`. Does at most one poll plus the
/// at-capacity heartbeat/sleep block; sleeps route through `clock` and return
/// immediately under a mock.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn poll_loop_step<A: BridgeDriverApi + ?Sized>(
    state: &mut PollLoopState,
    api: &mut A,
    clock: &mut dyn BridgeClock,
    host: &PollLoopHostState,
) -> (PollLoopStep, Vec<PollLoopEvent>) {
    let mut events = Vec::new();
    if state.cancel.is_cancelled() {
        return (PollLoopStep::Stop, events);
    }

    let (env_id, env_secret) = host.credentials.clone();
    let poll_config = host.poll_config.clone();

    match api.poll_for_work(
        &env_id,
        &env_secret,
        Some(&state.cancel),
        Some(poll_config.reclaim_older_than_ms),
    ) {
        Ok(work) => {
            // A successful poll proves the env is healthy — same reset point as
            // `replBridge.ts:1928`.
            state.environment_recreations.reset();
            if state.budget.on_success() {
                events.push(PollLoopEvent::StateChange(BridgeState::Ready, None));
            }

            let Some(work) = work else {
                return (
                    empty_poll(state, api, clock, host, &poll_config, &mut events),
                    events,
                );
            };

            // Decode before type dispatch — the JWT is needed for the ack.
            let secret = match decode_work_secret(&work.secret) {
                Ok(secret) => secret,
                Err(err) => {
                    events.push(PollLoopEvent::Log(format!(
                        "[bridge:repl] Failed to decode work secret: {err}"
                    )));
                    events.push(PollLoopEvent::Analytics(
                        "tengu_bridge_repl_work_secret_failed".to_string(),
                        json!({}),
                    ));
                    // Can't ack without the JWT; stopWork uses OAuth.
                    let _ = api.stop_work(&env_id, &work.id, false);
                    return (PollLoopStep::Continue, events);
                }
            };

            events.push(PollLoopEvent::Log(format!(
                "[bridge:repl] Acknowledging workId={}",
                work.id
            )));
            if let Err(err) = api.acknowledge_work(&env_id, &work.id, &secret.session_ingress_token)
            {
                events.push(PollLoopEvent::Log(format!(
                    "[bridge:repl] Acknowledge failed workId={}: {}",
                    work.id,
                    err.message()
                )));
            }

            if work.data.kind == "healthcheck" {
                events.push(PollLoopEvent::Log(
                    "[bridge:repl] Healthcheck received".to_string(),
                ));
                return (PollLoopStep::Continue, events);
            }

            if work.data.kind == "session" {
                let work_session_id = work.data.id.clone();
                if validate_bridge_id(&work_session_id, "session_id").is_err() {
                    events.push(PollLoopEvent::Log(format!(
                        "[bridge:repl] Invalid session_id in work: {work_session_id}"
                    )));
                    return (PollLoopStep::Continue, events);
                }
                events.push(PollLoopEvent::WorkReceived {
                    session_id: work_session_id,
                    ingress_token: secret.session_ingress_token.clone(),
                    work_id: work.id.clone(),
                    use_code_sessions: secret.use_code_sessions,
                });
                events.push(PollLoopEvent::Log(
                    "[bridge:repl] Work accepted, continuing poll loop".to_string(),
                ));
            }
            (PollLoopStep::Continue, events)
        }
        Err(err) => {
            if state.cancel.is_cancelled() {
                return (PollLoopStep::Stop, events);
            }
            match classify_poll_error(&err, host.has_environment_lost) {
                PollErrorClass::EnvironmentLost => {
                    // Stale poll error if a concurrent reconnection already
                    // swapped the environment (`replBridge.ts:2262`).
                    let current_env = host.credentials.0.clone();
                    if env_id != current_env {
                        events.push(PollLoopEvent::Log(format!(
                            "[bridge:repl] Stale poll error for old env={env_id}, current env={current_env} — skipping onEnvironmentLost"
                        )));
                        state.budget.on_success();
                        return (PollLoopStep::Continue, events);
                    }
                    if !state.environment_recreations.attempt() {
                        events.push(PollLoopEvent::Log(format!(
                            "[bridge:repl] Environment re-registration limit reached ({MAX_ENVIRONMENT_RECREATIONS}), giving up"
                        )));
                        events.push(PollLoopEvent::StateChange(
                            BridgeState::Failed,
                            Some(
                                "Environment deleted and re-registration limit reached".to_string(),
                            ),
                        ));
                        events.push(PollLoopEvent::FatalError);
                        return (PollLoopStep::Stop, events);
                    }
                    events.push(PollLoopEvent::Log(format!(
                        "[bridge:repl] Environment deleted, attempting re-registration (attempt {}/{MAX_ENVIRONMENT_RECREATIONS})",
                        state.environment_recreations.count()
                    )));
                    events.push(PollLoopEvent::Analytics(
                        "tengu_bridge_repl_env_lost".to_string(),
                        json!({ "attempt": state.environment_recreations.count() }),
                    ));
                    events.push(PollLoopEvent::StateChange(
                        BridgeState::Reconnecting,
                        Some("environment lost, recreating session".to_string()),
                    ));
                    (PollLoopStep::EnvironmentLost, events)
                }
                PollErrorClass::Fatal(fatal) => {
                    let is_expiry = is_expired_error_type(fatal.error_type.as_deref());
                    let suppressible = is_suppressible_403(&fatal);
                    events.push(PollLoopEvent::Log(format!(
                        "[bridge:repl] Fatal poll error: {} (status={}, type={}){}",
                        fatal.message,
                        fatal.status,
                        fatal.error_type.as_deref().unwrap_or("unknown"),
                        if suppressible { " (suppressed)" } else { "" }
                    )));
                    events.push(PollLoopEvent::Analytics(
                        "tengu_bridge_repl_fatal_error".to_string(),
                        json!({
                            "status": fatal.status,
                            "error_type": fatal.error_type,
                        }),
                    ));
                    if let Some(detail) = fatal_poll_state(&fatal) {
                        events.push(PollLoopEvent::StateChange(
                            BridgeState::Failed,
                            Some(detail),
                        ));
                    }
                    events.push(PollLoopEvent::FatalError);
                    let _ = is_expiry;
                    (PollLoopStep::Stop, events)
                }
                PollErrorClass::Retry => {
                    let now = clock.now_ms();
                    let update = state.budget.on_error(now);
                    if update.sleep_detected {
                        events.push(PollLoopEvent::Log(format!(
                            "[bridge:repl] Detected system sleep ({}s gap), resetting poll error budget",
                            update.gap_ms.unwrap_or(0) / 1000
                        )));
                        events.push(PollLoopEvent::Analytics(
                            "bridge_repl_poll_sleep_detected".to_string(),
                            json!({}),
                        ));
                    }
                    let message = err.message().to_string();
                    events.push(PollLoopEvent::Log(format!(
                        "[bridge:repl] Poll error (attempt {}, elapsed {}s, ws={}): {message}",
                        update.consecutive_errors,
                        update.elapsed_ms / 1000,
                        host.ws_state
                    )));
                    events.push(PollLoopEvent::Analytics(
                        "tengu_bridge_repl_poll_error".to_string(),
                        json!({
                            "consecutiveErrors": update.consecutive_errors,
                            "elapsedMs": update.elapsed_ms,
                        }),
                    ));
                    if update.transition_reconnecting {
                        events.push(PollLoopEvent::StateChange(
                            BridgeState::Reconnecting,
                            Some(message),
                        ));
                    }
                    if update.give_up {
                        events.push(PollLoopEvent::Log(format!(
                            "[bridge:repl] Poll failures exceeded {}s ({} errors), giving up",
                            POLL_ERROR_GIVE_UP_MS / 1000,
                            update.consecutive_errors
                        )));
                        events.push(PollLoopEvent::Analytics(
                            "tengu_bridge_repl_poll_give_up".to_string(),
                            json!({ "consecutiveErrors": update.consecutive_errors }),
                        ));
                        events.push(PollLoopEvent::StateChange(
                            BridgeState::Failed,
                            Some("connection to server lost".to_string()),
                        ));
                        return (PollLoopStep::Stop, events);
                    }
                    // Keep the work-item lease alive across the backoff when
                    // the heartbeat config is on (`replBridge.ts:2375-2392`).
                    if poll_config.non_exclusive_heartbeat_interval_ms > 0
                        && let Some(info) = &host.heartbeat_info
                    {
                        let _ = api.heartbeat_work(
                            &info.environment_id,
                            &info.work_id,
                            &info.session_token,
                        );
                    }
                    clock.sleep_ms(
                        update.backoff_ms,
                        &SleepSignal::new(vec![state.cancel.clone()]),
                    );
                    (PollLoopStep::Continue, events)
                }
            }
        }
    }
}

/// `!work` branch (`replBridge.ts:1946-2160`): heartbeat mode, at-capacity
/// sleep with suspension detection, or the plain not-at-capacity sleep.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn empty_poll<A: BridgeDriverApi + ?Sized>(
    state: &mut PollLoopState,
    api: &mut A,
    clock: &mut dyn BridgeClock,
    host: &PollLoopHostState,
    poll_config: &PollIntervalConfig,
    events: &mut Vec<PollLoopEvent>,
) -> PollLoopStep {
    let skip_at_capacity_once = state.suspension_detected;
    state.suspension_detected = false;
    if !host.is_at_capacity || skip_at_capacity_once {
        clock.sleep_ms(
            poll_config.poll_interval_ms_not_at_capacity,
            &SleepSignal::new(vec![state.cancel.clone()]),
        );
        return PollLoopStep::Continue;
    }

    let at_cap_ms = poll_config.poll_interval_ms_at_capacity;

    if poll_config.non_exclusive_heartbeat_interval_ms > 0 && host.heartbeat_info.is_some() {
        events.push(PollLoopEvent::Analytics(
            "tengu_bridge_heartbeat_mode_entered".to_string(),
            json!({
                "heartbeat_interval_ms": poll_config.non_exclusive_heartbeat_interval_ms,
            }),
        ));
        let poll_deadline = if at_cap_ms > 0 {
            Some(clock.now_ms().saturating_add(at_cap_ms))
        } else {
            None
        };
        let mut needs_backoff = false;
        let mut hb_cycles: u64 = 0;
        loop {
            if state.cancel.is_cancelled() || !host.is_at_capacity {
                break;
            }
            if let Some(deadline) = poll_deadline
                && clock.now_ms() >= deadline
            {
                break;
            }
            if poll_config.non_exclusive_heartbeat_interval_ms == 0 {
                break;
            }
            let Some(info) = host.heartbeat_info.as_ref() else {
                break;
            };
            let cap = state.capacity_wake.signal();
            match api.heartbeat_work(&info.environment_id, &info.work_id, &info.session_token) {
                Ok(_) => {}
                Err(err) => {
                    events.push(PollLoopEvent::Log(format!(
                        "[bridge:repl:heartbeat] Failed: {}",
                        err.message()
                    )));
                    if let BridgeError::Fatal(fatal) = &err {
                        let errt = if fatal.status == 401 || fatal.status == 403 {
                            "auth_failed"
                        } else {
                            "fatal"
                        };
                        events.push(PollLoopEvent::Analytics(
                            "tengu_bridge_heartbeat_error".to_string(),
                            json!({ "status": fatal.status, "error_type": errt }),
                        ));
                        if host.has_heartbeat_fatal_handler {
                            events.push(PollLoopEvent::HeartbeatFatal(fatal.clone()));
                            events.push(PollLoopEvent::Log(format!(
                                "[bridge:repl:heartbeat] Fatal (status={}), work state cleared — fast-polling for re-dispatch",
                                fatal.status
                            )));
                        } else {
                            needs_backoff = true;
                        }
                        break;
                    }
                }
            }
            hb_cycles += 1;
            let slept = clock.sleep_ms(
                poll_config.non_exclusive_heartbeat_interval_ms,
                &SleepSignal::new(vec![state.cancel.clone(), cap]),
            );
            if !slept {
                break;
            }
        }

        let exit_reason = if needs_backoff {
            "error"
        } else if state.cancel.is_cancelled() {
            "shutdown"
        } else if !host.is_at_capacity {
            "capacity_changed"
        } else if poll_deadline.is_some_and(|deadline| clock.now_ms() >= deadline) {
            "poll_due"
        } else {
            "config_disabled"
        };
        events.push(PollLoopEvent::Analytics(
            "tengu_bridge_heartbeat_mode_exited".to_string(),
            json!({ "reason": exit_reason, "heartbeat_cycles": hb_cycles }),
        ));
        if !needs_backoff {
            if exit_reason == "poll_due" {
                events.push(PollLoopEvent::Log(format!(
                    "[bridge:repl] Heartbeat poll_due after {hb_cycles} cycles — falling through to pollForWork"
                )));
            }
            return PollLoopStep::Continue;
        }
    }

    // Shared at-capacity sleep (heartbeat disabled, or backoff after a fatal
    // heartbeat). `replBridge.ts:2107-2140`.
    let sleep_ms = if at_cap_ms > 0 {
        at_cap_ms
    } else {
        poll_config.non_exclusive_heartbeat_interval_ms
    };
    if sleep_ms > 0 {
        let cap = state.capacity_wake.signal();
        let start = clock.now_ms();
        let slept = clock.sleep_ms(sleep_ms, &SleepSignal::new(vec![state.cancel.clone(), cap]));
        if slept {
            let overrun = clock.now_ms() as i64 - start as i64 - sleep_ms as i64;
            if overrun > 60_000 {
                events.push(PollLoopEvent::Log(format!(
                    "[bridge:repl] At-capacity sleep overran by {}s — process suspension detected, forcing one fast-poll cycle",
                    (overrun as f64 / 1000.0).round() as i64
                )));
                events.push(PollLoopEvent::Analytics(
                    "tengu_bridge_repl_suspension_detected".to_string(),
                    json!({ "overrun_ms": overrun }),
                ));
                state.suspension_detected = true;
            }
        }
    }
    PollLoopStep::Continue
}

// ─── Env-based core (`initBridgeCore`, `replBridge.ts:260-1836`) ───────────

/// Project a wrapper [`crate::bridge_init::BridgeMessage`] back into the SDK
/// message `Value` the driver flushes (`toSDKMessages` in the
/// `initBridgeCore` caller). Only the fields the wrapper carries survive:
/// `type`, `isMeta`, `toolUseResult`, `isCompactSummary`, `origin.kind`,
/// and `message.content`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn bridge_message_to_value(message: &crate::bridge_init::BridgeMessage) -> Value {
    let mut object = serde_json::Map::new();
    object.insert(
        "type".to_owned(),
        Value::String(message.message_type.clone()),
    );
    if message.is_meta {
        object.insert("isMeta".to_owned(), Value::Bool(true));
    }
    if message.tool_use_result {
        object.insert("toolUseResult".to_owned(), Value::Bool(true));
    }
    if message.is_compact_summary {
        object.insert("isCompactSummary".to_owned(), Value::Bool(true));
    }
    if let Some(kind) = &message.origin_kind {
        object.insert("origin".to_owned(), serde_json::json!({"kind": kind}));
    }
    let content = match &message.content {
        crate::bridge_init::MessageContent::Text(text) => Value::String(text.clone()),
        crate::bridge_init::MessageContent::Blocks(blocks) => Value::Array(
            blocks
                .iter()
                .map(|block| serde_json::json!({"type": block.block_type, "text": block.text}))
                .collect(),
        ),
        crate::bridge_init::MessageContent::Other => Value::Null,
    };
    object.insert(
        "message".to_owned(),
        serde_json::json!({"content": content}),
    );
    Value::Object(object)
}

/// Convert the wrapper's [`crate::bridge_init::BridgeCoreParams`] into the
/// driver's [`EnvBasedBridgeInit`]. Everything else the driver needs
/// (`BridgeDriverDeps`, `EnvBasedCallbacks`) is assembled by the deps lane;
/// this is the pure data half, kept testable on its own. `initial_messages`
/// are projected back to SDK values with [`bridge_message_to_value`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_env_based_init(
    params: crate::bridge_init::BridgeCoreParams,
    poll_config: PollIntervalConfig,
) -> EnvBasedBridgeInit {
    EnvBasedBridgeInit {
        dir: params.dir.clone(),
        machine_name: params.machine_name.clone(),
        branch: params.branch.clone(),
        git_repo_url: params.git_repo_url.clone(),
        title: params.title.clone(),
        base_url: params.base_url.clone(),
        session_ingress_url: params.session_ingress_url.clone(),
        worker_type: params.worker_type.as_str().to_owned(),
        initial_history_cap: params.initial_history_cap as usize,
        initial_messages: params
            .initial_messages
            .iter()
            .map(bridge_message_to_value)
            .collect(),
        previously_flushed_uuids: params.previously_flushed_uuids.clone().unwrap_or_default(),
        perpetual: params.perpetual,
        initial_sse_sequence_num: 0,
        poll_config,
    }
}

/// Explicit-param input to `initBridgeCore` (`replBridge.ts:91-200`). The
/// wiring lane converts `bridge_init::BridgeCoreParams` into this shape.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvBasedBridgeInit {
    pub dir: String,
    pub machine_name: String,
    pub branch: String,
    pub git_repo_url: Option<String>,
    pub title: String,
    pub base_url: String,
    pub session_ingress_url: String,
    pub worker_type: String,
    pub initial_history_cap: usize,
    pub initial_messages: Vec<Value>,
    pub previously_flushed_uuids: HashSet<String>,
    pub perpetual: bool,
    pub initial_sse_sequence_num: u64,
    pub poll_config: PollIntervalConfig,
}

/// Assemble the production [`BridgeDriverDeps`]: HTTP API + session
/// service + file pointer store + real clock + getrandom UUIDs. The
/// transport factory and the session deps come from the caller, who owns
/// the token/org closures; the token refresh callback refreshes the stored
/// credential best-effort (legacy's `onAuth401`). The ingress-token update
/// hook writes
/// [`crate::remote_transport::update_session_ingress_auth_token`], the
/// process-wide store the v1 transport reads on every POST, so a token
/// refreshed on work receipt or transport connect reaches the next write.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn assemble_driver_deps(
    api_deps: crate::bridge_api::BridgeApiDeps,
    session_service: ProductionSessionService,
    transports: Box<dyn ReplTransportFactory>,
    projects_dir: std::path::PathBuf,
    config_dir: std::path::PathBuf,
    on_debug: Box<dyn FnMut(&str)>,
    get_access_token: Box<dyn FnMut() -> Option<String>>,
) -> BridgeDriverDeps {
    BridgeDriverDeps {
        api: Box::new(HttpDriverApi::new(api_deps)),
        sessions: Box::new(session_service),
        pointer: Box::new(FileBridgePointerStore::new(projects_dir)),
        transports,
        clock: Box::new(RealClock),
        uuid: Box::new(new_uuid_v4),
        get_access_token,
        on_auth_401: Some(Box::new(move |_stale: &str| {
            crate::auth::refresh_stored_oauth(&config_dir, "").is_ok()
        })),
        update_session_ingress_auth_token: Some(Box::new(|token: &str| {
            crate::remote_transport::update_session_ingress_auth_token(token)
        })),
        log_debug: on_debug,
        log_event: Box::new(|_name, _props| {}),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn new_uuid_v4() -> Result<String, String> {
    // Random bytes formatted as v4.
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    ))
}

/// Assemble the env-based callbacks the driver needs from the wrapper's
/// pass-through callbacks. `to_sdk_messages` is the identity projection:
/// the wrapper's messages are already SDK-shaped `Value`s (see
/// [`bridge_message_to_value`]), so legacy's `toSDKMessages` conversion
/// has nothing left to do — that is the recorded limit of this half (the
/// control/attachment reshaping inside `toSDKMessages` is not ported).
/// The title-deriver `on_user_message` callback is the caller's to supply
/// (it needs the `TitleDeriver` + `BridgeDeps` pair); `None` disables
/// title derivation on the driver path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn assemble_env_based_callbacks(
    to_sdk_messages: ToSdkMessages,
    on_user_message: Option<Box<dyn FnMut(&str, &str) -> bool + Send>>,
    on_state_change: Option<Box<dyn FnMut(BridgeState, Option<&str>) + Send>>,
    on_inbound_message: Option<Box<dyn FnMut(&Value) + Send>>,
    on_permission_response: Option<Box<dyn FnMut(&Value) + Send>>,
    control_handlers: Box<dyn ServerControlHandlers + Send>,
) -> EnvBasedCallbacks {
    EnvBasedCallbacks {
        to_sdk_messages,
        on_user_message,
        on_state_change,
        on_inbound_message,
        on_permission_response,
        control_handlers,
        use_ccr_v2_override: false,
    }
}

/// Callbacks the env-based driver wires onto the handle / ingress path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvBasedCallbacks {
    pub to_sdk_messages: ToSdkMessages,
    pub on_user_message: Option<Box<dyn FnMut(&str, &str) -> bool + Send>>,
    pub on_state_change: Option<Box<dyn FnMut(BridgeState, Option<&str>) + Send>>,
    pub on_inbound_message: Option<Box<dyn FnMut(&Value) + Send>>,
    pub on_permission_response: Option<Box<dyn FnMut(&Value) + Send>>,
    pub control_handlers: Box<dyn ServerControlHandlers + Send>,
    /// `CLAUDE_BRIDGE_USE_CCR_V2` ant-dev override (`replBridge.ts:1120`).
    pub use_ccr_v2_override: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
static INIT_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `initBridgeCore` (`replBridge.ts:260`). Returns `None` at every legacy
/// `return null` site (registration failure, session creation failure).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn init_bridge_core(
    mut deps: BridgeDriverDeps,
    params: EnvBasedBridgeInit,
    mut callbacks: EnvBasedCallbacks,
) -> Option<EnvBasedBridgeDriver> {
    use std::sync::atomic::Ordering;

    let seq = INIT_SEQUENCE.fetch_add(1, Ordering::SeqCst) + 1;

    // `bridgePointer` is dynamic-imported in legacy; the store seam is passed
    // in instead. Only 'repl' pointers are reused (`replBridge.ts:303-308`).
    let prior = if params.perpetual {
        deps.pointer
            .read(&params.dir)
            .filter(|pointer| pointer.source == "repl")
    } else {
        None
    };
    let prior_suffix = prior.as_ref().map_or_else(String::new, |pointer| {
        format!(" perpetual prior=env:{}", pointer.environment_id)
    });
    deps.debug(format!(
        "[bridge:repl] initBridgeCore #{seq} starting (initialMessages={}{prior_suffix})",
        params.initial_messages.len()
    ));

    let bridge_id = match (deps.uuid)() {
        Ok(uuid) => uuid,
        Err(err) => {
            deps.debug(format!("[bridge:repl] randomUUID failed: {err}"));
            if let Some(callback) = callbacks.on_state_change.as_mut() {
                callback(BridgeState::Failed, Some(&err));
            }
            return None;
        }
    };
    let environment_uuid = match (deps.uuid)() {
        Ok(uuid) => uuid,
        Err(err) => {
            deps.debug(format!("[bridge:repl] randomUUID failed: {err}"));
            if let Some(callback) = callbacks.on_state_change.as_mut() {
                callback(BridgeState::Failed, Some(&err));
            }
            return None;
        }
    };

    let bridge_config = crate::bridge_api::BridgeConfig {
        dir: params.dir.clone(),
        machine_name: params.machine_name.clone(),
        branch: params.branch.clone(),
        git_repo_url: params.git_repo_url.clone(),
        max_sessions: 1,
        spawn_mode: crate::bridge_api::SpawnMode::SingleSession,
        verbose: false,
        sandbox: false,
        bridge_id,
        worker_type: params.worker_type.clone(),
        environment_id: environment_uuid,
        reuse_environment_id: prior.as_ref().map(|pointer| pointer.environment_id.clone()),
        api_base_url: params.base_url.clone(),
        session_ingress_url: params.session_ingress_url.clone(),
        debug_file: None,
        session_timeout_ms: None,
    };

    // 5. Register bridge environment (`replBridge.ts:334-363`).
    let registered = match deps.api.register_bridge_environment(&bridge_config) {
        Ok(registered) => registered,
        Err(err) => {
            deps.debug(format!(
                "[bridge:repl] Environment registration failed: {}",
                err.message()
            ));
            if prior.is_some() {
                deps.pointer.clear(&params.dir);
            }
            if let Some(callback) = callbacks.on_state_change.as_mut() {
                callback(BridgeState::Failed, Some(err.message()));
            }
            return None;
        }
    };
    let environment_id = registered.environment_id;
    let environment_secret = registered.environment_secret;
    deps.debug(format!(
        "[bridge:repl] Environment registered: {environment_id}"
    ));

    // Perpetual init: reconnect the prior session in place if the env survived.
    let reused_prior_session = match prior.as_ref() {
        Some(pointer) => try_reconnect_in_place(
            &mut deps,
            &environment_id,
            &pointer.environment_id,
            &pointer.session_id,
        ),
        None => false,
    };
    if prior.is_some() && !reused_prior_session {
        deps.pointer.clear(&params.dir);
    }

    // 6. Create (or reuse) the bridge session.
    let mut previously_flushed_uuids = params.previously_flushed_uuids.clone();
    let current_session_id;
    if let (true, Some(pointer)) = (reused_prior_session, prior.as_ref()) {
        current_session_id = pointer.session_id.clone();
        deps.debug(format!(
            "[bridge:repl] Perpetual session reused: {current_session_id}"
        ));
        for message in &params.initial_messages {
            if let Some(uuid) = message.get("uuid").and_then(Value::as_str) {
                previously_flushed_uuids.insert(uuid.to_string());
            }
        }
    } else {
        let created = deps.sessions.create_session(&CreateSessionOptions {
            environment_id: environment_id.clone(),
            title: params.title.clone(),
            git_repo_url: params.git_repo_url.clone(),
            branch: params.branch.clone(),
            timeout_ms: 15_000,
        });
        let Some(created) = created else {
            deps.debug(
                "[bridge:repl] Session creation failed, deregistering environment".to_string(),
            );
            deps.event("tengu_bridge_repl_session_failed", json!({}));
            let _ = deps.api.deregister_environment(&environment_id);
            if let Some(callback) = callbacks.on_state_change.as_mut() {
                callback(BridgeState::Failed, Some("Session creation failed"));
            }
            return None;
        };
        current_session_id = created;
        deps.debug(format!(
            "[bridge:repl] Session created: {current_session_id}"
        ));
    }

    // Crash-recovery pointer (`replBridge.ts:459-467`).
    deps.pointer.write(
        &params.dir,
        &BridgePointerRecord {
            session_id: current_session_id.clone(),
            environment_id: environment_id.clone(),
            source: "repl".to_string(),
        },
    );
    deps.event(
        "tengu_bridge_repl_started",
        json!({ "has_initial_messages": !params.initial_messages.is_empty() }),
    );

    let initial_message_uuids: Vec<String> = params
        .initial_messages
        .iter()
        .filter_map(|message| message.get("uuid").and_then(Value::as_str))
        .map(str::to_string)
        .collect();

    let handle = BridgeHandle::new(BridgeHandleInit {
        bridge_session_id: current_session_id.clone(),
        environment_id: environment_id.clone(),
        session_ingress_url: params.session_ingress_url.clone(),
        initial_message_uuids,
        // `replBridge.ts:518`, `:527` — env-based ring is always 2000.
        uuid_dedup_capacity: 2000,
        env_less: false,
        to_sdk_messages: callbacks.to_sdk_messages,
        on_user_message: callbacks.on_user_message,
        on_state_change: callbacks.on_state_change,
    });

    let keep_alive_interval = params.poll_config.session_keepalive_interval_v2_ms;
    let perpetual = params.perpetual;
    let last_transport_sequence_num = if reused_prior_session {
        params.initial_sse_sequence_num
    } else {
        0
    };
    let now = deps.clock.now_ms();

    let mut driver = EnvBasedBridgeDriver {
        deps,
        params,
        on_inbound_message: callbacks.on_inbound_message,
        on_permission_response: callbacks.on_permission_response,
        control_handlers: callbacks.control_handlers,
        use_ccr_v2_override: callbacks.use_ccr_v2_override,
        use_ccr_v2: false,
        handle,
        bridge_config,
        environment_id,
        environment_secret,
        current_session_id,
        current_work_id: None,
        current_ingress_token: None,
        previously_flushed_uuids,
        last_transport_sequence_num,
        poll_state: PollLoopState::default(),
        reconnect_attempts: EnvironmentRecreationCounter::default(),
        reconnect_in_progress: false,
        v2_generation: 0,
        initial_flush_done: false,
        teardown_started: false,
        keep_alive_next_ms: if keep_alive_interval > 0 {
            Some(now.saturating_add(keep_alive_interval))
        } else {
            None
        },
        pointer_refresh_next_ms: if perpetual {
            Some(now.saturating_add(60 * 60_000))
        } else {
            None
        },
    };
    driver.log(format!(
        "[bridge:repl] Ready: env={} session={}",
        driver.environment_id, driver.current_session_id
    ));
    driver.notify_state(BridgeState::Ready, None);
    Some(driver)
}

/// `tryReconnectInPlace` (`replBridge.ts:381-419`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn try_reconnect_in_place(
    deps: &mut BridgeDriverDeps,
    environment_id: &str,
    requested_env_id: &str,
    session_id: &str,
) -> bool {
    if environment_id != requested_env_id {
        deps.debug(format!(
            "[bridge:repl] Env mismatch (requested {requested_env_id}, got {environment_id}) — cannot reconnect in place"
        ));
        return false;
    }
    let infra_id = to_infra_session_id(session_id);
    let mut candidates = vec![session_id.to_string()];
    if infra_id != session_id {
        candidates.push(infra_id);
    }
    for id in candidates {
        match deps.api.reconnect_session(environment_id, &id) {
            Ok(()) => {
                deps.debug(format!(
                    "[bridge:repl] Reconnected session {id} in place on env {environment_id}"
                ));
                return true;
            }
            Err(err) => deps.debug(format!(
                "[bridge:repl] reconnectSession({id}) failed: {}",
                err.message()
            )),
        }
    }
    deps.debug(
        "[bridge:repl] reconnectSession exhausted — falling through to fresh session".to_string(),
    );
    false
}

/// The env-based driver returned by [`init_bridge_core`]. The poll loop is
/// pumped by [`EnvBasedBridgeDriver::poll_step`]; transport callbacks arrive
/// through the `on_transport_*` entry points (the callback-wiring seam).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvBasedBridgeDriver {
    deps: BridgeDriverDeps,
    params: EnvBasedBridgeInit,
    on_inbound_message: Option<Box<dyn FnMut(&Value) + Send>>,
    on_permission_response: Option<Box<dyn FnMut(&Value) + Send>>,
    control_handlers: Box<dyn ServerControlHandlers + Send>,
    use_ccr_v2_override: bool,
    use_ccr_v2: bool,
    handle: BridgeHandle,
    bridge_config: crate::bridge_api::BridgeConfig,
    environment_id: String,
    environment_secret: String,
    current_session_id: String,
    current_work_id: Option<String>,
    current_ingress_token: Option<String>,
    previously_flushed_uuids: HashSet<String>,
    last_transport_sequence_num: u64,
    pub poll_state: PollLoopState,
    /// Init-scope recreation counter (`replBridge.ts:583`) — separate from the
    /// poll loop's counter (`replBridge.ts:1871`), as in legacy.
    reconnect_attempts: EnvironmentRecreationCounter,
    reconnect_in_progress: bool,
    v2_generation: u64,
    initial_flush_done: bool,
    teardown_started: bool,
    keep_alive_next_ms: Option<u64>,
    pointer_refresh_next_ms: Option<u64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl EnvBasedBridgeDriver {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn handle(&self) -> &BridgeHandle {
        &self.handle
    }

    pub fn environment_id(&self) -> &str {
        &self.environment_id
    }

    pub fn environment_secret(&self) -> &str {
        &self.environment_secret
    }

    pub fn current_session_id(&self) -> &str {
        &self.current_session_id
    }

    pub fn is_torn_down(&self) -> bool {
        self.teardown_started
    }

    pub fn get_sse_sequence_num(&self) -> u64 {
        self.handle
            .get_sse_sequence_num()
            .max(self.last_transport_sequence_num)
    }

    fn log(&mut self, message: impl AsRef<str>) {
        self.deps.debug(message);
    }

    fn event(&mut self, name: &str, props: Value) {
        self.deps.event(name, props);
    }

    pub fn notify_state(&self, state: BridgeState, detail: Option<&str>) {
        self.handle.notify_state(state, detail);
    }

    pub fn wake_poll_loop(&self) {
        self.poll_state.capacity_wake.wake();
    }

    pub fn drain_flush_gate(&mut self) {
        if let HandleOutcome::Failed(err) = self.handle.drain_flush_gate() {
            self.log(format!("[bridge:repl] Drained write failed: {err}"));
        }
    }

    /// Wake the poll loop early when the transport is lost
    /// (`replBridge.ts:1140`, `:1183`).
    pub fn abort_poll_loop(&self) {
        self.poll_state.cancel.cancel();
    }

    fn host_state(&self) -> PollLoopHostState {
        PollLoopHostState {
            credentials: (self.environment_id.clone(), self.environment_secret.clone()),
            poll_config: self.params.poll_config.clone(),
            is_at_capacity: self.handle.has_transport(),
            ws_state: self.handle.transport_state_label(),
            heartbeat_info: match (&self.current_work_id, &self.current_ingress_token) {
                (Some(work_id), Some(token)) => Some(HeartbeatInfo {
                    environment_id: self.environment_id.clone(),
                    work_id: work_id.clone(),
                    session_token: token.clone(),
                }),
                _ => None,
            },
            has_environment_lost: true,
            has_heartbeat_fatal_handler: true,
        }
    }

    /// One poll-loop iteration. Handles the environment-lost reconnect inline so
    /// callers (and tests) see the same `Continue`/`Stop` contract.
    pub fn poll_step(&mut self) -> PollLoopStep {
        if self.poll_state.aborted() {
            return PollLoopStep::Stop;
        }
        let host = self.host_state();
        let (step, events) = poll_loop_step(
            &mut self.poll_state,
            &mut *self.deps.api,
            &mut *self.deps.clock,
            &host,
        );
        self.apply_poll_events(events);
        match step {
            PollLoopStep::EnvironmentLost => {
                if self.poll_state.aborted() {
                    return PollLoopStep::Stop;
                }
                if self.do_reconnect() {
                    self.notify_state(BridgeState::Ready, None);
                    PollLoopStep::Continue
                } else {
                    self.notify_state(
                        BridgeState::Failed,
                        Some("Environment deleted and re-registration failed"),
                    );
                    self.trigger_teardown();
                    PollLoopStep::Stop
                }
            }
            other => other,
        }
    }

    fn apply_poll_events(&mut self, events: Vec<PollLoopEvent>) {
        for event in events {
            match event {
                PollLoopEvent::StateChange(state, detail) => {
                    self.notify_state(state, detail.as_deref());
                }
                PollLoopEvent::WorkReceived {
                    session_id,
                    ingress_token,
                    work_id,
                    use_code_sessions,
                } => {
                    if let Err(err) = self.on_work_received(
                        &session_id,
                        &ingress_token,
                        &work_id,
                        use_code_sessions,
                    ) {
                        self.on_work_received_error(err);
                    }
                }
                PollLoopEvent::HeartbeatFatal(fatal) => self.on_heartbeat_fatal(&fatal),
                PollLoopEvent::FatalError => self.trigger_teardown(),
                PollLoopEvent::Log(message) => self.log(message),
                PollLoopEvent::Analytics(name, props) => self.event(&name, props),
            }
        }
    }

    /// `onWorkReceived` (`replBridge.ts:1086-1505`).
    pub fn on_work_received(
        &mut self,
        work_session_id: &str,
        ingress_token: &str,
        work_id: &str,
        server_use_ccr_v2: bool,
    ) -> Result<(), String> {
        if self.handle.transport_connected_status() {
            self.log(format!(
                "[bridge:repl] Work received while transport connected, replacing with fresh token (workId={work_id})"
            ));
        }
        self.log(format!(
            "[bridge:repl] Work received: workId={work_id} workSessionId={work_session_id} currentSessionId={} match={}",
            self.current_session_id,
            same_session_id(work_session_id, &self.current_session_id)
        ));
        // Refresh the crash-recovery pointer's mtime on every dispatch.
        self.deps.pointer.write(
            &self.params.dir,
            &BridgePointerRecord {
                session_id: self.current_session_id.clone(),
                environment_id: self.environment_id.clone(),
                source: "repl".to_string(),
            },
        );
        if !same_session_id(work_session_id, &self.current_session_id) {
            self.log(format!(
                "[bridge:repl] Rejecting foreign session: expected={} got={work_session_id}",
                self.current_session_id
            ));
            return Ok(());
        }

        self.current_work_id = Some(work_id.to_string());
        self.current_ingress_token = Some(ingress_token.to_string());

        self.use_ccr_v2 = server_use_ccr_v2 || self.use_ccr_v2_override;

        let mut v1_oauth_token = None;
        if !self.use_ccr_v2 {
            match self.deps.access_token().filter(|token| !token.is_empty()) {
                Some(token) => {
                    if let Some(update) = self.deps.update_session_ingress_auth_token.as_mut() {
                        update(&token);
                    }
                    v1_oauth_token = Some(token);
                }
                None => {
                    self.log(
                        "[bridge:repl] No OAuth token available for session ingress, skipping work",
                    );
                    return Ok(());
                }
            }
        }
        self.event("tengu_bridge_repl_work_received", json!({}));

        // Close the previous transport. Nullify before close so the close
        // callback cannot mistake a programmatic close for a clean end.
        if let Some(mut old_transport) = self.handle.take_transport() {
            let old_seq = old_transport.get_last_sequence_num();
            if old_seq > self.last_transport_sequence_num {
                self.last_transport_sequence_num = old_seq;
            }
            old_transport.close();
        }
        self.handle.deactivate_flush_gate();

        // Bump unconditionally — any new transport invalidates an in-flight
        // v2 handshake (`replBridge.ts:1355`).
        self.v2_generation += 1;
        self.initial_flush_done = false;

        if self.use_ccr_v2 {
            let session_url = build_ccr_v2_sdk_url(&self.params.base_url, work_session_id);
            self.log(format!(
                "[bridge:repl] CCR v2: sessionUrl={session_url} session={work_session_id} gen={}",
                self.v2_generation
            ));
            let this_gen = self.v2_generation;
            let defaults = EnvLessBridgeConfig::default();
            let options = V2TransportOptions {
                session_url,
                ingress_token: ingress_token.to_string(),
                session_id: work_session_id.to_string(),
                epoch: None,
                initial_sequence_num: self.last_transport_sequence_num,
                heartbeat_interval_ms: defaults.heartbeat_interval_ms,
                heartbeat_jitter_fraction: defaults.heartbeat_jitter_fraction,
                outbound_only: false,
            };
            match self.deps.transports.create_v2(options) {
                Ok(transport) => {
                    if self.poll_state.aborted() {
                        let mut transport = transport;
                        transport.close();
                        return Ok(());
                    }
                    if this_gen != self.v2_generation {
                        self.log(format!(
                            "[bridge:repl] CCR v2: discarding stale handshake gen={this_gen} current={}",
                            self.v2_generation
                        ));
                        let mut transport = transport;
                        transport.close();
                        return Ok(());
                    }
                    self.wire_transport(transport);
                }
                Err(err) => {
                    self.log(format!(
                        "[bridge:repl] CCR v2: createV2ReplTransport failed: {err}"
                    ));
                    self.event("tengu_bridge_repl_ccr_v2_init_failed", json!({}));
                    if this_gen != self.v2_generation {
                        return Ok(());
                    }
                    if let Some(work) = self.current_work_id.clone() {
                        if let Err(stop_err) =
                            self.deps.api.stop_work(&self.environment_id, &work, false)
                        {
                            self.log(format!(
                                "[bridge:repl] stopWork after v2 init failure: {}",
                                stop_err.message()
                            ));
                        }
                        self.current_work_id = None;
                        self.current_ingress_token = None;
                    }
                    self.wake_poll_loop();
                }
            }
        } else {
            let ws_url = build_sdk_url(&self.params.session_ingress_url, work_session_id);
            self.log(format!("[bridge:repl] Ingress URL: {ws_url}"));
            self.log(format!(
                "[bridge:repl] Creating HybridTransport: session={work_session_id}"
            ));
            let options = V1TransportOptions {
                ws_url,
                oauth_token: v1_oauth_token.unwrap_or_default(),
                session_id: work_session_id.to_string(),
                // Bridge-only retry cap (`replBridge.ts:1487-1500`).
                max_consecutive_failures: 50,
                is_bridge: true,
            };
            match self.deps.transports.create_v1(options) {
                Ok(transport) => self.wire_transport(transport),
                Err(err) => return Err(format!("createV1ReplTransport failed: {err}")),
            }
        }
        Ok(())
    }

    /// A work-dispatch handler failure maps onto the poll loop's retryable
    /// error path (legacy: a throw inside the try block).
    fn on_work_received_error(&mut self, message: String) {
        self.log(format!("[bridge:repl] Work handling failed: {message}"));
        let now = self.deps.clock.now_ms();
        let update = self.poll_state.budget.on_error(now);
        self.notify_state(BridgeState::Reconnecting, Some(&message));
        self.deps.clock.sleep_ms(
            update.backoff_ms,
            &SleepSignal::new(vec![self.poll_state.cancel.clone()]),
        );
    }

    /// Driver-facing wrapper for [`try_reconnect_in_place`].
    pub fn try_reconnect_in_place(&mut self, requested_env_id: &str, session_id: &str) -> bool {
        let environment_id = self.environment_id.clone();
        try_reconnect_in_place(
            &mut self.deps,
            &environment_id,
            requested_env_id,
            session_id,
        )
    }

    /// `wireTransport` (`replBridge.ts:1170-1352`).
    fn wire_transport(&mut self, transport: Box<dyn ReplBridgeTransport>) {
        let _ = self.handle.install_transport(transport);
        if !self.initial_flush_done && !self.params.initial_messages.is_empty() {
            self.handle.start_flush_gate();
        }
        self.handle.connect_transport();
    }

    /// `setOnConnect` (`replBridge.ts:1174-1330`).
    pub fn on_transport_connect(&mut self) {
        if !self.handle.has_transport() {
            return;
        }
        self.log("[bridge:repl] Ingress transport connected");
        self.event("tengu_bridge_repl_ws_connected", json!({}));

        // v1 refresh: keep the POST auth token fresh. v2 stores the JWT
        // itself (`replBridge.ts:1189-1197`).
        if !self.use_ccr_v2
            && let Some(token) = self.deps.access_token().filter(|token| !token.is_empty())
            && let Some(update) = self.deps.update_session_ingress_auth_token.as_mut()
        {
            update(&token);
        }

        self.teardown_started = false;

        if !self.initial_flush_done && !self.params.initial_messages.is_empty() {
            self.initial_flush_done = true;
            let flush = select_initial_flush(
                &self.params.initial_messages,
                self.params.initial_history_cap,
                Some(&self.previously_flushed_uuids),
            );
            if flush.was_capped {
                self.log(format!(
                    "[bridge:repl] Capped initial flush: {} -> {} (cap={})",
                    flush.eligible_count,
                    flush.messages.len(),
                    self.params.initial_history_cap
                ));
                self.event(
                    "tengu_bridge_repl_history_capped",
                    json!({
                        "eligible_count": flush.eligible_count,
                        "capped_count": flush.messages.len(),
                    }),
                );
            }
            let sdk_messages = self.handle.convert_to_sdk(&flush.messages);
            if sdk_messages.is_empty() {
                // Everything was already flushed; no POST needed.
                self.drain_flush_gate();
                self.notify_state(BridgeState::Connected, None);
                return;
            }
            self.log(format!(
                "[bridge:repl] Flushing {} initial message(s) via transport",
                sdk_messages.len()
            ));
            let events = build_events(&sdk_messages, &self.current_session_id);
            let drops_before = self.handle.dropped_batch_count();
            let written = self.handle.write_batch_raw(events);
            let drops_after = self.handle.dropped_batch_count();
            if drops_after > drops_before {
                self.log(format!(
                    "[bridge:repl] Initial flush dropped {} batch(es) — not marking {} UUID(s) as flushed",
                    drops_after - drops_before,
                    sdk_messages.len()
                ));
            } else if let Err(err) = written {
                self.log(format!("[bridge:repl] Initial flush failed: {err}"));
            } else {
                for sdk_message in &sdk_messages {
                    if let Some(uuid) = sdk_message.get("uuid").and_then(Value::as_str) {
                        self.previously_flushed_uuids.insert(uuid.to_string());
                    }
                }
            }
            // The transport cannot be swapped mid-flush in a synchronous port.
            self.drain_flush_gate();
            self.notify_state(BridgeState::Connected, None);
        } else if !self.handle.flush_gate_active() {
            self.notify_state(BridgeState::Connected, None);
        }
    }

    /// `setOnData` (`replBridge.ts:1326-1334`).
    pub fn on_transport_data(&mut self, data: &str) {
        let action = self.handle.process_ingress(data);
        match action {
            IngressAction::UserMessage(message) => {
                if let Some(callback) = self.on_inbound_message.as_mut() {
                    callback(&message);
                }
            }
            IngressAction::PermissionResponse(response) => {
                if let Some(callback) = self.on_permission_response.as_mut() {
                    callback(&response);
                }
            }
            IngressAction::ControlRequest(request) => {
                let frame = {
                    let context = ControlRequestContext {
                        session_id: &self.current_session_id,
                        transport_configured: self.handle.has_transport(),
                        outbound_only: false,
                    };
                    handle_server_control_request(&request, &context, &mut *self.control_handlers)
                };
                if let Some(frame) = frame {
                    if let HandleOutcome::Failed(err) = self.handle.write_frame(frame) {
                        self.log(format!(
                            "[bridge:repl] Failed to write control_response: {err}"
                        ));
                    }
                }
            }
            IngressAction::IgnoredEcho { typ, uuid } => self.log(format!(
                "[bridge:repl] Ignoring echo of own message type={typ} uuid={uuid}"
            )),
            IngressAction::IgnoredRedelivered { typ, uuid } => self.log(format!(
                "[bridge:repl] Ignoring re-delivered message type={typ} uuid={uuid}"
            )),
            IngressAction::IgnoredNonUser { typ } => self.log(format!(
                "[bridge:repl] Ignoring non-user message type={typ}"
            )),
            IngressAction::IgnoredUnknown => {
                self.log("[bridge:repl] Ignoring unknown ingress message");
            }
            IngressAction::ParseError(err) => self.log(format!(
                "[bridge:repl] Failed to parse ingress message: {err}"
            )),
        }
    }

    /// `handleTransportPermanentClose` (`replBridge.ts:887-961`).
    pub fn on_transport_close(&mut self, close_code: Option<i64>) {
        self.log(format!(
            "[bridge:repl] Transport permanently closed: code={}",
            js_optional_number(close_code)
        ));
        self.event("tengu_bridge_repl_ws_closed", json!({ "code": close_code }));
        self.handle.capture_live_sequence();
        self.last_transport_sequence_num = self.handle.last_transport_sequence_num();
        let _ = self.handle.take_transport();
        self.wake_poll_loop();
        let dropped = self.handle.drop_flush_gate();
        if dropped > 0 {
            self.log(format!(
                "[bridge:repl] Dropping {dropped} pending message(s) on transport close (code={})",
                js_optional_number(close_code)
            ));
        }
        match classify_permanent_close(close_code) {
            PermanentClosePlan::SessionEnded => {
                self.notify_state(BridgeState::Failed, Some("session ended"));
                self.poll_state.cancel.cancel();
                self.trigger_teardown();
            }
            PermanentClosePlan::EnvironmentReconnect { detail } => {
                self.notify_state(BridgeState::Reconnecting, Some(&detail));
                self.log(format!(
                    "[bridge:repl] Transport reconnect budget exhausted (code={}), attempting env reconnect",
                    js_optional_number(close_code)
                ));
                if self.do_reconnect() {
                    return;
                }
                if self.poll_state.cancel.is_cancelled() {
                    return;
                }
                self.log(
                    "[bridge:repl] reconnectEnvironmentWithSession resolved false — tearing down",
                );
                self.event(
                    "tengu_bridge_repl_reconnect_failed",
                    json!({ "close_code": close_code }),
                );
                self.notify_state(BridgeState::Failed, Some("reconnection failed"));
                self.trigger_teardown();
            }
        }
    }

    /// `onHeartbeatFatal` (`replBridge.ts:1030-1084`).
    pub fn on_heartbeat_fatal(&mut self, fatal: &BridgeFatalError) {
        self.log(format!(
            "[bridge:repl] heartbeatWork fatal (status={}) — tearing down work item for fast re-dispatch",
            fatal.status
        ));
        if let Some(mut transport) = self.handle.take_transport() {
            let seq = transport.get_last_sequence_num();
            if seq > self.last_transport_sequence_num {
                self.last_transport_sequence_num = seq;
            }
            transport.close();
        }
        self.handle.drop_flush_gate();
        if let Some(work) = self.current_work_id.clone() {
            if let Err(err) = self.deps.api.stop_work(&self.environment_id, &work, false) {
                self.log(format!(
                    "[bridge:repl] stopWork after heartbeat fatal: {}",
                    err.message()
                ));
            }
        }
        self.current_work_id = None;
        self.current_ingress_token = None;
        self.wake_poll_loop();
        let (state, detail) = heartbeat_fatal_state();
        self.notify_state(state, Some(detail));
    }

    /// `reconnectEnvironmentWithSession` (`replBridge.ts:605-841`).
    pub fn do_reconnect(&mut self) -> bool {
        if self.reconnect_in_progress {
            // Synchronous port: no concurrent caller can share the legacy
            // promise; treat re-entry as a refusal instead of recursing.
            self.log("[bridge:repl] Reconnect already in progress, skipping");
            return false;
        }
        self.reconnect_in_progress = true;
        let result = self.do_reconnect_inner();
        self.reconnect_in_progress = false;
        result
    }

    fn do_reconnect_inner(&mut self) -> bool {
        if !self.reconnect_attempts.attempt() {
            self.log(format!(
                "[bridge:repl] Environment reconnect limit reached ({MAX_ENVIRONMENT_RECREATIONS}), giving up"
            ));
            return false;
        }
        // Invalidate any in-flight v2 handshake.
        self.v2_generation += 1;
        self.log(format!(
            "[bridge:repl] Reconnecting after env lost (attempt {}/{MAX_ENVIRONMENT_RECREATIONS})",
            self.reconnect_attempts.count()
        ));

        if let Some(mut transport) = self.handle.take_transport() {
            let seq = transport.get_last_sequence_num();
            if seq > self.last_transport_sequence_num {
                self.last_transport_sequence_num = seq;
            }
            transport.close();
        }
        self.wake_poll_loop();
        self.handle.drop_flush_gate();

        if let Some(work) = self.current_work_id.clone() {
            if let Err(err) = self.deps.api.stop_work(&self.environment_id, &work, false) {
                self.log(format!(
                    "[bridge:repl] stopWork during reconnect failed: {}",
                    err.message()
                ));
            }
            self.current_work_id = None;
            self.current_ingress_token = None;
        }

        if self.poll_state.aborted() {
            self.log("[bridge:repl] Reconnect aborted by teardown");
            return false;
        }

        // Strategy 1: idempotent re-register with the server-issued env ID.
        let requested_env_id = self.environment_id.clone();
        self.bridge_config.reuse_environment_id = Some(requested_env_id.clone());
        let registered = self
            .deps
            .api
            .register_bridge_environment(&self.bridge_config);
        self.bridge_config.reuse_environment_id = None;
        match registered {
            Ok(registered) => {
                self.environment_id = registered.environment_id;
                self.environment_secret = registered.environment_secret;
            }
            Err(err) => {
                self.log(format!(
                    "[bridge:repl] Environment re-registration failed: {}",
                    err.message()
                ));
                return false;
            }
        }
        self.log(format!(
            "[bridge:repl] Re-registered: requested={requested_env_id} got={}",
            self.environment_id
        ));

        if self.poll_state.aborted() {
            self.log("[bridge:repl] Reconnect aborted after env registration, cleaning up");
            let _ = self.deps.api.deregister_environment(&self.environment_id);
            return false;
        }

        if self.handle.has_transport() {
            self.log(
                "[bridge:repl] Poll loop recovered during registerBridgeEnvironment await — deferring to it",
            );
            self.reconnect_attempts.reset();
            return true;
        }

        let same_session = self.current_session_id.clone();
        if self.try_reconnect_in_place(&requested_env_id.clone(), &same_session) {
            self.event("tengu_bridge_repl_reconnected_in_place", json!({}));
            self.reconnect_attempts.reset();
            return true;
        }
        if self.environment_id != requested_env_id {
            self.event("tengu_bridge_repl_env_expired_fresh_session", json!({}));
        }

        // Strategy 2: fresh session on the now-registered environment.
        self.deps.sessions.archive_session(&self.current_session_id);

        if self.poll_state.aborted() {
            self.log("[bridge:repl] Reconnect aborted after archive, cleaning up");
            let _ = self.deps.api.deregister_environment(&self.environment_id);
            return false;
        }

        let current_title = self.deps.sessions.current_title();
        let created = self.deps.sessions.create_session(&CreateSessionOptions {
            environment_id: self.environment_id.clone(),
            title: current_title,
            git_repo_url: self.params.git_repo_url.clone(),
            branch: self.params.branch.clone(),
            timeout_ms: 15_000,
        });
        let Some(new_session_id) = created else {
            self.log("[bridge:repl] Session creation failed during reconnection");
            return false;
        };

        if self.poll_state.aborted() {
            self.log("[bridge:repl] Reconnect aborted after session creation, cleaning up");
            self.deps.sessions.archive_session(&new_session_id);
            return false;
        }

        self.current_session_id = new_session_id;
        let compat_id = to_compat_session_id(&self.current_session_id);
        self.deps.sessions.update_session_bridge_id(&compat_id);
        // Reset per-session transport state immediately after the swap.
        self.last_transport_sequence_num = 0;
        self.handle.recent_inbound_clear();
        self.handle.reset_user_message_callback();
        self.log(format!(
            "[bridge:repl] Re-created session: {}",
            self.current_session_id
        ));
        self.deps.pointer.write(
            &self.params.dir,
            &BridgePointerRecord {
                session_id: self.current_session_id.clone(),
                environment_id: self.environment_id.clone(),
                source: "repl".to_string(),
            },
        );
        self.previously_flushed_uuids.clear();
        self.reconnect_attempts.reset();
        true
    }

    /// `triggerTeardown` (`replBridge.ts:874-876`).
    pub fn trigger_teardown(&mut self) {
        self.teardown();
    }

    /// `doTeardownImpl` (`replBridge.ts:1570-1682`).
    pub fn teardown(&mut self) {
        if self.teardown_started {
            self.log(format!(
                "[bridge:repl] Teardown already in progress, skipping duplicate call env={} session={}",
                self.environment_id, self.current_session_id
            ));
            return;
        }
        self.teardown_started = true;
        let teardown_start = self.deps.clock.now_ms();
        self.log(format!(
            "[bridge:repl] Teardown starting: env={} session={} workId={} transportState={}",
            self.environment_id,
            self.current_session_id,
            self.current_work_id.as_deref().unwrap_or("none"),
            self.handle.transport_state_label()
        ));
        self.keep_alive_next_ms = None;
        self.pointer_refresh_next_ms = None;
        self.poll_state.cancel.cancel();
        self.log("[bridge:repl] Teardown: poll loop aborted");

        // Capture the live seq BEFORE close; explicit close never fires onClose.
        self.handle.capture_live_sequence();
        self.last_transport_sequence_num = self.handle.last_transport_sequence_num();

        if self.params.perpetual {
            // LOCAL-ONLY: no result, no stopWork, no close.
            let _ = self.handle.take_transport();
            self.handle.drop_flush_gate();
            self.deps.pointer.write(
                &self.params.dir,
                &BridgePointerRecord {
                    session_id: self.current_session_id.clone(),
                    environment_id: self.environment_id.clone(),
                    source: "repl".to_string(),
                },
            );
            let duration = self.deps.clock.now_ms().saturating_sub(teardown_start);
            self.log(format!(
                "[bridge:repl] Teardown (perpetual): leaving env={} session={} alive on server, duration={duration}ms",
                self.environment_id, self.current_session_id
            ));
            return;
        }

        let mut teardown_transport = self.handle.take_transport();
        self.handle.drop_flush_gate();
        if let Some(transport) = teardown_transport.as_mut() {
            match make_result_message(&self.current_session_id) {
                Ok(message) => {
                    if let Err(err) = transport.write(message) {
                        self.log(format!("[bridge:repl] Teardown result write failed: {err}"));
                    }
                }
                Err(err) => self.log(format!(
                    "[bridge:repl] Teardown result message failed: {err}"
                )),
            }
        }

        if let Some(work) = self.current_work_id.clone() {
            match self.deps.api.stop_work(&self.environment_id, &work, true) {
                Ok(()) => self.log("[bridge:repl] Teardown: stopWork completed"),
                Err(err) => self.log(format!(
                    "[bridge:repl] Teardown stopWork failed: {}",
                    err.message()
                )),
            }
        }
        // Legacy runs stopWork and archiveSession in parallel
        // (`replBridge.ts:1614`); the synchronous port runs them in sequence.
        self.deps.sessions.archive_session(&self.current_session_id);

        if let Some(mut transport) = teardown_transport.take() {
            transport.close();
            self.log("[bridge:repl] Teardown: transport closed");
        }

        if let Err(err) = self.deps.api.deregister_environment(&self.environment_id) {
            self.log(format!(
                "[bridge:repl] Teardown deregister failed: {}",
                err.message()
            ));
        }
        self.deps.pointer.clear(&self.params.dir);
        let duration = self.deps.clock.now_ms().saturating_sub(teardown_start);
        self.log(format!(
            "[bridge:repl] Teardown complete: env={} duration={duration}ms",
            self.environment_id
        ));
    }

    /// `onUserMessage` policy was not involved; this mirrors the legacy
    /// per-callback reset after a session swap. Exposed for tests.
    pub fn reset_title_callback(&self) {
        self.handle.reset_user_message_callback();
    }

    /// Hourly perpetual pointer refresh (`replBridge.ts:1512-1526`). Returns
    /// `true` when a refresh ran (so a runner can assert the tick fired).
    pub fn tick_pointer_refresh(&mut self) -> bool {
        let Some(deadline) = self.pointer_refresh_next_ms else {
            return false;
        };
        let now = self.deps.clock.now_ms();
        if now < deadline {
            return false;
        }
        self.pointer_refresh_next_ms = Some(now.saturating_add(60 * 60_000));
        // Skip while doReconnect owns the IDs (`replBridge.ts:1518`).
        if self.reconnect_in_progress {
            return true;
        }
        self.deps.pointer.write(
            &self.params.dir,
            &BridgePointerRecord {
                session_id: self.current_session_id.clone(),
                environment_id: self.environment_id.clone(),
                source: "repl".to_string(),
            },
        );
        true
    }

    /// `session_keepalive_interval_v2_ms` timer (`replBridge.ts:1528-1553`).
    pub fn tick_keep_alive(&mut self) -> bool {
        let Some(deadline) = self.keep_alive_next_ms else {
            return false;
        };
        let now = self.deps.clock.now_ms();
        if now < deadline {
            return false;
        }
        self.keep_alive_next_ms =
            Some(now.saturating_add(self.params.poll_config.session_keepalive_interval_v2_ms));
        if !self.handle.has_transport() {
            return true;
        }
        self.log("[bridge:repl] keep_alive sent");
        if let HandleOutcome::Failed(err) = self.handle.write_frame(json!({ "type": "keep_alive" }))
        {
            self.log(format!("[bridge:repl] keep_alive write failed: {err}"));
        }
        true
    }

    /// Next pointer-refresh deadline (milliseconds), for the runner.
    pub fn pointer_refresh_deadline_ms(&self) -> Option<u64> {
        self.pointer_refresh_next_ms
    }

    /// Next keep-alive deadline (milliseconds), for the runner.
    pub fn keep_alive_deadline_ms(&self) -> Option<u64> {
        self.keep_alive_next_ms
    }

    // ── Handle ops (`replBridge.ts:1684-1832`) ──────────────────────────────

    pub fn write_messages(&self, messages: &[Value]) -> HandleOutcome {
        self.handle.write_messages(messages)
    }

    pub fn write_sdk_messages(&self, messages: &[Value]) -> HandleOutcome {
        self.handle.write_sdk_messages(messages)
    }

    pub fn send_control_request(&self, request: &Value) -> HandleOutcome {
        self.handle.send_control_request(request)
    }

    pub fn send_control_response(&self, response: &Value) -> HandleOutcome {
        self.handle.send_control_response(response)
    }

    pub fn send_control_cancel_request(&self, request_id: &str) -> HandleOutcome {
        self.handle.send_control_cancel_request(request_id)
    }

    pub fn send_result(&self) -> HandleOutcome {
        self.handle.send_result()
    }
}

// ─── Env-less core (`initEnvLessBridgeCore`, `remoteBridgeCore.ts:122-812`) ──

/// `EnvLessBridgeParams` (`remoteBridgeCore.ts:88-119`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvLessBridgeInit {
    pub base_url: String,
    pub org_uuid: String,
    pub title: String,
    pub initial_history_cap: usize,
    pub initial_messages: Vec<Value>,
    pub outbound_only: bool,
    pub tags: Vec<String>,
    pub cfg: EnvLessBridgeConfig,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvLessCallbacks {
    pub to_sdk_messages: ToSdkMessages,
    pub on_user_message: Option<Box<dyn FnMut(&str, &str) -> bool + Send>>,
    pub on_state_change: Option<Box<dyn FnMut(BridgeState, Option<&str>) + Send>>,
    pub on_inbound_message: Option<Box<dyn FnMut(&Value) + Send>>,
    pub on_permission_response: Option<Box<dyn FnMut(&Value) + Send>>,
    pub control_handlers: Box<dyn ServerControlHandlers + Send>,
}

/// `withRetry` (`remoteBridgeCore.ts:890-916`) — exponential backoff + jitter.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn with_retry<T>(
    cfg: &EnvLessBridgeConfig,
    clock: &mut dyn BridgeClock,
    log: &mut dyn FnMut(&str),
    label: &str,
    mut attempt: impl FnMut() -> Option<T>,
) -> Option<T> {
    let max = cfg.init_retry_max_attempts.max(1);
    for attempt_index in 1..=max {
        if let Some(result) = attempt() {
            return Some(result);
        }
        if attempt_index < max {
            let base = cfg.init_retry_base_delay_ms * 2.0_f64.powi((attempt_index - 1) as i32);
            let jitter = base * cfg.init_retry_jitter_fraction * (2.0 * clock.random_f64() - 1.0);
            let delay = (base + jitter).min(cfg.init_retry_max_delay_ms).max(0.0);
            log(&format!(
                "[remote-bridge] {label} failed (attempt {attempt_index}/{max}), retrying in {}ms",
                delay.round() as i64
            ));
            clock.sleep_ms(delay as u64, &SleepSignal::new(Vec::new()));
        }
    }
    None
}

/// `initEnvLessBridgeCore` (`remoteBridgeCore.ts:122`). Returns `None` at every
/// legacy `return null` pre-flight failure.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn init_env_less_bridge_core(
    mut deps: BridgeDriverDeps,
    params: EnvLessBridgeInit,
    mut callbacks: EnvLessCallbacks,
) -> Option<EnvLessBridgeDriver> {
    // ── 1. Create session (POST /v1/code/sessions, no env_id) ──────────────
    let Some(access_token) = deps.access_token().filter(|token| !token.is_empty()) else {
        deps.debug("[remote-bridge] No OAuth token");
        return None;
    };

    let created_session = with_retry(
        &params.cfg,
        deps.clock.as_mut(),
        deps.log_debug.as_mut(),
        "createCodeSession",
        || {
            deps.api.create_code_session(
                &params.base_url,
                &access_token,
                &params.title,
                params.cfg.http_timeout_ms,
                if params.tags.is_empty() {
                    None
                } else {
                    Some(params.tags.as_slice())
                },
            )
        },
    );
    let Some(session_id) = created_session else {
        deps.debug("[remote-bridge] Session creation failed");
        if let Some(callback) = callbacks.on_state_change.as_mut() {
            callback(
                BridgeState::Failed,
                Some("Session creation failed — see debug log"),
            );
        }
        return None;
    };
    deps.debug(format!("[remote-bridge] Created session {session_id}"));

    // ── 2. Fetch bridge credentials (POST /bridge) ─────────────────────────
    let fetched = with_retry(
        &params.cfg,
        deps.clock.as_mut(),
        deps.log_debug.as_mut(),
        "fetchRemoteCredentials",
        || {
            deps.api.fetch_remote_credentials(
                &session_id,
                &params.base_url,
                &access_token,
                params.cfg.http_timeout_ms,
            )
        },
    );
    let Some(credentials) = fetched else {
        deps.debug("[remote-bridge] Remote credentials fetch failed");
        if let Some(callback) = callbacks.on_state_change.as_mut() {
            callback(
                BridgeState::Failed,
                Some("Remote credentials fetch failed — see debug log"),
            );
        }
        let _ = deps.api.archive_session_env_less(
            &session_id,
            &params.base_url,
            Some(&access_token),
            &params.org_uuid,
            params.cfg.http_timeout_ms,
        );
        return None;
    };
    deps.debug(format!(
        "[remote-bridge] Fetched bridge credentials (expires_in={}s)",
        credentials.expires_in
    ));

    // ── 3. Build v2 transport (SSETransport + CCRClient) ──────────────────
    let session_url = build_ccr_v2_sdk_url(&credentials.api_base_url, &session_id);
    deps.debug(format!(
        "[remote-bridge] v2 session URL: {}",
        redact_url_for_log(&session_url)
    ));
    let transport = deps.transports.create_v2(V2TransportOptions {
        session_url,
        ingress_token: credentials.worker_jwt.clone(),
        session_id: session_id.clone(),
        epoch: Some(credentials.worker_epoch),
        initial_sequence_num: 0,
        heartbeat_interval_ms: params.cfg.heartbeat_interval_ms,
        heartbeat_jitter_fraction: params.cfg.heartbeat_jitter_fraction,
        outbound_only: params.outbound_only,
    });
    let Some(transport) = (match transport {
        Ok(transport) => Some(transport),
        Err(err) => {
            deps.debug(format!("[remote-bridge] v2 transport setup failed: {err}"));
            if let Some(callback) = callbacks.on_state_change.as_mut() {
                callback(
                    BridgeState::Failed,
                    Some(&format!("Transport setup failed: {err}")),
                );
            }
            let _ = deps.api.archive_session_env_less(
                &session_id,
                &params.base_url,
                Some(&access_token),
                &params.org_uuid,
                params.cfg.http_timeout_ms,
            );
            None
        }
    }) else {
        return None;
    };
    deps.debug(format!(
        "[remote-bridge] v2 transport created (epoch={})",
        credentials.worker_epoch
    ));

    let initial_message_uuids: Vec<String> = params
        .initial_messages
        .iter()
        .filter_map(|message| message.get("uuid").and_then(Value::as_str))
        .map(str::to_string)
        .collect();

    let handle = BridgeHandle::new(BridgeHandleInit {
        bridge_session_id: session_id.clone(),
        // Env-less reports `environmentId: ''` (`remoteBridgeCore.ts:768`).
        environment_id: String::new(),
        session_ingress_url: credentials.api_base_url.clone(),
        initial_message_uuids,
        uuid_dedup_capacity: params.cfg.uuid_dedup_buffer_size,
        env_less: true,
        to_sdk_messages: callbacks.to_sdk_messages,
        on_user_message: callbacks.on_user_message,
        on_state_change: callbacks.on_state_change,
    });

    let now = deps.clock.now_ms();
    let refresh_delay =
        refresh_delay_from_expires_in(credentials.expires_in, params.cfg.token_refresh_buffer_ms);
    let mut driver = EnvLessBridgeDriver {
        deps,
        params,
        on_inbound_message: callbacks.on_inbound_message,
        on_permission_response: callbacks.on_permission_response,
        control_handlers: callbacks.control_handlers,
        handle,
        session_id,
        credentials,
        transport_generation: 0,
        initial_flush_done: false,
        torn_down: false,
        auth_recovery_in_flight: false,
        connect_cause: ConnectCause::Initial,
        connect_deadline_ms: None,
        refresh_at_ms: Some(now.saturating_add(refresh_delay.max(0.0) as u64)),
    };
    driver.notify_state(BridgeState::Ready, None);
    driver.install_transport(transport);
    // Start flushGate BEFORE connect (`remoteBridgeCore.ts:600-603`).
    if !driver.params.initial_messages.is_empty() {
        driver.handle.start_flush_gate();
    }
    driver.handle.connect_transport();
    driver.connect_deadline_ms = Some(now.saturating_add(driver.params.cfg.connect_timeout_ms));
    driver.event(
        "tengu_bridge_repl_started",
        json!({
            "has_initial_messages": !driver.params.initial_messages.is_empty(),
            "v2": true,
            "expires_in_s": driver.credentials.expires_in,
        }),
    );
    Some(driver)
}

/// The env-less driver returned by [`init_env_less_bridge_core`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvLessBridgeDriver {
    deps: BridgeDriverDeps,
    params: EnvLessBridgeInit,
    on_inbound_message: Option<Box<dyn FnMut(&Value) + Send>>,
    on_permission_response: Option<Box<dyn FnMut(&Value) + Send>>,
    control_handlers: Box<dyn ServerControlHandlers + Send>,
    handle: BridgeHandle,
    session_id: String,
    credentials: crate::bridge_api::RemoteCredentials,
    transport_generation: u64,
    initial_flush_done: bool,
    torn_down: bool,
    auth_recovery_in_flight: bool,
    connect_cause: ConnectCause,
    connect_deadline_ms: Option<u64>,
    refresh_at_ms: Option<u64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl EnvLessBridgeDriver {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn handle(&self) -> &BridgeHandle {
        &self.handle
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn is_torn_down(&self) -> bool {
        self.torn_down
    }

    pub fn auth_recovery_in_flight(&self) -> bool {
        self.auth_recovery_in_flight
    }

    pub fn connect_cause(&self) -> ConnectCause {
        self.connect_cause
    }

    pub fn refresh_deadline_ms(&self) -> Option<u64> {
        self.refresh_at_ms
    }

    pub fn connect_deadline_ms(&self) -> Option<u64> {
        self.connect_deadline_ms
    }

    fn log(&mut self, message: impl AsRef<str>) {
        self.deps.debug(message);
    }

    fn event(&mut self, name: &str, props: Value) {
        self.deps.event(name, props);
    }

    pub fn notify_state(&self, state: BridgeState, detail: Option<&str>) {
        self.handle.notify_state(state, detail);
    }

    fn install_transport(&mut self, transport: Box<dyn ReplBridgeTransport>) {
        let _ = self.handle.install_transport(transport);
        self.transport_generation += 1;
    }

    fn drain_flush_gate(&mut self) {
        if let HandleOutcome::Failed(err) = self.handle.drain_flush_gate() {
            self.log(format!("[remote-bridge] Drained write failed: {err}"));
        }
    }

    /// `setOnConnect` (`remoteBridgeCore.ts:381-425`).
    pub fn on_transport_connect(&mut self) {
        self.connect_deadline_ms = None;
        self.log("[remote-bridge] v2 transport connected");
        self.event(
            "tengu_bridge_repl_ws_connected",
            json!({ "v2": true, "cause": self.connect_cause.as_str() }),
        );

        if !self.initial_flush_done && !self.params.initial_messages.is_empty() {
            self.initial_flush_done = true;
            let messages = self.params.initial_messages.clone();
            let result = self.flush_history(&messages);
            if let Err(err) = result {
                self.log(format!("[remote-bridge] flushHistory failed: {err}"));
            }
            // Callback-wiring seam: a synchronous port cannot swap the
            // transport mid-flush; the guards remain for torn-down/recovery.
            if self.torn_down || self.auth_recovery_in_flight {
                return;
            }
            self.drain_flush_gate();
            self.notify_state(BridgeState::Connected, None);
        } else if !self.handle.flush_gate_active() {
            self.notify_state(BridgeState::Connected, None);
        }
    }

    /// `flushHistory` (`remoteBridgeCore.ts:625-661`).
    fn flush_history(&mut self, messages: &[Value]) -> Result<(), String> {
        let eligible: Vec<Value> = messages
            .iter()
            .filter(|message| is_eligible_bridge_message(message))
            .cloned()
            .collect();
        let cap = self.params.initial_history_cap;
        let capped = if cap > 0 && eligible.len() > cap {
            eligible[eligible.len() - cap..].to_vec()
        } else {
            eligible.clone()
        };
        if capped.len() < eligible.len() {
            self.log(format!(
                "[remote-bridge] Capped initial flush: {} -> {} (cap={})",
                eligible.len(),
                capped.len(),
                cap
            ));
        }
        let sdk_messages = self.handle.convert_to_sdk(&capped);
        let events = build_events(&sdk_messages, &self.session_id);
        if events.is_empty() {
            return Ok(());
        }
        // Mid-turn init: trailing eligible user message → running state.
        if trailing_is_user(&eligible) {
            self.handle.report_transport_state(SessionState::Running);
        }
        self.log(format!(
            "[remote-bridge] Flushing {} history events",
            events.len()
        ));
        self.handle.write_batch_raw(events)
    }

    /// `setOnData` (`remoteBridgeCore.ts:427-465`).
    pub fn on_transport_data(&mut self, data: &str) {
        let action = self.handle.process_ingress(data);
        match action {
            IngressAction::UserMessage(message) => {
                if let Some(callback) = self.on_inbound_message.as_mut() {
                    callback(&message);
                }
            }
            IngressAction::PermissionResponse(response) => {
                // Only when a callback is registered does legacy promote the
                // worker state (`remoteBridgeCore.ts:437-445`).
                if self.on_permission_response.is_some() {
                    self.handle.report_transport_state(SessionState::Running);
                }
                if let Some(callback) = self.on_permission_response.as_mut() {
                    callback(&response);
                }
            }
            IngressAction::ControlRequest(request) => {
                let frame = {
                    let context = ControlRequestContext {
                        session_id: &self.session_id,
                        transport_configured: self.handle.has_transport(),
                        outbound_only: self.params.outbound_only,
                    };
                    handle_server_control_request(&request, &context, &mut *self.control_handlers)
                };
                if let Some(frame) = frame {
                    if let HandleOutcome::Failed(err) = self.handle.write_frame(frame) {
                        self.log(format!(
                            "[remote-bridge] Failed to write control_response: {err}"
                        ));
                    }
                }
            }
            IngressAction::IgnoredEcho { typ, uuid } => self.log(format!(
                "[remote-bridge] Ignoring echo of own message type={typ} uuid={uuid}"
            )),
            IngressAction::IgnoredRedelivered { typ, uuid } => self.log(format!(
                "[remote-bridge] Ignoring re-delivered message type={typ} uuid={uuid}"
            )),
            IngressAction::IgnoredNonUser { typ } => self.log(format!(
                "[remote-bridge] Ignoring non-user message type={typ}"
            )),
            IngressAction::IgnoredUnknown => {
                self.log("[remote-bridge] Ignoring unknown ingress message");
            }
            IngressAction::ParseError(err) => self.log(format!(
                "[remote-bridge] Failed to parse ingress message: {err}"
            )),
        }
    }

    /// `setOnClose` (`remoteBridgeCore.ts:467-495`).
    pub fn on_transport_close(&mut self, close_code: Option<i64>) {
        self.connect_deadline_ms = None;
        if self.torn_down {
            return;
        }
        self.log(format!(
            "[remote-bridge] v2 transport closed (code={})",
            js_optional_number(close_code)
        ));
        self.event(
            "tengu_bridge_repl_ws_closed",
            json!({ "code": close_code, "v2": true }),
        );
        match classify_transport_close(close_code, self.auth_recovery_in_flight) {
            TransportCloseAction::RecoverAuth => self.recover_from_auth_failure(),
            TransportCloseAction::Fail(detail) => {
                self.notify_state(BridgeState::Failed, Some(&detail));
            }
        }
    }

    /// `rebuildTransport` (`remoteBridgeCore.ts:500-563`). The caller owns the
    /// `authRecoveryInFlight` claim.
    fn rebuild_transport(
        &mut self,
        fresh: crate::bridge_api::RemoteCredentials,
        cause: ConnectCause,
    ) -> Result<(), String> {
        self.connect_cause = cause;
        // Queue writes during rebuild.
        self.handle.start_flush_gate();
        let seq = self.handle.transport_sequence();
        if let Some(mut transport) = self.handle.take_transport() {
            transport.close();
        }
        let options = V2TransportOptions {
            session_url: build_ccr_v2_sdk_url(&fresh.api_base_url, &self.session_id),
            ingress_token: fresh.worker_jwt.clone(),
            session_id: self.session_id.clone(),
            epoch: Some(fresh.worker_epoch),
            initial_sequence_num: seq,
            heartbeat_interval_ms: self.params.cfg.heartbeat_interval_ms,
            heartbeat_jitter_fraction: self.params.cfg.heartbeat_jitter_fraction,
            outbound_only: self.params.outbound_only,
        };
        let transport = match self.deps.transports.create_v2(options) {
            Ok(transport) => transport,
            Err(err) => {
                self.handle.drop_flush_gate();
                return Err(err);
            }
        };
        if self.torn_down {
            let mut transport = transport;
            transport.close();
            return Ok(());
        }
        self.install_transport(transport);
        self.handle.connect_transport();
        let now = self.deps.clock.now_ms();
        self.connect_deadline_ms = Some(now.saturating_add(self.params.cfg.connect_timeout_ms));
        let delay = refresh_delay_from_expires_in(
            fresh.expires_in,
            self.params.cfg.token_refresh_buffer_ms,
        );
        self.refresh_at_ms = Some(now.saturating_add(delay.max(0.0) as u64));
        self.credentials = fresh;
        self.drain_flush_gate();
        self.handle.drop_flush_gate();
        Ok(())
    }

    /// `recoverFromAuthFailure` (`remoteBridgeCore.ts:566-624`).
    pub fn recover_from_auth_failure(&mut self) {
        if self.auth_recovery_in_flight {
            return;
        }
        self.auth_recovery_in_flight = true;
        self.notify_state(BridgeState::Reconnecting, Some("JWT expired — refreshing"));
        self.log("[remote-bridge] 401 on SSE — attempting JWT refresh");
        if let Err(err) = self.recover_from_auth_failure_inner() {
            self.log(format!("[remote-bridge] 401 recovery failed: {err}"));
            if !self.torn_down {
                self.notify_state(
                    BridgeState::Failed,
                    Some(&format!("JWT refresh failed: {err}")),
                );
            }
        }
        self.auth_recovery_in_flight = false;
    }

    fn recover_from_auth_failure_inner(&mut self) -> Result<(), String> {
        let Some(oauth_token) = self.deps.refresh_access_token() else {
            if !self.torn_down {
                self.notify_state(
                    BridgeState::Failed,
                    Some("JWT refresh failed: no OAuth token"),
                );
            }
            return Ok(());
        };
        let fresh = with_retry(
            &self.params.cfg,
            self.deps.clock.as_mut(),
            self.deps.log_debug.as_mut(),
            "fetchRemoteCredentials (recovery)",
            || {
                self.deps.api.fetch_remote_credentials(
                    &self.session_id,
                    &self.params.base_url,
                    &oauth_token,
                    self.params.cfg.http_timeout_ms,
                )
            },
        );
        let Some(fresh) = fresh else {
            if !self.torn_down {
                self.notify_state(BridgeState::Failed, Some("JWT refresh failed after 401"));
            }
            return Ok(());
        };
        if self.torn_down {
            return Ok(());
        }
        // A 401 can interrupt the initial flush; let the next onConnect retry it.
        self.initial_flush_done = false;
        match self.rebuild_transport(fresh, ConnectCause::Auth401Recovery) {
            Ok(()) => {
                self.log("[remote-bridge] Transport rebuilt after 401");
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Proactive JWT refresh tick (`createTokenRefreshScheduler` →
    /// `onRefresh`, `remoteBridgeCore.ts:310-379`).
    pub fn tick_refresh(&mut self) -> bool {
        let Some(deadline) = self.refresh_at_ms else {
            return false;
        };
        if self.deps.clock.now_ms() < deadline {
            return false;
        }
        self.refresh_at_ms = None;
        if self.auth_recovery_in_flight || self.torn_down {
            self.log("[remote-bridge] Recovery already in flight, skipping proactive refresh");
            return true;
        }
        self.auth_recovery_in_flight = true;
        self.proactive_refresh_inner();
        self.auth_recovery_in_flight = false;
        true
    }

    fn proactive_refresh_inner(&mut self) {
        let Some(oauth_token) = self.deps.refresh_access_token() else {
            return;
        };
        let fresh = with_retry(
            &self.params.cfg,
            self.deps.clock.as_mut(),
            self.deps.log_debug.as_mut(),
            "fetchRemoteCredentials (proactive)",
            || {
                self.deps.api.fetch_remote_credentials(
                    &self.session_id,
                    &self.params.base_url,
                    &oauth_token,
                    self.params.cfg.http_timeout_ms,
                )
            },
        );
        let Some(fresh) = fresh else {
            return;
        };
        if self.torn_down {
            return;
        }
        match self.rebuild_transport(fresh, ConnectCause::ProactiveRefresh) {
            Ok(()) => self.log("[remote-bridge] Transport rebuilt (proactive refresh)"),
            Err(err) => {
                self.log(format!(
                    "[remote-bridge] Proactive refresh rebuild failed: {err}"
                ));
                if !self.torn_down {
                    self.notify_state(BridgeState::Failed, Some(&format!("Refresh failed: {err}")));
                }
            }
        }
    }

    /// `onConnectTimeout` (`remoteBridgeCore.ts:336-346`).
    pub fn tick_connect_timeout(&mut self) -> bool {
        let Some(deadline) = self.connect_deadline_ms else {
            return false;
        };
        if self.deps.clock.now_ms() < deadline {
            return false;
        }
        self.connect_deadline_ms = None;
        if self.torn_down {
            return true;
        }
        self.log(format!(
            "[remote-bridge] v2 connect timeout after {}ms",
            self.params.cfg.connect_timeout_ms
        ));
        self.event(
            "tengu_bridge_repl_connect_timeout",
            json!({
                "v2": true,
                "elapsed_ms": self.params.cfg.connect_timeout_ms,
                "cause": self.connect_cause.as_str(),
            }),
        );
        true
    }

    /// `teardown` (`remoteBridgeCore.ts:663-753`).
    pub fn teardown(&mut self) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;
        self.refresh_at_ms = None;
        self.connect_deadline_ms = None;
        self.handle.drop_flush_gate();

        // Fire the result before archive so the uploader's drain loop has a
        // window; close() interrupts drain (`remoteBridgeCore.ts:676-683`).
        self.handle.report_transport_state(SessionState::Idle);
        if let HandleOutcome::Failed(err) = self.handle.send_result() {
            self.log(format!(
                "[remote-bridge] Teardown result write failed: {err}"
            ));
        }

        let mut token = self.deps.access_token();
        let mut status = match token.as_deref() {
            Some(access_token) => self.deps.api.archive_session_env_less(
                &self.session_id,
                &self.params.base_url,
                Some(access_token),
                &self.params.org_uuid,
                self.params.cfg.teardown_archive_timeout_ms,
            ),
            None => ArchiveStatus::NoToken,
        };

        // Retry once on 401 (`remoteBridgeCore.ts:700-719`).
        if status == ArchiveStatus::Http(401)
            && let Some(callback) = self.deps.on_auth_401.as_mut()
        {
            callback(token.as_deref().unwrap_or(""));
            token = self.deps.access_token();
            status = match token.as_deref() {
                Some(access_token) => self.deps.api.archive_session_env_less(
                    &self.session_id,
                    &self.params.base_url,
                    Some(access_token),
                    &self.params.org_uuid,
                    self.params.cfg.teardown_archive_timeout_ms,
                ),
                None => ArchiveStatus::NoToken,
            };
        }

        if let Some(mut transport) = self.handle.take_transport() {
            transport.close();
        }

        let status_text = match status {
            ArchiveStatus::Http(code) => code.to_string(),
            ArchiveStatus::Timeout => "timeout".to_string(),
            ArchiveStatus::Error => "error".to_string(),
            ArchiveStatus::NoToken => "no_token".to_string(),
        };
        self.log(format!("[remote-bridge] Torn down (archive={status_text})"));
        self.event(
            "tengu_bridge_repl_teardown",
            json!({
                "v2": true,
                "archive_status": archive_telemetry_status(status),
                "archive_ok": archive_ok(status),
                "archive_http_status": archive_http_status(status),
                "archive_timeout": archive_timeout(status),
                "archive_no_token": archive_no_token(status),
            }),
        );
    }

    // ── Handle ops (`remoteBridgeCore.ts:767-884`) ──────────────────────────

    pub fn write_messages(&self, messages: &[Value]) -> HandleOutcome {
        self.handle.write_messages(messages)
    }

    pub fn write_sdk_messages(&self, messages: &[Value]) -> HandleOutcome {
        self.handle.write_sdk_messages(messages)
    }

    pub fn send_control_request(&self, request: &Value) -> HandleOutcome {
        self.handle.send_control_request(request)
    }

    pub fn send_control_response(&self, response: &Value) -> HandleOutcome {
        self.handle.send_control_response(response)
    }

    pub fn send_control_cancel_request(&self, request_id: &str) -> HandleOutcome {
        self.handle.send_control_cancel_request(request_id)
    }

    pub fn send_result(&self) -> HandleOutcome {
        self.handle.send_result()
    }
}

// ─── Real adapters (`BridgeApiClient` → driver seams) ───────────────────────

impl BridgeDriverApi for crate::bridge_api::BridgeApiClient {
    fn register_bridge_environment(
        &mut self,
        config: &crate::bridge_api::BridgeConfig,
    ) -> Result<crate::bridge_api::RegisteredEnvironment, BridgeError> {
        crate::bridge_api::BridgeApiClient::register_bridge_environment(self, config)
            .map_err(to_bridge_error)
    }

    fn deregister_environment(&mut self, environment_id: &str) -> Result<(), BridgeError> {
        crate::bridge_api::BridgeApiClient::deregister_environment(self, environment_id)
            .map_err(to_bridge_error)
    }

    fn reconnect_session(
        &mut self,
        environment_id: &str,
        session_id: &str,
    ) -> Result<(), BridgeError> {
        crate::bridge_api::BridgeApiClient::reconnect_session(self, environment_id, session_id)
            .map_err(to_bridge_error)
    }

    fn stop_work(
        &mut self,
        environment_id: &str,
        work_id: &str,
        force: bool,
    ) -> Result<(), BridgeError> {
        crate::bridge_api::BridgeApiClient::stop_work(self, environment_id, work_id, force)
            .map_err(to_bridge_error)
    }

    fn poll_for_work(
        &mut self,
        environment_id: &str,
        environment_secret: &str,
        cancel: Option<&DriverCancel>,
        reclaim_older_than_ms: Option<u64>,
    ) -> Result<Option<crate::bridge_api::WorkResponse>, BridgeError> {
        crate::bridge_api::BridgeApiClient::poll_for_work(
            self,
            environment_id,
            environment_secret,
            cancel,
            reclaim_older_than_ms,
        )
        .map_err(to_bridge_error)
    }

    fn acknowledge_work(
        &mut self,
        environment_id: &str,
        work_id: &str,
        session_token: &str,
    ) -> Result<(), BridgeError> {
        crate::bridge_api::BridgeApiClient::acknowledge_work(
            self,
            environment_id,
            work_id,
            session_token,
        )
        .map_err(to_bridge_error)
    }

    fn heartbeat_work(
        &mut self,
        environment_id: &str,
        work_id: &str,
        session_token: &str,
    ) -> Result<crate::bridge_api::WorkHeartbeat, BridgeError> {
        crate::bridge_api::BridgeApiClient::heartbeat_work(
            self,
            environment_id,
            work_id,
            session_token,
        )
        .map_err(to_bridge_error)
    }

    fn archive_session(&mut self, session_id: &str) -> Result<(), BridgeError> {
        crate::bridge_api::BridgeApiClient::archive_session(self, session_id)
            .map_err(to_bridge_error)
    }

    fn create_code_session(
        &mut self,
        base_url: &str,
        access_token: &str,
        title: &str,
        timeout_ms: u64,
        tags: Option<&[String]>,
    ) -> Option<String> {
        crate::bridge_api::create_code_session(base_url, access_token, title, timeout_ms, tags)
    }

    fn fetch_remote_credentials(
        &mut self,
        session_id: &str,
        base_url: &str,
        access_token: &str,
        timeout_ms: u64,
    ) -> Option<crate::bridge_api::RemoteCredentials> {
        crate::bridge_api::fetch_remote_credentials(
            session_id,
            base_url,
            access_token,
            timeout_ms,
            None,
        )
    }

    fn archive_session_env_less(
        &mut self,
        session_id: &str,
        _base_url: &str,
        access_token: Option<&str>,
        _org_uuid: &str,
        _timeout_ms: u64,
    ) -> ArchiveStatus {
        if access_token.is_none() {
            return ArchiveStatus::NoToken;
        }
        match crate::bridge_api::BridgeApiClient::archive_session(self, session_id) {
            Ok(()) => ArchiveStatus::Http(200),
            Err(err) => match err.fatal_status() {
                Some(status) => ArchiveStatus::Http(status),
                None => ArchiveStatus::Error,
            },
        }
    }
}

#[cfg(test)]
mod transport_security_tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::time::Duration;

    #[test]
    fn ws_post_transport_refuses_http_302_redirect_without_forwarding_credentials() {
        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        target_listener.set_nonblocking(true).unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let target_hits_bg = Arc::clone(&target_hits);
        let stop_bg = Arc::clone(&stop);
        let target_server = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                if let Ok((mut stream, _)) = target_listener.accept() {
                    target_hits_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_server = std::thread::spawn(move || {
            let (mut stream, _) = origin_listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\n\r\n"
            );
            let _ = stream.write_all(reply.as_bytes());
            let _ = stream.flush();
        });

        let transport = WsPostTransport::new(V1TransportOptions {
            ws_url: format!("ws://{origin_addr}/v1/session_ingress/ws/test"),
            oauth_token: "synthetic-bridge-token".to_owned(),
            session_id: "test-session".to_owned(),
            max_consecutive_failures: 2,
            is_bridge: true,
        });
        let result = transport.post_batch(&[serde_json::json!({"type": "heartbeat"})]);

        stop.store(true, Ordering::SeqCst);
        origin_server.join().unwrap();
        target_server.join().unwrap();

        let err = result.expect_err("302 redirect on bridge POST must be refused");
        assert!(err.contains("redirect"), "unexpected error: {err}");
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "redirect target must never receive bridge POST or credentials"
        );
    }
}
