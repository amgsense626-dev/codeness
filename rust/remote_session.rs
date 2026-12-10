//! Remote CCR session port — the four `src/remote/` files that wire the CLI to
//! a remote Claude Code session:
//!
//! - `RemoteSessionManager.ts` (343 L, class at `:95`) — the facade that
//!   subscribes to the session's WebSocket, routes SDK vs control messages,
//!   tracks pending permission requests, and answers them.
//! - `SessionsWebSocket.ts` (404 L, class at `:82`) — the connection state
//!   machine: connect/auth, inbound message parsing, reconnect/backoff,
//!   heartbeat pings, close-code classification.
//! - `sdkMessageAdapter.ts` (302 L) — SDK message → internal REPL message
//!   adaptation, including every user-visible string.
//! - `remotePermissionBridge.ts` (78 L) — the synthetic assistant message and
//!   tool stub used to render a permission prompt that the remote container
//!   initiated.
//!
//! # Seams
//!
//! The two seams below stay injectable for the state-machine tests; the live
//! production implementations are now included too.
//!
//! 1. **Transport** — [`SessionSocket`] (legacy `WebSocketLike`,
//!    `SessionsWebSocket.ts:67-72`: `send`/`close`/`ping`, plus a polled read)
//!    and [`SocketConnector::open`], which receives the exact url and headers
//!    legacy builds. [`TungsteniteConnector`]/[`TungsteniteSessionSocket`] are
//!    the production implementation (TLS-capable `ws://`/`wss://`). Messages
//!    arrive as text and are parsed inside the state machine, exactly where
//!    legacy's `message` listener calls `handleMessage`
//!    (`SessionsWebSocket.ts:141-145`). A caller drives the read half with
//!    [`SessionsWebSocket::poll_socket`].
//! 2. **Scheduler/clock** — [`SessionScheduler`] replaces `setTimeout` /
//!    `setInterval` / `Date.now`. [`SessionsWebSocket::handle_timer`] is the
//!    timer-fired event; tests drive a fake scheduler and never wall-clock
//!    sleep. Every scheduling decision is the same arithmetic as legacy:
//!    reconnect `2000 ms`, 4001 retry `2000 * n ms`, forced reconnect
//!    `500 ms`, heartbeat `30000 ms`.
//!
//! The manager's inbound path is an **inbox feed** ([`RemoteSessionManager::drain_inbound`])
//! because legacy's `connect()` captures `this` in the WS callbacks; a plain
//! Rust struct cannot own a callback that mutably borrows it. The wiring is:
//! WS `on_message` → inbox, and the caller calls
//! [`RemoteSessionManager::poll_inbound`] (poll + drain); dispatch itself is
//! [`RemoteSessionManager::handle_inbound_message`], the exact body of
//! legacy's private `handleMessage`.
//!
//! # Divergences (all disclosed, none behavioural for the ported logic)
//!
//! - `undefined`-valued object properties are omitted here. Legacy's
//!   in-memory objects keep the key with value `undefined`; JSON.stringify
//!   drops it, and nothing in these four files reads key presence.
//! - `JSON.stringify` key order is JS insertion order; serde_json's default
//!   map is sorted. Payloads are compared structurally (order-insensitive).
//! - JS `String(error)` text differs from serde_json's parse-error text; the
//!   prefix (`[SessionsWebSocket] Failed to parse message: `) is identical.
//! - The factory only constructs the WS; `RemoteSessionManager::connect` then
//!   calls [`SessionsWebSocket::connect_blocking`], matching legacy's
//!   `void this.websocket.connect()` (`RemoteSessionManager.ts:140`). The
//!   blocking variant combines the synchronous handshake with the `open`
//!   event because [`SocketConnector::open`] cannot return before the upgrade.
//! - Legacy's `pong` listener only logs (`SessionsWebSocket.ts:161-163`,
//!   `:201-203`); the polled read path returns control frames as
//!   [`SocketPoll::Idle`] without a debug line (it influences no decision).
//! - Bun's proxy agent and mTLS TLS options (`SessionsWebSocket.ts:120-127`,
//!   `:166-171`) are connector configuration; the default
//!   [`TungsteniteConnector`] uses tungstenite's platform TLS and no proxy.
//! - A failed synchronous handshake is reported through
//!   [`SessionsWebSocket::handle_socket_error`] + `handle_close(1006)`, the
//!   same two callbacks legacy receives from the runtime's `error`/`close`
//!   events.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use serde_json::{Map, Value, json};

// ---------------------------------------------------------------------------
// Constants — `SessionsWebSocket.ts:17-36`
// ---------------------------------------------------------------------------

/// `RECONNECT_DELAY_MS` (`SessionsWebSocket.ts:17`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const RECONNECT_DELAY_MS: u64 = 2000;
/// `MAX_RECONNECT_ATTEMPTS` (`SessionsWebSocket.ts:18`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_RECONNECT_ATTEMPTS: u32 = 5;
/// `PING_INTERVAL_MS` (`SessionsWebSocket.ts:19`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const PING_INTERVAL_MS: u64 = 30000;
/// `MAX_SESSION_NOT_FOUND_RETRIES` (`SessionsWebSocket.ts:26`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_SESSION_NOT_FOUND_RETRIES: u32 = 3;
/// `PERMANENT_CLOSE_CODES` (`SessionsWebSocket.ts:34-36`) — 4003 unauthorized.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const PERMANENT_CLOSE_CODES: &[i32] = &[4003];
/// Legacy's literal forced-reconnect delay (`SessionsWebSocket.ts:402`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const FORCED_RECONNECT_DELAY_MS: u64 = 500;
/// `NO_CONTENT_MESSAGE` (`src/constants/messages.ts:1`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const NO_CONTENT_MESSAGE: &str = "(no content)";

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// JS `String(value)` for the values these files stringify (log labels,
/// `Array.prototype.join`, template interpolation).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => number_to_js_string(n),
        Value::Array(items) => items.iter().map(join_element).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `Array.prototype.join` renders null/undefined elements as `""`; plain
/// `String(null)` is `"null"`. Both call sites that join are `join(', ')`
/// (`sdkMessageAdapter.ts:58`) and `Array.toString`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn join_element(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        other => js_string(other),
    }
}

/// JS `String(number)` for the interpolation used by tool progress
/// (`sdkMessageAdapter.ts:117`). Integers print without a decimal point
/// (`String(3)` → `"3"`), unlike Rust's `{}` on `3.0`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_number_string(value: &Value) -> String {
    match value {
        Value::Number(n) => number_to_js_string(n),
        other => js_string(other),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn number_to_js_string(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    if let Some(f) = n.as_f64() {
        if f == 0.0 {
            return "0".to_string();
        }
        let text = format!("{f}");
        return text.strip_suffix(".0").map(str::to_string).unwrap_or(text);
    }
    n.to_string()
}

/// `JSON.stringify(value)` (`utils/slowOperations.ts:170`). JS returns
/// `undefined` for values JSON cannot represent; that maps to `"undefined"`
/// in a template literal.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn json_stringify(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "undefined".to_string())
}

/// `new Date().toISOString()` — e.g. `2026-11-04T12:00:00.000Z`.
pub fn now_iso() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

/// `crypto.randomUUID()` (`SessionsWebSocket.ts:349`, `remotePermissionBridge.ts:18`).
pub fn random_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        // randomUUID cannot fail; all-zero bytes are still a well-formed v4
        // shape. Only reachable if the OS RNG is unavailable.
        bytes = [0u8; 16];
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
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
    )
}

// ---------------------------------------------------------------------------
// Runtime seams
// ---------------------------------------------------------------------------

/// One non-blocking read result from a live [`SessionSocket`]. The default
/// implementation has no read half and always returns [`SocketPoll::Idle`], so
/// the fake sockets the state-machine tests inject are unaffected.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SocketPoll {
    Idle,
    Text(String),
    Closed(i32),
}

