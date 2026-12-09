//! Rust port of the bridge HOST / TRANSPORT core from `src/bridge/bridgeMain.ts`.
//!
//! Legacy file: `src/bridge/bridgeMain.ts` (2,999 lines in this tree). This
//! module ports the parts of that file that are self-contained or expressible
//! as a seam over an unported subsystem:
//!
//! * protocol/frame types imported by the host (`src/bridge/types.ts`),
//! * the `claude remote-control` argument parser and help text,
//! * poll-loop scheduling decisions (`runBridgeLoop`'s `!work` branch),
//! * the work-item dispatch switch (healthcheck / session / unknown),
//! * connection-vs-general error classification and the backoff/give-up state
//!   machine (`runBridgeLoop`'s `catch` branch),
//! * `stopWorkWithRetry`, `onSessionTimeout`, `safeSpawn`,
//! * lifecycle decisions: done-status coercion, loop-abort coupling and the
//!   ordered graceful-shutdown plan,
//! * the headless logger adapter and headless config validation.
//!
//! NOT ported here (seams and disclosure, all named in
//! `.loop/r92-bridge/LANE-NOTE.md`):
//!
//! * `runBridgeLoop` / `bridgeMain` / `runBridgeHeadless` *drivers*. They await
//!   registration, spawn children, create worktrees, run a token-refresh
//!   scheduler, read stdin, and open readline dialogs. This module carries the
//!   decision surface they need; the async drivers themselves are unported.
//! * `decodeWorkSecret` (`workSecret.ts`), `buildSdkUrl` / `buildCCRv2SdkUrl` /
//!   `registerWorker` / `sameSessionId`, `toCompatSessionId` /
//!   `toInfraSessionId`, `createSessionSpawner`, `createAgentWorktree`,
//!   `createTokenRefreshScheduler`, `createCapacityWake`,
//!   `getPollIntervalConfig`, `createBridgeApiClient`, `createBridgeLogger`,
//!   `getBridgeAccessToken` / `getBridgeBaseUrl`, `getBranch` / `getRemoteUrl`,
//!   `describeAxiosError`, `sleep`, and all analytics/growthbook calls. Each is
//!   represented here only by a trait or a documented constant.
//!
//! Wiring is deliberately left to the orchestrator: this file is not declared
//! in `rust/main.rs` yet (see the lane note for the exact `mod` line and call
//! site). `#![allow(dead_code)]` disappears with that wiring.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ─── Constants (src/bridge/types.ts, src/bridge/bridgeMain.ts) ──────────────

/// `DEFAULT_SESSION_TIMEOUT_MS` (`types.ts`): 24 hours.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_SESSION_TIMEOUT_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

/// `BRIDGE_LOGIN_INSTRUCTION` (`types.ts`), verbatim.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BRIDGE_LOGIN_INSTRUCTION: &str = "Remote Control is only available with claude.ai subscriptions. Please use `/login` to sign in with your claude.ai account.";

/// `BRIDGE_LOGIN_ERROR` (`types.ts`), verbatim.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BRIDGE_LOGIN_ERROR: &str = "Error: You must be logged in to use Remote Control.\n\nRemote Control is only available with claude.ai subscriptions. Please use `/login` to sign in with your claude.ai account.";

/// `REMOTE_CONTROL_DISCONNECTED_MSG` (`types.ts`), verbatim.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const REMOTE_CONTROL_DISCONNECTED_MSG: &str = "Remote Control disconnected.";

/// `STATUS_UPDATE_INTERVAL_MS` (`bridgeMain.ts:82`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const STATUS_UPDATE_INTERVAL_MS: u64 = 1_000;

/// `SPAWN_SESSIONS_DEFAULT` (`bridgeMain.ts:83`).
pub const SPAWN_SESSIONS_DEFAULT: f64 = 32.0;

/// `TITLE_MAX_LEN` (`bridgeMain.ts:1953`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TITLE_MAX_LEN: usize = 80;

/// `CONNECTION_ERROR_CODES` (`bridgeMain.ts:1582-1588`), same order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CONNECTION_ERROR_CODES: [&str; 5] = [
    "ECONNREFUSED",
    "ECONNRESET",
    "ETIMEDOUT",
    "ENETUNREACH",
    "EHOSTUNREACH",
];

/// `SPAWN_FLAG_VALUES` (`bridgeMain.ts:1720`), same order — it is printed in
/// the `--spawn` error message.
pub const SPAWN_FLAG_VALUES: [&str; 3] = ["session", "same-dir", "worktree"];

/// `EXTERNAL_PERMISSION_MODES` (`src/types/permissions.ts:16-22`), used by the
/// help text. `auto`/`bubble` are internal and are NOT listed.
pub const EXTERNAL_PERMISSION_MODES: [&str; 5] = [
    "acceptEdits",
    "bypassPermissions",
    "default",
    "dontAsk",
    "plan",
];

/// GrowthBook gate name for `isMultiSessionSpawnEnabled`
/// (`bridgeMain.ts:96`, `tengu_ccr_bridge_multi_session`). The gate call itself
/// is an unported seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MULTI_SESSION_SPAWN_GATE: &str = "tengu_ccr_bridge_multi_session";

/// `feature('KAIROS')` is a `bun:bundle` build-time flag. This external build
/// has it off (same posture as `command_queue::KAIROS_CHANNELS_FEATURE_ON`),
/// so `--session-id` / `--continue` are unknown arguments by default. The
/// ported parser accepts a [`ParseOptions`] override so the on-branch is
/// exercised in tests instead of guessed at.
pub const KAIROS_FEATURE_ON: bool = false;

// ─── Protocol / frame types (`src/bridge/types.ts`) ─────────────────────────

/// `WorkData` (`types.ts`). `type` is `'session' | 'healthcheck'` in legacy;
/// it is kept as a string so the forward-compatible `default:` dispatch arm
/// can be represented.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkData {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
}

/// `WorkResponse` (`types.ts`), wire field names preserved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub environment_id: String,
    pub state: String,
    pub data: WorkData,
    /// base64url-encoded JSON (`WorkSecret`).
    pub secret: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSecretSource {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_info: Option<WorkSecretGitInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSecretGitInfo {
    #[serde(rename = "type")]
    pub kind: String,
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSecretAuth {
    #[serde(rename = "type")]
    pub kind: String,
    pub token: String,
}

/// `WorkSecret` (`types.ts`). `serde_json::Value` stands in for the two
/// `unknown | null` members; they pass through untouched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkSecret {
    pub version: i64,
    pub session_ingress_token: String,
    pub api_base_url: String,
    #[serde(default)]
    pub sources: Vec<WorkSecretSource>,
    #[serde(default)]
    pub auth: Vec<WorkSecretAuth>,
    #[serde(default)]
    pub claude_code_args: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    pub mcp_config: Option<serde_json::Value>,
    #[serde(default)]
    pub environment_variables: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    pub use_code_sessions: Option<bool>,
}

/// `SessionDoneStatus` (`types.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionDoneStatus {
    Completed,
    Failed,
    Interrupted,
}

impl SessionDoneStatus {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            SessionDoneStatus::Completed => "completed",
            SessionDoneStatus::Failed => "failed",
            SessionDoneStatus::Interrupted => "interrupted",
        }
    }
}

/// `SessionActivityType` (`types.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SessionActivityType {
    ToolStart,
    Text,
    Result,
    Error,
}

/// `SessionActivity` (`types.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionActivity {
    #[serde(rename = "type")]
    pub kind: SessionActivityType,
    /// e.g. "Editing src/foo.ts", "Reading package.json".
    pub summary: String,
    pub timestamp: i64,
}

/// `SpawnMode` (`types.ts`). Wire/CLI spellings are the variant names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpawnMode {
    #[serde(rename = "single-session")]
    SingleSession,
    #[serde(rename = "worktree")]
    Worktree,
    #[serde(rename = "same-dir")]
    SameDir,
}

impl SpawnMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SpawnMode::SingleSession => "single-session",
            SpawnMode::Worktree => "worktree",
            SpawnMode::SameDir => "same-dir",
        }
    }
}

impl std::fmt::Display for SpawnMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `BridgeConfig` (`types.ts`). Numbers that legacy treats as JS `number`
/// (`maxSessions`, `sessionTimeoutMs`) stay `f64` so comparisons such as
/// `activeSessions.size >= config.maxSessions` behave identically.
#[derive(Debug, Clone, PartialEq)]
pub struct BridgeConfig {
    pub dir: String,
    pub machine_name: String,
    pub branch: String,
    pub git_repo_url: Option<String>,
    pub max_sessions: f64,
    pub spawn_mode: SpawnMode,
    pub verbose: bool,
    pub sandbox: bool,
    /// Client-generated UUID identifying this bridge instance.
    pub bridge_id: String,
    /// Sent as `metadata.worker_type`; backend treats it as opaque.
    pub worker_type: String,
    /// Client-generated UUID for idempotent environment registration.
    pub environment_id: String,
    /// Backend-issued environment_id to reuse on re-register.
    pub reuse_environment_id: Option<String>,
    pub api_base_url: String,
    pub session_ingress_url: String,
    pub debug_file: Option<String>,
    /// Per-session timeout in milliseconds. `NaN` (from a non-numeric
    /// `--session-timeout`) disables the watchdog, exactly as legacy's
    /// `NaN > 0 === false` does.
    pub session_timeout_ms: Option<f64>,
}

/// `PermissionResponseEvent` (`types.ts`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PermissionResponseEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub response: PermissionResponseBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PermissionResponseBody {
    pub subtype: String,
    pub request_id: String,
    pub response: serde_json::Value,
}

// ─── Fatal / transport error types (`src/bridge/bridgeApi.ts`) ──────────────

/// `BridgeFatalError` (`bridgeApi.ts:56-64`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeFatalError {
    pub message: String,
    pub status: u16,
    /// Server-provided error type, e.g. `environment_expired`.
    pub error_type: Option<String>,
}

impl std::fmt::Display for BridgeFatalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BridgeFatalError {}

/// `isExpiredErrorType` (`bridgeApi.ts:503-509`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_expired_error_type(error_type: Option<&str>) -> bool {
    match error_type {
        None => false,
        Some(value) => value.contains("expired") || value.contains("lifetime"),
    }
}

/// `isSuppressible403` (`bridgeApi.ts:516-524`).
pub fn is_suppressible_403(err: &BridgeFatalError) -> bool {
    if err.status != 403 {
        return false;
    }
    err.message.contains("external_poll_sessions") || err.message.contains("environments:manage")
}

/// `SAFE_ID_PATTERN = /^[a-zA-Z0-9_-]+$/` (`bridgeApi.ts:43`).
pub fn is_safe_bridge_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// `validateBridgeId` (`bridgeApi.ts:48-54`). Returns the id on success and
/// the legacy error text on failure; callers decide fatal handling.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn validate_bridge_id<'a>(id: &'a str, label: &str) -> Result<&'a str, String> {
    if !is_safe_bridge_id(id) {
        return Err(format!("Invalid {label}: contains unsafe characters"));
    }
    Ok(id)
}

/// Axios-style transport error: `err.code` is a string when present.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeError {
    pub message: String,
    pub code: Option<String>,
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BridgeError {}

/// `isConnectionError` (`bridgeMain.ts:1590-1602`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_connection_error_code(code: Option<&str>) -> bool {
    matches!(code, Some(value) if CONNECTION_ERROR_CODES.contains(&value))
}

/// `isConnectionError` over a [`BridgeError`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_connection_error(err: &BridgeError) -> bool {
    is_connection_error_code(err.code.as_deref())
}

/// `isServerError` (`bridgeMain.ts:1604-1613`): an axios 5xx
/// (`code === 'ERR_BAD_RESPONSE'`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_server_error_code(code: Option<&str>) -> bool {
    code == Some("ERR_BAD_RESPONSE")
}

/// `isServerError` over a [`BridgeError`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_server_error(err: &BridgeError) -> bool {
    is_server_error_code(err.code.as_deref())
}

/// Error type crossing the [`BridgeApiClient`] seam. Mirrors the only two
/// legacy branches that matter: `err instanceof BridgeFatalError` and
/// "anything else".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeApiError {
    Fatal(BridgeFatalError),
    Other(String),
}

impl BridgeApiError {
    pub fn message(&self) -> &str {
        match self {
            BridgeApiError::Fatal(err) => &err.message,
            BridgeApiError::Other(message) => message,
        }
    }

    pub fn fatal(&self) -> Option<&BridgeFatalError> {
        match self {
            BridgeApiError::Fatal(err) => Some(err),
            BridgeApiError::Other(_) => None,
        }
    }
}

impl std::fmt::Display for BridgeApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for BridgeApiError {}

impl From<BridgeFatalError> for BridgeApiError {
    fn from(value: BridgeFatalError) -> Self {
        BridgeApiError::Fatal(value)
    }
}

// ─── Dependency seams (`types.ts` — "for testability") ──────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredEnvironment {
    pub environment_id: String,
    pub environment_secret: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatWorkResponse {
    pub lease_extended: bool,
    pub state: String,
}

/// `BridgeApiClient` (`types.ts`). All ten methods are part of the wire
/// surface; only `stop_work` is exercised by the ported core today. The
/// `AbortSignal` parameters legacy accepts are represented by dropping the
/// returned future: a cancelled poll is a dropped `poll_for_work` future.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait BridgeApiClient: Send + Sync {
    fn register_bridge_environment<'a>(
        &'a self,
        config: &'a BridgeConfig,
    ) -> BoxFuture<'a, Result<RegisteredEnvironment, BridgeApiError>>;

    fn poll_for_work<'a>(
        &'a self,
        environment_id: &'a str,
        environment_secret: &'a str,
        reclaim_older_than_ms: Option<u64>,
    ) -> BoxFuture<'a, Result<Option<WorkResponse>, BridgeApiError>>;

    fn acknowledge_work<'a>(
        &'a self,
        environment_id: &'a str,
        work_id: &'a str,
        session_token: &'a str,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>>;

    fn stop_work<'a>(
        &'a self,
        environment_id: &'a str,
        work_id: &'a str,
        force: bool,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>>;

    fn deregister_environment<'a>(
        &'a self,
        environment_id: &'a str,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>>;

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn send_permission_response_event<'a>(
        &'a self,
        session_id: &'a str,
        event: &'a PermissionResponseEvent,
        session_token: &'a str,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>>;

    fn archive_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>>;

    fn reconnect_session<'a>(
        &'a self,
        environment_id: &'a str,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>>;

    fn heartbeat_work<'a>(
        &'a self,
        environment_id: &'a str,
        work_id: &'a str,
        session_token: &'a str,
    ) -> BoxFuture<'a, Result<HeartbeatWorkResponse, BridgeApiError>>;
}

/// `SessionHandle` (`types.ts`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait SessionHandle: Send + Sync {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn session_id(&self) -> String;
    fn done<'a>(&'a self) -> BoxFuture<'a, SessionDoneStatus>;
    fn kill(&self);
    fn force_kill(&self);
    /// Ring buffer of recent activities (last ~10).
    fn activities(&self) -> Vec<SessionActivity>;
    fn current_activity(&self) -> Option<SessionActivity>;
    /// `session_ingress_token` for API calls.
    fn access_token(&self) -> String;
    /// Ring buffer of last stderr lines.
    fn last_stderr(&self) -> Vec<String>;
    fn write_stdin(&self, data: &str);
    fn update_access_token(&self, token: &str);
}

/// `SessionSpawnOpts` (`types.ts`). The first-user-message callback is an
/// `Arc` so the options stay cloneable for a spawner that queues them.
#[derive(Clone)]
pub struct SessionSpawnOpts {
    pub session_id: String,
    pub sdk_url: String,
    pub access_token: String,
    pub use_ccr_v2: bool,
    pub worker_epoch: Option<u64>,
    pub on_first_user_message: Option<std::sync::Arc<dyn Fn(&str) + Send + Sync>>,
}

impl std::fmt::Debug for SessionSpawnOpts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionSpawnOpts")
            .field("session_id", &self.session_id)
            .field("sdk_url", &self.sdk_url)
            .field("access_token", &"<redacted>")
            .field("use_ccr_v2", &self.use_ccr_v2)
            .field("worker_epoch", &self.worker_epoch)
            .field(
                "on_first_user_message",
                &self.on_first_user_message.is_some(),
            )
            .finish()
    }
}

/// `SessionSpawner` (`types.ts`). `spawn` is synchronous in legacy and returns
/// a handle; a thrown error becomes the `Err(String)` (see [`safe_spawn`]).
pub trait SessionSpawner: Send + Sync {
    fn spawn(&self, opts: &SessionSpawnOpts, dir: &str) -> Result<Box<dyn SessionHandle>, String>;
}

/// `BridgeLogger` (`types.ts`), with the full method list so an implementation
/// compiled against this module satisfies every call site.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait BridgeLogger: Send + Sync {
    fn print_banner(&self, config: &BridgeConfig, environment_id: &str);
    fn log_session_start(&self, session_id: &str, prompt: &str);
    fn log_session_complete(&self, session_id: &str, duration_ms: f64);
    fn log_session_failed(&self, session_id: &str, error: &str);
    fn log_status(&self, message: &str);
    fn log_verbose(&self, message: &str);
    fn log_error(&self, message: &str);
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn log_reconnected(&self, disconnected_ms: f64);
    fn update_idle_status(&self);
    fn update_reconnecting_status(&self, delay: &str, elapsed: &str);
    fn update_session_status(
        &self,
        session_id: &str,
        elapsed: &str,
        activity: &SessionActivity,
        trail: &[String],
    );
    fn clear_status(&self);
    fn set_repo_info(&self, repo_name: &str, branch: &str);
    fn set_debug_log_path(&self, path: &str);
    fn set_attached(&self, session_id: &str);
    fn update_failed_status(&self, error: &str);
    fn toggle_qr(&self);
    fn update_session_count(&self, active: usize, max: f64, mode: SpawnMode);
    /// Legacy accepts `'same-dir' | 'worktree' | null`; `SingleSession` is
    /// never passed (the toggle is hidden in that mode).
    fn set_spawn_mode_display(&self, mode: Option<SpawnMode>);
    fn add_session(&self, session_id: &str, url: &str);
    fn update_session_activity(&self, session_id: &str, activity: &SessionActivity);
    fn set_session_title(&self, session_id: &str, title: &str);
    fn remove_session(&self, session_id: &str);
    fn refresh_display(&self);
}

/// Telemetry seam. Legacy calls `logForDebugging`, `logEvent` and
/// `logDiagnosticsNoPII` inline; this trait is where those land. Event names
/// and field names are passed verbatim (snake_case as in the TS).
pub trait BridgeEventSink: Send + Sync {
    fn debug(&self, message: &str);
    /// Global `logError(new Error(...))` sink.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn error(&self, message: &str);
    fn event(&self, name: &str, fields: &[(&str, EventValue)]);
    fn diagnostics(&self, level: &str, name: &str, fields: &[(&str, EventValue)]);
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum EventValue {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
}

/// Async sleep seam. Legacy `sleep(ms, signal)` also accepts an abort signal;
/// cancellation is represented by dropping the future.
pub trait Sleeper: Send + Sync {
    fn sleep<'a>(&'a self, ms: f64) -> BoxFuture<'a, ()>;
}

/// Production sleeper. `sleep` with a negative/NaN delay is a no-op, matching
/// Node's `setTimeout(0)`.
pub struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep<'a>(&'a self, ms: f64) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let millis = if ms.is_finite() && ms > 0.0 {
                ms.min(u64::MAX as f64) as u64
            } else {
                0
            };
            tokio::time::sleep(Duration::from_millis(millis)).await;
        })
    }
}

/// Sleep via `sleeper`, but wake early when `should_stop` fires.
///
/// The host loop polls `should_stop` once per iteration, which is useless
/// while parked in the 600s at-capacity sleep: Ctrl-C (whose handler only
/// sets the flag) was ignored for up to ten minutes. Racing the sleep
/// against a 250ms stop poll keeps the injected `Sleeper` as the only
/// recording of the requested duration (one call, full `ms`) while real
/// time wakes within one poll slice of the flag being set. Dropping the
/// losing sleep future cancels its timer.
pub(crate) async fn sleep_unless_stopped<S, F>(sleeper: &S, ms: f64, should_stop: &F)
where
    S: Sleeper + ?Sized,
    F: Fn() -> bool,
{
    if ms <= 0.0 {
        return;
    }
    let stop_poll = Box::pin(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if should_stop() {
                return;
            }
        }
    });
    let _ = futures_util::future::select(sleeper.sleep(ms), stop_poll).await;
}

/// Random-source seam for [`add_jitter`]. Tests use [`FixedJitter`].
pub trait Jitter: Send + Sync {
    fn apply(&self, ms: f64) -> f64;
}

/// `Math.random()`-backed jitter for production.
pub struct RandomJitter;

impl Jitter for RandomJitter {
    fn apply(&self, ms: f64) -> f64 {
        add_jitter(ms)
    }
}

/// Deterministic jitter: always uses `unit` as `Math.random()`'s value.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FixedJitter(pub f64);

impl Jitter for FixedJitter {
    fn apply(&self, ms: f64) -> f64 {
        add_jitter_with(ms, self.0)
    }
}

