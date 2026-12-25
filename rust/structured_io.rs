//! Structured SDK stdio I/O - port of `src/cli/structuredIO.ts` (859 lines).
//!
//! # What is ported here
//!
//! * The NDJSON read loop (`structuredIO.ts:215-261`): arbitrary inbound
//!   chunks are reassembled into `\n`-delimited frames; a residual,
//!   unterminated frame at EOF is still processed (`:248-253`); empty lines are
//!   skipped (`:336-339`).
//! * Line dispatch (`:333-463`): `keep_alive` and
//!   `update_environment_variables` are consumed internally, `control_response`
//!   resolves correlation state, and `user`/`assistant`/`system`/
//!   `control_request` are yielded to the caller. The unknown-type warning
//!   (`:431-441`) and the three fatal exits (`:444`, `:452`, `:459-462`) are
//!   preserved as typed errors instead of `process.exit(1)`.
//! * Request/response correlation by `request_id` (`:469-531`, `:362-430`),
//!   including out-of-order responses, error responses, cancel-before-response
//!   (the abort path at `:490-504`), and the EOF rejection of every pending
//!   request with `Tool permission stream closed before response received`
//!   (`:255-260`).
//! * The bounded `resolvedToolUseIds` duplicate suppression (`:130-133`,
//!   `:176-187`, `:374-399`), which is what stops a re-delivered
//!   `control_response` from pushing a duplicate assistant message.
//! * Streaming input and prepends: `prependUserMessage` (`:199-213`) and its
//!   re-check between every yielded frame (`:222-240`).
//! * Wire writers: `write` (`:465-467`), plus the
//!   `sendControlRequest` / `sendControlResponse` / `sendControlCancelRequest`
//!   frame shapes the SDK host consumes. In legacy those live on the bridge
//!   handle (`src/bridge/replBridge.ts:1779-1819`); the frames here are the
//!   same objects the `outbound` stream carries.
//! * Permission plumbing: `sendRequest` with `can_use_tool` (`:590-606`),
//!   `buildRequiresActionDetails` (`:93-117`), `serializeDecisionReason`
//!   (`:64-91`), the `injectControlResponse` bridge path (`:283-309`), and the
//!   `onControlRequestSent` / `onControlRequestResolved` hooks (`:316-331`).
//!   [`CanUseToolRoundTrip`] is the seam the turn loop holds: [`StructuredIo`]
//!   pumps its transport, while [`RemoteIo::request_can_use_tool`] drains the
//!   `set_on_data` queue (a `WouldBlock` read is idleness, not a protocol
//!   failure). `tool_loop::dispatch_call_via_sdk_permission` is the live
//!   caller under `--sdk-url`.
//! * `createHookCallback` (`:661-689`), `handleElicitation` (`:694-721`),
//!   `createSandboxAskCallback` (`:731-753`) and `sendMcpMessage`
//!   (`:758-773`) as blocking request helpers. Their failures keep legacy's
//!   fallback values: `{}` for hooks, `{action:'cancel'}` for elicitation and
//!   `false` for sandbox access.
//! * The `control_request` dispatch table. Legacy splits this between
//!   `structuredIO.ts` (which only yields the frame) and `print.ts:2830-4029`
//!   (which owns the subtype chain). [`dispatch_control_request`] ports the
//!   three subtypes whose effects are transport-local (`interrupt`,
//!   `end_session`, `initialize`), forwards the 27 consumer-owned subtypes,
//!   and reproduces print.ts's unknown-subtype error response
//!   (`print.ts:4022-4029`).
//!
//! # The transport seam
//!
//! ```ignore
//! trait IoTransport {
//!     fn read_line(&mut self) -> io::Result<Option<String>>;
//!     fn write_line(&mut self, line: &str) -> io::Result<()>;
//!     fn close(&mut self) -> io::Result<()>;
//! }
//! ```
//!
//! Contract, because the names are narrower than the legacy types:
//!
//! * `read_line` returns the next *inbound block*, not necessarily one line.
//!   Legacy's input is an `AsyncIterable<string>` of arbitrary blocks
//!   (`structuredIO.ts:164-170`), and the split/reassembly buffer lives in the
//!   reader (`:215-247`), so a transport may return a fragment of a frame, a
//!   complete frame, or several frames in one call. `Ok(None)` is EOF; the
//!   residual buffer is then processed as a final frame. A transport must not
//!   strip, trim or add bytes: the `\n` is the only delimiter legacy honours.
//! * `write_line` receives one complete JSON frame with no trailing newline;
//!   the transport appends `\n` (legacy: `writeToStdout(ndjsonSafeStringify(
//!   message) + '\n')`, `:465-467`). One call is one frame; `StructuredIo`
//!   never interleaves frames, which is the same ordering guarantee legacy's
//!   single `outbound` drain loop provides (`:160-163`).
//! * `close` is called only by [`StructuredIo::close`]. EOF is reported
//!   through `read_line`.
//!
//! Everything is synchronous and single-threaded. The legacy code is async
//! because it holds promises in `pendingRequests`; here a pending request is a
//! record plus a resolution slot, and [`StructuredIo::pump_until_resolved`] is
//! the explicit "await" step. A future async `RemoteIO` adapter can drive the
//! same seam with a blocking channel.
//!
//! # Deliberate, documented divergences
//!
//! * Fatal paths return [`StructuredIoError::Fatal`] instead of calling
//!   `process.exit(1)`; the messages are the ones legacy prints (`:444`,
//!   `:452`, `:459-462`). The caller maps them to its own exit policy.
//! * `serde_json`'s default `Map` is ordered, so serialized field order can
//!   differ from `JSON.stringify` insertion order. Every frame is also parsed
//!   by the receiver, so the wire *meaning* is identical; byte comparisons
//!   must compare parsed values except for [`ndjson_safe_stringify`]'s escape
//!   contract, which is tested directly.
//! * `update_environment_variables` is recorded in
//!   [`StructuredIo::environment_updates`] and delivered to an optional
//!   callback instead of mutating `process.env` (there is no process-global
//!   env mutation seam in this crate). A non-string value is stringified the
//!   way `process.env` assignment coerces it.
//! * The zod schemas in `sendRequest` are modelled by [`Expectation`]. `Any`
//!   resolves `{}` exactly like legacy's schema-less branch (`:305-307`);
//!   the typed variants validate only the fields this module consumes and
//!   return the response object verbatim (zod would also strip unknown keys -
//!   see the LANE-NOTE).
//! * `AbortSignal` is replaced by explicit [`StructuredIo::cancel_request`];
//!   the hook/parent-abort race in `createCanUseTool` (`:561-657`) stays with
//!   the caller because the hook executor and the permission decision model
//!   live outside this module.
//! * `flushInternalEvents` / `internalEventsPending` / `restoredWorkerState`
//!   are the base-class defaults (`:189-197`, `:139-142`); [`RemoteIo`] below
//!   supplies the CCR-backed overrides.
//!
//! # `RemoteIO` (`src/cli/remoteIO.ts`)
//!
//! [`RemoteIo`] composes [`StructuredIo`] with an outbound transport and an
//! optional CCR v2 client, mirroring the legacy `RemoteIO extends StructuredIO`
//! class (`remoteIO.ts:35-255`). Ported behaviour:
//!
//! * URL parsing and transport selection (`getTransportForUrl`,
//!   `src/cli/transports/transportUtils.ts:23-52`): SSE under
//!   `CLAUDE_CODE_USE_CCR_V2` (with the `/worker/events/stream` derivation and
//!   `ws`/`wss` → `http`/`https` rewrite), Hybrid under
//!   `CLAUDE_CODE_POST_FOR_SESSION_INGRESS_V2`, otherwise WebSocket. Any
//!   non-`ws(s)` URL without CCR v2 is legacy's
//!   `Unsupported protocol: <scheme>:` error.
//! * Auth headers: `Authorization: Bearer <session ingress token>` when the
//!   token is present (`remoteIO.ts:55-63`) plus
//!   `x-environment-runner-version` (`:65-69`), with a refresh callback that
//!   re-reads both (`:71-85`). A missing token logs
//!   `[remote-io] No session ingress token available`.
//! * `isBridge` (`CLAUDE_CODE_ENVIRONMENT_KIND === 'bridge'`, `:96`) and
//!   `isDebug` (`isDebugMode()`, `:97`), the `setOnData`/`setOnClose` wiring
//!   (`:98-109`), and the invariant that both callbacks exist before
//!   `transport.connect()` and before any CCR client is constructed
//!   (`:111-126`, `:170-172`).
//! * The bridge-only keep-alive timer (`:174-196`), gated on
//!   `PollIntervalConfig::session_keepalive_interval_v2_ms > 0`; each tick
//!   writes `{type:'keep_alive'}` through the same `write` path as any other
//!   frame, so CCR routing and the bridge debug echo apply.
//! * `write` routing (`:225-242`): through the CCR client when present,
//!   otherwise through the transport; then, in bridge mode, every
//!   `control_request` is echoed to stdout (everything is echoed in debug).
//! * CCR v2 plumbing (`:111-168`): `initialize()` before `connect()`,
//!   `restoredWorkerState` from the init result, the
//!   `cli_worker_lifecycle_init_failed` diagnostic + error log +
//!   `gracefulShutdown(1,'other')` on init failure, the cleanup registrations,
//!   and the four global registrations: internal event writer, internal event
//!   readers (foreground + subagent), command-lifecycle listener, and the
//!   session state/metadata listeners.
//! * `close` (`:244-254`): clear the keep-alive timer, close the transport,
//!   end the input stream (which rejects every pending request with
//!   [`CLOSED_MESSAGE`]).
//!
//! ## Control subtypes
//!
//! `RemoteIO` overrides only `flushInternalEvents`, `internalEventsPending`,
//! `write` and `close`; it does **not** answer any `control_request` subtype
//! of its own. The three transport-local subtypes (`interrupt`, `end_session`,
//! `initialize`) keep [`StructuredIo::dispatch_control_request`]'s behaviour,
//! and all of [`CONSUMER_CONTROL_SUBTYPES`] stay forwarded to `print.ts`.
//! (The brief for this lane asserted otherwise; the source disproves it -
//! see the LANE-NOTE.) `RemoteIO`'s wire additions are the `keep_alive` frames
//! it *writes*, the bridge echo of `control_request`, and the CCR event path.
//!
//! ## Adapter guarantees (seams)
//!
//! [`RemoteTransportFactory`] replaces `getTransportForUrl` plus the concrete
//! constructors. [`select_transport`] performs the pure selection; the factory
//! builds the matching [`RemoteTransport`] and the [`CcrClient`]. The adapters
//! are NOT ported here (`SSETransport.ts`, `WebSocketTransport.ts`,
//! `HybridTransport.ts`, `ccrClient.ts`, `SerialBatchEventUploader.ts`,
//! `WorkerStateUploader.ts`). An adapter must guarantee:
//!
//! `RemoteTransport`:
//! * Deliver every inbound block to the handler registered by `set_on_data`
//!   exactly once, unmodified and in order, **or** serve the same blocks from
//!   `read_line` - never both. Blocks are not lines; [`StructuredIo`] owns
//!   frame reassembly.
//! * `read_line` returns `Ok(None)` only at true end of stream. When the
//!   stream is open but no block is available yet it returns
//!   `io::ErrorKind::WouldBlock`, so idleness is never mistaken for EOF and
//!   pending requests are not rejected early.
//! * `write_line` writes exactly one frame plus one `\n`, in call order, and
//!   never writes after `close`.
//! * `set_on_close` fires exactly once when the connection ends for any
//!   reason (clean close, transport error, failed reconnect budget), after
//!   which `read_line` must return `Ok(None)`.
//! * `close` is idempotent. Reconnection must re-read auth headers through
//!   `TransportSelection::refresh_source` (`remoteIO.ts:71-85`), a closure that
//!   re-reads the environment rather than replaying the construction snapshot.
//! * `connect` starts the read loop; it must not write application frames on
//!   its own. `RemoteIO` calls it only after `set_on_data`, `set_on_close` and
//!   the CCR client exist (`remoteIO.ts:111-126`). A synchronous startup
//!   failure means there is no read loop. Background connection attempts
//!   remain fire-and-forget (`void this.transport.connect()`, `:172`).
//!
//! `CcrClient` (CCR v2 only; `remoteIO.ts:111-168`):
//! * `initialize` performs worker registration + idle-state report and starts
//!   heartbeats; it returns the restored external metadata (or `None`) and
//!   reports failures as [`CcrInitError`] with one of `no_auth_headers`,
//!   `missing_epoch`, `worker_register_failed`. It must be constructed before
//!   the transport connects so the SSE received-ack handler is wired
//!   (`ccrClient.ts:439-447`).
//! * `write_event` is the sole client-event writer when present; it preserves
//!   order and is the only path RemoteIO's `write` uses. `write_internal_event`
//!   persists transcript entries invisibly to frontend clients;
//!   `flush_internal_events`/`internal_events_pending` expose that queue.
//! * `read_internal_events`/`read_subagent_internal_events` return `None` on
//!   failure, matching the legacy `| null` contract.
//! * `report_delivery`/`report_state`/`report_metadata` are enqueue-only and
//!   must never block the caller.
//! * `close` stops timers and uploaders and is idempotent.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::bridge_repl::{
    PollIntervalConfig, SessionState, normalize_control_message_keys, random_uuid_v4,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// `structuredIO.ts:62` - synthetic tool name for sandbox network prompts.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SANDBOX_NETWORK_ACCESS_TOOL_NAME: &str = "SandboxNetworkAccess";

/// `structuredIO.ts:133` - bound on the duplicate-suppression history.
pub const MAX_RESOLVED_TOOL_USE_IDS: usize = 1000;

/// `structuredIO.ts:255-259` - rejection text for every pending request at EOF.
pub const CLOSED_MESSAGE: &str = "Tool permission stream closed before response received";

/// `structuredIO.ts:480-482` - `sendRequest` refuses to start after EOF.
pub const STREAM_CLOSED_ERROR: &str = "Stream closed";

/// Control request subtypes whose effects are owned by `print.ts`, not by
/// `StructuredIo`. Extracted verbatim from the `message.request.subtype ===`
/// chain at `src/cli/print.ts:2830-4029` (including the cast-spelled
/// `set_proactive` arm at `:3877`). They are forwarded, never answered here.
pub const CONSUMER_CONTROL_SUBTYPES: &[&str] = &[
    "apply_flag_settings",
    "cancel_async_message",
    "channel_enable",
    "claude_authenticate",
    "claude_oauth_callback",
    "claude_oauth_wait_for_completion",
    "generate_session_title",
    "get_context_usage",
    "get_settings",
    "mcp_authenticate",
    "mcp_clear_auth",
    "mcp_message",
    "mcp_oauth_callback_url",
    "mcp_reconnect",
    "mcp_set_servers",
    "mcp_status",
    "mcp_toggle",
    "reload_plugins",
    "remote_control",
    "rewind_files",
    "seed_read_state",
    "set_max_thinking_tokens",
    "set_model",
    "set_permission_mode",
    "set_proactive",
    "side_question",
    "stop_task",
];

// ---------------------------------------------------------------------------
// Transport seam
// ---------------------------------------------------------------------------

/// The byte pipe behind [`StructuredIo`]. See the module header for the full
/// contract; the short version is that `read_line` yields inbound blocks and
/// [`StructuredIo`] owns frame reassembly.
pub trait IoTransport {
    /// Next inbound block, arbitrary length, unmodified. `Ok(None)` is EOF.
    fn read_line(&mut self) -> io::Result<Option<String>>;

    /// Write one complete JSON frame. The transport owns the `\n` terminator.
    fn write_line(&mut self, line: &str) -> io::Result<()>;

    /// Close the underlying pipe. Called only by [`StructuredIo::close`].
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn close(&mut self) -> io::Result<()>;
}

// ---------------------------------------------------------------------------
// Errors and request outcomes
// ---------------------------------------------------------------------------