/// Legacy `WebSocketLike` (`SessionsWebSocket.ts:67-72`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait SessionSocket {
    fn send(&mut self, data: &str);
    fn close(&mut self);
    /// `ws.ping?.()` — optional in legacy (`SessionsWebSocket.ts:307`).
    fn ping(&mut self) {}
    /// Poll one inbound frame. Legacy registers a `message` listener and lets
    /// the runtime drive it (`SessionsWebSocket.ts:141-145`, `:185-187`); a
    /// synchronous port exposes the same feed as a poll so the orchestrator can
    /// call [`SessionsWebSocket::poll_socket`] from its event loop.
    fn try_recv_text(&mut self) -> SocketPoll {
        SocketPoll::Idle
    }
}

/// The connect request legacy hands to `new WebSocket(url, { headers })`
/// (`SessionsWebSocket.ts:115-118`, `:166-170`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ConnectRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// Produces the transport. Called once per connection attempt
/// (`SessionsWebSocket.ts:100-205`). `open` is a synchronous handshake in this
/// port, so a failure is reported to the state machine instead of surfacing as
/// an asynchronous `error` event.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait SocketConnector {
    fn open(&mut self, request: &ConnectRequest) -> Result<Box<dyn SessionSocket>, String>;
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
type WsSocket = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

/// The live transport: `tungstenite` text frames over `ws://`/`wss://`.
///
/// Legacy built the same connection inline with Bun's `WebSocket` or the `ws`
/// package (`SessionsWebSocket.ts:120-204`). Header auth is identical; proxy
/// and mTLS options stay with the caller's connector configuration.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TungsteniteSessionSocket {
    socket: WsSocket,
}

impl TungsteniteSessionSocket {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn new(socket: WsSocket) -> Self {
        Self { socket }
    }
}

impl SessionSocket for TungsteniteSessionSocket {
    fn send(&mut self, data: &str) {
        let _ = self
            .socket
            .send(tungstenite::Message::Text(data.to_string().into()));
    }

    fn close(&mut self) {
        let _ = self.socket.close(None);
        let _ = self.socket.flush();
        // Wake a reader blocked on `read()` so a synchronous `close()` cannot
        // hang. The transport also applies a bounded read timeout to the TCP
        // socket underneath TLS.
        match self.socket.get_mut() {
            tungstenite::stream::MaybeTlsStream::Plain(stream) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            tungstenite::stream::MaybeTlsStream::Rustls(stream) => {
                let _ = stream.get_mut().shutdown(std::net::Shutdown::Both);
            }
            _ => {}
        }
    }

    fn ping(&mut self) {
        let _ = self
            .socket
            .send(tungstenite::Message::Ping(Vec::new().into()));
    }

    fn try_recv_text(&mut self) -> SocketPoll {
        match self.socket.read() {
            Ok(tungstenite::Message::Text(text)) => SocketPoll::Text(text.to_string()),
            Ok(tungstenite::Message::Binary(bytes)) => {
                SocketPoll::Text(String::from_utf8_lossy(&bytes).into_owned())
            }
            Ok(tungstenite::Message::Close(frame)) => SocketPoll::Closed(
                frame
                    .map(|frame| i32::from(u16::from(frame.code)))
                    .unwrap_or(1005),
            ),
            Ok(tungstenite::Message::Ping(_))
            | Ok(tungstenite::Message::Pong(_))
            | Ok(tungstenite::Message::Frame(_)) => {
                // tungstenite queues the pong while reading.
                let _ = self.socket.flush();
                SocketPoll::Idle
            }
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                SocketPoll::Idle
            }
            Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => {
                SocketPoll::Closed(1006)
            }
            Err(_) => SocketPoll::Closed(1006),
        }
    }
}

/// Default production [`SocketConnector`]: a blocking TLS-capable WebSocket.
/// `poll_timeout_ms` bounds [`TungsteniteSessionSocket::try_recv_text`] on both
/// plaintext and rustls connections by applying the timeout to the underlying
/// TCP stream.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TungsteniteConnector {
    pub poll_timeout_ms: u64,
}

impl TungsteniteConnector {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(poll_timeout_ms: u64) -> Self {
        Self { poll_timeout_ms }
    }
}

impl Default for TungsteniteConnector {
    fn default() -> Self {
        Self::new(250)
    }
}

impl SocketConnector for TungsteniteConnector {
    fn open(&mut self, request: &ConnectRequest) -> Result<Box<dyn SessionSocket>, String> {
        let url = normalize_ws_url(&request.url);
        let uri: tungstenite::http::Uri = url
            .parse()
            .map_err(|error| format!("invalid WebSocket URL {url}: {error}"))?;
        let mut builder = tungstenite::ClientRequestBuilder::new(uri);
        for (key, value) in &request.headers {
            if key.is_empty() || key.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
                return Err(
                    "WebSocket header names and values must not contain newlines".to_string(),
                );
            }
            builder = builder.with_header(key.as_str(), value.as_str());
        }
        let (mut socket, _) = tungstenite::connect(builder).map_err(|error| error.to_string())?;
        let timeout = Some(std::time::Duration::from_millis(
            self.poll_timeout_ms.max(1),
        ));
        match socket.get_mut() {
            tungstenite::stream::MaybeTlsStream::Plain(stream) => {
                let _ = stream.set_read_timeout(timeout);
            }
            tungstenite::stream::MaybeTlsStream::Rustls(stream) => {
                let _ = stream.get_mut().set_read_timeout(timeout);
            }
            _ => {}
        }
        Ok(Box::new(TungsteniteSessionSocket::new(socket)))
    }
}

/// `http://`/`https://` are the scheme `SessionsWebSocket.ts:108-109` derives
/// from `BASE_API_URL` before rewriting `https` to `wss`; tungstenite speaks
/// the `ws`/`wss` scheme, so a loopback or proxy-supplied base URL is converted
/// here rather than changing the legacy-derived URL builder.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn normalize_ws_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if let Some(rest) = url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else {
        url.to_string()
    }
}

/// Clock + timer seam replacing `setTimeout`/`setInterval`/`Date.now`
/// (`SessionsWebSocket.ts:295-313`). `schedule` returns an id `handle_timer`
/// can recognize; `cancel` is `clearTimeout`/`clearInterval`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait SessionScheduler {
    fn now_ms(&mut self) -> u64;
    fn schedule(&mut self, delay_ms: u64) -> u64;
    fn cancel(&mut self, timer_id: u64);
}

/// `randomUUID()` calls (`SessionsWebSocket.ts:349`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait IdGenerator {
    fn new_id(&mut self) -> String;
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RandomIdGenerator;

impl IdGenerator for RandomIdGenerator {
    fn new_id(&mut self) -> String {
        random_uuid_v4()
    }
}

/// `logForDebugging` / `logError` sink. Both are user-visible in CLI logs, so
/// every legacy string is passed through verbatim.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait RemoteLog {
    fn debug(&mut self, message: &str);
    fn error(&mut self, message: &str);
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct NoopLog;

impl RemoteLog for NoopLog {
    fn debug(&mut self, _message: &str) {}
    fn error(&mut self, _message: &str) {}
}

/// `config.getAccessToken()` — read fresh for every connection attempt
/// (`SessionsWebSocket.ts:113-114`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait AccessTokenSource {
    fn access_token(&mut self) -> String;
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FnTokenSource<F: FnMut() -> String>(pub F);