// ─── Numeric / display helpers ──────────────────────────────────────────────

/// JavaScript `Math.round`: nearest integer, ties toward `+∞`.
pub fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// JavaScript `Number.prototype.toFixed(digits)` for a non-negative value.
/// V8 breaks decimal ties away from zero, unlike Rust's `{:.n}` (ties to even).
pub fn js_to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() {
        return format!("{value}");
    }
    let factor = 10f64.powi(digits as i32);
    let scaled = js_round(value * factor);
    if digits == 0 {
        return format!("{scaled}");
    }
    let sign = if scaled < 0.0 { "-" } else { "" };
    let abs = scaled.abs();
    let integer = (abs / factor).floor();
    let fraction = (abs - integer * factor).round() as u64;
    format!("{sign}{integer}.{fraction:0width$}", width = digits)
}

/// `${number}` for the integer values this host prints (capacities, ms).
pub fn js_number(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// `addJitter` (`bridgeMain.ts:1615-1617`): ±25% jitter, floored at zero.
/// `unit` is the `Math.random()` value in `[0, 1)`.
pub fn add_jitter_with(ms: f64, unit: f64) -> f64 {
    (ms + ms * 0.25 * (2.0 * unit - 1.0)).max(0.0)
}

/// `addJitter` with a real random source. `getrandom` failing is not a
/// transport error; fall back to the system clock so the bridge still backs
/// off (legacy's `Math.random()` cannot fail).
pub fn add_jitter(ms: f64) -> f64 {
    add_jitter_with(ms, random_unit())
}

fn random_unit() -> f64 {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        let value = u64::from_le_bytes(bytes);
        return (value >> 11) as f64 / (1u64 << 53) as f64;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0);
    f64::from(nanos) / 1_000_000_000.0
}

/// `formatDelay` (`bridgeMain.ts:1619-1621`).
pub fn format_delay(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{}s", js_to_fixed(ms / 1000.0, 1))
    } else {
        format!("{}ms", js_round(ms) as i64)
    }
}

/// `formatDuration` (`src/utils/format.ts:34-96`) with default options.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_duration(ms: f64) -> String {
    if ms < 60_000.0 {
        if ms == 0.0 {
            return "0s".to_owned();
        }
        if ms < 1.0 {
            return format!("{}s", js_to_fixed(ms / 1000.0, 1));
        }
        return format!("{}s", (ms / 1000.0).floor() as i64);
    }

    let mut days = (ms / 86_400_000.0).floor() as i64;
    let mut hours = ((ms % 86_400_000.0) / 3_600_000.0).floor() as i64;
    let mut minutes = ((ms % 3_600_000.0) / 60_000.0).floor() as i64;
    let mut seconds = js_round((ms % 60_000.0) / 1000.0) as i64;

    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }

    if days > 0 {
        return format!("{days}d {hours}h {minutes}m");
    }
    if hours > 0 {
        return format!("{hours}h {minutes}m {seconds}s");
    }
    if minutes > 0 {
        return format!("{minutes}m {seconds}s");
    }
    format!("{seconds}s")
}

// ─── Width-aware truncation (`src/utils/truncate.ts:63-77`) ─────────────────

/// `stringWidth` — terminal columns, `ratatui`'s measured width. Legacy uses
/// `Bun.stringWidth`; for the ASCII/CJK/emoji a session title carries the two
/// agree. Copied from the vetted port in `rust/tty.rs:4499` rather than
/// re-deriving it (this file may not import an undeclared sibling module).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn string_width(text: &str) -> usize {
    use ratatui::text::Span;
    Span::raw(text).width()
}

/// `truncateToWidth` (`src/utils/truncate.ts:63-77`): keep whole characters
/// while they fit `maxWidth - 1`, then append `…`; `maxWidth <= 1` is the
/// ellipsis alone.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn truncate_to_width(text: &str, max_width: usize) -> String {
    if string_width(text) <= max_width {
        return text.to_owned();
    }
    if max_width <= 1 {
        return "\u{2026}".to_owned();
    }
    let mut width = 0usize;
    let mut result = String::new();
    for character in text.chars() {
        let character_width = string_width(&character.to_string());
        if width + character_width > max_width - 1 {
            break;
        }
        result.push(character);
        width += character_width;
    }
    result.push('\u{2026}');
    result
}

/// JavaScript `\s` plus `String.prototype.trim`'s whitespace set.
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000a}'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{000d}'
            | '\u{0020}'
            | '\u{00a0}'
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

/// `deriveSessionTitle` (`bridgeMain.ts:1956-1960`): collapse whitespace to a
/// single line, trim, then width-truncate to [`TITLE_MAX_LEN`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn derive_session_title(text: &str) -> String {
    let mut flat = String::with_capacity(text.len());
    let mut in_whitespace = false;
    for character in text.chars() {
        if is_js_whitespace(character) {
            if !flat.is_empty() {
                in_whitespace = true;
            }
        } else {
            if in_whitespace {
                flat.push(' ');
                in_whitespace = false;
            }
            flat.push(character);
        }
    }
    truncate_to_width(&flat, TITLE_MAX_LEN)
}

// ─── CLI surface (`bridgeMain.ts:1699-1951`) ───────────────────────────────

/// `ParsedArgs` (`bridgeMain.ts:1699-1718`).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedArgs {
    pub verbose: bool,
    pub sandbox: bool,
    pub debug_file: Option<String>,
    /// `parseInt(value, 10) * 1000`; `NaN` (non-numeric input) is preserved
    /// because legacy's `?? DEFAULT_SESSION_TIMEOUT_MS` does not replace NaN.
    pub session_timeout_ms: Option<f64>,
    pub permission_mode: Option<String>,
    pub name: Option<String>,
    /// `None` when no `--spawn` flag was given.
    pub spawn_mode: Option<SpawnMode>,
    /// `None` when no `--capacity` flag was given.
    pub capacity: Option<f64>,
    /// `--[no-]create-session-in-dir`; `None` = default (on).
    pub create_session_in_dir: Option<bool>,
    pub session_id: Option<String>,
    pub continue_session: bool,
    pub help: bool,
    pub error: Option<String>,
}

/// Build-time + environment inputs to [`parse_args_with`].
#[derive(Debug, Clone, Copy)]
pub struct ParseOptions<'a> {
    /// `feature('KAIROS')`.
    pub kairos: bool,
    /// `process.cwd()`, used by `path.resolve` for `--debug-file`.
    pub cwd: &'a str,
}

/// `parseArgs` with this build's flags (`KAIROS_FEATURE_ON`).
pub fn parse_args<S: AsRef<str>>(args: &[S]) -> ParsedArgs {
    let cwd = std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    parse_args_with(
        args,
        ParseOptions {
            kairos: KAIROS_FEATURE_ON,
            cwd: &cwd,
        },
    )
}

/// `parseSpawnValue` (`bridgeMain.ts:1722-1727`).
pub fn parse_spawn_value(raw: Option<&str>) -> Result<SpawnMode, String> {
    match raw {
        Some("session") => Ok(SpawnMode::SingleSession),
        Some("same-dir") => Ok(SpawnMode::SameDir),
        Some("worktree") => Ok(SpawnMode::Worktree),
        _ => Err(format!(
            "--spawn requires one of: {} (got: {})",
            SPAWN_FLAG_VALUES.join(", "),
            raw.unwrap_or("<missing>")
        )),
    }
}

/// JavaScript `parseInt(value, 10)`: optional whitespace and sign, then the
/// longest prefix of decimal digits; `None` is `NaN`.
pub fn js_parse_int_10(raw: &str) -> Option<f64> {
    let trimmed = raw.trim_start_matches(|c: char| is_js_whitespace(c));
    let mut chars = trimmed.chars().peekable();
    let mut sign = 1.0f64;
    match chars.peek() {
        Some('-') => {
            sign = -1.0;
            chars.next();
        }
        Some('+') => {
            chars.next();
        }
        _ => {}
    }
    let mut digits = String::new();
    while let Some(character) = chars.peek().copied() {
        if character.is_ascii_digit() {
            digits.push(character);
            chars.next();
        } else {
            break;
        }
    }
    if digits.is_empty() {
        return None;
    }
    let value: f64 = digits.parse().ok()?;
    Some(sign * value)
}

/// `parseCapacityValue` (`bridgeMain.ts:1729-1735`).
pub fn parse_capacity_value(raw: Option<&str>) -> Result<f64, String> {
    let parsed = raw.and_then(js_parse_int_10);
    match parsed {
        Some(value) if value >= 1.0 => Ok(value),
        _ => Err(format!(
            "--capacity requires a positive integer (got: {})",
            raw.unwrap_or("<missing>")
        )),
    }
}

/// Node `path.resolve`: absolute against `cwd`, `.`/`..` collapsed lexically
/// (symlinks are not resolved, matching `path.resolve`).
pub fn resolve_path(raw: &str, cwd: &str) -> String {
    let path = Path::new(raw);
    let joined = if path.is_absolute() || cwd.is_empty() {
        PathBuf::from(path)
    } else {
        Path::new(cwd).join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized.to_string_lossy().into_owned()
}

#[derive(Default)]
struct ArgsBuilder {
    verbose: bool,
    sandbox: bool,
    debug_file: Option<String>,
    session_timeout_ms: Option<f64>,
    permission_mode: Option<String>,
    name: Option<String>,
    spawn_mode: Option<SpawnMode>,
    capacity: Option<f64>,
    create_session_in_dir: Option<bool>,
    session_id: Option<String>,
    continue_session: bool,
    help: bool,
}

impl ArgsBuilder {
    fn finish(self, error: Option<String>) -> ParsedArgs {
        ParsedArgs {
            verbose: self.verbose,
            sandbox: self.sandbox,
            debug_file: self.debug_file,
            session_timeout_ms: self.session_timeout_ms,
            permission_mode: self.permission_mode,
            name: self.name,
            spawn_mode: self.spawn_mode,
            capacity: self.capacity,
            create_session_in_dir: self.create_session_in_dir,
            session_id: self.session_id,
            continue_session: self.continue_session,
            help: self.help,
            error,
        }
    }
}

/// `parseArgs` (`bridgeMain.ts:1737-1888`), branch-for-branch. `KAIROS`
/// guards `--session-id`/`--continue`; all other flags are unconditional.
pub fn parse_args_with<S: AsRef<str>>(args: &[S], options: ParseOptions<'_>) -> ParsedArgs {
    let mut builder = ArgsBuilder::default();
    let mut index = 0usize;

    while index < args.len() {
        let arg = args[index].as_ref();
        if arg == "--help" || arg == "-h" {
            builder.help = true;
        } else if arg == "--verbose" || arg == "-v" {
            builder.verbose = true;
        } else if arg == "--sandbox" {
            builder.sandbox = true;
        } else if arg == "--no-sandbox" {
            builder.sandbox = false;
        } else if arg == "--debug-file" && index + 1 < args.len() {
            index += 1;
            builder.debug_file = Some(resolve_path(args[index].as_ref(), options.cwd));
        } else if let Some(value) = arg.strip_prefix("--debug-file=") {
            builder.debug_file = Some(resolve_path(value, options.cwd));
        } else if arg == "--session-timeout" && index + 1 < args.len() {
            index += 1;
            builder.session_timeout_ms =
                Some(js_parse_int_10(args[index].as_ref()).unwrap_or(f64::NAN) * 1000.0);
        } else if let Some(value) = arg.strip_prefix("--session-timeout=") {
            builder.session_timeout_ms = Some(js_parse_int_10(value).unwrap_or(f64::NAN) * 1000.0);
        } else if arg == "--permission-mode" && index + 1 < args.len() {
            index += 1;
            builder.permission_mode = Some(args[index].as_ref().to_owned());
        } else if let Some(value) = arg.strip_prefix("--permission-mode=") {
            builder.permission_mode = Some(value.to_owned());
        } else if arg == "--name" && index + 1 < args.len() {
            index += 1;
            builder.name = Some(args[index].as_ref().to_owned());
        } else if let Some(value) = arg.strip_prefix("--name=") {
            builder.name = Some(value.to_owned());
        } else if options.kairos && arg == "--session-id" && index + 1 < args.len() {
            index += 1;
            let value = args[index].as_ref();
            if value.is_empty() {
                return builder.finish(Some("--session-id requires a value".to_owned()));
            }
            builder.session_id = Some(value.to_owned());
        } else if options.kairos {
            if let Some(value) = arg.strip_prefix("--session-id=") {
                if value.is_empty() {
                    return builder.finish(Some("--session-id requires a value".to_owned()));
                }
                builder.session_id = Some(value.to_owned());
            } else if arg == "--continue" || arg == "-c" {
                builder.continue_session = true;
            } else if let Some(outcome) =
                parse_spawn_or_capacity(arg, args, &mut index, &mut builder)
            {
                if let Some(error) = outcome {
                    return builder.finish(Some(error));
                }
            } else {
                return builder.finish(Some(unknown_argument(arg)));
            }
        } else if let Some(outcome) = parse_spawn_or_capacity(arg, args, &mut index, &mut builder) {
            if let Some(error) = outcome {
                return builder.finish(Some(error));
            }
        } else if arg == "--create-session-in-dir" {
            builder.create_session_in_dir = Some(true);
        } else if arg == "--no-create-session-in-dir" {
            builder.create_session_in_dir = Some(false);
        } else {
            return builder.finish(Some(unknown_argument(arg)));
        }
        index += 1;
    }

    // `--capacity` only makes sense for multi-session modes.
    if builder.spawn_mode == Some(SpawnMode::SingleSession) && builder.capacity.is_some() {
        return builder.finish(Some(
            "--capacity cannot be used with --spawn=session (single-session mode has fixed capacity 1)."
                .to_owned(),
        ));
    }

    // `--session-id` / `--continue` are incompatible with fresh-session flags
    // and with each other.
    if (builder.session_id.is_some() || builder.continue_session)
        && (builder.spawn_mode.is_some()
            || builder.capacity.is_some()
            || builder.create_session_in_dir.is_some())
    {
        return builder.finish(Some(
            "--session-id and --continue cannot be used with --spawn, --capacity, or --create-session-in-dir."
                .to_owned(),
        ));
    }
    if builder.session_id.is_some() && builder.continue_session {
        return builder.finish(Some(
            "--session-id and --continue cannot be used together.".to_owned(),
        ));
    }

    builder.finish(None)
}

fn unknown_argument(arg: &str) -> String {
    format!("Unknown argument: {arg}\nRun 'claude remote-control --help' for usage.")
}

/// Returns `None` when `arg` is not a `--spawn`/`--capacity` flag,
/// `Some(None)` on success and `Some(Some(error))` on a parse error.
fn parse_spawn_or_capacity<S: AsRef<str>>(
    arg: &str,
    args: &[S],
    index: &mut usize,
    builder: &mut ArgsBuilder,
) -> Option<Option<String>> {
    if arg == "--spawn" || arg.starts_with("--spawn=") {
        if builder.spawn_mode.is_some() {
            return Some(Some("--spawn may only be specified once".to_owned()));
        }
        let raw = if let Some(value) = arg.strip_prefix("--spawn=") {
            Some(value.to_owned())
        } else {
            *index += 1;
            args.get(*index).map(|value| value.as_ref().to_owned())
        };
        return Some(match parse_spawn_value(raw.as_deref()) {
            Ok(mode) => {
                builder.spawn_mode = Some(mode);
                None
            }
            Err(error) => Some(error),
        });
    }
    if arg == "--capacity" || arg.starts_with("--capacity=") {
        if builder.capacity.is_some() {
            return Some(Some("--capacity may only be specified once".to_owned()));
        }
        let raw = if let Some(value) = arg.strip_prefix("--capacity=") {
            Some(value.to_owned())
        } else {
            *index += 1;
            args.get(*index).map(|value| value.as_ref().to_owned())
        };
        return Some(match parse_capacity_value(raw.as_deref()) {
            Ok(value) => {
                builder.capacity = Some(value);
                None
            }
            Err(error) => Some(error),
        });
    }
    None
}

/// `printHelp` (`bridgeMain.ts:1889-1951`) as a pure string.
///
/// `show_server` is `isMultiSessionSpawnEnabled()`; `permission_modes` is
/// `EXTERNAL_PERMISSION_MODES` in this build.
pub fn help_text(kairos: bool, show_server: bool, permission_modes: &[&str]) -> String {
    let modes = permission_modes.join(", ");
    let server_options = if show_server {
        format!(
            "  --spawn <mode>                   Spawn mode: same-dir, worktree, session\n                                   (default: same-dir)\n  --capacity <N>                   Max concurrent sessions in worktree or\n                                   same-dir mode (default: {})\n  --[no-]create-session-in-dir     Pre-create a session in the current\n                                   directory; in worktree mode this session\n                                   stays in cwd while on-demand sessions get\n                                   isolated worktrees (default: on)\n",
            js_number(SPAWN_SESSIONS_DEFAULT)
        )
    } else {
        String::new()
    };
    let server_description = if show_server {
        "\n  Remote Control runs as a persistent server that accepts multiple concurrent\n  sessions in the current directory. One session is pre-created on start so\n  you have somewhere to type immediately. Use --spawn=worktree to isolate\n  each on-demand session in its own git worktree, or --spawn=session for\n  the classic single-session mode (exits when that session ends). Press 'w'\n  during runtime to toggle between same-dir and worktree.\n"
    } else {
        ""
    };
    let server_note = if show_server {
        "  - Worktree mode requires a git repository or WorktreeCreate/WorktreeRemove hooks\n"
    } else {
        ""
    };
    let kairos_options = if kairos {
        "  -c, --continue                   Resume the last session in this directory\n  --session-id <id>                Resume a specific session by ID (cannot be\n                                   used with spawn flags or --continue)\n"
    } else {
        ""
    };
    format!(
        "\nRemote Control - Connect your local environment to claude.ai/code\n\nUSAGE\n  claude remote-control [options]\nOPTIONS\n  --name <name>                    Name for the session (shown on claude.ai/code)\n{kairos_options}  --permission-mode <mode>         Permission mode for spawned sessions\n                                   ({modes})\n  --debug-file <path>              Write debug logs to file\n  -v, --verbose                    Enable verbose output\n  -h, --help                       Show this help\n{server_options}\nDESCRIPTION\n  Remote Control allows you to control sessions on your local device from\n  claude.ai/code (https://claude.ai/code). Run this command in the\n  directory you want to work in, then connect from the Claude app or web.\n{server_description}\nNOTES\n  - You must be logged in with a Claude account that has a subscription\n  - Run `claude` first in the directory to accept the workspace trust dialog\n{server_note}"
    )
}

// ─── Poll-loop scheduling (`bridgeMain.ts:616-800`) ────────────────────────

/// Values of `getPollIntervalConfig()` (`src/bridge/pollConfig.ts`). The
/// GrowthBook-backed source itself is an unported seam; these are the inputs
/// the poll loop branches on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollIntervalConfig {
    pub reclaim_older_than_ms: Option<u64>,
    pub multisession_poll_interval_ms_at_capacity: u64,
    /// `0` disables the non-exclusive heartbeat mode.
    pub non_exclusive_heartbeat_interval_ms: u64,
    pub multisession_poll_interval_ms_partial_capacity: u64,
    pub multisession_poll_interval_ms_not_at_capacity: u64,
}

/// What the loop does after a poll attempt (`runBridgeLoop`'s `while` body).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollDecision {
    /// Work (or a stale work item) is available: enter the dispatch switch.
    Dispatch,
    /// `!work` with spare capacity: sleep before the next poll.
    Sleep { ms: u64 },
    /// `!work` at capacity with heartbeat mode enabled: loop heartbeats until
    /// the poll deadline / capacity change / abort. `poll_deadline_ms` is
    /// `None` when at-capacity polling is disabled (`atCapMs <= 0`).
    HeartbeatLoop {
        heartbeat_interval_ms: u64,
        poll_deadline_ms: Option<u64>,
        at_capacity_ms: u64,
    },
    /// `!work` at capacity with heartbeat mode and at-capacity polling both
    /// disabled: legacy takes no sleep and continues immediately.
    NoDelay,
}

/// `runBridgeLoop`'s `!work` branch, plus the top-of-iteration poll result.
/// `active_sessions >= max_sessions` is the live at-capacity test.
pub fn poll_decision(
    work_available: bool,
    active_sessions: usize,
    max_sessions: f64,
    config: &PollIntervalConfig,
) -> PollDecision {
    if work_available {
        return PollDecision::Dispatch;
    }
    let at_capacity = active_sessions as f64 >= max_sessions;
    if at_capacity {
        if config.non_exclusive_heartbeat_interval_ms > 0 {
            return PollDecision::HeartbeatLoop {
                heartbeat_interval_ms: config.non_exclusive_heartbeat_interval_ms,
                poll_deadline_ms: if config.multisession_poll_interval_ms_at_capacity > 0 {
                    Some(config.multisession_poll_interval_ms_at_capacity)
                } else {
                    None
                },
                at_capacity_ms: config.multisession_poll_interval_ms_at_capacity,
            };
        }
        if config.multisession_poll_interval_ms_at_capacity > 0 {
            return PollDecision::Sleep {
                ms: config.multisession_poll_interval_ms_at_capacity,
            };
        }
        return PollDecision::NoDelay;
    }
    let interval = if active_sessions > 0 {
        config.multisession_poll_interval_ms_partial_capacity
    } else {
        config.multisession_poll_interval_ms_not_at_capacity
    };
    PollDecision::Sleep { ms: interval }
}