/// The three `exitWithMessage`/`process.exit(1)` paths of
/// `structuredIO.ts:333-463`, as data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FatalError {
    /// `:457-462` - `Error parsing streaming input line: {line}: {error}`.
    ParseLine { line: String, detail: String },
    /// `:442-445` - `Error: Missing request on control_request`.
    MissingRequest,
    /// `:451-455` - `Error: Expected message role 'user', got '{role}'`.
    ExpectedUserRole { role: String },
}

impl fmt::Display for FatalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FatalError::ParseLine { line, detail } => {
                write!(f, "Error parsing streaming input line: {line}: {detail}")
            }
            FatalError::MissingRequest => write!(f, "Error: Missing request on control_request"),
            FatalError::ExpectedUserRole { role } => {
                write!(f, "Error: Expected message role 'user', got '{role}'")
            }
        }
    }
}

/// A read-loop failure: either the transport failed or legacy would have
/// exited the process.
#[derive(Debug)]
pub enum StructuredIoError {
    Io(io::Error),
    Fatal(FatalError),
}

impl fmt::Display for StructuredIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StructuredIoError::Io(error) => write!(f, "transport error: {error}"),
            StructuredIoError::Fatal(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for StructuredIoError {}

impl From<io::Error> for StructuredIoError {
    fn from(error: io::Error) -> Self {
        StructuredIoError::Io(error)
    }
}

impl From<FatalError> for StructuredIoError {
    fn from(error: FatalError) -> Self {
        StructuredIoError::Fatal(error)
    }
}

/// Failure to *start* a request (`sendRequest`'s synchronous throws at
/// `structuredIO.ts:480-485`, plus write failures).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestError {
    /// `:480-482`.
    StreamClosed,
    /// `randomUUID()` could not be produced.
    Generation(String),
    /// The transport refused the frame. Legacy's drain loop would surface the
    /// same failure out of `writeToStdout`.
    Write(String),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestError::StreamClosed => write!(f, "{STREAM_CLOSED_ERROR}"),
            RequestError::Generation(detail) => write!(f, "request id generation failed: {detail}"),
            RequestError::Write(detail) => write!(f, "write failed: {detail}"),
        }
    }
}

/// Why a pending request settled the way it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestFailure {
    /// `control_response` with `subtype: "error"` (`:411-414`).
    Rejected(String),
    /// Cancelled locally before the host answered (`:490-504`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Aborted,
    /// EOF arrived first (`:255-260`).
    StreamClosed(String),
    /// The response arrived but failed its [`Expectation`].
    InvalidResponse(String),
    /// The request could not be written.
    Send(String),
    /// The read loop hit a fatal line while awaiting the response.
    Protocol(String),
}

impl fmt::Display for RequestFailure {
    /// The phrase legacy's rejected promise carries into
    /// `Tool permission request failed: ${error}`. `Rejected` is the host's
    /// own `control_response.error` text, so it is printed unsugared.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestFailure::Rejected(error) => f.write_str(error),
            RequestFailure::Aborted => f.write_str("Request aborted"),
            RequestFailure::StreamClosed(message) => f.write_str(message),
            RequestFailure::InvalidResponse(detail)
            | RequestFailure::Send(detail)
            | RequestFailure::Protocol(detail) => f.write_str(detail),
        }
    }
}

pub type RequestResolution = Result<Value, RequestFailure>;

fn send_failure(error: RequestError) -> RequestFailure {
    match error {
        RequestError::StreamClosed => RequestFailure::StreamClosed(STREAM_CLOSED_ERROR.to_string()),
        RequestError::Generation(detail) | RequestError::Write(detail) => {
            RequestFailure::Send(detail)
        }
    }
}

// ---------------------------------------------------------------------------
// Response schemas (`sendRequest`'s zod arguments)
// ---------------------------------------------------------------------------

/// The subset of zod schemas `sendRequest` is called with in
/// `structuredIO.ts`. Each variant names the legacy call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum Expectation {
    /// No schema: legacy resolves `{}` (`:305-307`, `:422-424`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Any,
    /// `permissionToolOutputSchema()` (`:603`, `:745`) - the allow/deny union.
    Permission,
    /// `hookJSONOutputSchema()` (`:678`).
    HookOutput,
    /// `z.object({mcp_response: z.any()})` (`:768-770`).
    McpMessage,
    /// `SDKControlElicitationResponseSchema()` (`:714`).
    Elicitation,
}

/// `utils/permissions/PermissionPromptToolResultSchema.ts:35-79`.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionPromptResult {
    Allow {
        updated_input: Map<String, Value>,
        updated_permissions: Option<Vec<Value>>,
    },
    Deny {
        message: String,
        interrupt: bool,
    },
}

/// Parse the SDK host's permission answer. Mirrors the zod union: `allow`
/// needs an object `updatedInput`, `deny` needs a string `message`; malformed
/// `updatedPermissions` degrade to `None` because legacy `.catch(undefined)`
/// deliberately does not reject the whole decision (see the comment at
/// `PermissionPromptToolResultSchema.ts:44-62`).
pub fn parse_permission_prompt_result(value: &Value) -> Result<PermissionPromptResult, String> {
    let behavior = value
        .get("behavior")
        .and_then(Value::as_str)
        .ok_or_else(|| "permission result missing behavior".to_string())?;
    match behavior {
        "allow" => {
            let updated_input = value
                .get("updatedInput")
                .and_then(Value::as_object)
                .ok_or_else(|| "allow result missing updatedInput object".to_string())?
                .clone();
            let updated_permissions = match value.get("updatedPermissions") {
                Some(Value::Array(items)) => Some(items.clone()),
                _ => None,
            };
            Ok(PermissionPromptResult::Allow {
                updated_input,
                updated_permissions,
            })
        }
        "deny" => {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| "deny result missing message".to_string())?
                .to_string();
            let interrupt = value
                .get("interrupt")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(PermissionPromptResult::Deny { message, interrupt })
        }
        other => Err(format!("unknown permission result behavior: {other}")),
    }
}

fn validate_expectation(expectation: Expectation, value: &Value) -> RequestResolution {
    match expectation {
        Expectation::Any => Ok(json!({})),
        Expectation::Permission => parse_permission_prompt_result(value)
            .map(|_| value.clone())
            .map_err(RequestFailure::InvalidResponse),
        Expectation::HookOutput => {
            if value.is_object() {
                Ok(value.clone())
            } else {
                Err(RequestFailure::InvalidResponse(
                    "hook output must be an object".to_string(),
                ))
            }
        }
        Expectation::McpMessage => {
            if value.get("mcp_response").is_some() {
                Ok(value.clone())
            } else {
                Err(RequestFailure::InvalidResponse(
                    "mcp_message response missing mcp_response".to_string(),
                ))
            }
        }
        Expectation::Elicitation => match value.get("action").and_then(Value::as_str) {
            Some("accept" | "decline" | "cancel") => Ok(value.clone()),
            _ => Err(RequestFailure::InvalidResponse(
                "elicitation response missing a valid action".to_string(),
            )),
        },
    }
}

// ---------------------------------------------------------------------------
// Permission request details
// ---------------------------------------------------------------------------

/// `structuredIO.ts:93-117`. Legacy derives `action_description` from the
/// tool's `getActivityDescription`/`getToolUseSummary`/`userFacingName` and
/// falls back to `tool.name`. Those methods live on `Tool`, which is not in
/// this module, so the caller supplies the description; the name fallback is
/// built in.
#[derive(Debug, Clone, PartialEq)]
pub struct RequiresActionDetails {
    pub tool_name: String,
    pub action_description: String,
    pub tool_use_id: String,
    pub request_id: String,
    pub input: Value,
}

impl RequiresActionDetails {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_value(&self) -> Value {
        json!({
            "tool_name": self.tool_name,
            "action_description": self.action_description,
            "tool_use_id": self.tool_use_id,
            "request_id": self.request_id,
            "input": self.input,
        })
    }
}

/// The `can_use_tool` payload `createCanUseTool` builds at
/// `structuredIO.ts:590-602`. Optional fields are omitted when `None`, which is
/// byte-equivalent to `JSON.stringify` dropping `undefined` properties.
#[derive(Debug, Clone)]
pub struct CanUseToolRequest {
    pub tool_name: String,
    pub input: Value,
    pub permission_suggestions: Option<Vec<Value>>,
    pub blocked_path: Option<String>,
    pub decision_reason: Option<String>,
    pub tool_use_id: String,
    pub agent_id: Option<String>,
    /// Caller-resolved activity description (see [`RequiresActionDetails`]).
    pub action_description: Option<String>,
}

impl CanUseToolRequest {
    pub fn new(tool_name: impl Into<String>, input: Value, tool_use_id: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            input,
            permission_suggestions: None,
            blocked_path: None,
            decision_reason: None,
            tool_use_id: tool_use_id.into(),
            agent_id: None,
            action_description: None,
        }
    }
}

/// The `'stdio'` `can_use_tool` round-trip (`structuredIO.ts:533-657`) as a
/// seam the permission path can hold without naming a concrete transport.
///
/// [`StructuredIo`] answers it by pumping its own transport;
/// [`RemoteIo`] answers it by draining the `set_on_data` queue, which is the
/// only place its transport delivers blocks.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait CanUseToolRoundTrip {
    fn request_can_use_tool(
        &mut self,
        request: &CanUseToolRequest,
        request_id: Option<&str>,
    ) -> Result<PermissionPromptResult, RequestFailure>;
}

impl<T: IoTransport> CanUseToolRoundTrip for StructuredIo<T> {
    fn request_can_use_tool(
        &mut self,
        request: &CanUseToolRequest,
        request_id: Option<&str>,
    ) -> Result<PermissionPromptResult, RequestFailure> {
        StructuredIo::request_can_use_tool(self, request, request_id)
    }
}

fn build_requires_action_details(
    request: &CanUseToolRequest,
    request_id: &str,
) -> RequiresActionDetails {
    RequiresActionDetails {
        tool_name: request.tool_name.clone(),
        action_description: request
            .action_description
            .clone()
            .unwrap_or_else(|| request.tool_name.clone()),
        tool_use_id: request.tool_use_id.clone(),
        request_id: request_id.to_string(),
        input: request.input.clone(),
    }
}