impl<F: FnMut() -> String> AccessTokenSource for FnTokenSource<F> {
    fn access_token(&mut self) -> String {
        (self.0)()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type SharedTokenSource = Rc<RefCell<Box<dyn AccessTokenSource>>>;

/// A cloneable handle so several owners (manager, WS callbacks) can log.
#[derive(Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SharedLog(pub Rc<RefCell<Box<dyn RemoteLog>>>);

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SharedLog {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(log: Box<dyn RemoteLog>) -> Self {
        Self(Rc::new(RefCell::new(log)))
    }
    pub fn debug(&self, message: &str) {
        self.0.borrow_mut().debug(message);
    }
    pub fn error(&self, message: &str) {
        self.0.borrow_mut().error(message);
    }
}

impl RemoteLog for SharedLog {
    fn debug(&mut self, message: &str) {
        self.0.borrow_mut().debug(message);
    }
    fn error(&mut self, message: &str) {
        self.0.borrow_mut().error(message);
    }
}

// ---------------------------------------------------------------------------
// sdkMessageAdapter.ts — SDK message → internal REPL message
// ---------------------------------------------------------------------------

/// `ConvertedMessage` (`sdkMessageAdapter.ts:145-148`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ConvertedMessage {
    Message(Value),
    StreamEvent(Value),
    Ignored,
}

/// `ConvertOptions` (`sdkMessageAdapter.ts:150-163`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ConvertOptions {
    pub convert_tool_results: bool,
    pub convert_user_text_messages: bool,
}

/// The deterministic inputs legacy reads inline: `new Date().toISOString()`,
/// `randomUUID()` (via `createUserMessage`), and `logForDebugging`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AdapterContext<'a> {
    pub now_iso: &'a str,
    pub new_uuid: &'a mut dyn FnMut() -> String,
    pub log: &'a mut dyn RemoteLog,
}

impl<'a> AdapterContext<'a> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn debug(&mut self, message: &str) {
        self.log.debug(message);
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn insert_if_present(map: &mut Map<String, Value>, key: &str, value: Option<&Value>) {
    if let Some(v) = value {
        map.insert(key.to_string(), v.clone());
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn message_with_uuid_and_timestamp(
    mut map: Map<String, Value>,
    uuid: Option<&Value>,
    now_iso: &str,
) -> Value {
    insert_if_present(&mut map, "uuid", uuid);
    map.insert("timestamp".to_string(), json!(now_iso));
    Value::Object(map)
}

/// `convertAssistantMessage` (`sdkMessageAdapter.ts:31-40`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn convert_assistant_message(msg: &Value, now_iso: &str) -> Value {
    let mut map = Map::new();
    map.insert("type".to_string(), json!("assistant"));
    map.insert(
        "message".to_string(),
        msg.get("message").cloned().unwrap_or(Value::Null),
    );
    insert_if_present(&mut map, "uuid", msg.get("uuid"));
    // `requestId: undefined` is not representable; JSON semantics omit it.
    insert_if_present(&mut map, "error", msg.get("error"));
    message_with_uuid_and_timestamp(map, None, now_iso)
}

/// `convertStreamEvent` (`sdkMessageAdapter.ts:45-50`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn convert_stream_event(msg: &Value) -> Value {
    let mut map = Map::new();
    map.insert("type".to_string(), json!("stream_event"));
    map.insert(
        "event".to_string(),
        msg.get("event").cloned().unwrap_or(Value::Null),
    );
    Value::Object(map)
}

/// `convertResultMessage` (`sdkMessageAdapter.ts:55-69`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn convert_result_message(msg: &Value, now_iso: &str) -> Value {
    let is_error = msg.get("subtype").and_then(Value::as_str) != Some("success");
    let content = if is_error {
        let joined = match msg.get("errors") {
            Some(Value::Array(items)) => items
                .iter()
                .map(join_element)
                .collect::<Vec<_>>()
                .join(", "),
            _ => String::new(),
        };
        if joined.is_empty() {
            "Unknown error".to_string()
        } else {
            joined
        }
    } else {
        "Session completed successfully".to_string()
    };
    let mut map = Map::new();
    map.insert("type".to_string(), json!("system"));
    map.insert("subtype".to_string(), json!("informational"));
    map.insert("content".to_string(), json!(content));
    map.insert(
        "level".to_string(),
        json!(if is_error { "warning" } else { "info" }),
    );
    message_with_uuid_and_timestamp(map, msg.get("uuid"), now_iso)
}

/// `convertInitMessage` (`sdkMessageAdapter.ts:74-83`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn convert_init_message(msg: &Value, now_iso: &str) -> Value {
    let model = msg
        .get("model")
        .map(js_string)
        .unwrap_or_else(|| "undefined".to_string());
    let mut map = Map::new();
    map.insert("type".to_string(), json!("system"));
    map.insert("subtype".to_string(), json!("informational"));
    map.insert(
        "content".to_string(),
        json!(format!("Remote session initialized (model: {model})")),
    );
    map.insert("level".to_string(), json!("info"));
    message_with_uuid_and_timestamp(map, msg.get("uuid"), now_iso)
}

/// `convertStatusMessage` (`sdkMessageAdapter.ts:88-104`). Returns `None` for
/// a falsy `status` (legacy `if (!msg.status) return null`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn convert_status_message(msg: &Value, now_iso: &str) -> Option<Value> {
    let status = match msg.get("status") {
        Some(Value::String(s)) if !s.is_empty() => s,
        _ => return None,
    };
    let content = if status == "compacting" {
        "Compacting conversation\u{2026}".to_string()
    } else {
        format!("Status: {status}")
    };
    let mut map = Map::new();
    map.insert("type".to_string(), json!("system"));
    map.insert("subtype".to_string(), json!("informational"));
    map.insert("content".to_string(), json!(content));
    map.insert("level".to_string(), json!("info"));
    Some(message_with_uuid_and_timestamp(
        map,
        msg.get("uuid"),
        now_iso,
    ))
}

/// `convertToolProgressMessage` (`sdkMessageAdapter.ts:111-123`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn convert_tool_progress_message(msg: &Value, now_iso: &str) -> Value {
    let tool_name = msg
        .get("tool_name")
        .map(js_string)
        .unwrap_or_else(|| "undefined".to_string());
    let elapsed = msg
        .get("elapsed_time_seconds")
        .map(js_number_string)
        .unwrap_or_else(|| "undefined".to_string());
    let mut map = Map::new();
    map.insert("type".to_string(), json!("system"));
    map.insert("subtype".to_string(), json!("informational"));
    map.insert(
        "content".to_string(),
        json!(format!("Tool {tool_name} running for {elapsed}s\u{2026}")),
    );
    map.insert("level".to_string(), json!("info"));
    insert_if_present(&mut map, "toolUseID", msg.get("tool_use_id"));
    message_with_uuid_and_timestamp(map, msg.get("uuid"), now_iso)
}

/// `fromSDKCompactMetadata` (`utils/messages/mappers.ts:98-113`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn from_sdk_compact_metadata(meta: &Value) -> Value {
    let mut out = Map::new();
    insert_if_present(&mut out, "trigger", meta.get("trigger"));
    insert_if_present(&mut out, "preTokens", meta.get("pre_tokens"));
    if let Some(seg) = meta.get("preserved_segment").filter(|v| !v.is_null()) {
        out.insert(
            "preservedSegment".to_string(),
            json!({
                "headUuid": seg.get("head_uuid").cloned().unwrap_or(Value::Null),
                "anchorUuid": seg.get("anchor_uuid").cloned().unwrap_or(Value::Null),
                "tailUuid": seg.get("tail_uuid").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    Value::Object(out)
}

/// `convertCompactBoundaryMessage` (`sdkMessageAdapter.ts:128-140`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn convert_compact_boundary_message(msg: &Value, now_iso: &str) -> Value {
    let mut map = Map::new();
    map.insert("type".to_string(), json!("system"));
    map.insert("subtype".to_string(), json!("compact_boundary"));
    map.insert("content".to_string(), json!("Conversation compacted"));
    map.insert("level".to_string(), json!("info"));
    map.insert(
        "compactMetadata".to_string(),
        msg.get("compact_metadata")
            .map(from_sdk_compact_metadata)
            .unwrap_or(Value::Null),
    );
    message_with_uuid_and_timestamp(map, msg.get("uuid"), now_iso)
}

/// `createUserMessage` (`utils/messages.ts:460-520`) as used by the adapter.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn create_user_message(
    content: Value,
    tool_use_result: Option<&Value>,
    uuid: Option<&Value>,
    timestamp: Option<&Value>,
    ctx: &mut AdapterContext<'_>,
) -> Value {
    // `content || NO_CONTENT_MESSAGE` — only `''` and null are falsy here.
    let content = match &content {
        Value::Null => json!(NO_CONTENT_MESSAGE),
        Value::String(s) if s.is_empty() => json!(NO_CONTENT_MESSAGE),
        other => other.clone(),
    };
    // `uuid || randomUUID()` (`src/utils/messages.ts:500`): an empty string is
    // falsy and therefore falls back to a generated id.
    let uuid = match uuid.and_then(Value::as_str) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => (ctx.new_uuid)(),
    };
    let timestamp = match timestamp.and_then(Value::as_str) {
        Some(s) => s.to_string(),
        None => ctx.now_iso.to_string(),
    };
    let mut map = Map::new();
    map.insert("type".to_string(), json!("user"));
    map.insert(
        "message".to_string(),
        json!({"role": "user", "content": content}),
    );
    map.insert("uuid".to_string(), json!(uuid));
    map.insert("timestamp".to_string(), json!(timestamp));
    insert_if_present(&mut map, "toolUseResult", tool_use_result);
    Value::Object(map)
}