// ─── Work-item dispatch (`bridgeMain.ts:755-1240`) ─────────────────────────

/// The switch in `runBridgeLoop` after a work item is fetched, encoded as an
/// ordered list of steps. The executor (unported `runBridgeLoop`) performs
/// them top to bottom; tests assert the order because the order is the
/// protocol (e.g. `ack` must happen only after the capacity guard).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchStep {
    /// `ackWork()`: logs `[bridge:work] Acknowledging workId=…` then calls
    /// `acknowledgeWork`; a failure is non-fatal and re-delivery is handled by
    /// the other branches.
    Ack,
    /// `logger.log_error(...)` text.
    LogError(String),
    /// `logger.log_verbose(...)` text.
    LogVerbose(String),
    /// `logForDebugging(...)` text (telemetry seam).
    LogDebug(String),
    /// `existingHandle.updateAccessToken(token)`.
    UpdateAccessToken { session_id: String, token: String },
    /// `sessionIngressTokens.set(sessionId, token)`.
    SetIngressToken { session_id: String, token: String },
    /// `sessionWorkIds.set(sessionId, workId)`.
    SetWorkId { session_id: String, work_id: String },
    /// `tokenRefresh?.schedule(sessionId, token)`.
    ScheduleTokenRefresh { session_id: String },
    /// `completedWorkIds.add(workId)`.
    MarkCompleted,
    /// `trackCleanup(stopWorkWithRetry(...))`.
    StopWorkRetry,
    /// Spawn a child session for this work item.
    Spawn,
}

/// Throttle applied after the switch (`atCapacityBeforeSwitch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Throttle {
    None,
    Sleep(u64),
    /// `heartbeatActiveWorkItems()` then `sleep(ms)`.
    HeartbeatThenSleep(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchPlan {
    pub steps: Vec<DispatchStep>,
    pub throttle: Throttle,
}

/// Inputs to one dispatch decision. `secret_error` is `Some` when
/// `decodeWorkSecret` threw; `session_ingress_token` is then `None`.
#[derive(Debug, Clone)]
pub struct DispatchContext<'a> {
    pub work: &'a WorkResponse,
    pub secret_error: Option<&'a str>,
    pub session_ingress_token: Option<&'a str>,
    pub session_active: bool,
    pub active_sessions: usize,
    pub max_sessions: f64,
    pub already_completed: bool,
}

fn capacity_throttle(at_capacity: bool, config: &PollIntervalConfig) -> Throttle {
    if !at_capacity {
        return Throttle::None;
    }
    if config.non_exclusive_heartbeat_interval_ms > 0 {
        Throttle::HeartbeatThenSleep(config.non_exclusive_heartbeat_interval_ms)
    } else if config.multisession_poll_interval_ms_at_capacity > 0 {
        Throttle::Sleep(config.multisession_poll_interval_ms_at_capacity)
    } else {
        Throttle::None
    }
}

/// Legacy `isEnvTruthy` (`src/utils/envUtils.ts:32-37`).
fn is_env_truthy(value: Option<&str>) -> bool {
    matches!(
        value.map(|value| value.to_ascii_lowercase()),
        Some(ref normalized) if ["1", "true", "yes", "on"]
            .contains(&normalized.trim())
    )
}

/// Register the CCR v2 worker with one retry after 2 s
/// (`bridgeMain.ts:921-957`). The register call blocks the executor for the
/// HTTP round trip, like the rest of the blocking transport.
async fn register_worker_with_retry(
    sdk_url: &str,
    session_ingress_token: &str,
    logger: &dyn BridgeLogger,
    sleeper: &dyn Sleeper,
) -> Result<u64, String> {
    for attempt in 1..=2 {
        match crate::bridge_api::register_worker(sdk_url, session_ingress_token) {
            Ok(epoch) => {
                logger.log_verbose(&format!(
                    "[bridge:session] CCR v2: registered worker epoch={epoch} attempt={attempt}"
                ));
                return Ok(epoch);
            }
            Err(error) => {
                if attempt == 2 {
                    return Err(error);
                }
                logger.log_verbose(&format!(
                    "[bridge:session] CCR v2: registerWorker attempt {attempt} failed, retrying: {error}"
                ));
                sleeper.sleep(2_000.0).await;
            }
        }
    }
    unreachable!("the retry loop always returns")
}

/// Proactive session-ingress token refresh (`createTokenRefreshScheduler`,
/// `bridgeMain.ts:279-313`): schedules a refresh 5 minutes before the
/// session JWT expires. The host loop polls [`Self::poll_due`] each
/// iteration; v1 sessions get `handle.updateAccessToken`, v2 sessions get a
/// `reconnectSession` (their JWTs cannot be swapped in place).
pub struct TokenRefreshScheduler {
    scheduled: std::sync::Mutex<std::collections::HashMap<String, (String, i64)>>,
}

impl TokenRefreshScheduler {
    pub fn new() -> Self {
        Self {
            scheduled: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Schedule (or reschedule) a refresh for `session_id` at expiry − 5 min.
    /// A token without a decodable expiry cannot be scheduled and is ignored,
    /// exactly like legacy's scheduler with an unparseable JWT.
    pub fn schedule(&self, session_id: &str, token: &str) {
        let Some(expiry_seconds) = crate::bridge_repl::decode_jwt_expiry(token) else {
            return;
        };
        let deadline_ms = (expiry_seconds * 1000.0 - 300_000.0) as i64;
        self.scheduled
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(session_id.to_owned(), (token.to_owned(), deadline_ms));
    }

    pub fn cancel(&self, session_id: &str) {
        self.scheduled
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(session_id);
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn cancel_all(&self) {
        self.scheduled
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    /// Due refreshes at `now_ms`, removing them from the schedule (each
    /// session refreshes once per schedule call, like legacy's one-shot
    /// timer).
    pub fn poll_due(&self, now_ms: i64) -> Vec<(String, String)> {
        let mut guard = self
            .scheduled
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let due: Vec<(String, String)> = guard
            .iter()
            .filter(|(_, (_, deadline))| *deadline <= now_ms)
            .map(|(session_id, (token, _))| (session_id.clone(), token.clone()))
            .collect();
        for (session_id, _) in &due {
            guard.remove(session_id);
        }
        due
    }
}

impl Default for TokenRefreshScheduler {
    fn default() -> Self {
        Self::new()
    }
}

/// Effective spawn mode (`bridgeMain.ts:2278-2302`). Precedence: resume >
/// explicit `--spawn` > saved project pref > default. The interactive
/// first-run prompt that *writes* the saved pref is not part of this port
/// (it needs a TTY dialog); readers of the pref are. The multi-session gate
/// default is taken as on (same-dir), matching this build's host, which is
/// always multi-session capable.
pub fn effective_spawn_mode(
    resuming: bool,
    flag: Option<SpawnMode>,
    saved: Option<SpawnMode>,
) -> SpawnMode {
    if resuming {
        SpawnMode::SingleSession
    } else if let Some(flag) = flag {
        flag
    } else if let Some(saved) = saved {
        saved
    } else {
        SpawnMode::SameDir
    }
}

/// Parse a saved `remoteControlSpawnMode` value. Worktree is only honoured
/// when a worktree can actually be created (git repo or hook); otherwise
/// the caller falls back to same-dir with legacy's warning.
pub fn saved_spawn_mode(raw: Option<&str>, worktree_available: bool) -> Option<SpawnMode> {
    match raw {
        Some("worktree") if !worktree_available => Some(SpawnMode::SameDir),
        Some("worktree") => Some(SpawnMode::Worktree),
        Some("same-dir") => Some(SpawnMode::SameDir),
        Some("single-session") => Some(SpawnMode::SingleSession),
        _ => None,
    }
}

/// `DEFAULT_POLL_CONFIG` (`src/bridge/pollConfigDefaults.ts:55-82`) restricted
/// to the fields [`PollIntervalConfig`] carries. GrowthBook tuning is an
/// unported seam; these are the shipped defaults (heartbeat disabled,
/// reclaim 5000 ms).
pub fn default_poll_interval_config() -> PollIntervalConfig {
    PollIntervalConfig {
        reclaim_older_than_ms: Some(5_000),
        multisession_poll_interval_ms_at_capacity: 600_000,
        non_exclusive_heartbeat_interval_ms: 0,
        multisession_poll_interval_ms_partial_capacity: 2_000,
        multisession_poll_interval_ms_not_at_capacity: 2_000,
    }
}

/// No-op [`BridgeEventSink`] for callers that have no telemetry seam wired
/// (the bridge host loop's stop-work path only uses its debug surface).
pub struct NullEventSink;

impl BridgeEventSink for NullEventSink {
    fn debug(&self, _message: &str) {}

    fn error(&self, _message: &str) {}

    fn event(&self, _name: &str, _fields: &[(&str, EventValue)]) {}

    fn diagnostics(&self, _level: &str, _name: &str, _fields: &[(&str, EventValue)]) {}
}

/// Decode a work item's `secret` (`workSecret.ts`): base64url JSON into
/// [`WorkSecret`]. The error text is what `plan_work_dispatch` logs.
fn decode_work_secret(work: &WorkResponse) -> Result<WorkSecret, String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&work.secret)
        .map_err(|error| format!("invalid base64 work secret: {error}"))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("invalid work secret JSON: {error}"))
}

/// The `runBridgeLoop` host (`bridgeMain.ts`): register-then-poll forever,
/// dispatching work items through the ported [`poll_decision`]/
/// [`plan_work_dispatch`] planners and executing their steps with the
/// injected seams.
///
/// Cancellation is cooperative: `should_stop` is polled each iteration and
/// `Ok(())` is returned when it fires; fatal API errors propagate as
/// `Err`. Session completion is logged and, when
/// [`should_stop_work`] says so, stopped server-side. The
/// `workerEpoch`/CCR-v2 branch, token-refresh scheduling, and the
/// worktree/same-dir spawn-mode prompt are not part of this loop — the
/// spawn always uses the configured spawn mode and the v1 SDK URL.
pub async fn run_bridge_host(
    config: &BridgeConfig,
    registered: &RegisteredEnvironment,
    client: &dyn BridgeApiClient,
    spawner: &dyn SessionSpawner,
    logger: &dyn BridgeLogger,
    sleeper: &dyn Sleeper,
    poll_config: &PollIntervalConfig,
    should_stop: impl Fn() -> bool,
) -> Result<(), BridgeApiError> {
    let environment_id = registered.environment_id.clone();
    let environment_secret = registered.environment_secret.clone();
    logger.print_banner(config, &environment_id);
    let mut active: std::collections::HashMap<String, Box<dyn SessionHandle>> =
        std::collections::HashMap::new();
    let mut completed: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut ingress_tokens: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut work_ids: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut v2_sessions: std::collections::HashSet<String> = std::collections::HashSet::new();
    let token_refresh = TokenRefreshScheduler::new();

    loop {
        if should_stop() {
            logger.log_status("Bridge host stopping.");
            // Deregister the environment so the backend stops re-dispatching
            // to a dead host; a failure here must not mask the clean stop.
            if let Err(error) = client.deregister_environment(&environment_id).await {
                logger.log_error(&format!(
                    "Failed to deregister environment {environment_id}: {}",
                    error.message()
                ));
            }
            return Ok(());
        }
        // Reap finished sessions (10 ms poll of each `done()`).
        let finished: Vec<String> = {
            let mut done_sessions = Vec::new();
            for (session_id, handle) in &active {
                if tokio::time::timeout(std::time::Duration::from_millis(10), handle.done())
                    .await
                    .is_ok()
                {
                    done_sessions.push(session_id.clone());
                }
            }
            done_sessions
        };
        for session_id in finished {
            if let Some(handle) = active.remove(&session_id) {
                let status =
                    tokio::time::timeout(std::time::Duration::from_millis(10), handle.done())
                        .await
                        .expect("status was just observed ready");
                match status {
                    SessionDoneStatus::Completed => {
                        logger.log_session_complete(&session_id, 0.0);
                    }
                    SessionDoneStatus::Failed => {
                        logger.log_session_failed(&session_id, "session failed");
                    }
                    SessionDoneStatus::Interrupted => {
                        logger.log_session_failed(&session_id, "session interrupted");
                    }
                }
                ingress_tokens.remove(&session_id);
                v2_sessions.remove(&session_id);
                token_refresh.cancel(&session_id);
            }
        }

        // Proactive token refresh (`bridgeMain.ts:284-313`): due sessions
        // refresh v1 handles in place; v2 sessions reconnect so the server
        // re-dispatches fresh credentials.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0);
        for (session_id, token) in token_refresh.poll_due(now_ms) {
            if v2_sessions.contains(&session_id) {
                logger.log_verbose(&format!(
                    "Refreshing session {session_id} token via bridge/reconnect"
                ));
                if let Err(error) = client.reconnect_session(&environment_id, &session_id).await {
                    logger.log_error(&format!(
                        "Failed to refresh session {session_id} token: {}",
                        error.message()
                    ));
                }
            } else if let Some(handle) = active.get(&session_id) {
                handle.update_access_token(&token);
            }
        }

        let polled = client
            .poll_for_work(
                &environment_id,
                &environment_secret,
                poll_config.reclaim_older_than_ms,
            )
            .await;
        let work = match polled {
            Ok(work) => work,
            Err(error) => {
                if error.fatal().is_some() {
                    return Err(error);
                }
                logger.log_error(&format!("Poll failed: {}", error.message()));
                sleep_unless_stopped(
                    sleeper,
                    poll_config.multisession_poll_interval_ms_not_at_capacity as f64,
                    &should_stop,
                )
                .await;
                continue;
            }
        };

        match poll_decision(
            work.is_some(),
            active.len(),
            config.max_sessions,
            poll_config,
        ) {
            PollDecision::Dispatch => {
                let work = work.expect("Dispatch only follows a work item");
                dispatch_work(
                    config,
                    &environment_id,
                    &work,
                    client,
                    spawner,
                    logger,
                    sleeper,
                    &mut active,
                    &mut completed,
                    &mut ingress_tokens,
                    &mut work_ids,
                    &mut v2_sessions,
                    &token_refresh,
                )
                .await?;
            }
            PollDecision::Sleep { ms } => {
                sleep_unless_stopped(sleeper, ms as f64, &should_stop).await;
            }
            PollDecision::HeartbeatLoop {
                heartbeat_interval_ms,
                poll_deadline_ms,
                ..
            } => {
                let _ = poll_deadline_ms;
                for (session_id, _) in &active {
                    if let (Some(token), Some(work_id)) =
                        (ingress_tokens.get(session_id), work_ids.get(session_id))
                    {
                        let _ = client.heartbeat_work(&environment_id, work_id, token).await;
                    }
                }
                sleep_unless_stopped(sleeper, heartbeat_interval_ms as f64, &should_stop).await;
            }
            PollDecision::NoDelay => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_work(
    config: &BridgeConfig,
    environment_id: &str,
    work: &WorkResponse,
    client: &dyn BridgeApiClient,
    spawner: &dyn SessionSpawner,
    logger: &dyn BridgeLogger,
    sleeper: &dyn Sleeper,
    active: &mut std::collections::HashMap<String, Box<dyn SessionHandle>>,
    completed: &mut std::collections::HashSet<String>,
    ingress_tokens: &mut std::collections::HashMap<String, String>,
    work_ids: &mut std::collections::HashMap<String, String>,
    v2_sessions: &mut std::collections::HashSet<String>,
    token_refresh: &TokenRefreshScheduler,
) -> Result<(), BridgeApiError> {
    let secret = decode_work_secret(work);
    let (secret_error, session_ingress_token) = match &secret {
        Ok(secret) => (None, Some(secret.session_ingress_token.as_str())),
        Err(error) => (Some(error.as_str()), None),
    };
    let session_active = active.contains_key(&work.data.id);
    let context = DispatchContext {
        work,
        secret_error,
        session_ingress_token,
        session_active,
        active_sessions: active.len(),
        max_sessions: config.max_sessions,
        already_completed: completed.contains(&work.id),
    };
    let plan = plan_work_dispatch(&context, &default_poll_interval_config());
    for step in &plan.steps {
        match step {
            DispatchStep::Ack => {
                if let Err(error) = client.acknowledge_work(environment_id, &work.id, "").await {
                    logger.log_error(&format!(
                        "[bridge:work] Acknowledging workId={} failed: {}",
                        work.id,
                        error.message()
                    ));
                }
            }
            DispatchStep::LogError(message) => logger.log_error(message),
            DispatchStep::LogVerbose(message) => logger.log_verbose(message),
            DispatchStep::LogDebug(message) => {
                logger.log_verbose(message);
            }
            DispatchStep::MarkCompleted => {
                completed.insert(work.id.clone());
            }
            DispatchStep::StopWorkRetry => {
                stop_work_with_retry(
                    client,
                    environment_id,
                    &work.id,
                    logger,
                    &NullEventSink,
                    None,
                    &RandomJitter,
                    sleeper,
                )
                .await;
            }
            DispatchStep::Spawn => {
                if let Ok(secret) = &secret {
                    let session_id = work.data.id.clone();
                    // CCR v2 (`bridgeMain.ts:914-961`): the work secret or the
                    // ant env override selects the v2 session URL, and the
                    // worker must register for an epoch before spawning. One
                    // retry after 2 s, then the work item is completed and
                    // stopped — never spawned without an epoch.
                    let want_ccr_v2 = secret.use_code_sessions == Some(true)
                        || is_env_truthy(std::env::var("CLAUDE_BRIDGE_USE_CCR_V2").ok().as_deref());
                    let (sdk_url, use_ccr_v2, worker_epoch) = if want_ccr_v2 {
                        let sdk_url = crate::bridge_repl::build_ccr_v2_sdk_url(
                            &config.api_base_url,
                            &session_id,
                        );
                        match register_worker_with_retry(
                            &sdk_url,
                            &secret.session_ingress_token,
                            logger,
                            sleeper,
                        )
                        .await
                        {
                            Ok(epoch) => (sdk_url, true, Some(epoch)),
                            Err(error) => {
                                logger.log_error(&format!(
                                    "CCR v2 worker registration failed for session {session_id}: {error}"
                                ));
                                completed.insert(work.id.clone());
                                stop_work_with_retry(
                                    client,
                                    environment_id,
                                    &work.id,
                                    logger,
                                    &NullEventSink,
                                    None,
                                    &RandomJitter,
                                    sleeper,
                                )
                                .await;
                                return Ok(());
                            }
                        }
                    } else {
                        (
                            crate::bridge_repl::build_sdk_url(
                                &config.session_ingress_url,
                                &session_id,
                            ),
                            false,
                            None,
                        )
                    };
                    let opts = SessionSpawnOpts {
                        session_id: session_id.clone(),
                        sdk_url,
                        access_token: secret.session_ingress_token.clone(),
                        use_ccr_v2,
                        worker_epoch,
                        on_first_user_message: None,
                    };
                    ingress_tokens.insert(session_id.clone(), secret.session_ingress_token.clone());
                    match spawner.spawn(&opts, &config.dir) {
                        Ok(handle) => {
                            logger.log_session_start(&session_id, "");
                            work_ids.insert(session_id.clone(), work.id.clone());
                            if use_ccr_v2 {
                                v2_sessions.insert(session_id.clone());
                            }
                            active.insert(session_id, handle);
                        }
                        Err(error) => {
                            logger.log_session_failed(&session_id, &error);
                        }
                    }
                }
            }
            DispatchStep::SetIngressToken { session_id, token } => {
                ingress_tokens.insert(session_id.clone(), token.clone());
            }
            DispatchStep::SetWorkId {
                session_id,
                work_id,
            } => {
                work_ids.insert(session_id.clone(), work_id.clone());
            }
            DispatchStep::UpdateAccessToken { session_id, token } => {
                if let Some(handle) = active.get(session_id) {
                    handle.update_access_token(token);
                }
            }
            DispatchStep::ScheduleTokenRefresh { session_id } => {
                if let Some(token) = ingress_tokens.get(session_id) {
                    token_refresh.schedule(session_id, token);
                }
            }
        }
    }
    // Post-switch throttle (`atCapacityBeforeSwitch`).
    match plan.throttle {
        Throttle::None => {}
        Throttle::Sleep(ms) => sleeper.sleep(ms as f64).await,
        Throttle::HeartbeatThenSleep(ms) => {
            sleeper.sleep(ms as f64).await;
        }
    }
    Ok(())
}

/// `planWorkDispatch` — the ported control flow of the `switch`.
pub fn plan_work_dispatch(
    context: &DispatchContext<'_>,
    config: &PollIntervalConfig,
) -> DispatchPlan {
    let work = context.work;
    let at_capacity = context.active_sessions as f64 >= context.max_sessions;
    let post_switch = capacity_throttle(at_capacity, config);

    // Completed items are skipped BEFORE the secret is decoded.
    if context.already_completed {
        return DispatchPlan {
            steps: vec![DispatchStep::LogDebug(format!(
                "[bridge:work] Skipping already-completed workId={}",
                work.id
            ))],
            // Persistent stale redeliveries must not tight-loop at poll speed.
            throttle: if at_capacity {
                post_switch
            } else {
                Throttle::Sleep(1_000)
            },
        };
    }

    if let Some(error) = context.secret_error {
        return DispatchPlan {
            steps: vec![
                DispatchStep::LogError(format!(
                    "Failed to decode work secret for workId={}: {error}",
                    work.id
                )),
                DispatchStep::MarkCompleted,
                DispatchStep::StopWorkRetry,
            ],
            throttle: if at_capacity {
                post_switch
            } else {
                Throttle::None
            },
        };
    }

    match work.data.kind.as_str() {
        "healthcheck" => DispatchPlan {
            steps: vec![
                DispatchStep::Ack,
                DispatchStep::LogDebug("[bridge:work] Healthcheck received".to_owned()),
                DispatchStep::LogVerbose("Healthcheck received".to_owned()),
            ],
            throttle: post_switch,
        },
        "session" => {
            let session_id = work.data.id.clone();
            // `validateBridgeId` runs before the existing-session check.
            if !is_safe_bridge_id(&session_id) {
                return DispatchPlan {
                    steps: vec![
                        DispatchStep::Ack,
                        DispatchStep::LogError(format!(
                            "Invalid session_id received: {session_id}"
                        )),
                    ],
                    throttle: post_switch,
                };
            }
            let token = context.session_ingress_token.unwrap_or_default().to_owned();
            if context.session_active {
                return DispatchPlan {
                    steps: vec![
                        DispatchStep::UpdateAccessToken {
                            session_id: session_id.clone(),
                            token: token.clone(),
                        },
                        DispatchStep::SetIngressToken {
                            session_id: session_id.clone(),
                            token,
                        },
                        DispatchStep::SetWorkId {
                            session_id: session_id.clone(),
                            work_id: work.id.clone(),
                        },
                        DispatchStep::ScheduleTokenRefresh {
                            session_id: session_id.clone(),
                        },
                        DispatchStep::LogDebug(format!(
                            "[bridge:work] Updated access token for existing sessionId={session_id} workId={}",
                            work.id
                        )),
                        DispatchStep::Ack,
                    ],
                    throttle: post_switch,
                };
            }
            // At capacity: existing-session refreshes above still run, but no
            // new session is spawned and the work item is NOT acknowledged.
            if at_capacity {
                return DispatchPlan {
                    steps: vec![DispatchStep::LogDebug(format!(
                        "[bridge:work] At capacity ({active}/{max}), cannot spawn new session for workId={}",
                        work.id,
                        active = js_number(context.active_sessions as f64),
                        max = js_number(context.max_sessions),
                    ))],
                    throttle: post_switch,
                };
            }
            DispatchPlan {
                steps: vec![DispatchStep::Ack, DispatchStep::Spawn],
                throttle: post_switch,
            }
        }
        other => DispatchPlan {
            steps: vec![
                DispatchStep::Ack,
                DispatchStep::LogDebug(format!(
                    "[bridge:work] Unknown work type: {other}, skipping"
                )),
            ],
            throttle: post_switch,
        },
    }
}

// ─── Error classification and backoff (`bridgeMain.ts:1268-1404`) ──────────

/// Which error budget an error consumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ErrorTrack {
    Connection,
    General,
}

impl ErrorTrack {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorTrack::Connection => "connection",
            ErrorTrack::General => "general",
        }
    }
}

/// `BackoffConfig` (`bridgeMain.ts:59-70`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BackoffConfig {
    pub conn_initial_ms: u64,
    pub conn_cap_ms: u64,
    pub conn_give_up_ms: u64,
    pub general_initial_ms: u64,
    pub general_cap_ms: u64,
    pub general_give_up_ms: u64,
    /// SIGTERM→SIGKILL grace period on shutdown. Default 30s.
    pub shutdown_grace_ms: Option<u64>,
    /// `stopWorkWithRetry` base delay (1s/2s/4s backoff). Default 1000ms.
    pub stop_work_base_delay_ms: Option<u64>,
}