/// `structuredIO.ts:64-91`.
///
/// The feature-gated `classifier` arm is preserved through
/// `crate::skills::build_feature_enabled`; in this restored tree every
/// `feature()` call is false (`rust/skills.rs:2265-2267`), so a classifier
/// reason serializes to `None`, exactly like legacy with both flags off.
pub fn serialize_decision_reason(reason: &Value) -> Option<String> {
    let kind = reason.get("type").and_then(Value::as_str)?;
    if kind == "classifier"
        && (crate::skills::build_feature_enabled("BASH_CLASSIFIER")
            || crate::skills::build_feature_enabled("TRANSCRIPT_CLASSIFIER"))
    {
        return reason
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string);
    }
    match kind {
        "rule" | "mode" | "subcommandResults" | "permissionPromptTool" => None,
        "hook" | "asyncAgent" | "sandboxOverride" | "workingDir" | "safetyCheck" | "other" => {
            reason
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Resolved tool-use ids
// ---------------------------------------------------------------------------

/// `structuredIO.ts:130-187` - insertion-ordered, bounded, duplicate-safe set.
/// Re-adding an existing id must NOT move it to the back (JavaScript `Set`
/// semantics); the eviction policy is oldest-inserted-first.
#[derive(Debug, Clone)]
struct ResolvedToolUseIds {
    max: usize,
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl ResolvedToolUseIds {
    fn new(max: usize) -> Self {
        Self {
            max,
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn insert(&mut self, id: &str) {
        if !self.set.insert(id.to_string()) {
            return;
        }
        self.order.push_back(id.to_string());
        while self.order.len() > self.max {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn len(&self) -> usize {
        self.set.len()
    }
}

// ---------------------------------------------------------------------------
// Pending requests
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct PendingRequest {
    request_id: String,
    /// The full `{type, request_id, request}` frame, kept because the
    /// resolved-tool-use tracker and the pending-permission listing both need
    /// the inner request (`structuredIO.ts:119-124`, `:263-267`).
    frame: Value,
    expectation: Expectation,
}

// ---------------------------------------------------------------------------
// Control dispatch
// ---------------------------------------------------------------------------

/// Where a `control_request` subtype is answered. See
/// [`CONSUMER_CONTROL_SUBTYPES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlDisposition {
    /// Abort the current turn, then reply success (`print.ts:2831-2849`).
    Interrupt,
    /// Abort and stop the read loop (`print.ts:2850-2862`).
    EndSession,
    /// The SDK handshake; the response body comes from the consumer
    /// (`print.ts:2863-2917`, `src/cli/print.ts:2904-2909`).
    Initialize,
    /// A subtype `print.ts` handles elsewhere; forward it untouched.
    Consumer(&'static str),
    /// Nothing in legacy handles it, so it gets an error response
    /// (`print.ts:4022-4029`).
    Unknown,
}

pub fn control_disposition(subtype: &str) -> ControlDisposition {
    match subtype {
        "interrupt" => ControlDisposition::Interrupt,
        "end_session" => ControlDisposition::EndSession,
        "initialize" => ControlDisposition::Initialize,
        _ => CONSUMER_CONTROL_SUBTYPES
            .iter()
            .find(|known| **known == subtype)
            .map(|known| ControlDisposition::Consumer(known))
            .unwrap_or(ControlDisposition::Unknown),
    }
}

/// Result of [`StructuredIo::dispatch_control_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlRoute {
    /// Answered locally; the &str names the subtype.
    Handled(&'static str),
    /// Consumer-owned; the caller must answer it.
    Forwarded(&'static str),
    /// No handler anywhere; an error response was written.
    Unsupported,
}

// ---------------------------------------------------------------------------
// StructuredIo
// ---------------------------------------------------------------------------

/// Port of the `StructuredIO` class (`structuredIO.ts:135-774`).
pub struct StructuredIo<T: IoTransport> {
    transport: T,
    replay_user_messages: bool,

    /// Reassembly buffer (`:216`, `:244-247`).
    content: String,
    /// `prependedLines` (`:156`, `:204-213`). Each entry already ends in `\n`.
    prepended_lines: Vec<String>,

    pending: Vec<PendingRequest>,
    resolutions: HashMap<String, RequestResolution>,
    resolved_tool_use_ids: ResolvedToolUseIds,

    input_closed: bool,
    /// A final EOF frame was yielded; close on the next read (`:248-260`).
    eof_pending_close: bool,
    /// Frames parked while [`StructuredIo::pump_until_resolved`] waits.
    deferred: VecDeque<Value>,

    /// Legacy mutates `process.env` (`:348-360`); the port records the same
    /// updates for the caller to apply at its seam.
    environment_updates: Vec<(String, String)>,
    interrupted: bool,
    end_session_requested: bool,
    /// `restoredWorkerState` (`:139-142`); `None` is the base-class value.
    restored_worker_state: Option<Value>,

    debug_log: Vec<String>,

    unexpected_response_callback: Option<Box<dyn FnMut(&Value) + Send>>,
    on_control_request_sent: Option<Box<dyn FnMut(&Value) + Send>>,
    on_control_request_resolved: Option<Box<dyn FnMut(&str) + Send>>,
    /// `notifyCommandLifecycle(uuid, 'completed')` (`:362-373`).
    on_command_lifecycle: Option<Box<dyn FnMut(&str) + Send>>,
    on_interrupt: Option<Box<dyn FnMut() + Send>>,
    /// `initialize` response body provider. `Some(Err(text))` produces an
    /// error response; `None` produces `{}`.
    on_initialize: Option<Box<dyn FnMut(&Value) -> Option<Result<Value, String>> + Send>>,
    /// `onPermissionPrompt` (`:534`, `:587-589`).
    on_permission_prompt: Option<Box<dyn FnMut(&RequiresActionDetails) + Send>>,
    on_environment_update: Option<Box<dyn FnMut(&str, &str) + Send>>,
    /// `RemoteIO.write`'s bridge echo (`remoteIO.ts:231-242`). Legacy overrides
    /// `write`, so every write the base class makes - including
    /// `send_control_request` and the response helpers - passes through the
    /// override. The observer reproduces that without inverting ownership.
    write_observer: Option<Box<dyn FnMut(&Value) + Send>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<T: IoTransport> StructuredIo<T> {
    pub fn new(transport: T, replay_user_messages: bool) -> Self {
        Self {
            transport,
            replay_user_messages,
            content: String::new(),
            prepended_lines: Vec::new(),
            pending: Vec::new(),
            resolutions: HashMap::new(),
            resolved_tool_use_ids: ResolvedToolUseIds::new(MAX_RESOLVED_TOOL_USE_IDS),
            input_closed: false,
            eof_pending_close: false,
            deferred: VecDeque::new(),
            environment_updates: Vec::new(),
            interrupted: false,
            end_session_requested: false,
            restored_worker_state: None,
            debug_log: Vec::new(),
            unexpected_response_callback: None,
            on_control_request_sent: None,
            on_control_request_resolved: None,
            on_command_lifecycle: None,
            on_interrupt: None,
            on_initialize: None,
            on_permission_prompt: None,
            on_environment_update: None,
            write_observer: None,
        }
    }

    // -- Observability / seams ---------------------------------------------

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn debug_log(&self) -> &[String] {
        &self.debug_log
    }

    pub fn environment_updates(&self) -> &[(String, String)] {
        &self.environment_updates
    }

    pub fn is_interrupted(&self) -> bool {
        self.interrupted
    }

    pub fn take_interrupted(&mut self) -> bool {
        std::mem::take(&mut self.interrupted)
    }

    pub fn end_session_requested(&self) -> bool {
        self.end_session_requested
    }

    pub fn is_input_closed(&self) -> bool {
        self.input_closed
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn has_pending(&self, request_id: &str) -> bool {
        self.pending.iter().any(|p| p.request_id == request_id)
    }

    /// Frames parked by [`StructuredIo::pump_until_resolved`].
    pub fn take_deferred(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.deferred).into()
    }

    pub fn deferred_len(&self) -> usize {
        self.deferred.len()
    }

    pub fn take_resolution(&mut self, request_id: &str) -> Option<RequestResolution> {
        self.resolutions.remove(request_id)
    }

    pub fn peek_resolution(&self, request_id: &str) -> Option<&RequestResolution> {
        self.resolutions.get(request_id)
    }

    /// `structuredIO.ts:189-192` - no-op on the base class; RemoteIO overrides.
    pub fn flush_internal_events(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// `structuredIO.ts:194-197` - zero on the base class.
    pub fn internal_events_pending(&self) -> usize {
        0
    }

    /// `structuredIO.ts:139-142` - `None` until RemoteIO restores worker state.
    pub fn restored_worker_state(&self) -> Option<&Value> {
        self.restored_worker_state.as_ref()
    }

    pub fn set_restored_worker_state(&mut self, state: Option<Value>) {
        self.restored_worker_state = state;
    }

    // -- Callback registration ---------------------------------------------

    /// `structuredIO.ts:269-273`.
    pub fn set_unexpected_response_callback<F>(&mut self, callback: F)
    where
        F: FnMut(&Value) + Send + 'static,
    {
        self.unexpected_response_callback = Some(Box::new(callback));
    }

    /// `structuredIO.ts:316-320`.
    pub fn set_on_control_request_sent<F>(&mut self, callback: F)
    where
        F: FnMut(&Value) + Send + 'static,
    {
        self.on_control_request_sent = Some(Box::new(callback));
    }

    /// `structuredIO.ts:327-331`.
    pub fn set_on_control_request_resolved<F>(&mut self, callback: F)
    where
        F: FnMut(&str) + Send + 'static,
    {
        self.on_control_request_resolved = Some(Box::new(callback));
    }

    pub fn set_on_command_lifecycle<F>(&mut self, callback: F)
    where
        F: FnMut(&str) + Send + 'static,
    {
        self.on_command_lifecycle = Some(Box::new(callback));
    }

    pub fn set_on_interrupt<F>(&mut self, callback: F)
    where
        F: FnMut() + Send + 'static,
    {
        self.on_interrupt = Some(Box::new(callback));
    }

    pub fn set_on_initialize<F>(&mut self, callback: F)
    where
        F: FnMut(&Value) -> Option<Result<Value, String>> + Send + 'static,
    {
        self.on_initialize = Some(Box::new(callback));
    }

    pub fn set_on_permission_prompt<F>(&mut self, callback: F)
    where
        F: FnMut(&RequiresActionDetails) + Send + 'static,
    {
        self.on_permission_prompt = Some(Box::new(callback));
    }

    pub fn set_on_environment_update<F>(&mut self, callback: F)
    where
        F: FnMut(&str, &str) + Send + 'static,
    {
        self.on_environment_update = Some(Box::new(callback));
    }

    /// Observe every successfully written frame. [`RemoteIo`] uses this to
    /// reproduce `RemoteIO.write`'s bridge echo (`remoteIO.ts:231-242`),
    /// which in legacy applies to every base-class write because RemoteIO
    /// overrides `write` (`:465-467`).
    pub fn set_write_observer<F>(&mut self, callback: F)
    where
        F: FnMut(&Value) + Send + 'static,
    {
        self.write_observer = Some(Box::new(callback));
    }

    /// Feed an inbound block into the frame-reassembly buffer. This is the
    /// synchronous shape of writing into the `PassThrough` the base class
    /// reads (`remoteIO.ts:49`, `:98-103`): [`RemoteIo`]'s `on_data` handler
    /// appends every transport block here.
    pub fn feed_input(&mut self, chunk: &str) {
        if self.input_closed {
            return;
        }
        self.content.push_str(chunk);
    }

    /// `structuredIO.ts:199-213` - queue a user turn ahead of the next
    /// inbound frame. Works before iteration starts and mid-stream; the
    /// reader re-checks this queue between every frame (`:222-240`).
    pub fn prepend_user_message(&mut self, content: &str) {
        let message = json!({
            "type": "user",
            "session_id": "",
            "message": { "role": "user", "content": content },
            "parent_tool_use_id": Value::Null,
        });
        self.prepended_lines
            .push(format!("{}\n", ndjson_safe_stringify(&message)));
    }

    // -- NDJSON read loop ---------------------------------------------------

    /// The `structuredInput` async generator (`structuredIO.ts:215-261`),
    /// exposed one frame at a time. `Ok(None)` means the stream is exhausted.
    ///
    /// Only frames legacy's `processLine` returns are yielded: `user`,
    /// `assistant`, `system`, `control_request`, and (in replay mode)
    /// `control_response`.
    pub fn next_message(&mut self) -> Result<Option<Value>, StructuredIoError> {
        loop {
            let message = self.read_frame()?;
            if message.is_some() || self.input_closed {
                return Ok(message);
            }
        }
    }

    /// Stop after one frame, even when it was consumed internally. A waiter
    /// must check its resolution before the next potentially blocking read.
    /// Only `input_closed` distinguishes EOF from a consumed frame.
    fn read_frame(&mut self) -> Result<Option<Value>, StructuredIoError> {
        loop {
            // Once the generator has returned, legacy never re-checks
            // `prependedLines` again (`structuredIO.ts:254-260`), so a prepend
            // queued after close is dropped rather than yielded.
            if self.input_closed {
                return Ok(None);
            }
            if self.eof_pending_close {
                self.finish_close();
                return Ok(None);
            }

            if let Some(line) = self.take_complete_line() {
                return self.process_line(&line);
            }

            match self.transport.read_line() {
                Ok(Some(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    self.content.push_str(&chunk);
                }
                Ok(None) => {
                    if !self.content.is_empty() {
                        // `structuredIO.ts:248-253` - a trailing frame with no
                        // newline is still processed.
                        let line = std::mem::take(&mut self.content);
                        if let Some(message) = self.process_line(&line)? {
                            self.eof_pending_close = true;
                            return Ok(Some(message));
                        }
                    }
                    self.finish_close();
                    return Ok(None);
                }
                Err(error) => return Err(StructuredIoError::Io(error)),
            }
        }
    }

    /// Pull one complete line, applying prepends first (`structuredIO.ts:222-240`).
    fn take_complete_line(&mut self) -> Option<String> {
        if !self.prepended_lines.is_empty() {
            let joined: String = self.prepended_lines.drain(..).collect();
            self.content.insert_str(0, &joined);
        }
        let newline = self.content.find('\n')?;
        let line = self.content[..newline].to_string();
        self.content.drain(..=newline);
        Some(line)
    }

    fn finish_close(&mut self) {
        if self.input_closed {
            return;
        }
        self.input_closed = true;
        self.eof_pending_close = false;
        self.reject_all_pending(RequestFailure::StreamClosed(CLOSED_MESSAGE.to_string()));
    }

    fn reject_all_pending(&mut self, failure: RequestFailure) {
        let pending = std::mem::take(&mut self.pending);
        for request in pending {
            self.resolutions
                .insert(request.request_id, Err(failure.clone()));
        }
    }

    /// `structuredIO.ts:333-463`. Returns the frame when legacy returns one.
    fn process_line(&mut self, line: &str) -> Result<Option<Value>, StructuredIoError> {
        if line.is_empty() {
            return Ok(None); // `:336-339`
        }

        let mut message: Value = serde_json::from_str(line).map_err(|error| {
            StructuredIoError::Fatal(FatalError::ParseLine {
                line: line.to_string(),
                detail: error.to_string(),
            })
        })?;

        // `controlMessageCompat.ts` - camelCase requestId normalisation.
        normalize_control_message_keys(&mut message);

        let message_type = message
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string);

        match message_type.as_deref() {
            Some("keep_alive") => Ok(None), // `:344-347`
            Some("update_environment_variables") => {
                self.apply_environment_variables(&message, line)?;
                Ok(None)
            }
            Some("control_response") => self.handle_control_response(message),
            Some("control_request") => {
                // `if (!message.request)` - JavaScript truthiness, not just
                // null/undefined (`:442-445`).
                let has_request = message.get("request").map(js_truthy).unwrap_or(false);
                if !has_request {
                    return Err(StructuredIoError::Fatal(FatalError::MissingRequest));
                }
                Ok(Some(message)) // `:442-447`
            }
            Some("assistant" | "system") => Ok(Some(message)), // `:448-450`
            Some("user") => {
                // Legacy dereferences `message.message.role`. A missing/null
                // `message` throws (outer catch -> parse failure); a primitive
                // boxes and yields `role === undefined` instead.
                let Some(inner) = message.get("message").filter(|value| !value.is_null()) else {
                    return Err(StructuredIoError::Fatal(FatalError::ParseLine {
                        line: line.to_string(),
                        detail: "Cannot read properties of undefined (reading 'role')".to_string(),
                    }));
                };
                let role = inner
                    .get("role")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                match role.as_deref() {
                    Some("user") => Ok(Some(message)),
                    Some(other) => Err(StructuredIoError::Fatal(FatalError::ExpectedUserRole {
                        role: other.to_string(),
                    })),
                    None => Err(StructuredIoError::Fatal(FatalError::ExpectedUserRole {
                        role: "undefined".to_string(),
                    })),
                }
            }
            other => {
                // `structuredIO.ts:431-441`.
                self.debug_log.push(format!(
                    "Ignoring unknown message type: {}",
                    other.unwrap_or("undefined")
                ));
                Ok(None)
            }
        }
    }

    /// `structuredIO.ts:348-361`. Ordering note: `serde_json::Map` iterates
    /// sorted keys when the crate is built without `preserve_order`.
    fn apply_environment_variables(
        &mut self,
        message: &Value,
        line: &str,
    ) -> Result<(), StructuredIoError> {
        let Some(variables) = message.get("variables").and_then(Value::as_object) else {
            return Err(StructuredIoError::Fatal(FatalError::ParseLine {
                line: line.to_string(),
                detail: "update_environment_variables without a variables object".to_string(),
            }));
        };
        for (key, value) in variables {
            // `process.env[key] = value` coerces non-strings.
            let text = match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            self.environment_updates.push((key.clone(), text.clone()));
            self.debug_log.push(format!(
                "[structuredIO] applied update_environment_variables: {key}"
            ));
            if let Some(callback) = self.on_environment_update.as_mut() {
                callback(key, &text);
            }
        }
        Ok(())
    }

    /// `structuredIO.ts:362-430`.
    fn handle_control_response(
        &mut self,
        message: Value,
    ) -> Result<Option<Value>, StructuredIoError> {
        let response = match message.get("response") {
            // `message.response.request_id` on a missing/undefined response is
            // a TypeError in legacy, caught by the outer handler (`:457-462`).
            None | Some(Value::Null) => {
                return Err(StructuredIoError::Fatal(FatalError::ParseLine {
                    line: message.to_string(),
                    detail: "Cannot read properties of undefined (reading 'request_id')"
                        .to_string(),
                }));
            }
            // A primitive/array response is not an error in JS: property
            // access simply yields undefined, which becomes an orphan.
            Some(value) => value.clone(),
        };

        // Close lifecycle for every control_response, including orphans.
        if let Some(uuid) = message.get("uuid").and_then(Value::as_str) {
            let uuid = uuid.to_string();
            if let Some(callback) = self.on_command_lifecycle.as_mut() {
                callback(&uuid);
            }
        }

        let request_id = response
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_string);

        if let Some(request_id) = request_id.as_deref() {
            if let Some(pending) = self.take_pending(request_id) {
                self.track_resolved_tool_use_id(&pending.frame);

                let is_can_use_tool = request_subtype(&pending.frame) == Some("can_use_tool");
                if is_can_use_tool {
                    if let Some(callback) = self.on_control_request_resolved.as_mut() {
                        callback(request_id);
                    }
                }

                let subtype = response
                    .get("subtype")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if subtype == "error" {
                    let error = response
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("control_response error")
                        .to_string();
                    self.resolutions
                        .insert(request_id.to_string(), Err(RequestFailure::Rejected(error)));
                    // `:411-414` returns before the replay branch.
                    return Ok(None);
                }

                let result = response.get("response").cloned().unwrap_or(Value::Null);
                let resolution = validate_expectation(pending.expectation, &result);
                self.resolutions.insert(request_id.to_string(), resolution);

                // `:425-429` - replay only successful, correlated responses.
                if self.replay_user_messages {
                    return Ok(Some(message));
                }
                return Ok(None);
            }
        }

        // Orphan (`:374-399`): suppress a re-delivered response for a tool use
        // that the normal permission flow already resolved.
        let response_payload = if response.get("subtype").and_then(Value::as_str) == Some("success")
        {
            response.get("response")
        } else {
            None
        };
        let tool_use_id = response_payload
            .and_then(|payload| payload.get("toolUseID"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(tool_use_id) = tool_use_id {
            if self.resolved_tool_use_ids.contains(&tool_use_id) {
                self.debug_log.push(format!(
                    "Ignoring duplicate control_response for already-resolved toolUseID={tool_use_id} request_id={}",
                    request_id.as_deref().unwrap_or("undefined")
                ));
                return Ok(None);
            }
        }
        if let Some(callback) = self.unexpected_response_callback.as_mut() {
            callback(&message);
        }
        Ok(None)
    }

    fn take_pending(&mut self, request_id: &str) -> Option<PendingRequest> {
        let index = self
            .pending
            .iter()
            .position(|pending| pending.request_id == request_id)?;
        Some(self.pending.remove(index))
    }

    /// `structuredIO.ts:176-187`.
    fn track_resolved_tool_use_id(&mut self, frame: &Value) {
        if request_subtype(frame) != Some("can_use_tool") {
            return;
        }
        if let Some(tool_use_id) = frame
            .get("request")
            .and_then(|request| request.get("tool_use_id"))
            .and_then(Value::as_str)
        {
            self.resolved_tool_use_ids.insert(tool_use_id);
        }
    }

    // -- Writers ------------------------------------------------------------

    /// `structuredIO.ts:465-467`. The observer runs only after a successful
    /// transport write, matching `RemoteIO.write`'s `await ... ; echo` order
    /// (`remoteIO.ts:231-242`).
    pub fn write(&mut self, message: &Value) -> io::Result<()> {
        let line = ndjson_safe_stringify(message);
        self.transport.write_line(&line)?;
        if let Some(observer) = self.write_observer.as_mut() {
            observer(message);
        }
        Ok(())
    }

    /// General `control_response` writer, matching `print.ts`'s
    /// `output.enqueue({type:'control_response', response})`.
    pub fn send_control_response(&mut self, response: Value) -> io::Result<()> {
        self.write(&json!({
            "type": "control_response",
            "response": response,
        }))
    }

    /// `print.ts:2736-2749`.
    pub fn send_control_response_success(
        &mut self,
        request_id: &str,
        body: Option<Value>,
    ) -> io::Result<()> {
        let mut response = Map::new();
        response.insert("subtype".to_string(), json!("success"));
        response.insert("request_id".to_string(), json!(request_id));
        if let Some(body) = body {
            response.insert("response".to_string(), body);
        }
        self.send_control_response(Value::Object(response))
    }

    /// `print.ts:2750-2761`.
    pub fn send_control_response_error(&mut self, request_id: &str, error: &str) -> io::Result<()> {
        self.send_control_response(json!({
            "subtype": "error",
            "request_id": request_id,
            "error": error,
        }))
    }

    /// Reject an inbound request, preserving its original request id. Callers
    /// use this when a [`ControlRoute::Forwarded`] request has no consumer.
    pub fn send_control_response_error_for_request(
        &mut self,
        message: &Value,
        error: &str,
    ) -> io::Result<()> {
        self.write_control_error(message.get("request_id"), error)
    }

    /// `replBridge.ts:1779-1791` - write a `control_request` and register its
    /// pending slot. Returns the request id (generated when `None`).
    ///
    /// Ordering: legacy enqueues, fires `onControlRequestSent`, then installs
    /// the promise; the sync seam registers first so no response can race the
    /// registration, then writes, then fires the callback. A write failure
    /// removes the slot (`sendRequest`'s `finally`, `:525-530`).
    pub fn send_control_request(
        &mut self,
        request: Value,
        expectation: Expectation,
        request_id: Option<&str>,
    ) -> Result<String, RequestError> {
        if self.input_closed {
            return Err(RequestError::StreamClosed); // `:480-482`
        }
        let request_id = match request_id {
            Some(id) => id.to_string(),
            None => random_uuid_v4().map_err(RequestError::Generation)?,
        };
        let frame = json!({
            "type": "control_request",
            "request_id": request_id,
            "request": request,
        });

        self.pending.push(PendingRequest {
            request_id: request_id.clone(),
            frame: frame.clone(),
            expectation,
        });

        if let Err(error) = self.write(&frame) {
            self.take_pending(&request_id);
            return Err(RequestError::Write(error.to_string()));
        }

        if request_subtype(&frame) == Some("can_use_tool") {
            if let Some(callback) = self.on_control_request_sent.as_mut() {
                callback(&frame);
            }
        }
        Ok(request_id)
    }

    /// `replBridge.ts:1803-1819` - one `control_cancel_request` frame.
    pub fn send_control_cancel_request(&mut self, request_id: &str) -> io::Result<()> {
        // `structuredIO.ts:291-294` / `:491-494`: this module's cancel frame
        // carries no session_id (the bridge wrapper stamps that later).
        self.write(&json!({
            "type": "control_cancel_request",
            "request_id": request_id,
        }))
    }

    /// The `aborted` handler from `structuredIO.ts:490-504`, made explicit.
    /// Settles the pending request with [`RequestFailure::Aborted`] and marks
    /// its tool use resolved so a late host response is suppressed.
    pub fn cancel_request(&mut self, request_id: &str) -> io::Result<()> {
        let pending = self.take_pending(request_id);
        if let Some(pending) = &pending {
            self.track_resolved_tool_use_id(&pending.frame);
        }
        let write_result = self.send_control_cancel_request(request_id);
        if pending.is_some() {
            self.resolutions
                .insert(request_id.to_string(), Err(RequestFailure::Aborted));
        }
        write_result
    }

    /// `structuredIO.ts:283-309` - bridge injection of a permission response.
    /// Writes the cancel frame so the SDK consumer's `canUseTool` aborts.
    pub fn inject_control_response(&mut self, response: &Value) -> io::Result<()> {
        let Some(request_id) = response
            .get("response")
            .and_then(|inner| inner.get("request_id"))
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(());
        };
        let Some(pending) = self.take_pending(&request_id) else {
            return Ok(());
        };
        self.track_resolved_tool_use_id(&pending.frame);
        let write_result = self.send_control_cancel_request(&request_id);

        let inner = response.get("response").cloned().unwrap_or(Value::Null);
        if inner.get("subtype").and_then(Value::as_str) == Some("error") {
            let error = inner
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("control_response error")
                .to_string();
            self.resolutions
                .insert(request_id, Err(RequestFailure::Rejected(error)));
        } else {
            let result = inner.get("response").cloned().unwrap_or(Value::Null);
            let resolution = validate_expectation(pending.expectation, &result);
            self.resolutions.insert(request_id, resolution);
        }
        write_result
    }

    // -- Awaiting -----------------------------------------------------------

    /// Consume this request's resolution, leaving out-of-order answers for
    /// their own waiters and yielded frames for [`StructuredIo::take_deferred`].
    pub fn pump_until_resolved(&mut self, request_id: &str) -> RequestResolution {
        self.pump_with_shutdown(request_id, || {
            crate::lifecycle::requested_reason().is_some()
        })
    }

    fn pump_with_shutdown(
        &mut self,
        request_id: &str,
        mut shutdown_requested: impl FnMut() -> bool,
    ) -> RequestResolution {
        loop {
            if let Some(resolution) = self.take_resolution(request_id) {
                return resolution;
            }
            if self.input_closed {
                return Err(RequestFailure::StreamClosed(CLOSED_MESSAGE.to_string()));
            }
            // The CLI's outer shutdown check cannot run during this wait.
            if self.end_session_requested || shutdown_requested() {
                break;
            }
            match self.read_frame() {
                Ok(Some(message)) => {
                    let stop = message.get("type").and_then(Value::as_str)
                        == Some("control_request")
                        && matches!(request_subtype(&message), Some("interrupt" | "end_session"));
                    self.deferred.push_back(message);
                    if stop {
                        // The host may wait for the interrupt acknowledgement
                        // instead of answering the outstanding request. Leave
                        // the frame for the caller's normal dispatch path.
                        break;
                    }
                }
                Ok(None) => {}
                Err(StructuredIoError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(error) => {
                    self.take_pending(request_id);
                    return Err(RequestFailure::Protocol(error.to_string()));
                }
            }
        }
        // Local cancellation still wins if the host has already disconnected.
        let _ = self.cancel_request(request_id);
        self.take_resolution(request_id)
            .unwrap_or(Err(RequestFailure::Aborted))
    }

    // -- Permission plumbing ------------------------------------------------

    /// `structuredIO.ts:590-606`: build and send a `can_use_tool` request.
    /// `onPermissionPrompt` fires before the request is written, exactly as in
    /// legacy (`:587-589`).
    pub fn send_can_use_tool_request(
        &mut self,
        request: &CanUseToolRequest,
        request_id: Option<&str>,
    ) -> Result<String, RequestError> {
        // Legacy generates the id and fires `onPermissionPrompt` before
        // `sendRequest`'s closed-stream check (`:586-589` then `:480-482`).
        let request_id = match request_id {
            Some(id) => id.to_string(),
            None => random_uuid_v4().map_err(RequestError::Generation)?,
        };
        if let Some(callback) = self.on_permission_prompt.as_mut() {
            let details = build_requires_action_details(request, &request_id);
            callback(&details);
        }

        let mut payload = Map::new();
        payload.insert("subtype".to_string(), json!("can_use_tool"));
        payload.insert("tool_name".to_string(), json!(request.tool_name));
        payload.insert("input".to_string(), request.input.clone());
        if let Some(suggestions) = &request.permission_suggestions {
            payload.insert("permission_suggestions".to_string(), json!(suggestions));
        }
        if let Some(path) = &request.blocked_path {
            payload.insert("blocked_path".to_string(), json!(path));
        }
        if let Some(reason) = &request.decision_reason {
            payload.insert("decision_reason".to_string(), json!(reason));
        }
        payload.insert("tool_use_id".to_string(), json!(request.tool_use_id));
        if let Some(agent_id) = &request.agent_id {
            payload.insert("agent_id".to_string(), json!(agent_id));
        }

        self.send_control_request(
            Value::Object(payload),
            Expectation::Permission,
            Some(&request_id),
        )
    }

    /// Send a `can_use_tool` request and wait for the answer. The
    /// hook-vs-prompt race (`structuredIO.ts:561-657`) stays caller-side.
    pub fn request_can_use_tool(
        &mut self,
        request: &CanUseToolRequest,
        request_id: Option<&str>,
    ) -> Result<PermissionPromptResult, RequestFailure> {
        let request_id = self
            .send_can_use_tool_request(request, request_id)
            .map_err(send_failure)?;
        let value = self.pump_until_resolved(&request_id)?;
        parse_permission_prompt_result(&value).map_err(RequestFailure::InvalidResponse)
    }

    /// `structuredIO.ts:263-267`.
    pub fn get_pending_permission_requests(&self) -> Vec<Value> {
        self.pending
            .iter()
            .filter(|pending| request_subtype(&pending.frame) == Some("can_use_tool"))
            .map(|pending| pending.frame.clone())
            .collect()
    }

    // -- Request helpers ----------------------------------------------------

    /// `structuredIO.ts:661-689`. Failures return `{}`, as legacy's catch does.
    pub fn call_hook_callback(
        &mut self,
        callback_id: &str,
        input: Value,
        tool_use_id: Option<&str>,
        request_id: Option<&str>,
    ) -> Value {
        let mut payload = Map::new();
        payload.insert("subtype".to_string(), json!("hook_callback"));
        payload.insert("callback_id".to_string(), json!(callback_id));
        payload.insert("input".to_string(), input);
        if let Some(tool_use_id) = tool_use_id.filter(|id| !id.is_empty()) {
            payload.insert("tool_use_id".to_string(), json!(tool_use_id));
        }

        match self.send_control_request(Value::Object(payload), Expectation::HookOutput, request_id)
        {
            Err(_) => json!({}),
            Ok(request_id) => match self.pump_until_resolved(&request_id) {
                Ok(value) => value,
                Err(_) => json!({}),
            },
        }
    }

    /// `structuredIO.ts:694-721`. Any failure becomes `{action:'cancel'}`.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_elicitation(
        &mut self,
        server_name: &str,
        message: &str,
        requested_schema: Option<Value>,
        mode: Option<&str>,
        url: Option<&str>,
        elicitation_id: Option<&str>,
    ) -> Value {
        let mut payload = Map::new();
        payload.insert("subtype".to_string(), json!("elicitation"));
        payload.insert("mcp_server_name".to_string(), json!(server_name));
        payload.insert("message".to_string(), json!(message));
        if let Some(mode) = mode {
            payload.insert("mode".to_string(), json!(mode));
        }
        if let Some(url) = url {
            payload.insert("url".to_string(), json!(url));
        }
        if let Some(elicitation_id) = elicitation_id {
            payload.insert("elicitation_id".to_string(), json!(elicitation_id));
        }
        if let Some(schema) = requested_schema {
            payload.insert("requested_schema".to_string(), schema);
        }

        match self.send_control_request(Value::Object(payload), Expectation::Elicitation, None) {
            Err(_) => json!({ "action": "cancel" }),
            Ok(request_id) => match self.pump_until_resolved(&request_id) {
                Ok(value) => value,
                Err(_) => json!({ "action": "cancel" }),
            },
        }
    }

    /// `structuredIO.ts:731-753`. Any failure denies the connection.
    pub fn request_sandbox_network_access(&mut self, host: &str, request_id: Option<&str>) -> bool {
        let tool_use_id = match random_uuid_v4() {
            Ok(id) => id,
            Err(_) => return false,
        };
        let payload = json!({
            "subtype": "can_use_tool",
            "tool_name": SANDBOX_NETWORK_ACCESS_TOOL_NAME,
            "input": { "host": host },
            "tool_use_id": tool_use_id,
            "description": format!("Allow network connection to {host}?"),
        });
        let request_id =
            match self.send_control_request(payload, Expectation::Permission, request_id) {
                Ok(id) => id,
                Err(_) => return false,
            };
        match self.pump_until_resolved(&request_id) {
            Ok(value) => matches!(
                parse_permission_prompt_result(&value),
                Ok(PermissionPromptResult::Allow { .. })
            ),
            Err(_) => false,
        }
    }

    /// `structuredIO.ts:758-773`.
    pub fn send_mcp_message(
        &mut self,
        server_name: &str,
        message: Value,
    ) -> Result<Value, RequestFailure> {
        let payload = json!({
            "subtype": "mcp_message",
            "server_name": server_name,
            "message": message,
        });
        let request_id = self
            .send_control_request(payload, Expectation::McpMessage, None)
            .map_err(send_failure)?;
        let value = self.pump_until_resolved(&request_id)?;
        value
            .get("mcp_response")
            .cloned()
            .ok_or_else(|| RequestFailure::InvalidResponse("missing mcp_response".to_string()))
    }

    // -- Control dispatch ---------------------------------------------------

    /// Answer the subtypes this module owns and classify the rest. Legacy's
    /// per-type chain is `print.ts:2830-4029`; the unknown fallback is
    /// `print.ts:4022-4029`.
    pub fn dispatch_control_request(
        &mut self,
        message: &Value,
    ) -> Result<ControlRoute, StructuredIoError> {
        let Some(request) = message.get("request").filter(|value| !value.is_null()) else {
            return Err(StructuredIoError::Fatal(FatalError::MissingRequest));
        };
        let subtype = request
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let request_id = message.get("request_id");

        match control_disposition(&subtype) {
            ControlDisposition::Interrupt => {
                self.interrupted = true;
                if let Some(callback) = self.on_interrupt.as_mut() {
                    callback();
                }
                self.write_control_success(request_id, None)?;
                Ok(ControlRoute::Handled("interrupt"))
            }
            ControlDisposition::EndSession => {
                self.end_session_requested = true;
                self.write_control_success(request_id, None)?;
                Ok(ControlRoute::Handled("end_session"))
            }
            ControlDisposition::Initialize => {
                let outcome = match self.on_initialize.as_mut() {
                    Some(callback) => callback(request),
                    None => None,
                };
                match outcome {
                    Some(Err(error)) => self.write_control_error(request_id, &error)?,
                    Some(Ok(body)) => self.write_control_success(request_id, Some(body))?,
                    None => self.write_control_success(request_id, Some(json!({})))?,
                }
                Ok(ControlRoute::Handled("initialize"))
            }
            ControlDisposition::Consumer(name) => Ok(ControlRoute::Forwarded(name)),
            ControlDisposition::Unknown => {
                self.write_control_error(
                    request_id,
                    &format!("Unsupported control request subtype: {subtype}"),
                )?;
                Ok(ControlRoute::Unsupported)
            }
        }
    }

    fn write_control_success(
        &mut self,
        request_id: Option<&Value>,
        body: Option<Value>,
    ) -> io::Result<()> {
        let mut response = Map::new();
        response.insert("subtype".to_string(), json!("success"));
        if let Some(request_id) = request_id {
            response.insert("request_id".to_string(), request_id.clone());
        }
        if let Some(body) = body {
            response.insert("response".to_string(), body);
        }
        self.send_control_response(Value::Object(response))
    }

    fn write_control_error(&mut self, request_id: Option<&Value>, error: &str) -> io::Result<()> {
        let mut response = Map::new();
        response.insert("subtype".to_string(), json!("error"));
        if let Some(request_id) = request_id {
            response.insert("request_id".to_string(), request_id.clone());
        }
        response.insert("error".to_string(), json!(error));
        self.send_control_response(Value::Object(response))
    }

    // -- Lifecycle ----------------------------------------------------------

    /// Explicit shutdown. Legacy only closes through stream end, so EOF and an
    /// explicit close share the same pending-request rejection.
    pub fn close(&mut self) -> io::Result<()> {
        let result = self.transport.close();
        self.finish_close();
        result
    }
}

/// `sendRequest` and the dispatch table both read `request.subtype`.
fn request_subtype(frame: &Value) -> Option<&str> {
    frame
        .get("request")
        .and_then(|request| request.get("subtype"))
        .and_then(Value::as_str)
}

/// JavaScript truthiness, for the `if (!message.request)` guard at
/// `structuredIO.ts:443`. `NaN` cannot be represented in JSON, so the number
/// arm only has to exclude zero.
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|value| value != 0.0).unwrap_or(true),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `structuredIO.ts:465-466` / `ndjsonSafeStringify.ts`.
///
/// `JSON.stringify` emits U+2028/U+2029 raw; a receiver that treats them as
/// line terminators (ECMA-262 §11.3) cuts the NDJSON frame in half. The
/// escaped spelling parses to the same string and can never be split.
pub fn ndjson_safe_stringify(value: &Value) -> String {
    let serialized = crate::json::stringify_js(value);
    serialized
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

// ---------------------------------------------------------------------------
// RemoteIO (`src/cli/remoteIO.ts`)
// ---------------------------------------------------------------------------

/// `new URL(streamUrl)` (`remoteIO.ts:52`) - the subset of WHATWG URL the
/// transport selection reads: scheme, host, port, path, query, fragment.
///
/// Kept local instead of pulling in the `url` crate because the only
/// operations RemoteIO performs are `protocol` swaps and `pathname`
/// replacement (`src/cli/transports/transportUtils.ts:29-40`), both of which
/// work on the raw spelling. Schemes and hosts are lowercased and a malformed
/// authority/port is an [`RemoteIoError::InvalidUrl`], like the `URL`
/// constructor's `TypeError`.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteUrl {
    scheme: String,
    host: String,
    port: Option<u16>,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
}

impl fmt::Debug for RemoteUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Query strings and fragments are where session ingress URLs carry
        // bearer capabilities. Lookups (`query()`, `href()`) must retain them
        // for the transport, but diagnostics never need the secret.
        f.debug_struct("RemoteUrl")
            .field("scheme", &self.scheme)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("path", &self.path)
            .finish()
    }
}

/// Reduce a URL to the part that is safe to echo in a user-facing error.
///
/// Session ingress URLs may carry a token in the query, a fragment, or
/// `user:password@` authority. A malformed URL cannot be parsed structurally,
/// so strip the query/fragment textually and remove any authority user-info
/// before returning it. The original spelling is never echoed.
fn redact_url_for_error(raw: &str) -> String {
    let without_query = raw.split(['?', '#']).next().unwrap_or_default();
    let Some((scheme, rest)) = without_query.split_once("://") else {
        return if without_query.is_empty() {
            "<redacted-url>".to_owned()
        } else {
            without_query.to_owned()
        };
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{}", &rest[authority_end..])
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl RemoteUrl {
    pub fn parse(raw: &str) -> Result<Self, RemoteIoError> {
        let invalid = || RemoteIoError::InvalidUrl(redact_url_for_error(raw));
        let (scheme, rest) = raw.split_once("://").ok_or_else(invalid)?;
        if scheme.is_empty() {
            return Err(invalid());
        }
        let scheme = scheme.to_ascii_lowercase();
        let (rest, fragment) = match rest.split_once('#') {
            Some((head, fragment)) => (head, Some(fragment.to_string())),
            None => (rest, None),
        };
        let (rest, query) = match rest.split_once('?') {
            Some((head, query)) => (head, Some(query.to_string())),
            None => (rest, None),
        };
        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], rest[index..].to_string()),
            None => (rest, String::new()),
        };
        // WHATWG ignores credentials in the authority for these operations.
        let authority = authority
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(authority);
        if authority.is_empty() {
            return Err(invalid());
        }
        let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
            let (host, tail) = rest.split_once(']').ok_or_else(invalid)?;
            let port = match tail.strip_prefix(':') {
                Some(port) => Some(port.parse::<u16>().map_err(|_| invalid())?),
                None if tail.is_empty() => None,
                None => return Err(invalid()),
            };
            (format!("[{host}]"), port)
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) => (
                    host.to_string(),
                    Some(port.parse::<u16>().map_err(|_| invalid())?),
                ),
                None => (authority.to_string(), None),
            }
        };
        if host.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            scheme,
            host: host.to_ascii_lowercase(),
            port,
            path,
            query,
            fragment,
        })
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }

    /// The serialized URL. `URL.href` also normalizes an empty path to `/`
    /// for special schemes; the raw spelling is enough for transport
    /// selection and is what the adapters receive.
    pub fn href(&self) -> String {
        let mut out = format!("{}://{}", self.scheme, self.host);
        if let Some(port) = self.port {
            out.push(':');
            out.push_str(&port.to_string());
        }
        out.push_str(&self.path);
        if let Some(query) = &self.query {
            out.push('?');
            out.push_str(query);
        }
        if let Some(fragment) = &self.fragment {
            out.push('#');
            out.push_str(fragment);
        }
        out
    }

    /// `transportUtils.ts:29-40` - SSE reads come from
    /// `<session-url>/worker/events/stream` over http(s), so `ws`/`wss` are
    /// rewritten and a trailing slash is trimmed before the suffix is
    /// appended.
    pub fn sse_stream_url(&self) -> Self {
        let mut url = self.clone();
        match url.scheme.as_str() {
            "wss" => url.scheme = "https".to_string(),
            "ws" => url.scheme = "http".to_string(),
            _ => {}
        }
        let trimmed = url.path.trim_end_matches('/');
        url.path = format!("{trimmed}/worker/events/stream");
        url
    }
}

/// The process environment RemoteIO reads (`remoteIO.ts:55-97`). A trait
/// rather than `std::env` calls because the crate has no process-global env
/// seam and because tests must inject tokens, flags and refreshable values.
pub trait RemoteIoEnvironment: Send + Sync {
    /// `getSessionIngressAuthToken()` (`utils/sessionIngressAuth.ts:74-84`).
    fn session_ingress_token(&self) -> Option<String> {
        None
    }
    /// `CLAUDE_CODE_ENVIRONMENT_RUNNER_VERSION` (`remoteIO.ts:66`).
    fn environment_runner_version(&self) -> Option<String> {
        None
    }
    /// `CLAUDE_CODE_ENVIRONMENT_KIND === 'bridge'` (`remoteIO.ts:96`).
    fn environment_kind_is_bridge(&self) -> bool {
        false
    }
    /// `isDebugMode()` (`remoteIO.ts:97`).
    fn debug_mode(&self) -> bool {
        false
    }
    /// `CLAUDE_CODE_USE_CCR_V2` (`remoteIO.ts:116`).
    fn use_ccr_v2(&self) -> bool {
        false
    }
    /// `CLAUDE_CODE_POST_FOR_SESSION_INGRESS_V2` (`transportUtils.ts:45`).
    fn post_for_session_ingress_v2(&self) -> bool {
        false
    }
}

/// Plain-data [`RemoteIoEnvironment`], for callers and tests that already
/// resolved the process environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct StaticRemoteIoEnvironment {
    pub session_ingress_token: Option<String>,
    pub environment_runner_version: Option<String>,
    pub environment_kind_is_bridge: bool,
    pub debug_mode: bool,
    pub use_ccr_v2: bool,
    pub post_for_session_ingress_v2: bool,
}