/// `msg.type === 'user'` arm (`sdkMessageAdapter.ts:176-215`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn convert_user_message(
    msg: &Value,
    opts: ConvertOptions,
    ctx: &mut AdapterContext<'_>,
) -> ConvertedMessage {
    let content = msg.get("message").and_then(|m| m.get("content"));
    let is_tool_result = match content {
        Some(Value::Array(blocks)) => blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")),
        _ => false,
    };
    let converted = if opts.convert_tool_results && is_tool_result {
        true
    } else if opts.convert_user_text_messages && !is_tool_result {
        matches!(content, Some(Value::String(_)) | Some(Value::Array(_)))
    } else {
        false
    };
    if !converted {
        return ConvertedMessage::Ignored;
    }
    let content = content.cloned().unwrap_or(Value::Null);
    ConvertedMessage::Message(create_user_message(
        content,
        msg.get("tool_use_result"),
        msg.get("uuid"),
        msg.get("timestamp"),
        ctx,
    ))
}

/// `convertSDKMessage` (`sdkMessageAdapter.ts:168-278`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn convert_sdk_message(
    msg: &Value,
    opts: ConvertOptions,
    ctx: &mut AdapterContext<'_>,
) -> ConvertedMessage {
    let now = ctx.now_iso.to_string();
    match msg.get("type").and_then(Value::as_str) {
        Some("assistant") => ConvertedMessage::Message(convert_assistant_message(msg, &now)),
        Some("user") => convert_user_message(msg, opts, ctx),
        Some("stream_event") => ConvertedMessage::StreamEvent(convert_stream_event(msg)),
        Some("result") => {
            // Success results are noise in multi-turn sessions
            // (`sdkMessageAdapter.ts:222-226`).
            if msg.get("subtype").and_then(Value::as_str) == Some("success") {
                ConvertedMessage::Ignored
            } else {
                ConvertedMessage::Message(convert_result_message(msg, &now))
            }
        }
        Some("system") => {
            let subtype = msg.get("subtype").and_then(Value::as_str);
            match subtype {
                Some("init") => ConvertedMessage::Message(convert_init_message(msg, &now)),
                Some("status") => match convert_status_message(msg, &now) {
                    Some(message) => ConvertedMessage::Message(message),
                    None => ConvertedMessage::Ignored,
                },
                Some("compact_boundary") => {
                    ConvertedMessage::Message(convert_compact_boundary_message(msg, &now))
                }
                other => {
                    let label = other.unwrap_or("undefined");
                    ctx.debug(&format!(
                        "[sdkMessageAdapter] Ignoring system message subtype: {label}"
                    ));
                    ConvertedMessage::Ignored
                }
            }
        }
        Some("tool_progress") => {
            ConvertedMessage::Message(convert_tool_progress_message(msg, &now))
        }
        Some("auth_status") => {
            ctx.debug("[sdkMessageAdapter] Ignoring auth_status message");
            ConvertedMessage::Ignored
        }
        Some("tool_use_summary") => {
            ctx.debug("[sdkMessageAdapter] Ignoring tool_use_summary message");
            ConvertedMessage::Ignored
        }
        Some("rate_limit_event") => {
            ctx.debug("[sdkMessageAdapter] Ignoring rate_limit_event message");
            ConvertedMessage::Ignored
        }
        other => {
            let label = other.unwrap_or("undefined");
            ctx.debug(&format!(
                "[sdkMessageAdapter] Unknown message type: {label}"
            ));
            ConvertedMessage::Ignored
        }
    }
}

/// Clock/uuid convenience for a production caller. Tests use
/// [`convert_sdk_message`] with fixed inputs instead.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn convert_sdk_message_now(msg: &Value, opts: ConvertOptions) -> ConvertedMessage {
    let mut log = NoopLog;
    let now = now_iso();
    let mut uuid = random_uuid_v4;
    let mut ctx = AdapterContext {
        now_iso: &now,
        new_uuid: &mut uuid,
        log: &mut log,
    };
    convert_sdk_message(msg, opts, &mut ctx)
}

/// `isSessionEndMessage` (`sdkMessageAdapter.ts:283-285`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_session_end_message(msg: &Value) -> bool {
    msg.get("type").and_then(Value::as_str) == Some("result")
}

/// `isSuccessResult` (`sdkMessageAdapter.ts:290-292`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_success_result(msg: &Value) -> bool {
    msg.get("subtype").and_then(Value::as_str) == Some("success")
}

/// `getResultText` (`sdkMessageAdapter.ts:297-302`). Legacy returns the typed
/// `result`; a missing field becomes `None` here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_result_text(msg: &Value) -> Option<String> {
    if is_success_result(msg) {
        msg.get("result")
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// SessionsWebSocket.ts — connection state machine
// ---------------------------------------------------------------------------

/// `WebSocketState` (`SessionsWebSocket.ts:38`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum WebSocketState {
    Connecting,
    Connected,
    Closed,
}

/// Classification of an error the WS layer observes. Legacy has two error
/// sources: the socket `error` event (`SessionsWebSocket.ts:147-151`,
/// `:189-192`) and a JSON parse failure (`:222-228`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SessionSocketErrorKind {
    WebSocket,
    Parse,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionSocketError {
    pub kind: SessionSocketErrorKind,
    pub message: String,
}

/// `SessionsWebSocketCallbacks` (`SessionsWebSocket.ts:57-65`).
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionsWebSocketCallbacks {
    pub on_message: Option<Box<dyn FnMut(Value)>>,
    pub on_close: Option<Box<dyn FnMut()>>,
    pub on_error: Option<Box<dyn FnMut(SessionSocketError)>>,
    pub on_connected: Option<Box<dyn FnMut()>>,
    pub on_reconnecting: Option<Box<dyn FnMut()>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionsWebSocketCallbacks {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn emit_message(&mut self, message: Value) {
        if let Some(cb) = self.on_message.as_mut() {
            cb(message);
        }
    }
    fn emit_close(&mut self) {
        if let Some(cb) = self.on_close.as_mut() {
            cb();
        }
    }
    fn emit_error(&mut self, error: SessionSocketError) {
        if let Some(cb) = self.on_error.as_mut() {
            cb(error);
        }
    }
    fn emit_connected(&mut self) {
        if let Some(cb) = self.on_connected.as_mut() {
            cb();
        }
    }
    fn emit_reconnecting(&mut self) {
        if let Some(cb) = self.on_reconnecting.as_mut() {
            cb();
        }
    }
}

/// Everything [`SessionsWebSocket::new`] needs. The transport pieces are the
/// injected seams; `base_api_url` is `getOauthConfig().BASE_API_URL`
/// (`SessionsWebSocket.ts:108`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionsWebSocketConfig {
    pub session_id: String,
    pub org_uuid: String,
    pub token_source: SharedTokenSource,
    pub callbacks: SessionsWebSocketCallbacks,
    pub connector: Box<dyn SocketConnector>,
    pub scheduler: Box<dyn SessionScheduler>,
    pub id_generator: Box<dyn IdGenerator>,
    pub log: Box<dyn RemoteLog>,
    pub base_api_url: String,
}