/// `DEFAULT_BACKOFF` (`bridgeMain.ts:72-80`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_BACKOFF: BackoffConfig = BackoffConfig {
    conn_initial_ms: 2_000,
    conn_cap_ms: 120_000,
    conn_give_up_ms: 600_000,
    general_initial_ms: 500,
    general_cap_ms: 30_000,
    general_give_up_ms: 600_000,
    shutdown_grace_ms: None,
    stop_work_base_delay_ms: None,
};

impl Default for BackoffConfig {
    fn default() -> Self {
        DEFAULT_BACKOFF
    }
}

/// `pollSleepDetectionThresholdMs` (`bridgeMain.ts:107-109`): 2× the
/// connection backoff cap, regardless of which track is erroring.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn poll_sleep_detection_threshold_ms(backoff: &BackoffConfig) -> u64 {
    backoff.conn_cap_ms.saturating_mul(2)
}

/// The `catch` branch's classification: connection codes and axios 5xx share
/// the connection budget; everything else uses the general budget.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_transport_error(code: Option<&str>) -> ErrorTrack {
    if is_connection_error_code(code) || is_server_error_code(code) {
        ErrorTrack::Connection
    } else {
        ErrorTrack::General
    }
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum BackoffDecision {
    Sleep { delay_ms: f64, elapsed_ms: f64 },
    GiveUp { elapsed_ms: f64 },
}

/// Result of one failed poll attempt.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BackoffOutcome {
    pub track: ErrorTrack,
    pub decision: BackoffDecision,
    /// Set when the inter-error gap exceeded
    /// [`poll_sleep_detection_threshold_ms`] and the budget was reset first.
    pub sleep_detected_gap_ms: Option<u64>,
    /// `describeAxiosError(err)` (unported seam) passed in by the caller.
    pub error_message: String,
}

/// The loop's mutable backoff state: `connBackoff`, `generalBackoff`,
/// `connErrorStart`, `generalErrorStart`, `lastPollErrorTime`.
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BackoffTracker {
    conn_backoff: f64,
    general_backoff: f64,
    conn_error_start: Option<u64>,
    general_error_start: Option<u64>,
    last_poll_error_time: Option<u64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BackoffTracker {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn connection_backoff_ms(&self) -> f64 {
        self.conn_backoff
    }

    pub fn general_backoff_ms(&self) -> f64 {
        self.general_backoff
    }

    /// Successful poll (or work handled without throwing): both budgets and
    /// both error start times reset.
    pub fn reset(&mut self) {
        self.conn_backoff = 0.0;
        self.general_backoff = 0.0;
        self.conn_error_start = None;
        self.general_error_start = None;
        self.last_poll_error_time = None;
    }

    /// One failed poll attempt. Mirrors the two symmetric blocks in
    /// `bridgeMain.ts:1276-1404`, including sleep detection, cross-track
    /// reset, doubling with cap, and give-up elapsed accounting.
    pub fn on_error(
        &mut self,
        now_ms: u64,
        track: ErrorTrack,
        config: &BackoffConfig,
        jitter: &dyn Jitter,
        error_message: &str,
    ) -> BackoffOutcome {
        let threshold = poll_sleep_detection_threshold_ms(config);

        // System sleep/wake detection, identical in both branches.
        let mut sleep_detected_gap_ms = None;
        if let Some(previous) = self.last_poll_error_time {
            let gap = now_ms.saturating_sub(previous);
            if gap > threshold {
                sleep_detected_gap_ms = Some(gap);
                self.conn_error_start = None;
                self.conn_backoff = 0.0;
                self.general_error_start = None;
                self.general_backoff = 0.0;
            }
        }
        self.last_poll_error_time = Some(now_ms);

        let (existing_start, current_backoff, initial, cap, give_up) = match track {
            ErrorTrack::Connection => (
                self.conn_error_start,
                self.conn_backoff,
                config.conn_initial_ms,
                config.conn_cap_ms,
                config.conn_give_up_ms,
            ),
            ErrorTrack::General => (
                self.general_error_start,
                self.general_backoff,
                config.general_initial_ms,
                config.general_cap_ms,
                config.general_give_up_ms,
            ),
        };
        let start = existing_start.unwrap_or(now_ms);
        match track {
            ErrorTrack::Connection => self.conn_error_start = Some(start),
            ErrorTrack::General => self.general_error_start = Some(start),
        }
        let elapsed = now_ms.saturating_sub(start) as f64;
        if elapsed >= give_up as f64 {
            return BackoffOutcome {
                track,
                decision: BackoffDecision::GiveUp {
                    elapsed_ms: elapsed,
                },
                sleep_detected_gap_ms,
                error_message: error_message.to_owned(),
            };
        }

        // Reset the other track when switching error types.
        match track {
            ErrorTrack::Connection => {
                self.general_error_start = None;
                self.general_backoff = 0.0;
            }
            ErrorTrack::General => {
                self.conn_error_start = None;
                self.conn_backoff = 0.0;
            }
        }

        let new_backoff = if current_backoff != 0.0 {
            (current_backoff * 2.0).min(cap as f64)
        } else {
            initial as f64
        };
        match track {
            ErrorTrack::Connection => self.conn_backoff = new_backoff,
            ErrorTrack::General => self.general_backoff = new_backoff,
        }
        let delay = jitter.apply(new_backoff);
        BackoffOutcome {
            track,
            decision: BackoffDecision::Sleep {
                delay_ms: delay,
                elapsed_ms: elapsed,
            },
            sleep_detected_gap_ms,
            error_message: error_message.to_owned(),
        }
    }
}

/// Emit the log/telemetry side effects for a backoff outcome, in legacy
/// order. Returns `true` when the loop must give up (break).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn apply_backoff_outcome(
    outcome: &BackoffOutcome,
    logger: &dyn BridgeLogger,
    events: &dyn BridgeEventSink,
) -> bool {
    if let Some(gap) = outcome.sleep_detected_gap_ms {
        events.debug(&format!(
            "[bridge:work] Detected system sleep ({}s gap), resetting error budget",
            js_round(gap as f64 / 1000.0) as i64
        ));
        events.diagnostics(
            "info",
            "bridge_poll_sleep_detected",
            &[("gapMs", EventValue::Num(gap as f64))],
        );
    }

    match &outcome.decision {
        BackoffDecision::GiveUp { elapsed_ms } => {
            let minutes = js_round(elapsed_ms / 60_000.0) as i64;
            match outcome.track {
                ErrorTrack::Connection => {
                    logger.log_error(&format!(
                        "Server unreachable for {minutes} minutes, giving up."
                    ));
                }
                ErrorTrack::General => {
                    logger.log_error(&format!(
                        "Persistent errors for {minutes} minutes, giving up."
                    ));
                }
            }
            events.event(
                "tengu_bridge_poll_give_up",
                &[
                    (
                        "error_type",
                        EventValue::Str(outcome.track.as_str().to_owned()),
                    ),
                    ("elapsed_ms", EventValue::Num(*elapsed_ms)),
                ],
            );
            events.diagnostics(
                "error",
                "bridge_poll_give_up",
                &[
                    (
                        "error_type",
                        EventValue::Str(outcome.track.as_str().to_owned()),
                    ),
                    ("elapsed_ms", EventValue::Num(*elapsed_ms)),
                ],
            );
            true
        }
        BackoffDecision::Sleep {
            delay_ms,
            elapsed_ms,
        } => {
            let seconds = js_round(elapsed_ms / 1000.0) as i64;
            let prefix = match outcome.track {
                ErrorTrack::Connection => "Connection error",
                ErrorTrack::General => "Poll failed",
            };
            logger.log_verbose(&format!(
                "{prefix}, retrying in {} ({seconds}s elapsed): {}",
                format_delay(*delay_ms),
                outcome.error_message
            ));
            logger.update_reconnecting_status(
                &format_delay(*delay_ms),
                &format_duration(*elapsed_ms),
            );
            false
        }
    }
}

// ─── stopWorkWithRetry (`bridgeMain.ts:1627-1676`) ─────────────────────────

/// Retry `stopWork` with exponential backoff (3 attempts, 1s/2s/4s base).
/// Fatal errors are not retried: a suppressible 403 is only debug-logged,
/// every other fatal error is logged to the user.
pub async fn stop_work_with_retry(
    api: &dyn BridgeApiClient,
    environment_id: &str,
    work_id: &str,
    logger: &dyn BridgeLogger,
    events: &dyn BridgeEventSink,
    base_delay_ms: Option<f64>,
    jitter: &dyn Jitter,
    sleeper: &dyn Sleeper,
) {
    const MAX_ATTEMPTS: usize = 3;
    let base = base_delay_ms.unwrap_or(1_000.0);

    for attempt in 1..=MAX_ATTEMPTS {
        match api.stop_work(environment_id, work_id, false).await {
            Ok(()) => {
                events.debug(&format!(
                    "[bridge:work] stopWork succeeded for workId={work_id} on attempt {attempt}/{MAX_ATTEMPTS}"
                ));
                return;
            }
            Err(BridgeApiError::Fatal(err)) => {
                if is_suppressible_403(&err) {
                    events.debug(&format!(
                        "[bridge:work] Suppressed stopWork 403 for {work_id}: {}",
                        err.message
                    ));
                } else {
                    logger.log_error(&format!("Failed to stop work {work_id}: {}", err.message));
                }
                events.diagnostics(
                    "error",
                    "bridge_stop_work_failed",
                    &[
                        ("attempts", EventValue::Num(attempt as f64)),
                        ("fatal", EventValue::Bool(true)),
                    ],
                );
                return;
            }
            Err(other) => {
                let message = other.message().to_owned();
                if attempt < MAX_ATTEMPTS {
                    let delay = jitter.apply(base * 2f64.powi(attempt as i32 - 1));
                    logger.log_verbose(&format!(
                        "Failed to stop work {work_id} (attempt {attempt}/{MAX_ATTEMPTS}), retrying in {}: {message}",
                        format_delay(delay)
                    ));
                    sleeper.sleep(delay).await;
                } else {
                    logger.log_error(&format!(
                        "Failed to stop work {work_id} after {MAX_ATTEMPTS} attempts: {message}"
                    ));
                    events.diagnostics(
                        "error",
                        "bridge_stop_work_failed",
                        &[("attempts", EventValue::Num(MAX_ATTEMPTS as f64))],
                    );
                }
            }
        }
    }
}

// ─── Session timeout / spawn (`bridgeMain.ts:127-139, 1678-1697`) ──────────

/// `effectiveSessionTimeoutMs`: `config.sessionTimeoutMs ?? DEFAULT`, then the
/// `timeoutMs > 0` guard. `NaN` disables the watchdog.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn effective_session_timeout_ms(configured: Option<f64>) -> Option<f64> {
    let timeout = configured.unwrap_or(DEFAULT_SESSION_TIMEOUT_MS);
    if timeout > 0.0 { Some(timeout) } else { None }
}

/// `onSessionTimeout` (`bridgeMain.ts:1678-1697`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn on_session_timeout(
    session_id: &str,
    timeout_ms: f64,
    logger: &dyn BridgeLogger,
    timed_out_sessions: &mut HashSet<String>,
    handle: &dyn SessionHandle,
    events: &dyn BridgeEventSink,
) {
    events.debug(&format!(
        "[bridge:session] sessionId={session_id} timed out after {}",
        format_duration(timeout_ms)
    ));
    events.event(
        "tengu_bridge_session_timeout",
        &[("timeout_ms", EventValue::Num(timeout_ms))],
    );
    logger.log_session_failed(
        session_id,
        &format!("Session timed out after {}", format_duration(timeout_ms)),
    );
    timed_out_sessions.insert(session_id.to_owned());
    handle.kill();
}

/// `safeSpawn` (`bridgeMain.ts:127-139`): spawn failures are logged globally
/// and returned as a string, never thrown.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn safe_spawn(
    spawner: &dyn SessionSpawner,
    opts: &SessionSpawnOpts,
    dir: &str,
    events: &dyn BridgeEventSink,
) -> Result<Box<dyn SessionHandle>, String> {
    match spawner.spawn(opts, dir) {
        Ok(handle) => Ok(handle),
        Err(error) => {
            events.error(&format!("Session spawn failed: {error}"));
            Err(error)
        }
    }
}

/// `spawnScriptArgs` (`bridgeMain.ts:119-125`): bundled binaries exec
/// themselves; npm installs must pass the script path so node does not
/// interpret `--sdk-url` as a node option.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn spawn_script_args(is_bundled: bool, argv1: Option<&str>) -> Vec<String> {
    match argv1 {
        _ if is_bundled => Vec::new(),
        None => Vec::new(),
        Some(script) => vec![script.to_owned()],
    }
}

// ─── Lifecycle decisions (`bridgeMain.ts:442-700, 1407-1580`) ──────────────

/// `onSessionDone`'s status coercion: a timeout-killed session that reports
/// `interrupted` is treated as `failed` so `stopWork` + archive still run.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn effective_done_status(
    was_timed_out: bool,
    raw_status: SessionDoneStatus,
) -> SessionDoneStatus {
    if was_timed_out && raw_status == SessionDoneStatus::Interrupted {
        SessionDoneStatus::Failed
    } else {
        raw_status
    }
}

/// `onSessionDone` notifies the server for every non-interrupted completion
/// that has a work id.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_stop_work(status: SessionDoneStatus, has_work_id: bool) -> bool {
    status != SessionDoneStatus::Interrupted && has_work_id
}

/// What the done handler does to the poll loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum DoneLoopAction {
    /// Interrupted / already-aborting: nothing.
    Noop,
    /// Multi-session: archive the session and keep polling.
    ArchiveAndContinue,
    /// Single-session: abort the poll loop to tear down the environment.
    AbortLoop,
}

/// `onSessionDone`'s trailing lifecycle block (`bridgeMain.ts:539-579`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn done_loop_action(
    status: SessionDoneStatus,
    loop_aborted: bool,
    spawn_mode: SpawnMode,
) -> DoneLoopAction {
    if status == SessionDoneStatus::Interrupted || loop_aborted {
        return DoneLoopAction::Noop;
    }
    if spawn_mode == SpawnMode::SingleSession {
        DoneLoopAction::AbortLoop
    } else {
        DoneLoopAction::ArchiveAndContinue
    }
}

/// One step of the graceful-shutdown sequence, in execution order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ShutdownStep {
    KillSessions,
    /// `Promise.race(all done, sleep(shutdownGraceMs ?? 30_000))`.
    AwaitGraceOrDone,
    ForceKillSessions,
    ClearSessionTimers,
    CancelTokenRefreshes,
    RemoveWorktrees,
    /// `stopWork(environmentId, workId, true)` for the snapshotted work ids.
    StopWorkAll,
    AwaitPendingCleanups,
    LogResumeHint,
    ArchiveSessions,
    DeregisterEnvironment,
    ClearBridgePointer,
    LogEnvironmentOffline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ShutdownPlan {
    /// `sessionsToArchive`: active sessions in insertion order, then the
    /// pre-created initial session if it is not already present. Populated even
    /// on the resumable path (legacy builds the set before the early return)
    /// but no [`ShutdownStep::ArchiveSessions`] step is emitted there.
    pub archive_session_ids: Vec<String>,
    pub deregister: bool,
    pub clear_pointer: bool,
    pub resume_message: Option<String>,
    pub steps: Vec<ShutdownStep>,
}

/// Build the ordered graceful-shutdown plan (`bridgeMain.ts:1407-1580`).
/// `has_pending_cleanups` is `pendingCleanups.size > 0` at decision time.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plan_shutdown(
    active_session_ids: &[String],
    initial_session_id: Option<&str>,
    spawn_mode: SpawnMode,
    fatal_exit: bool,
    kairos: bool,
    has_pending_cleanups: bool,
) -> ShutdownPlan {
    let mut archive_session_ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for session_id in active_session_ids {
        if seen.insert(session_id.clone()) {
            archive_session_ids.push(session_id.clone());
        }
    }
    if let Some(initial) = initial_session_id {
        if seen.insert(initial.to_owned()) {
            archive_session_ids.push(initial.to_owned());
        }
    }

    let mut steps = Vec::new();
    if !active_session_ids.is_empty() {
        steps.extend([
            ShutdownStep::KillSessions,
            ShutdownStep::AwaitGraceOrDone,
            ShutdownStep::ForceKillSessions,
            ShutdownStep::ClearSessionTimers,
            ShutdownStep::CancelTokenRefreshes,
            ShutdownStep::RemoveWorktrees,
            ShutdownStep::StopWorkAll,
        ]);
    }
    if has_pending_cleanups {
        steps.push(ShutdownStep::AwaitPendingCleanups);
    }

    // Single-session resume: leave the session and environment alive so
    // `--session-id` can resume; skip archive, deregister and pointer clear.
    if kairos
        && spawn_mode == SpawnMode::SingleSession
        && initial_session_id.is_some()
        && !fatal_exit
    {
        steps.push(ShutdownStep::LogResumeHint);
        return ShutdownPlan {
            archive_session_ids,
            deregister: false,
            clear_pointer: false,
            resume_message: Some(
                "Resume this session by running `claude remote-control --continue`".to_owned(),
            ),
            steps,
        };
    }

    if !archive_session_ids.is_empty() {
        steps.push(ShutdownStep::ArchiveSessions);
    }
    steps.push(ShutdownStep::DeregisterEnvironment);
    steps.push(ShutdownStep::ClearBridgePointer);
    steps.push(ShutdownStep::LogEnvironmentOffline);

    ShutdownPlan {
        archive_session_ids,
        deregister: true,
        clear_pointer: true,
        resume_message: None,
        steps,
    }
}