impl RemoteIoEnvironment for StaticRemoteIoEnvironment {
    fn session_ingress_token(&self) -> Option<String> {
        self.session_ingress_token.clone()
    }
    fn environment_runner_version(&self) -> Option<String> {
        self.environment_runner_version.clone()
    }
    fn environment_kind_is_bridge(&self) -> bool {
        self.environment_kind_is_bridge
    }
    fn debug_mode(&self) -> bool {
        self.debug_mode
    }
    fn use_ccr_v2(&self) -> bool {
        self.use_ccr_v2
    }
    fn post_for_session_ingress_v2(&self) -> bool {
        self.post_for_session_ingress_v2
    }
}

/// `getTransportForUrl`'s three outcomes (`transportUtils.ts:23-52`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    /// SSE reads + HTTP POST writes (CCR v2).
    Sse,
    /// WebSocket reads + HTTP POST writes.
    Hybrid,
    /// WebSocket reads + WebSocket writes (the default).
    WebSocket,
}

/// Pure result of transport selection: everything a factory needs to build
/// the concrete transport, plus the live header refresher
/// (`remoteIO.ts:71-93`).
pub struct TransportSelection {
    kind: TransportKind,
    url: RemoteUrl,
    headers: Vec<(String, String)>,
    session_id: Option<String>,
    env: Arc<dyn RemoteIoEnvironment>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TransportSelection {
    pub fn kind(&self) -> TransportKind {
        self.kind
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn url(&self) -> &RemoteUrl {
        &self.url
    }

    pub fn href(&self) -> String {
        self.url.href()
    }

    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// Case-insensitive header lookup, like a `Record<string,string>` in JS
    /// (HTTP header names are case-insensitive; the transport stores the
    /// spelling legacy used).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// `refreshHeaders` (`remoteIO.ts:74-85`): re-read the token and runner
    /// version. Adapters call this on every reconnection.
    pub fn refresh_headers(&self) -> Vec<(String, String)> {
        build_remote_headers(self.env.as_ref())
    }

    /// A live header source for transport adapters.
    ///
    /// [`Self::headers`] is the construction-time snapshot; this closure calls
    /// [`Self::refresh_headers`] on every invocation, so a rotated session
    /// token is visible to an in-process reconnect (the 4003 retry path in
    /// `remote_transport.rs`). It replaces the snapshot-as-refresher adapter
    /// wiring that only ever replayed the construction-time headers.
    pub fn refresh_source(&self) -> Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync> {
        let env = Arc::clone(&self.env);
        Arc::new(move || build_remote_headers(env.as_ref()))
    }
}

impl fmt::Debug for TransportSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportSelection")
            .field("kind", &self.kind)
            .field("url", &self.url)
            .field(
                "header_names",
                &self.headers.iter().map(|(k, _)| k).collect::<Vec<_>>(),
            )
            .field("session_id", &self.session_id)
            .finish()
    }
}