/// Outcome of `handleClose` (`SessionsWebSocket.ts:234-288`), returned so the
/// state transition is assertable in addition to the callbacks.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum CloseDisposition {
    /// `this.state === 'closed'` early return (`:237-239`).
    AlreadyClosed,
    /// `PERMANENT_CLOSE_CODES` (`:247-253`).
    Permanent { code: i32 },
    /// 4001 within the retry budget (`:258-272`).
    SessionNotFoundRetry { attempt: u32, delay_ms: u64 },
    /// Transient close while connected (`:274-283`).
    Reconnecting { attempt: u32, delay_ms: u64 },
    /// No reconnect; `onClose` fired (`:284-287`).
    Stopped,
}

/// Outcome of one inbound frame (`handleMessage`, `SessionsWebSocket.ts:210-229`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum InboundOutcome {
    Delivered,
    /// Parsed JSON but not an object with a string `type` (`:216-221`).
    Ignored,
    ParseFailed(String),
}

/// Result of one [`SessionsWebSocket::poll_socket`] step.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SessionsPoll {
    /// No frame was ready (or the transport has no read half).
    Idle,
    Inbound(InboundOutcome),
    Closed(CloseDisposition),
}

/// `isSessionsMessage` (`SessionsWebSocket.ts:46-55`): any object with a
/// string `type` is accepted; downstream handlers decide what to do with it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_sessions_message(value: &Value) -> bool {
    value.get("type").is_some_and(|t| t.is_string())
}