// ─── Headless entrypoint helpers (`bridgeMain.ts:2785-2999`) ───────────────

/// `BridgeHeadlessPermanentError` (`bridgeMain.ts:2795-2803`): a config error
/// the supervisor must NOT retry.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeHeadlessPermanentError {
    pub message: String,
}

impl std::fmt::Display for BridgeHeadlessPermanentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BridgeHeadlessPermanentError {}

/// How the daemon worker should map a headless config failure.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum HeadlessConfigError {
    /// Exit with `EXIT_CODE_PERMANENT`; the supervisor parks the worker.
    Permanent(BridgeHeadlessPermanentError),
    /// Let the supervisor back off and respawn.
    Transient(String),
}

/// `bridgeMain.ts:2200-2212` / `:2843-2861`: only HTTPS, or loopback HTTP.
/// A substring test, exactly as legacy (`includes('localhost')`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn base_url_is_allowed(base_url: &str) -> bool {
    !(base_url.starts_with("http://")
        && !base_url.contains("localhost")
        && !base_url.contains("127.0.0.1"))
}

/// The shared HTTP-not-allowed message.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const HTTP_BASE_URL_ERROR: &str =
    "Remote Control base URL uses HTTP. Only HTTPS or localhost HTTP is allowed.";

/// The ordered headless validations from `runBridgeHeadless`, with the exact
/// legacy messages and permanent/transient classification.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn validate_headless(
    trusted: bool,
    dir: &str,
    access_token: Option<&str>,
    base_url: &str,
    spawn_mode: SpawnMode,
    worktree_available: bool,
) -> Result<(), HeadlessConfigError> {
    if !trusted {
        return Err(HeadlessConfigError::Permanent(
            BridgeHeadlessPermanentError {
                message: format!(
                    "Workspace not trusted: {dir}. Run `claude` in that directory first to accept the trust dialog."
                ),
            },
        ));
    }
    if access_token.is_none() {
        // Transient — the supervisor's AuthManager may pick up a token later.
        return Err(HeadlessConfigError::Transient(
            BRIDGE_LOGIN_ERROR.to_owned(),
        ));
    }
    if !base_url_is_allowed(base_url) {
        return Err(HeadlessConfigError::Permanent(
            BridgeHeadlessPermanentError {
                message: HTTP_BASE_URL_ERROR.to_owned(),
            },
        ));
    }
    if spawn_mode == SpawnMode::Worktree && !worktree_available {
        return Err(HeadlessConfigError::Permanent(
            BridgeHeadlessPermanentError {
                message: format!(
                    "Worktree mode requires a git repository or WorktreeCreate hooks. Directory {dir} has neither."
                ),
            },
        ));
    }
    Ok(())
}

/// `createHeadlessBridgeLogger` (`bridgeMain.ts:2968-2998`): every method
/// routes to one line-log callback; display-only methods are genuine no-ops in
/// legacy too.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HeadlessBridgeLogger<F>
where
    F: Fn(&str) + Send + Sync,
{
    log: F,
}

impl<F> HeadlessBridgeLogger<F>
where
    F: Fn(&str) + Send + Sync,
{
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(log: F) -> Self {
        Self { log }
    }
}

impl<F> BridgeLogger for HeadlessBridgeLogger<F>
where
    F: Fn(&str) + Send + Sync,
{
    fn print_banner(&self, config: &BridgeConfig, environment_id: &str) {
        (self.log)(&format!(
            "registered environmentId={environment_id} dir={} spawnMode={} capacity={}",
            config.dir,
            config.spawn_mode.as_str(),
            js_number(config.max_sessions)
        ));
    }

    fn log_session_start(&self, session_id: &str, _prompt: &str) {
        (self.log)(&format!("session start {session_id}"));
    }

    fn log_session_complete(&self, session_id: &str, duration_ms: f64) {
        (self.log)(&format!(
            "session complete {session_id} ({}ms)",
            js_number(duration_ms)
        ));
    }

    fn log_session_failed(&self, session_id: &str, error: &str) {
        (self.log)(&format!("session failed {session_id}: {error}"));
    }

    fn log_status(&self, message: &str) {
        (self.log)(message);
    }

    fn log_verbose(&self, message: &str) {
        (self.log)(message);
    }

    fn log_error(&self, message: &str) {
        (self.log)(&format!("error: {message}"));
    }

    fn log_reconnected(&self, disconnected_ms: f64) {
        (self.log)(&format!(
            "reconnected after {}ms",
            js_number(disconnected_ms)
        ));
    }

    fn add_session(&self, session_id: &str, _url: &str) {
        (self.log)(&format!("session attached {session_id}"));
    }

    fn remove_session(&self, session_id: &str) {
        (self.log)(&format!("session detached {session_id}"));
    }

    fn update_idle_status(&self) {}
    fn update_reconnecting_status(&self, _delay: &str, _elapsed: &str) {}
    fn update_session_status(
        &self,
        _session_id: &str,
        _elapsed: &str,
        _activity: &SessionActivity,
        _trail: &[String],
    ) {
    }
    fn clear_status(&self) {}
    fn set_repo_info(&self, _repo_name: &str, _branch: &str) {}
    fn set_debug_log_path(&self, _path: &str) {}
    fn set_attached(&self, _session_id: &str) {}
    fn update_failed_status(&self, _error: &str) {}
    fn toggle_qr(&self) {}
    fn update_session_count(&self, _active: usize, _max: f64, _mode: SpawnMode) {}
    fn set_spawn_mode_display(&self, _mode: Option<SpawnMode>) {}
    fn update_session_activity(&self, _session_id: &str, _activity: &SessionActivity) {}
    fn set_session_title(&self, _session_id: &str, _title: &str) {}
    fn refresh_display(&self) {}
}

// ─── Production adapters (`bridgeApi.ts` / `bridgeUI.ts`) ────────────────────
//
// These are the first production implementations of the seams above: until
// now every `BridgeApiClient`/`BridgeLogger` in the tree was a test double,
// so the host core had no way to run. `HttpBridgeApiClient` delegates to
// [`crate::bridge_api::BridgeApiClient`] (the blocking reqwest port of
// `createBridgeApiClient`); the async trait surface wraps the synchronous
// calls, so a call blocks the calling executor thread for the duration of
// the HTTP round trip. The bridge host loop polls at seconds-scale
// intervals, so that is the same shape legacy's blocking port would have;
// a future non-blocking transport swaps the delegation, not the trait.

/// Convert the host-core [`BridgeConfig`] into the API client's config.
/// `max_sessions`/`session_timeout_ms` are `f64` in the host core
/// (legacy's `parseInt`/`NaN` semantics) and integers in the API port, so
/// they clamp: negative/NaN capacity becomes 0 (register sends it verbatim
/// in legacy, but the API port's `u32` cannot represent it) and a
/// negative/NaN timeout becomes `None` (disabled), matching legacy's
/// `NaN > 0 === false` watchdog rule.
pub fn api_config_from(config: &BridgeConfig) -> crate::bridge_api::BridgeConfig {
    crate::bridge_api::BridgeConfig {
        dir: config.dir.clone(),
        machine_name: config.machine_name.clone(),
        branch: config.branch.clone(),
        git_repo_url: config.git_repo_url.clone(),
        max_sessions: if config.max_sessions.is_finite() && config.max_sessions > 0.0 {
            config.max_sessions as u32
        } else {
            0
        },
        spawn_mode: match config.spawn_mode {
            SpawnMode::SingleSession => crate::bridge_api::SpawnMode::SingleSession,
            SpawnMode::Worktree => crate::bridge_api::SpawnMode::Worktree,
            SpawnMode::SameDir => crate::bridge_api::SpawnMode::SameDir,
        },
        verbose: config.verbose,
        sandbox: config.sandbox,
        bridge_id: config.bridge_id.clone(),
        worker_type: config.worker_type.clone(),
        environment_id: config.environment_id.clone(),
        reuse_environment_id: config.reuse_environment_id.clone(),
        api_base_url: config.api_base_url.clone(),
        session_ingress_url: config.session_ingress_url.clone(),
        debug_file: config.debug_file.clone(),
        session_timeout_ms: match config.session_timeout_ms {
            Some(ms) if ms.is_finite() && ms > 0.0 => Some(ms as u64),
            _ => None,
        },
    }
}

fn map_api_error(error: crate::bridge_api::BridgeApiError) -> BridgeApiError {
    match error {
        crate::bridge_api::BridgeApiError::Fatal(fatal) => {
            BridgeApiError::Fatal(BridgeFatalError {
                message: fatal.message,
                status: fatal.status,
                error_type: fatal.error_type,
            })
        }
        crate::bridge_api::BridgeApiError::Plain(plain) => BridgeApiError::Other(plain.message),
    }
}

fn map_registered(registered: crate::bridge_api::RegisteredEnvironment) -> RegisteredEnvironment {
    RegisteredEnvironment {
        environment_id: registered.environment_id,
        environment_secret: registered.environment_secret,
    }
}

/// Production [`BridgeApiClient`] over the blocking HTTP client.
pub struct HttpBridgeApiClient {
    inner: crate::bridge_api::BridgeApiClient,
}

impl HttpBridgeApiClient {
    pub fn new(deps: crate::bridge_api::BridgeApiDeps) -> Self {
        Self {
            inner: crate::bridge_api::BridgeApiClient::new(deps),
        }
    }
}

impl BridgeApiClient for HttpBridgeApiClient {
    fn register_bridge_environment<'a>(
        &'a self,
        config: &'a BridgeConfig,
    ) -> BoxFuture<'a, Result<RegisteredEnvironment, BridgeApiError>> {
        let api_config = api_config_from(config);
        Box::pin(async move {
            self.inner
                .register_bridge_environment(&api_config)
                .map(map_registered)
                .map_err(map_api_error)
        })
    }

    fn poll_for_work<'a>(
        &'a self,
        environment_id: &'a str,
        environment_secret: &'a str,
        reclaim_older_than_ms: Option<u64>,
    ) -> BoxFuture<'a, Result<Option<WorkResponse>, BridgeApiError>> {
        Box::pin(async move {
            self.inner
                .poll_for_work(
                    environment_id,
                    environment_secret,
                    None,
                    reclaim_older_than_ms,
                )
                .map(|work| work.map(map_work))
                .map_err(map_api_error)
        })
    }

    fn acknowledge_work<'a>(
        &'a self,
        environment_id: &'a str,
        work_id: &'a str,
        session_token: &'a str,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
        Box::pin(async move {
            self.inner
                .acknowledge_work(environment_id, work_id, session_token)
                .map_err(map_api_error)
        })
    }

    fn stop_work<'a>(
        &'a self,
        environment_id: &'a str,
        work_id: &'a str,
        force: bool,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
        Box::pin(async move {
            self.inner
                .stop_work(environment_id, work_id, force)
                .map_err(map_api_error)
        })
    }

    fn deregister_environment<'a>(
        &'a self,
        environment_id: &'a str,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
        Box::pin(async move {
            self.inner
                .deregister_environment(environment_id)
                .map_err(map_api_error)
        })
    }

    fn send_permission_response_event<'a>(
        &'a self,
        session_id: &'a str,
        event: &'a PermissionResponseEvent,
        session_token: &'a str,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
        let api_event = crate::bridge_api::PermissionResponseEvent {
            kind: event.kind.clone(),
            response: crate::bridge_api::PermissionResponseBody {
                subtype: event.response.subtype.clone(),
                request_id: event.response.request_id.clone(),
                response: event.response.response.clone(),
            },
        };
        Box::pin(async move {
            self.inner
                .send_permission_response_event(session_id, &api_event, session_token)
                .map_err(map_api_error)
        })
    }

    fn archive_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
        Box::pin(async move {
            self.inner
                .archive_session(session_id)
                .map_err(map_api_error)
        })
    }

    fn reconnect_session<'a>(
        &'a self,
        environment_id: &'a str,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
        Box::pin(async move {
            self.inner
                .reconnect_session(environment_id, session_id)
                .map_err(map_api_error)
        })
    }

    fn heartbeat_work<'a>(
        &'a self,
        environment_id: &'a str,
        work_id: &'a str,
        session_token: &'a str,
    ) -> BoxFuture<'a, Result<HeartbeatWorkResponse, BridgeApiError>> {
        Box::pin(async move {
            self.inner
                .heartbeat_work(environment_id, work_id, session_token)
                .map(|heartbeat| HeartbeatWorkResponse {
                    lease_extended: heartbeat.lease_extended,
                    state: heartbeat.state,
                })
                .map_err(map_api_error)
        })
    }
}

fn map_work(work: crate::bridge_api::WorkResponse) -> WorkResponse {
    WorkResponse {
        id: work.id,
        kind: work.kind,
        environment_id: work.environment_id,
        state: work.state,
        data: WorkData {
            kind: work.data.kind,
            id: work.data.id,
        },
        secret: work.secret,
        created_at: work.created_at,
    }
}

/// Production [`BridgeLogger`] writing single lines to stderr — the
/// non-TTY surface legacy's `bridgeUI.ts` logger provides when there is no
/// Ink tree to paint into.
pub struct StderrBridgeLogger;

impl BridgeLogger for StderrBridgeLogger {
    fn print_banner(&self, config: &BridgeConfig, environment_id: &str) {
        eprintln!(
            "[bridge] registered environmentId={environment_id} dir={} spawnMode={} capacity={}",
            config.dir,
            config.spawn_mode.as_str(),
            config.max_sessions
        );
    }

    fn log_session_start(&self, session_id: &str, prompt: &str) {
        eprintln!("[bridge] session start {session_id} prompt={prompt}");
    }

    fn log_session_complete(&self, session_id: &str, duration_ms: f64) {
        eprintln!("[bridge] session complete {session_id} ({duration_ms}ms)");
    }

    fn log_session_failed(&self, session_id: &str, error: &str) {
        eprintln!("[bridge] session failed {session_id}: {error}");
    }

    fn log_status(&self, message: &str) {
        eprintln!("[bridge] {message}");
    }

    fn log_verbose(&self, message: &str) {
        eprintln!("[bridge:verbose] {message}");
    }

    fn log_error(&self, message: &str) {
        eprintln!("[bridge:error] {message}");
    }

    fn log_reconnected(&self, disconnected_ms: f64) {
        eprintln!("[bridge] reconnected after {disconnected_ms}ms");
    }

    fn update_idle_status(&self) {}

    fn update_reconnecting_status(&self, delay: &str, elapsed: &str) {
        eprintln!("[bridge] reconnecting delay={delay} elapsed={elapsed}");
    }

    fn update_session_status(
        &self,
        session_id: &str,
        elapsed: &str,
        activity: &SessionActivity,
        trail: &[String],
    ) {
        eprintln!(
            "[bridge] session {session_id} elapsed={elapsed} activity={} trail={}",
            activity.summary,
            trail.join(" > ")
        );
    }

    fn clear_status(&self) {}

    fn set_repo_info(&self, repo_name: &str, branch: &str) {
        eprintln!("[bridge] repo={repo_name} branch={branch}");
    }

    fn set_debug_log_path(&self, path: &str) {
        eprintln!("[bridge] debug log at {path}");
    }

    fn set_attached(&self, session_id: &str) {
        eprintln!("[bridge] session attached {session_id}");
    }

    fn update_failed_status(&self, error: &str) {
        eprintln!("[bridge] failed: {error}");
    }

    fn toggle_qr(&self) {}

    fn update_session_count(&self, active: usize, max: f64, mode: SpawnMode) {
        eprintln!(
            "[bridge] sessions active={active} capacity={max} spawnMode={}",
            mode.as_str()
        );
    }

    fn set_spawn_mode_display(&self, mode: Option<SpawnMode>) {
        eprintln!(
            "[bridge] spawnMode={}",
            mode.map(|m| m.as_str()).unwrap_or("-")
        );
    }

    fn update_session_activity(&self, session_id: &str, activity: &SessionActivity) {
        eprintln!(
            "[bridge] session {session_id} activity={}",
            activity.summary
        );
    }

    fn set_session_title(&self, session_id: &str, title: &str) {
        eprintln!("[bridge] session {session_id} title={title}");
    }

    fn add_session(&self, session_id: &str, url: &str) {
        eprintln!("[bridge] session added {session_id} url={url}");
    }

    fn remove_session(&self, session_id: &str) {
        eprintln!("[bridge] session removed {session_id}");
    }

    fn refresh_display(&self) {}
}

// ─── Session spawner adapter (`sessionRunner.ts`) ────────────────────────────
//
// `session_runner::SessionRunnerSpawner` is the production spawner (argv/env
// construction, stream pumping, done latch), but it speaks its own
// `SessionHandle` trait. This adapter exposes it behind the host core's
// `SessionSpawner`, translating the handle's synchronous `wait_for_done`
// into the async `done()` the trait wants. `done()` polls in 50 ms slices,
// so the executor thread is never blocked longer than one slice per poll.

/// Host-core [`SessionSpawner`] over the production session runner.
pub struct RunnerSessionSpawner {
    inner: crate::session_runner::SessionRunnerSpawner<crate::session_runner::StdProcessSpawn>,
}

impl RunnerSessionSpawner {
    pub fn new(deps: std::sync::Arc<crate::session_runner::SessionSpawnerDeps>) -> Self {
        Self {
            inner: crate::session_runner::SessionRunnerSpawner::new(
                deps,
                crate::session_runner::StdProcessSpawn,
            ),
        }
    }
}

impl SessionSpawner for RunnerSessionSpawner {
    fn spawn(&self, opts: &SessionSpawnOpts, dir: &str) -> Result<Box<dyn SessionHandle>, String> {
        let runner_opts = crate::session_runner::SessionSpawnOpts {
            session_id: opts.session_id.clone(),
            sdk_url: opts.sdk_url.clone(),
            access_token: opts.access_token.clone(),
            use_ccr_v2: opts.use_ccr_v2,
            worker_epoch: opts.worker_epoch,
            on_first_user_message: opts.on_first_user_message.clone(),
        };
        crate::session_runner::SessionSpawner::spawn(&self.inner, &runner_opts, dir)
            .map(|handle| Box::new(RunnerHandle { inner: handle }) as Box<dyn SessionHandle>)
    }
}

struct RunnerHandle {
    inner: Box<dyn crate::session_runner::SessionHandle>,
}

impl SessionHandle for RunnerHandle {
    fn session_id(&self) -> String {
        self.inner.session_id()
    }