/// JS truthiness for `if (sessionToken)` / `if (erVersion)` - the empty
/// string is falsy, so an empty token/version contributes no header.
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}

/// Build the initial headers (`remoteIO.ts:54-69`) and the refreshed set
/// (`:74-85`) from the same source.
pub fn build_remote_headers(env: &dyn RemoteIoEnvironment) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if let Some(token) = non_empty(env.session_ingress_token()) {
        headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    }
    if let Some(version) = non_empty(env.environment_runner_version()) {
        headers.push(("x-environment-runner-version".to_string(), version));
    }
    headers
}

/// `getTransportForUrl` (`transportUtils.ts:23-52`), pure half.
///
/// Priority: CCR v2 → SSE (regardless of the URL's scheme, as long as it
/// parses), then `ws`/`wss` → Hybrid under the POST flag or WebSocket by
/// default. A non-websocket URL without CCR v2 is an error carrying the
/// spelling legacy prints (`Unsupported protocol: https:`).
pub fn select_transport(
    url: &RemoteUrl,
    env: Arc<dyn RemoteIoEnvironment>,
    session_id: Option<String>,
) -> Result<TransportSelection, RemoteIoError> {
    let headers = build_remote_headers(env.as_ref());
    if env.use_ccr_v2() {
        return Ok(TransportSelection {
            kind: TransportKind::Sse,
            url: url.sse_stream_url(),
            headers,
            session_id,
            env,
        });
    }
    let kind = match url.scheme() {
        "ws" | "wss" => {
            if env.post_for_session_ingress_v2() {
                TransportKind::Hybrid
            } else {
                TransportKind::WebSocket
            }
        }
        other => {
            return Err(RemoteIoError::UnsupportedProtocol(format!("{other}:")));
        }
    };
    Ok(TransportSelection {
        kind,
        url: url.clone(),
        headers,
        session_id,
        env,
    })
}

/// The transport surface `remoteIO.ts:88-172` consumes on top of the byte
/// pipe. See the module header for the adapter guarantees.
///
/// The callbacks are `Send`: the bridge v2 adapter owns its SSE transport and
/// pumps `read_line` from a background thread, so the handlers it installs
/// must be able to move there. `RemoteIO`'s own handlers satisfy this (their
/// queues are `Arc<Mutex<_>>`).
pub trait RemoteTransport: IoTransport {
    /// `transport.setOnData` (`remoteIO.ts:98`).
    fn set_on_data(&mut self, handler: Box<dyn FnMut(&str) + Send>);
    /// `transport.setOnClose` (`remoteIO.ts:106`).
    fn set_on_close(&mut self, handler: Box<dyn FnMut() + Send>);
    /// `transport.connect()` (`remoteIO.ts:172`); fire-and-forget in legacy.
    fn connect(&mut self) -> io::Result<()>;
}

/// `CCRInitFailReason` (`ccrClient.ts:50-52`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcrInitError {
    pub reason: String,
}

impl CcrInitError {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    /// `CCRInitError`'s message (`ccrClient.ts:56`).
    pub fn message(&self) -> String {
        format!("CCRClient init failed: {}", self.reason)
    }
}

impl fmt::Display for CcrInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for CcrInitError {}

/// `{ isCompaction?, agentId? }` for `writeInternalEvent`
/// (`ccrClient.ts:793-806`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct InternalEventOptions {
    pub is_compaction: bool,
    pub agent_id: Option<String>,
}

/// `'received' | 'processing' | 'processed'` (`ccrClient.ts:964-969`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum DeliveryStatus {
    Received,
    Processing,
    Processed,
}

impl DeliveryStatus {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryStatus::Received => "received",
            DeliveryStatus::Processing => "processing",
            DeliveryStatus::Processed => "processed",
        }
    }
}

/// The CCR v2 contract RemoteIO registers against (`ccrClient.ts:262-998`).
/// The concrete client (heartbeats, epoch handling, uploaders) is a seam; see
/// the module header for what an adapter must guarantee.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait CcrClient: Send {
    /// `initialize(epoch?)` (`ccrClient.ts:459-521`); the value is the
    /// restored external metadata or `None`.
    fn initialize(&mut self) -> Result<Option<Value>, CcrInitError>;
    /// `writeEvent` (`ccrClient.ts:735-750`).
    fn write_event(&mut self, message: &Value) -> Result<(), String>;
    /// `writeInternalEvent` (`ccrClient.ts:793-814`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn write_internal_event(
        &mut self,
        event_type: &str,
        payload: Value,
        options: InternalEventOptions,
    ) -> Result<(), String>;
    /// `flushInternalEvents` (`ccrClient.ts:820-823`).
    fn flush_internal_events(&mut self) -> Result<(), String>;
    /// `internalEventsPending` (`ccrClient.ts:977-979`).
    fn internal_events_pending(&self) -> usize;
    /// `readInternalEvents` (`ccrClient.ts:842-849`); `None` on failure.
    fn read_internal_events(&mut self) -> Result<Option<Vec<Value>>, String>;
    /// `readSubagentInternalEvents` (`ccrClient.ts:852-861`); `None` on failure.
    fn read_subagent_internal_events(&mut self) -> Result<Option<Vec<Value>>, String>;
    /// `reportDelivery` (`ccrClient.ts:964-970`), enqueue-only.
    fn report_delivery(&mut self, event_id: &str, status: DeliveryStatus);
    /// `reportState` (`ccrClient.ts:645-660`), enqueue-only.
    fn report_state(&mut self, state: SessionState, details: Option<&RequiresActionDetails>);
    /// `reportMetadata` (`ccrClient.ts:661-663`), enqueue-only.
    fn report_metadata(&mut self, metadata: &Value);
    /// `close` (`ccrClient.ts:982-998`), idempotent.
    fn close(&mut self);
}