/// `getOauthConfig().BASE_API_URL.replace('https://', 'wss://')`
/// (`SessionsWebSocket.ts:108`) — JS `replace` substitutes the first match.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn websocket_base_url(api_base_url: &str) -> String {
    api_base_url.replacen("https://", "wss://", 1)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionsWebSocket {
    session_id: String,
    org_uuid: String,
    token_source: SharedTokenSource,
    callbacks: SessionsWebSocketCallbacks,
    connector: Box<dyn SocketConnector>,
    scheduler: Box<dyn SessionScheduler>,
    id_generator: Box<dyn IdGenerator>,
    log: Box<dyn RemoteLog>,
    base_api_url: String,
    ws: Option<Box<dyn SessionSocket>>,
    state: WebSocketState,
    reconnect_attempts: u32,
    session_not_found_retries: u32,
    ping_timer: Option<u64>,
    reconnect_timer: Option<u64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionsWebSocket {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(config: SessionsWebSocketConfig) -> Self {
        Self {
            session_id: config.session_id,
            org_uuid: config.org_uuid,
            token_source: config.token_source,
            callbacks: config.callbacks,
            connector: config.connector,
            scheduler: config.scheduler,
            id_generator: config.id_generator,
            log: config.log,
            base_api_url: config.base_api_url,
            ws: None,
            state: WebSocketState::Closed,
            reconnect_attempts: 0,
            session_not_found_retries: 0,
            ping_timer: None,
            reconnect_timer: None,
        }
    }

    pub fn state(&self) -> WebSocketState {
        self.state
    }

    /// `connect()` (`SessionsWebSocket.ts:100-205`). The socket is returned
    /// by the connector in the `connecting` state; [`handle_open`] is the
    /// `open` event that promotes it to `connected`.
    ///
    /// [`handle_open`]: SessionsWebSocket::handle_open
    pub fn connect(&mut self) {
        if self.state == WebSocketState::Connecting {
            self.log.debug("[SessionsWebSocket] Already connecting");
            return;
        }
        if let Some(timer_id) = self.reconnect_timer.take() {
            self.scheduler.cancel(timer_id);
        }
        self.state = WebSocketState::Connecting;

        let base_url = websocket_base_url(&self.base_api_url);
        let url = format!(
            "{base_url}/v1/sessions/ws/{}/subscribe?organization_uuid={}",
            self.session_id, self.org_uuid
        );
        self.log
            .debug(&format!("[SessionsWebSocket] Connecting to {url}"));

        // A fresh token for every connection attempt (`:113-114`).
        let access_token = self.token_source.borrow_mut().access_token();
        let headers = vec![
            (
                "Authorization".to_string(),
                format!("Bearer {access_token}"),
            ),
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
        ];
        let request = ConnectRequest { url, headers };
        match self.connector.open(&request) {
            Ok(socket) => self.ws = Some(socket),
            Err(error) => {
                // Legacy's socket emits `error` and then `close` (1006) when a
                // connection attempt fails; a synchronous connector reports it
                // directly. The state machine is left closed and `onClose`
                // fires because the previous state was `connecting` — the exact
                // result of `handleClose` for a failed initial connect.
                self.handle_socket_error(&error);
                self.handle_close(1006);
            }
        }
    }

    /// `connect()` plus the synchronous `open` event. Legacy constructed the
    /// socket and its runtime fired `open` later (`SessionsWebSocket.ts:100-139`);
    /// here [`SocketConnector::open`] completes the handshake before returning,
    /// so the caller can promote the state in the same step. Returns whether a
    /// socket was opened and the state machine is now `connected`.
    pub fn connect_blocking(&mut self) -> bool {
        self.connect();
        if self.ws.is_some() && self.state == WebSocketState::Connecting {
            self.handle_open();
            true
        } else {
            false
        }
    }

    /// The `open` event (`SessionsWebSocket.ts:130-139`, `:173-183`): auth is
    /// carried by headers, so the connection is immediately usable.
    pub fn handle_open(&mut self) {
        self.log
            .debug("[SessionsWebSocket] Connection opened, authenticated via headers");
        self.state = WebSocketState::Connected;
        self.reconnect_attempts = 0;
        self.session_not_found_retries = 0;
        self.start_ping_interval();
        self.callbacks.emit_connected();
    }

    /// `handleMessage` (`SessionsWebSocket.ts:210-229`).
    pub fn handle_inbound_text(&mut self, data: &str) -> InboundOutcome {
        match serde_json::from_str::<Value>(data) {
            Ok(message) => {
                if is_sessions_message(&message) {
                    self.callbacks.emit_message(message);
                    InboundOutcome::Delivered
                } else {
                    let label = match message.get("type") {
                        Some(t) => js_string(t),
                        None => "unknown".to_string(),
                    };
                    self.log.debug(&format!(
                        "[SessionsWebSocket] Ignoring message type: {label}"
                    ));
                    InboundOutcome::Ignored
                }
            }
            Err(error) => {
                let message = format!("[SessionsWebSocket] Failed to parse message: {error}");
                self.log.error(&message);
                InboundOutcome::ParseFailed(message)
            }
        }
    }

    /// Drive one inbound frame from a live [`SessionSocket`]. The poll is
    /// non-blocking for the plaintext [`TungsteniteConnector`] (its read
    /// timeout bounds the wait); transports without a read half return
    /// [`SessionsPoll::Idle`] and are fed through
    /// [`handle_inbound_text`](Self::handle_inbound_text) instead.
    pub fn poll_socket(&mut self) -> SessionsPoll {
        let poll = match self.ws.as_mut() {
            Some(ws) => ws.try_recv_text(),
            None => SocketPoll::Idle,
        };
        match poll {
            SocketPoll::Text(text) => SessionsPoll::Inbound(self.handle_inbound_text(&text)),
            SocketPoll::Closed(code) => SessionsPoll::Closed(self.handle_close(code)),
            SocketPoll::Idle => SessionsPoll::Idle,
        }
    }

    /// The socket `error` event (`SessionsWebSocket.ts:147-151`, `:189-192`).
    /// Legacy (Bun branch) fabricates `[SessionsWebSocket] WebSocket error`;
    /// the Node branch logs the underlying message and forwards the error
    /// object. Both are one classified callback here.
    pub fn handle_socket_error(&mut self, message: &str) {
        self.log
            .error(&format!("[SessionsWebSocket] Error: {message}"));
        self.callbacks.emit_error(SessionSocketError {
            kind: SessionSocketErrorKind::WebSocket,
            message: message.to_string(),
        });
    }

    /// `handleClose` (`SessionsWebSocket.ts:234-288`).
    pub fn handle_close(&mut self, close_code: i32) -> CloseDisposition {
        self.stop_ping_interval();

        if self.state == WebSocketState::Closed {
            return CloseDisposition::AlreadyClosed;
        }

        self.ws = None;
        let previous_state = self.state;
        self.state = WebSocketState::Closed;

        if PERMANENT_CLOSE_CODES.contains(&close_code) {
            self.log.debug(&format!(
                "[SessionsWebSocket] Permanent close code {close_code}, not reconnecting"
            ));
            self.callbacks.emit_close();
            return CloseDisposition::Permanent { code: close_code };
        }

        if close_code == 4001 {
            self.session_not_found_retries += 1;
            if self.session_not_found_retries > MAX_SESSION_NOT_FOUND_RETRIES {
                self.log.debug(&format!(
                    "[SessionsWebSocket] 4001 retry budget exhausted ({MAX_SESSION_NOT_FOUND_RETRIES}), not reconnecting"
                ));
                self.callbacks.emit_close();
                return CloseDisposition::Stopped;
            }
            let attempt = self.session_not_found_retries;
            let delay = RECONNECT_DELAY_MS * attempt as u64;
            self.schedule_reconnect(
                delay,
                format!("4001 attempt {attempt}/{MAX_SESSION_NOT_FOUND_RETRIES}"),
            );
            return CloseDisposition::SessionNotFoundRetry {
                attempt,
                delay_ms: delay,
            };
        }

        if previous_state == WebSocketState::Connected
            && self.reconnect_attempts < MAX_RECONNECT_ATTEMPTS
        {
            self.reconnect_attempts += 1;
            let attempt = self.reconnect_attempts;
            self.schedule_reconnect(
                RECONNECT_DELAY_MS,
                format!("attempt {attempt}/{MAX_RECONNECT_ATTEMPTS}"),
            );
            CloseDisposition::Reconnecting {
                attempt,
                delay_ms: RECONNECT_DELAY_MS,
            }
        } else {
            self.log.debug("[SessionsWebSocket] Not reconnecting");
            self.callbacks.emit_close();
            CloseDisposition::Stopped
        }
    }

    /// `scheduleReconnect` (`SessionsWebSocket.ts:290-299`).
    fn schedule_reconnect(&mut self, delay: u64, label: String) {
        self.callbacks.emit_reconnecting();
        self.log.debug(&format!(
            "[SessionsWebSocket] Scheduling reconnect ({label}) in {delay}ms"
        ));
        self.reconnect_timer = Some(self.scheduler.schedule(delay));
    }

    /// The timer-fired event for both `setTimeout`s and the heartbeat
    /// `setInterval` (`SessionsWebSocket.ts:295-298`, `:304-312`). Returns
    /// whether `timer_id` belonged to this socket.
    pub fn handle_timer(&mut self, timer_id: u64) -> bool {
        if self.reconnect_timer == Some(timer_id) {
            self.reconnect_timer = None;
            // Legacy's timer calls `connect()` and the runtime later fires
            // `open`; the synchronous connector completes the handshake inside
            // `open`, so promote the state in the same step.
            self.connect_blocking();
            return true;
        }
        if self.ping_timer == Some(timer_id) {
            if self.ws.is_some() && self.state == WebSocketState::Connected {
                if let Some(ws) = self.ws.as_mut() {
                    ws.ping();
                }
            }
            // setInterval keeps firing regardless of state until stopped.
            self.ping_timer = Some(self.scheduler.schedule(PING_INTERVAL_MS));
            return true;
        }
        false
    }

    /// `startPingInterval` (`SessionsWebSocket.ts:301-313`).
    fn start_ping_interval(&mut self) {
        self.stop_ping_interval();
        self.ping_timer = Some(self.scheduler.schedule(PING_INTERVAL_MS));
    }

    /// `stopPingInterval` (`SessionsWebSocket.ts:318-323`).
    fn stop_ping_interval(&mut self) {
        if let Some(timer_id) = self.ping_timer.take() {
            self.scheduler.cancel(timer_id);
        }
    }

    /// `sendControlResponse` (`SessionsWebSocket.ts:328-336`).
    pub fn send_control_response(&mut self, response: &Value) -> bool {
        if self.ws.is_none() || self.state != WebSocketState::Connected {
            self.log
                .error("[SessionsWebSocket] Cannot send: not connected");
            return false;
        }
        self.log
            .debug("[SessionsWebSocket] Sending control response");
        if let Some(ws) = self.ws.as_mut() {
            ws.send(&json_stringify(response));
        }
        true
    }

    /// `sendControlRequest` (`SessionsWebSocket.ts:341-357`).
    pub fn send_control_request(&mut self, request: &Value) -> bool {
        if self.ws.is_none() || self.state != WebSocketState::Connected {
            self.log
                .error("[SessionsWebSocket] Cannot send: not connected");
            return false;
        }
        let subtype = request
            .get("subtype")
            .map(js_string)
            .unwrap_or_else(|| "undefined".to_string());
        let control_request = json!({
            "type": "control_request",
            "request_id": self.id_generator.new_id(),
            "request": request.clone(),
        });
        self.log.debug(&format!(
            "[SessionsWebSocket] Sending control request: {subtype}"
        ));
        if let Some(ws) = self.ws.as_mut() {
            ws.send(&json_stringify(&control_request));
        }
        true
    }

    /// `isConnected` (`SessionsWebSocket.ts:362-364`).
    pub fn is_connected(&self) -> bool {
        self.state == WebSocketState::Connected
    }

    /// `close()` (`SessionsWebSocket.ts:369-387`).
    pub fn close(&mut self) {
        self.log.debug("[SessionsWebSocket] Closing connection");
        self.state = WebSocketState::Closed;
        self.stop_ping_interval();
        if let Some(timer_id) = self.reconnect_timer.take() {
            self.scheduler.cancel(timer_id);
        }
        if let Some(mut ws) = self.ws.take() {
            ws.close();
        }
    }

    /// `reconnect()` (`SessionsWebSocket.ts:393-403`).
    pub fn reconnect(&mut self) {
        self.log.debug("[SessionsWebSocket] Force reconnecting");
        self.reconnect_attempts = 0;
        self.session_not_found_retries = 0;
        self.close();
        self.reconnect_timer = Some(self.scheduler.schedule(FORCED_RECONNECT_DELAY_MS));
    }
}

impl Drop for SessionsWebSocket {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// RemoteSessionManager.ts — facade over the socket
// ---------------------------------------------------------------------------

/// `RemotePermissionResponse` (`RemoteSessionManager.ts:40-48`).
#[derive(Clone, Debug, PartialEq)]
pub enum RemotePermissionResponse {
    Allow { updated_input: Value },
    Deny { message: String },
}

impl RemotePermissionResponse {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn behavior(&self) -> &'static str {
        match self {
            RemotePermissionResponse::Allow { .. } => "allow",
            RemotePermissionResponse::Deny { .. } => "deny",
        }
    }
}

/// `RemoteSessionConfig` (`RemoteSessionManager.ts:50-62`). The access-token
/// closure lives on [`RemoteSessionManagerDeps`] so the WS and the manager can
/// share one source.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RemoteSessionConfig {
    pub session_id: String,
    pub org_uuid: String,
    pub has_initial_prompt: bool,
    pub viewer_only: bool,
}

/// `createRemoteSessionConfig` (`RemoteSessionManager.ts:329-343`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_remote_session_config(
    session_id: impl Into<String>,
    org_uuid: impl Into<String>,
    has_initial_prompt: bool,
    viewer_only: bool,
) -> RemoteSessionConfig {
    RemoteSessionConfig {
        session_id: session_id.into(),
        org_uuid: org_uuid.into(),
        has_initial_prompt,
        viewer_only,
    }
}