    fn done<'a>(&'a self) -> BoxFuture<'a, SessionDoneStatus> {
        Box::pin(async move {
            loop {
                if let Some(status) = self
                    .inner
                    .wait_for_done(std::time::Duration::from_millis(50))
                {
                    return match status {
                        crate::session_runner::SessionDoneStatus::Completed => {
                            SessionDoneStatus::Completed
                        }
                        crate::session_runner::SessionDoneStatus::Failed => {
                            SessionDoneStatus::Failed
                        }
                        crate::session_runner::SessionDoneStatus::Interrupted => {
                            SessionDoneStatus::Interrupted
                        }
                    };
                }
                tokio::task::yield_now().await;
            }
        })
    }

    fn kill(&self) {
        self.inner.kill();
    }

    fn force_kill(&self) {
        self.inner.force_kill();
    }

    fn activities(&self) -> Vec<SessionActivity> {
        self.inner
            .activities()
            .into_iter()
            .map(map_activity)
            .collect()
    }

    fn current_activity(&self) -> Option<SessionActivity> {
        self.inner.current_activity().map(map_activity)
    }

    fn access_token(&self) -> String {
        self.inner.access_token()
    }

    fn last_stderr(&self) -> Vec<String> {
        self.inner.last_stderr()
    }

    fn write_stdin(&self, data: &str) {
        self.inner.write_stdin(data);
    }

    fn update_access_token(&self, token: &str) {
        self.inner.update_access_token(token);
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn map_activity(activity: crate::session_runner::SessionActivity) -> SessionActivity {
    SessionActivity {
        kind: match activity.kind {
            crate::session_runner::SessionActivityType::ToolStart => SessionActivityType::ToolStart,
            crate::session_runner::SessionActivityType::Text => SessionActivityType::Text,
            crate::session_runner::SessionActivityType::Result => SessionActivityType::Result,
            crate::session_runner::SessionActivityType::Error => SessionActivityType::Error,
        },
        summary: activity.summary,
        timestamp: activity.timestamp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    // ── Recording doubles ────────────────────────────────────────────────

    #[derive(Default)]
    struct RecordingLogger {
        lines: Mutex<Vec<(String, String)>>,
    }

    impl RecordingLogger {
        fn record(&self, kind: &str, message: &str) {
            self.lines
                .lock()
                .unwrap()
                .push((kind.to_owned(), message.to_owned()));
        }

        fn messages(&self, kind: &str) -> Vec<String> {
            self.lines
                .lock()
                .unwrap()
                .iter()
                .filter(|(line_kind, _)| line_kind == kind)
                .map(|(_, message)| message.clone())
                .collect()
        }

        fn all(&self) -> Vec<(String, String)> {
            self.lines.lock().unwrap().clone()
        }
    }

    impl BridgeLogger for RecordingLogger {
        fn print_banner(&self, _config: &BridgeConfig, _environment_id: &str) {}
        fn log_session_start(&self, session_id: &str, prompt: &str) {
            self.record("session_start", &format!("{session_id}|{prompt}"));
        }
        fn log_session_complete(&self, session_id: &str, duration_ms: f64) {
            self.record(
                "session_complete",
                &format!("{session_id}|{}", js_number(duration_ms)),
            );
        }
        fn log_session_failed(&self, session_id: &str, error: &str) {
            self.record("session_failed", &format!("{session_id}|{error}"));
        }
        fn log_status(&self, message: &str) {
            self.record("status", message);
        }
        fn log_verbose(&self, message: &str) {
            self.record("verbose", message);
        }
        fn log_error(&self, message: &str) {
            self.record("error", message);
        }
        fn log_reconnected(&self, disconnected_ms: f64) {
            self.record("reconnected", &js_number(disconnected_ms));
        }
        fn update_idle_status(&self) {}
        fn update_reconnecting_status(&self, delay: &str, elapsed: &str) {
            self.record("reconnecting", &format!("{delay}|{elapsed}"));
        }
        fn update_session_status(
            &self,
            _session_id: &str,
            _elapsed: &str,
            _activity: &SessionActivity,
            _trail: &[String],
        ) {
        }
        fn clear_status(&self) {}
        fn set_repo_info(&self, _repo_name: &str, _branch: &str) {}
        fn set_debug_log_path(&self, _path: &str) {}
        fn set_attached(&self, _session_id: &str) {}
        fn update_failed_status(&self, _error: &str) {}
        fn toggle_qr(&self) {}
        fn update_session_count(&self, _active: usize, _max: f64, _mode: SpawnMode) {}
        fn set_spawn_mode_display(&self, _mode: Option<SpawnMode>) {}
        fn add_session(&self, _session_id: &str, _url: &str) {}
        fn update_session_activity(&self, _session_id: &str, _activity: &SessionActivity) {}
        fn set_session_title(&self, _session_id: &str, _title: &str) {}
        fn remove_session(&self, _session_id: &str) {}
        fn refresh_display(&self) {}
    }

    #[derive(Default)]
    struct RecordingEvents {
        debug: Mutex<Vec<String>>,
        errors: Mutex<Vec<String>>,
        events: Mutex<Vec<(String, Vec<(String, String)>)>>,
        diagnostics: Mutex<Vec<(String, String, Vec<(String, String)>)>>,
    }

    fn render_fields(fields: &[(&str, EventValue)]) -> Vec<(String, String)> {
        fields
            .iter()
            .map(|(name, value)| {
                let rendered = match value {
                    EventValue::Str(value) => value.clone(),
                    EventValue::Num(value) => js_number(*value),
                    EventValue::Bool(value) => value.to_string(),
                    EventValue::Null => "null".to_owned(),
                };
                ((*name).to_owned(), rendered)
            })
            .collect()
    }

    impl BridgeEventSink for RecordingEvents {
        fn debug(&self, message: &str) {
            self.debug.lock().unwrap().push(message.to_owned());
        }
        fn error(&self, message: &str) {
            self.errors.lock().unwrap().push(message.to_owned());
        }
        fn event(&self, name: &str, fields: &[(&str, EventValue)]) {
            self.events
                .lock()
                .unwrap()
                .push((name.to_owned(), render_fields(fields)));
        }
        fn diagnostics(&self, level: &str, name: &str, fields: &[(&str, EventValue)]) {
            self.diagnostics.lock().unwrap().push((
                level.to_owned(),
                name.to_owned(),
                render_fields(fields),
            ));
        }
    }

    #[derive(Default)]
    struct RecordingSleeper {
        slept: Mutex<Vec<f64>>,
    }

    impl Sleeper for RecordingSleeper {
        fn sleep<'a>(&'a self, ms: f64) -> BoxFuture<'a, ()> {
            self.slept.lock().unwrap().push(ms);
            Box::pin(async {})
        }
    }

    struct FakeApi {
        responses: Mutex<VecDeque<Result<(), BridgeApiError>>>,
        calls: Mutex<Vec<(String, bool)>>,
    }

    impl FakeApi {
        fn new(responses: Vec<Result<(), BridgeApiError>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl BridgeApiClient for FakeApi {
        fn register_bridge_environment<'a>(
            &'a self,
            _config: &'a BridgeConfig,
        ) -> BoxFuture<'a, Result<RegisteredEnvironment, BridgeApiError>> {
            Box::pin(async { unimplemented!("not used by the ported core tests") })
        }

        fn poll_for_work<'a>(
            &'a self,
            _environment_id: &'a str,
            _environment_secret: &'a str,
            _reclaim_older_than_ms: Option<u64>,
        ) -> BoxFuture<'a, Result<Option<WorkResponse>, BridgeApiError>> {
            Box::pin(async { unimplemented!("not used by the ported core tests") })
        }

        fn acknowledge_work<'a>(
            &'a self,
            _environment_id: &'a str,
            _work_id: &'a str,
            _session_token: &'a str,
        ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
            Box::pin(async { unimplemented!("not used by the ported core tests") })
        }

        fn stop_work<'a>(
            &'a self,
            _environment_id: &'a str,
            work_id: &'a str,
            force: bool,
        ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
            self.calls.lock().unwrap().push((work_id.to_owned(), force));
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(BridgeApiError::Other("no queued response".to_owned())));
            Box::pin(async move { response })
        }

        fn deregister_environment<'a>(
            &'a self,
            _environment_id: &'a str,
        ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
            Box::pin(async { unimplemented!("not used by the ported core tests") })
        }

        fn send_permission_response_event<'a>(
            &'a self,
            _session_id: &'a str,
            _event: &'a PermissionResponseEvent,
            _session_token: &'a str,
        ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
            Box::pin(async { unimplemented!("not used by the ported core tests") })
        }

        fn archive_session<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
            Box::pin(async { unimplemented!("not used by the ported core tests") })
        }

        fn reconnect_session<'a>(
            &'a self,
            _environment_id: &'a str,
            _session_id: &'a str,
        ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
            Box::pin(async { unimplemented!("not used by the ported core tests") })
        }

        fn heartbeat_work<'a>(
            &'a self,
            _environment_id: &'a str,
            _work_id: &'a str,
            _session_token: &'a str,
        ) -> BoxFuture<'a, Result<HeartbeatWorkResponse, BridgeApiError>> {
            Box::pin(async { unimplemented!("not used by the ported core tests") })
        }
    }

    struct FakeHandle {
        session_id: String,
        killed: AtomicBool,
        force_killed: AtomicBool,
        token: Mutex<String>,
    }

    impl FakeHandle {
        fn new(session_id: &str) -> Self {
            Self {
                session_id: session_id.to_owned(),
                killed: AtomicBool::new(false),
                force_killed: AtomicBool::new(false),
                token: Mutex::new("initial".to_owned()),
            }
        }
    }

    impl SessionHandle for FakeHandle {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn done<'a>(&'a self) -> BoxFuture<'a, SessionDoneStatus> {
            Box::pin(async { SessionDoneStatus::Completed })
        }
        fn kill(&self) {
            self.killed.store(true, Ordering::SeqCst);
        }
        fn force_kill(&self) {
            self.force_killed.store(true, Ordering::SeqCst);
        }
        fn activities(&self) -> Vec<SessionActivity> {
            Vec::new()
        }
        fn current_activity(&self) -> Option<SessionActivity> {
            None
        }
        fn access_token(&self) -> String {
            self.token.lock().unwrap().clone()
        }
        fn last_stderr(&self) -> Vec<String> {
            Vec::new()
        }
        fn write_stdin(&self, _data: &str) {}
        fn update_access_token(&self, token: &str) {
            *self.token.lock().unwrap() = token.to_owned();
        }
    }

    struct FakeSpawner {
        error: Option<String>,
    }

    impl SessionSpawner for FakeSpawner {
        fn spawn(
            &self,
            opts: &SessionSpawnOpts,
            _dir: &str,
        ) -> Result<Box<dyn SessionHandle>, String> {
            match &self.error {
                Some(error) => Err(error.clone()),
                None => Ok(Box::new(FakeHandle::new(&opts.session_id))),
            }
        }
    }

    fn work_item(kind: &str, id: &str) -> WorkResponse {
        WorkResponse {
            id: "work-1".to_owned(),
            kind: "work".to_owned(),
            environment_id: "env-1".to_owned(),
            state: "queued".to_owned(),
            data: WorkData {
                kind: kind.to_owned(),
                id: id.to_owned(),
            },
            secret: "c2VjcmV0".to_owned(),
            created_at: "2026-11-03T00:00:00Z".to_owned(),
        }
    }

    fn poll_config() -> PollIntervalConfig {
        PollIntervalConfig {
            reclaim_older_than_ms: Some(60_000),
            multisession_poll_interval_ms_at_capacity: 10_000,
            non_exclusive_heartbeat_interval_ms: 5_000,
            multisession_poll_interval_ms_partial_capacity: 3_000,
            multisession_poll_interval_ms_not_at_capacity: 1_000,
        }
    }

    fn dispatch_context<'a>(
        work: &'a WorkResponse,
        active_sessions: usize,
        max_sessions: f64,
    ) -> DispatchContext<'a> {
        DispatchContext {
            work,
            secret_error: None,
            session_ingress_token: Some("jwt-1"),
            session_active: false,
            active_sessions,
            max_sessions,
            already_completed: false,
        }
    }

    // ── Wire shapes ──────────────────────────────────────────────────────

    #[test]
    fn work_response_deserializes_the_legacy_wire_shape() {
        let json = r#"{
            "id": "work-1",
            "type": "work",
            "environment_id": "env-1",
            "state": "queued",
            "data": {"type": "session", "id": "cse_abc"},
            "secret": "c2VjcmV0",
            "created_at": "2026-11-03T00:00:00.000Z"
        }"#;
        let parsed: WorkResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.kind, "work");
        assert_eq!(parsed.environment_id, "env-1");
        assert_eq!(parsed.data.kind, "session");
        assert_eq!(parsed.data.id, "cse_abc");
        assert_eq!(parsed.created_at, "2026-11-03T00:00:00.000Z");

        let round_trip = serde_json::to_value(&parsed).unwrap();
        assert_eq!(round_trip["data"]["type"], "session");
        assert_eq!(round_trip["environment_id"], "env-1");
    }

    #[test]
    fn work_secret_deserializes_optional_members() {
        let json = r#"{
            "version": 1,
            "session_ingress_token": "jwt",
            "api_base_url": "https://api.example.test",
            "sources": [{"type": "git", "git_info": {"type": "github", "repo": "o/r", "ref": "main"}}],
            "auth": [{"type": "oauth", "token": "tok"}],
            "use_code_sessions": true
        }"#;
        let secret: WorkSecret = serde_json::from_str(json).unwrap();
        assert_eq!(secret.session_ingress_token, "jwt");
        assert_eq!(secret.sources[0].kind, "git");
        assert_eq!(secret.sources[0].git_info.as_ref().unwrap().repo, "o/r");
        assert_eq!(secret.auth[0].token, "tok");
        assert!(secret.claude_code_args.is_none());
        assert!(secret.mcp_config.is_none());
        assert_eq!(secret.use_code_sessions, Some(true));
    }

    // ── parseArgs ────────────────────────────────────────────────────────

    #[test]
    fn parse_args_accepts_unconditional_flags() {
        let parsed = parse_args_with(
            &[
                "--verbose",
                "-v",
                "--sandbox",
                "--no-sandbox",
                "--name",
                "my session",
                "--permission-mode=plan",
                "--create-session-in-dir",
                "--no-create-session-in-dir",
                "-h",
            ],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(parsed.error, None);
        assert!(parsed.verbose);
        assert!(!parsed.sandbox);
        assert_eq!(parsed.name.as_deref(), Some("my session"));
        assert_eq!(parsed.permission_mode.as_deref(), Some("plan"));
        assert_eq!(parsed.create_session_in_dir, Some(false));
        assert!(parsed.help);
    }

    #[test]
    fn parse_args_keeps_the_last_repeated_scalar_flag() {
        // The TS parser assigns on every occurrence; only --spawn/--capacity
        // reject duplicates.
        let parsed = parse_args_with(
            &[
                "--name=a",
                "--name",
                "b",
                "--permission-mode=plan",
                "--permission-mode=dontAsk",
            ],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(parsed.error, None);
        assert_eq!(parsed.name.as_deref(), Some("b"));
        assert_eq!(parsed.permission_mode.as_deref(), Some("dontAsk"));
    }

    #[test]
    fn parse_args_resolves_debug_file_like_path_resolve() {
        let parsed = parse_args_with(
            &["--debug-file", "logs/bridge.log"],
            ParseOptions {
                kairos: false,
                cwd: "/base/project",
            },
        );
        assert_eq!(parsed.error, None);
        let expected = resolve_path("logs/bridge.log", "/base/project");
        assert_eq!(parsed.debug_file, Some(expected));

        let absolute = parse_args_with(
            &["--debug-file=/var/log/bridge.log"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(
            absolute.debug_file,
            Some(resolve_path("/var/log/bridge.log", "/base"))
        );
    }

    #[test]
    fn parse_args_session_timeout_is_seconds_times_1000_and_nan_passes_through() {
        let parsed = parse_args_with(
            &["--session-timeout", "90"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(parsed.session_timeout_ms, Some(90_000.0));

        let nan = parse_args_with(
            &["--session-timeout=abc"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(nan.error, None);
        assert!(nan.session_timeout_ms.unwrap().is_nan());
        // NaN > 0 is false in JS, so the watchdog stays disabled.
        assert_eq!(effective_session_timeout_ms(nan.session_timeout_ms), None);
    }

    #[test]
    fn parse_args_spawn_and_capacity_forms() {
        let parsed = parse_args_with(
            &["--spawn=worktree", "--capacity=4"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(parsed.error, None);
        assert_eq!(parsed.spawn_mode, Some(SpawnMode::Worktree));
        assert_eq!(parsed.capacity, Some(4.0));

        let separate = parse_args_with(
            &["--spawn", "same-dir", "--capacity", "2"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(separate.spawn_mode, Some(SpawnMode::SameDir));
        assert_eq!(separate.capacity, Some(2.0));
    }

    #[test]
    fn parse_args_spawn_errors_match_legacy_text() {
        let missing = parse_args_with(
            &["--spawn"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(
            missing.error.as_deref(),
            Some("--spawn requires one of: session, same-dir, worktree (got: <missing>)")
        );

        let invalid = parse_args_with(
            &["--spawn=bogus"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(
            invalid.error.as_deref(),
            Some("--spawn requires one of: session, same-dir, worktree (got: bogus)")
        );

        let duplicate = parse_args_with(
            &["--spawn=same-dir", "--spawn=worktree"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(
            duplicate.error.as_deref(),
            Some("--spawn may only be specified once")
        );
    }

    #[test]
    fn parse_args_capacity_errors_and_single_session_cross_check() {
        let zero = parse_args_with(
            &["--capacity=0"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(
            zero.error.as_deref(),
            Some("--capacity requires a positive integer (got: 0)")
        );

        let missing = parse_args_with(
            &["--capacity"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(
            missing.error.as_deref(),
            Some("--capacity requires a positive integer (got: <missing>)")
        );

        let duplicate = parse_args_with(
            &["--capacity=1", "--capacity=2"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(
            duplicate.error.as_deref(),
            Some("--capacity may only be specified once")
        );

        let conflict = parse_args_with(
            &["--spawn=session", "--capacity=2"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(
            conflict.error.as_deref(),
            Some(
                "--capacity cannot be used with --spawn=session (single-session mode has fixed capacity 1)."
            )
        );
    }

    #[test]
    fn parse_args_resume_flags_conflict_with_spawn_flags() {
        let kairos = ParseOptions {
            kairos: true,
            cwd: "/base",
        };
        let conflict = parse_args_with(&["--session-id=abc", "--spawn=worktree"], kairos);
        assert_eq!(
            conflict.error.as_deref(),
            Some(
                "--session-id and --continue cannot be used with --spawn, --capacity, or --create-session-in-dir."
            )
        );

        let both = parse_args_with(&["--session-id=abc", "--continue"], kairos);
        assert_eq!(
            both.error.as_deref(),
            Some("--session-id and --continue cannot be used together.")
        );

        let empty = parse_args_with(&["--session-id="], kairos);
        assert_eq!(
            empty.error.as_deref(),
            Some("--session-id requires a value")
        );
    }

    #[test]
    fn parse_args_kairos_gate_matches_the_external_build() {
        let off = parse_args_with(
            &["--session-id=abc"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(
            off.error.as_deref(),
            Some(
                "Unknown argument: --session-id=abc\nRun 'claude remote-control --help' for usage."
            )
        );

        let on = parse_args_with(
            &["--session-id=abc"],
            ParseOptions {
                kairos: true,
                cwd: "/base",
            },
        );
        assert_eq!(on.error, None);
        assert_eq!(on.session_id.as_deref(), Some("abc"));
        assert!(!on.continue_session);

        let resume_last = parse_args_with(
            &["--continue"],
            ParseOptions {
                kairos: true,
                cwd: "/base",
            },
        );
        assert_eq!(resume_last.error, None);
        assert!(resume_last.continue_session);
        assert_eq!(resume_last.session_id, None);
    }

    #[test]
    fn parse_args_unknown_argument_text() {
        let parsed = parse_args_with(
            &["--nope"],
            ParseOptions {
                kairos: false,
                cwd: "/base",
            },
        );
        assert_eq!(
            parsed.error.as_deref(),
            Some("Unknown argument: --nope\nRun 'claude remote-control --help' for usage.")
        );
    }

    #[test]
    fn js_parse_int_matches_parse_int_10() {
        assert_eq!(js_parse_int_10("42abc"), Some(42.0));
        assert_eq!(js_parse_int_10("  -7"), Some(-7.0));
        assert_eq!(js_parse_int_10("+3"), Some(3.0));
        assert_eq!(js_parse_int_10("1.9"), Some(1.0));
        assert_eq!(js_parse_int_10("abc"), None);
        assert_eq!(js_parse_int_10(""), None);
        assert_eq!(js_parse_int_10("+"), None);
        assert_eq!(js_parse_int_10("0x10"), Some(0.0));
    }

    // ── Help text ────────────────────────────────────────────────────────

    #[test]
    fn help_text_hides_gated_sections_when_the_gate_is_off() {
        let text = help_text(false, false, &EXTERNAL_PERMISSION_MODES);
        assert!(
            text.starts_with("\nRemote Control - Connect your local environment to claude.ai/code")
        );
        assert!(text.contains("  --name <name>                    Name for the session (shown on claude.ai/code)\n  --permission-mode <mode>"));
        assert!(text.contains("(acceptEdits, bypassPermissions, default, dontAsk, plan)"));
        assert!(!text.contains("--spawn"));
        assert!(!text.contains("--capacity"));
        assert!(!text.contains("--continue"));
        assert!(!text.contains("WorktreeCreate"));
        assert!(text.ends_with(
            "Run `claude` first in the directory to accept the workspace trust dialog\n"
        ));
    }

    #[test]
    fn help_text_shows_server_and_kairos_sections_when_enabled() {
        let text = help_text(true, true, &EXTERNAL_PERMISSION_MODES);
        assert!(text.contains(
            "  -c, --continue                   Resume the last session in this directory"
        ));
        assert!(text.contains(
            "  --spawn <mode>                   Spawn mode: same-dir, worktree, session\n"
        ));
        assert!(text.contains("(default: 32)"));
        assert!(
            text.contains(
                "  --[no-]create-session-in-dir     Pre-create a session in the current\n"
            )
        );
        assert!(text.contains("the classic single-session mode"));
        assert!(text.ends_with(
            "  - Worktree mode requires a git repository or WorktreeCreate/WorktreeRemove hooks\n"
        ));
    }

    // ── Titles and formatting ────────────────────────────────────────────

    #[test]
    fn derive_session_title_collapses_whitespace() {
        assert_eq!(derive_session_title("  fix\tthe\n\nbug  "), "fix the bug");
        assert_eq!(derive_session_title("line1\r\nline2"), "line1 line2");
        // JS \s includes NBSP; the title keeps a single space.
        assert_eq!(derive_session_title("a\u{00a0}b"), "a b");
    }

    #[test]
    fn derive_session_title_truncates_to_80_columns_with_ellipsis() {
        let title = derive_session_title(&"a".repeat(100));
        assert_eq!(string_width(&title), TITLE_MAX_LEN);
        assert!(title.ends_with('\u{2026}'));
        assert_eq!(title, format!("{}\u{2026}", "a".repeat(TITLE_MAX_LEN - 1)));
    }

    #[test]
    fn format_helpers_match_javascript() {
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(js_round(-2.5), -2.0);
        assert_eq!(js_round(2.4), 2.0);
        assert_eq!(js_to_fixed(1.25, 1), "1.3");
        assert_eq!(js_to_fixed(1.0, 1), "1.0");
        assert_eq!(js_number(32.0), "32");
        assert_eq!(js_number(32.5), "32.5");
        assert_eq!(format_delay(2_000.0), "2.0s");
        assert_eq!(format_delay(1_000.0), "1.0s");
        assert_eq!(format_delay(999.0), "999ms");
        assert_eq!(format_delay(0.0), "0ms");
        assert_eq!(format_duration(0.0), "0s");
        assert_eq!(format_duration(500.0), "0s");
        assert_eq!(format_duration(1_500.0), "1s");
        assert_eq!(format_duration(61_000.0), "1m 1s");
        assert_eq!(format_duration(3_661_000.0), "1h 1m 1s");
        assert_eq!(format_duration(90_061_000.0), "1d 1h 1m");
    }

    #[test]
    fn add_jitter_stays_within_25_percent_and_floors_at_zero() {
        assert_eq!(add_jitter_with(2_000.0, 0.0), 1_500.0);
        assert_eq!(add_jitter_with(2_000.0, 0.5), 2_000.0);
        assert_eq!(add_jitter_with(2_000.0, 1.0), 2_500.0);
        assert_eq!(add_jitter_with(0.0, 1.0), 0.0);
    }

    #[test]
    fn connection_and_server_error_classification() {
        for code in CONNECTION_ERROR_CODES {
            assert!(is_connection_error(&BridgeError {
                message: "x".to_owned(),
                code: Some(code.to_owned()),
            }));
        }
        assert!(!is_connection_error(&BridgeError {
            message: "x".to_owned(),
            code: Some("ERR_BAD_RESPONSE".to_owned()),
        }));
        assert!(is_server_error(&BridgeError {
            message: "x".to_owned(),
            code: Some("ERR_BAD_RESPONSE".to_owned()),
        }));
        assert_eq!(
            classify_transport_error(Some("ECONNRESET")),
            ErrorTrack::Connection
        );
        assert_eq!(
            classify_transport_error(Some("ERR_BAD_RESPONSE")),
            ErrorTrack::Connection
        );
        assert_eq!(
            classify_transport_error(Some("EACCES")),
            ErrorTrack::General
        );
        assert_eq!(classify_transport_error(None), ErrorTrack::General);
    }

    // ── Backoff state machine ────────────────────────────────────────────

    #[test]
    fn backoff_doubles_from_initial_to_cap() {
        let config = BackoffConfig::default();
        let jitter = FixedJitter(0.5);
        let mut tracker = BackoffTracker::new();
        let mut delays = Vec::new();
        let mut now = 1_000_000u64;
        for _ in 0..8 {
            let outcome = tracker.on_error(now, ErrorTrack::Connection, &config, &jitter, "boom");
            match outcome.decision {
                BackoffDecision::Sleep { delay_ms, .. } => delays.push(delay_ms),
                BackoffDecision::GiveUp { .. } => panic!("gave up too early"),
            }
            now += 10;
        }
        assert_eq!(
            delays,
            vec![
                2_000.0, 4_000.0, 8_000.0, 16_000.0, 32_000.0, 64_000.0, 120_000.0, 120_000.0
            ]
        );
        assert_eq!(tracker.connection_backoff_ms(), 120_000.0);
    }

    #[test]
    fn backoff_gives_up_after_the_configured_window() {
        let config = BackoffConfig {
            conn_give_up_ms: 10_000,
            ..BackoffConfig::default()
        };
        let jitter = FixedJitter(0.5);
        let mut tracker = BackoffTracker::new();
        let first = tracker.on_error(1_000, ErrorTrack::Connection, &config, &jitter, "down");
        assert!(matches!(first.decision, BackoffDecision::Sleep { .. }));
        let second = tracker.on_error(11_000, ErrorTrack::Connection, &config, &jitter, "down");
        match second.decision {
            BackoffDecision::GiveUp { elapsed_ms } => assert_eq!(elapsed_ms, 10_000.0),
            other => panic!("expected give-up, got {other:?}"),
        }
    }

    #[test]
    fn backoff_sleep_detection_resets_the_budget() {
        let config = BackoffConfig::default();
        let jitter = FixedJitter(0.5);
        let mut tracker = BackoffTracker::new();
        tracker.on_error(1_000, ErrorTrack::Connection, &config, &jitter, "down");
        // 2 * connCap (120s) + 1ms gap = machine slept.
        let outcome = tracker.on_error(241_001, ErrorTrack::Connection, &config, &jitter, "down");
        assert_eq!(outcome.sleep_detected_gap_ms, Some(240_001));
        match outcome.decision {
            BackoffDecision::Sleep {
                delay_ms,
                elapsed_ms,
            } => {
                // Budget reset: elapsed restarts at 0 and the delay is the
                // initial value again, not a doubled one.
                assert_eq!(elapsed_ms, 0.0);
                assert_eq!(delay_ms, 2_000.0);
            }
            other => panic!("expected sleep, got {other:?}"),
        }
    }

    #[test]
    fn backoff_switching_tracks_resets_the_other_budget() {
        let config = BackoffConfig::default();
        let jitter = FixedJitter(0.5);
        let mut tracker = BackoffTracker::new();
        tracker.on_error(1_000, ErrorTrack::Connection, &config, &jitter, "conn");
        tracker.on_error(2_000, ErrorTrack::Connection, &config, &jitter, "conn");
        assert_eq!(tracker.connection_backoff_ms(), 4_000.0);
        tracker.on_error(3_000, ErrorTrack::General, &config, &jitter, "general");
        assert_eq!(tracker.connection_backoff_ms(), 0.0);
        assert_eq!(tracker.general_backoff_ms(), 500.0);
        tracker.on_error(4_000, ErrorTrack::General, &config, &jitter, "general");
        assert_eq!(tracker.general_backoff_ms(), 1_000.0);
    }

    #[test]
    fn backoff_reset_clears_every_track() {
        let config = BackoffConfig::default();
        let jitter = FixedJitter(0.5);
        let mut tracker = BackoffTracker::new();
        tracker.on_error(1_000, ErrorTrack::General, &config, &jitter, "x");
        tracker.reset();
        assert_eq!(tracker.general_backoff_ms(), 0.0);
        let outcome = tracker.on_error(2_000, ErrorTrack::General, &config, &jitter, "x");
        match outcome.decision {
            BackoffDecision::Sleep { delay_ms, .. } => assert_eq!(delay_ms, 500.0),
            other => panic!("expected sleep, got {other:?}"),
        }
    }

    #[test]
    fn backoff_outcome_emits_legacy_log_and_telemetry_text() {
        let config = BackoffConfig {
            conn_give_up_ms: 5_000,
            ..BackoffConfig::default()
        };
        let logger = RecordingLogger::default();
        let events = RecordingEvents::default();
        let jitter = FixedJitter(0.5);
        let mut tracker = BackoffTracker::new();

        let sleep = tracker.on_error(
            1_000,
            ErrorTrack::Connection,
            &config,
            &jitter,
            "ECONNRESET",
        );
        assert!(!apply_backoff_outcome(&sleep, &logger, &events));
        assert_eq!(
            logger.messages("verbose"),
            vec!["Connection error, retrying in 2.0s (0s elapsed): ECONNRESET".to_owned()]
        );
        assert_eq!(logger.messages("reconnecting"), vec!["2.0s|0s".to_owned()]);

        let give_up = tracker.on_error(
            6_000,
            ErrorTrack::Connection,
            &config,
            &jitter,
            "ECONNRESET",
        );
        assert!(apply_backoff_outcome(&give_up, &logger, &events));
        assert_eq!(
            logger.messages("error"),
            vec!["Server unreachable for 0 minutes, giving up.".to_owned()]
        );
        let recorded = events.events.lock().unwrap();
        assert_eq!(recorded[0].0, "tengu_bridge_poll_give_up");
        assert_eq!(
            recorded[0].1,
            vec![
                ("error_type".to_owned(), "connection".to_owned()),
                ("elapsed_ms".to_owned(), "5000".to_owned())
            ]
        );
    }

    #[test]
    fn general_backoff_uses_its_own_text() {
        let logger = RecordingLogger::default();
        let events = RecordingEvents::default();
        let config = BackoffConfig::default();
        let jitter = FixedJitter(0.5);
        let mut tracker = BackoffTracker::new();
        let outcome = tracker.on_error(1_000, ErrorTrack::General, &config, &jitter, "500");
        apply_backoff_outcome(&outcome, &logger, &events);
        assert_eq!(
            logger.messages("verbose"),
            vec!["Poll failed, retrying in 500ms (0s elapsed): 500".to_owned()]
        );
    }

    // ── stopWorkWithRetry ────────────────────────────────────────────────

    #[tokio::test]
    async fn stop_work_retries_with_doubling_delays_then_succeeds() {
        let api = FakeApi::new(vec![
            Err(BridgeApiError::Other("transient-1".to_owned())),
            Err(BridgeApiError::Other("transient-2".to_owned())),
            Ok(()),
        ]);
        let logger = RecordingLogger::default();
        let events = RecordingEvents::default();
        let sleeper = RecordingSleeper::default();
        stop_work_with_retry(
            &api,
            "env",
            "work-1",
            &logger,
            &events,
            None,
            &FixedJitter(0.5),
            &sleeper,
        )
        .await;

        assert_eq!(*sleeper.slept.lock().unwrap(), vec![1_000.0, 2_000.0]);
        let verbose = logger.messages("verbose");
        assert_eq!(verbose.len(), 2);
        assert_eq!(
            verbose[0],
            "Failed to stop work work-1 (attempt 1/3), retrying in 1.0s: transient-1"
        );
        assert_eq!(
            verbose[1],
            "Failed to stop work work-1 (attempt 2/3), retrying in 2.0s: transient-2"
        );
        assert!(logger.messages("error").is_empty());
        assert_eq!(
            *events.debug.lock().unwrap(),
            vec!["[bridge:work] stopWork succeeded for workId=work-1 on attempt 3/3".to_owned()]
        );
        assert_eq!(
            *api.calls.lock().unwrap(),
            vec![
                ("work-1".to_owned(), false),
                ("work-1".to_owned(), false),
                ("work-1".to_owned(), false)
            ]
        );
    }

    #[tokio::test]
    async fn stop_work_exhaustion_logs_and_reports() {
        let api = FakeApi::new(vec![
            Err(BridgeApiError::Other("e1".to_owned())),
            Err(BridgeApiError::Other("e2".to_owned())),
            Err(BridgeApiError::Other("e3".to_owned())),
        ]);
        let logger = RecordingLogger::default();
        let events = RecordingEvents::default();
        let sleeper = RecordingSleeper::default();
        stop_work_with_retry(
            &api,
            "env",
            "work-1",
            &logger,
            &events,
            Some(100.0),
            &FixedJitter(0.5),
            &sleeper,
        )
        .await;

        assert_eq!(*sleeper.slept.lock().unwrap(), vec![100.0, 200.0]);
        assert_eq!(
            logger.messages("error"),
            vec!["Failed to stop work work-1 after 3 attempts: e3".to_owned()]
        );
        let diagnostics = events.diagnostics.lock().unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].0, "error");
        assert_eq!(diagnostics[0].1, "bridge_stop_work_failed");
        assert_eq!(
            diagnostics[0].2,
            vec![("attempts".to_owned(), "3".to_owned())]
        );
    }

    #[tokio::test]
    async fn stop_work_suppresses_a_403_permission_error() {
        let api = FakeApi::new(vec![Err(BridgeApiError::Fatal(BridgeFatalError {
            message: "missing external_poll_sessions scope".to_owned(),
            status: 403,
            error_type: None,
        }))]);
        let logger = RecordingLogger::default();
        let events = RecordingEvents::default();
        let sleeper = RecordingSleeper::default();
        stop_work_with_retry(
            &api,
            "env",
            "work-1",
            &logger,
            &events,
            None,
            &FixedJitter(0.5),
            &sleeper,
        )
        .await;

        assert!(logger.messages("error").is_empty());
        assert!(sleeper.slept.lock().unwrap().is_empty());
        assert_eq!(
            *events.debug.lock().unwrap(),
            vec!["[bridge:work] Suppressed stopWork 403 for work-1: missing external_poll_sessions scope".to_owned()]
        );
        let diagnostics = events.diagnostics.lock().unwrap();
        assert_eq!(
            diagnostics[0].2,
            vec![
                ("attempts".to_owned(), "1".to_owned()),
                ("fatal".to_owned(), "true".to_owned())
            ]
        );
    }

    #[tokio::test]
    async fn stop_work_logs_a_non_suppressible_fatal_error() {
        let api = FakeApi::new(vec![Err(BridgeApiError::Fatal(BridgeFatalError {
            message: "auth failed".to_owned(),
            status: 401,
            error_type: Some("authentication_error".to_owned()),
        }))]);
        let logger = RecordingLogger::default();
        let events = RecordingEvents::default();
        let sleeper = RecordingSleeper::default();
        stop_work_with_retry(
            &api,
            "env",
            "work-1",
            &logger,
            &events,
            None,
            &FixedJitter(0.5),
            &sleeper,
        )
        .await;
        assert_eq!(
            logger.messages("error"),
            vec!["Failed to stop work work-1: auth failed".to_owned()]
        );
        assert_eq!(api.calls.lock().unwrap().len(), 1);
    }

    // ── Poll scheduling ──────────────────────────────────────────────────

    #[test]
    fn poll_decision_covers_idle_and_capacity_modes() {
        let config = poll_config();
        assert_eq!(poll_decision(true, 0, 4.0, &config), PollDecision::Dispatch);
        assert_eq!(
            poll_decision(false, 0, 4.0, &config),
            PollDecision::Sleep { ms: 1_000 }
        );
        assert_eq!(
            poll_decision(false, 2, 4.0, &config),
            PollDecision::Sleep { ms: 3_000 }
        );
        assert_eq!(
            poll_decision(false, 4, 4.0, &config),
            PollDecision::HeartbeatLoop {
                heartbeat_interval_ms: 5_000,
                poll_deadline_ms: Some(10_000),
                at_capacity_ms: 10_000,
            }
        );

        let heartbeat_disabled = PollIntervalConfig {
            non_exclusive_heartbeat_interval_ms: 0,
            ..config.clone()
        };
        assert_eq!(
            poll_decision(false, 4, 4.0, &heartbeat_disabled),
            PollDecision::Sleep { ms: 10_000 }
        );

        let at_capacity_disabled = PollIntervalConfig {
            non_exclusive_heartbeat_interval_ms: 0,
            multisession_poll_interval_ms_at_capacity: 0,
            ..config.clone()
        };
        assert_eq!(
            poll_decision(false, 4, 4.0, &at_capacity_disabled),
            PollDecision::NoDelay
        );

        let heartbeat_only = PollIntervalConfig {
            multisession_poll_interval_ms_at_capacity: 0,
            ..config
        };
        assert_eq!(
            poll_decision(false, 4, 4.0, &heartbeat_only),
            PollDecision::HeartbeatLoop {
                heartbeat_interval_ms: 5_000,
                poll_deadline_ms: None,
                at_capacity_ms: 0,
            }
        );
    }

    // ── Work dispatch ────────────────────────────────────────────────────

    #[test]
    fn dispatch_healthcheck_acks_then_logs() {
        let work = work_item("healthcheck", "session-1");
        let plan = plan_work_dispatch(&dispatch_context(&work, 0, 4.0), &poll_config());
        assert_eq!(
            plan.steps,
            vec![
                DispatchStep::Ack,
                DispatchStep::LogDebug("[bridge:work] Healthcheck received".to_owned()),
                DispatchStep::LogVerbose("Healthcheck received".to_owned()),
            ]
        );
        assert_eq!(plan.throttle, Throttle::None);
    }

    #[test]
    fn dispatch_invalid_session_id_acks_then_errors() {
        let work = work_item("session", "../../admin");
        let plan = plan_work_dispatch(&dispatch_context(&work, 0, 4.0), &poll_config());
        assert_eq!(
            plan.steps,
            vec![
                DispatchStep::Ack,
                DispatchStep::LogError("Invalid session_id received: ../../admin".to_owned()),
            ]
        );
    }

    #[test]
    fn dispatch_existing_session_refreshes_token_and_acks_last() {
        let work = work_item("session", "cse_abc");
        let mut context = dispatch_context(&work, 1, 4.0);
        context.session_active = true;
        let plan = plan_work_dispatch(&context, &poll_config());
        assert_eq!(
            plan.steps,
            vec![
                DispatchStep::UpdateAccessToken {
                    session_id: "cse_abc".to_owned(),
                    token: "jwt-1".to_owned(),
                },
                DispatchStep::SetIngressToken {
                    session_id: "cse_abc".to_owned(),
                    token: "jwt-1".to_owned(),
                },
                DispatchStep::SetWorkId {
                    session_id: "cse_abc".to_owned(),
                    work_id: "work-1".to_owned(),
                },
                DispatchStep::ScheduleTokenRefresh {
                    session_id: "cse_abc".to_owned(),
                },
                DispatchStep::LogDebug(
                    "[bridge:work] Updated access token for existing sessionId=cse_abc workId=work-1"
                        .to_owned()
                ),
                DispatchStep::Ack,
            ]
        );
    }

    #[test]
    fn dispatch_at_capacity_does_not_ack_or_spawn() {
        let work = work_item("session", "cse_abc");
        let mut config = poll_config();
        config.non_exclusive_heartbeat_interval_ms = 0;
        let plan = plan_work_dispatch(&dispatch_context(&work, 4, 4.0), &config);
        assert_eq!(
            plan.steps,
            vec![DispatchStep::LogDebug(
                "[bridge:work] At capacity (4/4), cannot spawn new session for workId=work-1"
                    .to_owned()
            )]
        );
        assert_eq!(plan.throttle, Throttle::Sleep(10_000));
    }

    #[test]
    fn dispatch_spawnable_session_acks_before_spawn() {
        let work = work_item("session", "cse_abc");
        let plan = plan_work_dispatch(&dispatch_context(&work, 1, 4.0), &poll_config());
        assert_eq!(plan.steps, vec![DispatchStep::Ack, DispatchStep::Spawn]);
        assert_eq!(plan.throttle, Throttle::None);
    }

    #[test]
    fn dispatch_completed_item_skips_before_decoding() {
        let work = work_item("session", "cse_abc");
        let mut context = dispatch_context(&work, 1, 4.0);
        context.already_completed = true;
        context.secret_error = Some("should not matter");
        let plan = plan_work_dispatch(&context, &poll_config());
        assert_eq!(
            plan.steps,
            vec![DispatchStep::LogDebug(
                "[bridge:work] Skipping already-completed workId=work-1".to_owned()
            )]
        );
        assert_eq!(plan.throttle, Throttle::Sleep(1_000));
    }

    #[test]
    fn dispatch_decode_failure_stops_work_without_acking() {
        let work = work_item("session", "cse_abc");
        let mut context = dispatch_context(&work, 0, 4.0);
        context.secret_error = Some("bad base64");
        let plan = plan_work_dispatch(&context, &poll_config());
        assert_eq!(
            plan.steps,
            vec![
                DispatchStep::LogError(
                    "Failed to decode work secret for workId=work-1: bad base64".to_owned()
                ),
                DispatchStep::MarkCompleted,
                DispatchStep::StopWorkRetry,
            ]
        );
        assert_eq!(plan.throttle, Throttle::None);
    }

    #[test]
    fn dispatch_unknown_type_acks_and_is_ignored() {
        let work = work_item("future-type", "id");
        let plan = plan_work_dispatch(&dispatch_context(&work, 0, 4.0), &poll_config());
        assert_eq!(
            plan.steps,
            vec![
                DispatchStep::Ack,
                DispatchStep::LogDebug(
                    "[bridge:work] Unknown work type: future-type, skipping".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn dispatch_at_capacity_throttle_uses_heartbeat_when_enabled() {
        let work = work_item("healthcheck", "id");
        let plan = plan_work_dispatch(&dispatch_context(&work, 4, 4.0), &poll_config());
        assert_eq!(plan.throttle, Throttle::HeartbeatThenSleep(5_000));
    }

    // ── Lifecycle / shutdown ─────────────────────────────────────────────

    #[test]
    fn timed_out_interrupted_session_is_reported_failed() {
        for (timed_out, raw, expected) in [
            (
                true,
                SessionDoneStatus::Interrupted,
                SessionDoneStatus::Failed,
            ),
            (
                false,
                SessionDoneStatus::Interrupted,
                SessionDoneStatus::Interrupted,
            ),
            (
                true,
                SessionDoneStatus::Completed,
                SessionDoneStatus::Completed,
            ),
            (false, SessionDoneStatus::Failed, SessionDoneStatus::Failed),
        ] {
            assert_eq!(effective_done_status(timed_out, raw), expected);
        }
    }

    #[test]
    fn stop_work_is_skipped_for_interrupts_and_missing_work_ids() {
        assert!(should_stop_work(SessionDoneStatus::Completed, true));
        assert!(should_stop_work(SessionDoneStatus::Failed, true));
        assert!(!should_stop_work(SessionDoneStatus::Interrupted, true));
        assert!(!should_stop_work(SessionDoneStatus::Completed, false));
    }

    #[test]
    fn done_loop_action_couples_single_session_shutdown() {
        assert_eq!(
            done_loop_action(
                SessionDoneStatus::Completed,
                false,
                SpawnMode::SingleSession
            ),
            DoneLoopAction::AbortLoop
        );
        assert_eq!(
            done_loop_action(SessionDoneStatus::Failed, false, SpawnMode::SameDir),
            DoneLoopAction::ArchiveAndContinue
        );
        assert_eq!(
            done_loop_action(SessionDoneStatus::Completed, true, SpawnMode::SameDir),
            DoneLoopAction::Noop
        );
        assert_eq!(
            done_loop_action(SessionDoneStatus::Interrupted, false, SpawnMode::Worktree),
            DoneLoopAction::Noop
        );
    }

    #[test]
    fn shutdown_archives_active_then_initial_and_deregisters() {
        let active = vec!["cse_1".to_owned(), "cse_2".to_owned()];
        let plan = plan_shutdown(
            &active,
            Some("cse_1"),
            SpawnMode::SameDir,
            false,
            false,
            true,
        );
        assert_eq!(
            plan.archive_session_ids,
            vec!["cse_1".to_owned(), "cse_2".to_owned()]
        );
        assert!(plan.deregister);
        assert!(plan.clear_pointer);
        assert_eq!(plan.resume_message, None);
        assert_eq!(
            plan.steps,
            vec![
                ShutdownStep::KillSessions,
                ShutdownStep::AwaitGraceOrDone,
                ShutdownStep::ForceKillSessions,
                ShutdownStep::ClearSessionTimers,
                ShutdownStep::CancelTokenRefreshes,
                ShutdownStep::RemoveWorktrees,
                ShutdownStep::StopWorkAll,
                ShutdownStep::AwaitPendingCleanups,
                ShutdownStep::ArchiveSessions,
                ShutdownStep::DeregisterEnvironment,
                ShutdownStep::ClearBridgePointer,
                ShutdownStep::LogEnvironmentOffline,
            ]
        );
    }

    #[test]
    fn shutdown_resume_path_skips_archive_and_deregister() {
        let plan = plan_shutdown(
            &[],
            Some("cse_1"),
            SpawnMode::SingleSession,
            false,
            true,
            false,
        );
        assert_eq!(
            plan.resume_message.as_deref(),
            Some("Resume this session by running `claude remote-control --continue`")
        );
        assert!(!plan.deregister);
        assert!(!plan.clear_pointer);
        assert_eq!(plan.steps, vec![ShutdownStep::LogResumeHint]);
        assert_eq!(plan.archive_session_ids, vec!["cse_1".to_owned()]);
    }

    #[test]
    fn shutdown_fatal_exit_overrides_the_resume_path() {
        let plan = plan_shutdown(
            &["cse_1".to_owned()],
            Some("cse_1"),
            SpawnMode::SingleSession,
            true,
            true,
            false,
        );
        assert_eq!(plan.resume_message, None);
        assert!(plan.deregister);
        assert!(plan.steps.contains(&ShutdownStep::ArchiveSessions));
        assert!(plan.steps.contains(&ShutdownStep::DeregisterEnvironment));
    }

    #[test]
    fn shutdown_without_active_sessions_skips_the_kill_block() {
        let plan = plan_shutdown(&[], None, SpawnMode::SameDir, false, false, false);
        assert!(plan.archive_session_ids.is_empty());
        assert_eq!(
            plan.steps,
            vec![
                ShutdownStep::DeregisterEnvironment,
                ShutdownStep::ClearBridgePointer,
                ShutdownStep::LogEnvironmentOffline,
            ]
        );
    }

    #[test]
    fn session_timeout_marks_kills_and_reports_the_legacy_text() {
        let logger = RecordingLogger::default();
        let events = RecordingEvents::default();
        let handle = FakeHandle::new("cse_1");
        let mut timed_out = HashSet::new();
        on_session_timeout(
            "cse_1",
            3_600_000.0,
            &logger,
            &mut timed_out,
            &handle,
            &events,
        );
        assert!(timed_out.contains("cse_1"));
        assert!(handle.killed.load(Ordering::SeqCst));
        assert_eq!(
            logger.messages("session_failed"),
            vec!["cse_1|Session timed out after 1h 0m 0s".to_owned()]
        );
        assert_eq!(
            *events.debug.lock().unwrap(),
            vec!["[bridge:session] sessionId=cse_1 timed out after 1h 0m 0s".to_owned()]
        );
    }

    #[test]
    fn effective_session_timeout_matches_nullish_and_positive_guard() {
        assert_eq!(
            effective_session_timeout_ms(None),
            Some(DEFAULT_SESSION_TIMEOUT_MS)
        );
        assert_eq!(effective_session_timeout_ms(Some(0.0)), None);
        assert_eq!(effective_session_timeout_ms(Some(-1.0)), None);
        assert_eq!(effective_session_timeout_ms(Some(f64::NAN)), None);
        assert_eq!(effective_session_timeout_ms(Some(5_000.0)), Some(5_000.0));
    }

    #[test]
    fn safe_spawn_returns_and_logs_the_error_string() {
        let spawner = FakeSpawner {
            error: Some("bad sdk url".to_owned()),
        };
        let events = RecordingEvents::default();
        let opts = SessionSpawnOpts {
            session_id: "cse_1".to_owned(),
            sdk_url: "wss://example.test".to_owned(),
            access_token: "jwt".to_owned(),
            use_ccr_v2: false,
            worker_epoch: None,
            on_first_user_message: None,
        };
        let result = safe_spawn(&spawner, &opts, "/tmp", &events);
        match result {
            Err(error) => assert_eq!(error, "bad sdk url"),
            Ok(_) => panic!("expected the spawner error to be returned"),
        }
        assert_eq!(
            *events.errors.lock().unwrap(),
            vec!["Session spawn failed: bad sdk url".to_owned()]
        );
    }

    #[test]
    fn spawn_script_args_only_passes_the_script_for_node_installs() {
        assert!(spawn_script_args(true, Some("/app/cli.js")).is_empty());
        assert!(spawn_script_args(false, None).is_empty());
        assert_eq!(
            spawn_script_args(false, Some("/app/cli.js")),
            vec!["/app/cli.js".to_owned()]
        );
    }

    // ── Headless ─────────────────────────────────────────────────────────

    #[test]
    fn validate_bridge_id_rejects_unsafe_characters() {
        assert_eq!(
            validate_bridge_id("cse_abc-123", "sessionId"),
            Ok("cse_abc-123")
        );
        assert_eq!(
            validate_bridge_id("../../admin", "sessionId"),
            Err("Invalid sessionId: contains unsafe characters".to_owned())
        );
        assert_eq!(
            validate_bridge_id("", "sessionId"),
            Err("Invalid sessionId: contains unsafe characters".to_owned())
        );
        assert_eq!(
            validate_bridge_id("a b", "sessionId"),
            Err("Invalid sessionId: contains unsafe characters".to_owned())
        );
    }

    #[test]
    fn base_url_allows_https_and_loopback_http_only() {
        assert!(base_url_is_allowed("https://api.example.test"));
        assert!(base_url_is_allowed("http://localhost:8211"));
        assert!(base_url_is_allowed("http://127.0.0.1:8211"));
        assert!(!base_url_is_allowed("http://api.example.test"));
    }

    #[test]
    fn validate_headless_checks_in_legacy_order() {
        // Trust first: even with no token and a bad URL, trust wins.
        let trust = validate_headless(
            false,
            "/work",
            None,
            "http://example.test",
            SpawnMode::Worktree,
            false,
        );
        assert_eq!(
            trust,
            Err(HeadlessConfigError::Permanent(BridgeHeadlessPermanentError {
                message: "Workspace not trusted: /work. Run `claude` in that directory first to accept the trust dialog.".to_owned()
            }))
        );

        // Missing token is transient, even with a bad URL.
        let login = validate_headless(
            true,
            "/work",
            None,
            "http://example.test",
            SpawnMode::SameDir,
            false,
        );
        assert_eq!(
            login,
            Err(HeadlessConfigError::Transient(
                BRIDGE_LOGIN_ERROR.to_owned()
            ))
        );

        let http = validate_headless(
            true,
            "/work",
            Some("token"),
            "http://example.test",
            SpawnMode::SameDir,
            false,
        );
        assert_eq!(
            http,
            Err(HeadlessConfigError::Permanent(
                BridgeHeadlessPermanentError {
                    message: HTTP_BASE_URL_ERROR.to_owned()
                }
            ))
        );

        let worktree = validate_headless(
            true,
            "/work",
            Some("token"),
            "http://localhost:8211",
            SpawnMode::Worktree,
            false,
        );
        assert_eq!(
            worktree,
            Err(HeadlessConfigError::Permanent(BridgeHeadlessPermanentError {
                message: "Worktree mode requires a git repository or WorktreeCreate hooks. Directory /work has neither.".to_owned()
            }))
        );

        assert_eq!(
            validate_headless(
                true,
                "/work",
                Some("token"),
                "https://api.example.test",
                SpawnMode::Worktree,
                true,
            ),
            Ok(())
        );
    }

    #[test]
    fn headless_logger_emits_the_legacy_lines() {
        let lines = Mutex::new(Vec::new());
        let logger = HeadlessBridgeLogger::new(|line: &str| {
            lines.lock().unwrap().push(line.to_owned());
        });
        let config = BridgeConfig {
            dir: "/work".to_owned(),
            machine_name: "host".to_owned(),
            branch: "main".to_owned(),
            git_repo_url: None,
            max_sessions: 32.0,
            spawn_mode: SpawnMode::SameDir,
            verbose: false,
            sandbox: false,
            bridge_id: "bridge".to_owned(),
            worker_type: "claude_code".to_owned(),
            environment_id: "client-env".to_owned(),
            reuse_environment_id: None,
            api_base_url: "https://api.example.test".to_owned(),
            session_ingress_url: "https://api.example.test".to_owned(),
            debug_file: None,
            session_timeout_ms: None,
        };
        logger.print_banner(&config, "env_123");
        logger.log_session_start("cse_1", "ignored");
        logger.log_session_complete("cse_1", 1_234.0);
        logger.log_session_failed("cse_1", "boom");
        logger.log_error("bad");
        logger.log_reconnected(2_500.0);
        logger.add_session("cse_1", "ignored");
        logger.remove_session("cse_1");
        logger.log_status("status");
        logger.log_verbose("verbose");

        assert_eq!(
            *lines.lock().unwrap(),
            vec![
                "registered environmentId=env_123 dir=/work spawnMode=same-dir capacity=32",
                "session start cse_1",
                "session complete cse_1 (1234ms)",
                "session failed cse_1: boom",
                "error: bad",
                "reconnected after 2500ms",
                "session attached cse_1",
                "session detached cse_1",
                "status",
                "verbose",
            ]
        );
    }

    #[test]
    fn api_config_conversion_clamps_host_numbers() {
        let config = BridgeConfig {
            dir: "/work".to_owned(),
            machine_name: "host".to_owned(),
            branch: "main".to_owned(),
            git_repo_url: None,
            max_sessions: 32.0,
            spawn_mode: SpawnMode::Worktree,
            verbose: true,
            sandbox: false,
            bridge_id: "b1".to_owned(),
            worker_type: "claude_code".to_owned(),
            environment_id: "e1".to_owned(),
            reuse_environment_id: None,
            api_base_url: "https://api.example".to_owned(),
            session_ingress_url: "https://ingress.example".to_owned(),
            debug_file: None,
            session_timeout_ms: Some(5000.0),
        };
        let converted = api_config_from(&config);
        assert_eq!(converted.max_sessions, 32);
        assert_eq!(converted.session_timeout_ms, Some(5000));
        assert_eq!(converted.spawn_mode, crate::bridge_api::SpawnMode::Worktree);
        assert_eq!(converted.dir, "/work");
        // NaN/negative legacy numbers collapse to the disabled/zero arm.
        let mut legacy = config.clone();
        legacy.max_sessions = f64::NAN;
        legacy.session_timeout_ms = Some(-1.0);
        let converted = api_config_from(&legacy);
        assert_eq!(converted.max_sessions, 0);
        assert_eq!(converted.session_timeout_ms, None);
    }

    #[test]
    fn runner_spawner_adapter_spawns_and_resolves_done() {
        // Real-process smoke: the adapter reaches the production session
        // runner, whose child (a trivial echo) exits 0 and resolves `done`
        // as Completed. The timeout keeps a wedged machine from hanging the
        // suite — it would fail loudly instead.
        let (exec_path, script_args) = (
            "cmd".to_owned(),
            vec!["/c".to_owned(), "echo adapter-smoke".to_owned()],
        );
        let deps = std::sync::Arc::new(crate::session_runner::SessionSpawnerDeps {
            exec_path,
            script_args,
            env: Default::default(),
            verbose: false,
            sandbox: false,
            debug_file: None,
            permission_mode: None,
            user_type: None,
            tmp_dir: None,
            on_debug: std::sync::Arc::new(|_| {}),
            on_activity: None,
            on_permission_request: None,
            stderr_forward: None,
            transcript_factory: None,
            clock: std::sync::Arc::new(crate::session_runner::SystemClock),
        });
        let spawner = RunnerSessionSpawner::new(deps);
        let handle = spawner
            .spawn(
                &SessionSpawnOpts {
                    session_id: "smoke-1".to_owned(),
                    sdk_url: "ws://localhost/smoke".to_owned(),
                    access_token: "tok".to_owned(),
                    use_ccr_v2: false,
                    worker_epoch: None,
                    on_first_user_message: None,
                },
                ".",
            )
            .expect("adapter spawn succeeds");
        assert_eq!(handle.session_id(), "smoke-1");
        let status = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(15), handle.done()).await
            })
            .expect("done resolves within the timeout");
        assert_eq!(status, SessionDoneStatus::Completed);
    }

    #[test]
    fn bridge_host_loops_until_stopped_without_work() {
        struct IdleApi {
            polls: std::sync::atomic::AtomicUsize,
            deregisters: std::sync::atomic::AtomicUsize,
        }
        impl BridgeApiClient for IdleApi {
            fn register_bridge_environment<'a>(
                &'a self,
                _config: &'a BridgeConfig,
            ) -> BoxFuture<'a, Result<RegisteredEnvironment, BridgeApiError>> {
                Box::pin(async {
                    Ok(RegisteredEnvironment {
                        environment_id: "env-1".to_owned(),
                        environment_secret: "secret".to_owned(),
                    })
                })
            }
            fn poll_for_work<'a>(
                &'a self,
                _environment_id: &'a str,
                _environment_secret: &'a str,
                _reclaim_older_than_ms: Option<u64>,
            ) -> BoxFuture<'a, Result<Option<WorkResponse>, BridgeApiError>> {
                Box::pin(async move {
                    self.polls.fetch_add(1, Ordering::SeqCst);
                    Ok(None)
                })
            }
            fn acknowledge_work<'a>(
                &'a self,
                _e: &'a str,
                _w: &'a str,
                _t: &'a str,
            ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
                Box::pin(async { Ok(()) })
            }
            fn stop_work<'a>(
                &'a self,
                _e: &'a str,
                _w: &'a str,
                _f: bool,
            ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
                Box::pin(async { Ok(()) })
            }
            fn deregister_environment<'a>(
                &'a self,
                _e: &'a str,
            ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
                Box::pin(async move {
                    self.deregisters.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
            fn send_permission_response_event<'a>(
                &'a self,
                _s: &'a str,
                _e: &'a PermissionResponseEvent,
                _t: &'a str,
            ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
                Box::pin(async { Ok(()) })
            }
            fn archive_session<'a>(
                &'a self,
                _s: &'a str,
            ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
                Box::pin(async { Ok(()) })
            }
            fn reconnect_session<'a>(
                &'a self,
                _e: &'a str,
                _s: &'a str,
            ) -> BoxFuture<'a, Result<(), BridgeApiError>> {
                Box::pin(async { Ok(()) })
            }
            fn heartbeat_work<'a>(
                &'a self,
                _e: &'a str,
                _w: &'a str,
                _t: &'a str,
            ) -> BoxFuture<'a, Result<HeartbeatWorkResponse, BridgeApiError>> {
                Box::pin(async {
                    Ok(HeartbeatWorkResponse {
                        lease_extended: true,
                        state: "ok".to_owned(),
                    })
                })
            }
        }
        struct NoSpawn;
        impl SessionSpawner for NoSpawn {
            fn spawn(
                &self,
                _opts: &SessionSpawnOpts,
                _dir: &str,
            ) -> Result<Box<dyn SessionHandle>, String> {
                Err("must not spawn without work".to_owned())
            }
        }
        let api = IdleApi {
            polls: std::sync::atomic::AtomicUsize::new(0),
            deregisters: std::sync::atomic::AtomicUsize::new(0),
        };
        let logger = RecordingLogger {
            lines: Mutex::new(Vec::new()),
        };
        let config = BridgeConfig {
            dir: ".".to_owned(),
            machine_name: "test".to_owned(),
            branch: String::new(),
            git_repo_url: None,
            max_sessions: 4.0,
            spawn_mode: SpawnMode::SameDir,
            verbose: false,
            sandbox: false,
            bridge_id: "b1".to_owned(),
            worker_type: "claude_code".to_owned(),
            environment_id: "e1".to_owned(),
            reuse_environment_id: None,
            api_base_url: "https://api.example".to_owned(),
            session_ingress_url: "https://api.example".to_owned(),
            debug_file: None,
            session_timeout_ms: None,
        };
        let registered = RegisteredEnvironment {
            environment_id: "env-1".to_owned(),
            environment_secret: "secret".to_owned(),
        };
        let counter = &api.polls;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_bridge_host(
                &config,
                &registered,
                &api,
                &NoSpawn,
                &logger,
                &RecordingSleeper {
                    slept: Mutex::new(Vec::new()),
                },
                &poll_config(),
                move || counter.load(Ordering::SeqCst) >= 3,
            ))
            .expect("host exits cleanly on stop");
        assert_eq!(api.polls.load(Ordering::SeqCst), 3);
        assert_eq!(
            api.deregisters.load(Ordering::SeqCst),
            1,
            "a clean stop deregisters the environment exactly once"
        );
    }

    #[test]
    fn token_refresh_scheduler_fires_five_minutes_before_expiry_once() {
        use base64::Engine as _;
        let payload = serde_json::json!({"exp": 1_700_000_000});
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).unwrap());
        let token = format!("header.{encoded}.sig");
        let scheduler = TokenRefreshScheduler::new();
        scheduler.schedule("sess-1", &token);
        let deadline_ms = 1_700_000_000 * 1000 - 300_000;
        assert!(scheduler.poll_due(deadline_ms - 1).is_empty());
        let due = scheduler.poll_due(deadline_ms);
        assert_eq!(due, vec![("sess-1".to_owned(), token.clone())]);
        // One-shot: a second poll at the same time finds nothing.
        assert!(scheduler.poll_due(deadline_ms).is_empty());
        // Undecodable tokens schedule nothing.
        scheduler.schedule("sess-2", "not-a-jwt");
        assert!(scheduler.poll_due(deadline_ms + 1).is_empty());
        // Cancel removes a pending schedule.
        scheduler.schedule("sess-1", &token);
        scheduler.cancel("sess-1");
        assert!(scheduler.poll_due(deadline_ms).is_empty());
    }

    #[test]
    fn effective_spawn_mode_follows_resume_flag_saved_default_precedence() {
        use SpawnMode::*;
        assert_eq!(
            effective_spawn_mode(true, Some(Worktree), Some(SameDir)),
            SingleSession
        );
        assert_eq!(
            effective_spawn_mode(false, Some(Worktree), Some(SameDir)),
            Worktree
        );
        assert_eq!(effective_spawn_mode(false, None, Some(Worktree)), Worktree);
        assert_eq!(effective_spawn_mode(false, None, None), SameDir);
    }

    #[test]
    fn saved_spawn_mode_falls_back_when_worktree_unavailable() {
        use SpawnMode::*;
        assert_eq!(saved_spawn_mode(Some("worktree"), false), Some(SameDir));
        assert_eq!(saved_spawn_mode(Some("worktree"), true), Some(Worktree));
        assert_eq!(saved_spawn_mode(Some("same-dir"), false), Some(SameDir));
        assert_eq!(
            saved_spawn_mode(Some("single-session"), true),
            Some(SingleSession)
        );
        assert_eq!(saved_spawn_mode(Some("bogus"), true), None);
        assert_eq!(saved_spawn_mode(None, true), None);
    }

    #[test]
    fn api_error_mapping_preserves_fatal_status() {
        let fatal = crate::bridge_api::BridgeApiError::Fatal(crate::bridge_api::BridgeFatalError {
            message: "expired".to_owned(),
            status: 401,
            error_type: Some("environment_expired".to_owned()),
        });
        let mapped = map_api_error(fatal);
        let fatal = mapped.fatal().expect("fatal stays fatal");
        assert_eq!(fatal.status, 401);
        assert_eq!(fatal.error_type.as_deref(), Some("environment_expired"));
        let plain = crate::bridge_api::BridgeApiError::plain("boom");
        assert_eq!(map_api_error(plain).message(), "boom");
    }
}