/// `getTransportForUrl`'s impure half plus `new CCRClient(...)`. The adapter
/// owns the concrete transport types (`SSETransport`, `WebSocketTransport`,
/// `HybridTransport`) and the CCR client; none of them are ported here.
pub trait RemoteTransportFactory {
    type Transport: RemoteTransport;

    /// Construct the transport selected by [`select_transport`].
    fn create_transport(
        &mut self,
        selection: &TransportSelection,
    ) -> Result<Self::Transport, RemoteIoError>;

    /// Construct the CCR client over the SSE transport. Called only when
    /// `CLAUDE_CODE_USE_CCR_V2` is on; the default factory refuses, which
    /// surfaces a missing adapter instead of silently dropping events.
    fn create_ccr(
        &mut self,
        selection: &TransportSelection,
        transport: &Self::Transport,
    ) -> Result<Box<dyn CcrClient>, RemoteIoError> {
        let _ = (selection, transport);
        Err(RemoteIoError::Ccr(
            "factory does not provide a CCR client".to_string(),
        ))
    }
}

/// RemoteIO's construction failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteIoError {
    /// `new URL(...)` rejected the input (`remoteIO.ts:52`). The payload is
    /// already redacted: no query, fragment, or authority user-info survives.
    InvalidUrl(String),
    /// `Unsupported protocol: <scheme>:` (`transportUtils.ts:50`).
    UnsupportedProtocol(String),
    /// The `instanceof SSETransport` invariant (`remoteIO.ts:121-125`).
    CcrRequiresSse { kind: TransportKind },
    /// The factory failed to build the transport.
    Transport(String),
    /// The factory failed to build the CCR client.
    Ccr(String),
}

impl fmt::Display for RemoteIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RemoteIoError::InvalidUrl(raw) => write!(f, "Invalid URL: {raw}"),
            RemoteIoError::UnsupportedProtocol(protocol) => {
                write!(f, "Unsupported protocol: {protocol}")
            }
            RemoteIoError::CcrRequiresSse { kind } => write!(
                f,
                "CCR v2 requires SSETransport; check getTransportForUrl (got {kind:?})"
            ),
            RemoteIoError::Transport(detail) => {
                write!(f, "transport construction failed: {detail}")
            }
            RemoteIoError::Ccr(detail) => write!(f, "CCR client construction failed: {detail}"),
        }
    }
}

impl std::error::Error for RemoteIoError {}

/// One `logForDiagnosticsNoPII` record (`remoteIO.ts:130-132`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteIoDiagnostic {
    pub level: &'static str,
    pub event: &'static str,
    pub reason: Option<String>,
}

/// One `gracefulShutdown(code, reason)` request (`remoteIO.ts:136`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownRequest {
    pub code: i32,
    pub reason: &'static str,
}

/// Cleanup registrations in `registerCleanup` order (`remoteIO.ts:138`,
/// `:199`). The caller's shutdown registry drains these through
/// [`RemoteIo::run_cleanups`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteCleanup {
    /// `async () => this.ccrClient?.close()` (`:138`).
    CcrClose,
    /// `async () => this.close()` (`:199`).
    RemoteIoClose,
}

/// Side effects the legacy constructor performs on process-global singletons
/// (debug log, diagnostics, error log, graceful shutdown, cleanup registry).
/// Recorded instead of emitted; the caller wires them to its own sinks.
#[derive(Debug, Default)]
pub struct RemoteIoEffects {
    pub debug_log: Vec<String>,
    pub error_log: Vec<String>,
    pub diagnostics: Vec<RemoteIoDiagnostic>,
    pub shutdown_requests: Vec<ShutdownRequest>,
    pub cleanups: Vec<RemoteCleanup>,
}

/// Inbound blocks pushed by the transport's `setOnData` handler, plus the
/// `inputStream.end()` flag set by `setOnClose`.
#[derive(Default)]
struct RemoteInputState {
    queue: VecDeque<String>,
    closed: bool,
}

/// The transport [`StructuredIo`] sees inside [`RemoteIo`]: writes route to the
/// CCR client when present (CCR v2 owns the wire) and to the transport
/// otherwise; reads forward. Once the input stream is ended the read returns
/// `Ok(None)`, so the base class runs its EOF path (residual frame processed,
/// pending requests rejected) exactly as `inputStream.end()` does in legacy.
pub struct RemoteRouteTransport<T: RemoteTransport> {
    transport: T,
    ccr: Option<Arc<Mutex<Box<dyn CcrClient>>>>,
    input: Arc<Mutex<RemoteInputState>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<T: RemoteTransport> RemoteRouteTransport<T> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn inner(&self) -> &T {
        &self.transport
    }

    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.transport
    }
}

impl<T: RemoteTransport> IoTransport for RemoteRouteTransport<T> {
    fn read_line(&mut self) -> io::Result<Option<String>> {
        {
            let mut input = self.input.lock().unwrap_or_else(|e| e.into_inner());
            if input.closed || !input.queue.is_empty() {
                return Ok(input.queue.pop_front());
            }
        }
        // WebSocketTransport runs on_data and possibly on_close inside
        // read_line. Release the queue lock while polling, then deliver the
        // callback blocks ahead of the same poll's WouldBlock or EOF.
        let result = self.transport.read_line();
        if matches!(result, Ok(None))
            || matches!(&result, Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        {
            let mut input = self.input.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(block) = input.queue.pop_front() {
                return Ok(Some(block));
            }
        }
        result
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        if let Some(ccr) = &self.ccr {
            // `writeEvent(message)` receives the object; re-parsing the frame
            // this module just serialized is semantically identical.
            let message: Value = serde_json::from_str(line)
                .map_err(|error| io::Error::other(format!("remote write is not JSON: {error}")))?;
            let mut guard = ccr.lock().unwrap_or_else(|poisoned| {
                // Mutex poisoned: recover last-known state to avoid cascade failure
                poisoned.into_inner()
            });
            return guard.write_event(&message).map_err(io::Error::other);
        }
        self.transport.write_line(line)
    }

    fn close(&mut self) -> io::Result<()> {
        self.transport.close()
    }
}

/// `LIFECYCLE_TO_DELIVERY` (`remoteIO.ts:155-158`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum CommandLifecycleState {
    Started,
    Completed,
}

impl CommandLifecycleState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn delivery_status(self) -> DeliveryStatus {
        match self {
            CommandLifecycleState::Started => DeliveryStatus::Processing,
            CommandLifecycleState::Completed => DeliveryStatus::Processed,
        }
    }
}

// `REMOTE_FLUSH_INTERVAL_MS` is a sessionStorage detail, not RemoteIO's.