/// `RemoteSessionCallbacks` (`RemoteSessionManager.ts:64-85`).
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RemoteSessionCallbacks {
    pub on_message: Option<Box<dyn FnMut(Value)>>,
    pub on_permission_request: Option<Box<dyn FnMut(Value, &str)>>,
    pub on_permission_cancelled: Option<Box<dyn FnMut(&str, Option<&str>)>>,
    pub on_connected: Option<Box<dyn FnMut()>>,
    pub on_disconnected: Option<Box<dyn FnMut()>>,
    pub on_reconnecting: Option<Box<dyn FnMut()>>,
    pub on_error: Option<Box<dyn FnMut(SessionSocketError)>>,
}

/// `RemoteMessageContent` (`utils/teleport/api.ts:349-351`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum RemoteMessageContent {
    Text(String),
    Blocks(Vec<Value>),
}

impl RemoteMessageContent {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_value(&self) -> Value {
        match self {
            RemoteMessageContent::Text(text) => json!(text),
            RemoteMessageContent::Blocks(blocks) => Value::Array(blocks.clone()),
        }
    }
}

/// `sendEventToRemoteSession` (`utils/teleport/api.ts:361`), async in legacy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait RemoteEventSender {
    fn send_event(
        &mut self,
        session_id: &str,
        content: &RemoteMessageContent,
        uuid: Option<&str>,
    ) -> bool;
}

/// The WS transport factory. Legacy's `connect()` did
/// `new SessionsWebSocket(...)` then `void this.websocket.connect()`; the
/// factory owns both halves so the manager stays transport-free.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionsWebSocketFactoryConfig {
    pub session_id: String,
    pub org_uuid: String,
    pub token_source: SharedTokenSource,
    pub callbacks: SessionsWebSocketCallbacks,
    pub log: Box<dyn RemoteLog>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait SessionsWebSocketFactory {
    fn create(&mut self, config: SessionsWebSocketFactoryConfig) -> SessionsWebSocket;
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RemoteSessionManagerDeps {
    pub token_source: SharedTokenSource,
    pub ws_factory: Box<dyn SessionsWebSocketFactory>,
    pub event_sender: Box<dyn RemoteEventSender>,
    pub log: Box<dyn RemoteLog>,
}

/// `RemoteSessionManager` (`RemoteSessionManager.ts:95-324`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RemoteSessionManager {
    config: RemoteSessionConfig,
    callbacks: Rc<RefCell<RemoteSessionCallbacks>>,
    token_source: SharedTokenSource,
    ws_factory: Box<dyn SessionsWebSocketFactory>,
    event_sender: Box<dyn RemoteEventSender>,
    log: SharedLog,
    websocket: Option<SessionsWebSocket>,
    pending_permission_requests: BTreeMap<String, Value>,
    inbox: Rc<RefCell<Vec<Value>>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl RemoteSessionManager {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(
        config: RemoteSessionConfig,
        callbacks: RemoteSessionCallbacks,
        deps: RemoteSessionManagerDeps,
    ) -> Self {
        Self {
            config,
            callbacks: Rc::new(RefCell::new(callbacks)),
            token_source: deps.token_source,
            ws_factory: deps.ws_factory,
            event_sender: deps.event_sender,
            log: SharedLog::new(deps.log),
            websocket: None,
            pending_permission_requests: BTreeMap::new(),
            inbox: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// `connect()` (`RemoteSessionManager.ts:108-141`).
    pub fn connect(&mut self) {
        self.log.debug(&format!(
            "[RemoteSessionManager] Connecting to session {}",
            self.config.session_id
        ));

        let inbox = Rc::clone(&self.inbox);
        let callbacks = Rc::clone(&self.callbacks);
        let log = self.log.clone();

        let ws_callbacks = SessionsWebSocketCallbacks {
            on_message: Some(Box::new(move |message: Value| {
                inbox.borrow_mut().push(message);
            })),
            on_connected: Some(Box::new({
                let log = log.clone();
                let callbacks = Rc::clone(&callbacks);
                move || {
                    log.debug("[RemoteSessionManager] Connected");
                    if let Some(cb) = callbacks.borrow_mut().on_connected.as_mut() {
                        cb();
                    }
                }
            })),
            on_close: Some(Box::new({
                let log = log.clone();
                let callbacks = Rc::clone(&callbacks);
                move || {
                    log.debug("[RemoteSessionManager] Disconnected");
                    if let Some(cb) = callbacks.borrow_mut().on_disconnected.as_mut() {
                        cb();
                    }
                }
            })),
            on_reconnecting: Some(Box::new({
                let log = log.clone();
                let callbacks = Rc::clone(&callbacks);
                move || {
                    log.debug("[RemoteSessionManager] Reconnecting");
                    if let Some(cb) = callbacks.borrow_mut().on_reconnecting.as_mut() {
                        cb();
                    }
                }
            })),
            on_error: Some(Box::new({
                let log = log.clone();
                move |error: SessionSocketError| {
                    log.error(&error.message);
                    if let Some(cb) = callbacks.borrow_mut().on_error.as_mut() {
                        cb(error);
                    }
                }
            })),
        };

        let factory_config = SessionsWebSocketFactoryConfig {
            session_id: self.config.session_id.clone(),
            org_uuid: self.config.org_uuid.clone(),
            token_source: Rc::clone(&self.token_source),
            callbacks: ws_callbacks,
            log: Box::new(self.log.clone()),
        };
        self.websocket = Some(self.ws_factory.create(factory_config));
        // Legacy: `void this.websocket.connect()` (`RemoteSessionManager.ts:140`).
        // The factory only constructs; starting the socket is the manager's job.
        if let Some(ws) = self.websocket.as_mut() {
            ws.connect_blocking();
        }
    }

    /// One step of the live inbound feed: poll the socket, then dispatch
    /// everything it queued. Returns the number of SDK/control messages
    /// processed. `on_message` callbacks push into the inbox from inside
    /// [`SessionsWebSocket::poll_socket`], so a single call can deliver one
    /// frame plus anything already queued.
    pub fn poll_inbound(&mut self) -> usize {
        if let Some(ws) = self.websocket.as_mut() {
            ws.poll_socket();
        }
        self.drain_inbound()
    }

    /// `handleMessage` (`RemoteSessionManager.ts:146-184`). Public so a test
    /// or an alternate caller can dispatch the inbox feed directly.
    pub fn handle_inbound_message(&mut self, message: Value) {
        match message.get("type").and_then(Value::as_str) {
            Some("control_request") => self.handle_control_request(&message),
            Some("control_cancel_request") => self.handle_control_cancel_request(&message),
            Some("control_response") => {
                self.log
                    .debug("[RemoteSessionManager] Received control response");
            }
            _ => {
                // `isSDKMessage` (`RemoteSessionManager.ts:22-34`) is the
                // negation of the three control types.
                if let Some(cb) = self.callbacks.borrow_mut().on_message.as_mut() {
                    cb(message);
                }
            }
        }
    }

    /// Drain and dispatch the WS `on_message` queue. Returns the number of
    /// messages processed.
    pub fn drain_inbound(&mut self) -> usize {
        let messages: Vec<Value> = self.inbox.borrow_mut().drain(..).collect();
        let count = messages.len();
        for message in messages {
            self.handle_inbound_message(message);
        }
        count
    }

    /// `handleControlRequest` (`RemoteSessionManager.ts:189-214`). Note the
    /// runtime subtype is `can_use_tool` even though the legacy TS type
    /// (`controlTypes.ts`) spells `SDKControlPermissionRequest.subtype` as
    /// `'permission'`; this port follows the runtime check.
    fn handle_control_request(&mut self, request: &Value) {
        let request_id = request
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let inner = request.get("request").cloned().unwrap_or(Value::Null);
        let subtype = inner.get("subtype").and_then(Value::as_str);

        if subtype == Some("can_use_tool") {
            let tool_name = inner
                .get("tool_name")
                .map(js_string)
                .unwrap_or_else(|| "undefined".to_string());
            self.log.debug(&format!(
                "[RemoteSessionManager] Permission request for tool: {tool_name}"
            ));
            self.pending_permission_requests
                .insert(request_id.clone(), inner.clone());
            if let Some(cb) = self.callbacks.borrow_mut().on_permission_request.as_mut() {
                cb(inner, &request_id);
            }
        } else {
            let label = subtype.unwrap_or("undefined");
            self.log.debug(&format!(
                "[RemoteSessionManager] Unsupported control request subtype: {label}"
            ));
            // Always answer, or the server waits forever (`:198-213`).
            let response = json!({
                "type": "control_response",
                "response": {
                    "subtype": "error",
                    "request_id": request_id,
                    "error": format!("Unsupported control request subtype: {label}"),
                },
            });
            if let Some(ws) = self.websocket.as_mut() {
                ws.send_control_response(&response);
            }
        }
    }

    /// `control_cancel_request` arm (`RemoteSessionManager.ts:160-172`).
    fn handle_control_cancel_request(&mut self, message: &Value) {
        let request_id = message
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let pending = self.pending_permission_requests.remove(&request_id);
        let tool_use_id = pending
            .as_ref()
            .and_then(|p| p.get("tool_use_id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        self.log.debug(&format!(
            "[RemoteSessionManager] Permission request cancelled: {request_id}"
        ));
        if let Some(cb) = self.callbacks.borrow_mut().on_permission_cancelled.as_mut() {
            cb(&request_id, tool_use_id.as_deref());
        }
    }

    /// `sendMessage` (`RemoteSessionManager.ts:219-242`). Legacy's `await` is
    /// represented by the synchronous bool return of the sender.
    pub fn send_message(&mut self, content: &RemoteMessageContent, uuid: Option<&str>) -> bool {
        self.log.debug(&format!(
            "[RemoteSessionManager] Sending message to session {}",
            self.config.session_id
        ));
        let success = self
            .event_sender
            .send_event(&self.config.session_id, content, uuid);
        if !success {
            self.log.error(&format!(
                "[RemoteSessionManager] Failed to send message to session {}",
                self.config.session_id
            ));
        }
        success
    }

    /// `respondToPermissionRequest` (`RemoteSessionManager.ts:247-282`).
    /// Returns whether a pending request existed.
    pub fn respond_to_permission_request(
        &mut self,
        request_id: &str,
        result: &RemotePermissionResponse,
    ) -> bool {
        if !self.pending_permission_requests.contains_key(request_id) {
            self.log.error(&format!(
                "[RemoteSessionManager] No pending permission request with ID: {request_id}"
            ));
            return false;
        }
        self.pending_permission_requests.remove(request_id);

        let mut inner = Map::new();
        inner.insert("behavior".to_string(), json!(result.behavior()));
        match result {
            RemotePermissionResponse::Allow { updated_input } => {
                inner.insert("updatedInput".to_string(), updated_input.clone());
            }
            RemotePermissionResponse::Deny { message } => {
                inner.insert("message".to_string(), json!(message));
            }
        }
        let response = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": Value::Object(inner),
            },
        });
        self.log.debug(&format!(
            "[RemoteSessionManager] Sending permission response: {}",
            result.behavior()
        ));
        if let Some(ws) = self.websocket.as_mut() {
            ws.send_control_response(&response);
        }
        true
    }

    /// `isConnected` (`RemoteSessionManager.ts:287-289`).
    pub fn is_connected(&self) -> bool {
        self.websocket
            .as_ref()
            .is_some_and(SessionsWebSocket::is_connected)
    }

    /// `cancelSession` (`RemoteSessionManager.ts:294-297`).
    pub fn cancel_session(&mut self) {
        self.log
            .debug("[RemoteSessionManager] Sending interrupt signal");
        if let Some(ws) = self.websocket.as_mut() {
            ws.send_control_request(&json!({"subtype": "interrupt"}));
        }
    }

    /// `getSessionId` (`RemoteSessionManager.ts:302-304`).
    pub fn get_session_id(&self) -> &str {
        &self.config.session_id
    }

    /// `disconnect` (`RemoteSessionManager.ts:309-314`).
    pub fn disconnect(&mut self) {
        self.log.debug("[RemoteSessionManager] Disconnecting");
        if let Some(mut ws) = self.websocket.take() {
            ws.close();
        }
        self.pending_permission_requests.clear();
    }

    /// `reconnect` (`RemoteSessionManager.ts:320-323`).
    pub fn reconnect(&mut self) {
        self.log
            .debug("[RemoteSessionManager] Reconnecting WebSocket");
        if let Some(ws) = self.websocket.as_mut() {
            ws.reconnect();
        }
    }
}

// ---------------------------------------------------------------------------
// remotePermissionBridge.ts
// ---------------------------------------------------------------------------

/// `createSyntheticAssistantMessage` (`remotePermissionBridge.ts:12-46`).
/// `uuid`/`now_iso` are injected because legacy calls `randomUUID()` and
/// `new Date().toISOString()` inline.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_synthetic_assistant_message(
    request: &Value,
    request_id: &str,
    now_iso: &str,
    uuid: &str,
) -> Value {
    let tool_use_id = request.get("tool_use_id").cloned().unwrap_or(Value::Null);
    let tool_name = request.get("tool_name").cloned().unwrap_or(Value::Null);
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    json!({
        "type": "assistant",
        "uuid": uuid,
        "message": {
            "id": format!("remote-{request_id}"),
            "type": "message",
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": tool_use_id,
                "name": tool_name,
                "input": input,
            }],
            "model": "",
            "stop_reason": Value::Null,
            "stop_sequence": Value::Null,
            "container": Value::Null,
            "context_management": Value::Null,
            "usage": {
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
            },
        },
        "timestamp": now_iso,
    })
}

/// Convenience wrapper using the real clock and RNG.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_synthetic_assistant_message_now(request: &Value, request_id: &str) -> Value {
    create_synthetic_assistant_message(request, request_id, &now_iso(), &random_uuid_v4())
}

/// `createToolStub` (`remotePermissionBridge.ts:53-78`). Only the fields with
/// behaviour are modelled; the rest are booleans/empty returns.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ToolStub {
    pub name: String,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ToolStub {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
    /// `inputSchema: {}`.
    pub fn input_schema(&self) -> Value {
        json!({})
    }
    /// `isEnabled: () => true`.
    pub fn is_enabled(&self) -> bool {
        true
    }
    /// `userFacingName: () => toolName`.
    pub fn user_facing_name(&self) -> &str {
        &self.name
    }
    /// `call: async () => ({ data: '' })`.
    pub fn call(&self) -> Value {
        json!({"data": ""})
    }
    /// `description: async () => ''`.
    pub fn description(&self) -> &str {
        ""
    }
    /// `prompt: () => ''`.
    pub fn prompt(&self) -> &str {
        ""
    }
    /// `isReadOnly: () => false`.
    pub fn is_read_only(&self) -> bool {
        false
    }
    /// `isMcp: false`.
    pub fn is_mcp(&self) -> bool {
        false
    }
    /// `needsPermissions: () => true`.
    pub fn needs_permissions(&self) -> bool {
        true
    }
    /// `renderToolUseMessage` (`remotePermissionBridge.ts:59-70`): first three
    /// object entries as `key: value`, comma-joined. Takes an ordered entry
    /// list because JS `Object.entries` is insertion-ordered while
    /// serde_json's default map is sorted.
    pub fn render_tool_use_message(&self, entries: &[(String, Value)]) -> String {
        if entries.is_empty() {
            return String::new();
        }
        entries
            .iter()
            .take(3)
            .map(|(key, value)| {
                let value_str = match value {
                    Value::String(text) => text.clone(),
                    other => json_stringify(other),
                };
                format!("{key}: {value_str}")
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