/// Port of the `RemoteIO extends StructuredIO` class (`remoteIO.ts:35-255`).
///
/// Composition replaces inheritance: the base surface lives on
/// [`RemoteIo::structured`], while this type owns the transport wiring, the
/// CCR client, the keep-alive timer, the stdout echo and the recorded
/// process-global side effects.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RemoteIo<T: RemoteTransport> {
    structured: StructuredIo<RemoteRouteTransport<T>>,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    url: RemoteUrl,
    selection: TransportSelection,
    is_bridge: bool,
    is_debug: bool,
    ccr: Option<Arc<Mutex<Box<dyn CcrClient>>>>,
    poll_config: PollIntervalConfig,
    keepalive_interval_ms: u64,
    next_keepalive_due_ms: Option<u64>,
    inbound: Arc<Mutex<RemoteInputState>>,
    stdout: Arc<Mutex<Vec<String>>>,
    effects: RemoteIoEffects,
    closed: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<T: RemoteTransport> RemoteIo<T> {
    /// `constructor(streamUrl, initialPrompt?, replayUserMessages?)`
    /// (`remoteIO.ts:44-215`). Ordering mirrors legacy:
    ///
    /// 1. parse the URL and select the transport (`:52`, `:88-93`);
    /// 2. create the transport and register `setOnData`/`setOnClose`
    ///    (`:98-109`);
    /// 3. create the CCR client and call `initialize()` **before** connecting
    ///    (`:111-137`);
    /// 4. `transport.connect()` (`:172`);
    /// 5. register the cleanup, keep-alive and initial-prompt work
    ///    (`:174-214`).
    #[allow(clippy::too_many_arguments)]
    pub fn new<F>(
        factory: &mut F,
        stream_url: &str,
        env: Arc<dyn RemoteIoEnvironment>,
        session_id: Option<String>,
        poll_config: &PollIntervalConfig,
        initial_prompt: Option<Vec<String>>,
        replay_user_messages: bool,
    ) -> Result<Self, RemoteIoError>
    where
        F: RemoteTransportFactory<Transport = T>,
    {
        let url = RemoteUrl::parse(stream_url)?;
        let selection = select_transport(&url, Arc::clone(&env), session_id)?;
        let is_bridge = env.environment_kind_is_bridge();
        let is_debug = env.debug_mode();

        let mut transport = factory.create_transport(&selection)?;

        let inbound: Arc<Mutex<RemoteInputState>> =
            Arc::new(Mutex::new(RemoteInputState::default()));
        let stdout: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        // setOnData (`remoteIO.ts:98-103`): every inbound block goes into the
        // input stream; bridge+debug also mirrors it to stdout, adding a
        // newline when the block does not already end with one.
        {
            let inbound = Arc::clone(&inbound);
            let stdout = Arc::clone(&stdout);
            transport.set_on_data(Box::new(move |data: &str| {
                if is_bridge && is_debug {
                    let mut stdout = stdout
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if data.ends_with('\n') {
                        stdout.push(data.to_string());
                    } else {
                        stdout.push(format!("{data}\n"));
                    }
                }
                inbound
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .queue
                    .push_back(data.to_string());
            }));
        }

        // setOnClose (`remoteIO.ts:106-109`): end the input stream. The route
        // transport turns this into `Ok(None)` on the next read, which is the
        // base class's EOF path.
        {
            let inbound = Arc::clone(&inbound);
            transport.set_on_close(Box::new(move || {
                inbound
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .closed = true;
            }));
        }

        let mut effects = RemoteIoEffects::default();
        if non_empty(env.session_ingress_token()).is_none() {
            effects
                .debug_log
                .push("[remote-io] No session ingress token available".to_string());
        }

        // CCR v2 (`remoteIO.ts:111-168`). The `instanceof SSETransport` assert
        // is an invariant of `getTransportForUrl`, checked here so a future
        // decoupling fails loudly at construction.
        let ccr_setup = if env.use_ccr_v2() {
            if selection.kind() != TransportKind::Sse {
                return Err(RemoteIoError::CcrRequiresSse {
                    kind: selection.kind(),
                });
            }
            // `new CCRClient()` must run before `transport.connect()`.
            let client = factory.create_ccr(&selection, &transport)?;
            let ccr = Arc::new(Mutex::new(client));
            let restored = match ccr
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .initialize()
            {
                Ok(state) => state,
                Err(error) => {
                    // `:129-137`: diagnostic, error log, gracefulShutdown(1).
                    effects.diagnostics.push(RemoteIoDiagnostic {
                        level: "error",
                        event: "cli_worker_lifecycle_init_failed",
                        reason: Some(error.reason.clone()),
                    });
                    effects.error_log.push(format!(
                        "CCRClient initialization failed: {}",
                        error.message()
                    ));
                    effects.shutdown_requests.push(ShutdownRequest {
                        code: 1,
                        reason: "other",
                    });
                    None
                }
            };
            Some((ccr, restored))
        } else {
            None
        };

        // A synchronous rejection (e.g. URL policy) leaves the WebSocket in
        // Idle with no reader, so polling it would yield WouldBlock forever.
        if let Err(error) = transport.connect() {
            if let Some((ccr, _)) = &ccr_setup {
                ccr.lock().unwrap_or_else(|e| e.into_inner()).close();
            }
            let _ = transport.close();
            return Err(RemoteIoError::Transport(error.to_string()));
        }

        let (ccr, restored) = match ccr_setup {
            Some((ccr, restored)) => (Some(ccr), restored),
            None => (None, None),
        };
        let route = RemoteRouteTransport {
            transport,
            ccr: ccr.clone(),
            input: Arc::clone(&inbound),
        };
        let mut structured = StructuredIo::new(route, replay_user_messages);
        structured.set_restored_worker_state(restored);

        // RemoteIO.write's bridge echo (`remoteIO.ts:225-242`). In legacy the
        // override catches every base-class write, including
        // `send_control_request`; the observer reproduces that ordering: the
        // write happens first, the echo only on success.
        {
            let stdout = Arc::clone(&stdout);
            structured.set_write_observer(move |message: &Value| {
                if !is_bridge {
                    return;
                }
                let is_control_request =
                    message.get("type").and_then(Value::as_str) == Some("control_request");
                if is_control_request || is_debug {
                    stdout
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(format!("{}\n", ndjson_safe_stringify(message)));
                }
            });
        }

        let mut remote = Self {
            structured,
            url,
            selection,
            is_bridge,
            is_debug,
            ccr,
            poll_config: poll_config.clone(),
            keepalive_interval_ms: 0,
            next_keepalive_due_ms: None,
            inbound,
            stdout,
            effects,
            closed: false,
        };

        // `registerCleanup(ccr close)` (`:138`) then
        // `registerCleanup(this.close)` (`:199`), in registration order.
        if remote.ccr.is_some() {
            remote.effects.cleanups.push(RemoteCleanup::CcrClose);
        }
        remote.effects.cleanups.push(RemoteCleanup::RemoteIoClose);

        // Keep-alive (`:174-196`): bridge-only, `> 0` disables; the interval
        // comes from `getPollIntervalConfig().session_keepalive_interval_v2_ms`
        // (`bridge/pollConfig.ts`, default 120s).
        let interval = remote.poll_config.session_keepalive_interval_v2_ms;
        if remote.is_bridge && interval > 0 {
            remote.keepalive_interval_ms = interval;
            remote.next_keepalive_due_ms = Some(interval);
        }

        // Initial prompt (`:201-214`): `String(chunk).replace(/\n$/, '') + '\n'`
        // - strip one trailing newline, append exactly one. These chunks
        // bypass `setOnData` (they are written to the input stream directly),
        // so they are never echoed to stdout.
        if let Some(chunks) = initial_prompt {
            for chunk in chunks {
                remote
                    .inbound
                    .lock()
                    .unwrap()
                    .queue
                    .push_back(normalize_initial_prompt_chunk(&chunk));
            }
        }

        Ok(remote)
    }

    // -- Observability ------------------------------------------------------

    pub fn structured(&mut self) -> &mut StructuredIo<RemoteRouteTransport<T>> {
        &mut self.structured
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn structured_ref(&self) -> &StructuredIo<RemoteRouteTransport<T>> {
        &self.structured
    }

    pub fn transport(&self) -> &T {
        self.structured.transport.inner()
    }

    pub fn transport_mut(&mut self) -> &mut T {
        self.structured.transport.inner_mut()
    }

    pub fn url(&self) -> &RemoteUrl {
        &self.url
    }

    pub fn selection(&self) -> &TransportSelection {
        &self.selection
    }

    pub fn is_bridge(&self) -> bool {
        self.is_bridge
    }

    pub fn is_debug(&self) -> bool {
        self.is_debug
    }

    pub fn has_ccr_client(&self) -> bool {
        self.ccr.is_some()
    }

    pub fn poll_config(&self) -> &PollIntervalConfig {
        &self.poll_config
    }

    pub fn effects(&self) -> &RemoteIoEffects {
        &self.effects
    }

    pub fn debug_log(&self) -> &[String] {
        &self.effects.debug_log
    }

    /// Everything written to stdout (`writeToStdout`, `remoteIO.ts:101`,
    /// `:239`), in order.
    pub fn stdout_writes(&self) -> Vec<String> {
        self.stdout.lock().unwrap().clone()
    }

    pub fn cleanup_actions(&self) -> &[RemoteCleanup] {
        &self.effects.cleanups
    }

    pub fn keepalive_interval_ms(&self) -> u64 {
        self.keepalive_interval_ms
    }

    pub fn keepalive_active(&self) -> bool {
        self.next_keepalive_due_ms.is_some()
    }

    pub fn next_keepalive_due_ms(&self) -> Option<u64> {
        self.next_keepalive_due_ms
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    // -- I/O ----------------------------------------------------------------

    /// RemoteIO's `write` override (`remoteIO.ts:231-242`). The route
    /// transport sends the frame to the CCR client when present, otherwise to
    /// the transport; the echo is performed by the write observer.
    pub fn write(&mut self, message: &Value) -> io::Result<()> {
        self.structured.write(message)
    }

    /// Resume with frames parked during a round-trip, in arrival order.
    pub fn next_message(&mut self) -> Result<Option<Value>, StructuredIoError> {
        if self.closed || self.structured.end_session_requested() {
            return Ok(None);
        }
        if let Some(message) = self.structured.deferred.pop_front() {
            return Ok(Some(message));
        }
        self.structured.next_message()
    }

    /// Answer/forward one control request exactly like the base class. RemoteIO
    /// adds no subtype arm; this exists so callers holding a `RemoteIo` do not
    /// need to reach through [`RemoteIo::structured`].
    pub fn dispatch_control_request(
        &mut self,
        message: &Value,
    ) -> Result<ControlRoute, StructuredIoError> {
        self.structured.dispatch_control_request(message)
    }

    /// Answer every control request a blocking wait parked, in arrival order.
    ///
    /// [`RemoteIo::request_can_use_tool`] parks every frame that is not its own
    /// resolution in [`StructuredIo::take_deferred`]. Without this drain an
    /// `interrupt`/`end_session`/`initialize` that arrives while a permission
    /// prompt is pending is answered by nobody. `take_deferred` empties the
    /// queue, so each frame crosses [`RemoteIo::dispatch_control_request`]
    /// exactly once.
    ///
    /// `Ok(true)` means the host asked to stop: legacy aborts the turn's
    /// `abortController` for both `interrupt` and `end_session`
    /// (`src/cli/print.ts:2831-2862`), which the caller expresses with its own
    /// cancellation token.
    ///
    /// Keep prompts and replay frames for [`RemoteIo::next_message`].
    pub fn drain_deferred_control_requests(&mut self) -> Result<bool, StructuredIoError> {
        let mut stop = false;
        for frame in self.structured.take_deferred() {
            if frame.get("type").and_then(Value::as_str) != Some("control_request") {
                self.structured.deferred.push_back(frame);
                continue;
            }
            if matches!(
                self.dispatch_control_request(&frame)?,
                ControlRoute::Handled("interrupt" | "end_session")
            ) {
                stop = true;
            }
        }
        Ok(stop)
    }

    // -- Keep-alive (`remoteIO.ts:174-196`) ---------------------------------

    /// Drive the keep-alive timer with a monotonic clock in milliseconds.
    /// Returns `true` when a `keep_alive` frame was written. A write failure
    /// is logged as `[remote-io] keep_alive write failed: ...` and swallowed,
    /// matching `void this.write(...).catch(...)` (`:189-193`).
    pub fn tick(&mut self, now_ms: u64) -> bool {
        let Some(due) = self.next_keepalive_due_ms else {
            return false;
        };
        if now_ms < due {
            return false;
        }
        self.next_keepalive_due_ms = Some(due.saturating_add(self.keepalive_interval_ms));
        self.effects
            .debug_log
            .push("[remote-io] keep_alive sent".to_string());
        if let Err(error) = self.write(&json!({ "type": "keep_alive" })) {
            self.effects
                .debug_log
                .push(format!("[remote-io] keep_alive write failed: {error}"));
            return false;
        }
        true
    }

    // -- CCR overrides (`remoteIO.ts:217-223`) ------------------------------

    /// `flushInternalEvents` override: `ccrClient?.flushInternalEvents() ??
    /// Promise.resolve()`.
    pub fn flush_internal_events(&mut self) -> Result<(), String> {
        match &self.ccr {
            Some(ccr) => ccr
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .flush_internal_events(),
            None => Ok(()),
        }
    }

    /// `internalEventsPending` override: `ccrClient?.internalEventsPending ?? 0`.
    pub fn internal_events_pending(&self) -> usize {
        self.ccr
            .as_ref()
            .map(|ccr| {
                ccr.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .internal_events_pending()
            })
            .unwrap_or(0)
    }

    /// `restoredWorkerState` (`remoteIO.ts:128`): the value `initialize()`
    /// produced, or `None` when init failed (`init.catch(() => null)`).
    pub fn restored_worker_state(&self) -> Option<&Value> {
        self.structured.restored_worker_state()
    }

    /// The writer registered through `setInternalEventWriter` (`:143-145`).
    pub fn write_internal_event(
        &mut self,
        event_type: &str,
        payload: Value,
        options: InternalEventOptions,
    ) -> Result<(), String> {
        match &self.ccr {
            Some(ccr) => ccr
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .write_internal_event(event_type, payload, options),
            None => Err("no CCR client".to_string()),
        }
    }

    /// The foreground reader registered through `setInternalEventReader`
    /// (`:150-153`).
    pub fn read_internal_events(&mut self) -> Result<Option<Vec<Value>>, String> {
        match &self.ccr {
            Some(ccr) => ccr
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .read_internal_events(),
            None => Err("no CCR client".to_string()),
        }
    }

    /// The subagent reader registered through `setInternalEventReader`
    /// (`:150-153`).
    pub fn read_subagent_internal_events(&mut self) -> Result<Option<Vec<Value>>, String> {
        match &self.ccr {
            Some(ccr) => ccr
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .read_subagent_internal_events(),
            None => Err("no CCR client".to_string()),
        }
    }

    // -- Registered listeners (`remoteIO.ts:155-167`) -----------------------

    /// `setCommandLifecycleListener`: `started` → `processing`,
    /// `completed` → `processed` (`:155-161`).
    pub fn notify_command_lifecycle(&mut self, uuid: &str, state: CommandLifecycleState) {
        if let Some(ccr) = &self.ccr {
            ccr.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .report_delivery(uuid, state.delivery_status());
        }
    }

    /// `setSessionStateChangedListener`: `ccrClient?.reportState(state,
    /// details)` (`:162-164`). The listener exists only in CCR v2 mode.
    pub fn notify_session_state_changed(
        &mut self,
        state: SessionState,
        details: Option<&RequiresActionDetails>,
    ) {
        if let Some(ccr) = &self.ccr {
            ccr.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .report_state(state, details);
        }
    }

    /// `setSessionMetadataChangedListener`: `ccrClient?.reportMetadata(
    /// metadata)` (`:165-167`).
    pub fn notify_session_metadata_changed(&mut self, metadata: &Value) {
        if let Some(ccr) = &self.ccr {
            ccr.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .report_metadata(metadata);
        }
    }

    // -- Lifecycle ----------------------------------------------------------

    /// Drain the cleanup registrations in order. `CcrClose` runs before
    /// `RemoteIoClose` when CCR v2 is enabled.
    pub fn run_cleanups(&mut self) {
        let actions: Vec<RemoteCleanup> = self.effects.cleanups.drain(..).collect();
        for action in actions {
            match action {
                RemoteCleanup::CcrClose => {
                    if let Some(ccr) = &self.ccr {
                        ccr.lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .close();
                    }
                }
                RemoteCleanup::RemoteIoClose => {
                    let _ = self.close();
                }
            }
        }
    }

    /// `remoteIO.ts:244-254`: clear the keep-alive timer, close the transport,
    /// end the input stream (which rejects every pending request with
    /// [`CLOSED_MESSAGE`]). Idempotent.
    pub fn close(&mut self) -> io::Result<()> {
        self.next_keepalive_due_ms = None;
        self.keepalive_interval_ms = 0;
        self.inbound.lock().unwrap().closed = true;
        let result = self.structured.close();
        self.closed = true;
        result
    }

    // -- Permission round-trip (`structuredIO.ts:533-657`) ------------------

    /// The route transport supplies callback blocks to the same frame reader
    /// as stdio, so permission and hook requests share one wait loop.
    pub fn request_can_use_tool(
        &mut self,
        request: &CanUseToolRequest,
        request_id: Option<&str>,
    ) -> Result<PermissionPromptResult, RequestFailure> {
        self.structured.request_can_use_tool(request, request_id)
    }

    /// Preserve the base callback's empty-object fallback on failure.
    pub fn call_hook_callback(
        &mut self,
        callback_id: &str,
        input: Value,
        tool_use_id: Option<&str>,
        request_id: Option<&str>,
    ) -> Value {
        self.structured
            .call_hook_callback(callback_id, input, tool_use_id, request_id)
    }
}

impl<T: RemoteTransport> CanUseToolRoundTrip for RemoteIo<T> {
    fn request_can_use_tool(
        &mut self,
        request: &CanUseToolRequest,
        request_id: Option<&str>,
    ) -> Result<PermissionPromptResult, RequestFailure> {
        RemoteIo::request_can_use_tool(self, request, request_id)
    }
}

/// `String(chunk).replace(/\n$/, '') + '\n'` (`remoteIO.ts:211`).
fn normalize_initial_prompt_chunk(chunk: &str) -> String {
    let stripped = chunk.strip_suffix('\n').unwrap_or(chunk);
    format!("{stripped}\n")
}

// ---------------------------------------------------------------------------
// `initialize` response body (`SDKControlInitializeResponse`)
// ---------------------------------------------------------------------------

/// One `commands[]` entry of `SDKControlInitializeResponse`
/// (`SlashCommandSchema`, `src/entrypoints/sdk/coreSchemas.ts:1016-1028`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdkCommandInfo {
    pub name: String,
    pub description: String,
    pub argument_hint: String,
}

impl SdkCommandInfo {
    /// `print.ts:4454-4460`: `getCommandName(cmd)`,
    /// `formatDescriptionWithSource(cmd)`, `cmd.argumentHint || ''`.
    ///
    /// Legacy's `userInvocable !== false` filter runs at catalog build time in
    /// this port (built-ins through `is_advertised`, skills through
    /// `SkillMetadata::user_invocable`), so every `DiscoveredCommand` handed
    /// here is already user-invocable.
    pub fn from_discovered(command: &crate::command_registry::DiscoveredCommand) -> Self {
        Self {
            name: command.name.clone(),
            description: sdk_command_description(command),
            // `DiscoveredCommand` has no hint column: the catalog parses and
            // then drops the `argument-hint` frontmatter of skills and
            // Markdown commands. `''` is legacy's own fallback
            // (`cmd.argumentHint || ''`), so the key stays present and honest;
            // a command that DOES declare a hint is under-reported until the
            // catalog carries one.
            argument_hint: String::new(),
        }
    }
}

/// `formatDescriptionWithSource` (`src/commands.ts:736-762`).
///
/// The Rust catalog records a filesystem path for Markdown/skill commands
/// where legacy records a setting-source enum, so legacy's `(user)`,
/// `(project)` and `(local)` suffixes are not reproducible and are omitted
/// rather than invented. The arms below are the ones the catalog can answer
/// exactly: a plugin skill carries `plugin:<name>` as its source.
fn sdk_command_description(command: &crate::command_registry::DiscoveredCommand) -> String {
    if command.kind != crate::commands::CommandType::Prompt {
        return command.description.clone();
    }
    match command.source.as_str() {
        "builtin" | "mcp" => command.description.clone(),
        "bundled" => format!("{} (bundled)", command.description),
        source if source.starts_with("plugin:") => {
            let plugin = &source["plugin:".len()..];
            if plugin.is_empty() {
                format!("{} (plugin)", command.description)
            } else {
                format!("({plugin}) {}", command.description)
            }
        }
        _ => command.description.clone(),
    }
}

/// One `agents[]` entry (`AgentInfoSchema`,
/// `src/entrypoints/sdk/coreSchemas.ts:1030-1045`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdkAgentInfo {
    pub name: String,
    pub description: String,
    /// `None` serializes as an absent key, which is what legacy's
    /// `JSON.stringify` does with the `undefined` it substitutes for the
    /// internal `'inherit'` sentinel (`print.ts:4464-4465`).
    pub model: Option<String>,
}

impl SdkAgentInfo {
    /// `print.ts:4461-4466`.
    pub fn from_definition(agent: &crate::agents::AgentDefinition) -> Self {
        Self {
            name: agent.agent_type.clone(),
            description: agent.when_to_use.clone(),
            model: agent.model.clone().filter(|model| model != "inherit"),
        }
    }
}

/// One `models[]` entry (`ModelInfoSchema`,
/// `src/entrypoints/sdk/coreSchemas.ts:1047-1079`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdkModelInfo {
    pub value: String,
    pub display_name: String,
    pub description: String,
    pub supports_effort: bool,
    pub supported_effort_levels: Option<Vec<String>>,
    /// The Rust picker rows carry no adaptive-thinking, fast-mode or auto-mode
    /// capability, so these stay `false` and their optional schema keys stay
    /// absent instead of being guessed.
    pub supports_adaptive_thinking: bool,
    pub supports_fast_mode: bool,
    pub supports_auto_mode: bool,
}

impl SdkModelInfo {
    /// `print.ts:1195-1219`: `option.value === null ? 'default' : option.value`,
    /// `label` -> `displayName`, `description` verbatim, and `EFFORT_LEVELS`
    /// (`src/utils/effort.ts:14-20`) with `max` dropped when the model does not
    /// support it.
    pub fn from_picker_option(option: &crate::tty::model_picker::ModelPickerOption) -> Self {
        let effort = option.effort;
        Self {
            value: option.model.clone().unwrap_or_else(|| "default".to_owned()),
            display_name: option.label.clone(),
            description: option.description.clone(),
            supports_effort: effort.supported,
            supported_effort_levels: effort.supported.then(|| {
                let mut levels = vec!["none", "low", "medium", "high"];
                if effort.supports_max {
                    levels.push("max");
                }
                levels.into_iter().map(str::to_owned).collect()
            }),
            supports_adaptive_thinking: false,
            supports_fast_mode: false,
            supports_auto_mode: false,
        }
    }

    /// Carry the `modelSupportsAdaptiveThinking` answer into the SDK row. The
    /// picker option itself records effort only, so the caller resolves the
    /// model capability separately (see [`model_supports_adaptive_thinking`]).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_adaptive_thinking(mut self, supported: bool) -> Self {
        self.supports_adaptive_thinking = supported;
        self
    }
}

/// Everything `SDKControlInitializeResponse` (`controlSchemas.ts:77-95`) is
/// built from. Owned because the callback the SDK transport installs must be
/// `'static`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdkInitializeData {
    pub commands: Vec<SdkCommandInfo>,
    pub agents: Vec<SdkAgentInfo>,
    pub output_style: String,
    pub available_output_styles: Vec<String>,
    pub models: Vec<SdkModelInfo>,
    pub account: crate::auth::SdkAccountInformation,
    pub pid: u32,
    /// `fast_mode_state` (`print.ts:4484-4490`) is emitted only when `Some`.
    pub fast_mode_state: Option<String>,
}

impl Default for SdkInitializeData {
    /// Legacy's fallbacks where it has one: `DEFAULT_OUTPUT_STYLE_NAME`
    /// (`src/constants/outputStyles.ts:39`) and `process.pid`.
    fn default() -> Self {
        Self {
            commands: Vec::new(),
            agents: Vec::new(),
            output_style: "default".to_owned(),
            available_output_styles: Vec::new(),
            models: Vec::new(),
            account: crate::auth::SdkAccountInformation::default(),
            pid: std::process::id(),
            fast_mode_state: None,
        }
    }
}

/// Build the `response` body of a successful `initialize` control response,
/// porting `print.ts:4453-4490`.
///
/// Every required schema key is always present. Optional keys appear only when
/// legacy would have a defined value, matching what `JSON.stringify` does with
/// `undefined`: `agents[].model`, every unset `account` field, the
/// `models[].supports*` capabilities, and `fast_mode_state`.
pub fn sdk_initialize_body(data: &SdkInitializeData) -> Value {
    let commands = data
        .commands
        .iter()
        .map(|command| {
            json!({
                "name": command.name,
                "description": command.description,
                "argumentHint": command.argument_hint,
            })
        })
        .collect();

    let agents = data
        .agents
        .iter()
        .map(|agent| {
            let mut row = Map::new();
            row.insert("name".to_owned(), json!(agent.name));
            row.insert("description".to_owned(), json!(agent.description));
            if let Some(model) = &agent.model {
                row.insert("model".to_owned(), json!(model));
            }
            Value::Object(row)
        })
        .collect();

    let models = data
        .models
        .iter()
        .map(|model| {
            let mut row = Map::new();
            row.insert("value".to_owned(), json!(model.value));
            row.insert("displayName".to_owned(), json!(model.display_name));
            row.insert("description".to_owned(), json!(model.description));
            if model.supports_effort {
                row.insert("supportsEffort".to_owned(), json!(true));
                if let Some(levels) = &model.supported_effort_levels {
                    row.insert("supportedEffortLevels".to_owned(), json!(levels));
                }
            }
            if model.supports_adaptive_thinking {
                row.insert("supportsAdaptiveThinking".to_owned(), json!(true));
            }
            if model.supports_fast_mode {
                row.insert("supportsFastMode".to_owned(), json!(true));
            }
            if model.supports_auto_mode {
                row.insert("supportsAutoMode".to_owned(), json!(true));
            }
            Value::Object(row)
        })
        .collect();

    let mut body = Map::new();
    body.insert("commands".to_owned(), Value::Array(commands));
    body.insert("agents".to_owned(), Value::Array(agents));
    body.insert("output_style".to_owned(), json!(data.output_style));
    body.insert(
        "available_output_styles".to_owned(),
        json!(data.available_output_styles),
    );
    body.insert("models".to_owned(), Value::Array(models));
    body.insert("account".to_owned(), sdk_account_body(&data.account));
    body.insert("pid".to_owned(), json!(data.pid));
    if let Some(state) = &data.fast_mode_state {
        body.insert("fast_mode_state".to_owned(), json!(state));
    }
    Value::Object(body)
}

/// `AccountInfoSchema` (`coreSchemas.ts:1081-1097`). Every field is optional;
/// `None` is a field legacy leaves `undefined`, which `JSON.stringify` drops.
fn sdk_account_body(account: &crate::auth::SdkAccountInformation) -> Value {
    let mut row = Map::new();
    if let Some(email) = &account.email {
        row.insert("email".to_owned(), json!(email));
    }
    if let Some(organization) = &account.organization {
        row.insert("organization".to_owned(), json!(organization));
    }
    if let Some(subscription) = &account.subscription_type {
        row.insert("subscriptionType".to_owned(), json!(subscription));
    }
    if let Some(token_source) = &account.token_source {
        row.insert("tokenSource".to_owned(), json!(token_source));
    }
    if let Some(api_key_source) = &account.api_key_source {
        row.insert("apiKeySource".to_owned(), json!(api_key_source));
    }
    if let Some(api_provider) = account.api_provider {
        row.insert("apiProvider".to_owned(), json!(api_provider));
    }
    Value::Object(row)
}

// ---------------------------------------------------------------------------
// Headless `initialize.commands` (`print.ts:4454-4460`)
// ---------------------------------------------------------------------------

/// The `commands[]` rows a headless (`-p`) run returns from `initialize`.
///
/// Legacy builds this from the print-mode command catalog, which is exactly
/// [`crate::slash::HEADLESS_SLASH_COMMANDS`] in that order. Four of those
/// names are bundled skills, not built-ins: `getCommands()` merges the bundled
/// registry, so they appear here with `formatDescriptionWithSource`'s
/// ` (bundled)` suffix and their declared `argumentHint`. The built-in
/// `context` row is the non-interactive variant
/// (`src/commands/context/index.ts:10-18`), and `/compact` declares a hint
/// (`src/commands/compact/index.ts:11`). Probed against
/// `.loop/parity-loop/probes/proto/legacy-control-out.jsonl`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sdk_headless_commands(
    catalog: &[crate::command_registry::DiscoveredCommand],
) -> Vec<SdkCommandInfo> {
    crate::slash::HEADLESS_SLASH_COMMANDS
        .iter()
        .filter_map(|name| headless_sdk_command(name, catalog))
        .collect()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn headless_sdk_command(
    name: &str,
    catalog: &[crate::command_registry::DiscoveredCommand],
) -> Option<SdkCommandInfo> {
    if let Some(skill) = crate::skills::bundled_skill(name) {
        return Some(SdkCommandInfo {
            name: name.to_owned(),
            description: format!("{} (bundled)", skill.description),
            argument_hint: skill.argument_hint.unwrap_or("").to_owned(),
        });
    }
    let command = catalog.iter().find(|command| command.name == name)?;
    let mut info = SdkCommandInfo::from_discovered(command);
    // Legacy advertises the non-interactive `/context` in a print session.
    if name == "context" {
        info.description = "Show current context usage".to_owned();
    }
    if name == "compact" {
        info.argument_hint = "<optional custom summarization instructions>".to_owned();
    }
    Some(info)
}

/// `modelSupportsAdaptiveThinking` (`src/utils/thinking.ts:113-140`).
///
/// Phase 2: a catalog-known id answers from
/// [`ModelCatalog::lookup_known`](crate::model_catalog::ModelCatalog::lookup_known)
/// (`capabilities.adaptive_thinking`). Only an unknown id falls back to the
/// legacy canonical-name heuristic. That asymmetry is deliberate: the legacy
/// unknown-model default is `true` on the first-party wire, while the
/// catalog's conservative default is `false`, so it cannot be used here.
///
/// The capability override pins are a 3P-only env contract with no Rust
/// equivalent in this build; the canonical-name allowlist and the
/// unknown-model default are the parts the SDK row needs, and they match
/// legacy's first-party/foundry arm (default true) versus Bedrock/Vertex
/// (default false).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn model_supports_adaptive_thinking(model: &str, kind: crate::api::ProviderKind) -> bool {
    if let Some(descriptor) = crate::model_catalog::catalog().lookup_known(model, kind) {
        return descriptor.capabilities.adaptive_thinking;
    }
    legacy_model_supports_adaptive_thinking(model, kind)
}

/// Pre-catalog `modelSupportsAdaptiveThinking`, retained as the unknown-id
/// fallback and the differential-test oracle.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn legacy_model_supports_adaptive_thinking(model: &str, kind: crate::api::ProviderKind) -> bool {
    let canonical = crate::api::canonical_model_name(model);
    if canonical.contains("opus-4-6") || canonical.contains("sonnet-4-6") {
        return true;
    }
    if canonical.contains("opus") || canonical.contains("sonnet") || canonical.contains("haiku") {
        return false;
    }
    !matches!(
        kind,
        crate::api::ProviderKind::Bedrock | crate::api::ProviderKind::Vertex
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Socket {
        on_data: Option<Box<dyn FnMut(&str) + Send>>,
        on_close: Option<Box<dyn FnMut() + Send>>,
        polls: VecDeque<Poll>,
        writes: Vec<Value>,
    }

    enum Poll {
        Open(String),
        Close(Vec<String>),
    }

    impl IoTransport for Socket {
        fn read_line(&mut self) -> io::Result<Option<String>> {
            match self.polls.pop_front().expect("unexpected extra read") {
                Poll::Open(block) => {
                    if !block.is_empty() {
                        self.on_data.as_mut().unwrap()(&block);
                    }
                    Err(io::ErrorKind::WouldBlock.into())
                }
                Poll::Close(blocks) => {
                    for block in blocks {
                        self.on_data.as_mut().unwrap()(&block);
                    }
                    self.on_close.as_mut().unwrap()();
                    Ok(None)
                }
            }
        }

        fn write_line(&mut self, line: &str) -> io::Result<()> {
            self.writes.push(serde_json::from_str(line).unwrap());
            Ok(())
        }

        fn close(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl RemoteTransport for Socket {
        fn set_on_data(&mut self, handler: Box<dyn FnMut(&str) + Send>) {
            self.on_data = Some(handler);
        }

        fn set_on_close(&mut self, handler: Box<dyn FnMut() + Send>) {
            self.on_close = Some(handler);
        }

        fn connect(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Factory;

    impl RemoteTransportFactory for Factory {
        type Transport = Socket;

        fn create_transport(&mut self, _: &TransportSelection) -> Result<Socket, RemoteIoError> {
            Ok(Socket::default())
        }
    }

    fn remote() -> RemoteIo<Socket> {
        RemoteIo::new(
            &mut Factory,
            "wss://example.invalid",
            Arc::new(StaticRemoteIoEnvironment::default()),
            None,
            &PollIntervalConfig::default(),
            None,
            false,
        )
        .unwrap()
    }

    fn answer(id: &str, body: Value) -> Value {
        json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": id, "response": body
        }})
    }

    #[test]
    fn consumer_control_requests_require_a_response_from_the_caller() {
        for &subtype in CONSUMER_CONTROL_SUBTYPES {
            let mut control = StructuredIo::new(Socket::default(), false);
            let message = json!({
                "type": "control_request",
                "request_id": subtype,
                "request": {"subtype": subtype},
            });
            assert_eq!(
                control.dispatch_control_request(&message).unwrap(),
                ControlRoute::Forwarded(subtype)
            );
            assert!(control.transport.writes.is_empty());

            control
                .send_control_response_error_for_request(&message, "consumer unavailable")
                .unwrap();
            assert_eq!(
                control.transport.writes,
                vec![json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "error",
                        "request_id": subtype,
                        "error": "consumer unavailable",
                    },
                })]
            );
        }
    }

    #[test]
    fn control_request_error_preserves_optional_json_request_id() {
        for request_id in [
            None,
            Some(Value::Null),
            Some(json!(42)),
            Some(json!("request")),
        ] {
            let mut control = StructuredIo::new(Socket::default(), false);
            let mut message = json!({
                "type": "control_request",
                "request": {"subtype": "set_model"},
            });
            if let Some(request_id) = &request_id {
                message["request_id"] = request_id.clone();
            }
            control
                .send_control_response_error_for_request(&message, "consumer unavailable")
                .unwrap();
            assert_eq!(control.transport.writes.len(), 1);
            let response = &control.transport.writes[0]["response"];
            assert_eq!(response.get("request_id"), request_id.as_ref());
            assert_eq!(response["subtype"], "error");
            assert_eq!(response["error"], "consumer unavailable");
        }
    }

    #[test]
    fn permission_wait_keeps_prompts_on_both_sides_of_the_response() {
        let mut remote = remote();
        let first = json!({"type":"user", "message":{"role":"user", "content":"first"}});
        let second = json!({"type":"user", "message":{"role":"user", "content":"second"}});
        let reply = answer("p", json!({"behavior":"allow", "updatedInput":{}}));
        remote.transport_mut().polls.extend([
            Poll::Open(String::new()),
            Poll::Open(format!("{first}\n{reply}\n{second}\n")),
        ]);
        let request = CanUseToolRequest::new("Read", json!({}), "tool");
        assert!(matches!(
            remote.request_can_use_tool(&request, Some("p")),
            Ok(PermissionPromptResult::Allow { .. })
        ));
        assert!(remote.structured_ref().peek_resolution("p").is_none());
        assert!(!remote.drain_deferred_control_requests().unwrap());
        assert_eq!(remote.next_message().unwrap(), Some(first));
        assert_eq!(remote.next_message().unwrap(), Some(second));
    }

    #[test]
    fn hook_stops_at_its_reply_and_leaves_the_next_error_for_the_reader() {
        let mut remote = remote();
        let body = json!({"continue":true});
        let reply = answer("h", body.clone());
        remote.structured().feed_input(&format!("{reply}\nbad\n"));
        assert_eq!(
            remote.call_hook_callback("cb", json!({}), None, Some("h")),
            body
        );
        assert!(remote.structured_ref().peek_resolution("h").is_none());
        assert!(matches!(
            remote.next_message(),
            Err(StructuredIoError::Fatal(_))
        ));
    }

    #[test]
    fn last_callback_blocks_are_read_before_eof_rejects_other_requests() {
        let mut remote = remote();
        remote
            .structured()
            .send_control_request(json!({}), Expectation::Any, Some("other"))
            .unwrap();
        let body = json!({"continue":true});
        let reply = answer("h", body.clone()).to_string();
        remote.transport_mut().polls.push_back(Poll::Close(vec![
            reply[..10].to_owned(),
            reply[10..].to_owned(),
        ]));
        assert_eq!(
            remote.call_hook_callback("cb", json!({}), None, Some("h")),
            body
        );
        assert_eq!(remote.next_message().unwrap(), None);
        assert_eq!(
            remote.structured().take_resolution("other"),
            Some(Err(RequestFailure::StreamClosed(CLOSED_MESSAGE.to_owned())))
        );
        assert_eq!(remote.structured_ref().pending_len(), 0);
    }

    #[test]
    fn stop_during_permission_cancels_without_another_read_and_acknowledges_once() {
        for subtype in ["interrupt", "end_session"] {
            let mut remote = remote();
            let stop = json!({"type":"control_request", "request_id":"stop", "request":{"subtype":subtype}});
            remote
                .structured()
                .feed_input(&format!("{stop}\n{{\"type\":\"system\"}}\n"));
            let request = CanUseToolRequest::new("Read", json!({}), "tool");
            assert_eq!(
                remote.request_can_use_tool(&request, Some("p")),
                Err(RequestFailure::Aborted)
            );
            assert!(remote.drain_deferred_control_requests().unwrap());
            assert!(!remote.drain_deferred_control_requests().unwrap());
            let writes = &remote.transport().writes;
            assert_eq!(writes.len(), 3);
            assert_eq!(
                writes[1],
                json!({"type":"control_cancel_request", "request_id":"p"})
            );
            assert_eq!(writes[2]["response"]["request_id"], "stop");
            assert_eq!(
                remote.next_message().unwrap().is_some(),
                subtype == "interrupt"
            );
        }
    }

    #[test]
    fn shutdown_interrupts_an_idle_permission_wait() {
        let mut remote = remote();
        remote
            .transport_mut()
            .polls
            .push_back(Poll::Open(String::new()));
        let request = CanUseToolRequest::new("Read", json!({}), "tool");
        let io = remote.structured();
        io.send_can_use_tool_request(&request, Some("p")).unwrap();
        let mut signals = [false, true].into_iter();
        assert_eq!(
            io.pump_with_shutdown("p", || signals.next().unwrap()),
            Err(RequestFailure::Aborted)
        );
        assert_eq!(io.pending_len(), 0);
        assert!(io.peek_resolution("p").is_none());
        assert_eq!(
            remote.transport().writes[1]["type"],
            "control_cancel_request"
        );
    }

    #[test]
    fn protocol_error_releases_pending_request_and_hook_keeps_fallback() {
        let mut remote = remote();
        remote.structured().feed_input("bad\nbad\n");
        let request = CanUseToolRequest::new("Read", json!({}), "tool");
        assert!(matches!(
            remote.request_can_use_tool(&request, Some("p")),
            Err(RequestFailure::Protocol(_))
        ));
        assert_eq!(
            remote.call_hook_callback("cb", json!({}), None, Some("h")),
            json!({})
        );
        assert_eq!(remote.structured_ref().pending_len(), 0);
    }

    #[test]
    fn sdk_url_surfaces_synchronous_transport_rejection() {
        let result = crate::print_io::build_remote_io(
            "ws://example.invalid",
            Arc::new(StaticRemoteIoEnvironment::default()),
            None,
            &PollIntervalConfig::default(),
            None,
            false,
        );
        assert!(
            matches!(result, Err(crate::print_io::PrintIoBuildError::Remote(
            RemoteIoError::Transport(detail)
        )) if detail.contains("non-loopback"))
        );
    }
}
